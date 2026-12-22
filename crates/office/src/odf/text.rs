//! OpenDocument text (`.odt`) read as a Word document: paragraph and text styles as Word
//! styles, lists as numbering, tables, notes, links, bookmarks, fields, pictures, text
//! boxes and shapes, sections with columns, and master pages as sections with their
//! headers and footers.

use std::collections::HashMap;

use goat_common::GoatError;

use crate::edit::{escape, escape_attr};
use crate::package::{Package, Writer};
use crate::report::Warnings;
use crate::xml::{NodeId, Ns, Xml};

use super::draw::{self, emu};
use super::{ListLevel, PageLayout, Props, Styles, border, color, length};

const W: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NAMESPACES: &str = "xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\" xmlns:wps=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\"";

/// The list style name the document's outline numbering is kept under.
pub const OUTLINE: &str = "\u{0}outline";

fn twips(points: f32) -> i64 {
    (points * 20.0).round() as i64
}

/// A part being written: its relationships.
#[derive(Default)]
struct Part {
    rels: Vec<(String, String, String, bool)>,
}

impl Part {
    fn rel(&mut self, kind: &str, target: &str, external: bool) -> String {
        if let Some((id, ..)) = self
            .rels
            .iter()
            .find(|(_, k, t, e)| k == kind && t == target && *e == external)
        {
            return id.clone();
        }
        let id = format!("rId{}", self.rels.len() + 1);
        self.rels
            .push((id.clone(), kind.to_owned(), target.to_owned(), external));
        id
    }

    fn xml(&self) -> String {
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        );
        for (id, kind, target, external) in &self.rels {
            let mode = if *external {
                " TargetMode=\"External\""
            } else {
                ""
            };
            out.push_str(&format!(
                "<Relationship Id=\"{id}\" Type=\"{REL}/{kind}\" Target=\"{}\"{mode}/>",
                escape_attr(target)
            ));
        }
        out + "</Relationships>"
    }
}

/// A list run: the Word numbering instance and how deep the current item is.
struct ListState {
    num: usize,
    level: usize,
    header: bool,
}

struct Converter<'a> {
    package: &'a Package,
    styles: &'a Styles,
    warnings: &'a mut Warnings,
    /// Word style ids by OpenDocument paragraph style name.
    ids: HashMap<String, String>,
    /// Abstract numbering definitions and their instances (abstract index, start).
    abstracts: Vec<String>,
    abstract_of: HashMap<String, usize>,
    nums: Vec<(usize, Option<u32>)>,
    last_num: HashMap<String, usize>,
    media: Vec<(String, Vec<u8>)>,
    footnotes: Vec<String>,
    endnotes: Vec<String>,
    next_note: u32,
    next_id: u32,
    lists: Vec<ListState>,
    /// The master page of the current section and the section XML of finished ones.
    master: Option<String>,
    headers: Vec<(String, String)>,
    header_refs: HashMap<String, String>,
    /// The relationships of the part being written.
    part: Part,
    /// The width the current container gives its content, in points.
    width: f32,
}

pub fn convert(
    package: &Package,
    content: &Xml,
    styles: &Styles,
    warnings: &mut Warnings,
) -> Result<Vec<u8>, GoatError> {
    let mut converter = Converter {
        package,
        styles,
        warnings,
        ids: HashMap::new(),
        abstracts: Vec::new(),
        abstract_of: HashMap::new(),
        nums: Vec::new(),
        last_num: HashMap::new(),
        media: Vec::new(),
        footnotes: Vec::new(),
        endnotes: Vec::new(),
        next_note: 1,
        next_id: 1,
        lists: Vec::new(),
        master: None,
        headers: Vec::new(),
        header_refs: HashMap::new(),
        part: Part::default(),
        width: 0.0,
    };
    let styles_part = converter.word_styles();
    let text = content
        .child(content.root(), Ns::Office, "body")
        .and_then(|b| content.child(b, Ns::Office, "text"))
        .ok_or_else(|| GoatError::message("the OpenDocument text has no body"))?;
    // The first paragraph's master page sets the first section's page.
    converter.master = first_master(content, text, styles);
    let layout = styles.layout(converter.master.as_deref());
    converter.width = (layout.width - layout.margins[1] - layout.margins[3]).max(1.0);
    let mut body = String::new();
    converter.blocks(content, text, &mut body)?;
    // Headers and footers of the master pages the sections use.
    let mut document_part = std::mem::take(&mut converter.part);
    let final_section = converter.section_properties(&mut document_part, None)?;
    body.push_str(&final_section);
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:document {NAMESPACES}><w:body>{body}</w:body></w:document>"
    );
    let mut zip = Writer::new();
    let mut overrides = vec![
        (
            "word/document.xml".to_owned(),
            "wordprocessingml.document.main+xml",
        ),
        ("word/styles.xml".to_owned(), "wordprocessingml.styles+xml"),
    ];
    document_part.rel("styles", "styles.xml", false);
    if !converter.abstracts.is_empty() {
        document_part.rel("numbering", "numbering.xml", false);
        overrides.push((
            "word/numbering.xml".into(),
            "wordprocessingml.numbering+xml",
        ));
    }
    if !converter.footnotes.is_empty() {
        document_part.rel("footnotes", "footnotes.xml", false);
        overrides.push((
            "word/footnotes.xml".into(),
            "wordprocessingml.footnotes+xml",
        ));
    }
    if !converter.endnotes.is_empty() {
        document_part.rel("endnotes", "endnotes.xml", false);
        overrides.push(("word/endnotes.xml".into(), "wordprocessingml.endnotes+xml"));
    }
    for (name, _) in converter
        .headers
        .iter()
        .filter(|(name, _)| !name.starts_with("_rels/"))
    {
        let kind = if name.starts_with("header") {
            "wordprocessingml.header+xml"
        } else {
            "wordprocessingml.footer+xml"
        };
        overrides.push((format!("word/{name}"), kind));
    }
    let core = super::core_properties(package);
    if core.is_some() {
        overrides.push(("docProps/core.xml".into(), "package.core-properties+xml"));
    }
    let mut types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>",
    );
    for extension in super::IMAGE_TYPES {
        types.push_str(&format!(
            "<Default Extension=\"{extension}\" ContentType=\"{}\"/>",
            super::image_type(extension)
        ));
    }
    for (part, kind) in &overrides {
        let kind = if kind.starts_with("package.") {
            format!("application/vnd.openxmlformats-{kind}")
        } else {
            format!("application/vnd.openxmlformats-officedocument.{kind}")
        };
        types.push_str(&format!(
            "<Override PartName=\"/{part}\" ContentType=\"{kind}\"/>"
        ));
    }
    types.push_str("</Types>");
    zip.add("[Content_Types].xml", types.as_bytes());
    zip.add(
        "_rels/.rels",
        package_relationships("word/document.xml", core.is_some()).as_bytes(),
    );
    if let Some(core) = &core {
        zip.add("docProps/core.xml", core.as_bytes());
    }
    zip.add("word/document.xml", document.as_bytes());
    zip.add(
        "word/_rels/document.xml.rels",
        document_part.xml().as_bytes(),
    );
    zip.add("word/styles.xml", styles_part.as_bytes());
    if !converter.abstracts.is_empty() {
        zip.add("word/numbering.xml", converter.numbering().as_bytes());
    }
    for (name, list) in [
        ("footnotes", &converter.footnotes),
        ("endnotes", &converter.endnotes),
    ] {
        if list.is_empty() {
            continue;
        }
        let element = &name[..name.len() - 1];
        let mut xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:{name} {NAMESPACES}><w:{element} w:type=\"separator\" w:id=\"-1\"><w:p><w:r><w:separator/></w:r></w:p></w:{element}><w:{element} w:type=\"continuationSeparator\" w:id=\"0\"><w:p><w:r><w:continuationSeparator/></w:r></w:p></w:{element}>"
        );
        for note in list {
            xml.push_str(note);
        }
        xml.push_str(&format!("</w:{name}>"));
        zip.add(&format!("word/{name}.xml"), xml.as_bytes());
    }
    for (name, xml) in &converter.headers {
        zip.add(&format!("word/{name}"), xml.as_bytes());
    }
    for (name, bytes) in &converter.media {
        zip.add(&format!("word/{name}"), bytes);
    }
    Ok(zip.finish())
}

/// The master page the first paragraph or table asks for.
fn first_master(xml: &Xml, text: NodeId, styles: &Styles) -> Option<String> {
    for child in xml.children(text) {
        let (family, attr) = match xml.local(child) {
            "p" | "h" => ("paragraph", Ns::Text),
            "table" => ("table", Ns::Table),
            "sequence-decls" | "variable-decls" | "tracked-changes" | "forms"
            | "user-field-decls" => continue,
            _ => return None,
        };
        return xml
            .attr(child, attr, "style-name")
            .and_then(|name| styles.resolved(family, &name).master_page);
    }
    None
}

impl Converter<'_> {
    /// Word styles for every OpenDocument paragraph style, each with its parents'
    /// properties resolved, and document defaults from the default paragraph style.
    fn word_styles(&mut self) -> String {
        let mut out = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:styles xmlns:w=\"{W}\">"
        );
        let defaults = self
            .styles
            .defaults
            .get("paragraph")
            .cloned()
            .unwrap_or_default();
        out.push_str(&format!(
            "<w:docDefaults><w:rPrDefault><w:rPr>{}</w:rPr></w:rPrDefault><w:pPrDefault><w:pPr>{}</w:pPr></w:pPrDefault></w:docDefaults>",
            run_properties(self.styles, &defaults.text),
            paragraph_properties(&defaults.paragraph, &[])
        ));
        out.push_str("<w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/></w:style>");
        let mut names: Vec<&String> = self
            .styles
            .named
            .keys()
            .filter(|(family, _)| family == "paragraph")
            .map(|(_, name)| name)
            .collect();
        names.sort();
        let mut taken: std::collections::HashSet<String> = ["Normal".to_owned()].into();
        for name in names {
            let mut id: String = name.chars().filter(char::is_ascii_alphanumeric).collect();
            if id.is_empty() || !taken.insert(id.clone()) {
                id = format!("S{}", taken.len());
                taken.insert(id.clone());
            }
            self.ids.insert(name.clone(), id.clone());
            let style = self.styles.resolved("paragraph", name);
            let display = style
                .display
                .clone()
                .unwrap_or_else(|| name.replace("_20_", " "));
            out.push_str(&format!(
                "<w:style w:type=\"paragraph\" w:customStyle=\"1\" w:styleId=\"{id}\"><w:name w:val=\"{}\"/><w:pPr>{}</w:pPr><w:rPr>{}</w:rPr></w:style>",
                escape_attr(&display),
                paragraph_properties(&style.paragraph, &style.tabs),
                run_properties(self.styles, &style.text)
            ));
        }
        out.push_str("</w:styles>");
        out
    }

    fn numbering(&self) -> String {
        let mut out = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:numbering xmlns:w=\"{W}\">"
        );
        for (index, levels) in self.abstracts.iter().enumerate() {
            out.push_str(&format!(
                "<w:abstractNum w:abstractNumId=\"{index}\">{levels}</w:abstractNum>"
            ));
        }
        for (index, (abstract_id, start)) in self.nums.iter().enumerate() {
            let restart = start
                .map(|s| format!("<w:lvlOverride w:ilvl=\"0\"><w:startOverride w:val=\"{s}\"/></w:lvlOverride>"))
                .unwrap_or_default();
            out.push_str(&format!(
                "<w:num w:numId=\"{}\"><w:abstractNumId w:val=\"{abstract_id}\"/>{restart}</w:num>",
                index + 1
            ));
        }
        out + "</w:numbering>"
    }

    /// The abstract numbering of list style `name`.
    fn abstract_for(&mut self, name: &str) -> usize {
        if let Some(index) = self.abstract_of.get(name) {
            return *index;
        }
        let levels = self.styles.lists.get(name).cloned().unwrap_or_else(|| {
            (0..10)
                .map(|i| ListLevel {
                    format: None,
                    bullet: "•".into(),
                    start: 1,
                    indent: 18.0 * (i as f32 + 1.0),
                    label: 18.0,
                    display: 1,
                    ..ListLevel::default()
                })
                .collect()
        });
        let mut xml = String::new();
        for (index, level) in levels.iter().enumerate().take(9) {
            let (format, text) = match &level.format {
                None => ("bullet".to_owned(), escape_attr(&level.bullet)),
                Some(format) => {
                    let format = match format.as_str() {
                        "1" => "decimal",
                        "a" => "lowerLetter",
                        "A" => "upperLetter",
                        "i" => "lowerRoman",
                        "I" => "upperRoman",
                        _ => "none",
                    };
                    let first = (index + 1).saturating_sub(level.display.max(1) as usize);
                    let numbers: Vec<String> =
                        (first..=index).map(|l| format!("%{}", l + 1)).collect();
                    (
                        format.to_owned(),
                        escape_attr(&format!(
                            "{}{}{}",
                            level.prefix,
                            numbers.join("."),
                            level.suffix
                        )),
                    )
                }
            };
            xml.push_str(&format!(
                "<w:lvl w:ilvl=\"{index}\"><w:start w:val=\"{}\"/><w:numFmt w:val=\"{format}\"/><w:lvlText w:val=\"{text}\"/><w:lvlJc w:val=\"left\"/><w:pPr><w:ind w:left=\"{}\" w:hanging=\"{}\"/></w:pPr></w:lvl>",
                level.start,
                twips(level.indent),
                twips(level.label)
            ));
        }
        self.abstracts.push(xml);
        let index = self.abstracts.len() - 1;
        self.abstract_of.insert(name.to_owned(), index);
        index
    }

    /// Block content of `node` into `out`.
    fn blocks(&mut self, xml: &Xml, node: NodeId, out: &mut String) -> Result<(), GoatError> {
        for child in xml.children(node) {
            if pdf_host::stack::check().is_err() {
                self.warnings
                    .note("content nested too deeply to read was left out");
                return Ok(());
            }
            match (xml.ns(child), xml.local(child)) {
                (Ns::Text, "p") => out.push_str(&self.paragraph(xml, child, None)?),
                (Ns::Text, "h") => {
                    let level = xml
                        .attr(child, Ns::Text, "outline-level")
                        .and_then(|l| l.parse::<u32>().ok())
                        .unwrap_or(1);
                    out.push_str(&self.paragraph(xml, child, Some(level))?);
                }
                (Ns::Text, "list") => self.list(xml, child, out)?,
                (Ns::Table, "table") => out.push_str(&self.table(xml, child)?),
                (Ns::Text, "section") => self.section(xml, child, out)?,
                (Ns::Text, "table-of-content")
                | (Ns::Text, "alphabetical-index")
                | (Ns::Text, "illustration-index")
                | (Ns::Text, "table-index")
                | (Ns::Text, "object-index")
                | (Ns::Text, "user-index")
                | (Ns::Text, "bibliography") => {
                    if let Some(body) = xml.child(child, Ns::Text, "index-body") {
                        self.blocks(xml, body, out)?;
                    }
                }
                (Ns::Text, "index-title") | (Ns::Text, "soft-page-break") => {
                    self.blocks(xml, child, out)?;
                }
                (Ns::Draw, _) => {
                    // A drawing anchored to the page: in a paragraph of its own.
                    let mut runs = String::new();
                    self.drawing(xml, child, &mut runs)?;
                    out.push_str(&format!("<w:p>{runs}</w:p>"));
                }
                (Ns::Text, "sequence-decls")
                | (Ns::Text, "variable-decls")
                | (Ns::Text, "user-field-decls")
                | (Ns::Text, "tracked-changes")
                | (Ns::Office, "forms") => {}
                _ => self.blocks(xml, child, out)?,
            }
        }
        Ok(())
    }

    fn list(&mut self, xml: &Xml, node: NodeId, out: &mut String) -> Result<(), GoatError> {
        let style = xml
            .attr(node, Ns::Text, "style-name")
            .map(|s| s.into_owned());
        // A nested list continues its outer list's numbering one level down.
        let depth = self.lists.len();
        let num = if depth > 0 {
            self.lists[depth - 1].num
        } else {
            let style_name = style.clone().unwrap_or_default();
            let continues = xml
                .attr(node, Ns::Text, "continue-numbering")
                .is_some_and(|c| c == "true")
                || xml.attr(node, Ns::Text, "continue-list").is_some();
            match (continues, self.last_num.get(&style_name)) {
                (true, Some(&num)) => num,
                _ => {
                    let abstract_id = self.abstract_for(&style_name);
                    let start = self
                        .styles
                        .lists
                        .get(&style_name)
                        .and_then(|levels| levels.first())
                        .map(|l| l.start);
                    self.nums.push((abstract_id, start));
                    let num = self.nums.len();
                    self.last_num.insert(style_name, num);
                    num
                }
            }
        };
        for item in xml.children(node) {
            let header = xml.local(item) == "list-header";
            if !matches!(xml.local(item), "list-item" | "list-header") {
                continue;
            }
            self.lists.push(ListState {
                num,
                level: depth,
                header,
            });
            let result = self.blocks(xml, item, out);
            self.lists.pop();
            result?;
        }
        Ok(())
    }

    fn section(&mut self, xml: &Xml, node: NodeId, out: &mut String) -> Result<(), GoatError> {
        let columns = xml
            .attr(node, Ns::Text, "style-name")
            .and_then(|name| self.styles.resolved("section", &name).columns);
        let Some((count, gap)) = columns else {
            return self.blocks(xml, node, out);
        };
        // The content before ends a section of its own, so the columns start here.
        let mut part = std::mem::take(&mut self.part);
        let before = self.section_properties(&mut part, Some(("continuous", None)))?;
        self.part = part;
        out.push_str(&format!("<w:p><w:pPr>{before}</w:pPr></w:p>"));
        self.blocks(xml, node, out)?;
        let mut part = std::mem::take(&mut self.part);
        let after = self.section_properties(&mut part, Some(("continuous", Some((count, gap)))))?;
        self.part = part;
        out.push_str(&format!("<w:p><w:pPr>{after}</w:pPr></w:p>"));
        Ok(())
    }

    /// Section properties for the current master page: page size and margins, columns,
    /// and its headers and footers, made on first use.
    fn section_properties(
        &mut self,
        part: &mut Part,
        break_kind: Option<(&str, Option<(u32, f32)>)>,
    ) -> Result<String, GoatError> {
        let layout = self.styles.layout(self.master.as_deref());
        let refs = self.header_parts(part)?;
        let PageLayout {
            width,
            height,
            margins: [top, right, bottom, left],
            landscape,
            header,
            footer,
            columns,
            ..
        } = layout;
        let (kind, columns) = match break_kind {
            Some((kind, cols)) => (Some(kind), cols.or(columns)),
            None => (None, columns),
        };
        let kind = kind
            .map(|k| format!("<w:type w:val=\"{k}\"/>"))
            .unwrap_or_default();
        let orient = if landscape {
            " w:orient=\"landscape\""
        } else {
            ""
        };
        // OpenDocument headers sit inside the margin; Word's margin is below the header.
        let top_margin = top + header.unwrap_or(0.0);
        let bottom_margin = bottom + footer.unwrap_or(0.0);
        let cols = match columns {
            Some((count, gap)) => format!("<w:cols w:num=\"{count}\" w:space=\"{}\"/>", twips(gap)),
            None => String::new(),
        };
        Ok(format!(
            "<w:sectPr>{refs}{kind}<w:pgSz w:w=\"{}\" w:h=\"{}\"{orient}/><w:pgMar w:top=\"{}\" w:right=\"{}\" w:bottom=\"{}\" w:left=\"{}\" w:header=\"{}\" w:footer=\"{}\" w:gutter=\"0\"/>{cols}</w:sectPr>",
            twips(width),
            twips(height),
            twips(top_margin),
            twips(right),
            twips(bottom_margin),
            twips(left),
            twips(top),
            twips(bottom)
        ))
    }

    /// Header and footer references for the current master page, writing its parts the
    /// first time.
    fn header_parts(&mut self, part: &mut Part) -> Result<String, GoatError> {
        let master = self.master.clone().unwrap_or_else(|| "Standard".into());
        if let Some(refs) = self.header_refs.get(&master) {
            let refs = refs.clone();
            return Ok(self.reference_xml(&refs, part));
        }
        let Ok(styles_xml) = self.package.xml("styles.xml") else {
            return Ok(String::new());
        };
        let Some(masters) = styles_xml.child(styles_xml.root(), Ns::Office, "master-styles") else {
            return Ok(String::new());
        };
        let Some(page) = styles_xml
            .children(masters)
            .find(|&m| styles_xml.attr(m, Ns::Style, "name").as_deref() == Some(master.as_str()))
            .or_else(|| styles_xml.children(masters).next())
        else {
            return Ok(String::new());
        };
        let mut list = Vec::new();
        for (element, word, kind) in [
            ("header", "header", "default"),
            ("footer", "footer", "default"),
            ("header-left", "header", "even"),
            ("footer-left", "footer", "even"),
            ("header-first", "header", "first"),
            ("footer-first", "footer", "first"),
        ] {
            let Some(region) = styles_xml.child(page, Ns::Style, element) else {
                continue;
            };
            if styles_xml
                .attr(region, Ns::Style, "display")
                .is_some_and(|d| d == "false")
            {
                continue;
            }
            let saved = std::mem::take(&mut self.part);
            let mut content = String::new();
            self.blocks(&styles_xml, region, &mut content)?;
            let region_part = std::mem::replace(&mut self.part, saved);
            if content.is_empty() {
                content.push_str("<w:p/>");
            }
            let name = format!("{word}{}.xml", self.headers.len() + 1);
            let tag = if word == "header" { "hdr" } else { "ftr" };
            self.headers.push((
                name.clone(),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:{tag} {NAMESPACES}>{content}</w:{tag}>"
                ),
            ));
            if !region_part.rels.is_empty() {
                let rels_name = format!("_rels/{name}.rels");
                self.headers.push((rels_name, region_part.xml()));
            }
            list.push(format!("{word}|{kind}|{name}"));
        }
        let refs = list.join(";");
        self.header_refs.insert(master, refs.clone());
        Ok(self.reference_xml(&refs, part))
    }

    fn reference_xml(&self, refs: &str, part: &mut Part) -> String {
        let mut out = String::new();
        let mut first = false;
        for entry in refs.split(';').filter(|e| !e.is_empty()) {
            let mut fields = entry.split('|');
            let (Some(word), Some(kind), Some(name)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let id = part.rel(word, name, false);
            out.push_str(&format!(
                "<w:{word}Reference w:type=\"{kind}\" r:id=\"{id}\"/>"
            ));
            first |= kind == "first";
        }
        if first {
            out.push_str("<w:titlePg/>");
        }
        out
    }

    /// A paragraph or heading.
    fn paragraph(
        &mut self,
        xml: &Xml,
        node: NodeId,
        heading: Option<u32>,
    ) -> Result<String, GoatError> {
        let style_name = xml
            .attr(node, Ns::Text, "style-name")
            .map(|s| s.into_owned());
        let mut ppr = String::new();
        let mut break_before = String::new();
        if let Some(name) = &style_name {
            let resolved = self.styles.resolved("paragraph", name);
            // A new master page starts a new section.
            if let Some(master) = resolved.master_page.clone()
                && self.master.as_deref() != Some(master.as_str())
                && self.lists.is_empty()
            {
                let mut part = std::mem::take(&mut self.part);
                let previous = self.section_properties(&mut part, None)?;
                self.part = part;
                break_before = format!("<w:p><w:pPr>{previous}</w:pPr></w:p>");
                self.master = Some(master);
            }
            if let Some(id) = self.ids.get(name) {
                ppr.push_str(&format!("<w:pStyle w:val=\"{id}\"/>"));
            }
        }
        if let Some(list) = self.lists.last() {
            if !list.header {
                ppr.push_str(&format!(
                    "<w:numPr><w:ilvl w:val=\"{}\"/><w:numId w:val=\"{}\"/></w:numPr>",
                    list.level.min(8),
                    list.num
                ));
            }
        } else if let Some(level) = heading
            && self
                .styles
                .lists
                .get(OUTLINE)
                .and_then(|levels| levels.get(level.saturating_sub(1) as usize))
                .is_some_and(|l| l.format.as_deref().is_some_and(|f| !f.is_empty()))
        {
            // Headings numbered by the document's outline numbering.
            let num = match self.last_num.get(OUTLINE) {
                Some(&num) => num,
                None => {
                    let abstract_id = self.abstract_for(OUTLINE);
                    self.nums.push((abstract_id, None));
                    self.last_num.insert(OUTLINE.into(), self.nums.len());
                    self.nums.len()
                }
            };
            ppr.push_str(&format!(
                "<w:numPr><w:ilvl w:val=\"{}\"/><w:numId w:val=\"{num}\"/></w:numPr>",
                level.saturating_sub(1).min(8)
            ));
        }
        if let Some(level) = heading {
            ppr.push_str(&format!(
                "<w:outlineLvl w:val=\"{}\"/>",
                level.saturating_sub(1).min(8)
            ));
        }
        let mut runs = String::new();
        let mut space = true;
        self.inline(xml, node, &Props::new(), &mut runs, &mut space)?;
        let ppr = if ppr.is_empty() {
            String::new()
        } else {
            format!("<w:pPr>{ppr}</w:pPr>")
        };
        Ok(format!("{break_before}<w:p>{ppr}{runs}</w:p>"))
    }

    fn run(&self, props: &Props, inner: &str) -> String {
        let rpr = run_properties(self.styles, props);
        if rpr.is_empty() {
            format!("<w:r>{inner}</w:r>")
        } else {
            format!("<w:r><w:rPr>{rpr}</w:rPr>{inner}</w:r>")
        }
    }

    /// The runs of a paragraph's inline content.
    fn inline(
        &mut self,
        xml: &Xml,
        node: NodeId,
        props: &Props,
        out: &mut String,
        space: &mut bool,
    ) -> Result<(), GoatError> {
        for child in xml.nodes(node) {
            if !xml.is_element(child) {
                if let Some(text) = xml.node_text(child) {
                    let collapsed = draw::collapse(&text, space);
                    if !collapsed.is_empty() {
                        let t = format!("<w:t xml:space=\"preserve\">{}</w:t>", escape(&collapsed));
                        out.push_str(&self.run(props, &t));
                    }
                }
                continue;
            }
            match (xml.ns(child), xml.local(child)) {
                (Ns::Text, "span") => {
                    let mut inner = props.clone();
                    if let Some(name) = xml.attr(child, Ns::Text, "style-name") {
                        super::merge(&mut inner, &self.styles.resolved("text", &name).text);
                    }
                    self.inline(xml, child, &inner, out, space)?;
                }
                (Ns::Text, "s") => {
                    let count = xml
                        .attr(child, Ns::Text, "c")
                        .and_then(|c| c.parse::<usize>().ok())
                        .unwrap_or(1);
                    let t = format!("<w:t xml:space=\"preserve\">{}</w:t>", " ".repeat(count));
                    out.push_str(&self.run(props, &t));
                    *space = true;
                }
                (Ns::Text, "tab") => {
                    out.push_str(&self.run(props, "<w:tab/>"));
                    *space = false;
                }
                (Ns::Text, "line-break") => {
                    out.push_str(&self.run(props, "<w:br/>"));
                    *space = true;
                }
                (Ns::Text, "a") => {
                    let href = xml
                        .attr(child, Ns::Xlink, "href")
                        .map(|h| h.into_owned())
                        .unwrap_or_default();
                    let mut inner = String::new();
                    let mut link_props = props.clone();
                    if let Some(name) = xml.attr(child, Ns::Text, "style-name") {
                        super::merge(&mut link_props, &self.styles.resolved("text", &name).text);
                    }
                    self.inline(xml, child, &link_props, &mut inner, space)?;
                    if let Some(anchor) = href.strip_prefix('#') {
                        out.push_str(&format!(
                            "<w:hyperlink w:anchor=\"{}\">{inner}</w:hyperlink>",
                            escape_attr(anchor)
                        ));
                    } else if href.is_empty() {
                        out.push_str(&inner);
                    } else {
                        let id = self.part.rel("hyperlink", &href, true);
                        out.push_str(&format!("<w:hyperlink r:id=\"{id}\">{inner}</w:hyperlink>"));
                    }
                }
                (Ns::Text, "note") => self.note(xml, child, props, out)?,
                (Ns::Text, "bookmark") | (Ns::Text, "bookmark-start") => {
                    let name = xml
                        .attr(child, Ns::Text, "name")
                        .map(|n| n.into_owned())
                        .unwrap_or_default();
                    let id = self.next_id;
                    self.next_id += 1;
                    out.push_str(&format!(
                        "<w:bookmarkStart w:id=\"{id}\" w:name=\"{}\"/>",
                        escape_attr(&name)
                    ));
                    if xml.local(child) == "bookmark" {
                        out.push_str(&format!("<w:bookmarkEnd w:id=\"{id}\"/>"));
                    }
                }
                (Ns::Text, "page-number") | (Ns::Text, "page-count") => {
                    let field = if xml.local(child) == "page-number" {
                        "PAGE"
                    } else {
                        "NUMPAGES"
                    };
                    let shown = escape(&xml.text(child));
                    out.push_str(&format!(
                        "<w:fldSimple w:instr=\" {field} \">{}</w:fldSimple>",
                        self.run(props, &format!("<w:t>{shown}</w:t>"))
                    ));
                }
                (Ns::Draw, _) => self.drawing(xml, child, out)?,
                (Ns::Office, "annotation") | (Ns::Office, "annotation-end") => {
                    self.warnings.note("comments are not drawn");
                }
                (Ns::Text, "soft-page-break")
                | (Ns::Text, "change")
                | (Ns::Text, "change-start")
                | (Ns::Text, "change-end")
                | (Ns::Text, "bookmark-end")
                | (Ns::Text, "reference-mark")
                | (Ns::Text, "toc-mark")
                | (Ns::Text, "alphabetical-index-mark") => {}
                // Fields and other inline elements show their current text.
                _ => self.inline(xml, child, props, out, space)?,
            }
        }
        Ok(())
    }

    fn note(
        &mut self,
        xml: &Xml,
        node: NodeId,
        props: &Props,
        out: &mut String,
    ) -> Result<(), GoatError> {
        let endnote = xml
            .attr(node, Ns::Text, "note-class")
            .is_some_and(|c| c == "endnote");
        let id = self.next_note;
        self.next_note += 1;
        let (element, reference, own) = if endnote {
            ("endnote", "endnoteReference", "endnoteRef")
        } else {
            ("footnote", "footnoteReference", "footnoteRef")
        };
        let mut body = String::new();
        if let Some(note_body) = xml.child(node, Ns::Text, "note-body") {
            self.blocks(xml, note_body, &mut body)?;
        }
        // The note's number comes first in its first paragraph.
        let mark = format!(
            "<w:r><w:rPr><w:vertAlign w:val=\"superscript\"/></w:rPr><w:{own}/></w:r><w:r><w:t xml:space=\"preserve\"> </w:t></w:r>"
        );
        let body = match body.find("<w:p>").or_else(|| body.find("<w:p ")) {
            Some(start) => {
                let insert_at = body[start..]
                    .find("</w:pPr>")
                    .filter(|end| !body[start..start + end].contains("</w:p>"))
                    .map(|end| start + end + "</w:pPr>".len())
                    .unwrap_or(start + body[start..].find('>').map_or(0, |e| e + 1));
                format!("{}{mark}{}", &body[..insert_at], &body[insert_at..])
            }
            None => format!("<w:p>{mark}</w:p>"),
        };
        let entry = format!("<w:{element} w:id=\"{id}\">{body}</w:{element}>");
        if endnote {
            self.endnotes.push(entry);
        } else {
            self.footnotes.push(entry);
        }
        let mut reference_props = props.clone();
        reference_props.insert((Ns::Style, "text-position".into()), "super 58%".into());
        out.push_str(&self.run(&reference_props, &format!("<w:{reference} w:id=\"{id}\"/>")));
        Ok(())
    }

    /// A picture, text box, or shape, inline or anchored.
    fn drawing(&mut self, xml: &Xml, node: NodeId, out: &mut String) -> Result<(), GoatError> {
        match xml.local(node) {
            "a" => {
                for child in xml.children(node) {
                    self.drawing(xml, child, out)?;
                }
                return Ok(());
            }
            "g" => {
                for child in xml.children(node) {
                    self.drawing(xml, child, out)?;
                }
                return Ok(());
            }
            _ => {}
        }
        let [x, y, w, h] = draw::frame_box(xml, node);
        let anchor = xml
            .attr(node, Ns::Text, "anchor-type")
            .map_or_else(|| "paragraph".to_owned(), |a| a.into_owned());
        let graphic = xml
            .attr(node, Ns::Draw, "style-name")
            .map(|name| self.styles.resolved("graphic", &name))
            .unwrap_or_default();
        let id = self.next_id;
        self.next_id += 1;
        let graphic_xml = if xml.local(node) == "frame" {
            let image = xml.child(node, Ns::Draw, "image");
            let text_box = xml.child(node, Ns::Draw, "text-box");
            if let Some(text_box) = text_box {
                let mut content = String::new();
                let outer = std::mem::replace(&mut self.width, w.max(1.0));
                let result = self.blocks(xml, text_box, &mut content);
                self.width = outer;
                result?;
                if content.is_empty() {
                    content.push_str("<w:p/>");
                }
                let mut part = std::mem::take(&mut self.part);
                let props = draw::shape_properties(
                    self.styles,
                    xml,
                    node,
                    &graphic.graphic,
                    draw::Placement {
                        at: [0.0, 0.0, w, h],
                        rotation: 0.0,
                    },
                    self.warnings,
                    &mut |href| picture_rel(self.package, &mut self.media, &mut part, href),
                );
                self.part = part;
                format!(
                    "<a:graphic><a:graphicData uri=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\"><wps:wsp><wps:cNvSpPr txBox=\"1\"/><wps:spPr>{}</wps:spPr><wps:txbx><w:txbxContent>{content}</w:txbxContent></wps:txbx><wps:bodyPr lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\"/></wps:wsp></a:graphicData></a:graphic>",
                    strip_xfrm(&props)
                )
            } else if image.is_some() {
                let rid =
                    super::frame_picture(self.package, xml, node).map(|(bytes, extension)| {
                        add_picture(&mut self.media, &mut self.part, bytes, extension)
                    });
                let Some(rid) = rid else {
                    self.warnings
                        .note("a picture the document links to or cannot decode is not drawn");
                    return Ok(());
                };
                let (cx, cy) = (emu(w), emu(h));
                format!(
                    "<a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{id}\" name=\"Picture {id}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic>"
                )
            } else {
                if xml.child(node, Ns::Draw, "object").is_some()
                    || xml.child(node, Ns::Draw, "object-ole").is_some()
                {
                    self.warnings
                        .note("an embedded object without a preview picture is not drawn");
                }
                return Ok(());
            }
        } else {
            // A shape with its text.
            let mut content = String::new();
            self.blocks(xml, node, &mut content)?;
            let mut part = std::mem::take(&mut self.part);
            let props = draw::shape_properties(
                self.styles,
                xml,
                node,
                &graphic.graphic,
                draw::Placement {
                    at: [0.0, 0.0, w, h],
                    rotation: 0.0,
                },
                self.warnings,
                &mut |href| picture_rel(self.package, &mut self.media, &mut part, href),
            );
            self.part = part;
            let text = if content.is_empty() {
                String::new()
            } else {
                format!("<wps:txbx><w:txbxContent>{content}</w:txbxContent></wps:txbx>")
            };
            format!(
                "<a:graphic><a:graphicData uri=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\"><wps:wsp><wps:cNvSpPr/><wps:spPr>{}</wps:spPr>{text}<wps:bodyPr anchor=\"ctr\"/></wps:wsp></a:graphicData></a:graphic>",
                strip_xfrm(&props)
            )
        };
        let (cx, cy) = (emu(w), emu(h));
        if anchor == "as-char" {
            out.push_str(&format!(
                "<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{id}\" name=\"Drawing {id}\"/>{graphic_xml}</wp:inline></w:drawing></w:r>"
            ));
            return Ok(());
        }
        let get = |name: &str| {
            graphic
                .graphic
                .get(&(Ns::Style, name.to_owned()))
                .map(String::as_str)
        };
        let (relative_h, relative_v) = match anchor.as_str() {
            "page" => ("page", "page"),
            _ => (
                match get("horizontal-rel") {
                    Some("page") | Some("page-content") => "page",
                    _ => "column",
                },
                match get("vertical-rel") {
                    Some("page") | Some("page-content") => "page",
                    _ => "paragraph",
                },
            ),
        };
        let horizontal = match get("horizontal-pos") {
            Some("center") => "<wp:align>center</wp:align>".to_owned(),
            Some("right") => "<wp:align>right</wp:align>".to_owned(),
            Some("left") => "<wp:align>left</wp:align>".to_owned(),
            _ => format!("<wp:posOffset>{}</wp:posOffset>", emu(x)),
        };
        let wrap = match get("wrap") {
            Some("none") => "<wp:wrapTopAndBottom/>",
            Some("run-through") => "<wp:wrapNone/>",
            _ => "<wp:wrapSquare wrapText=\"bothSides\"/>",
        };
        let behind = u8::from(get("run-through").is_some_and(|r| r == "background"));
        out.push_str(&format!(
            "<w:r><w:drawing><wp:anchor distT=\"0\" distB=\"0\" distL=\"114300\" distR=\"114300\" simplePos=\"0\" relativeHeight=\"{id}\" behindDoc=\"{behind}\" locked=\"0\" layoutInCell=\"1\" allowOverlap=\"1\"><wp:simplePos x=\"0\" y=\"0\"/><wp:positionH relativeFrom=\"{relative_h}\">{horizontal}</wp:positionH><wp:positionV relativeFrom=\"{relative_v}\"><wp:posOffset>{}</wp:posOffset></wp:positionV><wp:extent cx=\"{cx}\" cy=\"{cy}\"/>{wrap}<wp:docPr id=\"{id}\" name=\"Drawing {id}\"/>{graphic_xml}</wp:anchor></w:drawing></w:r>",
            emu(y)
        ));
        Ok(())
    }

    fn table(&mut self, xml: &Xml, node: NodeId) -> Result<String, GoatError> {
        let style = xml
            .attr(node, Ns::Table, "style-name")
            .map(|name| self.styles.resolved("table", &name))
            .unwrap_or_default();
        let get = |props: &Props, ns: Ns, name: &str| props.get(&(ns, name.to_owned())).cloned();
        let mut columns = Vec::new();
        let mut rows: Vec<(NodeId, bool)> = Vec::new();
        collect_rows(xml, node, false, &mut columns, &mut rows);
        // Each column's absolute and relative width.
        let specs: Vec<(Option<f32>, Option<f32>)> = columns
            .iter()
            .flat_map(|(name, repeat)| {
                let column = name
                    .as_ref()
                    .map(|n| self.styles.resolved("table-column", n).column)
                    .unwrap_or_default();
                let absolute = get(&column, Ns::Style, "column-width").and_then(|w| length(&w));
                let relative = get(&column, Ns::Style, "rel-column-width")
                    .and_then(|r| r.trim_end_matches('*').parse::<f32>().ok());
                std::iter::repeat_n((absolute, relative), *repeat)
            })
            .collect();
        // A table aligned to the margins fills its container; others take their width.
        let declared = get(&style.table, Ns::Style, "width").and_then(|w| length(&w));
        let target = match (get(&style.table, Ns::Table, "align").as_deref(), declared) {
            (Some("margins"), _) | (None, None) => Some(self.width),
            (_, declared) => declared,
        };
        let relative_sum: f32 = specs.iter().filter_map(|(_, r)| *r).sum();
        let absolute_sum: f32 = specs.iter().map(|(a, _)| a.unwrap_or(72.0)).sum();
        let widths: Vec<f32> = specs
            .iter()
            .map(|(absolute, relative)| match (target, relative) {
                (Some(target), Some(r)) if relative_sum > 0.0 => target * r / relative_sum,
                (Some(target), _) if absolute_sum > 0.0 => {
                    target * absolute.unwrap_or(72.0) / absolute_sum
                }
                _ => absolute.unwrap_or(72.0),
            })
            .collect();
        let mut out = String::from("<w:tbl><w:tblPr>");
        out.push_str(&format!(
            "<w:tblW w:w=\"{}\" w:type=\"dxa\"/>",
            twips(widths.iter().sum())
        ));
        match get(&style.table, Ns::Table, "align").as_deref() {
            Some("center") => out.push_str("<w:jc w:val=\"center\"/>"),
            Some("right") => out.push_str("<w:jc w:val=\"right\"/>"),
            _ => {
                if let Some(indent) =
                    get(&style.table, Ns::Fo, "margin-left").and_then(|m| length(&m))
                {
                    out.push_str(&format!(
                        "<w:tblInd w:w=\"{}\" w:type=\"dxa\"/>",
                        twips(indent)
                    ));
                }
            }
        }
        out.push_str("<w:tblLayout w:type=\"fixed\"/><w:tblCellMar><w:left w:w=\"0\" w:type=\"dxa\"/><w:right w:w=\"0\" w:type=\"dxa\"/></w:tblCellMar></w:tblPr><w:tblGrid>");
        for width in &widths {
            out.push_str(&format!("<w:gridCol w:w=\"{}\"/>", twips(*width)));
        }
        out.push_str("</w:tblGrid>");
        // Rows still covered by a cell spanning down from above, by column.
        let mut covered: Vec<(u32, usize)> = vec![(0, 1); widths.len().max(1)];
        for (row, header) in rows {
            let repeat = xml
                .attr(row, Ns::Table, "number-rows-repeated")
                .and_then(|r| r.parse::<usize>().ok())
                .unwrap_or(1);
            let row_style = xml
                .attr(row, Ns::Table, "style-name")
                .map(|name| self.styles.resolved("table-row", &name))
                .unwrap_or_default();
            let mut tr = String::from("<w:tr>");
            let mut trpr = String::new();
            if header {
                trpr.push_str("<w:tblHeader/>");
            }
            if let Some(height) =
                get(&row_style.row, Ns::Style, "row-height").and_then(|h| length(&h))
            {
                trpr.push_str(&format!(
                    "<w:trHeight w:val=\"{}\" w:hRule=\"exact\"/>",
                    twips(height)
                ));
            } else if let Some(height) =
                get(&row_style.row, Ns::Style, "min-row-height").and_then(|h| length(&h))
            {
                trpr.push_str(&format!(
                    "<w:trHeight w:val=\"{}\" w:hRule=\"atLeast\"/>",
                    twips(height)
                ));
            }
            if !trpr.is_empty() {
                tr.push_str(&format!("<w:trPr>{trpr}</w:trPr>"));
            }
            let mut column = 0usize;
            let mut skip = 0usize;
            for cell in xml.children(row) {
                let local = xml.local(cell);
                if !matches!(local, "table-cell" | "covered-table-cell") {
                    continue;
                }
                let repeat_cells = xml
                    .attr(cell, Ns::Table, "number-columns-repeated")
                    .and_then(|r| r.parse::<usize>().ok())
                    .unwrap_or(1);
                for _ in 0..repeat_cells {
                    if skip > 0 {
                        skip -= 1;
                        column += 1;
                        continue;
                    }
                    if local == "covered-table-cell" {
                        let (left, span) = covered.get(column).copied().unwrap_or((0, 1));
                        if left > 0 {
                            if let Some(entry) = covered.get_mut(column) {
                                entry.0 -= 1;
                            }
                            tr.push_str(&format!(
                                "<w:tc><w:tcPr><w:gridSpan w:val=\"{span}\"/><w:vMerge/></w:tcPr><w:p/></w:tc>"
                            ));
                            skip = span - 1;
                        }
                        column += 1;
                        continue;
                    }
                    let span = xml
                        .attr(cell, Ns::Table, "number-columns-spanned")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(1)
                        .max(1);
                    let down = xml
                        .attr(cell, Ns::Table, "number-rows-spanned")
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(1)
                        .max(1);
                    if down > 1 {
                        if covered.len() <= column {
                            covered.resize(column + 1, (0, 1));
                        }
                        covered[column] = (down - 1, span);
                    }
                    let width: f32 = widths.iter().skip(column).take(span).sum();
                    let cell_style = xml
                        .attr(cell, Ns::Table, "style-name")
                        .map(|name| self.styles.resolved("table-cell", &name))
                        .unwrap_or_default();
                    let mut tcpr = format!("<w:tcW w:w=\"{}\" w:type=\"dxa\"/>", twips(width));
                    if span > 1 {
                        tcpr.push_str(&format!("<w:gridSpan w:val=\"{span}\"/>"));
                    }
                    if down > 1 {
                        tcpr.push_str("<w:vMerge w:val=\"restart\"/>");
                    }
                    tcpr.push_str(&cell_properties(&cell_style.cell));
                    let mut content = String::new();
                    let padding = cell_style
                        .cell
                        .get(&(Ns::Fo, "padding".to_owned()))
                        .and_then(|p| length(p))
                        .unwrap_or(0.0);
                    let outer =
                        std::mem::replace(&mut self.width, (width - 2.0 * padding).max(1.0));
                    let result = self.blocks(xml, cell, &mut content);
                    self.width = outer;
                    result?;
                    if !content.ends_with("</w:p>") {
                        content.push_str("<w:p/>");
                    }
                    tr.push_str(&format!("<w:tc><w:tcPr>{tcpr}</w:tcPr>{content}</w:tc>"));
                    skip = span - 1;
                    column += 1;
                }
            }
            tr.push_str("</w:tr>");
            for _ in 0..repeat {
                out.push_str(&tr);
            }
        }
        out.push_str("</w:tbl>");
        Ok(out)
    }
}

/// The columns and rows of a table, through header rows, row groups, and column groups.
fn collect_rows(
    xml: &Xml,
    node: NodeId,
    header: bool,
    columns: &mut Vec<(Option<String>, usize)>,
    rows: &mut Vec<(NodeId, bool)>,
) {
    for child in xml.children(node) {
        match xml.local(child) {
            "table-column" => {
                let repeat = xml
                    .attr(child, Ns::Table, "number-columns-repeated")
                    .and_then(|r| r.parse::<usize>().ok())
                    .unwrap_or(1);
                columns.push((
                    xml.attr(child, Ns::Table, "style-name")
                        .map(|s| s.into_owned()),
                    repeat,
                ));
            }
            "table-columns" | "table-column-group" | "table-header-columns" => {
                collect_rows(xml, child, header, columns, rows);
            }
            "table-row" => rows.push((child, header)),
            "table-header-rows" => collect_rows(xml, child, true, columns, rows),
            "table-rows" | "table-row-group" => collect_rows(xml, child, header, columns, rows),
            _ => {}
        }
    }
}

/// Removes the leading `a:xfrm` of shape properties: Word places the shape itself.
fn strip_xfrm(props: &str) -> String {
    match (props.find("<a:xfrm"), props.find("</a:xfrm>")) {
        (Some(start), Some(end)) => {
            format!("{}{}", &props[..start], &props[end + "</a:xfrm>".len()..])
        }
        _ => props.to_owned(),
    }
}

/// Adds a package picture to the media and the part's relationships; its id.
fn picture_rel(
    package: &Package,
    media: &mut Vec<(String, Vec<u8>)>,
    part: &mut Part,
    href: &str,
) -> Option<String> {
    let (bytes, extension) = super::picture(package, href)?;
    Some(add_picture(media, part, bytes, extension))
}

fn add_picture(
    media: &mut Vec<(String, Vec<u8>)>,
    part: &mut Part,
    bytes: Vec<u8>,
    extension: &str,
) -> String {
    let name = format!("media/image{}.{extension}", media.len() + 1);
    media.push((name.clone(), bytes));
    part.rel("image", &name, false)
}

/// Word run properties for OpenDocument text properties.
fn run_properties(styles: &Styles, text: &Props) -> String {
    let get = |ns: Ns, name: &str| text.get(&(ns, name.to_owned())).map(String::as_str);
    let mut out = String::new();
    let font = get(Ns::Style, "font-name")
        .map(|n| styles.font(n))
        .or_else(|| get(Ns::Fo, "font-family").map(|f| f.trim_matches(['\'', '"']).to_owned()));
    let complex = get(Ns::Style, "font-name-complex").map(|n| styles.font(n));
    let asian = get(Ns::Style, "font-name-asian").map(|n| styles.font(n));
    if font.is_some() || complex.is_some() || asian.is_some() {
        out.push_str("<w:rFonts");
        if let Some(font) = &font {
            let font = escape_attr(font);
            out.push_str(&format!(" w:ascii=\"{font}\" w:hAnsi=\"{font}\""));
        }
        if let Some(asian) = &asian {
            out.push_str(&format!(" w:eastAsia=\"{}\"", escape_attr(asian)));
        }
        if let Some(complex) = &complex {
            out.push_str(&format!(" w:cs=\"{}\"", escape_attr(complex)));
        }
        out.push_str("/>");
    }
    if let Some(weight) = get(Ns::Fo, "font-weight") {
        out.push_str(if draw::bold(weight) {
            "<w:b/>"
        } else {
            "<w:b w:val=\"0\"/>"
        });
    }
    if let Some(style) = get(Ns::Fo, "font-style") {
        out.push_str(if style == "italic" || style == "oblique" {
            "<w:i/>"
        } else {
            "<w:i w:val=\"0\"/>"
        });
    }
    if get(Ns::Fo, "text-transform") == Some("uppercase") {
        out.push_str("<w:caps/>");
    }
    if get(Ns::Fo, "font-variant") == Some("small-caps") {
        out.push_str("<w:smallCaps/>");
    }
    if let Some(through) = get(Ns::Style, "text-line-through-style") {
        out.push_str(if through != "none" {
            "<w:strike/>"
        } else {
            "<w:strike w:val=\"0\"/>"
        });
    }
    if get(Ns::Fo, "font-weight").is_none()
        && get(Ns::Style, "font-weight-complex").is_some_and(draw::bold)
    {
        out.push_str("<w:bCs/>");
    }
    if let Some(hex) = get(Ns::Fo, "color").and_then(color) {
        out.push_str(&format!("<w:color w:val=\"{hex}\"/>"));
    } else if get(Ns::Style, "use-window-font-color") == Some("true") {
        out.push_str("<w:color w:val=\"auto\"/>");
    }
    if let Some(spacing) = get(Ns::Fo, "letter-spacing").and_then(length) {
        out.push_str(&format!("<w:spacing w:val=\"{}\"/>", twips(spacing)));
    }
    if let Some(size) = get(Ns::Fo, "font-size").and_then(length) {
        let half = (size * 2.0).round() as i64;
        out.push_str(&format!(
            "<w:sz w:val=\"{half}\"/><w:szCs w:val=\"{half}\"/>"
        ));
    }
    if let Some(underline) = get(Ns::Style, "text-underline-style") {
        let kind = if underline == "none" {
            "none"
        } else if get(Ns::Style, "text-underline-type") == Some("double") {
            "double"
        } else {
            "single"
        };
        out.push_str(&format!("<w:u w:val=\"{kind}\"/>"));
    }
    if let Some(hex) = get(Ns::Fo, "background-color").and_then(color) {
        out.push_str(&format!(
            "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{hex}\"/>"
        ));
    }
    if let Some(position) = get(Ns::Style, "text-position") {
        let first = position.split_whitespace().next().unwrap_or("");
        let shift = match first {
            "super" => 1.0,
            "sub" => -1.0,
            other => other.trim_end_matches('%').parse::<f32>().unwrap_or(0.0),
        };
        if shift > 0.0 {
            out.push_str("<w:vertAlign w:val=\"superscript\"/>");
        } else if shift < 0.0 {
            out.push_str("<w:vertAlign w:val=\"subscript\"/>");
        }
    }
    out
}

/// The package relationships of a converted document: its main part and core properties.
pub fn package_relationships(main: &str, core: bool) -> String {
    let core = if core {
        "<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>"
    } else {
        ""
    };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{REL}/officeDocument\" Target=\"{main}\"/>{core}</Relationships>"
    )
}

/// Word paragraph properties for OpenDocument paragraph properties, in schema order.
fn paragraph_properties(paragraph: &Props, tabs: &[(f32, String, Option<String>)]) -> String {
    let get = |ns: Ns, name: &str| paragraph.get(&(ns, name.to_owned())).map(String::as_str);
    let mut out = String::new();
    if get(Ns::Fo, "keep-with-next") == Some("always") {
        out.push_str("<w:keepNext/>");
    }
    if get(Ns::Fo, "keep-together") == Some("always") {
        out.push_str("<w:keepLines/>");
    }
    if get(Ns::Fo, "break-before") == Some("page") {
        out.push_str("<w:pageBreakBefore/>");
    }
    let mut borders = String::new();
    for (side, word) in [
        ("top", "top"),
        ("left", "left"),
        ("bottom", "bottom"),
        ("right", "right"),
    ] {
        let value = get(Ns::Fo, &format!("border-{side}")).or(get(Ns::Fo, "border"));
        if let Some((width, style, hex)) = value.and_then(border) {
            let kind = if style == "double" {
                "double"
            } else {
                "single"
            };
            borders.push_str(&format!(
                "<w:{word} w:val=\"{kind}\" w:sz=\"{}\" w:space=\"1\" w:color=\"{hex}\"/>",
                (width * 8.0).round().max(2.0) as i64
            ));
        }
    }
    if !borders.is_empty() {
        out.push_str(&format!("<w:pBdr>{borders}</w:pBdr>"));
    }
    if let Some(hex) = get(Ns::Fo, "background-color").and_then(color) {
        out.push_str(&format!(
            "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{hex}\"/>"
        ));
    }
    let left = get(Ns::Fo, "margin-left").and_then(length);
    if !tabs.is_empty() {
        out.push_str("<w:tabs>");
        for (position, kind, leader) in tabs {
            let kind = match kind.as_str() {
                "center" => "center",
                "right" => "right",
                "char" => "decimal",
                _ => "left",
            };
            let leader = match leader.as_deref() {
                Some(".") => " w:leader=\"dot\"",
                Some("-") => " w:leader=\"hyphen\"",
                Some("_") => " w:leader=\"underscore\"",
                _ => "",
            };
            // OpenDocument tab positions count from the paragraph's indent.
            out.push_str(&format!(
                "<w:tab w:val=\"{kind}\"{leader} w:pos=\"{}\"/>",
                twips(position + left.unwrap_or(0.0))
            ));
        }
        out.push_str("</w:tabs>");
    }
    let before = get(Ns::Fo, "margin-top").and_then(length);
    let after = get(Ns::Fo, "margin-bottom").and_then(length);
    let line = get(Ns::Fo, "line-height");
    let at_least = get(Ns::Style, "line-height-at-least").and_then(length);
    if before.is_some() || after.is_some() || line.is_some() || at_least.is_some() {
        out.push_str("<w:spacing");
        if let Some(before) = before {
            out.push_str(&format!(" w:before=\"{}\"", twips(before)));
        }
        if let Some(after) = after {
            out.push_str(&format!(" w:after=\"{}\"", twips(after)));
        }
        match (line, at_least) {
            (Some(value), _) if value.ends_with('%') => {
                let percent: f32 = value.trim_end_matches('%').parse().unwrap_or(100.0);
                out.push_str(&format!(
                    " w:line=\"{}\" w:lineRule=\"auto\"",
                    (percent * 2.4).round() as i64
                ));
            }
            (Some(value), _) => {
                if let Some(pt) = length(value) {
                    out.push_str(&format!(" w:line=\"{}\" w:lineRule=\"exact\"", twips(pt)));
                }
            }
            (None, Some(pt)) => {
                out.push_str(&format!(" w:line=\"{}\" w:lineRule=\"atLeast\"", twips(pt)))
            }
            (None, None) => {}
        }
        out.push_str("/>");
    }
    let right = get(Ns::Fo, "margin-right").and_then(length);
    let indent = get(Ns::Fo, "text-indent").and_then(length);
    if left.is_some() || right.is_some() || indent.is_some() {
        out.push_str("<w:ind");
        if let Some(left) = left {
            out.push_str(&format!(" w:left=\"{}\"", twips(left)));
        }
        if let Some(right) = right {
            out.push_str(&format!(" w:right=\"{}\"", twips(right)));
        }
        match indent {
            Some(i) if i < 0.0 => out.push_str(&format!(" w:hanging=\"{}\"", twips(-i))),
            Some(i) => out.push_str(&format!(" w:firstLine=\"{}\"", twips(i))),
            None => {}
        }
        out.push_str("/>");
    }
    if let Some(align) = get(Ns::Fo, "text-align") {
        let jc = match align {
            "center" => "center",
            "end" | "right" => "right",
            "justify" => "both",
            _ => "left",
        };
        out.push_str(&format!("<w:jc w:val=\"{jc}\"/>"));
    }
    out
}

/// Word cell properties for OpenDocument table cell properties.
fn cell_properties(cell: &Props) -> String {
    let get = |ns: Ns, name: &str| cell.get(&(ns, name.to_owned())).map(String::as_str);
    let mut out = String::new();
    let mut borders = String::new();
    for side in ["top", "left", "bottom", "right"] {
        let value = get(Ns::Fo, &format!("border-{side}")).or(get(Ns::Fo, "border"));
        match value.and_then(border) {
            Some((width, style, hex)) => {
                let kind = if style == "double" {
                    "double"
                } else {
                    "single"
                };
                borders.push_str(&format!(
                    "<w:{side} w:val=\"{kind}\" w:sz=\"{}\" w:space=\"0\" w:color=\"{hex}\"/>",
                    (width * 8.0).round().max(2.0) as i64
                ));
            }
            None => borders.push_str(&format!("<w:{side} w:val=\"nil\"/>")),
        }
    }
    out.push_str(&format!("<w:tcBorders>{borders}</w:tcBorders>"));
    if let Some(hex) = get(Ns::Fo, "background-color").and_then(color) {
        out.push_str(&format!(
            "<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"{hex}\"/>"
        ));
    }
    let padding = get(Ns::Fo, "padding").and_then(length);
    let mut margins = String::new();
    for side in ["top", "left", "bottom", "right"] {
        if let Some(value) = get(Ns::Fo, &format!("padding-{side}"))
            .and_then(length)
            .or(padding)
        {
            margins.push_str(&format!(
                "<w:{side} w:w=\"{}\" w:type=\"dxa\"/>",
                twips(value)
            ));
        }
    }
    if !margins.is_empty() {
        out.push_str(&format!("<w:tcMar>{margins}</w:tcMar>"));
    }
    match get(Ns::Style, "vertical-align") {
        Some("middle") => out.push_str("<w:vAlign w:val=\"center\"/>"),
        Some("bottom") => out.push_str("<w:vAlign w:val=\"bottom\"/>"),
        _ => {}
    }
    out
}
