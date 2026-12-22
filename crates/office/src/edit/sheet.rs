//! Excel operations: cell values and formulas, ranges, formats, sheets added, renamed,
//! and deleted, rows and columns inserted and deleted with every reference moved, merges,
//! and sizes; then every formula that depends on a changed cell is recalculated.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use goat_common::GoatError;
use serde_json::Value;

use crate::formula::eval::{self, Area, Source, Unsupported, V};
use crate::formula::{Token, render, tokenize};
use crate::sheet::cells::{Range, column_name, parse_range, parse_ref};
use crate::xml::{NodeId, Ns, Xml};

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

/// A number as a cell stores it: integers plainly, others in the shortest form that
/// reads back exactly.
fn number_text(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else if n != 0.0 && (n.abs() >= 1e15 || n.abs() < 1e-5) {
        let mut out = String::new();
        let _ = write!(out, "{n:E}");
        out
    } else {
        format!("{n}")
    }
}

/// A sheet entry of the workbook part.
struct Entry {
    name: String,
    node: NodeId,
    part: String,
    rid: String,
}

fn entries(edits: &mut Edits<'_>, main: &str) -> Result<Vec<Entry>, GoatError> {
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

fn attr_u32(xml: &Xml, node: NodeId, name: &str) -> Option<u32> {
    xml.attr(node, Ns::None, name).and_then(|v| v.parse().ok())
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
fn cell_node(xml: &mut Xml, col: u32, row: u32) -> Result<NodeId, GoatError> {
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
    // A new cell takes its row's or column's format.
    if let Some(style) = xml.attr(row_element, Ns::None, "s").map(|s| s.into_owned())
        && xml
            .attr(row_element, Ns::None, "customFormat")
            .is_some_and(|v| v == "1" || v == "true")
    {
        xml.set_attr(node, "s", &style);
    }
    match before {
        Some(before) => xml.insert_before(before, node),
        None => xml.append_child(row_element, node),
    }
    Ok(node)
}

/// Writes a value into a cell: a number, text, a boolean, nothing, or a formula when the
/// text starts with `=`.
fn write_value(xml: &mut Xml, cell: NodeId, value: &Value) -> Result<(), GoatError> {
    let children: Vec<NodeId> = xml.children(cell).collect();
    for child in children {
        xml.detach(child);
    }
    xml.remove_attr(cell, "t");
    match value {
        Value::Null => {}
        Value::Number(n) => {
            let n = n.as_f64().unwrap_or(0.0);
            let v = x_fragment(xml, &format!("<v>{}</v>", number_text(n)))?;
            xml.append_child(cell, v);
        }
        Value::Bool(b) => {
            xml.set_attr(cell, "t", "b");
            let v = x_fragment(xml, &format!("<v>{}</v>", u8::from(*b)))?;
            xml.append_child(cell, v);
        }
        Value::String(text) if text.starts_with('=') && text.len() > 1 => {
            let f = x_fragment(xml, &format!("<f>{}</f>", escape(&text[1..])))?;
            xml.append_child(cell, f);
        }
        Value::String(text) => {
            xml.set_attr(cell, "t", "inlineStr");
            let is = x_fragment(
                xml,
                &format!("<is><t xml:space=\"preserve\">{}</t></is>", escape(text)),
            )?;
            xml.append_child(cell, is);
        }
        _ => {
            return Err(GoatError::message(
                "a cell value must be a number, text, true or false, or null",
            ));
        }
    }
    Ok(())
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

fn range_text(range: &Range) -> String {
    let a = format!("{}{}", column_name(range.c1), range.r1 + 1);
    if range.c1 == range.c2 && range.r1 == range.r2 {
        a
    } else {
        format!("{a}:{}{}", column_name(range.c2), range.r2 + 1)
    }
}

pub fn apply(edits: &mut Edits<'_>, main: &str, op: &Op<'_>) -> Result<(), GoatError> {
    match op.name {
        "set" => {
            op.only(&["sheet", "cell", "value", "formula"])?;
            let (name, part) = sheet_of(edits, main, op)?;
            let (col, row) = cell_of(op, "cell")?;
            let value = match (op.value("value"), op.opt_str("formula")?) {
                (None, Some(formula)) => {
                    Value::String(format!("={}", formula.trim_start_matches('=')))
                }
                (Some(value), None) => value.clone(),
                (None, None) => Value::Null,
                (Some(_), Some(_)) => return op.fail("give value or formula, not both"),
            };
            let xml = edits.write(&part)?;
            let cell = cell_node(xml, col, row)?;
            write_value(xml, cell, &value).map_err(|e| op.error(e))?;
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
            let xml = edits.write(&part)?;
            let mut written = Vec::new();
            for (dr, row) in rows.iter().enumerate() {
                for (dc, value) in row.iter().enumerate() {
                    let (col, r) = (c0 + dc as u32, r0 + dr as u32);
                    let cell = cell_node(xml, col, r)?;
                    write_value(xml, cell, value).map_err(|e| op.error(e))?;
                    written.push((name.clone(), col, r));
                }
            }
            edits.changed_cells.extend(written);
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
            let (name, _) = sheet_of(edits, main, op)?;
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
            move_cells(edits, main, &name, rows, at, delta).map_err(|e| op.error(e))?;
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
            match op.opt_usize("at")? {
                Some(at) if at >= 1 && at <= existing.len() => {
                    workbook.insert_before(existing[at - 1], node)
                }
                Some(at) if at != existing.len() + 1 => {
                    return op.fail(format!("at must be from 1 to {}", existing.len() + 1));
                }
                _ => workbook.append_child(sheets, node),
            }
            Ok(())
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
            rewrite_formulas(edits, main, &mut |_, tokens| {
                for token in tokens.iter_mut() {
                    if let Token::Reference(text) = token
                        && let Some((sheet, rest)) = text.rsplit_once('!')
                        && unquote(sheet).eq_ignore_ascii_case(&old)
                    {
                        *text = format!("{}!{rest}", quote_sheet(to));
                    }
                }
            })?;
            Ok(())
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
            {
                let workbook = edits.write(main)?;
                workbook.detach(node);
                // Names local to the sheet go; later sheets' local names move down.
                if let Some(names) = workbook.child(workbook.root(), Ns::X, "definedNames") {
                    let defined: Vec<NodeId> = workbook
                        .children_named(names, Ns::X, "definedName")
                        .collect();
                    for defined_node in defined {
                        match attr_u32(workbook, defined_node, "localSheetId") {
                            Some(local) if local as usize == index => workbook.detach(defined_node),
                            Some(local) if local as usize > index => {
                                workbook.set_attr(
                                    defined_node,
                                    "localSheetId",
                                    &(local - 1).to_string(),
                                );
                            }
                            _ => {}
                        }
                    }
                }
                // The active tab must still name a sheet.
                if let Some(view) = workbook
                    .child(workbook.root(), Ns::X, "bookViews")
                    .and_then(|v| workbook.child(v, Ns::X, "workbookView"))
                {
                    workbook.set_attr(view, "activeTab", "0");
                    workbook.remove_attr(view, "firstSheet");
                }
            }
            edits.remove_rel(main, &rid)?;
            edits.remove(&part)?;
            let mut lost = false;
            rewrite_formulas(edits, main, &mut |_, tokens| {
                for token in tokens.iter_mut() {
                    if let Token::Reference(text) = token
                        && let Some((sheet, _)) = text.rsplit_once('!')
                        && unquote(sheet).eq_ignore_ascii_case(&old)
                    {
                        *token = Token::Error("#REF!".into());
                        lost = true;
                    }
                }
            })?;
            if lost {
                edits.warnings.note(&format!(
                    "formulas that read the deleted sheet {old:?} now give #REF!"
                ));
            }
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

fn unquote(sheet: &str) -> String {
    sheet.trim_matches('\'').replace("''", "'")
}

fn quote_sheet(name: &str) -> String {
    if name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
    {
        name.to_owned()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

fn existing_style(xml: &Xml, col: u32, row: u32) -> u32 {
    let Some(data) = xml.child(xml.root(), Ns::X, "sheetData") else {
        return 0;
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
        return attr_u32(xml, row_node, "s").unwrap_or(0);
    }
    0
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

/// Moves one coordinate by an insertion (`delta` > 0) or deletion (`delta` < 0) at `at`;
/// `None` when a deletion removes it.
fn moved(index: u32, at: u32, delta: i64) -> Option<u32> {
    if index < at {
        return Some(index);
    }
    if delta < 0 && i64::from(index) < i64::from(at) - delta {
        return None;
    }
    u32::try_from(i64::from(index) + delta).ok()
}

/// A range after an insertion or deletion: its ends move, and a deletion inside it
/// shrinks it; `None` when it is deleted whole.
fn moved_range(range: Range, rows: bool, at: u32, delta: i64) -> Option<Range> {
    let (a, b) = if rows {
        (range.r1, range.r2)
    } else {
        (range.c1, range.c2)
    };
    let (a, b) = if delta < 0 {
        let end = i64::from(at) - delta;
        let first = moved(a, at, delta).or_else(|| u32::try_from(i64::from(at)).ok());
        let last = if i64::from(b) < end && b >= at {
            u32::try_from(i64::from(at) - 1).ok()
        } else {
            moved(b, at, delta)
        };
        match (first, last) {
            (Some(first), Some(last)) if first <= last && !(a >= at && i64::from(b) < end) => {
                (first, last)
            }
            _ => return None,
        }
    } else {
        (moved(a, at, delta)?, moved(b, at, delta)?)
    };
    Some(if rows {
        Range {
            r1: a,
            r2: b,
            ..range
        }
    } else {
        Range {
            c1: a,
            c2: b,
            ..range
        }
    })
}

/// One planned change to a part's tree, so that parts an operation leaves alone are not
/// written anew.
enum Change {
    Attr(NodeId, &'static str, String),
    RemoveAttr(NodeId, &'static str),
    Text(NodeId, String),
    Detach(NodeId),
}

/// Applies `changes` to `part`, writing it only when there are any.
fn commit(edits: &mut Edits<'_>, part: &str, changes: Vec<Change>) -> Result<(), GoatError> {
    if changes.is_empty() {
        return Ok(());
    }
    let xml = edits.write(part)?;
    for change in changes {
        match change {
            Change::Attr(node, name, value) => xml.set_attr(node, name, &value),
            Change::RemoveAttr(node, name) => xml.remove_attr(node, name),
            Change::Text(node, text) => xml.set_text(node, &text),
            Change::Detach(node) => xml.detach(node),
        }
    }
    Ok(())
}

/// Moves the cells, merges, formats, links, and drawings of sheet `name`, and every
/// formula that reads it, for rows or columns inserted or deleted at `at`.
fn move_cells(
    edits: &mut Edits<'_>,
    main: &str,
    name: &str,
    rows: bool,
    at: u32,
    delta: i64,
) -> Result<(), GoatError> {
    let list = entries(edits, main)?;
    let Some(entry) = list.iter().find(|e| e.name.eq_ignore_ascii_case(name)) else {
        return crate::package::fail(format!("the workbook has no sheet {name:?}"));
    };
    let part = entry.part.clone();
    let mut changes = Vec::new();
    let xml = edits.read(&part)?;
    if let Some(data) = xml.child(xml.root(), Ns::X, "sheetData") {
        for row_node in xml.children_named(data, Ns::X, "row") {
            let Some(r) = attr_u32(xml, row_node, "r").and_then(|r| r.checked_sub(1)) else {
                continue;
            };
            if rows {
                match moved(r, at, delta) {
                    Some(new) if new == r => continue,
                    Some(new) if new >= 1_048_576 => {
                        return crate::package::fail(format!(
                            "row {} would be pushed past the last row of the sheet",
                            r + 1
                        ));
                    }
                    Some(new) => changes.push(Change::Attr(row_node, "r", (new + 1).to_string())),
                    None => {
                        changes.push(Change::Detach(row_node));
                        continue;
                    }
                }
            }
            let mut moved_any = false;
            for cell in xml.children_named(row_node, Ns::X, "c") {
                let Some((c, cr)) = xml.attr(cell, Ns::None, "r").and_then(|r| parse_ref(&r))
                else {
                    continue;
                };
                let (new_c, new_r) = if rows {
                    (Some(c), moved(cr, at, delta))
                } else {
                    (moved(c, at, delta), Some(cr))
                };
                match (new_c, new_r) {
                    (Some(nc), Some(nr)) if (nc, nr) == (c, cr) => {}
                    (Some(nc), Some(_)) if nc >= 16_384 => {
                        return crate::package::fail(format!(
                            "column {} would be pushed past the last column of the sheet",
                            column_name(c)
                        ));
                    }
                    (Some(nc), Some(nr)) => {
                        changes.push(Change::Attr(
                            cell,
                            "r",
                            format!("{}{}", column_name(nc), nr + 1),
                        ));
                        moved_any = true;
                    }
                    _ => {
                        changes.push(Change::Detach(cell));
                        moved_any = true;
                    }
                }
            }
            // The column span a row declares no longer holds.
            if !rows && moved_any && xml.attr(row_node, Ns::None, "spans").is_some() {
                changes.push(Change::RemoveAttr(row_node, "spans"));
            }
        }
    }
    // Ranges named in the sheet's own elements.
    for node in xml.descendants(xml.root()) {
        let attribute = match xml.local(node) {
            "mergeCell" | "hyperlink" | "dimension" => "ref",
            "conditionalFormatting" | "dataValidation" | "selection" => "sqref",
            _ => continue,
        };
        let Some(value) = xml.attr(node, Ns::None, attribute) else {
            continue;
        };
        let new: Vec<String> = value
            .split_whitespace()
            .filter_map(|text| parse_range(text).and_then(|r| moved_range(r, rows, at, delta)))
            .map(|r| range_text(&r))
            .collect();
        let new = new.join(" ");
        if new == value.split_whitespace().collect::<Vec<_>>().join(" ") {
            continue;
        }
        if !new.is_empty() {
            changes.push(Change::Attr(node, attribute, new));
        } else if matches!(xml.local(node), "dimension" | "selection") {
            changes.push(Change::Attr(node, attribute, "A1".into()));
        } else {
            changes.push(Change::Detach(node));
        }
    }
    if !rows && let Some(cols) = xml.child(xml.root(), Ns::X, "cols") {
        for spec in xml.children_named(cols, Ns::X, "col") {
            let min = attr_u32(xml, spec, "min").unwrap_or(1).saturating_sub(1);
            let max = attr_u32(xml, spec, "max").unwrap_or(1).saturating_sub(1);
            match moved_range(
                Range {
                    c1: min,
                    c2: max,
                    r1: 0,
                    r2: 0,
                },
                false,
                at,
                delta,
            ) {
                Some(r) if (r.c1, r.c2) == (min, max) => {}
                Some(r) => {
                    changes.push(Change::Attr(spec, "min", (r.c1 + 1).to_string()));
                    changes.push(Change::Attr(spec, "max", (r.c2 + 1).to_string()));
                }
                None => changes.push(Change::Detach(spec)),
            }
        }
    }
    commit(edits, &part, changes)?;
    if delta > 0 && at > 0 {
        format_inserted(edits, &part, rows, at, delta as u32)?;
    }
    // Drawings anchored to cells move with them.
    let rels = edits.rels(&part)?;
    if let Some(drawing) = rels.by_kind("drawing").map(|r| r.target.clone()) {
        let xml = edits.read(&drawing)?;
        let local = if rows { "row" } else { "col" };
        let mut changes = Vec::new();
        for marker in xml
            .descendants(xml.root())
            .filter(|&n| matches!(xml.local(n), "from" | "to"))
        {
            if let Some(node) = xml.children(marker).find(|&c| xml.local(c) == local)
                && let Ok(index) = xml.text(node).trim().parse::<u32>()
            {
                let new = moved(index, at, delta).unwrap_or(at);
                if new != index {
                    changes.push(Change::Text(node, new.to_string()));
                }
            }
        }
        commit(edits, &drawing, changes)?;
    }
    let target = name.to_owned();
    rewrite_formulas(edits, main, &mut |formula_sheet, tokens| {
        for token in tokens.iter_mut() {
            let Token::Reference(text) = token else {
                continue;
            };
            let (sheet, rest) = match text.rsplit_once('!') {
                Some((sheet, rest)) => (Some(unquote(sheet)), rest.to_owned()),
                None => (None, text.clone()),
            };
            let reads_target = sheet
                .as_deref()
                .unwrap_or(formula_sheet)
                .eq_ignore_ascii_case(&target);
            if !reads_target {
                continue;
            }
            let replaced = move_reference(&rest, rows, at, delta);
            *token = match (replaced, text.rsplit_once('!')) {
                (Some(new), Some((prefix, _))) => Token::Reference(format!("{prefix}!{new}")),
                (Some(new), None) => Token::Reference(new),
                (None, _) => Token::Error("#REF!".into()),
            };
        }
    })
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

/// A reference without its sheet after an insertion or deletion, keeping `$` marks.
fn move_reference(text: &str, rows: bool, at: u32, delta: i64) -> Option<String> {
    let parts: Vec<&str> = text.split(':').collect();
    let range = parse_range(text)?;
    let new = moved_range(range, rows, at, delta)?;
    let whole_columns = range.r1 == 0 && range.r2 >= 1_048_575;
    let whole_rows = range.c1 == 0 && range.c2 >= 16_383;
    let write = |part: &str, col: u32, row: u32| {
        let absolute_col = part.starts_with('$');
        let absolute_row = part.trim_start_matches('$').contains('$');
        let mut out = String::new();
        if !whole_rows {
            if absolute_col {
                out.push('$');
            }
            out.push_str(&column_name(col));
        }
        if !whole_columns {
            if absolute_row {
                out.push('$');
            }
            out.push_str(&(row + 1).to_string());
        }
        out
    };
    let first = write(parts[0], new.c1, new.r1);
    if parts.len() == 1 {
        return Some(first);
    }
    Some(format!("{first}:{}", write(parts[1], new.c2, new.r2)))
}

/// Rewrites every formula in the workbook, and every defined name, with `f` over its
/// tokens; `f` is given the name of the sheet the formula is on.
fn rewrite_formulas(
    edits: &mut Edits<'_>,
    main: &str,
    f: &mut dyn FnMut(&str, &mut Vec<Token>),
) -> Result<(), GoatError> {
    let list = entries(edits, main)?;
    let mut rewrite = |sheet: &str, text: &str| -> Option<String> {
        let mut tokens = tokenize(text);
        let before = tokens.clone();
        f(sheet, &mut tokens);
        (tokens != before).then(|| render(&tokens))
    };
    for entry in &list {
        let xml = edits.read(&entry.part)?;
        let changes: Vec<Change> = xml
            .descendants(xml.root())
            .filter(|&n| matches!(xml.local(n), "f" | "formula"))
            .filter_map(|node| {
                let text = xml.text(node);
                if text.is_empty() {
                    return None;
                }
                rewrite(&entry.name, &text).map(|new| Change::Text(node, new))
            })
            .collect();
        commit(edits, &entry.part, changes)?;
    }
    let workbook = edits.read(main)?;
    let first = list.first().map(|e| e.name.clone()).unwrap_or_default();
    let changes: Vec<Change> = workbook
        .child(workbook.root(), Ns::X, "definedNames")
        .map(|d| {
            workbook
                .children_named(d, Ns::X, "definedName")
                .filter_map(|node| {
                    let sheet = attr_u32(workbook, node, "localSheetId")
                        .and_then(|i| list.get(i as usize))
                        .map_or(first.as_str(), |e| e.name.as_str());
                    rewrite(sheet, &workbook.text(node)).map(|new| Change::Text(node, new))
                })
                .collect()
        })
        .unwrap_or_default();
    commit(edits, main, changes)
}

/// One sheet's cells for recalculation: values, formulas, and their elements.
struct Grid {
    name: String,
    part: String,
    cells: HashMap<(u32, u32), (V, Option<String>, NodeId)>,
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
        _ => raw
            .and_then(|v| v.trim().parse::<f64>().ok())
            .map_or(V::Blank, V::Num),
    }
}

/// Evaluated cells by (sheet, column, row).
type Memo = HashMap<(usize, u32, u32), Result<V, Unsupported>>;

struct Book<'g> {
    grids: &'g [Grid],
    current: usize,
    defined: &'g [(String, Option<usize>, String)],
    date1904: bool,
    dirty: &'g BTreeSet<(usize, u32, u32)>,
    memo: RefCell<Memo>,
    active: RefCell<BTreeSet<(usize, u32, u32)>>,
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

    /// A cell's value, recalculated first when it is a dirty formula.
    fn get(&self, sheet: usize, col: u32, row: u32) -> Result<V, Unsupported> {
        let key = (sheet, col, row);
        if let Some(found) = self.memo.borrow().get(&key) {
            return found.clone();
        }
        let grid = &self.grids[sheet];
        let Some((value, formula, _)) = grid.cells.get(&(col, row)) else {
            return Ok(V::Blank);
        };
        let (Some(formula), true) = (formula, self.dirty.contains(&key)) else {
            return Ok(value.clone());
        };
        if !self.active.borrow_mut().insert(key) {
            return Err(Unsupported("a circular reference".into()));
        }
        let view = Book {
            grids: self.grids,
            current: sheet,
            defined: self.defined,
            date1904: self.date1904,
            dirty: self.dirty,
            memo: RefCell::new(std::mem::take(&mut *self.memo.borrow_mut())),
            active: RefCell::new(std::mem::take(&mut *self.active.borrow_mut())),
        };
        let result = eval::evaluate(formula, &view, (col, row));
        *self.memo.borrow_mut() = view.memo.into_inner();
        *self.active.borrow_mut() = view.active.into_inner();
        self.active.borrow_mut().remove(&key);
        self.memo.borrow_mut().insert(key, result.clone());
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
        self.defined
            .iter()
            .find(|(n, local, _)| n.eq_ignore_ascii_case(name) && *local == Some(self.current))
            .or_else(|| {
                self.defined
                    .iter()
                    .find(|(n, local, _)| n.eq_ignore_ascii_case(name) && local.is_none())
            })
            .map(|(_, _, value)| value.clone())
    }

    fn extent(&self, sheet: Option<&str>) -> (u32, u32) {
        self.sheet_index(sheet)
            .map_or((0, 0), |i| self.grids[i].extent)
    }

    fn date1904(&self) -> bool {
        self.date1904
    }
}

/// Recalculates every formula that reads a changed cell, directly or through other
/// formulas, and writes the new values. Formulas the evaluator cannot compute lose their
/// stored value and the workbook asks to be recalculated when opened.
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
        let mut cells = HashMap::new();
        let mut extent = (0u32, 0u32);
        for cell in xml.descendants(xml.root()).filter(|&n| xml.local(n) == "c") {
            let Some((col, row)) = xml.attr(cell, Ns::None, "r").and_then(|r| parse_ref(&r)) else {
                continue;
            };
            let formula = xml
                .child(cell, Ns::X, "f")
                .map(|f| xml.text(f).into_owned())
                .filter(|f| !f.is_empty());
            extent = (extent.0.max(col), extent.1.max(row));
            cells.insert((col, row), (cell_value(xml, cell, &strings), formula, cell));
        }
        grids.push(Grid {
            name: entry.name.clone(),
            part: entry.part.clone(),
            cells,
            extent,
        });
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
    // The formulas to recalculate: all after a structural change, else those reading a
    // changed cell, followed through the formulas that read them.
    let mut dirty: BTreeSet<(usize, u32, u32)> = BTreeSet::new();
    let formula_cells: Vec<(usize, u32, u32, Vec<Area>)> = grids
        .iter()
        .enumerate()
        .flat_map(|(index, grid)| {
            grid.cells
                .iter()
                .filter_map(move |(&(col, row), (_, formula, _))| {
                    formula
                        .as_ref()
                        .map(|f| (index, col, row, eval::references(f)))
                })
        })
        .collect();
    if everything {
        dirty.extend(formula_cells.iter().map(|(s, c, r, _)| (*s, *c, *r)));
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
        for &(sheet, col, row) in &changed {
            if grids[sheet]
                .cells
                .get(&(col, row))
                .is_some_and(|(_, f, _)| f.is_some())
            {
                dirty.insert((sheet, col, row));
            }
        }
        // Each area a formula reads, filed under the bands of 64 rows it covers; areas
        // over many bands (whole columns) are checked for every change.
        const BAND: u32 = 64;
        let mut watched: Vec<(usize, usize, &Area)> = Vec::new();
        let mut bands: HashMap<(usize, u32), Vec<usize>> = HashMap::new();
        let mut wide: Vec<usize> = Vec::new();
        for (formula, (index, _, _, areas)) in formula_cells.iter().enumerate() {
            for area in areas {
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
                let (index, fc, fr, _) = &formula_cells[*formula];
                if *area_sheet == sheet
                    && (area.c1..=area.c2).contains(&col)
                    && (area.r1..=area.r2).contains(&row)
                    && dirty.insert((*index, *fc, *fr))
                {
                    changed.push((*index, *fc, *fr));
                }
            }
        }
    }
    if dirty.is_empty() {
        return Ok(());
    }
    let book = Book {
        grids: &grids,
        current: 0,
        defined: &defined,
        date1904,
        dirty: &dirty,
        memo: RefCell::default(),
        active: RefCell::default(),
    };
    let mut results = Vec::new();
    for &(sheet, col, row) in &dirty {
        results.push(((sheet, col, row), book.get(sheet, col, row)));
    }
    let mut unevaluable = Vec::new();
    for ((sheet, col, row), result) in results {
        let grid = &grids[sheet];
        let Some(&(_, _, node)) = grid.cells.get(&(col, row)) else {
            continue;
        };
        // The stored value: its type and text, or none when it cannot be computed here.
        let stored = match result {
            Ok(value) => {
                let value = match value {
                    V::Array(rows) => rows
                        .first()
                        .and_then(|r| r.first())
                        .cloned()
                        .unwrap_or(V::Blank),
                    other => other,
                };
                match value {
                    // A formula that reads an empty cell shows 0.
                    V::Blank | V::Array(_) => Some((None, "0".to_owned())),
                    V::Num(n) => Some((None, number_text(n))),
                    V::Text(t) => Some((Some("str"), t.to_string())),
                    V::Bool(b) => Some((Some("b"), u8::from(b).to_string())),
                    V::Err(e) => Some((Some("e"), e.to_owned())),
                }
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
    Ok(())
}
