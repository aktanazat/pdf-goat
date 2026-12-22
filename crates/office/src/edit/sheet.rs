//! Excel operations: cell values and formulas, ranges, formats, sheets added, renamed,
//! and deleted, rows and columns inserted and deleted with every reference moved, merges,
//! and sizes; then every formula that depends on a changed cell is recalculated.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::rc::Rc;

use goat_common::GoatError;
use serde_json::Value;

use crate::formula::eval::{self, Source, Unsupported, V};
use crate::sheet::cells::{Range, column_name, parse_range, parse_ref};
use crate::xml::{NodeId, Ns, Xml};

use super::refs::{self, Move, range_text};
use super::{Edits, Op, escape, escape_attr};

pub const OPERATIONS: &[&str] = &[
    "set",
    "set_range",
    "format",
    "merge",
    "unmerge",
    "column_width",
    "row_height",
    "insert_rows",
    "delete_rows",
    "insert_columns",
    "delete_columns",
    "add_sheet",
    "rename_sheet",
    "delete_sheet",
];

const WORKSHEET_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml";

/// The schema order of a worksheet's children.
const SHEET_ORDER: &[&str] = &[
    "sheetPr",
    "dimension",
    "sheetViews",
    "sheetFormatPr",
    "cols",
    "sheetData",
    "sheetCalcPr",
    "sheetProtection",
    "protectedRanges",
    "scenarios",
    "autoFilter",
    "sortState",
    "dataConsolidate",
    "customSheetViews",
    "mergeCells",
    "phoneticPr",
    "conditionalFormatting",
    "dataValidations",
    "hyperlinks",
    "printOptions",
    "pageMargins",
    "pageSetup",
    "headerFooter",
    "rowBreaks",
    "colBreaks",
    "customProperties",
    "cellWatches",
    "ignoredErrors",
    "smartTags",
    "drawing",
    "legacyDrawing",
    "legacyDrawingHF",
    "picture",
    "oleObjects",
    "controls",
    "webPublishItems",
    "tableParts",
    "extLst",
];

/// A value as a cell stores it: its type (`None` for a number) and the text of its
/// `<v>`. Numbers are written plainly when whole and otherwise in the shortest form that
/// reads back exactly; a number that is not finite, which no cell holds, is `#NUM!`.
fn stored(value: &V) -> (Option<&'static str>, String) {
    match value {
        // A formula that reads an empty cell shows 0.
        V::Blank | V::Array(_) => (None, "0".to_owned()),
        V::Num(n) if !n.is_finite() => (Some("e"), "#NUM!".to_owned()),
        V::Num(n) if n.fract() == 0.0 && n.abs() < 1e15 => (None, format!("{}", *n as i64)),
        V::Num(n) if *n != 0.0 && (n.abs() >= 1e15 || n.abs() < 1e-5) => {
            let mut out = String::new();
            let _ = write!(out, "{n:E}");
            (None, out)
        }
        V::Num(n) => (None, format!("{n}")),
        V::Text(t) => (Some("str"), t.to_string()),
        V::Bool(b) => (Some("b"), u8::from(*b).to_string()),
        V::Err(e) => (Some("e"), (*e).to_owned()),
    }
}

/// A sheet entry of the workbook part.
pub struct Entry {
    pub name: String,
    node: NodeId,
    pub part: String,
    rid: String,
}

pub fn entries(edits: &mut Edits<'_>, main: &str) -> Result<Vec<Entry>, GoatError> {
    let rels = edits.rels(main)?;
    let xml = edits.read(main)?;
    let Some(list) = xml.child(xml.root(), Ns::X, "sheets") else {
        return Ok(Vec::new());
    };
    Ok(xml
        .children_named(list, Ns::X, "sheet")
        .filter_map(|node| {
            let rid = xml.attr(node, Ns::R, "id")?.into_owned();
            let part = rels.get(&rid)?.target.clone();
            Some(Entry {
                name: xml.attr(node, Ns::None, "name")?.into_owned(),
                node,
                part,
                rid,
            })
        })
        .collect())
}

fn sheet_part(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    name: &str,
) -> Result<String, GoatError> {
    let list = entries(edits, main)?;
    match list.iter().find(|e| e.name.eq_ignore_ascii_case(name)) {
        Some(entry) => Ok(entry.part.clone()),
        None => op.fail(format!(
            "the workbook has no sheet {name:?}; its sheets are {:?}",
            list.iter().map(|e| e.name.as_str()).collect::<Vec<_>>()
        )),
    }
}

/// The sheet an operation names, or the first sheet.
fn sheet_of(edits: &mut Edits<'_>, main: &str, op: &Op<'_>) -> Result<(String, String), GoatError> {
    match op.opt_str("sheet")? {
        Some(name) => Ok((name.to_owned(), sheet_part(edits, main, op, name)?)),
        None => {
            let list = entries(edits, main)?;
            match list.first() {
                Some(first) => Ok((first.name.clone(), first.part.clone())),
                None => op.fail("the workbook has no sheets"),
            }
        }
    }
}

fn put_ordered(xml: &mut Xml, parent: NodeId, node: NodeId, order: &[&str]) {
    let local = xml.local(node).to_owned();
    if let Some(existing) = xml.children(parent).find(|&c| xml.local(c) == local) {
        xml.insert_before(existing, node);
        xml.detach(existing);
        return;
    }
    let rank = |name: &str| order.iter().position(|o| *o == name).unwrap_or(order.len());
    let mine = rank(&local);
    match xml.children(parent).find(|&c| rank(xml.local(c)) > mine) {
        Some(later) => xml.insert_before(later, node),
        None => xml.append_child(parent, node),
    }
}

/// The worksheet child `local`, created in its schema place when missing.
fn sheet_child(xml: &mut Xml, local: &str) -> Result<NodeId, GoatError> {
    let root = xml.root();
    if let Some(found) = xml.children(root).find(|&c| xml.local(c) == local) {
        return Ok(found);
    }
    let node = x_fragment(xml, &format!("<{local}/>"))?;
    put_ordered(xml, root, node, SHEET_ORDER);
    Ok(node)
}

/// Spreadsheet elements in the part's own prefix for the main namespace.
fn x_fragment(xml: &mut Xml, text: &str) -> Result<NodeId, GoatError> {
    let prefix = main_prefix(xml);
    let text = if prefix.is_empty() {
        text.to_owned()
    } else {
        prefixed(text, &prefix)
    };
    let declarations = if prefix.is_empty() {
        format!(" xmlns=\"{}\"", super::NAMESPACES[6].1)
    } else {
        format!(" xmlns:{prefix}=\"{}\"", super::NAMESPACES[6].1)
    };
    let parsed = Xml::parse_str(format!(
        "<holder{declarations} xmlns:r=\"{}\">{text}</holder>",
        super::RELATIONSHIPS
    ))
    .map_err(|error| GoatError::message(format!("an operation built invalid XML: {error}")))?;
    let holder = parsed.root();
    let node = parsed
        .children(holder)
        .next()
        .ok_or_else(|| GoatError::message("an operation built an empty element"))?;
    Ok(xml.import(&parsed, node))
}

/// The prefix the part binds to the SpreadsheetML namespace, empty when it is the default.
fn main_prefix(xml: &Xml) -> String {
    let name = xml.name(xml.root());
    name.split_once(':')
        .map_or_else(String::new, |(p, _)| p.to_owned())
}

/// `text` with every element name given `prefix`, attributes left alone.
fn prefixed(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        out.push(ch);
        if ch == '<' {
            if chars.peek() == Some(&'/') {
                out.push('/');
                chars.next();
            }
            if chars.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                out.push_str(prefix);
                out.push(':');
            }
        }
    }
    out
}

pub fn attr_u32(xml: &Xml, node: NodeId, name: &str) -> Option<u32> {
    xml.attr(node, Ns::None, name).and_then(|v| v.parse().ok())
}

/// The format column `col` (from 0) gives its cells, from the sheet's column list.
fn column_style(xml: &Xml, col: u32) -> Option<String> {
    let cols = xml.child(xml.root(), Ns::X, "cols")?;
    xml.children_named(cols, Ns::X, "col")
        .find(|&c| {
            attr_u32(xml, c, "min").is_some_and(|m| m <= col + 1)
                && attr_u32(xml, c, "max").is_some_and(|m| m > col)
        })
        .and_then(|c| xml.attr(c, Ns::None, "style").map(|s| s.into_owned()))
        .filter(|s| s != "0")
}

/// The row element for `row` (from 0), created in order when missing.
fn row_node(xml: &mut Xml, data: NodeId, row: u32) -> Result<NodeId, GoatError> {
    let mut before = None;
    for node in xml.children_named(data, Ns::X, "row") {
        match attr_u32(xml, node, "r").and_then(|r| r.checked_sub(1)) {
            Some(r) if r == row => return Ok(node),
            Some(r) if r > row => {
                before = Some(node);
                break;
            }
            _ => {}
        }
    }
    let node = x_fragment(xml, &format!("<row r=\"{}\"/>", row + 1))?;
    match before {
        Some(before) => xml.insert_before(before, node),
        None => xml.append_child(data, node),
    }
    Ok(node)
}

/// The cell element at (col, row), created in order when missing.
pub fn cell_node(xml: &mut Xml, col: u32, row: u32) -> Result<NodeId, GoatError> {
    let data = sheet_child(xml, "sheetData")?;
    let row_element = row_node(xml, data, row)?;
    let mut before = None;
    for node in xml.children_named(row_element, Ns::X, "c") {
        match xml.attr(node, Ns::None, "r").and_then(|r| parse_ref(&r)) {
            Some((c, _)) if c == col => return Ok(node),
            Some((c, _)) if c > col => {
                before = Some(node);
                break;
            }
            _ => {}
        }
    }
    let node = x_fragment(xml, &format!("<c r=\"{}{}\"/>", column_name(col), row + 1))?;
    // A new cell takes its row's format, or else its column's, as Excel gives it.
    let row_style = xml
        .attr(row_element, Ns::None, "s")
        .map(|s| s.into_owned())
        .filter(|_| {
            xml.attr(row_element, Ns::None, "customFormat")
                .is_some_and(|v| v == "1" || v == "true")
        });
    if let Some(style) = row_style.or_else(|| column_style(xml, col)) {
        xml.set_attr(node, "s", &style);
    }
    match before {
        Some(before) => xml.insert_before(before, node),
        None => xml.append_child(row_element, node),
    }
    Ok(node)
}

/// Empties a cell of its value and formula.
fn clear(xml: &mut Xml, cell: NodeId) {
    let children: Vec<NodeId> = xml.children(cell).collect();
    for child in children {
        xml.detach(child);
    }
    xml.remove_attr(cell, "t");
}

/// Writes `text` into a cell as text.
pub fn write_text(xml: &mut Xml, cell: NodeId, text: &str) -> Result<(), GoatError> {
    clear(xml, cell);
    xml.set_attr(cell, "t", "inlineStr");
    let is = x_fragment(
        xml,
        &format!("<is><t xml:space=\"preserve\">{}</t></is>", escape(text)),
    )?;
    xml.append_child(cell, is);
    Ok(())
}

/// Writes `formula` (without its `=`) into a cell, refusing one no spreadsheet takes.
fn write_formula(xml: &mut Xml, cell: NodeId, formula: &str) -> Result<(), GoatError> {
    eval::syntax(formula).map_err(|why| {
        GoatError::message(format!(
            "={formula} is not a formula: {why}; to store it as text, start it with '"
        ))
    })?;
    clear(xml, cell);
    let f = x_fragment(xml, &format!("<f>{}</f>", escape(formula)))?;
    xml.append_child(cell, f);
    Ok(())
}

/// How a value's text is written.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Text {
    /// As it is.
    Literal,
    /// A formula when it starts with `=`; text after a leading `'` as it is.
    Typed,
}

/// Writes a value into a cell: a number, text, a boolean, or nothing; `Text::Typed`
/// text is read as a user types it into a cell.
fn write_value(xml: &mut Xml, cell: NodeId, value: &Value, text: Text) -> Result<(), GoatError> {
    match value {
        Value::Null => clear(xml, cell),
        Value::Number(n) => {
            let Some(n) = n.as_f64().filter(|n| n.is_finite()) else {
                return Err(GoatError::message("a cell number must be finite"));
            };
            clear(xml, cell);
            let (_, written) = stored(&V::Num(n));
            let v = x_fragment(xml, &format!("<v>{written}</v>"))?;
            xml.append_child(cell, v);
        }
        Value::Bool(b) => {
            clear(xml, cell);
            xml.set_attr(cell, "t", "b");
            let v = x_fragment(xml, &format!("<v>{}</v>", u8::from(*b)))?;
            xml.append_child(cell, v);
        }
        Value::String(value) if text == Text::Typed && value.starts_with('=') => {
            write_formula(xml, cell, &value[1..])?;
        }
        Value::String(value) if text == Text::Typed && value.starts_with('\'') => {
            write_text(xml, cell, &value[1..])?;
        }
        Value::String(value) => write_text(xml, cell, value)?,
        _ => {
            return Err(GoatError::message(
                "a cell value must be a number, text, true or false, or null",
            ));
        }
    }
    Ok(())
}

/// Readies the cells `cells` of a sheet part to be written one by one: shared formulas
/// among them are written out in full, and a write that would change part of an array
/// formula fails, as Excel refuses it.
fn prepare_writes(
    edits: &mut Edits<'_>,
    part: &str,
    sheet: &str,
    cells: &[(u32, u32)],
) -> Result<(), GoatError> {
    let xml = edits.read(part)?;
    let inside = |range: &Range, &(col, row): &(u32, u32)| {
        (range.c1..=range.c2).contains(&col) && (range.r1..=range.r2).contains(&row)
    };
    for array in refs::arrays(xml) {
        let size = u64::from(array.c2 - array.c1 + 1) * u64::from(array.r2 - array.r1 + 1);
        let covered = cells.iter().filter(|cell| inside(&array, cell)).count() as u64;
        if covered > 0 && covered < size && size > 1 {
            return crate::package::fail(format!(
                "{sheet}!{} holds one array formula; write all of its cells or none",
                range_text(&array)
            ));
        }
    }
    let written: std::collections::HashSet<(u32, u32)> = cells.iter().copied().collect();
    refs::unshare(edits, part, &|group, _| {
        group.iter().any(|cell| written.contains(cell))
    })
}

fn range_of(op: &Op<'_>, key: &str) -> Result<Range, GoatError> {
    let text = op.str(key)?;
    let range = parse_range(text)
        .ok_or_else(|| op.error(format!("{text:?} is not a range such as A1:C4")))?;
    on_sheet(op, range.c2, range.r2)?;
    Ok(range)
}

/// A cell position inside the sheet's 16,384 columns and 1,048,576 rows.
fn on_sheet(op: &Op<'_>, col: u32, row: u32) -> Result<(), GoatError> {
    if col >= 16_384 || row >= 1_048_576 {
        return op.fail(format!(
            "{}{} is past the end of the sheet (XFD1048576)",
            column_name(col),
            u64::from(row) + 1
        ));
    }
    Ok(())
}

fn cell_of(op: &Op<'_>, key: &str) -> Result<(u32, u32), GoatError> {
    let text = op.str(key)?;
    let (col, row) =
        parse_ref(text).ok_or_else(|| op.error(format!("{text:?} is not a cell such as B3")))?;
    on_sheet(op, col, row)?;
    Ok((col, row))
}

pub fn apply(edits: &mut Edits<'_>, main: &str, op: &Op<'_>) -> Result<(), GoatError> {
    match op.name {
        "set" => {
            op.only(&["sheet", "cell", "value", "formula"])?;
            let (name, part) = sheet_of(edits, main, op)?;
            let (col, row) = cell_of(op, "cell")?;
            let (value, formula) = (op.value("value"), op.opt_str("formula")?);
            if value.is_some() && formula.is_some() {
                return op.fail("give value or formula, not both");
            }
            prepare_writes(edits, &part, &name, &[(col, row)]).map_err(|e| op.error(e))?;
            let xml = edits.write(&part)?;
            let cell = cell_node(xml, col, row)?;
            // A value is stored as given, even text that starts with `=`.
            match (formula, value) {
                (Some(formula), _) => {
                    write_formula(xml, cell, formula.strip_prefix('=').unwrap_or(formula))
                }
                (None, Some(value)) => write_value(xml, cell, value, Text::Literal),
                (None, None) => write_value(xml, cell, &Value::Null, Text::Literal),
            }
            .map_err(|e| op.error(e))?;
            edits.changed_cells.insert((name, col, row));
            Ok(())
        }
        "set_range" => {
            op.only(&["sheet", "start", "values"])?;
            let (name, part) = sheet_of(edits, main, op)?;
            let (c0, r0) = if op.has("start") {
                cell_of(op, "start")?
            } else {
                (0, 0)
            };
            let rows = op.rows("values")?;
            let width = rows.iter().map(Vec::len).max().unwrap_or(0) as u64;
            if !rows.is_empty() && width > 0 {
                let end_col = u64::from(c0) + width - 1;
                let end_row = u64::from(r0) + rows.len() as u64 - 1;
                on_sheet(
                    op,
                    end_col.min(u64::from(u32::MAX)) as u32,
                    end_row.min(u64::from(u32::MAX)) as u32,
                )?;
            }
            let cells: Vec<(u32, u32)> = rows
                .iter()
                .enumerate()
                .flat_map(|(dr, row)| {
                    (0..row.len()).map(move |dc| (c0 + dc as u32, r0 + dr as u32))
                })
                .collect();
            prepare_writes(edits, &part, &name, &cells).map_err(|e| op.error(e))?;
            let xml = edits.write(&part)?;
            for (&(col, r), value) in cells.iter().zip(rows.iter().flatten()) {
                let cell = cell_node(xml, col, r)?;
                write_value(xml, cell, value, Text::Typed)
                    .map_err(|e| op.error(format!("{}{}: {e}", column_name(col), r + 1)))?;
            }
            edits
                .changed_cells
                .extend(cells.into_iter().map(|(col, r)| (name.clone(), col, r)));
            Ok(())
        }
        "format" => {
            op.only(&[
                "sheet",
                "range",
                "bold",
                "italic",
                "underline",
                "size",
                "color",
                "font",
                "fill",
                "number_format",
                "align",
                "vertical",
                "wrap",
                "border",
            ])?;
            let (_, part) = sheet_of(edits, main, op)?;
            let range = range_of(op, "range")?;
            let cells = u64::from(range.c2 - range.c1 + 1) * u64::from(range.r2 - range.r1 + 1);
            if range.r2 >= 1_048_575 || range.c2 >= 16_383 {
                return op.fail("format takes a range of cells, not whole rows or columns");
            }
            pdf_host::memory::check_items(cells, 64)
                .map_err(|shortfall| op.error(format!("the range {shortfall}")))?;
            let styles_part = edits
                .rels(main)?
                .by_kind("styles")
                .map(|r| r.target.clone())
                .ok_or_else(|| op.error("the workbook has no styles part"))?;
            // Every format in use in the range gets one derived format.
            let current: Vec<((u32, u32), u32)> = {
                let xml = edits.read(&part)?;
                let mut list = Vec::new();
                for row in range.r1..=range.r2 {
                    for col in range.c1..=range.c2 {
                        list.push(((col, row), existing_style(xml, col, row)));
                    }
                }
                list
            };
            let mut derived: HashMap<u32, u32> = HashMap::new();
            for &(_, style) in &current {
                if let std::collections::hash_map::Entry::Vacant(slot) = derived.entry(style) {
                    slot.insert(derive_format(edits, &styles_part, style, op)?);
                }
            }
            let xml = edits.write(&part)?;
            for ((col, row), style) in current {
                let cell = cell_node(xml, col, row)?;
                xml.set_attr(cell, "s", &derived[&style].to_string());
            }
            Ok(())
        }
        "merge" | "unmerge" => {
            op.only(&["sheet", "range"])?;
            let (_, part) = sheet_of(edits, main, op)?;
            let range = range_of(op, "range")?;
            let xml = edits.write(&part)?;
            let merges = sheet_child(xml, "mergeCells")?;
            let existing: Vec<(NodeId, Option<Range>)> = xml
                .children_named(merges, Ns::X, "mergeCell")
                .map(|n| {
                    (
                        n,
                        xml.attr(n, Ns::None, "ref").and_then(|r| parse_range(&r)),
                    )
                })
                .collect();
            let overlaps = |other: &Range| {
                other.c1 <= range.c2
                    && other.c2 >= range.c1
                    && other.r1 <= range.r2
                    && other.r2 >= range.r1
            };
            if op.name == "merge" {
                if existing
                    .iter()
                    .any(|(_, r)| r.as_ref().is_some_and(overlaps))
                {
                    return op.fail(format!(
                        "{} overlaps a merged range; unmerge it first",
                        range_text(&range)
                    ));
                }
                let node =
                    x_fragment(xml, &format!("<mergeCell ref=\"{}\"/>", range_text(&range)))?;
                xml.append_child(merges, node);
            } else {
                let mut found = false;
                for (node, r) in existing {
                    if r.as_ref().is_some_and(overlaps) {
                        xml.detach(node);
                        found = true;
                    }
                }
                if !found {
                    return op.fail(format!("no merged range overlaps {}", range_text(&range)));
                }
            }
            let count = xml.children_named(merges, Ns::X, "mergeCell").count();
            if count == 0 {
                xml.detach(merges);
            } else {
                xml.set_attr(merges, "count", &count.to_string());
            }
            Ok(())
        }
        "column_width" => {
            op.only(&["sheet", "columns", "width"])?;
            let (_, part) = sheet_of(edits, main, op)?;
            let text = op.str("columns")?;
            let (a, b) = text.split_once(':').unwrap_or((text, text));
            let column = |s: &str| parse_ref(&format!("{}1", s.trim())).map(|(c, _)| c);
            let (Some(first), Some(last)) = (column(a), column(b)) else {
                return op.fail(format!(
                    "{text:?} is not a column or columns such as B or B:D"
                ));
            };
            let (first, last) = (first.min(last), first.max(last));
            on_sheet(op, last, 0)?;
            let width = op.f64("width")?;
            if !(0.0..=255.0).contains(&width) {
                return op.fail("width must be from 0 to 255 characters");
            }
            let xml = edits.write(&part)?;
            set_column_width(xml, first, last, width)
        }
        "row_height" => {
            op.only(&["sheet", "rows", "height"])?;
            let (_, part) = sheet_of(edits, main, op)?;
            let text = match op.value("rows") {
                Some(Value::Number(n)) => n.to_string(),
                _ => op.str("rows")?.to_owned(),
            };
            let (a, b) = text.split_once(':').unwrap_or((&text, &text));
            let (Ok(first), Ok(last)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) else {
                return op.fail(format!("{text:?} is not a row or rows such as 3 or 3:7"));
            };
            if first == 0 || last == 0 {
                return op.fail("rows are numbered from 1");
            }
            on_sheet(op, 0, first.max(last) - 1)?;
            let height = op.f64("height")?;
            if !(0.0..=409.0).contains(&height) {
                return op.fail("height must be from 0 to 409 points");
            }
            let xml = edits.write(&part)?;
            let data = sheet_child(xml, "sheetData")?;
            for row in first.min(last)..=first.max(last) {
                let node = row_node(xml, data, row - 1)?;
                xml.set_attr(node, "ht", &height.to_string());
                xml.set_attr(node, "customHeight", "1");
            }
            Ok(())
        }
        "insert_rows" | "delete_rows" | "insert_columns" | "delete_columns" => {
            op.only(&["sheet", "at", "count"])?;
            let rows = op.name.ends_with("rows");
            let at = match op.value("at") {
                Some(Value::Number(n)) => n.as_u64().filter(|n| *n > 0).map(|n| n as u32 - 1),
                Some(Value::String(s)) if rows => {
                    s.parse::<u32>().ok().filter(|n| *n > 0).map(|n| n - 1)
                }
                Some(Value::String(s)) => parse_ref(&format!("{s}1")).map(|(c, _)| c),
                _ => None,
            }
            .ok_or_else(|| {
                op.error(if rows {
                    "at must be a row number from 1"
                } else {
                    "at must be a column letter such as C"
                })
            })?;
            // A sheet holds 1,048,576 rows and 16,384 columns.
            let limit: u64 = if rows { 1_048_576 } else { 16_384 };
            let count = op.opt_usize("count")?.unwrap_or(1) as u64;
            if count == 0 || u64::from(at) + count > limit {
                return op.fail(format!(
                    "count must be from 1 to {}, the rest of the sheet",
                    limit - u64::from(at)
                ));
            }
            let count = count as u32;
            let delta = if op.name.starts_with("insert") {
                i64::from(count)
            } else {
                -i64::from(count)
            };
            let (name, part) = sheet_of(edits, main, op)?;
            refs::apply(
                edits,
                main,
                &Move::Shift {
                    sheet: &name,
                    rows,
                    at,
                    delta,
                },
            )
            .map_err(|e| op.error(e))?;
            if delta > 0 && at > 0 {
                format_inserted(edits, &part, rows, at, count)?;
            }
            edits.recalculate_all = true;
            Ok(())
        }
        "add_sheet" => {
            op.only(&["name", "at"])?;
            let name = op.str("name")?;
            check_sheet_name(op, name)?;
            let list = entries(edits, main)?;
            if list.iter().any(|e| e.name.eq_ignore_ascii_case(name)) {
                return op.fail(format!("the workbook already has a sheet {name:?}"));
            }
            let part = edits.unique_name("xl/worksheets/sheet{}.xml");
            let xml = Xml::parse_str(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"{}\" xmlns:r=\"{}\"><sheetData/><pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/></worksheet>",
                super::NAMESPACES[6].1,
                super::RELATIONSHIPS
            ))
            .map_err(|error| op.error(error))?;
            edits.add_xml(&part, xml, WORKSHEET_TYPE)?;
            let rid = edits.add_rel(main, "worksheet", &part, false)?;
            let workbook = edits.write(main)?;
            let sheets = workbook
                .child(workbook.root(), Ns::X, "sheets")
                .ok_or_else(|| op.error("the workbook has no sheet list"))?;
            let id = workbook
                .children_named(sheets, Ns::X, "sheet")
                .filter_map(|s| attr_u32(workbook, s, "sheetId"))
                .max()
                .unwrap_or(0)
                + 1;
            let node = x_fragment(
                workbook,
                &format!(
                    "<sheet name=\"{}\" sheetId=\"{id}\" r:id=\"{rid}\"/>",
                    escape_attr(name)
                ),
            )?;
            let existing: Vec<NodeId> = workbook.children_named(sheets, Ns::X, "sheet").collect();
            let count = existing.len() as u32;
            let position = match op.opt_usize("at")? {
                Some(at) if at >= 1 && at <= existing.len() => {
                    workbook.insert_before(existing[at - 1], node);
                    (at - 1) as u32
                }
                Some(at) if at != existing.len() + 1 => {
                    return op.fail(format!("at must be from 1 to {}", existing.len() + 1));
                }
                _ => {
                    workbook.append_child(sheets, node);
                    count
                }
            };
            // Sheets after the new one are one place further on.
            refs::renumber(
                edits,
                main,
                &|i| Some(if i >= position { i + 1 } else { i }),
                count + 1,
            )
        }
        "rename_sheet" => {
            op.only(&["from", "to"])?;
            let from = op.str("from")?;
            let to = op.str("to")?;
            check_sheet_name(op, to)?;
            let list = entries(edits, main)?;
            let Some(entry) = list.iter().find(|e| e.name.eq_ignore_ascii_case(from)) else {
                return op.fail(format!("the workbook has no sheet {from:?}"));
            };
            if list
                .iter()
                .any(|e| e.name.eq_ignore_ascii_case(to) && !e.name.eq_ignore_ascii_case(from))
            {
                return op.fail(format!("the workbook already has a sheet {to:?}"));
            }
            let old = entry.name.clone();
            let node = entry.node;
            edits.write(main)?.set_attr(node, "name", to);
            refs::apply(edits, main, &Move::Rename { from: &old, to }).map_err(|e| op.error(e))
        }
        "delete_sheet" => {
            op.only(&["name"])?;
            let name = op.str("name")?;
            let list = entries(edits, main)?;
            let Some(index) = list.iter().position(|e| e.name.eq_ignore_ascii_case(name)) else {
                return op.fail(format!("the workbook has no sheet {name:?}"));
            };
            if list.len() == 1 {
                return op.fail("a workbook must keep at least one sheet");
            }
            let entry = &list[index];
            let (part, rid, node, old) = (
                entry.part.clone(),
                entry.rid.clone(),
                entry.node,
                entry.name.clone(),
            );
            edits.write(main)?.detach(node);
            edits.remove_rel(main, &rid)?;
            edits.remove(&part)?;
            // Names local to the sheet go; later sheets are one place nearer.
            let index = index as u32;
            refs::renumber(
                edits,
                main,
                &|i| match i.cmp(&index) {
                    std::cmp::Ordering::Less => Some(i),
                    std::cmp::Ordering::Equal => None,
                    std::cmp::Ordering::Greater => Some(i - 1),
                },
                list.len() as u32 - 1,
            )?;
            refs::apply(edits, main, &Move::Remove { sheet: &old }).map_err(|e| op.error(e))?;
            edits.recalculate_all = true;
            Ok(())
        }
        other => op.fail(format!(
            "Excel workbooks take {}, not {other:?}",
            OPERATIONS.join(", ")
        )),
    }
}

fn check_sheet_name(op: &Op<'_>, name: &str) -> Result<(), GoatError> {
    if name.is_empty()
        || name.chars().count() > 31
        || name.contains(['\\', '/', '?', '*', '[', ']', ':'])
        || name.starts_with('\'')
    {
        return op.fail(format!(
            "{name:?} cannot name a sheet: 1 to 31 characters, none of \\ / ? * [ ] :"
        ));
    }
    Ok(())
}

/// The format a cell shows: its own, else its row's, else its column's.
fn existing_style(xml: &Xml, col: u32, row: u32) -> u32 {
    let column = || {
        column_style(xml, col)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let Some(data) = xml.child(xml.root(), Ns::X, "sheetData") else {
        return column();
    };
    for row_node in xml.children_named(data, Ns::X, "row") {
        if attr_u32(xml, row_node, "r") != Some(row + 1) {
            continue;
        }
        for cell in xml.children_named(row_node, Ns::X, "c") {
            if xml.attr(cell, Ns::None, "r").and_then(|r| parse_ref(&r)) == Some((col, row)) {
                return attr_u32(xml, cell, "s").unwrap_or(0);
            }
        }
        let custom = xml
            .attr(row_node, Ns::None, "customFormat")
            .is_some_and(|v| v == "1" || v == "true");
        return match attr_u32(xml, row_node, "s") {
            Some(style) if custom => style,
            _ => column(),
        };
    }
    column()
}

/// A copy of cell format `base` with the operation's changes; its index.
fn derive_format(
    edits: &mut Edits<'_>,
    styles_part: &str,
    base: u32,
    op: &Op<'_>,
) -> Result<u32, GoatError> {
    let xml = edits.write(styles_part)?;
    let root = xml.root();
    let xfs = xml
        .child(root, Ns::X, "cellXfs")
        .ok_or_else(|| op.error("the workbook's styles have no cell formats"))?;
    let list: Vec<NodeId> = xml.children_named(xfs, Ns::X, "xf").collect();
    let source = list
        .get(base as usize)
        .or(list.first())
        .copied()
        .ok_or_else(|| op.error("the workbook's styles have no cell formats"))?;
    let xf = xml.deep_copy(source);
    // Font.
    let font_change = op.has("bold")
        || op.has("italic")
        || op.has("underline")
        || op.has("size")
        || op.has("color")
        || op.has("font");
    if font_change {
        let fonts = xml
            .child(root, Ns::X, "fonts")
            .ok_or_else(|| op.error("the workbook's styles have no fonts"))?;
        let font_list: Vec<NodeId> = xml.children_named(fonts, Ns::X, "font").collect();
        let index = attr_u32(xml, xf, "fontId").unwrap_or(0) as usize;
        let font = match font_list.get(index).or(font_list.first()) {
            Some(&f) => xml.deep_copy(f),
            None => x_fragment(xml, "<font/>")?,
        };
        const FONT_ORDER: &[&str] = &[
            "b",
            "i",
            "strike",
            "condense",
            "extend",
            "outline",
            "shadow",
            "u",
            "vertAlign",
            "sz",
            "color",
            "name",
            "family",
            "charset",
            "scheme",
        ];
        let set = |xml: &mut Xml, local: &str, element: Option<String>| -> Result<(), GoatError> {
            if let Some(existing) = xml.children(font).find(|&c| xml.local(c) == local) {
                xml.detach(existing);
            }
            if let Some(element) = element {
                let node = x_fragment(xml, &element)?;
                put_ordered(xml, font, node, FONT_ORDER);
            }
            Ok(())
        };
        if let Some(on) = op.opt_bool("bold")? {
            set(xml, "b", on.then(|| "<b/>".to_owned()))?;
        }
        if let Some(on) = op.opt_bool("italic")? {
            set(xml, "i", on.then(|| "<i/>".to_owned()))?;
        }
        if let Some(on) = op.opt_bool("underline")? {
            set(xml, "u", on.then(|| "<u/>".to_owned()))?;
        }
        if let Some(size) = op.opt_f64("size")? {
            if !(1.0..=409.0).contains(&size) {
                return op.fail("size must be from 1 to 409 points");
            }
            set(xml, "sz", Some(format!("<sz val=\"{size}\"/>")))?;
        }
        if let Some(color) = op.color("color")? {
            set(xml, "color", Some(format!("<color rgb=\"FF{color}\"/>")))?;
        }
        if let Some(name) = op.opt_str("font")? {
            set(
                xml,
                "name",
                Some(format!("<name val=\"{}\"/>", escape_attr(name))),
            )?;
            set(xml, "scheme", None)?;
        }
        xml.append_child(fonts, font);
        let count = xml.children_named(fonts, Ns::X, "font").count();
        xml.set_attr(fonts, "count", &count.to_string());
        xml.set_attr(xf, "fontId", &(count - 1).to_string());
        xml.set_attr(xf, "applyFont", "1");
    }
    if let Some(color) = op.color("fill")? {
        let fills = xml
            .child(root, Ns::X, "fills")
            .ok_or_else(|| op.error("the workbook's styles have no fills"))?;
        let fill = x_fragment(
            xml,
            &format!(
                "<fill><patternFill patternType=\"solid\"><fgColor rgb=\"FF{color}\"/><bgColor indexed=\"64\"/></patternFill></fill>"
            ),
        )?;
        xml.append_child(fills, fill);
        let count = xml.children_named(fills, Ns::X, "fill").count();
        xml.set_attr(fills, "count", &count.to_string());
        xml.set_attr(xf, "fillId", &(count - 1).to_string());
        xml.set_attr(xf, "applyFill", "1");
    }
    if let Some(on) = op.opt_bool("border")? {
        let borders = xml
            .child(root, Ns::X, "borders")
            .ok_or_else(|| op.error("the workbook's styles have no borders"))?;
        let index = if on {
            let border = x_fragment(
                xml,
                "<border><left style=\"thin\"><color indexed=\"64\"/></left><right style=\"thin\"><color indexed=\"64\"/></right><top style=\"thin\"><color indexed=\"64\"/></top><bottom style=\"thin\"><color indexed=\"64\"/></bottom><diagonal/></border>",
            )?;
            xml.append_child(borders, border);
            let count = xml.children_named(borders, Ns::X, "border").count();
            xml.set_attr(borders, "count", &count.to_string());
            count - 1
        } else {
            0
        };
        xml.set_attr(xf, "borderId", &index.to_string());
        xml.set_attr(xf, "applyBorder", "1");
    }
    if let Some(code) = op.opt_str("number_format")? {
        let id = match (0..50).find(|id| crate::numfmt::builtin(*id) == Some(code)) {
            Some(id) => id,
            None => {
                let formats = match xml.child(root, Ns::X, "numFmts") {
                    Some(f) => f,
                    None => {
                        let node = x_fragment(xml, "<numFmts count=\"0\"/>")?;
                        match xml.children(root).next() {
                            Some(first) => xml.insert_after(first, node),
                            None => xml.append_child(root, node),
                        }
                        node
                    }
                };
                let existing: Vec<(u32, String)> = xml
                    .children_named(formats, Ns::X, "numFmt")
                    .filter_map(|n| {
                        Some((
                            attr_u32(xml, n, "numFmtId")?,
                            xml.attr(n, Ns::None, "formatCode")?.into_owned(),
                        ))
                    })
                    .collect();
                match existing.iter().find(|(_, c)| c == code) {
                    Some((id, _)) => *id,
                    None => {
                        let id = existing
                            .iter()
                            .map(|(id, _)| *id)
                            .max()
                            .unwrap_or(163)
                            .max(163)
                            + 1;
                        let node = x_fragment(
                            xml,
                            &format!(
                                "<numFmt numFmtId=\"{id}\" formatCode=\"{}\"/>",
                                escape_attr(code)
                            ),
                        )?;
                        xml.append_child(formats, node);
                        let count = xml.children_named(formats, Ns::X, "numFmt").count();
                        xml.set_attr(formats, "count", &count.to_string());
                        id
                    }
                }
            }
        };
        xml.set_attr(xf, "numFmtId", &id.to_string());
        xml.set_attr(xf, "applyNumberFormat", "1");
    }
    let align_change = op.has("align") || op.has("vertical") || op.has("wrap");
    if align_change {
        let alignment = match xml.child(xf, Ns::X, "alignment") {
            Some(a) => a,
            None => {
                let node = x_fragment(xml, "<alignment/>")?;
                match xml.children(xf).next() {
                    Some(first) => xml.insert_before(first, node),
                    None => xml.append_child(xf, node),
                }
                node
            }
        };
        if let Some(align) = op.opt_str("align")? {
            if !matches!(
                align,
                "general"
                    | "left"
                    | "center"
                    | "right"
                    | "fill"
                    | "justify"
                    | "centerContinuous"
                    | "distributed"
            ) {
                return op.fail("align must be general, left, center, right, fill, justify, centerContinuous, or distributed");
            }
            xml.set_attr(alignment, "horizontal", align);
        }
        if let Some(vertical) = op.opt_str("vertical")? {
            if !matches!(
                vertical,
                "top" | "center" | "bottom" | "justify" | "distributed"
            ) {
                return op.fail("vertical must be top, center, bottom, justify, or distributed");
            }
            xml.set_attr(alignment, "vertical", vertical);
        }
        if let Some(wrap) = op.opt_bool("wrap")? {
            xml.set_attr(alignment, "wrapText", if wrap { "1" } else { "0" });
        }
        xml.set_attr(xf, "applyAlignment", "1");
    }
    xml.append_child(xfs, xf);
    let count = xml.children_named(xfs, Ns::X, "xf").count();
    xml.set_attr(xfs, "count", &count.to_string());
    Ok((count - 1) as u32)
}

/// A `col` element's first and last column (from 0) and its other attributes.
type ColumnSpec = (u32, u32, Vec<(String, String)>);

/// Sets columns `first..=last` (from 0) to `width` characters, splitting the column
/// ranges around them.
fn set_column_width(xml: &mut Xml, first: u32, last: u32, width: f64) -> Result<(), GoatError> {
    let cols = sheet_child(xml, "cols")?;
    let mut specs: Vec<ColumnSpec> = xml
        .children_named(cols, Ns::X, "col")
        .map(|n| {
            let attrs = xml
                .attrs(n)
                .into_iter()
                .filter(|(name, _, _)| *name != "min" && *name != "max")
                .map(|(name, _, value)| (name.to_owned(), value.into_owned()))
                .collect();
            (
                attr_u32(xml, n, "min").unwrap_or(1).saturating_sub(1),
                attr_u32(xml, n, "max").unwrap_or(1).saturating_sub(1),
                attrs,
            )
        })
        .collect();
    let mut out: Vec<ColumnSpec> = Vec::new();
    for (min, max, attrs) in specs.drain(..) {
        if max < first || min > last {
            out.push((min, max, attrs));
            continue;
        }
        if min < first {
            out.push((min, first - 1, attrs.clone()));
        }
        if max > last {
            out.push((last + 1, max, attrs.clone()));
        }
    }
    out.push((
        first,
        last,
        vec![
            ("width".into(), width.to_string()),
            ("customWidth".into(), "1".into()),
        ],
    ));
    out.sort_by_key(|(min, _, _)| *min);
    let children: Vec<NodeId> = xml.children(cols).collect();
    for child in children {
        xml.detach(child);
    }
    for (min, max, attrs) in out {
        let mut text = format!("<col min=\"{}\" max=\"{}\"", min + 1, max + 1);
        for (name, value) in attrs {
            text.push_str(&format!(" {name}=\"{}\"", escape_attr(&value)));
        }
        text.push_str("/>");
        let node = x_fragment(xml, &text)?;
        xml.append_child(cols, node);
    }
    Ok(())
}

/// Gives inserted rows the format of the row above them, and inserted columns the format
/// and width of the column to their left, as Excel does.
fn format_inserted(
    edits: &mut Edits<'_>,
    part: &str,
    rows: bool,
    at: u32,
    count: u32,
) -> Result<(), GoatError> {
    let xml = edits.read(part)?;
    let Some(data) = xml.child(xml.root(), Ns::X, "sheetData") else {
        return Ok(());
    };
    let styled = |cell: NodeId| {
        xml.attr(cell, Ns::None, "s")
            .filter(|s| s != "0")
            .map(|s| s.into_owned())
    };
    if rows {
        let Some(above) = xml
            .children_named(data, Ns::X, "row")
            .find(|&r| attr_u32(xml, r, "r") == Some(at))
        else {
            return Ok(());
        };
        let row_attrs: Vec<(&'static str, String)> = ["s", "customFormat", "ht", "customHeight"]
            .into_iter()
            .filter_map(|name| {
                xml.attr(above, Ns::None, name)
                    .map(|v| (name, v.into_owned()))
            })
            .collect();
        let cells: Vec<(u32, String)> = xml
            .children_named(above, Ns::X, "c")
            .filter_map(|c| {
                Some((
                    xml.attr(c, Ns::None, "r").and_then(|r| parse_ref(&r))?.0,
                    styled(c)?,
                ))
            })
            .collect();
        if row_attrs.is_empty() && cells.is_empty() {
            return Ok(());
        }
        let xml = edits.write(part)?;
        let data = sheet_child(xml, "sheetData")?;
        for row in at..at + count {
            let node = row_node(xml, data, row)?;
            for (name, value) in &row_attrs {
                xml.set_attr(node, name, value);
            }
            for (col, style) in &cells {
                let cell = cell_node(xml, *col, row)?;
                xml.set_attr(cell, "s", style);
            }
        }
        return Ok(());
    }
    let left = at - 1;
    let cells: Vec<(u32, String)> = xml
        .children_named(data, Ns::X, "row")
        .flat_map(|r| xml.children_named(r, Ns::X, "c"))
        .filter_map(|c| {
            let (col, row) = xml.attr(c, Ns::None, "r").and_then(|r| parse_ref(&r))?;
            (col == left).then_some(())?;
            Some((row, styled(c)?))
        })
        .collect();
    let width = xml.child(xml.root(), Ns::X, "cols").and_then(|cols| {
        xml.children_named(cols, Ns::X, "col")
            .find(|&c| {
                attr_u32(xml, c, "min").is_some_and(|m| m <= left.saturating_add(1))
                    && attr_u32(xml, c, "max").is_some_and(|m| m > left)
            })
            .and_then(|c| xml.attr(c, Ns::None, "width").map(|w| w.into_owned()))
    });
    if cells.is_empty() && width.is_none() {
        return Ok(());
    }
    let xml = edits.write(part)?;
    for (row, style) in &cells {
        for col in at..at + count {
            let cell = cell_node(xml, col, *row)?;
            xml.set_attr(cell, "s", style);
        }
    }
    if let Some(width) = width.and_then(|w| w.parse::<f64>().ok()) {
        set_column_width(xml, at, at + count - 1, width)?;
    }
    Ok(())
}

/// What a cell holds, for recalculation.
#[derive(Clone)]
enum Holds {
    /// A value, or the stored result of a formula.
    Value,
    /// A formula; a shared one written out for this cell.
    Formula(Rc<str>),
    /// The first cell of an array formula over a range of more than one cell.
    Array(Rc<str>),
    /// Another cell of the array formula or data table whose first cell is at the
    /// position.
    Member(u32, u32),
    /// A formula this evaluator cannot compute, and why.
    Unevaluable(&'static str),
}

/// One cell for recalculation: its value, what it holds, and its element.
struct Slot {
    value: V,
    holds: Holds,
    node: NodeId,
    /// The cell's format, by index.
    style: u32,
}

/// One sheet's cells for recalculation.
struct Grid {
    name: String,
    part: String,
    cells: HashMap<(u32, u32), Slot>,
    extent: (u32, u32),
}

fn cell_value(xml: &Xml, cell: NodeId, strings: &[crate::sheet::cells::Shared]) -> V {
    let kind = xml.attr(cell, Ns::None, "t");
    let raw = xml
        .child(cell, Ns::X, "v")
        .map(|v| xml.text(v).into_owned());
    match kind.as_deref() {
        Some("s") => raw
            .and_then(|v| v.trim().parse::<usize>().ok())
            .and_then(|i| strings.get(i))
            .map_or(V::Blank, |s| match s {
                crate::sheet::cells::Shared::Plain(t) => V::Text(t.clone()),
                crate::sheet::cells::Shared::Rich(r) => V::Text(r.text.as_str().into()),
            }),
        Some("inlineStr") => {
            let text: String = xml
                .descendants(cell)
                .filter(|&n| xml.local(n) == "t")
                .map(|n| xml.text(n).into_owned())
                .collect();
            V::Text(text.into())
        }
        Some("str") => raw.map_or(V::Blank, |v| V::Text(v.into())),
        Some("b") => raw.map_or(V::Blank, |v| V::Bool(v.trim() == "1")),
        Some("e") => raw.map_or(V::Blank, |v| {
            crate::sheet::cf::value_of(&crate::sheet::cells::Value::Error(v.into()))
        }),
        // A number no cell can hold (`inf`, `NaN`) reads as the error Excel would show.
        _ => raw
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map_or(V::Blank, |n| {
                if n.is_finite() {
                    V::Num(n)
                } else {
                    V::Err("#NUM!")
                }
            }),
    }
}

/// The cells of a sheet part, shared formulas written out for each cell, and the cells
/// of array formulas and data tables tied to their first cells.
fn read_grid(xml: &Xml, name: &str, part: &str, strings: &[crate::sheet::cells::Shared]) -> Grid {
    let mut cells = HashMap::new();
    let mut extent = (0u32, 0u32);
    let mut shared: HashMap<String, (u32, u32, Rc<str>)> = HashMap::new();
    let mut blocks: Vec<((u32, u32), Range)> = Vec::new();
    for cell in xml.descendants(xml.root()).filter(|&n| xml.local(n) == "c") {
        let Some((col, row)) = xml.attr(cell, Ns::None, "r").and_then(|r| parse_ref(&r)) else {
            continue;
        };
        extent = (extent.0.max(col), extent.1.max(row));
        let holds = match xml.child(cell, Ns::X, "f") {
            None => Holds::Value,
            Some(f) => {
                let text = xml.text(f);
                let range = xml
                    .attr(f, Ns::None, "ref")
                    .and_then(|r| parse_range(&r))
                    .filter(|r| r.c1 != r.c2 || r.r1 != r.r2);
                match xml.attr(f, Ns::None, "t").as_deref() {
                    Some("shared") => {
                        let index = xml
                            .attr(f, Ns::None, "si")
                            .map_or_else(String::new, |s| s.into_owned());
                        if !text.is_empty() {
                            let text: Rc<str> = text.as_ref().into();
                            shared.insert(index, (col, row, Rc::clone(&text)));
                            Holds::Formula(text)
                        } else {
                            match shared.get(&index) {
                                Some((mc, mr, base)) => Holds::Formula(
                                    crate::formula::shift(
                                        base,
                                        i64::from(col) - i64::from(*mc),
                                        i64::from(row) - i64::from(*mr),
                                    )
                                    .into(),
                                ),
                                None => Holds::Unevaluable("a shared formula with no first cell"),
                            }
                        }
                    }
                    Some("array") => match range {
                        Some(range) => {
                            blocks.push(((col, row), range));
                            Holds::Array(text.as_ref().into())
                        }
                        None => Holds::Formula(text.as_ref().into()),
                    },
                    Some("dataTable") => {
                        if let Some(range) = range {
                            blocks.push(((col, row), range));
                        }
                        Holds::Unevaluable("a data table")
                    }
                    _ if text.is_empty() => Holds::Value,
                    _ => Holds::Formula(text.as_ref().into()),
                }
            }
        };
        cells.insert(
            (col, row),
            Slot {
                value: cell_value(xml, cell, strings),
                holds,
                node: cell,
                style: attr_u32(xml, cell, "s").unwrap_or(0),
            },
        );
    }
    for ((mc, mr), range) in blocks {
        let inside = |&(c, r): &(u32, u32)| {
            (range.c1..=range.c2).contains(&c) && (range.r1..=range.r2).contains(&r)
        };
        let area = u64::from(range.c2 - range.c1 + 1) * u64::from(range.r2 - range.r1 + 1);
        // Whichever is fewer: the block's positions or the sheet's cells.
        let members: Vec<(u32, u32)> = if area <= cells.len() as u64 {
            (range.r1..=range.r2)
                .flat_map(|r| (range.c1..=range.c2).map(move |c| (c, r)))
                .collect()
        } else {
            cells.keys().copied().filter(|p| inside(p)).collect()
        };
        for position in members {
            if position != (mc, mr)
                && let Some(slot) = cells.get_mut(&position)
                && matches!(slot.holds, Holds::Value)
            {
                slot.holds = Holds::Member(mc, mr);
            }
        }
    }
    Grid {
        name: name.to_owned(),
        part: part.to_owned(),
        cells,
        extent,
    }
}

/// The formula text of defined name `name` as sheet `sheet` sees it: its own local name
/// first, else the workbook's.
fn defined_text(
    defined: &[(String, Option<usize>, String)],
    sheet: usize,
    name: &str,
) -> Option<String> {
    defined
        .iter()
        .find(|(n, local, _)| n.eq_ignore_ascii_case(name) && *local == Some(sheet))
        .or_else(|| {
            defined
                .iter()
                .find(|(n, local, _)| n.eq_ignore_ascii_case(name) && local.is_none())
        })
        .map(|(_, _, value)| value.clone())
}

/// A cell of the workbook: its sheet's index, column, and row.
type Key = (usize, u32, u32);

/// Evaluated cells.
type Memo = HashMap<Key, Result<V, Unsupported>>;

#[derive(Clone, Copy)]
struct Book<'g> {
    grids: &'g [Grid],
    current: usize,
    defined: &'g [(String, Option<usize>, String)],
    date1904: bool,
    dirty: &'g BTreeSet<(usize, u32, u32)>,
    memo: &'g RefCell<Memo>,
    /// Whole results of array formulas, by their first cells.
    arrays: &'g RefCell<Memo>,
    active: &'g RefCell<BTreeSet<(usize, u32, u32)>>,
}

/// The value an array formula's result gives the cell `dc` columns and `dr` rows from
/// its first cell: a single row or column repeats across the block, and cells past the
/// result show `#N/A`.
fn pick(value: &V, dc: u32, dr: u32) -> V {
    match value {
        V::Array(table) => {
            let r = if table.rows == 1 { 0 } else { dr as usize };
            let c = if table.cols == 1 { 0 } else { dc as usize };
            if r < table.rows && c < table.cols {
                table.get(r, c)
            } else {
                V::Err("#N/A")
            }
        }
        other => other.clone(),
    }
}

impl Book<'_> {
    fn sheet_index(&self, sheet: Option<&str>) -> Option<usize> {
        match sheet {
            None => Some(self.current),
            Some(name) => self
                .grids
                .iter()
                .position(|g| g.name.eq_ignore_ascii_case(name)),
        }
    }

    /// A cell's value, recalculated first when it is dirty.
    fn get(&self, sheet: usize, col: u32, row: u32) -> Result<V, Unsupported> {
        let key = (sheet, col, row);
        if let Some(found) = self.memo.borrow().get(&key) {
            return found.clone();
        }
        let grid = &self.grids[sheet];
        let Some(slot) = grid.cells.get(&(col, row)) else {
            return Ok(V::Blank);
        };
        if !self.dirty.contains(&key) {
            return Ok(slot.value.clone());
        }
        let result = match &slot.holds {
            Holds::Value => Ok(slot.value.clone()),
            Holds::Formula(text) => self.evaluate(key, text, false),
            Holds::Array(text) => self.array(key, text).map(|v| pick(&v, 0, 0)),
            Holds::Member(mc, mr) => match grid.cells.get(&(*mc, *mr)).map(|s| &s.holds) {
                Some(Holds::Array(text)) => self
                    .array((sheet, *mc, *mr), text)
                    .map(|v| pick(&v, col - mc, row - mr)),
                Some(Holds::Unevaluable(why)) => Err(Unsupported((*why).into())),
                _ => Ok(slot.value.clone()),
            },
            Holds::Unevaluable(why) => Err(Unsupported((*why).into())),
        };
        self.memo.borrow_mut().insert(key, result.clone());
        result
    }

    fn evaluate(&self, key: (usize, u32, u32), text: &str, array: bool) -> Result<V, Unsupported> {
        if !self.active.borrow_mut().insert(key) {
            return Err(Unsupported("a circular reference".into()));
        }
        let view = Book {
            current: key.0,
            ..*self
        };
        let at = (key.1, key.2);
        let result = if array {
            eval::evaluate_array(text, &view, at)
        } else {
            eval::evaluate(text, &view, at)
        };
        self.active.borrow_mut().remove(&key);
        result
    }

    /// The whole result of the array formula whose first cell is `key`.
    fn array(&self, key: (usize, u32, u32), text: &str) -> Result<V, Unsupported> {
        if let Some(found) = self.arrays.borrow().get(&key) {
            return found.clone();
        }
        let result = self.evaluate(key, text, true);
        self.arrays.borrow_mut().insert(key, result.clone());
        result
    }
}

impl Source for Book<'_> {
    fn value(&self, sheet: Option<&str>, col: u32, row: u32) -> Result<V, Unsupported> {
        match self.sheet_index(sheet) {
            Some(index) => self.get(index, col, row),
            None => Ok(V::Err("#REF!")),
        }
    }

    fn name(&self, name: &str) -> Option<String> {
        defined_text(self.defined, self.current, name)
    }

    fn extent(&self, sheet: Option<&str>) -> (u32, u32) {
        self.sheet_index(sheet)
            .map_or((0, 0), |i| self.grids[i].extent)
    }

    fn date1904(&self) -> bool {
        self.date1904
    }
}

/// Marks a formula cell dirty and queues it to dirty what reads it; the other cells of
/// an array formula go with its first cell.
fn mark(
    key: Key,
    members: &HashMap<Key, Vec<(u32, u32)>>,
    dirty: &mut BTreeSet<Key>,
    queue: &mut Vec<Key>,
) {
    if !dirty.insert(key) {
        return;
    }
    queue.push(key);
    for &(col, row) in members.get(&key).map_or(&[][..], Vec::as_slice) {
        let member = (key.0, col, row);
        if dirty.insert(member) {
            queue.push(member);
        }
    }
}

/// Recalculates every formula that reads a changed cell, directly, through defined
/// names, or through other formulas, and writes the new values; shared formulas are
/// computed for each of their cells and array formulas over their whole ranges. A
/// formula whose reads cannot be followed (tables, INDIRECT, OFFSET, other workbooks) is
/// recalculated after any change. Formulas the evaluator cannot compute lose their
/// stored value, are named in a warning, and the workbook asks to be recalculated when
/// opened. Chart caches that show changed cells are refreshed.
pub fn recalculate(edits: &mut Edits<'_>, main: &str) -> Result<(), GoatError> {
    let changed_cells = std::mem::take(&mut edits.changed_cells);
    let everything = edits.recalculate_all;
    if changed_cells.is_empty() && !everything {
        return Ok(());
    }
    let list = entries(edits, main)?;
    let rels = edits.rels(main)?;
    // Cells changed: the stored calculation chain may name cells that no longer hold
    // formulas, which Excel reports as damage. Excel rebuilds it.
    if let Some((id, target)) = rels
        .by_kind("calcChain")
        .map(|r| (r.id.clone(), r.target.clone()))
    {
        edits.remove_rel(main, &id)?;
        edits.remove(&target)?;
    }
    let strings = match rels.by_kind("sharedStrings").map(|r| r.target.clone()) {
        Some(part) => {
            let bytes = edits.bytes(&part)?;
            let text = crate::xml::decode(bytes).map_err(|e| GoatError::message(e.to_string()))?;
            crate::sheet::cells::shared_strings(&text, &Default::default(), &Default::default())?
        }
        None => Vec::new(),
    };
    let mut grids = Vec::new();
    for entry in &list {
        let xml = edits.read(&entry.part)?;
        grids.push(read_grid(xml, &entry.name, &entry.part, &strings));
    }
    let (defined, date1904) = {
        let workbook = edits.read(main)?;
        let defined: Vec<(String, Option<usize>, String)> = workbook
            .child(workbook.root(), Ns::X, "definedNames")
            .map(|d| {
                workbook
                    .children_named(d, Ns::X, "definedName")
                    .map(|n| {
                        (
                            workbook
                                .attr(n, Ns::None, "name")
                                .map_or_else(String::new, |v| v.into_owned()),
                            attr_u32(workbook, n, "localSheetId").map(|v| v as usize),
                            workbook.text(n).into_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let date1904 = workbook
            .child(workbook.root(), Ns::X, "workbookPr")
            .and_then(|p| workbook.attr(p, Ns::None, "date1904"))
            .is_some_and(|v| v == "1" || v == "true");
        (defined, date1904)
    };
    // Every formula and what it reads, names followed.
    let mut formula_cells: Vec<((usize, u32, u32), eval::Reads)> = Vec::new();
    let mut members: HashMap<(usize, u32, u32), Vec<(u32, u32)>> = HashMap::new();
    for (index, grid) in grids.iter().enumerate() {
        for (&(col, row), slot) in &grid.cells {
            let reads = match &slot.holds {
                Holds::Formula(text) | Holds::Array(text) => {
                    eval::references(text, &|name| defined_text(&defined, index, name))
                }
                Holds::Unevaluable(_) => eval::Reads {
                    areas: Vec::new(),
                    unknown: true,
                },
                Holds::Member(mc, mr) => {
                    members
                        .entry((index, *mc, *mr))
                        .or_default()
                        .push((col, row));
                    continue;
                }
                Holds::Value => continue,
            };
            formula_cells.push(((index, col, row), reads));
        }
    }
    let mut dirty: BTreeSet<(usize, u32, u32)> = BTreeSet::new();
    let mut queue: Vec<(usize, u32, u32)> = Vec::new();
    if everything {
        for (key, _) in &formula_cells {
            mark(*key, &members, &mut dirty, &mut queue);
        }
    } else {
        let mut changed: Vec<(usize, u32, u32)> = changed_cells
            .iter()
            .filter_map(|(name, c, r)| {
                grids
                    .iter()
                    .position(|g| g.name.eq_ignore_ascii_case(name))
                    .map(|i| (i, *c, *r))
            })
            .collect();
        for &(sheet, col, row) in &changed.clone() {
            if grids[sheet]
                .cells
                .get(&(col, row))
                .is_some_and(|s| !matches!(s.holds, Holds::Value | Holds::Member(..)))
            {
                mark((sheet, col, row), &members, &mut dirty, &mut changed);
            }
        }
        // What a formula reads without naming it may be anything that changed.
        if !changed.is_empty() {
            for (key, reads) in &formula_cells {
                if reads.unknown {
                    mark(*key, &members, &mut dirty, &mut changed);
                }
            }
        }
        // Each area a formula reads, filed under the bands of 64 rows it covers; areas
        // over many bands (whole columns) are checked for every change.
        const BAND: u32 = 64;
        let mut watched: Vec<(usize, usize, &eval::Area)> = Vec::new();
        let mut bands: HashMap<(usize, u32), Vec<usize>> = HashMap::new();
        let mut wide: Vec<usize> = Vec::new();
        for (formula, ((index, _, _), reads)) in formula_cells.iter().enumerate() {
            for area in &reads.areas {
                let sheet = match &area.sheet {
                    Some(name) => grids.iter().position(|g| g.name.eq_ignore_ascii_case(name)),
                    None => Some(*index),
                };
                let Some(sheet) = sheet else { continue };
                let id = watched.len();
                watched.push((formula, sheet, area));
                if area.r2 / BAND - area.r1 / BAND > 256 {
                    wide.push(id);
                } else {
                    for band in area.r1 / BAND..=area.r2 / BAND {
                        bands.entry((sheet, band)).or_default().push(id);
                    }
                }
            }
        }
        while let Some((sheet, col, row)) = changed.pop() {
            let near = bands
                .get(&(sheet, row / BAND))
                .map_or(&[][..], Vec::as_slice);
            for &id in near.iter().chain(&wide) {
                let (formula, area_sheet, area) = &watched[id];
                if *area_sheet == sheet
                    && (area.c1..=area.c2).contains(&col)
                    && (area.r1..=area.r2).contains(&row)
                {
                    mark(
                        formula_cells[*formula].0,
                        &members,
                        &mut dirty,
                        &mut changed,
                    );
                }
            }
        }
    }
    let memo = RefCell::default();
    let arrays = RefCell::default();
    let active = RefCell::default();
    let book = Book {
        grids: &grids,
        current: 0,
        defined: &defined,
        date1904,
        dirty: &dirty,
        memo: &memo,
        arrays: &arrays,
        active: &active,
    };
    let mut results = Vec::new();
    for &(sheet, col, row) in &dirty {
        results.push(((sheet, col, row), book.get(sheet, col, row)));
    }
    let mut unevaluable = Vec::new();
    let mut fresh: HashMap<(usize, u32, u32), V> = HashMap::new();
    for ((sheet, col, row), result) in results {
        let grid = &grids[sheet];
        let Some(slot) = grid.cells.get(&(col, row)) else {
            continue;
        };
        let node = slot.node;
        // The stored value: its type and text, or none when it cannot be computed here.
        let stored = match result {
            Ok(value) => {
                let written = stored(&value);
                fresh.insert((sheet, col, row), value);
                Some(written)
            }
            Err(Unsupported(reason)) => {
                unevaluable.push(format!(
                    "{}!{}{} ({reason})",
                    grid.name,
                    column_name(col),
                    row + 1
                ));
                None
            }
        };
        let current = {
            let xml = edits.read(&grid.part)?;
            xml.child(node, Ns::X, "v").map(|v| {
                (
                    xml.attr(node, Ns::None, "t")
                        .map(|t| t.into_owned())
                        .filter(|t| t != "n"),
                    xml.text(v).into_owned(),
                )
            })
        };
        let unchanged = match (&stored, &current) {
            (Some((kind, text)), Some((old_kind, old_text))) => {
                kind.map(str::to_owned) == *old_kind
                    && (text == old_text
                        || kind.is_none()
                            && old_text.trim().parse::<f64>().ok() == text.parse::<f64>().ok())
            }
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            continue;
        }
        let xml = edits.write(&grid.part)?;
        if let Some(v) = xml.child(node, Ns::X, "v") {
            xml.detach(v);
        }
        xml.remove_attr(node, "t");
        let Some((kind, text)) = stored else { continue };
        if let Some(kind) = kind {
            xml.set_attr(node, "t", kind);
        }
        let v = x_fragment(xml, &format!("<v>{}</v>", escape(&text)))?;
        xml.append_child(node, v);
    }
    if !unevaluable.is_empty() {
        let shown: Vec<&str> = unevaluable.iter().take(10).map(String::as_str).collect();
        edits.warnings.note(&format!(
            "{} formula{} could not be recalculated here and will be when the workbook opens: {}{}",
            unevaluable.len(),
            if unevaluable.len() == 1 { "" } else { "s" },
            shown.join(", "),
            if unevaluable.len() > 10 { ", ..." } else { "" }
        ));
        let workbook = edits.write(main)?;
        let calc = match workbook.child(workbook.root(), Ns::X, "calcPr") {
            Some(calc) => calc,
            None => {
                let node = x_fragment(workbook, "<calcPr/>")?;
                const WORKBOOK_ORDER: &[&str] = &[
                    "fileVersion",
                    "fileSharing",
                    "workbookPr",
                    "workbookProtection",
                    "bookViews",
                    "sheets",
                    "functionGroups",
                    "externalReferences",
                    "definedNames",
                    "calcPr",
                    "oleSize",
                    "customWorkbookViews",
                    "pivotCaches",
                    "smartTagPr",
                    "smartTagTypes",
                    "webPublishing",
                    "fileRecoveryPr",
                    "webPublishObjects",
                    "extLst",
                ];
                let root = workbook.root();
                put_ordered(workbook, root, node, WORKBOOK_ORDER);
                node
            }
        };
        workbook.set_attr(calc, "fullCalcOnLoad", "1");
    }
    let value_at = |sheet: usize, col: u32, row: u32| -> Option<V> {
        if dirty.contains(&(sheet, col, row)) {
            // A cell this evaluator could not compute has no value to show.
            return fresh.get(&(sheet, col, row)).cloned();
        }
        Some(
            grids[sheet]
                .cells
                .get(&(col, row))
                .map_or(V::Blank, |s| s.value.clone()),
        )
    };
    refresh_charts(edits, main, &grids, &value_at, date1904)
}

/// The number format of each cell format of the workbook, by its index.
fn number_formats(edits: &mut Edits<'_>, main: &str) -> Result<Vec<String>, GoatError> {
    let Some(part) = edits
        .rels(main)?
        .by_kind("styles")
        .map(|r| r.target.clone())
    else {
        return Ok(Vec::new());
    };
    let xml = edits.read(&part)?;
    let root = xml.root();
    let custom: HashMap<u32, String> = xml
        .child(root, Ns::X, "numFmts")
        .map(|list| {
            xml.children_named(list, Ns::X, "numFmt")
                .filter_map(|n| {
                    Some((
                        attr_u32(xml, n, "numFmtId")?,
                        xml.attr(n, Ns::None, "formatCode")?.into_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(xml
        .child(root, Ns::X, "cellXfs")
        .map(|xfs| {
            xml.children_named(xfs, Ns::X, "xf")
                .map(|xf| {
                    let id = attr_u32(xml, xf, "numFmtId").unwrap_or(0);
                    custom
                        .get(&id)
                        .cloned()
                        .or_else(|| crate::numfmt::builtin(id).map(str::to_owned))
                        .unwrap_or_else(|| "General".to_owned())
                })
                .collect()
        })
        .unwrap_or_default())
}

/// The cells a chart series formula names, in order: one or more areas, each on a named
/// sheet; `None` for anything else (a defined name, another workbook).
fn chart_cells(formula: &str, grids: &[Grid]) -> Option<Vec<(usize, u32, u32)>> {
    let mut out = Vec::new();
    for token in crate::formula::tokenize(formula) {
        match token {
            crate::formula::Token::Reference(reference) => {
                let (prefix, rest) = reference.rsplit_once('!')?;
                let name = match prefix.strip_prefix('\'').and_then(|p| p.strip_suffix('\'')) {
                    Some(inner) => inner.replace("''", "'"),
                    None => prefix.to_owned(),
                };
                let sheet = grids
                    .iter()
                    .position(|g| g.name.eq_ignore_ascii_case(&name))?;
                let range = parse_range(rest)?;
                let (max_col, max_row) = grids[sheet].extent;
                let r2 = if range.r1 == 0 && range.r2 >= 1_048_575 {
                    range.r2.min(max_row)
                } else {
                    range.r2
                };
                let c2 = if range.c1 == 0 && range.c2 >= 16_383 {
                    range.c2.min(max_col)
                } else {
                    range.c2
                };
                pdf_host::memory::check_items(
                    u64::from(c2.saturating_sub(range.c1) + 1)
                        * u64::from(r2.saturating_sub(range.r1) + 1),
                    16,
                )
                .ok()?;
                for row in range.r1..=r2 {
                    for col in range.c1..=c2 {
                        out.push((sheet, col, row));
                    }
                }
            }
            crate::formula::Token::Open
            | crate::formula::Token::Close
            | crate::formula::Token::Comma
            | crate::formula::Token::Space => {}
            _ => return None,
        }
    }
    Some(out)
}

/// A chart series cache to write anew: its reference element, whether it holds numbers,
/// its points by index, and how many cells it names.
struct Rewrite {
    reference: NodeId,
    numeric: bool,
    points: Vec<(usize, String)>,
    count: usize,
}

/// Rewrites the cached values of chart series whose cells changed, so that what a
/// chart shows before Excel redraws it (and what pdf-goat exports) matches the cells.
/// Series whose cells could not be recalculated keep their caches; series naming cells
/// some other way are named in a warning.
fn refresh_charts(
    edits: &mut Edits<'_>,
    main: &str,
    grids: &[Grid],
    value_at: &dyn Fn(usize, u32, u32) -> Option<V>,
    date1904: bool,
) -> Result<(), GoatError> {
    let charts = refs::charts(edits, main)?;
    if charts.is_empty() {
        return Ok(());
    }
    let formats = number_formats(edits, main)?;
    let mut stale = Vec::new();
    for chart in charts {
        let xml = edits.read(&chart)?;
        let mut rewrites: Vec<Rewrite> = Vec::new();
        for reference in xml
            .descendants(xml.root())
            .filter(|&n| matches!(xml.local(n), "numRef" | "strRef"))
        {
            let Some(formula) = xml.children(reference).find(|&c| xml.local(c) == "f") else {
                continue;
            };
            let numeric = xml.local(reference) == "numRef";
            let text = xml.text(formula);
            // A series whose cells were deleted names nothing to refresh; the edit that
            // deleted them said so.
            if crate::formula::tokenize(&text)
                .iter()
                .any(|t| matches!(t, crate::formula::Token::Error(_)))
            {
                continue;
            }
            let Some(cells) = chart_cells(&text, grids) else {
                stale.push(format!("{chart} ({})", xml.text(formula)));
                continue;
            };
            let mut points = Vec::new();
            let mut computed = true;
            for (index, &(sheet, col, row)) in cells.iter().enumerate() {
                let Some(value) = value_at(sheet, col, row) else {
                    computed = false;
                    break;
                };
                let text = match value {
                    V::Num(n) if numeric => Some(stored(&V::Num(n)).1),
                    V::Num(n) => {
                        let style = grids[sheet].cells.get(&(col, row)).map_or(0, |s| s.style);
                        let code = formats
                            .get(style as usize)
                            .map_or("General", String::as_str);
                        Some(crate::numfmt::format(n, code, date1904).text)
                    }
                    V::Text(t) if !numeric && !t.is_empty() => Some(t.to_string()),
                    V::Bool(b) if !numeric => Some(if b { "TRUE" } else { "FALSE" }.into()),
                    V::Err(e) if !numeric => Some(e.to_owned()),
                    _ => None,
                };
                if let Some(text) = text {
                    points.push((index, text));
                }
            }
            if !computed {
                continue;
            }
            let cache = xml
                .children(reference)
                .find(|&c| matches!(xml.local(c), "numCache" | "strCache"));
            let current: Vec<(usize, String)> = cache
                .map(|cache| {
                    xml.children(cache)
                        .filter(|&p| xml.local(p) == "pt")
                        .filter_map(|p| {
                            let index = attr_u32(xml, p, "idx")? as usize;
                            let v = xml.children(p).find(|&c| xml.local(c) == "v")?;
                            Some((index, xml.text(v).into_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let count = cache
                .and_then(|c| xml.children(c).find(|&n| xml.local(n) == "ptCount"))
                .and_then(|n| attr_u32(xml, n, "val"));
            let same = current.len() == points.len()
                && count == Some(cells.len() as u32)
                && current.iter().zip(&points).all(|((ai, at), (bi, bt))| {
                    ai == bi
                        && (at == bt
                            || numeric && at.trim().parse::<f64>().ok() == bt.parse::<f64>().ok())
                });
            if !same {
                rewrites.push(Rewrite {
                    reference,
                    numeric,
                    points,
                    count: cells.len(),
                });
            }
        }
        if rewrites.is_empty() {
            continue;
        }
        let xml = edits.write(&chart)?;
        for Rewrite {
            reference,
            numeric,
            points,
            count,
        } in rewrites
        {
            let prefix = xml
                .name(reference)
                .split_once(':')
                .map_or_else(String::new, |(p, _)| format!("{p}:"));
            let cache_name = if numeric { "numCache" } else { "strCache" };
            let cache = match xml
                .children(reference)
                .find(|&c| matches!(xml.local(c), "numCache" | "strCache"))
            {
                Some(cache) => cache,
                None => {
                    let cache = xml.create(&format!("{prefix}{cache_name}"), Ns::C);
                    xml.append_child(reference, cache);
                    if numeric {
                        let code = xml.create(&format!("{prefix}formatCode"), Ns::C);
                        let text = xml.create_text("General");
                        xml.append_child(code, text);
                        xml.append_child(cache, code);
                    }
                    cache
                }
            };
            let old: Vec<NodeId> = xml
                .children(cache)
                .filter(|&c| matches!(xml.local(c), "ptCount" | "pt"))
                .collect();
            let after = xml.children(cache).find(|&c| xml.local(c) == "extLst");
            for node in old {
                xml.detach(node);
            }
            let place = |xml: &mut Xml, node: NodeId| match after {
                Some(before) => xml.insert_before(before, node),
                None => xml.append_child(cache, node),
            };
            let total = xml.create(&format!("{prefix}ptCount"), Ns::C);
            xml.set_attr(total, "val", &count.to_string());
            place(xml, total);
            for (index, text) in points {
                let pt = xml.create(&format!("{prefix}pt"), Ns::C);
                xml.set_attr(pt, "idx", &index.to_string());
                let v = xml.create(&format!("{prefix}v"), Ns::C);
                let content = xml.create_text(&text);
                xml.append_child(v, content);
                xml.append_child(pt, v);
                place(xml, pt);
            }
        }
    }
    if !stale.is_empty() {
        edits.warnings.note(&format!(
            "chart series that name cells other than by sheet and range keep their cached values, which may be out of date until Excel redraws them: {}",
            stale.join(", ")
        ));
    }
    Ok(())
}
