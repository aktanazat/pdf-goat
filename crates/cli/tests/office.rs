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
    let members: Vec<(&str, &[u8])> = members
        .iter()
        .map(|(name, content)| (*name, content.as_bytes()))
        .collect();
    package_bytes(&members)
}

/// A zip archive of `members`, each stored uncompressed.
fn package_bytes(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, content) in members {
        let offset = out.len() as u32;
        let crc = crc32(content);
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
        out.extend_from_slice(content);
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

/// The members of an archive pdf-goat wrote, by name: stored or deflated.
fn members(file: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let data = std::fs::read(file).expect("archive");
    let u16_at = |at: usize| usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
    let u32_at =
        |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().expect("four bytes")) as usize;
    let end = data
        .windows(4)
        .rposition(|w| w == b"PK\x05\x06")
        .expect("end of central directory");
    let mut at = u32_at(end + 16);
    let mut out = std::collections::BTreeMap::new();
    for _ in 0..u16_at(end + 10) {
        let (method, size) = (u16_at(at + 10), u32_at(at + 20));
        let (name_len, extra, comment) = (u16_at(at + 28), u16_at(at + 30), u16_at(at + 32));
        let name = String::from_utf8_lossy(&data[at + 46..at + 46 + name_len]).into_owned();
        let local = u32_at(at + 42);
        let start = local + 30 + u16_at(local + 26) + u16_at(local + 28);
        let raw = &data[start..start + size];
        let bytes = match method {
            0 => raw.to_vec(),
            _ => miniz_oxide::inflate::decompress_to_vec(raw).expect("inflate"),
        };
        out.insert(name, bytes);
        at += 46 + name_len + extra + comment;
    }
    out
}

/// One member of an archive pdf-goat wrote, as text.
fn member(file: &Path, name: &str) -> String {
    let all = members(file);
    String::from_utf8(
        all.get(name)
            .cloned()
            .unwrap_or_else(|| panic!("no {name}")),
    )
    .expect("UTF-8 member")
}

/// Runs `office edit` and returns the exit code and the JSON result.
fn edit(home: &Path, source: &Path, out: &Path, ops: &Value) -> (i32, Value) {
    let ops = ops.to_string();
    run(
        home,
        &[
            "office",
            "edit",
            path(source),
            "--ops",
            &ops,
            "-o",
            path(out),
        ],
    )
}

/// A cell of `office read`'s output for one sheet.
fn read_cell(read: &Value, sheet: usize, at: &str) -> Value {
    read["document"]["sheets"][sheet]["cells"]
        .as_array()
        .expect("cells")
        .iter()
        .find(|c| c["ref"] == at)
        .cloned()
        .unwrap_or(Value::Null)
}

#[test]
fn formulas_compute_as_excel_does() {
    // Each expected value is worked out by hand from Excel's rules: ranges keep their
    // declared size, numbers compare and round on 15 significant digits half away from
    // zero, text reads as numbers and dates as Excel reads them, and no cell holds a
    // number that is not finite.
    let cases: &[(&str, Value)] = &[
        ("=COUNTBLANK(Data!A1:A20)", json!(15.0)),
        ("=COUNTIF(Data!A1:A20,\"\")", json!(15.0)),
        ("=INDEX(Data!A1:A20,15)", json!(0.0)),
        ("=INDEX(Data!A1:A20,21)", json!("#REF!")),
        ("=SUMPRODUCT(Data!A1:A20,Other!A1:A20)", json!(2.0)),
        ("=COUNTIFS(Data!A1:A20,\"<>3\")", json!(19.0)),
        ("=ROWS(Data!A1:A20)", json!(20.0)),
        ("=ROUND(0.4999999999,0)", json!(0.0)),
        ("=ROUNDDOWN(0.9999999999,0)", json!(0.0)),
        ("=ROUNDUP(1.0000000001,0)", json!(2.0)),
        ("=TRUNC(0.29,2)", json!(0.29)),
        ("=FLOOR(0.7,0.1)", json!(0.7)),
        ("=ROUND(2.675,2)", json!(2.68)),
        ("=ROUND(1.005,2)", json!(1.01)),
        ("=ROUND(-2.5,0)", json!(-3.0)),
        ("=ROUND(1234.5678,-2)", json!(1200.0)),
        ("=ROUNDUP(-1.1,0)", json!(-2.0)),
        ("=ROUNDDOWN(-1.9,0)", json!(-1.0)),
        ("=WEEKDAY(45292)", json!(2.0)),
        ("=WEEKDAY(45292,11)", json!(1.0)),
        ("=WEEKDAY(45292,16)", json!(3.0)),
        ("=WEEKDAY(45292,9)", json!("#NUM!")),
        ("=Data!Z1=FALSE", json!(true)),
        ("=0.1+0.2=0.3", json!(true)),
        ("=VALUE(\"$1,000\")", json!(1000.0)),
        ("=VALUE(\"(100)\")", json!(-100.0)),
        ("=VALUE(\"25%\")", json!(0.25)),
        ("=VALUE(\"1/1/2024\")", json!(45292.0)),
        ("=VALUE(\"inf\")", json!("#VALUE!")),
        ("=COUNTIF(Data!F1:F3,\">=1/1/2024\")", json!(2.0)),
        ("=SUMIF(Data!C1:C3,\"b*\",Data!D1)", json!(2.0)),
        ("=XLOOKUP(\"banana\",Data!C1:C3,Data!D1:E3)", json!(2.0)),
        ("=DATE(1900,2,29)", json!(60.0)),
        ("=DATE(1900,3,1)", json!(61.0)),
        ("=DATE(2024,14,1)", json!(45689.0)),
        ("=DATE(10000,1,1)", json!("#NUM!")),
        ("=1E308*10", json!("#NUM!")),
        ("=FACT(171)", json!("#NUM!")),
        ("=FACT(5)", json!(120.0)),
        ("=POWER(-8,1/3)", json!("#NUM!")),
        ("=MID(\"abc\",2,1E300)", json!("bc")),
        ("=FACT(1E12)", json!("#NUM!")),
        ("=NETWORKDAYS(1,1E16)", json!("#NUM!")),
        ("=NETWORKDAYS(45292,45306)", json!(11.0)),
        (
            "=COUNTIF(Data!G1,\"*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*c\")",
            json!(0.0),
        ),
        ("=COUNTIF(Data!C1:C3,\"*an*\")", json!(1.0)),
        ("=SEARCH(\"n*a\",\"banana\")", json!(3.0)),
        ("=TEXT(2.5,\"0\")", json!("3")),
        ("=TEXT(0.5,\"0\")", json!("1")),
        ("=TEXT(1234.5,\"$#,##0\")", json!("$1,235")),
        ("=TEXT(1.005,\"0.00\")", json!("1.01")),
        ("=1/3&\"\"", json!("0.333333333333333")),
    ];
    let home = home();
    let formulas: Vec<Value> = cases.iter().map(|(f, _)| json!([f])).collect();
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "add_sheet", "name": "Data"},
            {"op": "add_sheet", "name": "Other"},
            {"op": "set_range", "sheet": "Data", "values": [
                [1, null, "apple", 1, 10, 45292],
                [2, null, "banana", 2, 20, 45293],
                [3, null, "cherry", 3, 30, 45000],
                [4], [5]
            ]},
            {"op": "set", "sheet": "Data", "cell": "G1", "value": "a".repeat(50)},
            {"op": "set", "sheet": "Other", "cell": "A1", "value": 2},
            {"op": "set_range", "sheet": "Sheet1", "values": formulas}
        ]),
    );
    let (code, read) = run(home.path(), &["office", "read", path(&book)]);
    assert_eq!(code, 0, "{read}");
    let mut wrong = Vec::new();
    for (row, (formula, expected)) in cases.iter().enumerate() {
        let cell = read_cell(&read, 0, &format!("A{}", row + 1));
        if cell["value"] != *expected {
            wrong.push(format!("{formula}: {} not {expected}", cell["value"]));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

const X14: &str = "xmlns:x14=\"http://schemas.microsoft.com/office/spreadsheetml/2009/9/main\" xmlns:xm=\"http://schemas.microsoft.com/office/excel/2006/main\"";

/// A workbook whose first sheet holds a shared formula, an array formula, formulas that
/// read defined names (one named like a cell, `Price1`) and a table, a table with an
/// auto filter, a note, a conditional format (also in Excel 2010's extension list), a
/// validation list, a frozen pane, and a chart of its cells, with or without cached
/// values; the second sheet reads the first and validates against it.
fn rich_workbook(dir: &Path, cached: bool) -> PathBuf {
    let sheet1 = format!(
        "{HEAD}<worksheet {X} {X14}><dimension ref=\"A1:F6\"/><sheetViews><sheetView workbookViewId=\"0\"><pane ySplit=\"2\" topLeftCell=\"A3\" activePane=\"bottomLeft\" state=\"frozen\"/><selection pane=\"bottomLeft\" activeCell=\"B4\" sqref=\"B4\"/></sheetView></sheetViews><cols><col min=\"5\" max=\"5\" width=\"12\" style=\"1\" customWidth=\"1\"/></cols><sheetData>\
<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Item</t></is></c><c r=\"B1\" t=\"inlineStr\"><is><t>Amount</t></is></c><c r=\"C1\" t=\"inlineStr\"><is><t>Double</t></is></c></row>\
<row r=\"2\"><c r=\"A2\" t=\"inlineStr\"><is><t>a</t></is></c><c r=\"B2\"><v>1</v></c><c r=\"C2\"><f t=\"shared\" ref=\"C2:C4\" si=\"0\">B2*2</f><v>2</v></c><c r=\"D2\"><f t=\"array\" ref=\"D2:D4\">B2:B4*10</f><v>10</v></c><c r=\"F2\"><f>B2*Rate</f><v>1</v></c></row>\
<row r=\"3\"><c r=\"A3\" t=\"inlineStr\"><is><t>b</t></is></c><c r=\"B3\"><v>2</v></c><c r=\"C3\"><f t=\"shared\" si=\"0\"/><v>4</v></c><c r=\"D3\"><v>20</v></c><c r=\"F3\"><f>B3*Price1</f><v>10</v></c></row>\
<row r=\"4\"><c r=\"A4\" t=\"inlineStr\"><is><t>c</t></is></c><c r=\"B4\"><v>3</v></c><c r=\"C4\"><f t=\"shared\" si=\"0\"/><v>6</v></c><c r=\"D4\"><v>30</v></c><c r=\"F4\"><f>SUM(Table1[Amount])</f><v>6</v></c></row>\
<row r=\"6\"><c r=\"A6\" t=\"inlineStr\"><is><t>total</t></is></c><c r=\"B6\"><f>SUM(B2:B4)</f><v>6</v></c></row>\
</sheetData><autoFilter ref=\"A1:C4\"/><conditionalFormatting sqref=\"B2:B4\"><cfRule type=\"expression\" dxfId=\"0\" priority=\"1\"><formula>B2&gt;$B$6</formula></cfRule></conditionalFormatting><dataValidations count=\"1\"><dataValidation type=\"list\" allowBlank=\"1\" sqref=\"A2:A4\"><formula1>$A$2:$A$4</formula1></dataValidation></dataValidations><pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/><drawing r:id=\"rId2\"/><legacyDrawing r:id=\"rId3\"/><tableParts count=\"1\"><tablePart r:id=\"rId1\"/></tableParts><extLst><ext uri=\"{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}\"><x14:conditionalFormattings><x14:conditionalFormatting><x14:cfRule type=\"dataBar\" id=\"{{00000000-0000-0000-0000-000000000001}}\"><x14:dataBar><x14:cfvo type=\"autoMin\"/><x14:cfvo type=\"autoMax\"/></x14:dataBar></x14:cfRule><xm:sqref>B2:B4</xm:sqref></x14:conditionalFormatting></x14:conditionalFormattings></ext></extLst></worksheet>"
    );
    let sheet2 = format!(
        "{HEAD}<worksheet {X}><sheetData><row r=\"1\"><c r=\"A1\"><f>Sheet1!B4+Sheet1!B6</f><v>9</v></c></row></sheetData><dataValidations count=\"1\"><dataValidation type=\"list\" sqref=\"B1\"><formula1>Sheet1!$A$2:$A$4</formula1></dataValidation></dataValidations></worksheet>"
    );
    let table = format!(
        "{HEAD}<table {X} id=\"1\" name=\"Table1\" displayName=\"Table1\" ref=\"A1:C4\"><autoFilter ref=\"A1:C4\"/><tableColumns count=\"3\"><tableColumn id=\"1\" name=\"Item\"/><tableColumn id=\"2\" name=\"Amount\"/><tableColumn id=\"3\" name=\"Double\"/></tableColumns></table>"
    );
    let comments = format!(
        "{HEAD}<comments {X}><authors><author>me</author></authors><commentList><comment ref=\"B4\" authorId=\"0\"><text><r><t>check this</t></r></text></comment></commentList></comments>"
    );
    let notes = "<xml xmlns:v=\"urn:schemas-microsoft-com:vml\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\"><v:shape id=\"_x0000_s1025\"><x:ClientData ObjectType=\"Note\"><x:Anchor>2, 15, 2, 10, 4, 15, 6, 4</x:Anchor><x:Row>3</x:Row><x:Column>1</x:Column></x:ClientData></v:shape></xml>";
    let drawing = format!(
        "{HEAD}<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"{REL}\" xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>7</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>20</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:graphicFrame macro=\"\"><xdr:nvGraphicFramePr><xdr:cNvPr id=\"2\" name=\"Chart 1\"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/></xdr:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart r:id=\"rId1\"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"
    );
    let cache = if cached {
        "<c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"3\"/><c:pt idx=\"0\"><c:v>1</c:v></c:pt><c:pt idx=\"1\"><c:v>2</c:v></c:pt><c:pt idx=\"2\"><c:v>3</c:v></c:pt></c:numCache>"
    } else {
        ""
    };
    let chart = format!(
        "{HEAD}<c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" xmlns:r=\"{REL}\"><c:chart><c:plotArea><c:barChart><c:barDir val=\"col\"/><c:grouping val=\"clustered\"/><c:ser><c:idx val=\"0\"/><c:order val=\"0\"/><c:cat><c:strRef><c:f>Sheet1!$A$2:$A$4</c:f></c:strRef></c:cat><c:val><c:numRef><c:f>Sheet1!$B$2:$B$4</c:f>{cache}</c:numRef></c:val></c:ser><c:axId val=\"1\"/><c:axId val=\"2\"/></c:barChart><c:catAx><c:axId val=\"1\"/><c:crossAx val=\"2\"/></c:catAx><c:valAx><c:axId val=\"2\"/><c:crossAx val=\"1\"/></c:valAx></c:plotArea></c:chart></c:chartSpace>"
    );
    let styles = format!(
        "{HEAD}<styleSheet {X}><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border/></borders><cellStyleXfs count=\"1\"><xf/></cellStyleXfs><cellXfs count=\"2\"><xf numFmtId=\"0\"/><xf numFmtId=\"10\" applyNumberFormat=\"1\"/></cellXfs><dxfs count=\"1\"><dxf><font><b/></font></dxf></dxfs></styleSheet>"
    );
    let workbook = format!(
        "{HEAD}<workbook {X}><bookViews><workbookView activeTab=\"1\"/></bookViews><sheets><sheet name=\"Sheet1\" sheetId=\"1\" r:id=\"rId1\"/><sheet name=\"Other\" sheetId=\"2\" r:id=\"rId2\"/></sheets><definedNames><definedName name=\"_xlnm._FilterDatabase\" localSheetId=\"0\" hidden=\"1\">Sheet1!$A$1:$C$4</definedName><definedName name=\"_xlnm.Print_Area\" localSheetId=\"1\">Other!$A$1:$B$2</definedName><definedName name=\"Rate\">Sheet1!$B$2</definedName><definedName name=\"Price1\">5</definedName></definedNames></workbook>"
    );
    let content_types = types(&[
        ("xl/workbook.xml", "spreadsheetml.sheet.main+xml"),
        ("xl/worksheets/sheet1.xml", "spreadsheetml.worksheet+xml"),
        ("xl/worksheets/sheet2.xml", "spreadsheetml.worksheet+xml"),
        ("xl/tables/table1.xml", "spreadsheetml.table+xml"),
        ("xl/comments1.xml", "spreadsheetml.comments+xml"),
        ("xl/drawings/drawing1.xml", "drawing+xml"),
        ("xl/drawings/vmlDrawing1.xml", "vmlDrawing"),
        ("xl/charts/chart1.xml", "drawingml.chart+xml"),
        ("xl/styles.xml", "spreadsheetml.styles+xml"),
    ]);
    let bytes = package(&[
        ("[Content_Types].xml", &content_types),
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
            ]),
        ),
        ("xl/workbook.xml", &workbook),
        ("xl/worksheets/sheet1.xml", &sheet1),
        ("xl/worksheets/sheet2.xml", &sheet2),
        (
            "xl/worksheets/_rels/sheet1.xml.rels",
            &rels(&[
                ("rId1", "table", "../tables/table1.xml"),
                ("rId2", "drawing", "../drawings/drawing1.xml"),
                ("rId3", "vmlDrawing", "../drawings/vmlDrawing1.xml"),
                ("rId4", "comments", "../comments1.xml"),
            ]),
        ),
        ("xl/tables/table1.xml", &table),
        ("xl/comments1.xml", &comments),
        ("xl/drawings/vmlDrawing1.xml", notes),
        ("xl/drawings/drawing1.xml", &drawing),
        (
            "xl/drawings/_rels/drawing1.xml.rels",
            &rels(&[("rId1", "chart", "../charts/chart1.xml")]),
        ),
        ("xl/charts/chart1.xml", &chart),
        ("xl/styles.xml", &styles),
    ]);
    let file = dir.join(if cached { "rich.xlsx" } else { "uncached.xlsx" });
    std::fs::write(&file, bytes).expect("xlsx");
    file
}

#[test]
fn inserted_rows_move_everything_that_names_cells_and_recalculate_it() {
    let home = home();
    let book = rich_workbook(home.path(), true);
    let out = home.path().join("inserted.xlsx");
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([
            {"op": "insert_rows", "sheet": "Sheet1", "at": 2, "count": 2},
            {"op": "set", "sheet": "Sheet1", "cell": "B4", "value": 10}
        ]),
    );
    assert_eq!(code, 0, "{body}");
    let (_, read) = run(home.path(), &["office", "read", path(&out)]);
    let cell = |at: &str| read_cell(&read, 0, at);
    // Shared formulas are written out per cell and computed for each.
    assert_eq!(cell("C4")["formula"], "=B4*2");
    assert_eq!(cell("C4")["value"], json!(20.0));
    assert_eq!(cell("C6")["formula"], "=B6*2");
    // The array formula moves whole and fills its range.
    assert_eq!(cell("D4")["value"], json!(100.0));
    assert_eq!(cell("D5")["value"], json!(20.0));
    // A formula reading a name that names the changed cell is recalculated.
    assert_eq!(cell("F4")["value"], json!(100.0));
    // A name like a cell past the sheet's columns stays a name.
    assert_eq!(cell("F5")["formula"], "=B5*Price1");
    assert_eq!(cell("F5")["value"], json!(10.0));
    // A table reference is kept as written and its stale value dropped, with a warning.
    assert_eq!(cell("F6")["formula"], "=SUM(Table1[Amount])");
    assert_eq!(cell("F6")["value"], Value::Null);
    assert!(body["warnings"].to_string().contains("Sheet1!F6"), "{body}");
    assert_eq!(cell("B8")["value"], json!(15.0));
    assert_eq!(read_cell(&read, 1, "A1")["formula"], "=Sheet1!B6+Sheet1!B8");
    assert_eq!(read_cell(&read, 1, "A1")["value"], json!(18.0));
    let sheet = member(&out, "xl/worksheets/sheet1.xml");
    for moved in [
        "<autoFilter ref=\"A1:C6\"/>",
        "<conditionalFormatting sqref=\"B4:B6\">",
        "<formula>B4&gt;$B$8</formula>",
        "sqref=\"A4:A6\"><formula1>$A$4:$A$6</formula1>",
        "<xm:sqref>B4:B6</xm:sqref>",
        "topLeftCell=\"A5\"",
        "activeCell=\"B6\"",
        "<f t=\"array\" ref=\"D4:D6\">B4:B6*10</f>",
    ] {
        assert!(sheet.contains(moved), "{moved} in {sheet}");
    }
    let table = member(&out, "xl/tables/table1.xml");
    assert!(
        table.contains("ref=\"A1:C6\"><autoFilter ref=\"A1:C6\"/>"),
        "{table}"
    );
    assert!(member(&out, "xl/comments1.xml").contains("ref=\"B6\""));
    let notes = member(&out, "xl/drawings/vmlDrawing1.xml");
    assert!(notes.contains("<x:Row>5</x:Row>"), "{notes}");
    assert!(
        notes.contains("<x:Anchor>2, 15, 4, 10, 4, 15, 8, 4</x:Anchor>"),
        "{notes}"
    );
    let chart = member(&out, "xl/charts/chart1.xml");
    assert!(chart.contains("<c:f>Sheet1!$B$4:$B$6</c:f>"), "{chart}");
    assert!(
        chart.contains("<c:pt idx=\"0\"><c:v>10</c:v></c:pt>"),
        "the cache shows the new value: {chart}"
    );
    assert!(
        chart.contains("<c:v>b</c:v>"),
        "categories get a cache: {chart}"
    );
    let names = member(&out, "xl/workbook.xml");
    assert!(names.contains(">Sheet1!$A$1:$C$6</definedName>"), "{names}");
    assert!(
        names.contains("name=\"Rate\">Sheet1!$B$4</definedName>"),
        "{names}"
    );
    assert!(
        member(&out, "xl/worksheets/sheet2.xml").contains("<formula1>Sheet1!$A$4:$A$6</formula1>")
    );
}

#[test]
fn shared_and_array_formulas_keep_their_cells_consistent_under_edits() {
    let home = home();
    let book = rich_workbook(home.path(), true);
    // Rows inserted inside an array formula would split it, which Excel refuses too.
    let out = home.path().join("split.xlsx");
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([{"op": "insert_rows", "sheet": "Sheet1", "at": 3}]),
    );
    assert_eq!(code, 1, "{body}");
    assert!(
        body["error"].as_str().expect("error").contains("D2:D4"),
        "{body}"
    );
    assert!(!out.exists());
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([{"op": "set", "sheet": "Sheet1", "cell": "D3", "value": 1}]),
    );
    assert_eq!(code, 1, "{body}");
    // Writing over a shared formula's first cell leaves the others their formulas.
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([
            {"op": "set", "sheet": "Sheet1", "cell": "C2", "value": 7},
            {"op": "set", "sheet": "Sheet1", "cell": "B3", "value": 4}
        ]),
    );
    assert_eq!(code, 0, "{body}");
    let (_, read) = run(home.path(), &["office", "read", path(&out)]);
    assert_eq!(read_cell(&read, 0, "C2")["value"], json!(7.0));
    assert_eq!(read_cell(&read, 0, "C3")["formula"], "=B3*2");
    assert_eq!(read_cell(&read, 0, "C3")["value"], json!(8.0));
    assert_eq!(read_cell(&read, 0, "D3")["value"], json!(40.0));
}

#[test]
fn renamed_added_and_deleted_sheets_keep_names_views_validations_and_series() {
    let home = home();
    let book = rich_workbook(home.path(), true);
    let out = home.path().join("renamed.xlsx");
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([
            {"op": "rename_sheet", "from": "Sheet1", "to": "Data 2024"},
            {"op": "add_sheet", "name": "First", "at": 1},
            {"op": "delete_columns", "sheet": "Data 2024", "at": "A"}
        ]),
    );
    assert_eq!(code, 0, "{body}");
    let workbook = member(&out, "xl/workbook.xml");
    assert!(
        workbook.contains("activeTab=\"2\""),
        "the same sheet stays active: {workbook}"
    );
    assert!(
        workbook.contains("localSheetId=\"1\" hidden=\"1\">'Data 2024'!$A$1:$B$4<"),
        "{workbook}"
    );
    assert!(
        workbook.contains("localSheetId=\"2\">Other!$A$1:$B$2<"),
        "{workbook}"
    );
    let other = member(&out, "xl/worksheets/sheet2.xml");
    assert!(
        other.contains("<formula1>#REF!</formula1>"),
        "the list's column is gone: {other}"
    );
    assert!(other.contains("'Data 2024'!A4+'Data 2024'!A6"), "{other}");
    let chart = member(&out, "xl/charts/chart1.xml");
    assert!(
        chart.contains("<c:f>'Data 2024'!$A$2:$A$4</c:f>"),
        "{chart}"
    );
    assert!(chart.contains("<c:f>#REF!</c:f>"), "{chart}");
    assert!(body["warnings"].to_string().contains("#REF!"), "{body}");
    let table = member(&out, "xl/tables/table1.xml");
    assert!(
        table.contains("<tableColumns count=\"2\"><tableColumn id=\"2\""),
        "{table}"
    );
    // Renaming alone renames what names the sheet everywhere.
    let renamed = home.path().join("renamed-only.xlsx");
    let (code, body) = edit(
        home.path(),
        &book,
        &renamed,
        &json!([{"op": "rename_sheet", "from": "Sheet1", "to": "Data 2024"}]),
    );
    assert_eq!(code, 0, "{body}");
    assert!(
        member(&renamed, "xl/worksheets/sheet2.xml")
            .contains("<formula1>'Data 2024'!$A$2:$A$4</formula1>")
    );
    assert!(member(&renamed, "xl/charts/chart1.xml").contains("<c:f>'Data 2024'!$B$2:$B$4</c:f>"));
}

#[test]
fn new_cells_take_their_column_format() {
    let home = home();
    let book = rich_workbook(home.path(), true);
    let out = home.path().join("formatted.xlsx");
    let (code, body) = edit(
        home.path(),
        &book,
        &out,
        &json!([
            {"op": "set", "sheet": "Sheet1", "cell": "E3", "value": 0.5},
            {"op": "format", "sheet": "Sheet1", "range": "E5", "bold": true},
            {"op": "set", "sheet": "Sheet1", "cell": "E5", "value": 0.25}
        ]),
    );
    assert_eq!(code, 0, "{body}");
    let (_, read) = run(home.path(), &["office", "read", path(&out)]);
    assert_eq!(read_cell(&read, 0, "E3")["text"], "50.00%");
    // Formatting a cell builds on the format it shows, its column's.
    assert_eq!(read_cell(&read, 0, "E5")["text"], "25.00%");
    assert_eq!(read_cell(&read, 0, "E5")["style"]["bold"], true);
}

#[test]
fn values_are_stored_as_given_and_what_is_no_formula_is_refused() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "set", "cell": "A1", "value": "=== Notes ==="},
            {"op": "set_range", "start": "A2", "values": [["'=not a formula", "=A1"]]}
        ]),
    );
    let (_, read) = run(home.path(), &["office", "read", path(&book)]);
    assert_eq!(read_cell(&read, 0, "A1")["value"], "=== Notes ===");
    assert_eq!(read_cell(&read, 0, "A1")["formula"], Value::Null);
    assert_eq!(read_cell(&read, 0, "A2")["value"], "=not a formula");
    assert_eq!(read_cell(&read, 0, "B2")["value"], "=== Notes ===");
    let out = home.path().join("refused.xlsx");
    for op in [
        json!({"op": "set", "cell": "A3", "formula": "(A1+A2"}),
        json!({"op": "set", "cell": "A3", "formula": "SUM(A1:A3"}),
        json!({"op": "set_range", "start": "A3", "values": [["=1+"]]}),
        json!({"op": "column_width", "columns": "B:ZZZZ", "width": 10}),
        json!({"op": "row_height", "rows": "2000000", "height": 10}),
    ] {
        let (code, body) = edit(home.path(), &book, &out, &json!([op]));
        assert_eq!(code, 1, "{op}: {body}");
        assert!(!out.exists());
    }
}

#[test]
fn numbers_show_rounded_half_away_from_zero() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([
            {"op": "set_range", "values": [[0.5, 2.5, 1234.5, 1.005, 2.675]]},
            {"op": "format", "range": "A1:B1", "number_format": "0"},
            {"op": "format", "range": "C1", "number_format": "$#,##0"},
            {"op": "format", "range": "D1:E1", "number_format": "0.00"}
        ]),
    );
    let (_, read) = run(home.path(), &["office", "read", path(&book)]);
    let shown: Vec<Value> = ["A1", "B1", "C1", "D1", "E1"]
        .iter()
        .map(|at| read_cell(&read, 0, at)["text"].clone())
        .collect();
    assert_eq!(
        shown,
        [
            json!("1"),
            json!("3"),
            json!("$1,235"),
            json!("1.01"),
            json!("2.68")
        ]
    );
}

#[test]
fn a_chart_without_cached_values_draws_its_cells() {
    let home = home();
    let book = rich_workbook(home.path(), false);
    let (_, pages) = export(home.path(), &book);
    // The value axis runs to the largest value, 3, in steps of 0.5.
    assert!(pages[0].contains("2.5"), "{pages:?}");
}

#[test]
fn deeply_nested_content_reads_and_exports_without_crashing() {
    let home = home();
    // Links in links, deeper than any stack would hold were they read by recursion.
    let links = word_with(&format!(
        "{HEAD}<w:document {W}><w:body><w:p>{}<w:r><w:t>linked</w:t></w:r>{}</w:p></w:body></w:document>",
        "<w:hyperlink w:anchor=\"x\">".repeat(200_000),
        "</w:hyperlink>".repeat(200_000)
    ));
    let file = home.path().join("links.docx");
    std::fs::write(&file, links).expect("docx");
    let (code, read) = run(home.path(), &["office", "read", path(&file)]);
    assert_eq!(code, 0, "{read}");
    assert_eq!(read["document"]["body"][0]["text"], "linked");
    // Tables in tables: each cell's text is its own paragraphs', so the output grows with
    // the nesting, not its square.
    let depth = 600;
    let mut body = String::from("<w:p><w:r><w:t>core</w:t></w:r></w:p>");
    for level in 0..depth {
        body = format!(
            "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>level {level}</w:t></w:r></w:p>{body}<w:p/></w:tc></w:tr></w:tbl>"
        );
    }
    let nested = word_with(&format!(
        "{HEAD}<w:document {W}><w:body>{body}<w:p/></w:body></w:document>"
    ));
    let file = home.path().join("nested.docx");
    std::fs::write(&file, nested).expect("docx");
    let (code, read) = run(home.path(), &["office", "read", path(&file)]);
    assert!(code == 0 || code == 1, "{read}");
    assert!(
        read.to_string().len() < 2_000_000,
        "{} bytes",
        read.to_string().len()
    );
    // A conditional format whose formula takes a huge count.
    let sheet = format!(
        "{HEAD}<worksheet {X}><sheetData><row r=\"1\"><c r=\"A1\"><v>1</v></c></row></sheetData><conditionalFormatting sqref=\"A1\"><cfRule type=\"expression\" dxfId=\"0\" priority=\"1\"><formula>MID(\"abc\",2,1E300)=\"bc\"</formula></cfRule></conditionalFormatting></worksheet>"
    );
    let book = package(&[
        (
            "[Content_Types].xml",
            &types(&[
                ("xl/workbook.xml", "spreadsheetml.sheet.main+xml"),
                ("xl/worksheets/sheet1.xml", "spreadsheetml.worksheet+xml"),
            ]),
        ),
        (
            "_rels/.rels",
            &rels(&[("rId1", "officeDocument", "xl/workbook.xml")]),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            &rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]),
        ),
        (
            "xl/workbook.xml",
            &format!(
                "{HEAD}<workbook {X}><sheets><sheet name=\"S\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>"
            ),
        ),
        ("xl/worksheets/sheet1.xml", &sheet),
    ]);
    let file = home.path().join("rule.xlsx");
    std::fs::write(&file, book).expect("xlsx");
    export(home.path(), &file);
}

/// A deck from `office create` with `slides` slides, each part passed through `change`,
/// and `extra` members added.
fn deck_with(
    home: &Path,
    slides: usize,
    change: &dyn Fn(&str, &mut String),
    extra: &[(&str, &str)],
) -> PathBuf {
    let ops: Vec<Value> = (0..slides)
        .map(|i| json!({"op": "add_slide", "title": format!("Slide {}", i + 1)}))
        .collect();
    let created = create(home, "pptx", &Value::Array(ops));
    let mut parts: Vec<(String, String)> = members(&created)
        .into_iter()
        .map(|(name, bytes)| (name, String::from_utf8(bytes).expect("UTF-8 part")))
        .collect();
    for (name, text) in &mut parts {
        change(name, text);
    }
    parts.extend(
        extra
            .iter()
            .map(|(n, t)| ((*n).to_owned(), (*t).to_owned())),
    );
    let list: Vec<(&str, &str)> = parts
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let file = home.join("deck.pptx");
    std::fs::write(&file, package(&list)).expect("pptx");
    file
}

/// Adds `shapes` to the shape tree of the first slide.
fn first_slide_with(shapes: &str) -> impl Fn(&str, &mut String) + '_ {
    move |name, text| {
        if name == "ppt/slides/slide1.xml" {
            *text = text.replacen("</p:spTree>", &format!("{shapes}</p:spTree>"), 1);
        }
    }
}

#[test]
fn slides_with_groups_nested_past_the_stack_fail_cleanly() {
    let home = home();
    let group = "<p:grpSp><p:nvGrpSpPr><p:cNvPr id=\"9\" name=\"G\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/>";
    let shapes = format!("{}{}", group.repeat(100_000), "</p:grpSp>".repeat(100_000));
    let deck = deck_with(home.path(), 1, &first_slide_with(&shapes), &[]);
    let (code, read) = run(home.path(), &["office", "read", path(&deck)]);
    assert!(code == 0 || code == 1, "{read}");
    let out = home.path().join("groups.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&deck), "-o", path(&out)],
    );
    assert!(code == 0 || code == 1, "{body}");
}

#[test]
fn deleting_a_slide_takes_the_links_to_it_and_copies_get_their_own_charts() {
    let home = home();
    let link = "<p:sp><p:nvSpPr><p:cNvPr id=\"20\" name=\"Link\"><a:hlinkClick r:id=\"rId90\" action=\"ppaction://hlinksldjump\"/></p:cNvPr><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:p><a:r><a:rPr><a:hlinkClick r:id=\"rId90\" action=\"ppaction://hlinksldjump\"/></a:rPr><a:t>Go on</a:t></a:r></a:p></p:txBody></p:sp>";
    let chart_frame = "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"21\" name=\"Chart\"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"100\" cy=\"100\"/></p:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" r:id=\"rId91\"/></a:graphicData></a:graphic></p:graphicFrame>";
    let chart = format!(
        "{HEAD}<c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\"><c:chart/></c:chartSpace>"
    );
    let comments = format!(
        "{HEAD}<p:cmLst xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"/>"
    );
    let shapes = format!("{link}{chart_frame}");
    let add_shapes = first_slide_with(&shapes);
    let change = |name: &str, text: &mut String| {
        add_shapes(name, text);
        if name == "ppt/slides/_rels/slide1.xml.rels" {
            *text = text.replace(
                "</Relationships>",
                &format!("<Relationship Id=\"rId90\" Type=\"{REL}/slide\" Target=\"slide2.xml\"/><Relationship Id=\"rId91\" Type=\"{REL}/chart\" Target=\"../charts/chart1.xml\"/><Relationship Id=\"rId92\" Type=\"{REL}/comments\" Target=\"../comments/comment1.xml\"/></Relationships>"),
            );
        }
        if name == "[Content_Types].xml" {
            *text = text.replace("</Types>", "<Override PartName=\"/ppt/charts/chart1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.drawingml.chart+xml\"/><Override PartName=\"/ppt/comments/comment1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.comments+xml\"/></Types>");
        }
    };
    let deck = deck_with(
        home.path(),
        2,
        &change,
        &[
            ("ppt/charts/chart1.xml", &chart),
            ("ppt/comments/comment1.xml", &comments),
        ],
    );
    let out = home.path().join("deleted.pptx");
    let (code, body) = edit(
        home.path(),
        &deck,
        &out,
        &json!([{"op": "delete_slide", "slide": 2}]),
    );
    assert_eq!(code, 0, "{body}");
    let rels = member(&out, "ppt/slides/_rels/slide1.xml.rels");
    assert!(!rels.contains("slide2.xml"), "{rels}");
    let slide = member(&out, "ppt/slides/slide1.xml");
    assert!(!slide.contains("hlinkClick"), "{slide}");
    assert!(slide.contains("Go on"));
    let copied = home.path().join("copied.pptx");
    let (code, body) = edit(
        home.path(),
        &deck,
        &copied,
        &json!([{"op": "duplicate_slide", "slide": 1}]),
    );
    assert_eq!(code, 0, "{body}");
    let all = members(&copied);
    let copy_rels =
        String::from_utf8(all["ppt/slides/_rels/slide3.xml.rels"].clone()).expect("UTF-8");
    assert!(
        copy_rels.contains("Target=\"../charts/chart2.xml\""),
        "{copy_rels}"
    );
    assert!(!copy_rels.contains("comments"), "{copy_rels}");
    assert!(all.contains_key("ppt/charts/chart2.xml"));
}

#[test]
fn rtf_sections_keep_their_own_headers() {
    let home = home();
    let file = home.path().join("sections.rtf");
    std::fs::write(
        &file,
        "{\\rtf1\\ansi{\\fonttbl\\f0 Arial;}\\sectd{\\header First header\\par}Body one\\par\\sect\\sectd{\\header Second header\\par}Body two\\par}",
    )
    .expect("rtf");
    let (_, pages) = export(home.path(), &file);
    assert_eq!(pages.len(), 2, "{pages:?}");
    assert!(
        pages[0].contains("First header") && !pages[0].contains("Second header"),
        "{pages:?}"
    );
    assert!(pages[1].contains("Second header"), "{pages:?}");
}

#[test]
fn a_table_cell_always_ends_with_a_paragraph() {
    let home = home();
    let inner = "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>inner</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";
    let source = home.path().join("cells.docx");
    std::fs::write(
        &source,
        word_with(&format!(
            "{HEAD}<w:document {W}><w:body><w:tbl><w:tr><w:tc><w:p><w:r><w:t>outer</w:t></w:r></w:p>{inner}<w:p><w:r><w:t>after</w:t></w:r></w:p></w:tc></w:tr></w:tbl><w:p/></w:body></w:document>"
        )),
    )
    .expect("docx");
    for (name, op) in [
        (
            "deleted.docx",
            json!({"op": "delete", "at": "body/0/r0/c0/2"}),
        ),
        (
            "set.docx",
            json!({"op": "set_cell", "at": "body/0", "row": 0, "column": 0, "text": "new"}),
        ),
        (
            "text.docx",
            json!({"op": "set_text", "at": "body/0/r0/c0", "text": "new"}),
        ),
    ] {
        let out = home.path().join(name);
        let (code, body) = edit(home.path(), &source, &out, &json!([op]));
        assert_eq!(code, 0, "{body}");
        let document = member(&out, "word/document.xml");
        assert!(!document.contains("</w:tbl></w:tc>"), "{name}: {document}");
    }
}

#[test]
fn macro_files_read_and_export_and_refuse_edits() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([{"op": "set", "cell": "A1", "value": 3}]),
    );
    let mut parts: Vec<(String, String)> = members(&book)
        .into_iter()
        .map(|(n, b)| (n, String::from_utf8(b).expect("UTF-8")))
        .collect();
    for (name, text) in &mut parts {
        if name == "[Content_Types].xml" {
            *text = text.replace(
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
                "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
            );
        }
    }
    let list: Vec<(&str, &str)> = parts
        .iter()
        .map(|(n, t)| (n.as_str(), t.as_str()))
        .collect();
    let file = home.path().join("macros.xlsm");
    std::fs::write(&file, package(&list)).expect("xlsm");
    let (code, read) = run(home.path(), &["office", "read", path(&file)]);
    assert_eq!(code, 0, "{read}");
    assert_eq!(read["format"], "xlsm");
    export(home.path(), &file);
    let out = home.path().join("edited.xlsm");
    let (code, body) = edit(
        home.path(),
        &file,
        &out,
        &json!([{"op": "set", "cell": "A1", "value": 4}]),
    );
    assert_eq!(code, 1, "{body}");
    assert!(
        body["error"].as_str().expect("error").contains("macros"),
        "{body}"
    );
}

#[test]
fn an_edit_removes_the_signatures_it_breaks() {
    let home = home();
    let document = format!(
        "{HEAD}<w:document {W}><w:body><w:p><w:r><w:t>Signed</w:t></w:r></w:p></w:body></w:document>"
    );
    let signatures =
        "http://schemas.openxmlformats.org/package/2006/relationships/digital-signature";
    let root = format!(
        "{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{REL}/officeDocument\" Target=\"word/document.xml\"/><Relationship Id=\"rId2\" Type=\"{signatures}/origin\" Target=\"_xmlsignatures/origin.sigs\"/></Relationships>"
    );
    let origin = format!(
        "{HEAD}<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{signatures}/signature\" Target=\"sig1.xml\"/></Relationships>"
    );
    let source = home.path().join("signed.docx");
    std::fs::write(
        &source,
        package(&[
            (
                "[Content_Types].xml",
                &types(&[("word/document.xml", "wordprocessingml.document.main+xml")]),
            ),
            ("_rels/.rels", &root),
            ("word/document.xml", &document),
            ("_xmlsignatures/origin.sigs", ""),
            ("_xmlsignatures/_rels/origin.sigs.rels", &origin),
            (
                "_xmlsignatures/sig1.xml",
                "<Signature xmlns=\"http://www.w3.org/2000/09/xmldsig#\"/>",
            ),
        ]),
    )
    .expect("docx");
    let out = home.path().join("unsigned.docx");
    let (code, body) = edit(
        home.path(),
        &source,
        &out,
        &json!([{"op": "set_text", "at": "body/0", "text": "Changed"}]),
    );
    assert_eq!(code, 0, "{body}");
    assert!(
        body["warnings"].to_string().contains("signatures"),
        "{body}"
    );
    let all = members(&out);
    assert!(
        all.keys().all(|name| !name.starts_with("_xmlsignatures")),
        "{:?}",
        all.keys()
    );
    assert!(!member(&out, "_rels/.rels").contains("digital-signature"));
}

#[test]
fn words_in_text_boxes_are_read() {
    let home = home();
    let source = home.path().join("boxes.docx");
    std::fs::write(
        &source,
        word_with(&format!(
            "{HEAD}<w:document {W} xmlns:wps=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\" xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"><w:body><w:p><w:r><w:t>Before</w:t></w:r><w:r><w:drawing><wp:anchor><wp:extent cx=\"100\" cy=\"100\"/><wp:docPr id=\"1\" name=\"Box\"/><a:graphic><a:graphicData uri=\"http://schemas.microsoft.com/office/word/2010/wordprocessingShape\"><wps:wsp><wps:txbx><w:txbxContent><w:p><w:r><w:t>boxed words</w:t></w:r></w:p></w:txbxContent></wps:txbx></wps:wsp></a:graphicData></a:graphic></wp:anchor></w:drawing></w:r></w:p></w:body></w:document>"
        )),
    )
    .expect("docx");
    let (code, read) = run(home.path(), &["office", "read", path(&source)]);
    assert_eq!(code, 0, "{read}");
    assert_eq!(
        read["document"]["body"][0]["text_boxes"],
        json!(["boxed words"])
    );
}

#[test]
fn a_rewritten_utf16_part_says_it_is_utf8() {
    let home = home();
    let book = create(
        home.path(),
        "xlsx",
        &json!([{"op": "set", "cell": "A1", "value": 1}]),
    );
    let mut all = members(&book);
    let sheet = String::from_utf8(all["xl/worksheets/sheet1.xml"].clone())
        .expect("UTF-8")
        .replacen("encoding=\"UTF-8\"", "encoding=\"UTF-16\"", 1);
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend(sheet.encode_utf16().flat_map(u16::to_le_bytes));
    all.insert("xl/worksheets/sheet1.xml".into(), utf16);
    let list: Vec<(&str, &[u8])> = all
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect();
    let source = home.path().join("utf16.xlsx");
    std::fs::write(&source, package_bytes(&list)).expect("xlsx");
    let out = home.path().join("rewritten.xlsx");
    let (code, body) = edit(
        home.path(),
        &source,
        &out,
        &json!([{"op": "set", "cell": "A1", "value": 2}]),
    );
    assert_eq!(code, 0, "{body}");
    let written = member(&out, "xl/worksheets/sheet1.xml");
    assert!(
        written.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\""),
        "{written}"
    );
}

#[test]
fn repeats_past_memory_are_refused_before_they_are_written_out() {
    let home = home();
    let file = open_document(
        home.path(),
        "spaces.odt",
        "text",
        "<text:p>a<text:s text:c=\"999999999999999\"/>b</text:p>",
    );
    let out = home.path().join("spaces.pdf");
    let (code, body) = run(
        home.path(),
        &["office", "export", path(&file), "-o", path(&out)],
    );
    assert_eq!(code, 1, "{body}");
    assert!(!out.exists());
}
