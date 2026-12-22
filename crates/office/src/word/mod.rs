//! WordprocessingML documents drawn as PDF: sections with their page geometry, columns,
//! headers, and footers; paragraphs, tables, lists, notes, fields, and drawings.

mod build;
mod draw;
mod grid;
mod math;
pub mod numbering;
pub mod props;
pub mod read;
pub mod styles;
pub mod table;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use goat_common::GoatError;
use pdf_compose::print::{
    Block, Color, Column, Composer, Fonts, Furniture, ImageId, Images, Kind, PageBox, PageInfo,
    Section, Start, Style,
};

use crate::package::{Package, Rels};
use crate::report::Warnings;
use crate::theme::Theme;
use crate::xml::{NodeId, Ns, Xml};

use build::{Builder, Container, HeaderCtx};
use numbering::Numbering;
use props::{number, twips};
use styles::Styles;

/// Document-wide settings from `settings.xml`.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Twips between default tab stops.
    pub default_tab: f32,
    pub even_odd: bool,
}

/// What a Word document shares across its parts.
pub struct Doc<'p> {
    pub package: &'p Package,
    pub theme: Theme,
    pub styles: Styles,
    pub numbering: RefCell<Numbering>,
    pub settings: Settings,
    pub warnings: RefCell<Warnings>,
    pub images: RefCell<HashMap<String, Option<ImageId>>>,
    pub color_map: HashMap<String, String>,
    pub footnotes: Option<(String, Xml, Rels)>,
    pub endnotes: Option<(String, Xml, Rels)>,
    /// Note bodies in the order their references were read.
    pub notes: RefCell<Vec<Block>>,
    /// Endnote bodies, drawn after the last section.
    pub endnote_blocks: RefCell<Vec<Block>>,
    /// Parts read once and kept: headers and footers.
    parts: RefCell<HashMap<String, Rc<(Xml, Rels)>>>,
}

impl Doc<'_> {
    pub fn warn(&self, message: &str) {
        self.warnings.borrow_mut().note(message);
    }

    fn part(&self, name: &str) -> Option<Rc<(Xml, Rels)>> {
        if let Some(found) = self.parts.borrow().get(name) {
            return Some(Rc::clone(found));
        }
        let xml = self.package.xml(name).ok()?;
        let rels = self.package.rels(name).unwrap_or_default();
        let entry = Rc::new((xml, rels));
        self.parts
            .borrow_mut()
            .insert(name.to_owned(), Rc::clone(&entry));
        Some(entry)
    }
}

/// A section's properties from its `w:sectPr`.
#[derive(Clone, Debug)]
pub struct SectProps {
    pub page: PageBox,
    pub columns: Vec<Column>,
    pub rule: bool,
    pub start: Start,
    pub title_page: bool,
    /// Header and footer parts by kind: default, first, even.
    pub headers: [Option<String>; 3],
    pub footers: [Option<String>; 3],
    pub number_format: String,
    pub number_start: Option<i64>,
}

fn kind_index(kind: &str) -> usize {
    match kind {
        "first" => 1,
        "even" => 2,
        _ => 0,
    }
}

/// Word's own page margins, in twips, for a section that gives none: an inch above and
/// below, an inch and a quarter at the sides.
const DEFAULT_MARGINS: [f32; 4] = [1440.0, 1800.0, 1440.0, 1800.0];

pub fn sect_props(xml: &Xml, node: Option<NodeId>, rels: &Rels) -> SectProps {
    let mut props = SectProps {
        page: PageBox {
            width: twips(12240.0),
            height: twips(15840.0),
            margin: DEFAULT_MARGINS.map(twips),
            header: twips(720.0),
            footer: twips(720.0),
        },
        columns: Vec::new(),
        rule: false,
        start: Start::NewPage,
        title_page: false,
        headers: [None, None, None],
        footers: [None, None, None],
        number_format: "decimal".into(),
        number_start: None,
    };
    let Some(node) = node else {
        return props;
    };
    let mut column_count = 1usize;
    let mut column_space = 720.0;
    let mut explicit: Vec<(f32, f32)> = Vec::new();
    let mut equal = true;
    for child in xml.children(node) {
        match xml.local(child) {
            "pgSz" => {
                let width = number(xml, child, "w").unwrap_or(12240.0);
                let height = number(xml, child, "h").unwrap_or(15840.0);
                props.page.width = twips(width.max(1.0));
                props.page.height = twips(height.max(1.0));
            }
            "pgMar" => {
                let side =
                    |name: &str, default: f32| twips(number(xml, child, name).unwrap_or(default));
                let gutter = number(xml, child, "gutter").map_or(0.0, twips);
                // Negative top and bottom margins only say text may not push them.
                let [top, right, bottom, left] = DEFAULT_MARGINS;
                props.page.margin = [
                    side("top", top).abs(),
                    side("right", right),
                    side("bottom", bottom).abs(),
                    side("left", left) + gutter,
                ];
                props.page.header = side("header", 720.0);
                props.page.footer = side("footer", 720.0);
            }
            "cols" => {
                column_count = number(xml, child, "num").map_or(1, |n| n.max(1.0) as usize);
                column_space = number(xml, child, "space").unwrap_or(720.0);
                props.rule = xml
                    .attr_any(child, "sep")
                    .is_some_and(|v| matches!(v.as_ref(), "1" | "true" | "on"));
                equal = !xml
                    .attr_any(child, "equalWidth")
                    .is_some_and(|v| matches!(v.as_ref(), "0" | "false" | "off"));
                for col in xml.children_named(child, Ns::W, "col") {
                    explicit.push((
                        number(xml, col, "w").unwrap_or(0.0),
                        number(xml, col, "space").unwrap_or(0.0),
                    ));
                }
            }
            "type" => {
                props.start = match xml.attr_any(child, "val").as_deref() {
                    Some("continuous") => Start::Continuous,
                    Some("evenPage") => Start::EvenPage,
                    Some("oddPage") => Start::OddPage,
                    _ => Start::NewPage,
                };
            }
            "titlePg" => props.title_page = props::on_off(xml, child),
            "headerReference" | "footerReference" => {
                let kind = kind_index(&xml.attr_any(child, "type").unwrap_or_default());
                let target = xml
                    .attr(child, Ns::R, "id")
                    .and_then(|id| rels.get(&id).map(|rel| rel.target.clone()));
                if xml.local(child) == "headerReference" {
                    props.headers[kind] = target;
                } else {
                    props.footers[kind] = target;
                }
            }
            "pgNumType" => {
                if let Some(format) = xml.attr_any(child, "fmt") {
                    props.number_format = format.into_owned();
                }
                props.number_start = number(xml, child, "start").map(|v| v as i64);
            }
            _ => {}
        }
    }
    let text_width = (props.page.width - props.page.margin[1] - props.page.margin[3]).max(1.0);
    if !equal && !explicit.is_empty() {
        let mut x = 0.0;
        for (width, space) in explicit {
            props.columns.push(Column {
                x,
                width: twips(width),
            });
            x += twips(width + space);
        }
    } else if column_count > 1 {
        let space = twips(column_space);
        let width =
            ((text_width - space * (column_count - 1) as f32) / column_count as f32).max(1.0);
        for index in 0..column_count {
            props.columns.push(Column {
                x: index as f32 * (width + space),
                width,
            });
        }
    }
    props
}

/// Reads the parts every Word document shares.
pub(crate) fn load<'p>(package: &'p Package, part: &str) -> Result<Doc<'p>, GoatError> {
    let rels = package.rels(part)?;
    let read = |kind: &str| {
        rels.by_kind(kind)
            .filter(|rel| !rel.external)
            .and_then(|rel| {
                package
                    .xml(&rel.target)
                    .ok()
                    .map(|xml| (rel.target.clone(), xml))
            })
    };
    let theme = Theme::load(
        package,
        rels.by_kind("theme")
            .filter(|rel| !rel.external)
            .map(|rel| rel.target.as_str()),
    );
    let styles = read("styles").map_or_else(Styles::empty, |(_, xml)| Styles::parse(&xml, &theme));
    let numbering = read("numbering").map_or_else(Numbering::default, |(_, xml)| {
        Numbering::parse(&xml, &theme)
    });
    let settings = read("settings").map_or(
        Settings {
            default_tab: 720.0,
            even_odd: false,
        },
        |(_, xml)| {
            let root = xml.root();
            Settings {
                default_tab: xml
                    .child(root, Ns::W, "defaultTabStop")
                    .and_then(|node| number(&xml, node, "val"))
                    .filter(|tab| *tab > 0.0)
                    .unwrap_or(720.0),
                even_odd: xml
                    .child(root, Ns::W, "evenAndOddHeaders")
                    .is_some_and(|node| props::on_off(&xml, node)),
            }
        },
    );
    let notes = |kind: &str| {
        read(kind).map(|(target, xml)| {
            let rels = package.rels(&target).unwrap_or_default();
            (target, xml, rels)
        })
    };
    Ok(Doc {
        package,
        theme,
        styles,
        numbering: RefCell::new(numbering),
        settings,
        warnings: RefCell::default(),
        images: RefCell::default(),
        color_map: HashMap::new(),
        footnotes: notes("footnotes"),
        endnotes: notes("endnotes"),
        notes: RefCell::default(),
        endnote_blocks: RefCell::default(),
        parts: RefCell::default(),
    })
}

/// Makes the fonts a document embeds available under their names.
fn embedded_fonts(package: &Package, part: &str, fonts: &mut Fonts, warnings: &mut Warnings) {
    let Ok(rels) = package.rels(part) else { return };
    let Some(table) = rels.by_kind("fontTable") else {
        return;
    };
    let Ok(xml) = package.xml(&table.target) else {
        return;
    };
    let Ok(font_rels) = package.rels(&table.target) else {
        return;
    };
    for font in xml.children_named(xml.root(), Ns::W, "font") {
        let Some(name) = xml.attr_any(font, "name") else {
            continue;
        };
        for kind in [
            "embedRegular",
            "embedBold",
            "embedItalic",
            "embedBoldItalic",
        ] {
            let Some(embed) = xml.child(font, Ns::W, kind) else {
                continue;
            };
            let (Some(id), key) = (xml.attr(embed, Ns::R, "id"), xml.attr_any(embed, "fontKey"))
            else {
                continue;
            };
            let Some(rel) = font_rels.get(&id) else {
                continue;
            };
            let Ok(data) = package.read(&rel.target) else {
                continue;
            };
            let data = match key {
                Some(key) => crate::fonts::deobfuscate(data, &key),
                None => Some(data),
            };
            if data.and_then(|data| fonts.embed(&name, data)).is_none() {
                warnings.note(&format!(
                    "the embedded font {name} could not be used; an installed font stands in"
                ));
            }
        }
    }
}

/// A section's blocks and properties.
struct SectionBody {
    blocks: Vec<Block>,
    props: SectProps,
}

/// Draws the Word document whose main part is `part`.
pub fn render(
    package: &Package,
    part: &str,
    composer: &mut Composer,
) -> Result<Warnings, GoatError> {
    let doc = load(package, part)?;
    crate::fonts::register_substitutes(&mut composer.fonts);
    {
        let mut warnings = doc.warnings.borrow_mut();
        embedded_fonts(package, part, &mut composer.fonts, &mut warnings);
    }
    let xml = package.xml(part)?;
    let rels = package.rels(part)?;
    let body = xml
        .child(xml.root(), Ns::W, "body")
        .ok_or_else(|| GoatError::message("the document has no body"))?;
    // The body's top-level blocks, content controls opened: sections end at paragraphs
    // carrying a sectPr, and the body's own sectPr describes the last.
    let mut blocks: Vec<NodeId> = Vec::new();
    let mut stack: Vec<NodeId> = xml.children(body).collect();
    stack.reverse();
    while let Some(child) = stack.pop() {
        match xml.local(child) {
            "sdt" | "customXml" => {
                let inner = xml.child(child, Ns::W, "sdtContent").unwrap_or(child);
                let mut nested: Vec<NodeId> = xml.children(inner).collect();
                nested.reverse();
                stack.extend(nested);
            }
            "sectPr" => {}
            _ => blocks.push(child),
        }
    }
    let section_end = |node: NodeId| {
        (xml.local(node) == "p")
            .then(|| {
                xml.child(node, Ns::W, "pPr")
                    .and_then(|ppr| xml.child(ppr, Ns::W, "sectPr"))
            })
            .flatten()
    };
    let mut all_props: Vec<SectProps> = blocks
        .iter()
        .filter_map(|&node| section_end(node))
        .map(|sect| sect_props(&xml, Some(sect), &rels))
        .collect();
    all_props.push(sect_props(&xml, xml.child(body, Ns::W, "sectPr"), &rels));
    let mut sections: Vec<SectionBody> = Vec::with_capacity(all_props.len());
    {
        let mut builder = Builder::new(
            &doc,
            &xml,
            part,
            &rels,
            &mut composer.fonts,
            &mut composer.images,
            all_props[0].page,
        );
        let mut container = Container::default();
        for node in blocks {
            builder.block(node, &mut container);
            if section_end(node).is_some() {
                let index = sections.len();
                sections.push(SectionBody {
                    blocks: container.finish(),
                    props: all_props[index].clone(),
                });
                builder.page = all_props[index + 1].page;
                container = Container::default();
            }
        }
        let mut last = container.finish();
        let endnotes = std::mem::take(&mut *doc.endnote_blocks.borrow_mut());
        if !endnotes.is_empty() {
            last.push(builder.endnote_separator());
            last.extend(endnotes);
        }
        let index = sections.len();
        sections.push(SectionBody {
            blocks: last,
            props: all_props[index].clone(),
        });
    }
    let base = base_style(&mut composer.fonts);
    let roots: Vec<Block> = sections
        .iter_mut()
        .map(|section| {
            Block::new(
                Rc::clone(&base),
                Kind::Flow(std::mem::take(&mut section.blocks)),
            )
        })
        .collect();
    let specs: Vec<Section<'_>> = sections
        .iter()
        .zip(&roots)
        .map(|(section, body)| Section {
            body,
            page: section.props.page,
            columns: section.props.columns.clone(),
            rule: section.props.rule,
            start: section.props.start,
        })
        .collect();
    let notes = std::mem::take(&mut *doc.notes.borrow_mut());
    let mut furniture = WordFurniture {
        doc: &doc,
        sections: sections
            .iter()
            .map(|section| section.props.clone())
            .collect(),
        last_number: 0,
        numbers: HashMap::new(),
    };
    composer.sections(&specs, &notes, &mut furniture, Color::TRANSPARENT)?;
    let comments = package
        .rels(part)?
        .by_kind("comments")
        .and_then(|rel| package.xml(&rel.target).ok())
        .map_or(0, |xml| xml.children(xml.root()).count());
    if comments > 0 {
        doc.warn(&format!(
            "{comments} comment{} not drawn; Word prints the document without its markup",
            if comments == 1 { " is" } else { "s are" }
        ));
    }
    Ok(doc.warnings.into_inner())
}

fn base_style(fonts: &mut Fonts) -> Rc<Style> {
    let mut style = Style::new(fonts.intern(vec!["times new roman".into()]));
    style.display = pdf_compose::print::Display::Block;
    Rc::new(style)
}

/// Headers and footers for each page.
struct WordFurniture<'d, 'p> {
    doc: &'d Doc<'p>,
    sections: Vec<SectProps>,
    /// The number of the last page numbered, for sections that continue numbering.
    last_number: i64,
    /// Numbers given to pages, by index.
    numbers: HashMap<usize, i64>,
}

impl WordFurniture<'_, '_> {
    /// The header or footer part of `kind` for a section, inherited from earlier sections
    /// when the section names none.
    fn part_for(&self, section: usize, kind: usize, footer: bool) -> Option<String> {
        (0..=section.min(self.sections.len().saturating_sub(1)))
            .rev()
            .find_map(|index| {
                let props = &self.sections[index];
                let list = if footer {
                    &props.footers
                } else {
                    &props.headers
                };
                list[kind].clone()
            })
    }

    fn number(&mut self, page: &PageInfo) -> i64 {
        if let Some(&known) = self.numbers.get(&page.index) {
            return known;
        }
        let props = self.sections.get(page.section);
        let number = if page.in_section == 0 {
            props
                .and_then(|props| props.number_start)
                .unwrap_or(self.last_number + 1)
        } else {
            self.numbers
                .get(&(page.index - 1))
                .map_or(page.in_section as i64 + 1, |previous| previous + 1)
        };
        if page.total > 0 {
            self.numbers.insert(page.index, number);
            self.last_number = number;
        }
        number
    }
}

impl Furniture for WordFurniture<'_, '_> {
    fn furniture(
        &mut self,
        page: &PageInfo,
        fonts: &mut Fonts,
        images: &mut Images,
    ) -> (Option<Block>, Option<Block>) {
        let Some(props) = self.sections.get(page.section).cloned() else {
            return (None, None);
        };
        let number = self.number(page);
        let kind = if props.title_page && page.in_section == 0 {
            1
        } else if self.doc.settings.even_odd && number % 2 == 0 {
            2
        } else {
            0
        };
        let label = numbering::format_number(number, &props.number_format);
        let total = if page.total > 0 {
            page.total.to_string()
        } else {
            "99".to_owned()
        };
        let mut build = |footer: bool| -> Option<Block> {
            // A first or even page with no part of its kind shows nothing there.
            let name = self.part_for(page.section, kind, footer)?;
            let part = self.doc.part(&name)?;
            let (xml, rels) = (&part.0, &part.1);
            let mut builder = Builder::new(self.doc, xml, &name, rels, fonts, images, props.page);
            builder.header = Some(HeaderCtx {
                page: label.clone(),
                total: total.clone(),
            });
            let mut container = Container::default();
            for child in xml.children(xml.root()) {
                builder.block(child, &mut container);
            }
            let blocks = container.finish();
            let mut style = Style::new(fonts.intern(vec!["times new roman".into()]));
            style.display = pdf_compose::print::Display::Block;
            Some(Block::new(Rc::new(style), Kind::Flow(blocks)))
        };
        (build(false), build(true))
    }
}
