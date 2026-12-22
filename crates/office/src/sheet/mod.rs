//! SpreadsheetML workbooks drawn as PDF the way they print: each visible sheet's print
//! area (or used range) cut into pages by its paper, margins, scaling, breaks, and page
//! order, with print titles, headers and footers, cell formats, number formats, static
//! conditional formats, merged cells, overflowing text, pictures, shapes, and charts.

pub mod cells;
pub mod cf;
pub mod draw;
pub mod read;
pub mod styles;

use std::collections::HashMap;

use goat_common::GoatError;
use pdf_compose::print::Composer;

use crate::package::Package;
use crate::report::Warnings;
use crate::theme::Theme;
use crate::xml::{Ns, Xml};

use cells::{Range, Shared, Sheet};
use styles::Styles;

/// A sheet as the workbook lists it.
#[derive(Clone, Debug)]
pub struct SheetEntry {
    pub name: String,
    pub part: Option<String>,
    pub hidden: bool,
    pub chart: bool,
}

/// A defined name: its name, the sheet it is local to, and what it refers to.
#[derive(Clone, Debug)]
pub struct Defined {
    pub name: String,
    pub local: Option<usize>,
    pub value: String,
}

/// A workbook and the parts every sheet shares.
pub struct Workbook<'p> {
    pub package: &'p Package,
    pub main: String,
    pub theme: Theme,
    pub styles: Styles,
    pub strings: Vec<Shared>,
    pub sheets: Vec<SheetEntry>,
    pub defined: Vec<Defined>,
    pub date1904: bool,
}

impl<'p> Workbook<'p> {
    pub fn load(package: &'p Package, main: &str) -> Result<Workbook<'p>, GoatError> {
        let rels = package.rels(main)?;
        let xml = package.xml(main)?;
        let read = |kind: &str| {
            rels.by_kind(kind)
                .filter(|rel| !rel.external)
                .and_then(|rel| package.read(&rel.target).ok())
        };
        let theme = Theme::load(
            package,
            rels.by_kind("theme")
                .filter(|rel| !rel.external)
                .map(|rel| rel.target.as_str()),
        );
        let styles = read("styles")
            .and_then(|bytes| Xml::parse(bytes).ok())
            .map_or_else(Styles::default, |xml| Styles::parse(&xml, &theme));
        let strings = match read("sharedStrings") {
            Some(bytes) => {
                let text = crate::xml::decode(bytes).map_err(|error| {
                    GoatError::message(format!("the shared strings are not text: {error}"))
                })?;
                cells::shared_strings(&text, &styles, &theme)?
            }
            None => Vec::new(),
        };
        let root = xml.root();
        let date1904 = xml
            .child(root, Ns::X, "workbookPr")
            .and_then(|pr| xml.attr(pr, Ns::None, "date1904"))
            .is_some_and(|v| v == "1" || v == "true");
        let mut sheets = Vec::new();
        if let Some(list) = xml.child(root, Ns::X, "sheets") {
            for sheet in xml.children_named(list, Ns::X, "sheet") {
                let name = xml
                    .attr(sheet, Ns::None, "name")
                    .map_or_else(String::new, |n| n.into_owned());
                let rel = xml.attr(sheet, Ns::R, "id").and_then(|id| rels.get(&id));
                let hidden = xml
                    .attr(sheet, Ns::None, "state")
                    .is_some_and(|s| s == "hidden" || s == "veryHidden");
                sheets.push(SheetEntry {
                    name,
                    part: rel.map(|rel| rel.target.clone()),
                    hidden,
                    chart: rel
                        .is_some_and(|rel| crate::package::rel_kind_is(&rel.kind, "chartsheet")),
                });
            }
        }
        let mut defined = Vec::new();
        if let Some(names) = xml.child(root, Ns::X, "definedNames") {
            for name in xml.children_named(names, Ns::X, "definedName") {
                defined.push(Defined {
                    name: xml
                        .attr(name, Ns::None, "name")
                        .map_or_else(String::new, |n| n.into_owned()),
                    local: xml
                        .attr(name, Ns::None, "localSheetId")
                        .and_then(|v| v.parse().ok()),
                    value: xml.text(name).into_owned(),
                });
            }
        }
        Ok(Workbook {
            package,
            main: main.to_owned(),
            theme,
            styles,
            strings,
            sheets,
            defined,
            date1904,
        })
    }

    /// Reads sheet `index`.
    pub fn sheet(&self, index: usize) -> Result<Sheet, GoatError> {
        let Some(part) = self.sheets.get(index).and_then(|s| s.part.clone()) else {
            return crate::package::fail(format!("sheet {} has no part", index + 1));
        };
        let bytes = self.package.read(&part)?;
        let text = crate::xml::decode(bytes)
            .map_err(|error| GoatError::message(format!("part {part} is not text: {error}")))?;
        cells::parse_sheet(&text, &self.strings, &self.styles, &self.theme)
    }

    /// The ranges a defined name local to sheet `index` names on that sheet.
    pub fn local_ranges(&self, index: usize, name: &str) -> Vec<Range> {
        self.defined
            .iter()
            .filter(|d| d.local == Some(index) && d.name.eq_ignore_ascii_case(name))
            .flat_map(|d| {
                split_list(&d.value)
                    .into_iter()
                    .filter_map(|part| {
                        let reference = part.rsplit_once('!').map_or(part.as_str(), |(_, r)| r);
                        cells::parse_range(reference)
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}

/// A comma-separated list of references, commas inside quoted sheet names kept.
fn split_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '\'' => {
                quoted = !quoted;
                current.push(ch);
            }
            ',' if !quoted => out.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out.into_iter().map(|s| s.trim().to_owned()).collect()
}

/// Draws every visible sheet of the workbook whose main part is `main`.
pub fn render(
    package: &Package,
    main: &str,
    composer: &mut Composer,
) -> Result<Warnings, GoatError> {
    let book = Workbook::load(package, main)?;
    crate::fonts::register_substitutes(&mut composer.fonts);
    let mut warnings = Warnings::default();
    let mut images = HashMap::new();
    for index in 0..book.sheets.len() {
        let entry = &book.sheets[index];
        if entry.hidden {
            continue;
        }
        if entry.chart {
            draw::chart_sheet(&book, index, composer, &mut images, &mut warnings)?;
            continue;
        }
        if entry.part.is_none() {
            continue;
        }
        let sheet = book.sheet(index)?;
        draw::sheet(&book, index, &sheet, composer, &mut images, &mut warnings)?;
    }
    if composer.page_count() == 0 {
        // A workbook with nothing to print still makes one blank page, as Excel does.
        composer.page(pdf_compose::print::PageOut {
            width: 816.0,
            height: 1056.0,
            background: pdf_compose::print::Color::TRANSPARENT,
            items: Vec::new(),
        });
        warnings.note("the workbook has nothing to print");
    }
    Ok(warnings)
}

/// The shared cache of pictures read from the package, by part name.
pub type ImageCache = HashMap<String, Option<pdf_compose::print::ImageId>>;
