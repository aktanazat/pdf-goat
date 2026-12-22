//! Office documents through the public commands: `office export`, `office read`,
//! `office edit`, `office create`, and `convert from-office`, on packages generated here.
//! Each run gets its own `PDF_GOAT_HOME`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

fn home() -> TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("temp home")
}

/// Runs `pdf-goat --agent args...` in `home` and returns the exit code and the JSON.
fn run(home: &Path, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_pdf-goat"))
        .arg("--agent")
        .args(args)
        .current_dir(home)
        .env("PDF_GOAT_HOME", home)
        .output()
        .expect("run pdf-goat");
    let body = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "{args:?} printed no JSON: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code().expect("exit code"), body)
}

fn path(p: &Path) -> &str {
    p.to_str().expect("UTF-8 path")
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A zip archive of `members`, each stored uncompressed.
fn package(members: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, content) in members {
        let offset = out.len() as u32;
        let crc = crc32(content.as_bytes());
        let size = content.len() as u32;
        let header = |signature: &[u8], central: bool| {
            let mut h = signature.to_vec();
            if central {
                h.extend_from_slice(&20u16.to_le_bytes());
            }
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x21, 0]);
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&size.to_le_bytes());
            h.extend_from_slice(&size.to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h
        };
        out.extend(header(b"PK\x03\x04", false));
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(content.as_bytes());
        central.extend(header(b"PK\x01\x02", true));
        central.extend_from_slice(&[0; 10]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let directory = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    let count = (members.len() as u16).to_le_bytes();
    out.extend_from_slice(&count);
    out.extend_from_slice(&count);
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&directory.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

const HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";
const W: &str = "xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn types(overrides: &[(&str, &str)]) -> String {
    let mut out = format!(
        "{HEAD}<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/><Default Extension=\"xml\" ContentType=\"application/xml\"/>"
    );
    for (part, kind) in overrides {
        out.push_str(&format!(
            "<Override PartName=\"/{part}\" ContentType=\"application/vnd.openxmlformats-officedocument.{kind}\"/>"
        ));
    }
    out + "</Types>"
}

fn rels(list: &[(&str, &str, &str)]) -> String {
    let mut out = format!(
        "{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">"
    );
    for (id, kind, target) in list {
        let mode = if target.starts_with("https:") {
            " TargetMode=\"External\""
        } else {
            ""
        };
        out.push_str(&format!(
            "<Relationship Id=\"{id}\" Type=\"{REL}/{kind}\" Target=\"{target}\"{mode}/>"
        ));
    }
    out + "</Relationships>"
}

const STYLES: &str = "<w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/><w:rPr><w:rFonts w:ascii=\"Calibri\" w:hAnsi=\"Calibri\"/><w:sz w:val=\"22\"/></w:rPr></w:style><w:style w:type=\"paragraph\" w:styleId=\"Heading1\"><w:name w:val=\"heading 1\"/><w:basedOn w:val=\"Normal\"/><w:rPr><w:b/><w:sz w:val=\"32\"/></w:rPr></w:style><w:style w:type=\"paragraph\" w:styleId=\"Loop1\"><w:name w:val=\"Loop one\"/><w:basedOn w:val=\"Loop2\"/></w:style><w:style w:type=\"paragraph\" w:styleId=\"Loop2\"><w:name w:val=\"Loop two\"/><w:basedOn w:val=\"Loop1\"/></w:style>";

/// A Word document with a heading, a sentence split across runs, tracked changes, a
/// footnote, a table, a link, a page break, a running header, and two styles based on
/// each other.
fn word(dir: &Path, body_extra: &str) -> PathBuf {
    let document = format!(
        "{HEAD}<w:document {W}><w:body>\
<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:r><w:t>Report title</w:t></w:r></w:p>\
<w:p><w:r><w:t>Hel</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t xml:space=\"preserve\">lo wor</w:t></w:r><w:r><w:t>ld again</w:t></w:r></w:p>\
<w:p><w:pPr><w:pStyle w:val=\"Loop1\"/></w:pPr><w:ins w:id=\"1\" w:author=\"A\"><w:r><w:t>kept insertion</w:t></w:r></w:ins><w:del w:id=\"2\" w:author=\"A\"><w:r><w:delText>removed deletion</w:delText></w:r></w:del></w:p>\
<w:p><w:r><w:t>Noted</w:t></w:r><w:r><w:footnoteReference w:id=\"1\"/></w:r></w:p>\
<w:tbl><w:tblPr><w:tblBorders><w:top w:val=\"single\" w:sz=\"4\"/><w:bottom w:val=\"single\" w:sz=\"4\"/><w:insideH w:val=\"single\" w:sz=\"4\"/></w:tblBorders></w:tblPr><w:tblGrid><w:gridCol w:w=\"3000\"/><w:gridCol w:w=\"3000\"/></w:tblGrid>\
<w:tr><w:tc><w:p><w:r><w:t>Cell A1</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cell B1</w:t></w:r></w:p></w:tc></w:tr>\
<w:tr><w:tc><w:p><w:r><w:t>Cell A2</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Cell B2</w:t></w:r></w:p></w:tc></w:tr></w:tbl>\
<w:p><w:hyperlink r:id=\"rId9\"><w:r><w:t>a link</w:t></w:r></w:hyperlink></w:p>\
{body_extra}\
<w:p><w:r><w:br w:type=\"page\"/></w:r><w:r><w:t>Second page text</w:t></w:r></w:p>\
<w:sectPr><w:headerReference w:type=\"default\" r:id=\"rId3\"/><w:pgSz w:w=\"12240\" w:h=\"15840\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"1440\" w:left=\"1440\" w:header=\"720\" w:footer=\"720\"/></w:sectPr>\
</w:body></w:document>"
    );
    let bytes = package(&[
        (
            "[Content_Types].xml",
            &types(&[
                ("word/document.xml", "wordprocessingml.document.main+xml"),
                ("word/styles.xml", "wordprocessingml.styles+xml"),
                ("word/header1.xml", "wordprocessingml.header+xml"),
                ("word/footnotes.xml", "wordprocessingml.footnotes+xml"),
            ]),
        ),
        (
            "_rels/.rels",
            &rels(&[("rId1", "officeDocument", "word/document.xml")]),
        ),
        (
            "word/_rels/document.xml.rels",
            &rels(&[
                ("rId1", "styles", "styles.xml"),
                ("rId2", "footnotes", "footnotes.xml"),
                ("rId3", "header", "header1.xml"),
                ("rId9", "hyperlink", "https://example.com/"),
            ]),
        ),
        ("word/document.xml", &document),
        (
            "word/styles.xml",
            &format!("{HEAD}<w:styles {W}>{STYLES}</w:styles>"),
        ),
        (
            "word/header1.xml",
            &format!("{HEAD}<w:hdr {W}><w:p><w:r><w:t>Running header</w:t></w:r></w:p></w:hdr>"),
        ),
        (
            "word/footnotes.xml",
            &format!(
                "{HEAD}<w:footnotes {W}><w:footnote w:type=\"separator\" w:id=\"-1\"><w:p><w:r><w:separator/></w:r></w:p></w:footnote><w:footnote w:type=\"continuationSeparator\" w:id=\"0\"><w:p><w:r><w:continuationSeparator/></w:r></w:p></w:footnote><w:footnote w:id=\"1\"><w:p><w:r><w:footnoteRef/></w:r><w:r><w:t xml:space=\"preserve\"> A footnote text</w:t></w:r></w:p></w:footnote></w:footnotes>"
            ),
        ),
    ]);
    let file = dir.join("report.docx");
    std::fs::write(&file, bytes).expect("docx");
    file
}

const X: &str = "xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";

/// A workbook of two sheets: formatted numbers, a merged banner, a formula; the second
/// sheet prints only its print area.
fn workbook(dir: &Path) -> PathBuf {
    let styles = format!(
        "{HEAD}<styleSheet {X}><numFmts count=\"2\"><numFmt numFmtId=\"164\" formatCode=\"&quot;$&quot;#,##0.00\"/><numFmt numFmtId=\"165\" formatCode=\"yyyy-mm-dd\"/></numFmts><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"4\"><xf numFmtId=\"0\"/><xf numFmtId=\"164\" applyNumberFormat=\"1\"/><xf numFmtId=\"9\" applyNumberFormat=\"1\"/><xf numFmtId=\"165\" applyNumberFormat=\"1\"/></cellXfs></styleSheet>"
    );
    let first = format!(
        "{HEAD}<worksheet {X}><cols><col min=\"4\" max=\"4\" width=\"14\" customWidth=\"1\"/></cols><sheetData>\
<row r=\"1\"><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"B1\" s=\"1\"><v>1234.5</v></c><c r=\"C1\" s=\"2\"><v>0.45</v></c><c r=\"D1\" s=\"3\"><v>45000</v></c></row>\
<row r=\"2\"><c r=\"A2\"><v>2</v></c><c r=\"B2\"><f>A2*3</f><v>6</v></c></row>\
<row r=\"3\"><c r=\"A3\" t=\"s\"><v>1</v></c></row>\
</sheetData><mergeCells count=\"1\"><mergeCell ref=\"A3:D3\"/></mergeCells></worksheet>"
    );
    let second = format!(
        "{HEAD}<worksheet {X}><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>inside</t></is></c></row><row r=\"5\"><c r=\"C5\" t=\"inlineStr\"><is><t>outside</t></is></c></row></sheetData></worksheet>"
    );
    let bytes = package(&[
        (
            "[Content_Types].xml",
            &types(&[
                ("xl/workbook.xml", "spreadsheetml.sheet.main+xml"),
                ("xl/worksheets/sheet1.xml", "spreadsheetml.worksheet+xml"),
                ("xl/worksheets/sheet2.xml", "spreadsheetml.worksheet+xml"),
                ("xl/styles.xml", "spreadsheetml.styles+xml"),
                ("xl/sharedStrings.xml", "spreadsheetml.sharedStrings+xml"),
            ]),
        ),
        (
            "_rels/.rels",
            &rels(&[("rId1", "officeDocument", "xl/workbook.xml")]),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            &rels(&[
                ("rId1", "worksheet", "worksheets/sheet1.xml"),
                ("rId2", "worksheet", "worksheets/sheet2.xml"),
                ("rId3", "styles", "styles.xml"),
                ("rId4", "sharedStrings", "sharedStrings.xml"),
            ]),
        ),
        (
            "xl/workbook.xml",
            &format!(
                "{HEAD}<workbook {X}><sheets><sheet name=\"Totals\" sheetId=\"1\" r:id=\"rId1\"/><sheet name=\"Second\" sheetId=\"2\" r:id=\"rId2\"/></sheets><definedNames><definedName name=\"_xlnm.Print_Area\" localSheetId=\"1\">Second!$A$1:$B$2</definedName></definedNames></workbook>"
            ),
        ),
        ("xl/worksheets/sheet1.xml", &first),
        ("xl/worksheets/sheet2.xml", &second),
        ("xl/styles.xml", &styles),
        (
            "xl/sharedStrings.xml",
            &format!(
                "{HEAD}<sst {X} count=\"2\" uniqueCount=\"2\"><si><t>Name</t></si><si><t>Merged banner</t></si></sst>"
            ),
        ),
    ]);
    let file = dir.join("totals.xlsx");
    std::fs::write(&file, bytes).expect("xlsx");
    file
}

/// The text of each page of a PDF.
fn page_texts(home: &Path, pdf: &Path) -> Vec<String> {
    let (code, body) = run(home, &["text", path(pdf)]);
    assert_eq!(code, 0, "{body}");
    body["pages"]
        .as_array()
        .expect("pages")
        .iter()
        .map(|page| page["text"].as_str().expect("text").to_owned())
        .collect()
}

#[test]
fn word_export_draws_text_tables_notes_headers_and_accepted_changes() {
    let home = home();
    let source = word(home.path(), "");
    let out = home.path().join("report.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&source), "-o", path(&out)],
    );
    assert_eq!(code, 0, "{body}");
    assert_eq!(
        (&body["format"], &body["pages"]),
        (&json!("docx"), &json!(2))
    );
    let pages = page_texts(home.path(), &out);
    assert_eq!(pages.len(), 2);
    for expected in [
        "Report title",
        "Hello world again",
        "kept insertion",
        "Cell B2",
        "a link",
        "A footnote text",
        "Running header",
    ] {
        assert!(
            pages[0].contains(expected),
            "{expected:?} in {:?}",
            pages[0]
        );
    }
    assert!(!pages[0].contains("removed deletion"), "{:?}", pages[0]);
    assert!(pages[1].contains("Second page text"), "{:?}", pages[1]);
    assert!(pages[1].contains("Running header"), "{:?}", pages[1]);
}

#[test]
fn convert_from_office_writes_beside_the_input_by_default() {
    let home = home();
    let source = word(home.path(), "");
    let (code, body) = run(home.path(), &["convert", "from-office", path(&source)]);
    assert_eq!(code, 0, "{body}");
    let expected = home.path().join("report.pdf");
    assert_eq!(body["outputs"], json!([path(&expected)]));
    assert!(expected.is_file());
}

#[test]
fn workbook_export_shows_formatted_values_merges_and_print_areas() {
    let home = home();
    let source = workbook(home.path());
    let out = home.path().join("totals.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&source), "-o", path(&out)],
    );
    assert_eq!(code, 0, "{body}");
    let pages = page_texts(home.path(), &out);
    assert_eq!(pages.len(), 2, "{pages:?}");
    for expected in ["$1,234.50", "45%", "2023-03-15", "Merged banner", "6"] {
        assert!(
            pages[0].contains(expected),
            "{expected:?} in {:?}",
            pages[0]
        );
    }
    assert!(pages[1].contains("inside"), "{:?}", pages[1]);
    assert!(!pages[1].contains("outside"), "{:?}", pages[1]);
}

/// Runs `office create` with `ops` and returns the new file.
fn create(home: &Path, kind: &str, ops: &Value) -> PathBuf {
    let out = home.join(format!("created.{kind}"));
    let ops = ops.to_string();
    let (code, body) = run(
        home,
        &[
            "office",
            "create",
            "--kind",
            kind,
            "--ops",
            &ops,
            "-o",
            path(&out),
        ],
    );
    assert_eq!(code, 0, "{body}");
    out
}

#[test]
fn a_deck_created_from_operations_exports_a_page_per_slide() {
    let home = home();
    let deck = create(
        home.path(),
        "pptx",
        &json!([
            {"op": "add_slide", "layout": "Title Slide", "title": "Opening", "subtitle": "A subtitle"},
            {"op": "add_slide", "title": "Points", "body": ["First point", "Second point"]},
            {"op": "add_slide", "layout": "Blank"},
            {"op": "add_text_box", "slide": 3, "text": "Boxed words", "size": 20},
            {"op": "add_table", "slide": 3, "rows": [["Head", "Count"], ["Row", 2]], "y": 300}
        ]),
    );
    let out = home.path().join("deck.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&deck), "-o", path(&out)],
    );
    assert_eq!(code, 0, "{body}");
    let pages = page_texts(home.path(), &out);
    assert_eq!(pages.len(), 3);
    assert!(pages[0].contains("Opening") && pages[0].contains("A subtitle"));
    assert!(pages[1].contains("First point") && pages[1].contains("Second point"));
    for expected in ["Boxed words", "Head", "Count", "Row"] {
        assert!(
            pages[2].contains(expected),
            "{expected:?} in {:?}",
            pages[2]
        );
    }
}

#[test]
fn read_selects_one_part_by_its_address() {
    let home = home();
    let source = word(home.path(), "");
    let (code, body) = run(
        home.path(),
        &["office", "read", path(&source), "--select", "body/1"],
    );
    assert_eq!(code, 0, "{body}");
    let block = &body["document"]["body"][0];
    assert_eq!(block["at"], "body/1");
    assert_eq!(block["text"], "Hello world again");
    let (code, body) = run(
        home.path(),
        &["office", "read", path(&source), "--select", "body/4/r1/c1"],
    );
    assert_eq!(code, 0, "{body}");
    assert!(body.to_string().contains("Cell B2"), "{body}");

    let book = workbook(home.path());
    let (code, body) = run(
        home.path(),
        &["office", "read", path(&book), "--select", "Totals!B1:B2"],
    );
    assert_eq!(code, 0, "{body}");
    let cells = body["document"]["sheets"][0]["cells"]
        .as_array()
        .expect("cells");
    let refs: Vec<&str> = cells
        .iter()
        .map(|c| c["ref"].as_str().expect("ref"))
        .collect();
    assert_eq!(refs, ["B1", "B2"]);
    assert_eq!(cells[0]["text"], "$1,234.50");
    assert_eq!(cells[1]["formula"], "=A2*3");

    let (code, body) = run(
        home.path(),
        &["office", "read", path(&source), "--select", "body/99"],
    );
    assert_eq!((code, &body["ok"]), (1, &json!(false)), "{body}");
}

#[test]
fn a_word_edit_replaces_text_across_runs_and_copies_untouched_parts() {
    let home = home();
    let source = word(home.path(), "");
    let original = std::fs::read(&source).expect("source");
    let out = home.path().join("edited.docx");
    let ops = json!([
        {"op": "replace_text", "find": "Hello world", "replace": "Goodbye world"},
        {"op": "insert_paragraph", "at": "body/0", "text": "Added after the title", "bold": true},
        {"op": "set_cell", "at": "body/5", "row": 1, "column": 0, "text": "Changed cell"},
        {"op": "set_header", "text": "New header"}
    ])
    .to_string();
    let (code, body) = run(
        home.path(),
        &[
            "office",
            "edit",
            path(&source),
            "--ops",
            &ops,
            "-o",
            path(&out),
        ],
    );
    assert_eq!(code, 0, "{body}");
    let (_, read) = run(home.path(), &["office", "read", path(&out)]);
    let texts: Vec<&str> = read["document"]["body"]
        .as_array()
        .expect("body")
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect();
    assert_eq!(texts[1], "Added after the title");
    assert_eq!(texts[2], "Goodbye world again");
    assert!(read.to_string().contains("Changed cell"));
    // The styles and footnotes were not touched: their stored bytes are copied whole.
    let edited = std::fs::read(&out).expect("edited");
    for part in ["<w:styles ", "<w:footnotes "] {
        let start = find(&original, part.as_bytes()).expect("part in source");
        let end = start + find(&original[start..], b"</w:").expect("end") + 40;
        assert!(
            find(&edited, &original[start..end]).is_some(),
            "{part} was rewritten"
        );
    }
    let pdf = home.path().join("edited.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&out), "-o", path(&pdf)],
    );
    assert_eq!(code, 0, "{body}");
    let pages = page_texts(home.path(), &pdf);
    assert!(pages[0].contains("New header") && !pages[0].contains("Running header"));
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn a_failed_operation_writes_nothing() {
    let home = home();
    let source = word(home.path(), "");
    let out = home.path().join("never.docx");
    let ops = json!([
        {"op": "replace_text", "find": "Report", "replace": "Paper"},
        {"op": "delete", "at": "body/42"}
    ])
    .to_string();
    let (code, body) = run(
        home.path(),
        &[
            "office",
            "edit",
            path(&source),
            "--ops",
            &ops,
            "-o",
            path(&out),
        ],
    );
    assert_eq!((code, &body["ok"]), (1, &json!(false)), "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error")
            .contains("operation 2"),
        "{body}"
    );
    assert!(!out.exists());
    for bad in [
        "not json",
        "[{\"op\": \"explode\"}]",
        "[{\"op\": \"replace_text\", \"find\": \"x\", \"replace\": \"y\", \"colour\": 1}]",
    ] {
        let (code, body) = run(
            home.path(),
            &[
                "office",
                "edit",
                path(&source),
                "--ops",
                bad,
                "-o",
                path(&out),
            ],
        );
        assert_eq!((code, &body["ok"]), (1, &json!(false)), "{bad}: {body}");
        assert!(!out.exists(), "{bad}");
    }
}

#[test]
fn formulas_recalculate_their_dependents_and_flag_what_they_cannot() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "set_range", "values": [[2, "=A1*3", "=B1+1", "=A1+NOW()"]]},
            {"op": "add_sheet", "name": "Other"},
            {"op": "set", "sheet": "Other", "cell": "A1", "formula": "Sheet1!C1*10"}
        ]),
    );
    let out = home.path().join("recalculated.xlsx");
    let ops = json!([{"op": "set", "cell": "A1", "value": 5}]).to_string();
    let (code, body) = run(
        home.path(),
        &[
            "office",
            "edit",
            path(&book),
            "--ops",
            &ops,
            "-o",
            path(&out),
        ],
    );
    assert_eq!(code, 0, "{body}");
    assert!(body["warnings"].to_string().contains("Sheet1!D1"), "{body}");
    let (_, read) = run(home.path(), &["office", "read", path(&out)]);
    let value = |sheet: usize, cell: &str| {
        read["document"]["sheets"][sheet]["cells"]
            .as_array()
            .expect("cells")
            .iter()
            .find(|c| c["ref"] == cell)
            .map(|c| c["value"].clone())
            .expect("cell")
    };
    assert_eq!(value(0, "B1"), json!(15.0));
    assert_eq!(value(0, "C1"), json!(16.0));
    assert_eq!(value(1, "A1"), json!(160.0));
    assert_eq!(
        value(0, "D1"),
        Value::Null,
        "an unevaluable formula keeps no stale value"
    );
    assert_eq!(read["document"]["recalculates_on_open"], true);
}

#[test]
fn inserting_and_deleting_rows_moves_cells_merges_and_references() {
    let home = home();
    let book = workbook(home.path());
    let out = home.path().join("moved.xlsx");
    let ops = json!([
        {"op": "insert_rows", "sheet": "Totals", "at": 2, "count": 2},
        {"op": "delete_columns", "sheet": "Totals", "at": "C"}
    ])
    .to_string();
    let (code, body) = run(
        home.path(),
        &[
            "office",
            "edit",
            path(&book),
            "--ops",
            &ops,
            "-o",
            path(&out),
        ],
    );
    assert_eq!(code, 0, "{body}");
    let (_, read) = run(
        home.path(),
        &["office", "read", path(&out), "--select", "Totals"],
    );
    let sheet = &read["document"]["sheets"][0];
    let cell = |at: &str| {
        sheet["cells"]
            .as_array()
            .expect("cells")
            .iter()
            .find(|c| c["ref"] == at)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(cell("B4")["formula"], "=A4*3");
    assert_eq!(cell("B4")["value"], json!(6.0));
    assert_eq!(cell("C1")["text"], "2023-03-15", "D1 moved left into C1");
    assert_eq!(sheet["merged"], json!(["A5:C5"]));
}

#[test]
fn slides_are_added_duplicated_moved_and_deleted() {
    let home = home();
    let deck = create(
        home.path(),
        "pptx",
        &json!([
            {"op": "add_slide", "title": "One"},
            {"op": "add_slide", "title": "Two"},
            {"op": "add_slide", "title": "Three"},
            {"op": "duplicate_slide", "slide": 1},
            {"op": "set_text", "slide": 2, "shape": "title", "text": "One copy"},
            {"op": "move_slide", "slide": 4, "to": 1},
            {"op": "delete_slide", "slide": 3},
            {"op": "set_notes", "slide": 1, "text": "Speaker words"},
            {"op": "replace_text", "find": "Two", "replace": "Deux"}
        ]),
    );
    let (code, read) = run(home.path(), &["office", "read", path(&deck)]);
    assert_eq!(code, 0, "{read}");
    let titles: Vec<String> = read["document"]["slides"]
        .as_array()
        .expect("slides")
        .iter()
        .map(|slide| slide["shapes"][0]["text"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(titles, ["Three", "One", "Deux"]);
    assert_eq!(read["document"]["slides"][0]["notes"], "Speaker words");
}

const ODF: &str = "xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" office:version=\"1.3\"";

/// An OpenDocument package of `kind` (`text`, `spreadsheet`, `presentation`) whose body
/// is `body`.
fn open_document(dir: &Path, name: &str, kind: &str, body: &str) -> PathBuf {
    let mime = format!("application/vnd.oasis.opendocument.{kind}");
    let manifest = format!(
        "{HEAD}<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.3\"><manifest:file-entry manifest:full-path=\"/\" manifest:media-type=\"{mime}\"/><manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/><manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/></manifest:manifest>"
    );
    let content = format!(
        "{HEAD}<office:document-content {ODF}><office:automatic-styles><style:style style:name=\"T1\" style:family=\"text\"><style:text-properties fo:font-weight=\"bold\"/></style:style></office:automatic-styles><office:body><office:{kind}>{body}</office:{kind}></office:body></office:document-content>"
    );
    let styles = format!("{HEAD}<office:document-styles {ODF}/>");
    let bytes = package(&[
        ("mimetype", &mime),
        ("META-INF/manifest.xml", &manifest),
        ("content.xml", &content),
        ("styles.xml", &styles),
    ]);
    let file = dir.join(name);
    std::fs::write(&file, bytes).expect("open document");
    file
}

/// Exports `source` and returns the result and each page's text.
fn export(home: &Path, source: &Path) -> (Value, Vec<String>) {
    let out = source.with_extension("pdf");
    let (code, body) = run(home, &["office", "export", path(source), "-o", path(&out)]);
    assert_eq!(code, 0, "{body}");
    let pages = page_texts(home, &out);
    (body, pages)
}

#[test]
fn open_document_and_rich_text_files_export_like_office_files() {
    let home = home();
    let text = open_document(
        home.path(),
        "letter.odt",
        "text",
        "<text:h text:outline-level=\"1\">Open title</text:h>\
<text:p>Plain <text:span text:style-name=\"T1\">bold</text:span> words<text:note text:note-class=\"footnote\"><text:note-citation>1</text:note-citation><text:note-body><text:p>A note body</text:p></text:note-body></text:note></text:p>\
<text:list><text:list-item><text:p>Listed item</text:p></text:list-item></text:list>\
<table:table table:name=\"Grid\"><table:table-column table:number-columns-repeated=\"2\"/><table:table-row><table:table-cell office:value-type=\"string\"><text:p>Cell one</text:p></table:table-cell><table:table-cell office:value-type=\"string\"><text:p>Cell two</text:p></table:table-cell></table:table-row></table:table>",
    );
    let (body, pages) = export(home.path(), &text);
    assert_eq!(
        (&body["format"], &body["pages"]),
        (&json!("odt"), &json!(1)),
        "{body}"
    );
    for expected in [
        "Open title",
        "Plain bold words",
        "A note body",
        "Listed item",
        "Cell one",
        "Cell two",
    ] {
        assert!(
            pages[0].contains(expected),
            "{expected:?} in {:?}",
            pages[0]
        );
    }

    let sheet = open_document(
        home.path(),
        "numbers.ods",
        "spreadsheet",
        "<table:table table:name=\"Numbers\"><table:table-row><table:table-cell office:value-type=\"string\"><text:p>Name</text:p></table:table-cell><table:table-cell office:value-type=\"float\" office:value=\"42\"><text:p>42</text:p></table:table-cell><table:table-cell table:formula=\"of:=[.B1]*2\" office:value-type=\"float\" office:value=\"84\"><text:p>84</text:p></table:table-cell></table:table-row></table:table>\
<table:table table:name=\"Second\"><table:table-row><table:table-cell office:value-type=\"string\"><text:p>Other sheet</text:p></table:table-cell></table:table-row></table:table>",
    );
    let (body, pages) = export(home.path(), &sheet);
    assert_eq!(
        (&body["format"], &body["pages"]),
        (&json!("ods"), &json!(2)),
        "{body}"
    );
    for expected in ["Name", "42", "84"] {
        assert!(
            pages[0].contains(expected),
            "{expected:?} in {:?}",
            pages[0]
        );
    }
    assert!(pages[1].contains("Other sheet"), "{:?}", pages[1]);

    let frame = |words: &str| {
        format!(
            "<draw:page draw:name=\"{words}\"><draw:frame svg:x=\"2cm\" svg:y=\"2cm\" svg:width=\"20cm\" svg:height=\"3cm\"><draw:text-box><text:p>{words}</text:p></draw:text-box></draw:frame></draw:page>"
        )
    };
    let deck = open_document(
        home.path(),
        "talk.odp",
        "presentation",
        &(frame("First slide words") + &frame("Second slide words")),
    );
    let (body, pages) = export(home.path(), &deck);
    assert_eq!(
        (&body["format"], &body["pages"]),
        (&json!("odp"), &json!(2)),
        "{body}"
    );
    assert!(pages[0].contains("First slide words"), "{:?}", pages[0]);
    assert!(pages[1].contains("Second slide words"), "{:?}", pages[1]);

    let rich = home.path().join("memo.rtf");
    std::fs::write(
        &rich,
        "{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0\\froman Times New Roman;}}{\\colortbl;\\red255\\green0\\blue0;}\\f0\\fs24 Rich \\b bold\\b0  and \\cf1 red\\cf0  text\\par\
\\trowd\\cellx3000\\cellx6000 Left cell\\cell Right cell\\cell\\row\\pard\\page Second page text\\par}",
    )
    .expect("rtf");
    let (body, pages) = export(home.path(), &rich);
    assert_eq!(
        (&body["format"], &body["pages"]),
        (&json!("rtf"), &json!(2)),
        "{body}"
    );
    for expected in ["Rich bold and red text", "Left cell", "Right cell"] {
        assert!(
            pages[0].contains(expected),
            "{expected:?} in {:?}",
            pages[0]
        );
    }
    assert!(pages[1].contains("Second page text"), "{:?}", pages[1]);

    // Edits change Office Open XML files only; the others are refused untouched.
    for source in [&text, &rich] {
        let out = home.path().join("edited.docx");
        let (code, body) = run(
            home.path(),
            &[
                "office",
                "edit",
                path(source),
                "--ops",
                "[]",
                "-o",
                path(&out),
            ],
        );
        assert_eq!((code, &body["ok"]), (1, &json!(false)), "{body}");
        assert!(!out.exists());
    }
}

#[test]
fn wrapped_cell_text_breaks_where_its_column_ends() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "set", "cell": "A1", "value": "Regional Deferred Revenue"},
            {"op": "format", "range": "A1", "wrap": true},
            {"op": "column_width", "columns": "A", "width": 16.33203125}
        ]),
    );
    let (_, pages) = export(home.path(), &book);
    // The space after a line's last word does not count against the column.
    let lines: Vec<&str> = pages[0].lines().map(str::trim_end).collect();
    assert!(
        lines.contains(&"Regional Deferred") && lines.contains(&"Revenue"),
        "{lines:?}"
    );
}

#[test]
fn text_running_past_a_page_of_columns_continues_on_the_next() {
    let home = home();
    let title =
        "Quarterly totals for every region and every product line across the whole of the year";
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "set", "cell": "A1", "value": title},
            {"op": "set", "cell": "B2", "value": "left data"},
            {"op": "set", "cell": "C2", "value": "right data"},
            {"op": "column_width", "columns": "A", "width": 10},
            {"op": "column_width", "columns": "B", "width": 50},
            {"op": "column_width", "columns": "C", "width": 60}
        ]),
    );
    let (_, pages) = export(home.path(), &book);
    assert_eq!(pages.len(), 2, "{pages:?}");
    // Each page shows the part of the title over its own columns.
    assert!(pages[0].contains("Quarterly totals"), "{:?}", pages[0]);
    assert!(!pages[0].contains("of the year"), "{:?}", pages[0]);
    assert!(pages[1].contains("right data"), "{:?}", pages[1]);
    assert!(pages[1].contains("of the year"), "{:?}", pages[1]);
}

/// A Word document of `count` one-line paragraphs on pages with a thin bottom margin,
/// with a footer when `footer` holds one.
fn lines_document(dir: &Path, name: &str, count: usize, footer: Option<&str>) -> PathBuf {
    let paragraphs: String = (1..=count)
        .map(|n| format!("<w:p><w:r><w:t>Line {n}</w:t></w:r></w:p>"))
        .collect();
    let reference = if footer.is_some() {
        "<w:footerReference w:type=\"default\" r:id=\"rId2\"/>"
    } else {
        ""
    };
    let document = format!(
        "{HEAD}<w:document {W}><w:body>{paragraphs}<w:sectPr>{reference}<w:pgSz w:w=\"12240\" w:h=\"15840\"/><w:pgMar w:top=\"1440\" w:right=\"1440\" w:bottom=\"280\" w:left=\"1440\" w:header=\"720\" w:footer=\"720\"/></w:sectPr></w:body></w:document>"
    );
    let footer_part = footer
        .map(|text| format!("{HEAD}<w:ftr {W}><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:ftr>"));
    let mut members = vec![
        (
            "[Content_Types].xml".to_owned(),
            types(&[
                ("word/document.xml", "wordprocessingml.document.main+xml"),
                ("word/styles.xml", "wordprocessingml.styles+xml"),
                ("word/footer1.xml", "wordprocessingml.footer+xml"),
            ]),
        ),
        (
            "_rels/.rels".to_owned(),
            rels(&[("rId1", "officeDocument", "word/document.xml")]),
        ),
        (
            "word/_rels/document.xml.rels".to_owned(),
            rels(&[
                ("rId1", "styles", "styles.xml"),
                ("rId2", "footer", "footer1.xml"),
            ]),
        ),
        ("word/document.xml".to_owned(), document),
        (
            "word/styles.xml".to_owned(),
            format!("{HEAD}<w:styles {W}>{STYLES}</w:styles>"),
        ),
    ];
    if let Some(part) = footer_part {
        members.push(("word/footer1.xml".to_owned(), part));
    }
    let borrowed: Vec<(&str, &str)> = members
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_str()))
        .collect();
    let file = dir.join(name);
    std::fs::write(&file, package(&borrowed)).expect("docx");
    file
}

#[test]
fn a_page_without_a_footer_keeps_its_bottom_margin_for_text() {
    let home = home();
    let lines_on_first_page = |name: &str, footer: Option<&str>| {
        let source = lines_document(home.path(), name, 120, footer);
        let (_, pages) = export(home.path(), &source);
        pages[0].matches("Line ").count()
    };
    let bare = lines_on_first_page("bare.docx", None);
    let footed = lines_on_first_page("footed.docx", Some("Page footer"));
    // The footer sits half an inch up, so its page holds fewer lines; without it text
    // runs down to the thin margin.
    assert!(
        bare > footed + 1,
        "without a footer {bare} lines, with one {footed}"
    );
}

/// Exports a Word document whose body is `body` and returns the PDF's path.
fn export_body(home: &Path, name: &str, body: &str) -> PathBuf {
    let source = home.join(name);
    let document = format!("{HEAD}<w:document {W}><w:body>{body}</w:body></w:document>");
    std::fs::write(&source, word_with(&document)).expect("docx");
    let out = source.with_extension("pdf");
    let (code, result) = run(home, &["office", "export", path(&source), "-o", path(&out)]);
    assert_eq!(code, 0, "{result}");
    out
}

#[test]
fn a_missing_latin_font_is_replaced_by_a_like_face_not_the_east_asian_one() {
    let home = home();
    let out = export_body(
        home.path(),
        "fallback.docx",
        "<w:p><w:r><w:rPr><w:rFonts w:ascii=\"No Such Sans\" w:hAnsi=\"No Such Sans\" w:eastAsia=\"Cambria\"/></w:rPr><w:t>Latin words</w:t></w:r></w:p>",
    );
    let (code, fonts) = run(home.path(), &["get", "fonts", path(&out)]);
    assert_eq!(code, 0, "{fonts}");
    let names: Vec<&str> = fonts["fonts"]
        .as_array()
        .expect("fonts")
        .iter()
        .filter_map(|font| font["name"].as_str())
        .collect();
    assert!(!names.is_empty(), "{fonts}");
    // Cambria, and Caladea standing in for it, set East Asian text only.
    assert!(
        names.iter().all(|name| !name.contains("Caladea")),
        "{names:?}"
    );
}

#[test]
fn a_section_without_margins_gets_words_inch_and_a_quarter_sides() {
    let home = home();
    let out = export_body(
        home.path(),
        "margins.docx",
        "<w:p><w:r><w:t>Left edge</w:t></w:r></w:p><w:sectPr/>",
    );
    let (code, blocks) = run(home.path(), &["get", "text-blocks", path(&out)]);
    assert_eq!(code, 0, "{blocks}");
    let left = blocks["blocks"][0]["rect"][0].as_f64().expect("block rect");
    assert!(
        (left - 90.0).abs() < 1.0,
        "text starts {left} pt from the edge, not 90"
    );
}

#[test]
fn a_note_mark_outside_a_note_shows_the_next_note_number() {
    let home = home();
    let out = export_body(
        home.path(),
        "mark.docx",
        "<w:p><w:r><w:footnoteRef/></w:r><w:r><w:t xml:space=\"preserve\"> Copied note text</w:t></w:r></w:p>",
    );
    let pages = page_texts(home.path(), &out);
    assert!(pages[0].contains("1 Copied note text"), "{:?}", pages[0]);
}

/// A package whose only part is `document` named as the Word main part.
fn word_with(document: &str) -> Vec<u8> {
    package(&[
        (
            "[Content_Types].xml",
            &types(&[("word/document.xml", "wordprocessingml.document.main+xml")]),
        ),
        (
            "_rels/.rels",
            &rels(&[("rId1", "officeDocument", "word/document.xml")]),
        ),
        ("word/document.xml", document),
    ])
}

/// A stored archive whose one member says it holds `declared` bytes but holds `actual`.
fn lying_member(declared: u64) -> Vec<u8> {
    let mut bytes = word_with(&format!("{HEAD}<w:document {W}><w:body/></w:document>"));
    // The central directory's uncompressed size of the last member.
    let directory = u32::from_le_bytes(
        bytes[bytes.len() - 6..bytes.len() - 2]
            .try_into()
            .expect("offset"),
    ) as usize;
    let mut at = directory;
    let mut last = at;
    while bytes[at..at + 4] == *b"PK\x01\x02" {
        last = at;
        let name = u16::from_le_bytes([bytes[at + 28], bytes[at + 29]]) as usize;
        at += 46 + name;
    }
    let size = u32::try_from(declared).unwrap_or(u32::MAX);
    bytes[last + 24..last + 28].copy_from_slice(&size.to_le_bytes());
    bytes
}

#[test]
fn hostile_and_broken_files_fail_cleanly_and_write_nothing() {
    let home = home();
    let deep = format!(
        "{HEAD}<w:document {W}><w:body>{}<w:p><w:r><w:t>deep</w:t></w:r></w:p>{}</w:body></w:document>",
        "<w:sdt><w:sdtContent>".repeat(100_000),
        "</w:sdtContent></w:sdt>".repeat(100_000)
    );
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "not a zip",
            b"just some text, not an archive at all".to_vec(),
        ),
        (
            "legacy binary",
            [
                &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1][..],
                &[0; 600],
            ]
            .concat(),
        ),
        (
            "no main part",
            package(&[("[Content_Types].xml", &types(&[]))]),
        ),
        (
            "a DTD",
            word_with(&format!(
                "{HEAD}<!DOCTYPE d [<!ENTITY a \"aaaaaaaaaa\"><!ENTITY b \"&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;\">]><w:document {W}><w:body><w:p><w:r><w:t>&b;&b;&b;</w:t></w:r></w:p></w:body></w:document>"
            )),
        ),
        ("a size it cannot hold", lying_member(u64::from(u32::MAX))),
        ("a size it does not hold", lying_member(3)),
        (
            "unclosed XML",
            word_with(&format!("{HEAD}<w:document {W}><w:body><w:p>")),
        ),
        (
            "unclosed OpenDocument XML",
            package(&[
                ("mimetype", "application/vnd.oasis.opendocument.text"),
                (
                    "content.xml",
                    &format!(
                        "{HEAD}<office:document-content {ODF}><office:body><office:text><text:p>"
                    ),
                ),
            ]),
        ),
    ];
    for (what, bytes) in cases {
        let source = home.path().join("hostile.docx");
        std::fs::write(&source, &bytes).expect("fixture");
        let out = home.path().join("hostile.pdf");
        let (code, body) = run(
            home.path(),
            &["office", "export", path(&source), "-o", path(&out)],
        );
        assert_eq!((code, &body["ok"]), (1, &json!(false)), "{what}: {body}");
        assert!(
            body["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{what}"
        );
        assert!(!out.exists(), "{what}: wrote a file");
    }
    // Nesting deeper than the stack allows is drawn as far as it goes or refused, never a
    // crash.
    let source = home.path().join("deep.docx");
    std::fs::write(&source, word_with(&deep)).expect("fixture");
    let out = home.path().join("deep.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&source), "-o", path(&out)],
    );
    assert!(code == 0 || (code == 1 && body["ok"] == false), "{body}");
    let source = home.path().join("deep.rtf");
    let groups = 1_000_000;
    std::fs::write(
        &source,
        format!(
            "{{\\rtf1 {}deep{}}}",
            "{".repeat(groups),
            "}".repeat(groups)
        ),
    )
    .expect("fixture");
    let out = home.path().join("deep-rtf.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&source), "-o", path(&out)],
    );
    assert!(code == 0 || (code == 1 && body["ok"] == false), "{body}");
}
