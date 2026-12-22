//! OpenDocument spreadsheets (`.ods`) read as Excel workbooks: cell values, formulas
//! rewritten in Excel's syntax, number formats from data styles, cell formats, merges,
//! column widths and row heights, hidden rows, columns, and sheets, print ranges, page
//! setup, headers and footers, and pictures.

use std::collections::HashMap;

use goat_common::GoatError;

use crate::edit::{escape, escape_attr};
use crate::package::{Package, Writer};
use crate::report::Warnings;
use crate::sheet::cells::column_name;
use crate::xml::{NodeId, Ns, Xml};

use super::draw::emu;
use super::{Props, Styles, border, color, length};

/// A sheet drawing part: its name, XML, and the media files it uses.
type DrawingPart = (String, String, Vec<(String, Vec<u8>)>);

const MAX_ROWS: u32 = 1_048_576;
const MAX_COLUMNS: u32 = 16_384;

/// The cell formats of the workbook being written.
#[derive(Default)]
struct Formats {
    fonts: Vec<String>,
    fills: Vec<String>,
    borders: Vec<String>,
    codes: Vec<(u32, String)>,
    xfs: Vec<String>,
    by_style: HashMap<String, usize>,
}

impl Formats {
    fn new() -> Self {
        Self {
            fonts: vec!["<font><sz val=\"10\"/><name val=\"Liberation Sans\"/></font>".into()],
            fills: vec![
                "<fill><patternFill patternType=\"none\"/></fill>".into(),
                "<fill><patternFill patternType=\"gray125\"/></fill>".into(),
            ],
            borders: vec!["<border><left/><right/><top/><bottom/><diagonal/></border>".into()],
            codes: Vec::new(),
            xfs: vec![
                "<xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/>".into(),
            ],
            by_style: HashMap::new(),
        }
    }

    fn index(list: &mut Vec<String>, item: String) -> usize {
        match list.iter().position(|known| *known == item) {
            Some(index) => index,
            None => {
                list.push(item);
                list.len() - 1
            }
        }
    }

    /// The cell format index of OpenDocument cell style `name`.
    fn xf(&mut self, styles: &Styles, name: &str) -> usize {
        if let Some(index) = self.by_style.get(name) {
            return *index;
        }
        let style = styles.resolved("table-cell", name);
        let get = |props: &Props, ns: Ns, key: &str| props.get(&(ns, key.to_owned())).cloned();
        // Font.
        let text = &style.text;
        let mut font = String::from("<font>");
        if get(text, Ns::Fo, "font-weight").is_some_and(|w| super::draw::bold(&w)) {
            font.push_str("<b/>");
        }
        if get(text, Ns::Fo, "font-style").is_some_and(|s| s == "italic" || s == "oblique") {
            font.push_str("<i/>");
        }
        if get(text, Ns::Style, "text-line-through-style").is_some_and(|s| s != "none") {
            font.push_str("<strike/>");
        }
        if get(text, Ns::Style, "text-underline-style").is_some_and(|s| s != "none") {
            font.push_str("<u/>");
        }
        let size = get(text, Ns::Fo, "font-size")
            .and_then(|s| length(&s))
            .unwrap_or(10.0);
        font.push_str(&format!("<sz val=\"{size}\"/>"));
        if let Some(hex) = get(text, Ns::Fo, "color").and_then(|c| color(&c)) {
            font.push_str(&format!("<color rgb=\"FF{hex}\"/>"));
        }
        let family = get(text, Ns::Style, "font-name")
            .map(|n| styles.font(&n))
            .unwrap_or_else(|| "Liberation Sans".into());
        font.push_str(&format!("<name val=\"{}\"/></font>", escape_attr(&family)));
        let font = Self::index(&mut self.fonts, font);
        // Fill.
        let fill = match get(&style.cell, Ns::Fo, "background-color").and_then(|c| color(&c)) {
            Some(hex) => Self::index(
                &mut self.fills,
                format!(
                    "<fill><patternFill patternType=\"solid\"><fgColor rgb=\"FF{hex}\"/><bgColor indexed=\"64\"/></patternFill></fill>"
                ),
            ),
            None => 0,
        };
        // Border.
        let mut sides = String::new();
        for side in ["left", "right", "top", "bottom"] {
            let value = get(&style.cell, Ns::Fo, &format!("border-{side}"))
                .or_else(|| get(&style.cell, Ns::Fo, "border"));
            match value.as_deref().and_then(border) {
                Some((width, kind, hex)) => {
                    let line = match (kind.as_str(), width) {
                        ("double", _) => "double",
                        ("dashed", _) => "dashed",
                        ("dotted", _) => "dotted",
                        (_, w) if w >= 2.0 => "thick",
                        (_, w) if w >= 1.0 => "medium",
                        _ => "thin",
                    };
                    sides.push_str(&format!(
                        "<{side} style=\"{line}\"><color rgb=\"FF{hex}\"/></{side}>"
                    ));
                }
                None => sides.push_str(&format!("<{side}/>")),
            }
        }
        let border = Self::index(
            &mut self.borders,
            format!("<border>{sides}<diagonal/></border>"),
        );
        // Number format.
        let code = style
            .data_style
            .as_ref()
            .and_then(|d| styles.data.get(d))
            .cloned()
            .unwrap_or_else(|| "General".into());
        let number = match (0..50).find(|id| crate::numfmt::builtin(*id) == Some(code.as_str())) {
            Some(id) => id,
            None => match self.codes.iter().find(|(_, c)| *c == code) {
                Some((id, _)) => *id,
                None => {
                    let id = 164 + self.codes.len() as u32;
                    self.codes.push((id, code));
                    id
                }
            },
        };
        // Alignment.
        let mut alignment = String::new();
        let horizontal = match get(&style.paragraph, Ns::Fo, "text-align").as_deref() {
            Some("center") => Some("center"),
            Some("end") | Some("right") => Some("right"),
            Some("start") | Some("left") => Some("left"),
            Some("justify") => Some("justify"),
            _ => None,
        };
        if let Some(horizontal) = horizontal
            && get(&style.cell, Ns::Style, "text-align-source").as_deref() != Some("value-type")
        {
            alignment.push_str(&format!(" horizontal=\"{horizontal}\""));
        }
        match get(&style.cell, Ns::Style, "vertical-align").as_deref() {
            Some("middle") => alignment.push_str(" vertical=\"center\""),
            Some("top") => alignment.push_str(" vertical=\"top\""),
            _ => {}
        }
        if get(&style.cell, Ns::Fo, "wrap-option").is_some_and(|w| w == "wrap") {
            alignment.push_str(" wrapText=\"1\"");
        }
        if let Some(angle) = get(&style.cell, Ns::Style, "rotation-angle")
            .and_then(|a| a.trim_end_matches("deg").parse::<i32>().ok())
            && angle != 0
        {
            alignment.push_str(&format!(
                " textRotation=\"{}\"",
                angle.clamp(-90, 90).rem_euclid(181)
            ));
        }
        let alignment = if alignment.is_empty() {
            String::new()
        } else {
            format!("<alignment{alignment}/>")
        };
        let xf = format!(
            "<xf numFmtId=\"{number}\" fontId=\"{font}\" fillId=\"{fill}\" borderId=\"{border}\" xfId=\"0\" applyNumberFormat=\"1\" applyFont=\"1\" applyFill=\"1\" applyBorder=\"1\" applyAlignment=\"1\">{alignment}</xf>"
        );
        let index = Self::index(&mut self.xfs, xf);
        self.by_style.insert(name.to_owned(), index);
        index
    }

    fn xml(&self) -> String {
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">",
        );
        if !self.codes.is_empty() {
            out.push_str(&format!("<numFmts count=\"{}\">", self.codes.len()));
            for (id, code) in &self.codes {
                out.push_str(&format!(
                    "<numFmt numFmtId=\"{id}\" formatCode=\"{}\"/>",
                    escape_attr(code)
                ));
            }
            out.push_str("</numFmts>");
        }
        for (name, list) in [
            ("fonts", &self.fonts),
            ("fills", &self.fills),
            ("borders", &self.borders),
        ] {
            out.push_str(&format!(
                "<{name} count=\"{}\">{}</{name}>",
                list.len(),
                list.concat()
            ));
        }
        out.push_str("<cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs>");
        out.push_str(&format!(
            "<cellXfs count=\"{}\">{}</cellXfs>",
            self.xfs.len(),
            self.xfs.concat()
        ));
        out.push_str("<cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>");
        out
    }
}

/// One cell's content: its value as written to the sheet, and its formula.
struct Content {
    /// `t` attribute and value text; `None` for a formatted cell with nothing in it.
    value: Option<(Option<&'static str>, String)>,
    formula: Option<String>,
    style: Option<String>,
}

fn cell_content(xml: &Xml, cell: NodeId, inherited: Option<&str>) -> Content {
    let get = |name: &str| xml.attr(cell, Ns::Office, name).map(|v| v.into_owned());
    let style = xml
        .attr(cell, Ns::Table, "style-name")
        .map(|s| s.into_owned())
        .or_else(|| inherited.map(str::to_owned));
    let formula = xml
        .attr(cell, Ns::Table, "formula")
        .and_then(|f| excel_formula(&f));
    let text = || {
        let paragraphs: Vec<String> = xml
            .children(cell)
            .filter(|&c| xml.local(c) == "p")
            .map(|p| paragraph_text(xml, p))
            .collect();
        paragraphs.join("\n")
    };
    let value = match get("value-type").as_deref() {
        Some("float") | Some("percentage") | Some("currency") => get("value").map(|v| (None, v)),
        Some("date") => get("date-value")
            .and_then(|d| date_serial(&d))
            .map(|v| (None, v.to_string())),
        Some("time") => get("time-value")
            .and_then(|t| time_fraction(&t))
            .map(|v| (None, v.to_string())),
        Some("boolean") => get("boolean-value")
            .map(|b| (Some("b"), if b == "true" { "1".into() } else { "0".into() })),
        Some("string") => {
            let text = get("string-value").unwrap_or_else(text);
            Some((
                Some(if formula.is_some() {
                    "str"
                } else {
                    "inlineStr"
                }),
                text,
            ))
        }
        _ => {
            let text = text();
            (!text.is_empty()).then_some((Some("inlineStr"), text))
        }
    };
    Content {
        value,
        formula,
        style,
    }
}

/// The text of a cell paragraph: spans, spaces, tabs, line breaks, and links.
fn paragraph_text(xml: &Xml, node: NodeId) -> String {
    let mut out = String::new();
    for child in xml.nodes(node) {
        if !xml.is_element(child) {
            if let Some(text) = xml.node_text(child) {
                out.push_str(&text);
            }
            continue;
        }
        match xml.local(child) {
            "s" => {
                let count = xml
                    .attr(child, Ns::Text, "c")
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(1);
                out.push_str(&" ".repeat(count));
            }
            "tab" => out.push('\t'),
            "line-break" => out.push('\n'),
            "annotation" => {}
            _ => out.push_str(&paragraph_text(xml, child)),
        }
    }
    out
}

/// `2023-03-15` or `2023-03-15T12:30:00` as a 1900-calendar serial.
fn date_serial(text: &str) -> Option<f64> {
    let (date, time) = text.split_once('T').unwrap_or((text, ""));
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let mut serial = crate::formula::eval::serial(year, month, day, false);
    if !time.is_empty() {
        let mut fields = time.split(':');
        let h: f64 = fields.next()?.parse().ok()?;
        let m: f64 = fields.next().and_then(|m| m.parse().ok()).unwrap_or(0.0);
        let s: f64 = fields
            .next()
            .and_then(|s| s.trim_end_matches('Z').parse().ok())
            .unwrap_or(0.0);
        serial += (h * 3600.0 + m * 60.0 + s) / 86400.0;
    }
    Some(serial)
}

/// `PT12H30M00S` as a fraction of a day.
fn time_fraction(text: &str) -> Option<f64> {
    let rest = text
        .strip_prefix("PT")
        .or_else(|| text.strip_prefix("-PT"))?;
    let mut total = 0.0;
    let mut number = String::new();
    for ch in rest.chars() {
        match ch {
            'H' => total += number.parse::<f64>().ok()? * 3600.0,
            'M' => total += number.parse::<f64>().ok()? * 60.0,
            'S' => total += number.parse::<f64>().ok()?,
            _ => {
                number.push(ch);
                continue;
            }
        }
        number.clear();
    }
    let fraction = total / 86400.0;
    Some(if text.starts_with('-') {
        -fraction
    } else {
        fraction
    })
}

/// An OpenFormula (`of:=SUM([.A1:.B2])`) in Excel's syntax (`SUM(A1:B2)`).
pub fn excel_formula(text: &str) -> Option<String> {
    let body = text
        .split_once(":=")
        .map_or(text, |(_, rest)| rest)
        .trim_start_matches('=');
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                out.push('"');
                for inner in chars.by_ref() {
                    out.push(inner);
                    if inner == '"' {
                        break;
                    }
                }
            }
            '[' => {
                let mut reference = String::new();
                let mut quoted = false;
                for inner in chars.by_ref() {
                    match inner {
                        '\'' => {
                            quoted = !quoted;
                            reference.push(inner);
                        }
                        ']' if !quoted => break,
                        _ => reference.push(inner),
                    }
                }
                out.push_str(&excel_reference(&reference));
            }
            ';' => out.push(','),
            _ => out.push(ch),
        }
    }
    let out = out.replace("COM.MICROSOFT.", "");
    (!out.is_empty()).then_some(out)
}

/// One OpenFormula reference (`.A1`, `$Sheet1.A1:.B2`, `'My Sheet'.A1`) in Excel's form.
fn excel_reference(text: &str) -> String {
    let mut sheet = None;
    let mut cells = Vec::new();
    for part in split_outside_quotes(text, ':') {
        let (name, cell) = match rfind_outside_quotes(&part, '.') {
            Some(at) => (Some(&part[..at]), &part[at + 1..]),
            None => (None, part.as_str()),
        };
        if let Some(name) = name
            .map(|n| n.trim_start_matches('$'))
            .filter(|n| !n.is_empty())
            && sheet.is_none()
        {
            sheet = Some(name.to_owned());
        }
        cells.push(cell.to_owned());
    }
    let cells = cells.join(":");
    match sheet {
        Some(name) => {
            let bare = name.trim_matches('\'').replace("''", "'");
            if bare.chars().all(|c| c.is_alphanumeric() || c == '_') {
                format!("{bare}!{cells}")
            } else {
                format!("'{}'!{cells}", bare.replace('\'', "''"))
            }
        }
        None => cells,
    }
}

fn split_outside_quotes(text: &str, separator: char) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    for ch in text.chars() {
        if ch == '\'' {
            quoted = !quoted;
        }
        if ch == separator && !quoted {
            parts.push(String::new());
        } else if let Some(last) = parts.last_mut() {
            last.push(ch);
        }
    }
    parts
}

fn rfind_outside_quotes(text: &str, target: char) -> Option<usize> {
    let mut quoted = false;
    let mut found = None;
    for (index, ch) in text.char_indices() {
        if ch == '\'' {
            quoted = !quoted;
        } else if ch == target && !quoted {
            found = Some(index);
        }
    }
    found
}

/// A column, row, or cell of a table with its repeat count.
fn repeat(xml: &Xml, node: NodeId, name: &str) -> u32 {
    xml.attr(node, Ns::Table, name)
        .and_then(|r| r.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1)
}

/// The columns and rows of a table through groups and header sections.
fn table_parts(xml: &Xml, node: NodeId, columns: &mut Vec<NodeId>, rows: &mut Vec<NodeId>) {
    for child in xml.children(node) {
        match xml.local(child) {
            "table-column" => columns.push(child),
            "table-row" => rows.push(child),
            "table-columns"
            | "table-column-group"
            | "table-header-columns"
            | "table-rows"
            | "table-row-group"
            | "table-header-rows" => {
                table_parts(xml, child, columns, rows);
            }
            _ => {}
        }
    }
}

pub fn convert(
    package: &Package,
    content: &Xml,
    styles: &Styles,
    warnings: &mut Warnings,
) -> Result<Vec<u8>, GoatError> {
    let spreadsheet = content
        .child(content.root(), Ns::Office, "body")
        .and_then(|b| content.child(b, Ns::Office, "spreadsheet"))
        .ok_or_else(|| GoatError::message("the OpenDocument spreadsheet has no body"))?;
    let mut formats = Formats::new();
    let mut sheets = Vec::new();
    let mut defined = String::new();
    let mut drawings: Vec<DrawingPart> = Vec::new();
    for (index, table) in content
        .children_named(spreadsheet, Ns::Table, "table")
        .enumerate()
    {
        let name = content
            .attr(table, Ns::Table, "name")
            .map_or_else(|| format!("Sheet{}", index + 1), |n| n.into_owned());
        let (sheet, print, drawing) = convert_table(
            package,
            content,
            table,
            &name,
            styles,
            &mut formats,
            warnings,
        )?;
        if let Some(print) = print {
            defined.push_str(&format!(
                "<definedName name=\"_xlnm.Print_Area\" localSheetId=\"{index}\">{}</definedName>",
                escape(&print)
            ));
        }
        let hidden = content
            .attr(table, Ns::Table, "style-name")
            .map(|s| styles.resolved("table", &s))
            .and_then(|s| s.table.get(&(Ns::Table, "display".to_owned())).cloned())
            .is_some_and(|d| d == "false");
        if let Some((xml, media)) = drawing {
            drawings.push((format!("drawing{}.xml", drawings.len() + 1), xml, media));
            sheets.push((name, sheet, hidden, Some(drawings.len())));
        } else {
            sheets.push((name, sheet, hidden, None));
        }
    }
    if sheets.is_empty() {
        return Err(GoatError::message(
            "the OpenDocument spreadsheet has no sheets",
        ));
    }
    let mut zip = Writer::new();
    let mut types = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>",
    );
    for extension in super::IMAGE_TYPES {
        types.push_str(&format!(
            "<Default Extension=\"{extension}\" ContentType=\"{}\"/>",
            super::image_type(extension)
        ));
    }
    types.push_str("<Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>");
    let mut workbook = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets>",
    );
    let mut workbook_rels = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdStyles\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>",
    );
    for (index, (name, sheet, hidden, drawing)) in sheets.iter().enumerate() {
        let n = index + 1;
        let state = if *hidden { " state=\"hidden\"" } else { "" };
        workbook.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{n}\"{state} r:id=\"rId{n}\"/>",
            escape_attr(name)
        ));
        workbook_rels.push_str(&format!(
            "<Relationship Id=\"rId{n}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"
        ));
        types.push_str(&format!(
            "<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"
        ));
        zip.add(&format!("xl/worksheets/sheet{n}.xml"), sheet.as_bytes());
        if let Some(drawing) = drawing {
            zip.add(
                &format!("xl/worksheets/_rels/sheet{n}.xml.rels"),
                format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rIdDrawing\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing\" Target=\"../drawings/drawing{drawing}.xml\"/></Relationships>").as_bytes(),
            );
        }
    }
    workbook.push_str("</sheets>");
    if !defined.is_empty() {
        workbook.push_str(&format!("<definedNames>{defined}</definedNames>"));
    }
    workbook.push_str("</workbook>");
    workbook_rels.push_str("</Relationships>");
    let mut media_count = 0;
    for (name, xml, media) in &drawings {
        types.push_str(&format!(
            "<Override PartName=\"/xl/drawings/{name}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawing+xml\"/>"
        ));
        zip.add(&format!("xl/drawings/{name}"), xml.as_bytes());
        let mut rels = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
        );
        for (index, (extension, bytes)) in media.iter().enumerate() {
            media_count += 1;
            let file = format!("image{media_count}.{extension}");
            rels.push_str(&format!(
                "<Relationship Id=\"rIdP{}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/image\" Target=\"../media/{file}\"/>",
                index + 1
            ));
            zip.add(&format!("xl/media/{file}"), bytes);
        }
        rels.push_str("</Relationships>");
        zip.add(&format!("xl/drawings/_rels/{name}.rels"), rels.as_bytes());
    }
    let core = super::core_properties(package);
    if core.is_some() {
        types.push_str("<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>");
    }
    types.push_str("</Types>");
    zip.add("[Content_Types].xml", types.as_bytes());
    zip.add(
        "_rels/.rels",
        super::text::package_relationships("xl/workbook.xml", core.is_some()).as_bytes(),
    );
    if let Some(core) = core {
        zip.add("docProps/core.xml", core.as_bytes());
    }
    zip.add("xl/workbook.xml", workbook.as_bytes());
    zip.add("xl/_rels/workbook.xml.rels", workbook_rels.as_bytes());
    zip.add("xl/styles.xml", formats.xml().as_bytes());
    Ok(zip.finish())
}

/// A column width in points as Excel's character count for a 7-pixel digit.
fn characters(points: f32) -> f32 {
    let px = points * 96.0 / 72.0;
    ((px - 5.0) / 7.0 * 256.0).trunc().max(0.0) / 256.0
}

type Drawing = Option<(String, Vec<(String, Vec<u8>)>)>;

fn convert_table(
    package: &Package,
    xml: &Xml,
    table: NodeId,
    sheet_name: &str,
    styles: &Styles,
    formats: &mut Formats,
    warnings: &mut Warnings,
) -> Result<(String, Option<String>, Drawing), GoatError> {
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    table_parts(xml, table, &mut columns, &mut rows);
    // The extent of content: the last row and column holding a value or formula.
    let mut last_row = 0u32;
    let mut last_col = 0u32;
    let mut any = false;
    let mut r = 0u32;
    for &row in &rows {
        let row_repeat = repeat(xml, row, "number-rows-repeated");
        let mut c = 0u32;
        let mut has = false;
        for cell in xml.children(row) {
            if !matches!(xml.local(cell), "table-cell" | "covered-table-cell") {
                continue;
            }
            let cell_repeat = repeat(xml, cell, "number-columns-repeated");
            let filled = xml.attr(cell, Ns::Office, "value-type").is_some()
                || xml.attr(cell, Ns::Table, "formula").is_some()
                || xml
                    .children(cell)
                    .any(|child| xml.local(child) == "p" || xml.ns(child) == Ns::Draw);
            if filled {
                has = true;
                last_col = last_col.max(c.saturating_add(cell_repeat - 1));
                let spanned = xml
                    .attr(cell, Ns::Table, "number-columns-spanned")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                last_col = last_col.max(c.saturating_add(spanned.saturating_sub(1)));
            }
            c = c.saturating_add(cell_repeat);
        }
        if has {
            any = true;
            last_row = last_row.max(r.saturating_add(row_repeat - 1));
        }
        r = r.saturating_add(row_repeat);
    }
    let last_row = last_row.min(MAX_ROWS - 1);
    let last_col = last_col.min(MAX_COLUMNS - 1);
    pdf_host::memory::check_items(u64::from(last_row + 1) * u64::from(last_col + 1), 16)
        .map_err(|shortfall| GoatError::message(format!("sheet {sheet_name} {shortfall}")))?;
    // Column widths and default cell styles.
    let mut cols = String::new();
    let mut column_styles: Vec<(u32, u32, Option<String>)> = Vec::new();
    let mut c = 0u32;
    for &column in &columns {
        let count = repeat(xml, column, "number-columns-repeated");
        let first = c;
        let last = c.saturating_add(count - 1).min(MAX_COLUMNS - 1);
        c = c.saturating_add(count);
        if first > last_col.max(first.min(MAX_COLUMNS - 1)) && first >= MAX_COLUMNS {
            break;
        }
        let style = xml
            .attr(column, Ns::Table, "style-name")
            .map(|s| styles.resolved("table-column", &s));
        let width = style
            .as_ref()
            .and_then(|s| {
                s.column
                    .get(&(Ns::Style, "column-width".to_owned()))
                    .cloned()
            })
            .and_then(|w| length(&w));
        let hidden = xml
            .attr(column, Ns::Table, "visibility")
            .is_some_and(|v| v != "visible");
        if first <= last_col {
            let shown_last = last.min(last_col.max(first));
            let mut attrs = String::new();
            if let Some(width) = width {
                attrs.push_str(&format!(
                    " width=\"{}\" customWidth=\"1\"",
                    characters(width)
                ));
            }
            if hidden {
                attrs.push_str(" hidden=\"1\"");
            }
            if !attrs.is_empty() {
                cols.push_str(&format!(
                    "<col min=\"{}\" max=\"{}\"{attrs}/>",
                    first + 1,
                    shown_last + 1
                ));
            }
        }
        column_styles.push((
            first,
            last,
            xml.attr(column, Ns::Table, "default-cell-style-name")
                .map(|s| s.into_owned()),
        ));
    }
    let column_style = |col: u32| {
        column_styles
            .iter()
            .find(|(first, last, _)| (*first..=*last).contains(&col))
            .and_then(|(_, _, style)| style.clone())
    };
    let mut data = String::new();
    let mut merges = Vec::new();
    let mut merge_xml = String::new();
    let mut anchors = String::new();
    let mut media = Vec::new();
    let mut r = 0u32;
    for &row in &rows {
        if r > last_row || !any {
            break;
        }
        let row_repeat = repeat(xml, row, "number-rows-repeated");
        let row_style = xml
            .attr(row, Ns::Table, "style-name")
            .map(|s| styles.resolved("table-row", &s))
            .unwrap_or_default();
        let height = row_style
            .row
            .get(&(Ns::Style, "row-height".to_owned()))
            .and_then(|h| length(h));
        let custom = row_style
            .row
            .get(&(Ns::Style, "use-optimal-row-height".to_owned()))
            .is_some_and(|o| o == "false");
        let hidden = xml
            .attr(row, Ns::Table, "visibility")
            .is_some_and(|v| v != "visible");
        let row_default = xml
            .attr(row, Ns::Table, "default-cell-style-name")
            .map(|s| s.into_owned());
        // The row's cells once; repeated rows repeat them.
        let mut cells_xml = Vec::new();
        let mut c = 0u32;
        for cell in xml.children(row) {
            if !matches!(xml.local(cell), "table-cell" | "covered-table-cell") {
                continue;
            }
            let cell_repeat = repeat(xml, cell, "number-columns-repeated");
            if c > last_col {
                break;
            }
            let covered = xml.local(cell) == "covered-table-cell";
            let inherited = row_default.clone().or_else(|| column_style(c));
            let content = cell_content(xml, cell, inherited.as_deref());
            let span_c = xml
                .attr(cell, Ns::Table, "number-columns-spanned")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            let span_r = xml
                .attr(cell, Ns::Table, "number-rows-spanned")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1);
            for k in 0..cell_repeat.min(last_col.saturating_sub(c) + 1) {
                let col = c + k;
                if !covered && (span_c > 1 || span_r > 1) {
                    merges.push((col, span_c, span_r));
                }
                let style = content
                    .style
                    .as_deref()
                    .map(|s| formats.xf(styles, s))
                    .unwrap_or(0);
                if content.value.is_none() && content.formula.is_none() && style == 0 {
                    continue;
                }
                let mut attrs = String::new();
                if style != 0 {
                    attrs.push_str(&format!(" s=\"{style}\""));
                }
                let inner = match &content.value {
                    Some((Some("inlineStr"), text)) => {
                        attrs.push_str(" t=\"inlineStr\"");
                        format!("<is><t xml:space=\"preserve\">{}</t></is>", escape(text))
                    }
                    Some((kind, text)) => {
                        if let Some(kind) = kind {
                            attrs.push_str(&format!(" t=\"{kind}\""));
                        }
                        let formula = content
                            .formula
                            .as_ref()
                            .map(|f| format!("<f>{}</f>", escape(f)))
                            .unwrap_or_default();
                        format!("{formula}<v>{}</v>", escape(text))
                    }
                    None => content
                        .formula
                        .as_ref()
                        .map(|f| format!("<f>{}</f>", escape(f)))
                        .unwrap_or_default(),
                };
                cells_xml.push((col, attrs, inner));
            }
            // Pictures anchored in the cell.
            for frame in xml.children(cell).filter(|&f| xml.ns(f) == Ns::Draw) {
                picture_anchor(
                    package,
                    xml,
                    frame,
                    Some((c, r)),
                    &mut anchors,
                    &mut media,
                    warnings,
                );
            }
            c = c.saturating_add(cell_repeat);
        }
        for k in 0..row_repeat {
            let index = r + k;
            if index > last_row {
                break;
            }
            let mut attrs = String::new();
            if let Some(height) = height {
                attrs.push_str(&format!(" ht=\"{height}\""));
                if custom {
                    attrs.push_str(" customHeight=\"1\"");
                }
            }
            if hidden {
                attrs.push_str(" hidden=\"1\"");
            }
            if cells_xml.is_empty() && attrs.is_empty() {
                continue;
            }
            data.push_str(&format!("<row r=\"{}\"{attrs}>", index + 1));
            for (col, cell_attrs, inner) in &cells_xml {
                data.push_str(&format!(
                    "<c r=\"{}{}\"{cell_attrs}>{inner}</c>",
                    column_name(*col),
                    index + 1
                ));
            }
            data.push_str("</row>");
        }
        // Merges start in the row's first repetition.
        for (col, span_c, span_r) in merges.drain(..) {
            let last_c = (col + span_c - 1).min(MAX_COLUMNS - 1);
            let last_r = (r + span_r - 1).min(MAX_ROWS - 1);
            merge_xml.push_str(&format!(
                "<mergeCell ref=\"{}{}:{}{}\"/>",
                column_name(col),
                r + 1,
                column_name(last_c),
                last_r + 1
            ));
        }
        r = r.saturating_add(row_repeat);
    }
    // Shapes and pictures anchored to the sheet.
    if let Some(shapes) = xml.child(table, Ns::Table, "shapes") {
        for frame in xml.children(shapes) {
            picture_anchor(
                package,
                xml,
                frame,
                None,
                &mut anchors,
                &mut media,
                warnings,
            );
        }
    }
    // Page setup from the table's master page.
    let master = xml
        .attr(table, Ns::Table, "style-name")
        .and_then(|s| styles.resolved("table", &s).master_page);
    let layout = styles.layout(master.as_deref());
    let get = |name: &str| layout.props.get(&(Ns::Style, name.to_owned())).cloned();
    let print = get("print").unwrap_or_default();
    let mut setup = String::new();
    if let Some(scale) = get("scale-to").and_then(|s| s.trim_end_matches('%').parse::<f32>().ok()) {
        setup.push_str(&format!(" scale=\"{}\"", scale.round() as i64));
    }
    let fit_pages = get("scale-to-pages").and_then(|s| s.parse::<u32>().ok());
    let fit_x = get("scale-to-X").and_then(|s| s.parse::<u32>().ok());
    let fit_y = get("scale-to-Y").and_then(|s| s.parse::<u32>().ok());
    let fit = fit_pages.is_some() || fit_x.is_some() || fit_y.is_some();
    if fit {
        setup.push_str(&format!(
            " fitToWidth=\"{}\" fitToHeight=\"{}\"",
            fit_x.or(fit_pages).unwrap_or(0),
            fit_y.or(fit_pages).unwrap_or(0)
        ));
    }
    if layout.landscape {
        setup.push_str(" orientation=\"landscape\"");
    }
    let paper = match (
        layout.width.min(layout.height).round() as i64,
        layout.width.max(layout.height).round() as i64,
    ) {
        (612, 792) => Some(1),
        (612, 1008) => Some(5),
        (595, 842) => Some(9),
        (842, 1191) => Some(8),
        (420, 595) => Some(11),
        _ => None,
    };
    if let Some(paper) = paper {
        setup.push_str(&format!(" paperSize=\"{paper}\""));
    }
    if get("print-page-order").is_some_and(|o| o == "ltr") {
        setup.push_str(" pageOrder=\"overThenDown\"");
    }
    let [top, right, bottom, left] = layout.margins;
    let inch = |pt: f32| pt / 72.0;
    let header_height = layout.header.unwrap_or(0.0);
    let footer_height = layout.footer.unwrap_or(0.0);
    let mut sheet = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">",
    );
    if fit {
        sheet.push_str("<sheetPr><pageSetUpPr fitToPage=\"1\"/></sheetPr>");
    }
    if any {
        sheet.push_str(&format!(
            "<dimension ref=\"A1:{}{}\"/>",
            column_name(last_col),
            last_row + 1
        ));
    }
    sheet.push_str("<sheetFormatPr defaultRowHeight=\"12.8\"/>");
    if !cols.is_empty() {
        sheet.push_str(&format!("<cols>{cols}</cols>"));
    }
    sheet.push_str(&format!("<sheetData>{data}</sheetData>"));
    if !merge_xml.is_empty() {
        sheet.push_str(&format!("<mergeCells>{merge_xml}</mergeCells>"));
    }
    let grid = print.contains("grid");
    let headings = print.contains("headers");
    if grid || headings {
        sheet.push_str(&format!(
            "<printOptions{}{}/>",
            if grid { " gridLines=\"1\"" } else { "" },
            if headings { " headings=\"1\"" } else { "" }
        ));
    }
    sheet.push_str(&format!(
        "<pageMargins left=\"{}\" right=\"{}\" top=\"{}\" bottom=\"{}\" header=\"{}\" footer=\"{}\"/>",
        inch(left),
        inch(right),
        inch(top + header_height),
        inch(bottom + footer_height),
        inch(top),
        inch(bottom)
    ));
    if !setup.is_empty() {
        sheet.push_str(&format!("<pageSetup{setup}/>"));
    }
    if let Some(header_footer) = header_footer(package, master.as_deref()) {
        sheet.push_str(&header_footer);
    }
    let drawing = if anchors.is_empty() {
        None
    } else {
        sheet.push_str("<drawing r:id=\"rIdDrawing\"/>");
        Some((
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">{anchors}</xdr:wsDr>"
            ),
            media,
        ))
    };
    sheet.push_str("</worksheet>");
    let print_area = xml
        .attr(table, Ns::Table, "print-ranges")
        .and_then(|ranges| {
            let converted: Vec<String> = ranges
                .split_whitespace()
                .map(|range| {
                    let excel = excel_reference(range);
                    if excel.contains('!') {
                        excel
                    } else {
                        format!("{}!{excel}", quote(sheet_name))
                    }
                })
                .collect();
            (!converted.is_empty()).then(|| converted.join(","))
        });
    Ok((sheet, print_area, drawing))
}

fn quote(name: &str) -> String {
    if name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        name.to_owned()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

/// A picture frame as a drawing anchor: from its cell (column, row) when it has one, its
/// position then counting from the cell; else from the sheet's corner.
fn picture_anchor(
    package: &Package,
    xml: &Xml,
    frame: NodeId,
    cell: Option<(u32, u32)>,
    out: &mut String,
    media: &mut Vec<(String, Vec<u8>)>,
    warnings: &mut Warnings,
) {
    if xml.child(frame, Ns::Draw, "image").is_none() {
        if xml.child(frame, Ns::Draw, "object").is_some() {
            warnings.note("charts and embedded objects in spreadsheets are not drawn");
        } else if xml.ns(frame) == Ns::Draw {
            warnings.note("shapes in spreadsheets are not drawn");
        }
        return;
    }
    let Some((bytes, extension)) = super::frame_picture(package, xml, frame) else {
        if xml.child(frame, Ns::Draw, "object").is_some() {
            warnings.note("charts and embedded objects in spreadsheets are not drawn");
        } else {
            warnings.note("a picture the spreadsheet links to or cannot decode is not drawn");
        }
        return;
    };
    let [x, y, w, h] = super::draw::frame_box(xml, frame);
    media.push((extension.to_owned(), bytes));
    let id = media.len();
    let picture = format!(
        "<xdr:ext cx=\"{cx}\" cy=\"{cy}\"/><xdr:pic><xdr:nvPicPr><xdr:cNvPr id=\"{}\" name=\"Picture {id}\"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed=\"rIdP{id}\"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill><xdr:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic><xdr:clientData/>",
        id + 1,
        cx = emu(w),
        cy = emu(h),
    );
    match cell {
        Some((col, row)) => out.push_str(&format!(
            "<xdr:oneCellAnchor><xdr:from><xdr:col>{col}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{row}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:from>{picture}</xdr:oneCellAnchor>",
            emu(x),
            emu(y)
        )),
        None => out.push_str(&format!(
            "<xdr:absoluteAnchor><xdr:pos x=\"{}\" y=\"{}\"/>{picture}</xdr:absoluteAnchor>",
            emu(x),
            emu(y)
        )),
    }
}

/// Header and footer codes from a master page's regions and fields.
fn header_footer(package: &Package, master: Option<&str>) -> Option<String> {
    let xml = package.xml("styles.xml").ok()?;
    let masters = xml.child(xml.root(), Ns::Office, "master-styles")?;
    let page = xml
        .children(masters)
        .find(|&m| {
            master.is_some_and(|name| xml.attr(m, Ns::Style, "name").as_deref() == Some(name))
        })
        .or_else(|| xml.children(masters).next())?;
    let mut out = String::new();
    for (element, tag) in [("header", "oddHeader"), ("footer", "oddFooter")] {
        let Some(region) = xml.child(page, Ns::Style, element) else {
            continue;
        };
        if xml
            .attr(region, Ns::Style, "display")
            .is_some_and(|d| d == "false")
        {
            continue;
        }
        let mut code = String::new();
        let regions: Vec<(&str, NodeId)> = ["region-left", "region-center", "region-right"]
            .iter()
            .zip(["&L", "&C", "&R"])
            .filter_map(|(name, prefix)| xml.child(region, Ns::Style, name).map(|n| (prefix, n)))
            .collect();
        if regions.is_empty() {
            code.push_str("&C");
            code.push_str(&field_text(&xml, region));
        } else {
            for (prefix, node) in regions {
                code.push_str(prefix);
                code.push_str(&field_text(&xml, node));
            }
        }
        if code.trim_start_matches(['&', 'L', 'C', 'R']).is_empty() {
            continue;
        }
        out.push_str(&format!("<{tag}>{}</{tag}>", escape(&code)));
    }
    (!out.is_empty()).then(|| format!("<headerFooter>{out}</headerFooter>"))
}

/// Region text with its fields as header codes.
fn field_text(xml: &Xml, node: NodeId) -> String {
    let mut out = String::new();
    for child in xml.nodes(node) {
        if !xml.is_element(child) {
            if let Some(text) = xml.node_text(child) {
                out.push_str(&text.replace('&', "&&"));
            }
            continue;
        }
        match xml.local(child) {
            "page-number" => out.push_str("&P"),
            "page-count" => out.push_str("&N"),
            "sheet-name" => out.push_str("&A"),
            "file-name" | "title" => out.push_str("&F"),
            "date" => out.push_str("&D"),
            "time" => out.push_str("&T"),
            "p" => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&field_text(xml, child));
            }
            _ => out.push_str(&field_text(xml, child)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_formulas_read_in_excel_syntax() {
        assert_eq!(
            excel_formula("of:=SUM([.A1:.B3])").as_deref(),
            Some("SUM(A1:B3)")
        );
        assert_eq!(
            excel_formula("of:=IF([.A1]>0;\"a;b\";[$Sheet2.B$2])").as_deref(),
            Some("IF(A1>0,\"a;b\",Sheet2!B$2)")
        );
        assert_eq!(
            excel_formula("of:=['My Sheet'.A1:.A4]*2").as_deref(),
            Some("'My Sheet'!A1:A4*2")
        );
    }

    #[test]
    fn dates_and_times_become_serials() {
        assert_eq!(date_serial("2023-03-15"), Some(45000.0));
        assert_eq!(date_serial("2023-03-15T18:00:00"), Some(45000.75));
        assert_eq!(time_fraction("PT12H00M00S"), Some(0.5));
    }
}
