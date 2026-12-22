//! OpenDocument files (`.odt`, `.ods`, `.odp`) read into the Office Open XML parts the
//! Word, Excel, and PowerPoint renderers draw: styles resolved through their parents,
//! lengths, colours, and number styles translated, and what has no counterpart reported.

mod draw;
mod sheet;
mod slides;
mod text;

use std::collections::{HashMap, HashSet};

use goat_common::GoatError;

use crate::package::Package;
use crate::report::Warnings;
use crate::xml::{NodeId, Ns, Xml};

/// The OpenDocument kinds, by the package's `mimetype`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Spreadsheet,
    Presentation,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Text => "odt",
            Kind::Spreadsheet => "ods",
            Kind::Presentation => "odp",
        }
    }
}

/// The OpenDocument kind of a package, from its `mimetype` member or its manifest.
pub fn detect(package: &Package) -> Option<Kind> {
    let mime = match package.read("mimetype") {
        Ok(bytes) => String::from_utf8_lossy(&bytes).trim().to_owned(),
        Err(_) => {
            let manifest = package.xml("META-INF/manifest.xml").ok()?;
            manifest
                .children(manifest.root())
                .find(|&entry| {
                    manifest.attr(entry, Ns::Manifest, "full-path").as_deref() == Some("/")
                })
                .and_then(|entry| manifest.attr(entry, Ns::Manifest, "media-type"))
                .map(|m| m.into_owned())?
        }
    };
    match mime.strip_prefix("application/vnd.oasis.opendocument.")? {
        "text" | "text-template" | "text-master" => Some(Kind::Text),
        "spreadsheet" | "spreadsheet-template" => Some(Kind::Spreadsheet),
        "presentation" | "presentation-template" => Some(Kind::Presentation),
        _ => None,
    }
}

/// The Office Open XML package an OpenDocument package reads as, with what it could not
/// carry over.
pub fn convert(package: &Package, kind: Kind) -> Result<(Vec<u8>, Warnings), GoatError> {
    let content = package.xml("content.xml")?;
    let styles_xml = if package.has("styles.xml") {
        Some(package.xml("styles.xml")?)
    } else {
        None
    };
    // A spreadsheet's tables are read without expanding their repeats.
    let tables = kind != Kind::Spreadsheet;
    check_repeats(&content, tables)?;
    if let Some(xml) = &styles_xml {
        check_repeats(xml, tables)?;
    }
    let mut styles = Styles::default();
    if let Some(xml) = &styles_xml {
        styles.load(xml);
    }
    styles.load(&content);
    let mut warnings = Warnings::default();
    let bytes = match kind {
        Kind::Text => text::convert(package, &content, &styles, &mut warnings)?,
        Kind::Spreadsheet => sheet::convert(package, &content, &styles, &mut warnings)?,
        Kind::Presentation => slides::convert(
            package,
            &content,
            styles_xml.as_ref(),
            &styles,
            &mut warnings,
        )?,
    };
    Ok((bytes, warnings))
}

/// Refuses a document whose repeats would not fit in memory once expanded, before any
/// is: table columns and rows repeated (`number-*-repeated`), each row's cells once per
/// repeat of the row, and runs of spaces (`text:s`). A repeat count is the file's to
/// give, and a converter writes out every copy.
fn check_repeats(xml: &Xml, tables: bool) -> Result<(), GoatError> {
    let count = |node: NodeId, ns: Ns, name: &str| {
        xml.attr(node, ns, name)
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1)
            .max(1)
    };
    let mut total: u64 = 0;
    for node in xml.descendants(xml.root()) {
        let copies = match (xml.ns(node), xml.local(node)) {
            (Ns::Text, "s") => count(node, Ns::Text, "c"),
            (Ns::Table, "table-column") if tables => {
                count(node, Ns::Table, "number-columns-repeated")
            }
            (Ns::Table, "table-row") if tables => {
                let cells = xml
                    .children(node)
                    .filter(|&c| matches!(xml.local(c), "table-cell" | "covered-table-cell"))
                    .map(|c| count(c, Ns::Table, "number-columns-repeated"))
                    .fold(0u64, u64::saturating_add)
                    .max(1);
                count(node, Ns::Table, "number-rows-repeated").saturating_mul(cells)
            }
            _ => continue,
        };
        total = total.saturating_add(copies);
    }
    pdf_host::memory::check_items(total, 64).map_err(|shortfall| {
        GoatError::message(format!(
            "the document's repeated table cells and spaces, written out, {shortfall}"
        ))
    })
}

/// One property set: attributes by namespace and local name.
pub type Props = HashMap<(Ns, String), String>;

/// A style's own properties, by the element that holds them.
#[derive(Clone, Debug, Default)]
pub struct Style {
    pub parent: Option<String>,
    pub display: Option<String>,
    pub text: Props,
    pub paragraph: Props,
    pub cell: Props,
    pub column: Props,
    pub row: Props,
    pub table: Props,
    pub graphic: Props,
    pub page: Props,
    pub section: Props,
    /// `style:master-page-name`, `style:data-style-name`, `style:list-style-name`.
    pub master_page: Option<String>,
    pub data_style: Option<String>,
    pub list_style: Option<String>,
    /// Tab stops of the paragraph properties: position in points, kind, leader.
    pub tabs: Vec<(f32, String, Option<String>)>,
    /// Columns of a section: count and gap in points.
    pub columns: Option<(u32, f32)>,
}

/// One level of a list style.
#[derive(Clone, Debug, Default)]
pub struct ListLevel {
    /// `1`, `a`, `A`, `i`, `I`, empty for none; `None` for a bullet.
    pub format: Option<String>,
    pub bullet: String,
    pub prefix: String,
    pub suffix: String,
    pub start: u32,
    /// Indent and the label's width, in points.
    pub indent: f32,
    pub label: f32,
    /// How many upper levels the label shows (`text:display-levels`).
    pub display: u32,
}

/// A page layout: size, margins, and header and footer heights, in points.
#[derive(Clone, Debug)]
pub struct PageLayout {
    pub width: f32,
    pub height: f32,
    pub margins: [f32; 4],
    pub landscape: bool,
    pub header: Option<f32>,
    pub footer: Option<f32>,
    pub columns: Option<(u32, f32)>,
    pub props: Props,
}

impl Default for PageLayout {
    fn default() -> Self {
        Self {
            width: 595.3,
            height: 841.9,
            margins: [56.7; 4],
            landscape: false,
            header: None,
            footer: None,
            columns: None,
            props: Props::default(),
        }
    }
}

/// Every style a document declares, named and automatic, with font faces, list styles,
/// data styles, page layouts, and master pages.
#[derive(Default)]
pub struct Styles {
    pub named: HashMap<(String, String), Style>,
    pub defaults: HashMap<String, Style>,
    pub fonts: HashMap<String, String>,
    pub lists: HashMap<String, Vec<ListLevel>>,
    /// Data style name to its Excel format code.
    pub data: HashMap<String, String>,
    pub layouts: HashMap<String, PageLayout>,
    /// Master page name to its page layout name.
    pub masters: HashMap<String, String>,
    /// Gradients by name: the `draw:gradient` attributes.
    pub gradients: HashMap<String, Props>,
    /// Fill pictures by name: their `xlink:href`.
    pub fill_images: HashMap<String, String>,
}

/// Every attribute of a property element.
fn props(xml: &Xml, node: NodeId) -> Props {
    xml.attrs(node)
        .into_iter()
        .map(|(name, ns, value)| {
            (
                (ns, crate::xml::local_name(name).to_owned()),
                value.into_owned(),
            )
        })
        .collect()
}

fn merge(into: &mut Props, from: &Props) {
    for (key, value) in from {
        into.insert(key.clone(), value.clone());
    }
}

impl Styles {
    /// Reads the style sections of one part.
    pub fn load(&mut self, xml: &Xml) {
        let root = xml.root();
        if let Some(faces) = xml.child(root, Ns::Office, "font-face-decls") {
            for face in xml.children(faces) {
                if let (Some(name), Some(family)) = (
                    xml.attr(face, Ns::Style, "name"),
                    xml.attr(face, Ns::Svg, "font-family"),
                ) {
                    self.fonts.insert(
                        name.into_owned(),
                        family.trim_matches(['\'', '"']).to_owned(),
                    );
                }
            }
        }
        for section in ["styles", "automatic-styles", "master-styles"] {
            let Some(list) = xml.child(root, Ns::Office, section) else {
                continue;
            };
            for node in xml.children(list) {
                self.load_one(xml, node);
            }
        }
    }

    fn load_one(&mut self, xml: &Xml, node: NodeId) {
        let name = xml.attr(node, Ns::Style, "name").map(|n| n.into_owned());
        match (xml.ns(node), xml.local(node)) {
            (Ns::Style, "style") | (Ns::Style, "default-style") => {
                let family = xml
                    .attr(node, Ns::Style, "family")
                    .map_or_else(String::new, |f| f.into_owned());
                let style = parse_style(xml, node);
                if xml.local(node) == "default-style" {
                    self.defaults.insert(family, style);
                } else if let Some(name) = name {
                    self.named.insert((family, name), style);
                }
            }
            (Ns::Text, "list-style") => {
                if let Some(name) = name {
                    self.lists.insert(name, parse_list(xml, node));
                }
            }
            (Ns::Text, "outline-style") => {
                self.lists
                    .insert(text::OUTLINE.into(), parse_list(xml, node));
            }
            (Ns::Style, "page-layout") => {
                if let Some(name) = name {
                    self.layouts.insert(name, parse_layout(xml, node));
                }
            }
            (Ns::Style, "master-page") => {
                if let (Some(name), Some(layout)) =
                    (name, xml.attr(node, Ns::Style, "page-layout-name"))
                {
                    self.masters.insert(name, layout.into_owned());
                }
            }
            (Ns::Draw, "gradient") => {
                if let Some(name) = xml.attr(node, Ns::Draw, "name") {
                    self.gradients.insert(name.into_owned(), props(xml, node));
                }
            }
            (Ns::Draw, "fill-image") => {
                if let (Some(name), Some(href)) = (
                    xml.attr(node, Ns::Draw, "name"),
                    xml.attr(node, Ns::Xlink, "href"),
                ) {
                    self.fill_images
                        .insert(name.into_owned(), href.into_owned());
                }
            }
            (Ns::Number, kind) if kind.ends_with("-style") => {
                if let Some(name) = name {
                    let code = data_style_code(xml, node, self);
                    self.data.insert(name, code);
                }
            }
            _ => {}
        }
    }

    /// The style `name` of `family` with every parent's properties under its own, and the
    /// family's default style under all.
    pub fn resolved(&self, family: &str, name: &str) -> Style {
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(name.to_owned());
        while let Some(at) = current {
            if !seen.insert(at.clone()) {
                break;
            }
            match self.named.get(&(family.to_owned(), at)) {
                Some(style) => {
                    chain.push(style);
                    current = style.parent.clone();
                }
                None => break,
            }
        }
        let mut out = self.defaults.get(family).cloned().unwrap_or_default();
        for style in chain.iter().rev() {
            merge(&mut out.text, &style.text);
            merge(&mut out.paragraph, &style.paragraph);
            merge(&mut out.cell, &style.cell);
            merge(&mut out.column, &style.column);
            merge(&mut out.row, &style.row);
            merge(&mut out.table, &style.table);
            merge(&mut out.graphic, &style.graphic);
            merge(&mut out.page, &style.page);
            merge(&mut out.section, &style.section);
            if style.master_page.is_some() {
                out.master_page.clone_from(&style.master_page);
            }
            if style.data_style.is_some() {
                out.data_style.clone_from(&style.data_style);
            }
            if style.list_style.is_some() {
                out.list_style.clone_from(&style.list_style);
            }
            if !style.tabs.is_empty() {
                out.tabs.clone_from(&style.tabs);
            }
            if style.columns.is_some() {
                out.columns = style.columns;
            }
        }
        if let Some(own) = chain.first() {
            out.parent.clone_from(&own.parent);
            out.display.clone_from(&own.display);
        }
        out
    }

    /// The font family a `style:font-name` names.
    pub fn font(&self, name: &str) -> String {
        self.fonts
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_owned())
    }

    /// The page layout of master page `name`, or of the first master page.
    pub fn layout(&self, master: Option<&str>) -> PageLayout {
        master
            .and_then(|m| self.masters.get(m))
            .or_else(|| self.masters.get("Standard"))
            .or_else(|| self.masters.get("Default"))
            .or_else(|| self.masters.values().next())
            .and_then(|layout| self.layouts.get(layout))
            .cloned()
            .unwrap_or_default()
    }
}

fn parse_style(xml: &Xml, node: NodeId) -> Style {
    let attr = |name: &str| xml.attr(node, Ns::Style, name).map(|v| v.into_owned());
    let mut style = Style {
        parent: attr("parent-style-name"),
        display: attr("display-name"),
        master_page: attr("master-page-name").filter(|m| !m.is_empty()),
        data_style: attr("data-style-name"),
        list_style: attr("list-style-name"),
        ..Style::default()
    };
    for child in xml.children(node) {
        let own = props(xml, child);
        match xml.local(child) {
            "text-properties" => style.text = own,
            "paragraph-properties" => {
                style.paragraph = own;
                if let Some(stops) = xml.child(child, Ns::Style, "tab-stops") {
                    for stop in xml.children(stops) {
                        let at = xml
                            .attr(stop, Ns::Style, "position")
                            .and_then(|p| length(&p))
                            .unwrap_or(0.0);
                        let kind = xml
                            .attr(stop, Ns::Style, "type")
                            .map_or_else(|| "left".to_owned(), |t| t.into_owned());
                        let leader = xml
                            .attr(stop, Ns::Style, "leader-text")
                            .or_else(|| {
                                xml.attr(stop, Ns::Style, "leader-style")
                                    .filter(|s| s != "none")
                                    .map(|_| ".".into())
                            })
                            .map(|l| l.into_owned());
                        style.tabs.push((at, kind, leader));
                    }
                }
            }
            "table-cell-properties" => style.cell = own,
            "table-column-properties" => style.column = own,
            "table-row-properties" => style.row = own,
            "table-properties" => style.table = own,
            "graphic-properties" => {
                style.graphic = own;
            }
            "drawing-page-properties" => style.page = own,
            "section-properties" => {
                style.section = own;
                style.columns = columns(xml, child);
            }
            _ => {}
        }
    }
    style
}

fn columns(xml: &Xml, props: NodeId) -> Option<(u32, f32)> {
    let columns = xml.child(props, Ns::Style, "columns")?;
    let count = xml
        .attr(columns, Ns::Fo, "column-count")
        .and_then(|c| c.parse::<u32>().ok())
        .filter(|c| *c > 1)?;
    let gap = xml
        .attr(columns, Ns::Fo, "column-gap")
        .and_then(|g| length(&g))
        .unwrap_or(18.0);
    Some((count, gap))
}

fn parse_list(xml: &Xml, node: NodeId) -> Vec<ListLevel> {
    let mut levels: Vec<ListLevel> = (0..10)
        .map(|i| ListLevel {
            format: None,
            bullet: "•".into(),
            start: 1,
            indent: 18.0 * (i as f32 + 1.0),
            label: 18.0,
            display: 1,
            ..ListLevel::default()
        })
        .collect();
    for level in xml.children(node) {
        let Some(index) = xml
            .attr(level, Ns::Text, "level")
            .and_then(|l| l.parse::<usize>().ok())
            .filter(|l| (1..=10).contains(l))
        else {
            continue;
        };
        let entry = &mut levels[index - 1];
        match xml.local(level) {
            "list-level-style-number" | "outline-level-style" => {
                entry.format = Some(
                    xml.attr(level, Ns::Style, "num-format")
                        .map_or_else(String::new, |f| f.into_owned()),
                );
                entry.prefix = xml
                    .attr(level, Ns::Style, "num-prefix")
                    .map_or_else(String::new, |p| p.into_owned());
                entry.suffix = xml
                    .attr(level, Ns::Style, "num-suffix")
                    .map_or_else(String::new, |s| s.into_owned());
                entry.start = xml
                    .attr(level, Ns::Text, "start-value")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
                entry.display = xml
                    .attr(level, Ns::Text, "display-levels")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1);
            }
            "list-level-style-bullet" => {
                entry.format = None;
                entry.bullet = xml
                    .attr(level, Ns::Text, "bullet-char")
                    .map_or_else(|| "•".into(), |b| b.into_owned());
            }
            _ => {
                entry.format = Some(String::new());
            }
        }
        if let Some(props) = xml.child(level, Ns::Style, "list-level-properties") {
            if let Some(alignment) = xml.child(props, Ns::Style, "list-level-label-alignment") {
                let margin = xml
                    .attr(alignment, Ns::Fo, "margin-left")
                    .and_then(|m| length(&m));
                let indent = xml
                    .attr(alignment, Ns::Fo, "text-indent")
                    .and_then(|m| length(&m));
                if let Some(margin) = margin {
                    entry.indent = margin;
                }
                if let Some(indent) = indent {
                    entry.label = -indent;
                }
            } else {
                let space = xml
                    .attr(props, Ns::Text, "space-before")
                    .and_then(|m| length(&m))
                    .unwrap_or(0.0);
                let width = xml
                    .attr(props, Ns::Text, "min-label-width")
                    .and_then(|m| length(&m))
                    .unwrap_or(18.0);
                entry.indent = space + width;
                entry.label = width;
            }
        }
    }
    levels
}

fn parse_layout(xml: &Xml, node: NodeId) -> PageLayout {
    let mut layout = PageLayout::default();
    if let Some(props) = xml.child(node, Ns::Style, "page-layout-properties") {
        let get = |ns: Ns, name: &str| xml.attr(props, ns, name).and_then(|v| length(&v));
        if let Some(w) = get(Ns::Fo, "page-width") {
            layout.width = w;
        }
        if let Some(h) = get(Ns::Fo, "page-height") {
            layout.height = h;
        }
        let all = get(Ns::Fo, "margin");
        for (index, side) in ["margin-top", "margin-right", "margin-bottom", "margin-left"]
            .iter()
            .enumerate()
        {
            if let Some(value) = get(Ns::Fo, side).or(all) {
                layout.margins[index] = value;
            }
        }
        layout.landscape = xml
            .attr(props, Ns::Style, "print-orientation")
            .is_some_and(|o| o == "landscape");
        layout.columns = columns(xml, props);
        layout.props = self::props(xml, props);
    }
    let height = |region: &str| {
        xml.child(node, Ns::Style, region)
            .and_then(|r| xml.child(r, Ns::Style, "header-footer-properties"))
            .map(|p| {
                let min = xml
                    .attr(p, Ns::Fo, "min-height")
                    .and_then(|v| length(&v))
                    .unwrap_or(0.0);
                let gap = xml
                    .attr(
                        p,
                        Ns::Fo,
                        if region == "header-style" {
                            "margin-bottom"
                        } else {
                            "margin-top"
                        },
                    )
                    .and_then(|v| length(&v))
                    .unwrap_or(0.0);
                min + gap
            })
    };
    layout.header = height("header-style");
    layout.footer = height("footer-style");
    layout
}

/// A length (`2.54cm`, `1in`, `12pt`, `10mm`, `1pc`, `720twip`, `96px`) in points.
pub fn length(text: &str) -> Option<f32> {
    let text = text.trim();
    let split = text
        .find(|c: char| c.is_ascii_alphabetic() || c == '%')
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f32 = number.trim().parse().ok()?;
    let factor = match unit.trim() {
        "pt" | "" => 1.0,
        "in" | "inch" => 72.0,
        "cm" => 72.0 / 2.54,
        "mm" => 72.0 / 25.4,
        "pc" => 12.0,
        "px" => 0.75,
        "twip" => 0.05,
        _ => return None,
    };
    Some(value * factor)
}

/// A colour `#rrggbb` as `RRGGBB`; `None` for `transparent` and anything else.
pub fn color(text: &str) -> Option<String> {
    let hex = text.trim().strip_prefix('#')?;
    (hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| hex.to_ascii_uppercase())
}

/// A border (`0.5pt solid #000000`): width in points, style, colour.
pub fn border(text: &str) -> Option<(f32, String, String)> {
    let mut width = 0.75;
    let mut style = String::from("solid");
    let mut color = String::from("000000");
    for part in text.split_whitespace() {
        if let Some(c) = self::color(part) {
            color = c;
        } else if let Some(w) = length(part) {
            width = w;
        } else {
            style = part.to_owned();
        }
    }
    (style != "none" && style != "hidden").then_some((width, style, color))
}

/// The Excel number format code an OpenDocument data style describes.
fn data_style_code(xml: &Xml, node: NodeId, styles: &Styles) -> String {
    let mut section = String::new();
    for child in xml.children(node) {
        let attr = |name: &str| xml.attr(child, Ns::Number, name);
        let long = attr("style").is_some_and(|s| s == "long");
        match xml.local(child) {
            "number" | "scientific-number" | "fraction" => {
                let decimals = attr("decimal-places")
                    .and_then(|d| d.parse::<usize>().ok())
                    .unwrap_or(0);
                let min = attr("min-integer-digits")
                    .and_then(|d| d.parse::<usize>().ok())
                    .unwrap_or(1);
                let grouping = attr("grouping").is_some_and(|g| g == "true");
                // An Excel format code holds at most 255 characters; one that needs more
                // cannot be carried over.
                if [decimals, min].iter().any(|&n| n > 255) {
                    return "General".into();
                }
                let mut integer = "0".repeat(min.max(1));
                if grouping {
                    integer = format!("#,##{}", "0".repeat(min.max(1)));
                }
                section.push_str(&integer);
                if xml.local(child) == "fraction" {
                    let digits = attr("min-denominator-digits")
                        .and_then(|d| d.parse::<usize>().ok())
                        .unwrap_or(1);
                    if digits > 255 {
                        return "General".into();
                    }
                    section = format!("# {}/{}", "?".repeat(digits), "?".repeat(digits));
                    continue;
                }
                if decimals > 0 {
                    section.push('.');
                    section.push_str(&"0".repeat(decimals));
                }
                if xml.local(child) == "scientific-number" {
                    let exp = attr("min-exponent-digits")
                        .and_then(|d| d.parse::<usize>().ok())
                        .unwrap_or(2);
                    if exp > 255 {
                        return "General".into();
                    }
                    section.push_str(&format!("E+{}", "0".repeat(exp)));
                }
            }
            "text" => {
                let literal = xml.text(child);
                // A percentage style's `%` scales the value: it stays a format token.
                let percentage = xml.local(node) == "percentage-style";
                for (index, piece) in literal.split('%').enumerate() {
                    if index > 0 {
                        if percentage {
                            section.push('%');
                        } else {
                            section.push_str("\"%\"");
                        }
                    }
                    if !piece.is_empty() {
                        section.push('"');
                        section.push_str(&piece.replace('"', "\\\""));
                        section.push('"');
                    }
                }
            }
            "currency-symbol" => {
                let symbol = xml.text(child);
                section.push_str(&format!("\"{symbol}\""));
            }
            "day" => section.push_str(if long { "dd" } else { "d" }),
            "month" => {
                let textual = attr("textual").is_some_and(|t| t == "true");
                section.push_str(match (textual, long) {
                    (true, true) => "mmmm",
                    (true, false) => "mmm",
                    (false, true) => "mm",
                    (false, false) => "m",
                });
            }
            "year" => section.push_str(if long { "yyyy" } else { "yy" }),
            "day-of-week" => section.push_str(if long { "dddd" } else { "ddd" }),
            "hours" => {
                let elapsed = xml
                    .attr(node, Ns::Number, "truncate-on-overflow")
                    .is_some_and(|t| t == "false");
                section.push_str(match (elapsed, long) {
                    (true, _) => "[h]",
                    (false, true) => "hh",
                    (false, false) => "h",
                });
            }
            "minutes" => section.push_str(if long { "mm" } else { "m" }),
            "seconds" => {
                section.push_str(if long { "ss" } else { "s" });
                let decimals = attr("decimal-places")
                    .and_then(|d| d.parse::<usize>().ok())
                    .unwrap_or(0);
                if decimals > 255 {
                    return "General".into();
                }
                if decimals > 0 {
                    section.push('.');
                    section.push_str(&"0".repeat(decimals));
                }
            }
            "am-pm" => section.push_str("AM/PM"),
            "boolean" => section.push_str("\"TRUE\";\"TRUE\";\"FALSE\""),
            "text-content" => section.push('@'),
            _ => {}
        }
    }
    if xml.local(node) == "percentage-style" && !section.contains('%') {
        section.push('%');
    }
    let color = xml
        .child(node, Ns::Style, "text-properties")
        .and_then(|p| xml.attr(p, Ns::Fo, "color"))
        .and_then(|c| color(&c))
        .map(|c| match c.as_str() {
            "FF0000" => "[Red]".to_owned(),
            "0000FF" => "[Blue]".to_owned(),
            "00FF00" => "[Green]".to_owned(),
            _ => String::new(),
        })
        .unwrap_or_default();
    let own = format!("{color}{section}");
    // Mapped styles: `value()>=0` and the like pick other sections.
    let mut positive = None;
    let mut negative = None;
    for map in xml.children(node).filter(|&c| xml.local(c) == "map") {
        let condition = xml
            .attr(map, Ns::Style, "condition")
            .map(|c| c.replace(' ', ""));
        let Some(target) = xml
            .attr(map, Ns::Style, "apply-style-name")
            .and_then(|n| styles.data.get(n.as_ref()).cloned())
        else {
            continue;
        };
        match condition.as_deref() {
            Some("value()>=0") | Some("value()>0") => positive = Some(target),
            Some("value()<0") => negative = Some(target),
            _ => {}
        }
    }
    match (positive, negative) {
        (Some(p), _) => format!("{p};{own}"),
        (None, Some(n)) => format!("{own};{n}"),
        (None, None) if own.is_empty() => "General".into(),
        (None, None) => own,
    }
}

/// The meta part's title, author, subject, and keywords as `docProps/core.xml`.
pub fn core_properties(package: &Package) -> Option<String> {
    let meta = package.xml("meta.xml").ok()?;
    let block = meta.child(meta.root(), Ns::Office, "meta")?;
    let field = |ns: Ns, name: &str| {
        meta.child(block, ns, name)
            .map(|n| crate::edit::escape(meta.text(n).trim()))
            .unwrap_or_default()
    };
    let title = field(Ns::Dc, "title");
    let creator = field(Ns::Dc, "creator");
    let subject = field(Ns::Dc, "subject");
    let keywords: Vec<String> = meta
        .children_named(block, Ns::Other, "keyword")
        .map(|k| crate::edit::escape(meta.text(k).trim()))
        .collect();
    Some(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\"><dc:title>{title}</dc:title><dc:creator>{creator}</dc:creator><dc:subject>{subject}</dc:subject><cp:keywords>{}</cp:keywords></cp:coreProperties>",
        keywords.join(", ")
    ))
}

/// A picture of the package by its `xlink:href`: bytes and extension.
pub fn picture(package: &Package, href: &str) -> Option<(Vec<u8>, &'static str)> {
    let name = href.trim_start_matches("./");
    if name.contains("://") {
        return None;
    }
    let bytes = package.read(name).ok()?;
    let extension = match pdf_codec::detect_format(&bytes) {
        Some(pdf_codec::ImageFormat::Png) => "png",
        Some(pdf_codec::ImageFormat::Jpeg) => "jpeg",
        Some(pdf_codec::ImageFormat::Gif) => "gif",
        Some(pdf_codec::ImageFormat::Bmp) => "bmp",
        Some(pdf_codec::ImageFormat::Tiff) => "tiff",
        _ if is_svg(&bytes) => "svg",
        _ => return None,
    };
    Some((bytes, extension))
}

fn is_svg(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(4096)];
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    (text.starts_with("<?xml") || text.starts_with("<svg") || text.starts_with("<!--"))
        && text.contains("<svg")
}

/// The first picture of a frame that can be drawn: frames list a vector original before
/// its bitmap fallback.
pub fn frame_picture(
    package: &Package,
    xml: &Xml,
    frame: NodeId,
) -> Option<(Vec<u8>, &'static str)> {
    xml.children_named(frame, Ns::Draw, "image")
        .filter_map(|image| xml.attr(image, Ns::Xlink, "href"))
        .find_map(|href| picture(package, &href))
}

/// The picture types converted packages hold.
pub const IMAGE_TYPES: [&str; 6] = ["png", "jpeg", "gif", "bmp", "tiff", "svg"];

pub fn image_type(extension: &str) -> &'static str {
    match extension {
        "png" => "image/png",
        "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        _ => "image/tiff",
    }
}
