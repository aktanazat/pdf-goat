//! Worksheets read in one streaming pass: the cell grid, column and row sizes, merges,
//! conditional formats, page setup, and the parts a sheet refers to. The cell data, which
//! can run to millions of cells, is read token by token and never held as a tree.

use std::rc::Rc;

use goat_common::GoatError;

use crate::package::fail;
use crate::xml::{Ns, Reader, Tag, Token, Xml, value};

use super::styles::{Font, Styles};

/// A cell address or range on the grid, columns and rows from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Range {
    pub c1: u32,
    pub r1: u32,
    pub c2: u32,
    pub r2: u32,
}

impl Range {
    pub fn contains(&self, col: u32, row: u32) -> bool {
        (self.c1..=self.c2).contains(&col) && (self.r1..=self.r2).contains(&row)
    }

    pub fn cell(col: u32, row: u32) -> Range {
        Range {
            c1: col,
            r1: row,
            c2: col,
            r2: row,
        }
    }
}

/// The letters of column `col`, from 0.
pub fn column_name(col: u32) -> String {
    let mut name = Vec::new();
    let mut index = col + 1;
    while index > 0 {
        let rem = (index - 1) % 26;
        name.push(b'A' + rem as u8);
        index = (index - 1) / 26;
    }
    name.reverse();
    String::from_utf8(name).unwrap_or_default()
}

/// `"AB12"` as (column, row) from 0; `$` marks are ignored. Only cells on a sheet's
/// 16,384 columns (to XFD) and 1,048,576 rows are cells: `Price1` and `Sales2024` are
/// names.
pub fn parse_ref(text: &str) -> Option<(u32, u32)> {
    let text = text.trim().replace('$', "");
    let split = text.find(|c: char| c.is_ascii_digit())?;
    let (letters, digits) = text.split_at(split);
    if letters.is_empty() || !letters.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut col: u32 = 0;
    for ch in letters.chars() {
        col = col
            .checked_mul(26)?
            .checked_add(u32::from(ch.to_ascii_uppercase() as u8 - b'A') + 1)?;
    }
    let row: u32 = digits.parse().ok()?;
    if row == 0 || col == 0 || row > 1_048_576 || col > 16_384 {
        return None;
    }
    Some((col - 1, row - 1))
}

/// `"A1:C3"`, `"A1"`, `"A:C"` (whole columns), or `"1:3"` (whole rows).
pub fn parse_range(text: &str) -> Option<Range> {
    let text = text.trim();
    let (a, b) = text.split_once(':').unwrap_or((text, text));
    if let (Some((c1, r1)), Some((c2, r2))) = (parse_ref(a), parse_ref(b)) {
        return Some(Range {
            c1: c1.min(c2),
            r1: r1.min(r2),
            c2: c1.max(c2),
            r2: r1.max(r2),
        });
    }
    let column = |s: &str| parse_ref(&format!("{}1", s.replace('$', ""))).map(|(c, _)| c);
    let row = |s: &str| {
        s.replace('$', "")
            .parse::<u32>()
            .ok()
            .filter(|r| *r > 0)
            .map(|r| r - 1)
    };
    if let (Some(c1), Some(c2)) = (column(a), column(b)) {
        return Some(Range {
            c1: c1.min(c2),
            r1: 0,
            c2: c1.max(c2),
            r2: 1_048_575,
        });
    }
    if let (Some(r1), Some(r2)) = (row(a), row(b)) {
        return Some(Range {
            c1: 0,
            r1: r1.min(r2),
            c2: 16_383,
            r2: r1.max(r2),
        });
    }
    None
}

/// A text with runs of their own fonts: byte ranges of the text and each run's font.
#[derive(Clone, Debug, Default)]
pub struct Rich {
    pub text: String,
    pub runs: Vec<(std::ops::Range<usize>, Font)>,
}

#[derive(Clone, Debug, Default)]
pub enum Value {
    #[default]
    Empty,
    Number(f64),
    Text(Rc<str>),
    Rich(Rc<Rich>),
    Bool(bool),
    Error(Rc<str>),
}

impl Value {
    pub fn is_empty(&self) -> bool {
        match self {
            Value::Empty => true,
            Value::Text(text) => text.is_empty(),
            _ => false,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(text) | Value::Error(text) => Some(text),
            Value::Rich(rich) => Some(&rich.text),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Cell {
    pub col: u32,
    pub style: u32,
    pub value: Value,
    /// The formula as written, shared formulas expanded to this cell.
    pub formula: Option<Rc<str>>,
}

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub index: u32,
    /// Points.
    pub height: Option<f32>,
    pub hidden: bool,
    pub style: Option<u32>,
    pub cells: Vec<Cell>,
}

#[derive(Clone, Debug)]
pub struct ColSpec {
    pub min: u32,
    pub max: u32,
    /// Characters of the default font's widest digit, with padding.
    pub width: Option<f32>,
    pub hidden: bool,
    pub style: u32,
}

/// A conditional format rule as the sheet states it.
#[derive(Clone, Debug, Default)]
pub struct Rule {
    pub ranges: Vec<Range>,
    pub kind: String,
    pub dxf: Option<usize>,
    pub priority: i64,
    pub stop: bool,
    pub operator: Option<String>,
    pub formulas: Vec<String>,
    pub text: Option<String>,
    pub rank: Option<f64>,
    pub percent: bool,
    pub bottom: bool,
    pub above: bool,
    pub equal_average: bool,
    pub std_dev: Option<f64>,
    pub time_period: Option<String>,
    /// Colour scale, data bar, or icon set: its value points and colours.
    pub points: Vec<(String, Option<String>)>,
    pub colors: Vec<pdf_compose::print::Color>,
    pub icon_set: Option<String>,
}

/// How a sheet prints.
#[derive(Clone, Debug)]
pub struct PageSetup {
    pub paper: u32,
    pub landscape: bool,
    /// Inches: left, right, top, bottom, header, footer.
    pub margins: [f32; 6],
    pub scale: f32,
    pub fit: bool,
    pub fit_width: u32,
    pub fit_height: u32,
    pub over_then_down: bool,
    pub first_page: Option<i64>,
    pub gridlines: bool,
    pub headings: bool,
    pub center_h: bool,
    pub center_v: bool,
    pub header: Option<String>,
    pub footer: Option<String>,
    pub first_header: Option<String>,
    pub first_footer: Option<String>,
    pub even_header: Option<String>,
    pub even_footer: Option<String>,
    pub different_first: bool,
    pub different_odd_even: bool,
    /// Custom paper size in inches, from `paperWidth` and `paperHeight`.
    pub paper_size: Option<(f32, f32)>,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self {
            paper: 1,
            landscape: false,
            margins: [0.7, 0.7, 0.75, 0.75, 0.3, 0.3],
            scale: 100.0,
            fit: false,
            fit_width: 1,
            fit_height: 1,
            over_then_down: false,
            first_page: None,
            gridlines: false,
            headings: false,
            center_h: false,
            center_v: false,
            header: None,
            footer: None,
            first_header: None,
            first_footer: None,
            even_header: None,
            even_footer: None,
            different_first: false,
            different_odd_even: false,
            paper_size: None,
        }
    }
}

/// A worksheet.
#[derive(Clone, Debug, Default)]
pub struct Sheet {
    pub rows: Vec<Row>,
    pub cols: Vec<ColSpec>,
    pub merges: Vec<Range>,
    /// Points.
    pub default_row_height: Option<f32>,
    pub default_col_width: Option<f32>,
    pub base_col_width: Option<f32>,
    pub zero_height: bool,
    pub show_grid: bool,
    pub right_to_left: bool,
    pub page: PageSetup,
    pub rules: Vec<Rule>,
    /// Relationship ids of the drawing and of the comments drawing.
    pub drawing: Option<String>,
    pub legacy_drawing: Option<String>,
    pub links: Vec<(Range, Option<String>, Option<String>)>,
    pub row_breaks: Vec<u32>,
    pub col_breaks: Vec<u32>,
    pub dimension: Option<Range>,
    pub tables: Vec<String>,
}

impl Sheet {
    /// The cell at (col, row), when the sheet has one.
    pub fn cell(&self, col: u32, row: u32) -> Option<&Cell> {
        let index = self.rows.binary_search_by_key(&row, |r| r.index).ok()?;
        let cells = &self.rows[index].cells;
        let at = cells.binary_search_by_key(&col, |c| c.col).ok()?;
        Some(&cells[at])
    }

    pub fn row(&self, row: u32) -> Option<&Row> {
        self.rows
            .binary_search_by_key(&row, |r| r.index)
            .ok()
            .map(|index| &self.rows[index])
    }

    pub fn col_spec(&self, col: u32) -> Option<&ColSpec> {
        self.cols
            .iter()
            .find(|spec| (spec.min..=spec.max).contains(&col))
    }
}

/// A shared string: plain text, or text with runs.
#[derive(Clone, Debug)]
pub enum Shared {
    Plain(Rc<str>),
    Rich(Rc<Rich>),
}

/// Reads a rich text element (`si`, `is`, `text`): its plain text and runs.
pub fn rich_text(
    xml: &Xml,
    node: crate::xml::NodeId,
    styles: &Styles,
    theme: &crate::theme::Theme,
) -> Shared {
    let runs: Vec<_> = xml.children_named(node, Ns::X, "r").collect();
    if runs.is_empty() {
        let text = xml
            .child(node, Ns::X, "t")
            .map_or_else(String::new, |t| xml.text(t).into_owned());
        return Shared::Plain(Rc::from(text));
    }
    let mut rich = Rich::default();
    for run in runs {
        let text = xml
            .child(run, Ns::X, "t")
            .map_or_else(String::new, |t| xml.text(t).into_owned());
        let font = xml
            .child(run, Ns::X, "rPr")
            .map(|pr| Font::parse(xml, pr, theme, &styles.palette))
            .unwrap_or_default();
        let start = rich.text.len();
        rich.text.push_str(&text);
        rich.runs.push((start..rich.text.len(), font));
    }
    Shared::Rich(Rc::new(rich))
}

/// Reads the shared string table.
pub fn shared_strings(
    text: &str,
    styles: &Styles,
    theme: &crate::theme::Theme,
) -> Result<Vec<Shared>, GoatError> {
    let mut reader = Reader::new(text);
    let src = reader.src();
    let mut out = Vec::new();
    let wrap = |message: crate::xml::XmlError| {
        GoatError::message(format!("the shared strings are not valid XML: {message}"))
    };
    loop {
        let shared = match reader.next_token().map_err(wrap)? {
            Token::Start(tag) if tag.local() == "si" && tag.empty => Shared::Plain(Rc::from("")),
            Token::Start(tag) if tag.local() == "si" => {
                let span_start = src[..reader.position()].rfind('<').unwrap_or(0);
                reader.skip_element().map_err(wrap)?;
                let span = &src[span_start..reader.position()];
                // Plain strings, by far the most common, skip building a tree.
                if !span.contains("<r>") && !span.contains(":r>") && !span.contains("<r ") {
                    Shared::Plain(Rc::from(plain_text(span).map_err(wrap)?))
                } else {
                    let xml = fragment(src, span).map_err(wrap)?;
                    let root = xml.root();
                    let si = xml.children(root).next().unwrap_or(root);
                    rich_text(&xml, si, styles, theme)
                }
            }
            Token::Eof => break,
            _ => continue,
        };
        out.push(shared);
        if out.len().is_power_of_two() {
            pdf_host::memory::check_items(out.len() as u64, 64).map_err(|shortfall| {
                GoatError::message(format!("the shared strings {shortfall}"))
            })?;
        }
    }
    Ok(out)
}

/// The text of every `t` element in a span, phonetic runs left out.
fn plain_text(span: &str) -> Result<String, crate::xml::XmlError> {
    let mut reader = Reader::new(span);
    let mut out = String::new();
    let mut in_text = false;
    let mut skip_depth = 0usize;
    loop {
        match reader.next_token()? {
            Token::Start(tag) => {
                if skip_depth > 0 {
                    if !tag.empty {
                        skip_depth += 1;
                    }
                } else if tag.local() == "rPh" && !tag.empty {
                    skip_depth = 1;
                } else if tag.local() == "t" && !tag.empty {
                    in_text = true;
                }
            }
            Token::End(name) => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                } else if crate::xml::local_name(name) == "t" {
                    in_text = false;
                }
            }
            Token::Text(raw) if in_text && skip_depth == 0 => out.push_str(&value(raw, false)?),
            Token::CData(raw) if in_text && skip_depth == 0 => out.push_str(raw),
            Token::Eof => break,
            _ => {}
        }
    }
    Ok(out)
}

/// A piece of a part parsed on its own, inside a copy of the part's root start tag so its
/// namespace prefixes resolve.
fn fragment(whole: &str, span: &str) -> Result<Xml, crate::xml::XmlError> {
    let body = whole.trim_start_matches('\u{feff}');
    let mut reader = Reader::new(body);
    let mut root = None;
    loop {
        match reader.next_token()? {
            Token::Start(tag) => {
                root = Some((tag.name, reader.position()));
                break;
            }
            Token::Eof => break,
            _ => {}
        }
    }
    let Some((name, end)) = root else {
        return Xml::parse_str(span.to_owned());
    };
    let start = body[..end].rfind('<').unwrap_or(0);
    let mut open = body[start..end].to_owned();
    if open.ends_with("/>") {
        open.truncate(open.len() - 2);
        open.push('>');
    }
    Xml::parse_str(format!("{open}{span}</{name}>"))
}

/// The state of reading one row's cells.
struct SharedFormula {
    anchor: (u32, u32),
    text: String,
}

/// Reads a worksheet part.
pub fn parse_sheet(
    text: &str,
    strings: &[Shared],
    styles: &Styles,
    theme: &crate::theme::Theme,
) -> Result<Sheet, GoatError> {
    let wrap = |message: crate::xml::XmlError| {
        GoatError::message(format!("a worksheet is not valid XML: {message}"))
    };
    let mut sheet = Sheet {
        show_grid: true,
        ..Sheet::default()
    };
    let mut reader = Reader::new(text);
    let src = reader.src();
    // The root element.
    loop {
        match reader.next_token().map_err(wrap)? {
            Token::Start(_) => break,
            Token::Eof => return fail("a worksheet part is empty"),
            _ => {}
        }
    }
    let mut shared: Vec<Option<SharedFormula>> = Vec::new();
    let mut cell_count: u64 = 0;
    loop {
        let token = reader.next_token().map_err(wrap)?;
        let tag = match token {
            Token::Start(tag) => tag,
            Token::Eof | Token::End(_) => break,
            _ => continue,
        };
        match tag.local() {
            "sheetData" if !tag.empty => {
                read_rows(
                    &mut reader,
                    &mut sheet,
                    strings,
                    &mut shared,
                    &mut cell_count,
                )
                .map_err(wrap)?;
            }
            "row" | "c" => {}
            _ => {
                let begin = src[..reader.position()].rfind('<').unwrap_or(0);
                if !tag.empty {
                    reader.skip_element().map_err(wrap)?;
                }
                let span = &src[begin..reader.position()];
                let xml = fragment(src, span).map_err(wrap)?;
                let root = xml.root();
                if let Some(node) = xml.children(root).next() {
                    section(&mut sheet, &xml, node, styles, theme);
                }
            }
        }
    }
    sheet.rows.sort_by_key(|row| row.index);
    sheet.rows.dedup_by_key(|row| row.index);
    for row in &mut sheet.rows {
        row.cells.sort_by_key(|cell| cell.col);
        row.cells.dedup_by_key(|cell| cell.col);
    }
    Ok(sheet)
}

fn attr<'a>(
    tag: &Tag<'a>,
    name: &str,
) -> Result<Option<std::borrow::Cow<'a, str>>, crate::xml::XmlError> {
    tag.attr(name)
}

fn read_rows(
    reader: &mut Reader<'_>,
    sheet: &mut Sheet,
    strings: &[Shared],
    shared: &mut Vec<Option<SharedFormula>>,
    cell_count: &mut u64,
) -> Result<(), crate::xml::XmlError> {
    let mut next_row = 0u32;
    loop {
        let tag = match reader.next_token()? {
            Token::Start(tag) => tag,
            Token::End(_) | Token::Eof => return Ok(()),
            _ => continue,
        };
        if tag.local() != "row" {
            if !tag.empty {
                reader.skip_element()?;
            }
            continue;
        }
        let index = attr(&tag, "r")?
            .and_then(|r| r.parse::<u32>().ok())
            .filter(|r| *r > 0)
            .map_or(next_row, |r| r - 1);
        next_row = index + 1;
        let flag = |name: &str| -> Result<bool, crate::xml::XmlError> {
            Ok(attr(&tag, name)?.is_some_and(|v| v == "1" || v == "true"))
        };
        let custom_format = flag("customFormat")?;
        let mut row = Row {
            index,
            height: attr(&tag, "ht")?.and_then(|h| h.parse().ok()),
            hidden: flag("hidden")?,
            style: if custom_format {
                attr(&tag, "s")?.and_then(|s| s.parse().ok())
            } else {
                None
            },
            cells: Vec::new(),
        };
        if !tag.empty {
            read_cells(reader, &mut row, strings, shared)?;
        }
        *cell_count += row.cells.len() as u64;
        if !row.cells.is_empty() || row.height.is_some() || row.hidden || row.style.is_some() {
            sheet.rows.push(row);
        }
        if sheet.rows.len().is_power_of_two() {
            pdf_host::memory::check_items(*cell_count + sheet.rows.len() as u64, 64).map_err(
                |shortfall| crate::xml::XmlError(format!("the sheet's cells {shortfall}")),
            )?;
        }
    }
}

fn read_cells(
    reader: &mut Reader<'_>,
    row: &mut Row,
    strings: &[Shared],
    shared: &mut Vec<Option<SharedFormula>>,
) -> Result<(), crate::xml::XmlError> {
    let mut next_col = 0u32;
    loop {
        let tag = match reader.next_token()? {
            Token::Start(tag) => tag,
            Token::End(_) | Token::Eof => return Ok(()),
            _ => continue,
        };
        if tag.local() != "c" {
            if !tag.empty {
                reader.skip_element()?;
            }
            continue;
        }
        let col = attr(&tag, "r")?
            .and_then(|r| parse_ref(&r))
            .map_or(next_col, |(c, _)| c);
        next_col = col + 1;
        let style: u32 = attr(&tag, "s")?.and_then(|s| s.parse().ok()).unwrap_or(0);
        let kind = attr(&tag, "t")?.map(|t| t.into_owned());
        let mut raw_value: Option<String> = None;
        let mut inline: Option<Shared> = None;
        let mut formula: Option<String> = None;
        if !tag.empty {
            loop {
                let inner = match reader.next_token()? {
                    Token::Start(inner) => inner,
                    Token::End(_) => break,
                    Token::Eof => return Ok(()),
                    _ => continue,
                };
                match inner.local() {
                    "v" if !inner.empty => raw_value = Some(element_text(reader)?),
                    "f" => {
                        let shared_kind = attr(&inner, "t")?.is_some_and(|t| t == "shared");
                        let index = attr(&inner, "si")?.and_then(|s| s.parse::<usize>().ok());
                        let text = if inner.empty {
                            String::new()
                        } else {
                            element_text(reader)?
                        };
                        formula = match (shared_kind, index) {
                            (true, Some(index)) if !text.is_empty() => {
                                if shared.len() <= index {
                                    shared.resize_with(index + 1, || None);
                                }
                                shared[index] = Some(SharedFormula {
                                    anchor: (col, row.index),
                                    text: text.clone(),
                                });
                                Some(text)
                            }
                            (true, Some(index)) => {
                                shared.get(index).and_then(Option::as_ref).map(|base| {
                                    crate::formula::shift(
                                        &base.text,
                                        col as i64 - base.anchor.0 as i64,
                                        row.index as i64 - base.anchor.1 as i64,
                                    )
                                })
                            }
                            _ if text.is_empty() => None,
                            _ => Some(text),
                        };
                    }
                    "is" if !inner.empty => {
                        let begin = reader.src()[..reader.position()].rfind('<').unwrap_or(0);
                        reader.skip_element()?;
                        let span = &reader.src()[begin..reader.position()];
                        inline = Some(if span.contains("<r>") || span.contains(":r>") {
                            let xml = fragment(reader.src(), span)?;
                            let root = xml.root();
                            let node = xml.children(root).next().unwrap_or(root);
                            rich_text(
                                &xml,
                                node,
                                &Styles::default(),
                                &crate::theme::Theme::default(),
                            )
                        } else {
                            Shared::Plain(Rc::from(plain_text(span)?))
                        });
                    }
                    _ => {
                        if !inner.empty {
                            reader.skip_element()?;
                        }
                    }
                }
            }
        }
        let value = match kind.as_deref() {
            Some("s") => raw_value
                .and_then(|v| v.trim().parse::<usize>().ok())
                .and_then(|index| strings.get(index))
                .map_or(Value::Empty, |shared| match shared {
                    Shared::Plain(text) => Value::Text(Rc::clone(text)),
                    Shared::Rich(rich) => Value::Rich(Rc::clone(rich)),
                }),
            Some("inlineStr") => match inline {
                Some(Shared::Plain(text)) => Value::Text(text),
                Some(Shared::Rich(rich)) => Value::Rich(rich),
                None => Value::Empty,
            },
            Some("str") => raw_value.map_or(Value::Empty, |v| Value::Text(Rc::from(v))),
            Some("b") => raw_value.map_or(Value::Empty, |v| Value::Bool(v.trim() == "1")),
            Some("e") => raw_value.map_or(Value::Empty, |v| Value::Error(Rc::from(v))),
            // Numbers, and ISO dates written by some producers.
            _ => raw_value.map_or(Value::Empty, |v| {
                v.trim()
                    .parse::<f64>()
                    .map_or_else(|_| Value::Text(Rc::from(v)), Value::Number)
            }),
        };
        row.cells.push(Cell {
            col,
            style,
            value,
            formula: formula.map(Rc::from),
        });
    }
}

/// The text inside the element whose start tag was just read, up to its end tag.
fn element_text(reader: &mut Reader<'_>) -> Result<String, crate::xml::XmlError> {
    let mut out = String::new();
    loop {
        match reader.next_token()? {
            Token::Text(raw) => out.push_str(&value(raw, false)?),
            Token::CData(raw) => out.push_str(raw),
            Token::End(_) | Token::Eof => return Ok(out),
            Token::Start(tag) if !tag.empty => reader.skip_element()?,
            _ => {}
        }
    }
}

/// Reads one top-level element of a worksheet other than its cells.
fn section(
    sheet: &mut Sheet,
    xml: &Xml,
    node: crate::xml::NodeId,
    styles: &Styles,
    theme: &crate::theme::Theme,
) {
    let attr =
        |n: crate::xml::NodeId, name: &str| xml.attr(n, Ns::None, name).map(|v| v.into_owned());
    let flag = |n: crate::xml::NodeId, name: &str| {
        xml.attr(n, Ns::None, name)
            .is_some_and(|v| v == "1" || v == "true")
    };
    let number = |n: crate::xml::NodeId, name: &str| {
        xml.attr(n, Ns::None, name)
            .and_then(|v| v.parse::<f32>().ok())
    };
    match xml.local(node) {
        "sheetPr" => {
            if let Some(setup) = xml.child(node, Ns::X, "pageSetUpPr") {
                sheet.page.fit = flag(setup, "fitToPage");
            }
        }
        "dimension" => sheet.dimension = attr(node, "ref").and_then(|r| parse_range(&r)),
        "sheetViews" => {
            if let Some(view) = xml.child(node, Ns::X, "sheetView") {
                sheet.show_grid = !xml
                    .attr(view, Ns::None, "showGridLines")
                    .is_some_and(|v| v == "0" || v == "false");
                sheet.right_to_left = flag(view, "rightToLeft");
            }
        }
        "sheetFormatPr" => {
            sheet.default_row_height = number(node, "defaultRowHeight");
            sheet.default_col_width = number(node, "defaultColWidth");
            sheet.base_col_width = number(node, "baseColWidth");
            sheet.zero_height = flag(node, "zeroHeight");
        }
        "cols" => {
            for col in xml.children_named(node, Ns::X, "col") {
                let min = number(col, "min").map_or(1, |v| v.max(1.0) as u32);
                let max = number(col, "max").map_or(min, |v| v.max(1.0) as u32);
                sheet.cols.push(ColSpec {
                    min: min - 1,
                    max: max.max(min) - 1,
                    width: number(col, "width"),
                    hidden: flag(col, "hidden"),
                    style: number(col, "style").map_or(0, |v| v as u32),
                });
            }
        }
        "mergeCells" => {
            sheet.merges = xml
                .children_named(node, Ns::X, "mergeCell")
                .filter_map(|m| attr(m, "ref"))
                .filter_map(|r| parse_range(&r))
                .collect();
        }
        "conditionalFormatting" => {
            let ranges: Vec<Range> = attr(node, "sqref")
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(parse_range)
                .collect();
            for rule in xml.children_named(node, Ns::X, "cfRule") {
                sheet
                    .rules
                    .push(parse_rule(xml, rule, ranges.clone(), styles, theme));
            }
        }
        "hyperlinks" => {
            for link in xml.children_named(node, Ns::X, "hyperlink") {
                if let Some(range) = attr(link, "ref").and_then(|r| parse_range(&r)) {
                    sheet.links.push((
                        range,
                        xml.attr(link, Ns::R, "id").map(|v| v.into_owned()),
                        attr(link, "location"),
                    ));
                }
            }
        }
        "printOptions" => {
            sheet.page.gridlines = flag(node, "gridLines");
            sheet.page.headings = flag(node, "headings");
            sheet.page.center_h = flag(node, "horizontalCentered");
            sheet.page.center_v = flag(node, "verticalCentered");
        }
        "pageMargins" => {
            let defaults = sheet.page.margins;
            sheet.page.margins = [
                number(node, "left").unwrap_or(defaults[0]),
                number(node, "right").unwrap_or(defaults[1]),
                number(node, "top").unwrap_or(defaults[2]),
                number(node, "bottom").unwrap_or(defaults[3]),
                number(node, "header").unwrap_or(defaults[4]),
                number(node, "footer").unwrap_or(defaults[5]),
            ];
        }
        "pageSetup" => {
            sheet.page.paper = number(node, "paperSize").map_or(1, |v| v as u32);
            sheet.page.landscape = attr(node, "orientation").is_some_and(|o| o == "landscape");
            sheet.page.scale = number(node, "scale").unwrap_or(100.0);
            sheet.page.fit_width = number(node, "fitToWidth").map_or(1, |v| v as u32);
            sheet.page.fit_height = number(node, "fitToHeight").map_or(1, |v| v as u32);
            sheet.page.over_then_down =
                attr(node, "pageOrder").is_some_and(|o| o == "overThenDown");
            if flag(node, "useFirstPageNumber") {
                sheet.page.first_page = number(node, "firstPageNumber").map(|v| v as i64);
            }
            let length = |name: &str| {
                attr(node, name).and_then(|value| {
                    let value = value.trim();
                    let (number, unit) = value.split_at(
                        value
                            .find(|c: char| c.is_ascii_alphabetic())
                            .unwrap_or(value.len()),
                    );
                    let number: f32 = number.parse().ok()?;
                    Some(match unit {
                        "mm" => number / 25.4,
                        "cm" => number / 2.54,
                        _ => number,
                    })
                })
            };
            if let (Some(w), Some(h)) = (length("paperWidth"), length("paperHeight")) {
                sheet.page.paper_size = Some((w, h));
            }
        }
        "headerFooter" => {
            let text = |name: &str| {
                xml.child(node, Ns::X, name)
                    .map(|n| xml.text(n).into_owned())
                    .filter(|t| !t.is_empty())
            };
            sheet.page.header = text("oddHeader");
            sheet.page.footer = text("oddFooter");
            sheet.page.even_header = text("evenHeader");
            sheet.page.even_footer = text("evenFooter");
            sheet.page.first_header = text("firstHeader");
            sheet.page.first_footer = text("firstFooter");
            sheet.page.different_first = flag(node, "differentFirst");
            sheet.page.different_odd_even = flag(node, "differentOddEven");
        }
        "rowBreaks" | "colBreaks" => {
            let breaks: Vec<u32> = xml
                .children_named(node, Ns::X, "brk")
                .filter_map(|b| number(b, "id"))
                .map(|id| id as u32)
                .collect();
            if xml.local(node) == "rowBreaks" {
                sheet.row_breaks = breaks;
            } else {
                sheet.col_breaks = breaks;
            }
        }
        "drawing" => sheet.drawing = xml.attr(node, Ns::R, "id").map(|v| v.into_owned()),
        "legacyDrawing" => {
            sheet.legacy_drawing = xml.attr(node, Ns::R, "id").map(|v| v.into_owned());
        }
        "tableParts" => {
            sheet.tables = xml
                .children(node)
                .filter_map(|part| xml.attr(part, Ns::R, "id").map(|v| v.into_owned()))
                .collect();
        }
        _ => {}
    }
}

fn parse_rule(
    xml: &Xml,
    node: crate::xml::NodeId,
    ranges: Vec<Range>,
    styles: &Styles,
    theme: &crate::theme::Theme,
) -> Rule {
    let attr = |name: &str| xml.attr(node, Ns::None, name).map(|v| v.into_owned());
    let flag = |name: &str| attr(name).is_some_and(|v| v == "1" || v == "true");
    let mut rule = Rule {
        ranges,
        kind: attr("type").unwrap_or_default(),
        dxf: attr("dxfId").and_then(|v| v.parse().ok()),
        priority: attr("priority").and_then(|v| v.parse().ok()).unwrap_or(0),
        stop: flag("stopIfTrue"),
        operator: attr("operator"),
        formulas: xml
            .children_named(node, Ns::X, "formula")
            .map(|f| xml.text(f).into_owned())
            .collect(),
        text: attr("text"),
        rank: attr("rank").and_then(|v| v.parse().ok()),
        percent: flag("percent"),
        bottom: flag("bottom"),
        above: !attr("aboveAverage").is_some_and(|v| v == "0" || v == "false"),
        equal_average: flag("equalAverage"),
        std_dev: attr("stdDev").and_then(|v| v.parse().ok()),
        time_period: attr("timePeriod"),
        ..Rule::default()
    };
    for kind in ["colorScale", "dataBar", "iconSet"] {
        if let Some(spec) = xml.child(node, Ns::X, kind) {
            rule.points = xml
                .children_named(spec, Ns::X, "cfvo")
                .map(|v| {
                    (
                        xml.attr(v, Ns::None, "type")
                            .map_or_else(String::new, |t| t.into_owned()),
                        xml.attr(v, Ns::None, "val").map(|t| t.into_owned()),
                    )
                })
                .collect();
            rule.colors = xml
                .children_named(spec, Ns::X, "color")
                .filter_map(|c| super::styles::color(xml, c, theme, &styles.palette))
                .collect();
            if kind == "iconSet" {
                rule.icon_set = Some(
                    xml.attr(spec, Ns::None, "iconSet")
                        .map_or_else(|| "3TrafficLights1".to_owned(), |v| v.into_owned()),
                );
            }
        }
    }
    rule
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_name_columns_by_letters() {
        assert_eq!(parse_ref("A1"), Some((0, 0)));
        assert_eq!(parse_ref("$AB$12"), Some((27, 11)));
        assert_eq!(parse_ref("XFD1048576"), Some((16383, 1_048_575)));
        assert_eq!(parse_ref("1A"), None);
        assert_eq!(
            parse_range("C3:A1"),
            Some(Range {
                c1: 0,
                r1: 0,
                c2: 2,
                r2: 2
            })
        );
        assert_eq!(
            parse_range("B:C").map(|r| (r.c1, r.c2, r.r1)),
            Some((1, 2, 0))
        );
        assert_eq!(
            parse_range("2:4").map(|r| (r.r1, r.r2, r.c1)),
            Some((1, 3, 0))
        );
    }
}
