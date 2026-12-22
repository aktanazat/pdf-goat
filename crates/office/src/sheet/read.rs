//! A workbook read as JSON: sheets with their cells (values, formulas, number formats,
//! shown text, and formatting), merged ranges, column widths, conditional formats, print
//! settings, and the workbook's defined names.

use goat_common::GoatError;
use serde_json::{Map, Value, json};

use crate::package::{Package, fail};

use super::Workbook;
use super::cells::{Range, Sheet, Value as CellValue, column_name, parse_range};

fn range_text(range: &Range) -> String {
    let a = format!("{}{}", column_name(range.c1), range.r1 + 1);
    if range.c1 == range.c2 && range.r1 == range.r2 {
        a
    } else {
        format!("{a}:{}{}", column_name(range.c2), range.r2 + 1)
    }
}

fn hex(color: pdf_compose::print::Color) -> String {
    format!(
        "{:02X}{:02X}{:02X}",
        (color.r * 255.0).round() as u8,
        (color.g * 255.0).round() as u8,
        (color.b * 255.0).round() as u8
    )
}

fn cell_json(book: &Workbook<'_>, sheet_value: &super::cells::Cell, row: u32) -> Value {
    let mut out = Map::new();
    out.insert(
        "ref".into(),
        format!("{}{}", column_name(sheet_value.col), row + 1).into(),
    );
    let xf = book.styles.xf(sheet_value.style);
    let code = xf.map_or("General", |xf| book.styles.format_code(xf.num_fmt));
    match &sheet_value.value {
        CellValue::Empty => {
            out.insert("type".into(), "empty".into());
        }
        CellValue::Number(n) => {
            out.insert("type".into(), "number".into());
            out.insert("value".into(), json!(n));
            out.insert(
                "text".into(),
                crate::numfmt::format(*n, code, book.date1904).text.into(),
            );
            if crate::numfmt::is_date(code) {
                out.insert("date".into(), true.into());
            }
        }
        CellValue::Text(text) => {
            out.insert("type".into(), "text".into());
            out.insert("value".into(), text.to_string().into());
        }
        CellValue::Rich(rich) => {
            out.insert("type".into(), "text".into());
            out.insert("value".into(), rich.text.clone().into());
            out.insert("rich".into(), true.into());
        }
        CellValue::Bool(b) => {
            out.insert("type".into(), "boolean".into());
            out.insert("value".into(), (*b).into());
        }
        CellValue::Error(e) => {
            out.insert("type".into(), "error".into());
            out.insert("value".into(), e.to_string().into());
        }
    }
    if let Some(formula) = &sheet_value.formula {
        out.insert("formula".into(), format!("={formula}").into());
    }
    if code != "General" {
        out.insert("format".into(), code.into());
    }
    if let Some(xf) = xf {
        let mut style = Map::new();
        if let Some(font) = book.styles.fonts.get(xf.font) {
            if font.bold == Some(true) {
                style.insert("bold".into(), true.into());
            }
            if font.italic == Some(true) {
                style.insert("italic".into(), true.into());
            }
            if font.underline == Some(true) {
                style.insert("underline".into(), true.into());
            }
            let default_color = book.styles.fonts.first().and_then(|f| f.color);
            if let Some(color) = font.color.filter(|c| Some(*c) != default_color) {
                style.insert("color".into(), hex(color).into());
            }
        }
        if let Some(fill) = book.styles.fills.get(xf.fill).copied().flatten() {
            style.insert("fill".into(), hex(fill).into());
        }
        if let Some(horizontal) = &xf.align.horizontal {
            style.insert("align".into(), horizontal.clone().into());
        }
        if xf.align.wrap {
            style.insert("wrap".into(), true.into());
        }
        if !style.is_empty() {
            out.insert("style".into(), Value::Object(style));
        }
    }
    Value::Object(out)
}

fn sheet_json(book: &Workbook<'_>, index: usize, sheet: &Sheet, area: Option<Range>) -> Value {
    let entry = &book.sheets[index];
    let mut cells = Vec::new();
    let mut last = (0u32, 0u32);
    for row in &sheet.rows {
        if area.is_some_and(|a| row.index < a.r1 || row.index > a.r2) {
            continue;
        }
        for cell in &row.cells {
            if area.is_some_and(|a| !a.contains(cell.col, row.index)) {
                continue;
            }
            if cell.value.is_empty() && cell.formula.is_none() {
                continue;
            }
            last = (last.0.max(cell.col), last.1.max(row.index));
            cells.push(cell_json(book, cell, row.index));
        }
    }
    let mut out = Map::new();
    out.insert("name".into(), entry.name.clone().into());
    out.insert("index".into(), (index + 1).into());
    if entry.hidden {
        out.insert("hidden".into(), true.into());
    }
    if !cells.is_empty() {
        out.insert(
            "used".into(),
            range_text(&Range {
                c1: 0,
                r1: 0,
                c2: last.0,
                r2: last.1,
            })
            .into(),
        );
    }
    if !sheet.merges.is_empty() {
        out.insert(
            "merged".into(),
            sheet
                .merges
                .iter()
                .map(range_text)
                .map(Value::from)
                .collect(),
        );
    }
    // One entry per column range as the sheet gives it: `B`, or `B:D`.
    let widths: Map<String, Value> = sheet
        .cols
        .iter()
        .filter_map(|spec| {
            let width = spec.width?;
            let key = if spec.min == spec.max {
                column_name(spec.min)
            } else {
                format!("{}:{}", column_name(spec.min), column_name(spec.max))
            };
            Some((key, json!(width)))
        })
        .collect();
    if !widths.is_empty() {
        out.insert("column_widths".into(), Value::Object(widths));
    }
    let areas = book.local_ranges(index, "_xlnm.Print_Area");
    if !areas.is_empty() {
        out.insert(
            "print_area".into(),
            areas.iter().map(range_text).map(Value::from).collect(),
        );
    }
    if !sheet.rules.is_empty() {
        out.insert(
            "conditional_formats".into(),
            sheet
                .rules
                .iter()
                .map(|rule| {
                    json!({
                        "ranges": rule.ranges.iter().map(range_text).collect::<Vec<_>>(),
                        "type": rule.kind,
                        "operator": rule.operator,
                        "formulas": rule.formulas,
                        "priority": rule.priority,
                    })
                })
                .collect(),
        );
    }
    out.insert("cells".into(), Value::Array(cells));
    Value::Object(out)
}

/// The workbook as JSON, or one sheet (`Sheet1`) or one range of it (`Sheet1!A1:D20`).
pub fn read(package: &Package, main: &str, select: Option<&str>) -> Result<Value, GoatError> {
    let book = Workbook::load(package, main)?;
    let (wanted, area) = match select {
        Some(select) => {
            let (name, range) = match select.rsplit_once('!') {
                Some((name, range)) => (name.trim_matches('\''), Some(range)),
                None => (select, None),
            };
            let Some(index) = book
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(name))
            else {
                let names: Vec<&str> = book.sheets.iter().map(|s| s.name.as_str()).collect();
                return fail(format!(
                    "the workbook has no sheet {name:?}; its sheets are {names:?}"
                ));
            };
            let area = match range {
                Some(range) => Some(parse_range(range).ok_or_else(|| {
                    GoatError::message(format!("{range:?} is not a cell range such as A1:D20"))
                })?),
                None => None,
            };
            (Some(index), area)
        }
        None => (None, None),
    };
    let mut sheets = Vec::new();
    for (index, entry) in book.sheets.iter().enumerate() {
        if wanted.is_some_and(|w| w != index) {
            continue;
        }
        if entry.chart {
            sheets.push(json!({ "name": entry.name, "index": index + 1, "chart": true }));
            continue;
        }
        let sheet = book.sheet(index)?;
        sheets.push(sheet_json(&book, index, &sheet, area));
    }
    let mut out = Map::new();
    out.insert("sheets".into(), Value::Array(sheets));
    if select.is_none() && !book.defined.is_empty() {
        out.insert(
            "defined_names".into(),
            book.defined
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "sheet": d.local.and_then(|i| book.sheets.get(i)).map(|s| s.name.clone()),
                        "refers_to": d.value,
                    })
                })
                .collect(),
        );
    }
    // Formulas whose stored values are stale until the workbook is opened.
    let workbook = package.xml(main)?;
    if workbook
        .child(workbook.root(), crate::xml::Ns::X, "calcPr")
        .and_then(|calc| workbook.attr(calc, crate::xml::Ns::None, "fullCalcOnLoad"))
        .is_some_and(|v| v == "1" || v == "true")
    {
        out.insert("recalculates_on_open".into(), true.into());
    }
    Ok(Value::Object(out))
}
