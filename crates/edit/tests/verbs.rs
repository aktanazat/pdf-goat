//! Redaction removes recoverable text, preserves neighbours and shared resources,
//! and uses the same case/ligature/word-join matches as search.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use goat_common::{Ctx, GoatError, Registry};
use goat_fixtures::{Paint, PdfBuilder};
use pdf_core::{Dict, Document, Object, Stream};
use pdf_text::TextFlags;
use serde_json::{Map, Value};

fn run(home: &Path, args: &[&str]) -> Result<Map<String, Value>, GoatError> {
    let mut registry = Registry::new();
    pdf_edit::register(&mut registry);
    pdf_forms::register(&mut registry);
    let cli = registry.into_cli(
        clap::Command::new("pdf-goat"),
        &["redact", "convert", "edit", "form"],
        &[],
    );
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    cli.parse(&args)
        .expect("valid edit arguments")
        .run(&Ctx::new(home))
}

fn fixture(dir: &Path, text: &str) -> String {
    let mut builder = PdfBuilder::new();
    builder.page(612.0, 792.0).text(72.0, 72.0, text);
    builder
        .save(dir.join("input.pdf"))
        .to_string_lossy()
        .into_owned()
}

fn output(result: &Map<String, Value>) -> &str {
    result["outputs"][0].as_str().expect("one output")
}

/// The rectangles a redaction worked on: one per `--find` hit or `--region`.
fn hits(result: &Map<String, Value>) -> usize {
    result["regions"].as_array().map_or(0, Vec::len)
}

fn words(doc: &Document) -> Vec<String> {
    pdf_text::extract_page(doc, 0, TextFlags::WORDS)
        .expect("read page")
        .words()
        .into_iter()
        .map(|word| word.text)
        .collect()
}

fn assert_streams_omit(doc: &Document, forbidden: &[u8]) {
    for id in doc.object_ids() {
        let object = doc.get(id).expect("read object");
        assert_object_omits(&object, forbidden);
        if let Some(stream) = object.as_stream() {
            let data = doc
                .decode_stream(stream)
                .expect("decode output stream")
                .data;
            assert!(
                !data
                    .windows(forbidden.len())
                    .any(|window| window.eq_ignore_ascii_case(forbidden)),
                "removed bytes survive in {id:?}"
            );
            // PDF strings may be hex-encoded, so check their decoded payloads too.
            if stream.dict.get_name(b"Subtype") != Some(b"Image") {
                for op in pdf_core::parse_content(&data).expect("parse content") {
                    for operand in &op.operands {
                        assert_object_omits(operand, forbidden);
                    }
                }
            }
        }
    }
}

fn assert_object_omits(object: &Object, forbidden: &[u8]) {
    if let Some(string) = object.as_string() {
        assert!(
            !string
                .as_bytes()
                .windows(forbidden.len())
                .any(|w| w.eq_ignore_ascii_case(forbidden)),
            "removed text remains in a PDF string"
        );
    } else if let Some(array) = object.as_array() {
        for value in array {
            assert_object_omits(value, forbidden);
        }
    } else if let Some(dict) = object
        .as_dict()
        .or_else(|| object.as_stream().map(|s| &s.dict))
    {
        for (_, value) in dict.iter() {
            assert_object_omits(value, forbidden);
        }
    }
}

#[test]
fn case_insensitive_redaction_removes_whole_words_without_moving_the_neighbour() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(
        dir.path(),
        "Commission COMMISSION commission Commissioner unrelated",
    );
    let before = Document::open(&src).expect("source");
    let text = pdf_text::extract_page(&before, 0, TextFlags::WORDS).expect("before text");
    let neighbour = text
        .words()
        .into_iter()
        .find(|word| word.text == "unrelated")
        .expect("neighbour");
    let result = run(dir.path(), &["redact", &src, "--find", "Commission"]).expect("redact");
    assert_eq!(hits(&result), 4);
    let doc = Document::open(output(&result)).expect("redacted PDF");
    assert_eq!(doc.page_count().expect("page count"), 1);
    assert_eq!(words(&doc), ["unrelated"]);
    assert_streams_omit(&doc, b"commission");
    let remaining = pdf_text::extract_page(&doc, 0, TextFlags::WORDS)
        .expect("after text")
        .words();
    let rect = remaining[0].rect;
    for (actual, expected) in [rect.x0, rect.y0, rect.x1, rect.y1].into_iter().zip([
        neighbour.rect.x0,
        neighbour.rect.y0,
        neighbour.rect.x1,
        neighbour.rect.y1,
    ]) {
        assert!(
            (actual - expected).abs() <= 0.5,
            "neighbour moved: {actual} vs {expected}"
        );
    }
}

fn ligature_fixture(dir: &Path) -> String {
    let mut encoding = Dict::new();
    encoding.insert("BaseEncoding", Object::name("WinAnsiEncoding"));
    encoding.insert(
        "Differences",
        vec![Object::Integer(128), Object::name("fi"), Object::name("fl")],
    );
    let mut font = Dict::new();
    font.insert("Type", Object::name("Font"));
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("Helvetica"));
    font.insert("Encoding", encoding);
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .resource("Font", "Lig", Object::Dict(font))
        .raw_content(b"BT /Lig 11 Tf 1 0 0 1 72 720 Tm <4465806e696e672074686520816f77> Tj ET");
    builder
        .save(dir.join("ligatures.pdf"))
        .to_string_lossy()
        .into_owned()
}

#[test]
fn ligature_queries_and_glyphs_match_the_same_word() {
    for query in ["flow", "\u{fb02}ow"] {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = ligature_fixture(dir.path());
        let result = run(dir.path(), &["redact", &src, "--find", query]).expect("redact ligature");
        assert_eq!(hits(&result), 1);
        let doc = Document::open(output(&result)).expect("open result");
        assert_eq!(words(&doc), ["De\u{fb01}ning", "the"]);
        assert_streams_omit(&doc, &[0x81, b'o', b'w']);
    }
}

#[test]
fn repeated_matches_count_a_word_once_and_join_matches_leave_the_previous_word() {
    for (text, query, expected) in [
        ("Mississippi river", "s", vec!["river"]),
        ("keep New York tail", r"\s+New\s+York", vec!["keep", "tail"]),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = fixture(dir.path(), text);
        let result = run(dir.path(), &["redact", &src, "--find", query]).expect("redact");
        assert_eq!(hits(&result), 1);
        let doc = Document::open(output(&result)).expect("output");
        assert_eq!(words(&doc), expected);
    }
}

#[test]
fn a_plain_space_in_the_pattern_matches_the_break_between_words() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "paid Acme Corp today");
    let result = run(dir.path(), &["redact", &src, "--find", "Acme Corp"]).expect("redact");
    let doc = Document::open(output(&result)).expect("output");
    assert_eq!(
        (hits(&result), words(&doc)),
        (1, vec!["paid".to_owned(), "today".to_owned()])
    );
}

#[test]
fn an_anchored_pattern_still_matches_one_whole_word() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "SSN 123-45-6789 and 123-45-67890");
    let result = run(
        dir.path(),
        &["redact", &src, "--find", r"^\d{3}-\d{2}-\d{4}$"],
    )
    .expect("redact");
    let doc = Document::open(output(&result)).expect("output");
    assert_eq!(
        (hits(&result), words(&doc)),
        (
            1,
            vec![
                "SSN".to_owned(),
                "and".to_owned(),
                "123-45-67890".to_owned()
            ]
        )
    );
}

#[test]
fn tj_spacing_and_multibyte_string_segments_preserve_kept_text_positions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder.page(612.0, 792.0).text(72.0, 72.0, "")
        .raw_content(b"BT /helv 12 Tf 2 Tc 5 Tw 80 Tz 1 0 0 1 72 690 Tm [(keep ) 25 (secret) -300 ( tail)] TJ ET");
    let src = builder
        .save(dir.path().join("spacing.pdf"))
        .to_string_lossy()
        .into_owned();
    let before = Document::open(&src).expect("before");
    let before = pdf_text::extract_page(&before, 0, TextFlags::WORDS)
        .expect("before words")
        .words();
    let result = run(dir.path(), &["redact", &src, "--find", "secret"]).expect("redact");
    assert_eq!(hits(&result), 1);
    let after = Document::open(output(&result)).expect("after");
    assert_eq!(words(&after), ["keep", "tail"]);
    let after = pdf_text::extract_page(&after, 0, TextFlags::WORDS)
        .expect("after words")
        .words();
    for kept in after {
        let original = before
            .iter()
            .find(|w| w.text == kept.text)
            .expect("same word");
        assert!((kept.rect.x0 - original.rect.x0).abs() < 0.5);
        assert!((kept.rect.y0 - original.rect.y0).abs() < 0.5);
    }
}

#[test]
fn form_redaction_removes_the_original_stream_instead_of_leaving_a_hidden_copy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut font = Dict::new();
    font.insert("Type", Object::name("Font"));
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("Helvetica"));
    let mut fonts = Dict::new();
    fonts.insert("F", font);
    let mut resources = Dict::new();
    resources.insert("Font", fonts);
    let mut form = Dict::new();
    form.insert("Type", Object::name("XObject"));
    form.insert("Subtype", Object::name("Form"));
    form.insert(
        "BBox",
        vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(300),
            Object::Integer(30),
        ],
    );
    form.insert("Resources", resources);
    let form = Stream::new(
        form,
        b"BT /F 11 Tf 1 0 0 1 0 15 Tm (secret neighbour) Tj ET".to_vec(),
    );
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .resource("XObject", "Fm", Object::Stream(form))
        .raw_content(b"q 1 0 0 1 72 650 cm /Fm Do Q q 1 0 0 1 72 600 cm /Fm Do Q");
    let mut doc = builder.build();
    let page = doc.page(0).expect("page");
    let parent = page.dict.get_ref(b"Parent").expect("parent");
    let mut parent_dict = doc
        .get(parent)
        .expect("parent object")
        .as_dict()
        .expect("parent dictionary")
        .clone();
    parent_dict.insert("Resources", page.resources);
    doc.set(parent, parent_dict);
    for (kind, resource) in [
        ("absent", None),
        ("null", Some(Object::Null)),
        ("explicit", page.dict.get(b"Resources").cloned()),
    ] {
        let mut dict = page.dict.clone();
        if let Some(resource) = resource {
            dict.insert("Resources", resource);
        } else {
            dict.remove(b"Resources");
        }
        doc.set(page.id, dict);
        let src = dir
            .path()
            .join(format!("{kind}.pdf"))
            .to_string_lossy()
            .into_owned();
        doc.save(&src, &pdf_core::SaveOptions::default())
            .expect("save inherited resources");
        assert_eq!(
            words(&Document::open(&src).expect("reopen fixture")),
            ["secret", "neighbour", "secret", "neighbour"],
            "{kind}"
        );
        let result = run(dir.path(), &["redact", &src, "--find", "secret"]).expect("redact forms");
        assert_eq!(hits(&result), 2, "{kind}");
        let doc = Document::open(output(&result)).expect("open");
        assert_eq!(words(&doc), ["neighbour", "neighbour"], "{kind}");
        assert_streams_omit(&doc, b"secret");
    }
}

#[test]
fn bad_regex_is_rejected_before_the_pdf_is_opened() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("not-a-pdf.pdf");
    fs::write(&src, b"not a PDF").expect("write");
    let error = run(
        dir.path(),
        &["redact", src.to_str().expect("utf8"), "--find", "["],
    )
    .expect_err("bad regex");
    assert!(
        error.envelope_text().contains("unterminated character set"),
        "{error}"
    );
}

#[test]
fn editing_replaces_the_matching_span_and_does_not_replace_other_case() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "old value OLD");
    let result = run(
        dir.path(),
        &["edit", "text", &src, "--find", "old", "--replace", "new"],
    )
    .expect("edit");
    assert_eq!(result["replacements"], 1);
    let doc = Document::open(output(&result)).expect("open");
    assert_eq!(words(&doc), ["new", "value", "OLD"]);
    assert_streams_omit(&doc, b"old value OLD");
}

#[test]
fn ruled_table_cells_are_written_in_row_and_column_order_with_csv_escaping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    let page = builder.page(612.0, 792.0);
    for x in [72.0, 192.0, 312.0] {
        page.line((x, 100.0), (x, 180.0), Paint::stroke([0.0; 3], 1.0));
    }
    for y in [100.0, 140.0, 180.0] {
        page.line((72.0, y), (312.0, y), Paint::stroke([0.0; 3], 1.0));
    }
    page.text(80.0, 125.0, "a,b")
        .text(200.0, 125.0, "quoted \"x\"")
        .text(80.0, 165.0, "3")
        .text(200.0, 165.0, "4");
    let src = builder
        .save(dir.path().join("table.pdf"))
        .to_string_lossy()
        .into_owned();
    let table_dir = dir.path().join("tables");
    let result = run(
        dir.path(),
        &[
            "convert",
            "tables",
            &src,
            "-o",
            table_dir.to_str().expect("path"),
        ],
    )
    .expect("tables");
    assert_eq!(result["tables"], 1);
    assert_eq!(
        fs::read(output(&result)).expect("csv"),
        b"\"a,b\",\"quoted \"\"x\"\"\"\r\n3,4\r\n"
    );
}

#[test]
fn redaction_removes_image_samples_and_covered_vector_content_not_just_their_appearance() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    let rgb = [12_u8, 34, 56].repeat(64 * 32);
    builder
        .page(612.0, 792.0)
        .image_rgb([72.0, 60.0, 200.0, 124.0], 64, 32, &rgb)
        .rect([83.0, 63.0, 90.0, 69.0], Paint::fill([1.0, 0.0, 0.0]))
        .text(80.0, 72.0, "secret")
        .link_uri([80.0, 61.0, 108.0, 74.0], "https://example.com/secret");
    let src = builder
        .save(dir.path().join("pixels.pdf"))
        .to_string_lossy()
        .into_owned();
    let result = run(dir.path(), &["redact", &src, "--find", "secret"]).expect("redact");
    let doc = Document::open(output(&result)).expect("open");
    assert_streams_omit(&doc, b"secret");
    let mut images = Vec::new();
    for id in doc.object_ids() {
        let object = doc.get(id).expect("object");
        if let Some(stream) = object.as_stream()
            && stream.dict.get_name(b"Subtype") == Some(b"Image")
        {
            images.push(doc.decode_stream(stream).expect("image samples").data);
        }
    }
    assert_eq!(
        images.len(),
        1,
        "the original image must not remain as a hidden copy"
    );
    assert_eq!(
        &images[0][(4 * 64 + 8) * 3..(4 * 64 + 8) * 3 + 3],
        &[255, 255, 255]
    );
    assert_eq!(
        &images[0][(16 * 64 + 32) * 3..(16 * 64 + 32) * 3 + 3],
        &[12, 34, 56]
    );
    let page = doc.page(0).expect("page");
    let ops = pdf_core::parse_content(&doc.page_content(&page).expect("contents")).expect("ops");
    assert!(
        !ops.iter()
            .any(|op| op.operator == b"re"
                && op.operands.first().and_then(Object::as_f64) == Some(83.0)),
        "covered vector survived"
    );
}

#[test]
fn hidden_text_and_marked_replacement_text_are_removed_with_the_visible_word() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    let hidden = builder.layer("private", false);
    let mut properties = Dict::new();
    properties.insert("ActualText", Object::string(b"secret".to_vec()));
    properties.insert("Alt", Object::string(b"secret".to_vec()));
    let page = builder.page(612.0, 792.0);
    page.begin_layer(hidden)
        .text(72.0, 72.0, "secret")
        .end_layer();
    page.resource("Properties", "Sensitive", Object::Dict(properties))
        .raw_content(b"/Span /Sensitive BDC")
        .text(72.0, 72.0, "secret")
        .raw_content(b"EMC")
        .text(72.0, 120.0, "unrelated");
    let src = builder
        .save(dir.path().join("tagged.pdf"))
        .to_string_lossy()
        .into_owned();
    let result = run(dir.path(), &["redact", &src, "--find", "secret"]).expect("redact");
    let doc = Document::open(output(&result)).expect("open");
    assert_eq!(words(&doc), ["unrelated"]);
    assert_streams_omit(&doc, b"secret");
}

#[test]
fn offset_crop_and_rotation_do_not_move_the_redaction_away_from_the_word() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(120.0, 150.0, "secret neighbour")
        .set_box("CropBox", [50.0, 100.0, 550.0, 700.0])
        .rotate(90);
    let src = builder
        .save(dir.path().join("crop.pdf"))
        .to_string_lossy()
        .into_owned();
    let result = run(dir.path(), &["redact", &src, "--find", "secret"]).expect("redact");
    let doc = Document::open(output(&result)).expect("open");
    assert_eq!(words(&doc), ["neighbour"]);
    assert_eq!(doc.page(0).expect("page").rotation(), 90);
    assert_streams_omit(&doc, b"secret");
}

#[test]
fn redact_receipts_do_not_leak_search_patterns_into_the_durable_job_record() {
    use goat_common::ledger::{Job, ledger_detail, record_job};

    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "unrelated");
    let secret = "agent-secret-7Qx";
    let result = run(dir.path(), &["redact", &src, "--find", secret]).expect("redact");
    assert_eq!(hits(&result), 0);
    let detail = Value::Object(ledger_detail(&result));
    record_job(
        dir.path(),
        &Job {
            verb: result["verb"].as_str().expect("verb"),
            status: "success",
            inputs: &result["inputs"],
            outputs: &result["outputs"],
            detail: &detail,
            message: None,
            duration_ms: 0,
        },
    )
    .expect("record job");
    let db = rusqlite::Connection::open(dir.path().join("ledger.db")).expect("ledger");
    let row: (String, String, String, Option<String>) = db
        .query_row(
            "SELECT inputs, outputs, detail, message FROM jobs WHERE verb = 'redact'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("stored redact job");
    assert!(
        !serde_json::to_string(&row)
            .expect("serialize record")
            .contains(secret)
    );
}

#[test]
fn field_redaction_clears_shared_values_reset_defaults_rich_text_and_all_appearances() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text_field("shared", [72.0, 70.0, 250.0, 95.0], "clear-me")
        .combo(
            "choice",
            [72.0, 120.0, 250.0, 145.0],
            &["other", "different"],
            "clear-me",
        )
        .text_field("safe", [72.0, 170.0, 250.0, 195.0], "unrelated");
    builder
        .page(612.0, 792.0)
        .text_field("shared", [72.0, 70.0, 250.0, 95.0], "clear-me");
    let mut doc = builder.build();
    let mut owners = std::collections::HashSet::new();
    for index in 0..2 {
        for widget in pdf_forms::page_widgets(&doc, index).expect("widgets") {
            let object = doc.get(widget).expect("widget");
            let dict = object.as_dict().expect("widget dictionary");
            if pdf_forms::field_full_name(&doc, dict).expect("name") == "safe" {
                continue;
            }
            let owner = dict.get_ref(b"Parent").unwrap_or(widget);
            if owners.insert(owner) {
                let mut field = doc
                    .get(owner)
                    .expect("field")
                    .as_dict()
                    .expect("field dictionary")
                    .clone();
                if field.get_name(b"FT") == Some(b"Ch") {
                    field.insert("Ff", field.get_i64(b"Ff").unwrap_or(0) | (1 << 18));
                }
                field.insert("DV", Object::string(b"clear-me".to_vec()));
                let rich = doc.add(Stream::new(Dict::new(), b"<body>clear-me</body>".to_vec()));
                field.insert("RV", rich);
                doc.set(owner, field);
            }
        }
    }
    let src = dir.path().join("fields.pdf").to_string_lossy().into_owned();
    doc.save(&src, &pdf_core::SaveOptions::default())
        .expect("save fields");
    let result = run(dir.path(), &["redact", &src, "--find", "clear-me"]).expect("redact fields");
    assert_eq!(result["field_redactions"], 3);
    assert_eq!(hits(&result), 3);
    let reopened = Document::open(output(&result)).expect("independently reopen");
    for index in 0..2 {
        for widget in pdf_forms::page_widgets(&reopened, index).expect("widgets") {
            let object = reopened.get(widget).expect("widget");
            let dict = object.as_dict().expect("widget dictionary");
            let name = pdf_forms::field_full_name(&reopened, dict).expect("name");
            let value = pdf_forms::field_value_text(&reopened, dict).expect("effective value");
            if name == "safe" {
                assert_eq!(value, "unrelated");
            } else {
                assert_eq!(value, "", "{name} has recoverable /V");
                for key in [b"DV".as_slice(), b"RV"] {
                    assert_eq!(
                        pdf_forms::inherited(&reopened, dict, key)
                            .expect("inherited reset/rich value"),
                        Object::Null,
                        "{name} can revive a redacted value"
                    );
                }
                let ap = reopened.resolve_key(dict, b"AP").expect("appearance");
                let normal = reopened
                    .resolve_key(ap.as_dict().expect("AP dictionary"), b"N")
                    .expect("normal appearance");
                assert!(
                    normal.as_stream().is_some(),
                    "every widget gets a rebuilt appearance"
                );
            }
        }
        let text = pdf_text::extract_page(&reopened, index, TextFlags::TEXT)
            .expect("displayed text")
            .text();
        assert!(!text.contains("clear-me"));
    }
    let exported = run(dir.path(), &["form", "export", output(&result)]).expect("export");
    let exported: Value =
        serde_json::from_slice(&fs::read(output(&exported)).expect("exported file"))
            .expect("exported JSON");
    assert_eq!(exported["shared"].as_str().unwrap_or(""), "");
    assert_eq!(exported["choice"].as_str().unwrap_or(""), "");
    assert_eq!(exported["safe"], "unrelated");
    assert_streams_omit(&reopened, b"clear-me");
}

#[test]
fn hidden_forms_and_inline_images_are_removed_where_the_visible_word_was_redacted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut font = Dict::new();
    font.insert("Type", Object::name("Font"));
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("Helvetica"));
    let mut fonts = Dict::new();
    fonts.insert("F", font);
    let mut resources = Dict::new();
    resources.insert("Font", fonts);
    let mut form = Dict::new();
    form.insert("Type", Object::name("XObject"));
    form.insert("Subtype", Object::name("Form"));
    form.insert(
        "BBox",
        vec![
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(300),
            Object::Integer(30),
        ],
    );
    form.insert("Resources", resources);
    let form = Stream::new(
        form,
        b"BT /F 11 Tf 1 0 0 1 0 15 Tm (secret neighbour) Tj ET".to_vec(),
    );
    let mut builder = PdfBuilder::new();
    let hidden = builder.layer("private", false);
    let page = builder.page(612.0, 792.0);
    page.resource("XObject", "HiddenForm", Object::Stream(form))
        .begin_layer(hidden)
        .raw_content(b"q 1 0 0 1 72 705 cm /HiddenForm Do Q")
        .raw_content(b"q 8 0 0 8 72 717 cm BI /W 1 /H 1 /CS /RGB /BPC 8 ID \x0c\x22\x38 EI Q")
        .end_layer()
        .text(72.0, 72.0, "secret")
        .text(72.0, 120.0, "unrelated");
    let src = builder
        .save(dir.path().join("hidden-resources.pdf"))
        .to_string_lossy()
        .into_owned();
    let result =
        run(dir.path(), &["redact", &src, "--find", "secret"]).expect("remove hidden resources");
    let reopened = Document::open(output(&result)).expect("reopen");
    assert_streams_omit(&reopened, b"secret");
    let mut neighbour_survives = false;
    for id in reopened.object_ids() {
        let object = reopened.get(id).expect("object");
        if let Some(stream) = object.as_stream() {
            assert_ne!(
                stream.dict.get_name(b"Subtype"),
                Some(b"Image".as_slice()),
                "covered hidden image must be removed"
            );
            let data = reopened.decode_stream(stream).expect("decoded stream").data;
            neighbour_survives |= data.windows(b"neighbour".len()).any(|s| s == b"neighbour");
            for op in pdf_core::parse_content(&data).expect("content") {
                assert_ne!(op.operator, b"BI", "inline samples remain recoverable");
            }
        }
    }
    assert!(neighbour_survives);
    assert!(words(&reopened).iter().any(|word| word == "unrelated"));
}

#[test]
fn exact_region_redaction_is_pinned_and_removes_only_the_selected_page_occurrence() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(120.0, 150.0, "repeated keep-one");
    builder
        .page(612.0, 792.0)
        .text(120.0, 150.0, "drop-only repeated keep-two")
        .set_box("CropBox", [50.0, 100.0, 550.0, 700.0])
        .rotate(90);
    let src = builder.save(dir.path().join("selected.pdf"));
    let before = fs::read(&src).expect("original bytes");
    let digest = goat_common::selection::sha256(&before);
    let original = Document::open(&src).expect("original PDF");
    let hit = pdf_text::extract_page(&original, 1, TextFlags::WORDS)
        .expect("page text")
        .words()
        .into_iter()
        .find(|word| word.text == "drop-only")
        .expect("selected occurrence")
        .rect;
    let region = format!("2:{},{},{},{}", hit.x0, hit.y0, hit.x1, hit.y1);
    let out = dir.path().join("candidate.pdf");
    let args = [
        "redact",
        src.to_str().expect("path"),
        "--region",
        &region,
        "--if-sha256",
        &digest,
        "-o",
        out.to_str().expect("path"),
    ];
    let preview = run(dir.path(), &[args.as_slice(), &["--dry-run"]].concat()).expect("preview");
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["outputs"], serde_json::json!([]));
    assert_eq!(preview["regions"][0]["page"], 2);
    assert_eq!(
        preview["regions"][0]["rect"],
        serde_json::json!([hit.x0, hit.y0, hit.x1, hit.y1])
    );
    // The preview counts what the run will take out: the nine glyphs of "drop-only".
    assert_eq!(preview["removed"]["glyphs"], 9);
    assert!(!out.exists(), "preview must not publish a candidate");
    let receipt = run(dir.path(), &args).expect("remove selected region");
    assert_eq!(receipt["source_sha256"], digest);
    let candidate = Document::open(&out).expect("independent reopen");
    assert_eq!(candidate.page_count().expect("pages"), 2);
    assert_eq!(words(&candidate), ["repeated", "keep-one"]);
    assert_eq!(
        pdf_text::extract_page(&candidate, 1, TextFlags::WORDS)
            .expect("page two")
            .words()
            .into_iter()
            .map(|w| w.text)
            .collect::<Vec<_>>(),
        ["repeated", "keep-two"]
    );
    assert_eq!(
        candidate.page(1).expect("page").crop_box(),
        original.page(1).expect("page").crop_box()
    );
    assert_eq!(candidate.page(1).expect("page").rotation(), 90);
    assert_streams_omit(&candidate, b"drop-only");
    assert_eq!(fs::read(&src).expect("untouched original"), before);
    let existing = fs::read(&out).expect("accepted candidate");
    run(dir.path(), &args).expect_err("must not overwrite an existing candidate");
    assert_eq!(fs::read(&out).expect("candidate retained"), existing);
}

#[test]
fn exact_region_redaction_rejects_stale_and_invalid_geometry_without_writing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "safe");
    let bytes = fs::read(&src).expect("source");
    let digest = goat_common::selection::sha256(&bytes);
    let out = dir.path().join("rejected.pdf");
    for region in [
        "0:1,2,3,4",
        "2:1,2,3,4",
        "1:10,10,5,20",
        "1:0,0,613,792",
        "1:0,0,1,2,3",
        "1:NaN,0,1,2",
    ] {
        run(
            dir.path(),
            &[
                "redact",
                &src,
                "--region",
                region,
                "--if-sha256",
                &digest,
                "-o",
                out.to_str().expect("path"),
            ],
        )
        .expect_err("invalid exact target must fail");
        assert!(!out.exists(), "{region}");
    }
    run(
        dir.path(),
        &[
            "redact",
            &src,
            "--region",
            "1:0,0,100,100",
            "--if-sha256",
            &"0".repeat(64),
            "-o",
            out.to_str().expect("path"),
        ],
    )
    .expect_err("changed source must fail");
    assert!(!out.exists());
    assert_eq!(fs::read(&src).expect("retained input"), bytes);
}

#[test]
fn rectangle_removal_deletes_image_samples_annotations_and_replies_not_just_a_cover() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder.page(200.0, 200.0).image_rgb(
        [20.0, 20.0, 120.0, 120.0],
        10,
        10,
        &[12, 34, 56].repeat(100),
    );
    let mut doc = builder.build();
    let mut note = Dict::new();
    note.insert("Type", Object::name("Annot"));
    note.insert("Subtype", Object::name("Text"));
    note.insert(
        "Rect",
        pdf_core::Rect::new(25.0, 165.0, 35.0, 175.0).to_object(),
    );
    note.insert("Contents", Object::text("remove-note-body"));
    let note = doc.add(note);
    let mut reply = Dict::new();
    reply.insert("Type", Object::name("Annot"));
    reply.insert("Subtype", Object::name("Text"));
    reply.insert(
        "Rect",
        pdf_core::Rect::new(150.0, 25.0, 170.0, 45.0).to_object(),
    );
    reply.insert("IRT", note);
    reply.insert("Contents", Object::text("remove-reply-body"));
    let reply = doc.add(reply);
    let mut page = doc.page(0).expect("page");
    page.dict.insert(
        "Annots",
        vec![Object::Reference(note), Object::Reference(reply)],
    );
    doc.set(page.id, page.dict);
    let src = dir.path().join("pixels.pdf");
    doc.save(&src, &pdf_core::SaveOptions::default())
        .expect("synthetic source");
    let digest = goat_common::selection::sha256(&fs::read(&src).expect("source"));
    let result = run(
        dir.path(),
        &[
            "redact",
            src.to_str().expect("path"),
            "--region",
            "1:20,20,70,70",
            "--if-sha256",
            &digest,
        ],
    )
    .expect("actual rectangle removal");
    let candidate = Document::open(output(&result)).expect("candidate");
    assert_streams_omit(&candidate, b"remove-note-body");
    assert_streams_omit(&candidate, b"remove-reply-body");
    let images: Vec<_> = candidate
        .object_ids()
        .into_iter()
        .filter_map(|id| {
            let object = candidate.get(id).expect("object");
            let stream = object.as_stream()?;
            (stream.dict.get_name(b"Subtype") == Some(b"Image")).then(|| {
                candidate
                    .decode_stream(stream)
                    .expect("actual image samples")
                    .data
            })
        })
        .collect();
    assert_eq!(images.len(), 1, "no retained original image copy");
    assert_eq!(
        &images[0][(2 * 10 + 2) * 3..(2 * 10 + 2) * 3 + 3],
        &[255, 255, 255]
    );
    assert_eq!(
        &images[0][(8 * 10 + 8) * 3..(8 * 10 + 8) * 3 + 3],
        &[12, 34, 56]
    );
}

#[test]
fn redaction_never_writes_over_its_input_or_an_existing_output() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "secret-value unrelated");
    let original = fs::read(&src).expect("source bytes");
    run(
        dir.path(),
        &["redact", &src, "--find", "secret-value", "-o", &src],
    )
    .expect_err("the only unredacted copy must survive");
    assert_eq!(fs::read(&src).expect("source after"), original);
    let existing = dir.path().join("existing.pdf");
    fs::write(&existing, b"earlier result").expect("existing output");
    let existing = existing.to_str().expect("path");
    run(
        dir.path(),
        &["redact", &src, "--find", "secret-value", "-o", existing],
    )
    .expect_err("an earlier output must survive");
    assert_eq!(
        fs::read(existing).expect("existing after"),
        b"earlier result"
    );
}

/// Raw objects for fixtures the builder cannot express, numbered from 1.
/// [`one_page`] starts the catalog, page tree, page and Helvetica as 1 to 4.
#[derive(Default)]
struct Raw(Vec<Vec<u8>>);

impl Raw {
    fn reserve(&mut self) -> usize {
        self.0.push(Vec::new());
        self.0.len()
    }

    fn set(&mut self, num: usize, body: &str) {
        self.0[num - 1] = body.as_bytes().to_vec();
    }

    fn add(&mut self, body: &str) -> usize {
        let num = self.reserve();
        self.set(num, body);
        num
    }

    fn stream(&mut self, dict: &str, data: &[u8]) -> usize {
        let num = self.reserve();
        let mut body = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.0[num - 1] = body;
        num
    }

    /// Writes a one-page 612 x 792 document with `page` and `catalog` entries
    /// added; returns its path and SHA-256.
    fn finish(&mut self, path: &Path, page: &str, catalog: &str) -> (String, String) {
        self.set(
            3,
            &format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] {page} >>"),
        );
        self.set(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        self.set(1, &format!("<< /Type /Catalog /Pages 2 0 R {catalog} >>"));
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::with_capacity(self.0.len());
        for (index, body) in self.0.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        let size = self.0.len() + 1;
        pdf.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );
        fs::write(path, &pdf).expect("raw fixture");
        (
            path.to_string_lossy().into_owned(),
            goat_common::selection::sha256(&pdf),
        )
    }
}

fn one_page() -> Raw {
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    pdf.add("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>");
    pdf
}

/// A page content stream that shows one line well away from every region.
const UNRELATED: &[u8] = b"BT /F1 12 Tf 100 740 Td (unrelated-visible-line) Tj ET";

fn redact_regions(
    dir: &Path,
    src: &str,
    digest: &str,
    regions: &[&str],
) -> Result<Map<String, Value>, GoatError> {
    let mut args = vec!["redact", src, "--if-sha256", digest];
    for region in regions {
        args.extend(["--region", region]);
    }
    run(dir, &args)
}

/// The operations of a page's first content stream, which redaction rewrites.
fn first_content(doc: &Document) -> Vec<pdf_core::Operation> {
    let page = doc.page(0).expect("page");
    let contents = doc.resolve_key(&page.dict, b"Contents").expect("contents");
    let first = contents
        .as_array()
        .map_or_else(|| contents.clone(), |parts| parts[0].clone());
    let stream = doc.resolve(&first).expect("content stream");
    let data = doc
        .decode_stream(stream.as_stream().expect("stream"))
        .expect("decode")
        .data;
    pdf_core::parse_content(&data).expect("parse content")
}

#[test]
fn region_removal_deletes_touched_widgets_with_their_captions_icons_and_options() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let content = pdf.stream("", UNRELATED);
    let icon = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >>",
        b"BT /F1 14 Tf 10 40 Td (SECRET-ICON-TEXT) Tj ET",
    );
    let button_look = pdf.stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /XObject << /Ic {icon} 0 R >> /Font << /F1 4 0 R >> >>"),
        b"q /Ic Do Q BT /F1 10 Tf 10 10 Td (SECRET-CAPTION) Tj ET",
    );
    let button = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Widget /FT /Btn /Ff 65536 /T (photo) /Rect [100 500 300 600] /P 3 0 R \
         /MK << /CA (SECRET-CAPTION) /I {icon} 0 R /TP 2 /BG [1 1 1] >> /DA (/Helv 10 Tf 0 g) /AP << /N {button_look} 0 R >> /F 4 >>"
    ));
    let list_look = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >>",
        b"/Tx BMC q BT /F1 12 Tf 4 80 Td (SECRET-OPTION-A) Tj 0 -14 Td (SECRET-OPTION-B) Tj ET Q EMC",
    );
    let list = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Widget /FT /Ch /T (diagnosis) /Rect [100 300 300 400] /P 3 0 R /MK << /BG [1 1 1] >> \
         /Opt [(SECRET-OPTION-A) (SECRET-OPTION-B)] /V (SECRET-OPTION-A) /DA (/Helv 12 Tf 0 g) /AP << /N {list_look} 0 R >> /F 4 >>"
    ));
    let (src, digest) = pdf.finish(
        &dir.path().join("widgets.pdf"),
        &format!("/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> >> /Annots [{button} 0 R {list} 0 R]"),
        &format!("/AcroForm << /Fields [{button} 0 R {list} 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 4 0 R >> >> >>"),
    );
    let result = redact_regions(
        dir.path(),
        &src,
        &digest,
        &["1:95,185,305,297", "1:95,385,305,497"],
    )
    .expect("remove both widgets");
    let candidate = Document::open(output(&result)).expect("candidate");
    let text = pdf_text::extract_page(&candidate, 0, TextFlags::TEXT)
        .expect("text")
        .text();
    assert_eq!(text.trim(), "unrelated-visible-line");
    assert_streams_omit(&candidate, b"SECRET");
    // What shows in each region is the fill, not a widget drawn over it.
    let page = candidate.page(0).expect("page");
    let pixels = pdf_render::render_page(&candidate, &page, &pdf_render::RenderOptions::default())
        .expect("render");
    for (x, y) in [(200, 242), (200, 442)] {
        assert_eq!(pixels.pixel(x, y), Some([0, 0, 0, 255]), "({x}, {y})");
    }
    assert!(
        pdf_forms::page_widgets(&candidate, 0)
            .expect("widgets")
            .is_empty()
    );
    assert_eq!(result["fields"], serde_json::json!(["diagnosis", "photo"]));
    assert_eq!(result["removed"]["widgets"], 2);
}

#[test]
fn removed_glyphs_leave_one_displacement_instead_of_their_widths() {
    // WILLIAMS in Helvetica: W I L L I A M S advance 944 + 278 + 556 + 556 + 278 + 667 + 833 + 667.
    let letters = [
        ("W", 944.0),
        ("I", 278.0),
        ("L", 556.0),
        ("L", 556.0),
        ("I", 278.0),
        ("A", 667.0),
        ("M", 833.0),
        ("S", 667.0),
    ];
    let total: f64 = letters.iter().map(|(_, width)| width).sum();
    let one_show = "BT /F1 14 Tf 72 700 Td (Signed by WILLIAMS on 3 May.) Tj ET".to_owned();
    let per_glyph = format!(
        "BT /F1 14 Tf 72 700 Td (Signed by ) Tj {} ( on 3 May.) Tj ET",
        letters
            .iter()
            .map(|(letter, _)| format!("({letter}) Tj"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let positioned = format!(
        "BT /F1 14 Tf 72 700 Td (Signed by ) Tj 66.15 0 Td {} ( on 3 May.) Tj ET",
        letters
            .iter()
            .map(|(letter, width)| format!("({letter}) Tj {} 0 Td", width * 14.0 / 1000.0))
            .collect::<Vec<_>>()
            .join(" ")
    );
    for (layout, content) in [
        ("one show", one_show),
        ("a show per glyph", per_glyph),
        ("a move per glyph", positioned),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        let stream = pdf.stream("", content.as_bytes());
        let (src, digest) = pdf.finish(
            &dir.path().join("signed.pdf"),
            &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
            "",
        );
        let before =
            pdf_text::extract_page(&Document::open(&src).expect("source"), 0, TextFlags::WORDS)
                .expect("words")
                .words();
        let name = before
            .iter()
            .find(|word| word.text == "WILLIAMS")
            .expect("the name")
            .rect;
        let region = format!("1:{},{},{},{}", name.x0, name.y0, name.x1, name.y1);
        let result = redact_regions(dir.path(), &src, &digest, &[&region]).expect(layout);
        let candidate = Document::open(output(&result)).expect("candidate");
        let after = pdf_text::extract_page(&candidate, 0, TextFlags::WORDS)
            .expect("words")
            .words();
        let kept: Vec<_> = before
            .iter()
            .filter(|word| word.text != "WILLIAMS")
            .collect();
        assert_eq!(after.len(), kept.len(), "{layout}");
        for (word, old) in after.iter().zip(kept) {
            assert_eq!(word.text, old.text, "{layout}");
            for (new, old) in [
                (word.rect.x0, old.rect.x0),
                (word.rect.y0, old.rect.y0),
                (word.rect.x1, old.rect.x1),
                (word.rect.y1, old.rect.y1),
            ] {
                assert!((new - old).abs() < 1e-3, "{layout}: {} moved", word.text);
            }
        }
        let ops = first_content(&candidate);
        let adjustments: Vec<f64> = ops
            .iter()
            .filter(|op| op.operator == b"TJ")
            .flat_map(|op| {
                op.operands[0]
                    .as_array()
                    .expect("TJ array")
                    .iter()
                    .filter_map(Object::as_f64)
            })
            .collect();
        let moves: Vec<f64> = ops
            .iter()
            .filter(|op| op.operator == b"Td")
            .map(|op| op.operands[0].as_f64().expect("Td x"))
            .collect();
        if layout == "a move per glyph" {
            // The line start, the move to the name, then one move past all of it.
            assert!(adjustments.is_empty(), "{layout}: {adjustments:?}");
            assert_eq!(moves.len(), 3, "{layout}: {moves:?}");
            assert!((moves[2] - total * 14.0 / 1000.0).abs() < 1e-9, "{moves:?}");
        } else {
            assert_eq!(adjustments, [-total], "{layout}");
            assert_eq!(moves.len(), 1, "{layout}: {moves:?}");
        }
        assert_eq!(result["removed"]["glyphs"], 8, "{layout}");
    }
}

#[test]
fn annotations_and_widgets_with_indirect_rectangles_are_listed_and_removed_where_they_show() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let content = pdf.stream("", UNRELATED);
    let note_rect = pdf.add("[100 500 300 600]");
    let note_look = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >>",
        b"1 1 0.8 rg 0 0 200 100 re f 0 g BT /F1 14 Tf 10 40 Td (SECRET-FREETEXT) Tj ET",
    );
    let note = pdf.add(&format!(
        "<< /Type /Annot /Subtype /FreeText /Rect {note_rect} 0 R /Contents (SECRET-FREETEXT) \
         /DA (/Helv 14 Tf 0 g) /AP << /N {note_look} 0 R >> /F 4 /P 3 0 R >>"
    ));
    let field_rect = pdf.add("[100 200 300 230]");
    let field_look = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 200 30] /Resources << /Font << /F1 4 0 R >> >>",
        b"/Tx BMC 1 1 1 rg 0 0 200 30 re f q BT 0 g /F1 12 Tf 4 10 Td (SECRET-FIELD-VALUE) Tj ET Q EMC",
    );
    let field = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Widget /FT /Tx /T (ssn) /V (SECRET-FIELD-VALUE) /Rect {field_rect} 0 R /P 3 0 R \
         /DA (/Helv 12 Tf 0 g) /AP << /N {field_look} 0 R >> /F 4 >>"
    ));
    let (src, digest) = pdf.finish(
        &dir.path().join("indirect.pdf"),
        &format!("/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> >> /Annots [{note} 0 R {field} 0 R]"),
        &format!("/AcroForm << /Fields [{field} 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 4 0 R >> >> >>"),
    );
    let listed = run(dir.path(), &["annotate", "list", &src]).expect("annotation list");
    assert_eq!(
        listed["annotations"][0]["rect"],
        serde_json::json!([100.0, 192.0, 300.0, 292.0])
    );
    let fields = run(dir.path(), &["form", "list", &src]).expect("field list");
    assert_eq!(
        fields["fields"][0]["rect"],
        serde_json::json!([100.0, 562.0, 300.0, 592.0])
    );
    let result = redact_regions(
        dir.path(),
        &src,
        &digest,
        &["1:95,187,305,297", "1:95,557,305,597"],
    )
    .expect("remove both");
    assert_eq!(result["removed"]["annotations"], 1);
    assert_eq!(result["removed"]["widgets"], 1);
    assert_eq!(result["fields"], serde_json::json!(["ssn"]));
    let out = output(&result);
    assert_eq!(
        run(dir.path(), &["annotate", "list", out]).expect("list")["count"],
        0
    );
    assert_eq!(
        run(dir.path(), &["form", "list", out]).expect("fields")["field_count"],
        0
    );
    assert_streams_omit(&Document::open(out).expect("candidate"), b"SECRET");
}

#[test]
fn a_no_rotate_note_is_removed_where_annotate_list_shows_it_on_a_rotated_page() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let content = pdf.stream("", UNRELATED);
    let look = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 40 20] /Resources << /Font << /F1 4 0 R >> >>",
        b"1 1 0 rg 0 0 40 20 re f BT /F1 8 Tf 2 6 Td (NOTE) Tj ET",
    );
    // NoZoom and NoRotate: viewers keep the icon upright at the rectangle's top-left corner.
    let note = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Text /Rect [300 400 340 420] /F 28 /Contents (SECRET-NOTE-BODY) \
         /AP << /N {look} 0 R >> /P 3 0 R >>"
    ));
    let (src, digest) = pdf.finish(
        &dir.path().join("rotated.pdf"),
        &format!("/Rotate 90 /Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> >> /Annots [{note} 0 R]"),
        "",
    );
    let listed = run(dir.path(), &["annotate", "list", &src]).expect("list");
    let rect: Vec<f64> = listed["annotations"][0]["rect"]
        .as_array()
        .expect("rect")
        .iter()
        .map(|n| n.as_f64().expect("number"))
        .collect();
    let region = format!("1:{},{},{},{}", rect[0], rect[1], rect[2], rect[3]);
    let result = redact_regions(dir.path(), &src, &digest, &[&region]).expect("remove the note");
    assert_streams_omit(
        &Document::open(output(&result)).expect("candidate"),
        b"SECRET-NOTE-BODY",
    );
    assert_eq!(result["removed"]["annotations"], 1);
    assert_eq!(result["annotations"][0]["type"], "Text");
    assert_eq!(result["annotations"][0]["reason"], "region");
}

#[test]
fn alternate_and_actual_text_go_with_the_image_and_form_text_they_describe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let root = pdf.reserve();
    let figure = pdf.reserve();
    let image = pdf.stream(
        "/Type /XObject /Subtype /Image /Width 8 /Height 8 /BitsPerComponent 8 /ColorSpace /DeviceRGB",
        &[10, 20, 30].repeat(64),
    );
    let form = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >>",
        b"BT /F1 24 Tf 100 320 Td (masked-glyphs) Tj ET",
    );
    let mut content = b"/Figure << /MCID 0 /Alt (SECRET-ALT-INLINE) >> BDC q 200 0 0 100 100 500 cm /Im1 Do Q EMC \
        /Span << /ActualText (SECRET-ACTUALTEXT) >> BDC /Fm1 Do EMC "
        .to_vec();
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    let tree = pdf.add(&format!("<< /Nums [0 [{figure} 0 R]] >>"));
    pdf.set(
        figure,
        &format!("<< /Type /StructElem /S /Figure /P {root} 0 R /Pg 3 0 R /K 0 /Alt (SECRET-ALT-STRUCT) >>"),
    );
    pdf.set(
        root,
        &format!("<< /Type /StructTreeRoot /K [{figure} 0 R] /ParentTree {tree} 0 R >>"),
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("tagged.pdf"),
        &format!("/Contents {content} 0 R /StructParents 0 /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 {image} 0 R /Fm1 {form} 0 R >> >>"),
        &format!("/StructTreeRoot {root} 0 R /MarkInfo << /Marked true >>"),
    );
    let result = redact_regions(
        dir.path(),
        &src,
        &digest,
        &["1:90,180,310,300", "1:90,440,320,490"],
    )
    .expect("remove the figure and the form text");
    let candidate = Document::open(output(&result)).expect("candidate");
    assert_streams_omit(&candidate, b"SECRET-ALT");
    assert_streams_omit(&candidate, b"SECRET-ACTUALTEXT");
    assert_eq!(
        pdf_text::extract_page(&candidate, 0, TextFlags::TEXT)
            .expect("text")
            .text()
            .trim(),
        "unrelated-visible-line"
    );
    assert_eq!(result["removed"]["images"], 1);
    assert_eq!(result["removed"]["glyphs"], "masked-glyphs".len());
}

#[test]
fn redaction_drops_the_thumbnail_of_the_page_it_rewrites() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let mut content = b"BT /F1 24 Tf 100 520 Td (SECRET-PAGE-TEXT) Tj ET ".to_vec();
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    let thumb = pdf.stream(
        "/Width 4 /Height 4 /BitsPerComponent 8 /ColorSpace /DeviceRGB",
        &[0x5E, 0xC2, 0xE7].repeat(16),
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("thumb.pdf"),
        &format!(
            "/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> >> /Thumb {thumb} 0 R"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:90,240,400,290"]).expect("redact");
    let candidate = Document::open(output(&result)).expect("candidate");
    assert!(
        candidate
            .page(0)
            .expect("page")
            .dict
            .get(b"Thumb")
            .is_none()
    );
    assert_streams_omit(&candidate, &[0x5E, 0xC2, 0xE7]);
}

#[test]
fn redaction_refuses_a_dangling_symlink_at_the_output_without_following_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "secret-value unrelated");
    let link = dir.path().join("redacted.pdf");
    let target = dir
        .path()
        .join("elsewhere")
        .join("deep")
        .join("planted.pdf");
    std::os::unix::fs::symlink(&target, &link).expect("dangling link");
    run(
        dir.path(),
        &[
            "redact",
            &src,
            "--find",
            "secret-value",
            "-o",
            link.to_str().expect("path"),
        ],
    )
    .expect_err("an existing name, even a dangling link, is never replaced or followed");
    assert!(!dir.path().join("elsewhere").exists());
    assert!(
        fs::symlink_metadata(&link)
            .expect("the link stays")
            .file_type()
            .is_symlink()
    );
    let names: Vec<_> = fs::read_dir(dir.path())
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names.len(), 2, "no temporary file is left: {names:?}");
}

#[test]
fn receipts_count_what_was_removed_and_previews_list_the_threads_to_delete() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder.page(200.0, 200.0).text(20.0, 100.0, "keep");
    let mut doc = builder.build();
    let mut note = Dict::new();
    note.insert("Type", Object::name("Annot"));
    note.insert("Subtype", Object::name("Text"));
    note.insert(
        "Rect",
        pdf_core::Rect::new(25.0, 165.0, 35.0, 175.0).to_object(),
    );
    note.insert("Contents", Object::text("remove-note-body"));
    let note = doc.add(note);
    let mut reply = Dict::new();
    reply.insert("Type", Object::name("Annot"));
    reply.insert("Subtype", Object::name("Text"));
    reply.insert(
        "Rect",
        pdf_core::Rect::new(150.0, 25.0, 170.0, 45.0).to_object(),
    );
    reply.insert("IRT", note);
    reply.insert("Contents", Object::text("remove-reply-body"));
    let reply = doc.add(reply);
    let mut page = doc.page(0).expect("page");
    page.dict.insert(
        "Annots",
        vec![Object::Reference(note), Object::Reference(reply)],
    );
    doc.set(page.id, page.dict);
    let src = dir.path().join("thread.pdf");
    doc.save(&src, &pdf_core::SaveOptions::default())
        .expect("synthetic source");
    let digest = goat_common::selection::sha256(&fs::read(&src).expect("source"));
    let out = dir.path().join("candidate.pdf");
    let args = [
        "redact",
        src.to_str().expect("path"),
        "--region",
        "1:20,20,40,40",
        "--region",
        "1:100,100,120,120",
        "--if-sha256",
        &digest,
        "-o",
        out.to_str().expect("path"),
    ];
    let preview = run(dir.path(), &[args.as_slice(), &["--dry-run"]].concat()).expect("preview");
    assert!(!out.exists(), "a preview writes nothing");
    assert_eq!(
        preview["removed"],
        serde_json::json!({"glyphs":0,"images":0,"paths":0,"annotations":2,"widgets":0})
    );
    assert_eq!(
        preview["annotations"],
        serde_json::json!([
            {"page":1,"type":"Text","rect":[25.0,25.0,35.0,35.0],"object":note.num,"reason":"region","parent":null},
            {"page":1,"type":"Text","rect":[150.0,155.0,170.0,175.0],"object":reply.num,"reason":"reply","parent":note.num},
        ])
    );
    assert_eq!(preview["regions"][0]["removed"]["annotations"], 1);
    assert_eq!(
        preview["regions"][1]["removed"],
        serde_json::json!({"glyphs":0,"images":0,"paths":0,"annotations":0,"widgets":0})
    );
    assert!(
        preview["warnings"]
            .as_array()
            .expect("warnings")
            .contains(&Value::from("Region 1:100,100,120,120 removed nothing.")),
        "{}",
        preview["warnings"]
    );
    let receipt = run(dir.path(), &args).expect("remove");
    assert_eq!(receipt["removed"], preview["removed"]);
    assert_eq!(receipt["annotations"], preview["annotations"]);
    assert_streams_omit(
        &Document::open(&out).expect("candidate"),
        b"remove-reply-body",
    );
}

#[test]
fn a_candidate_that_still_shows_matched_text_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let content = pdf.stream("", UNRELATED);
    // Find mode clears text and combo box values; a list box keeps showing its option.
    let look = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 200 100] /Resources << /Font << /F1 4 0 R >> >>",
        b"/Tx BMC q BT /F1 12 Tf 4 80 Td (SECRET-OPTION-A) Tj ET Q EMC",
    );
    let list = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Widget /FT /Ch /T (diagnosis) /Rect [100 300 300 400] /P 3 0 R \
         /Opt [(SECRET-OPTION-A) (other)] /V (SECRET-OPTION-A) /DA (/Helv 12 Tf 0 g) /AP << /N {look} 0 R >> /F 4 >>"
    ));
    let (src, _) = pdf.finish(
        &dir.path().join("list.pdf"),
        &format!("/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> >> /Annots [{list} 0 R]"),
        &format!("/AcroForm << /Fields [{list} 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 4 0 R >> >> >>"),
    );
    let out = dir.path().join("candidate.pdf");
    let error = run(
        dir.path(),
        &[
            "redact",
            &src,
            "--find",
            "SECRET-OPTION-A",
            "-o",
            out.to_str().expect("path"),
        ],
    )
    .expect_err("the list box still shows the match");
    assert!(
        error
            .to_string()
            .contains("redaction check failed: text still shows inside a selected region"),
        "{error}"
    );
    assert!(!out.exists());
}

#[test]
fn soft_mask_groups_lose_the_text_a_region_covers_and_keep_masking_elsewhere() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let group = "/Type /XObject /Subtype /Form /BBox [0 0 612 792] \
        /Group << /S /Transparency /CS /DeviceGray >> /Resources << /Font << /F1 4 0 R >> >>";
    let used = pdf.stream(
        group,
        b"1 g 0 0 612 792 re f 0 g BT /F1 24 Tf 100 520 Td (SECRET-SMASK) Tj ET",
    );
    let unused = pdf.stream(group, b"BT /F1 24 Tf 100 520 Td (SECRET-UNUSED) Tj ET");
    let mut content = b"q /GS1 gs 0 0 1 rg 0 0 612 792 re f Q q /GS2 gs Q ".to_vec();
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    let (src, digest) = pdf.finish(
        &dir.path().join("masked.pdf"),
        &format!(
            "/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> /ExtGState << \
             /GS1 << /SMask << /S /Luminosity /G {used} 0 R >> >> \
             /GS2 << /SMask << /S /Luminosity /G {unused} 0 R >> >> >> >>"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:90,240,320,290"]).expect("redact");
    let candidate = Document::open(output(&result)).expect("candidate");
    assert_streams_omit(&candidate, b"SECRET-SMASK");
    assert_streams_omit(&candidate, b"SECRET-UNUSED");
    assert_eq!(result["removed"]["glyphs"], "SECRET-SMASK".len());
    // Outside the region the blue fill still shows through the white of the mask.
    let page = candidate.page(0).expect("page");
    let pixels = pdf_render::render_page(&candidate, &page, &pdf_render::RenderOptions::default())
        .expect("render");
    assert_eq!(pixels.pixel(50, 50), Some([0, 0, 255, 255]));
}

/// A tiling pattern that draws text, a function-based shading, and an axial one.
fn paints(pdf: &mut Raw) -> String {
    let pattern = pdf.stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 100 50] \
         /XStep 100 /YStep 50 /Resources << /Font << /F1 4 0 R >> >>",
        b"BT /F1 10 Tf 2 20 Td (SECRET-PATTERN) Tj ET",
    );
    let samples = pdf.stream(
        "/FunctionType 0 /Domain [0 1 0 1] /Range [0 1 0 1 0 1] /Size [2 2] /BitsPerSample 8",
        &[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0],
    );
    let picture = pdf.add(&format!(
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Domain [0 1 0 1] /Matrix [200 0 0 100 100 300] /Function {samples} 0 R >>"
    ));
    let gradient = pdf.add(
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 612 0] \
         /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>",
    );
    format!(
        "/Font << /F1 4 0 R >> /Pattern << /P1 {pattern} 0 R >> /Shading << /Sh1 {picture} 0 R /Sh2 {gradient} 0 R >>"
    )
}

#[test]
fn patterns_and_shadings_a_region_covers_go_with_their_resources() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let resources = paints(&mut pdf);
    // A gradient across the page, a pattern fill and a picture shading inside the regions.
    let mut content = b"q /Sh2 sh Q q /Pattern cs /P1 scn 100 500 200 100 re f Q \
        q 100 300 200 100 re W n /Sh1 sh Q "
        .to_vec();
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    let (src, digest) = pdf.finish(
        &dir.path().join("paints.pdf"),
        &format!("/Contents {content} 0 R /Resources << {resources} >>"),
        "",
    );
    let result = redact_regions(
        dir.path(),
        &src,
        &digest,
        &["1:95,187,305,297", "1:95,387,305,497"],
    )
    .expect("a covered pattern fill and shading are removed");
    let candidate = Document::open(output(&result)).expect("candidate");
    assert_streams_omit(&candidate, b"SECRET-PATTERN");
    let shading_types: Vec<i64> = candidate
        .object_ids()
        .into_iter()
        .filter_map(|id| {
            candidate
                .get(id)
                .expect("object")
                .as_dict()
                .and_then(|dict| dict.get_i64(b"ShadingType"))
        })
        .collect();
    assert_eq!(
        shading_types,
        [2],
        "only the gradient that crosses a region edge stays"
    );
}

#[test]
fn paints_a_region_edge_cannot_cut_fail_closed_without_writing() {
    for (what, paint) in [
        ("a tiling pattern", "/Pattern cs /P1 scn 0 0 612 792 re f"),
        ("a function-based or mesh shading", "/Sh1 sh"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        let resources = paints(&mut pdf);
        let content = pdf.stream("", format!("q {paint} Q").as_bytes());
        let (src, digest) = pdf.finish(
            &dir.path().join("paints.pdf"),
            &format!("/Contents {content} 0 R /Resources << {resources} >>"),
            "",
        );
        // The region takes the left half of the picture shading's domain and of the page fill.
        let error = redact_regions(dir.path(), &src, &digest, &["1:95,387,200,497"])
            .expect_err("a paint partly inside the region cannot be cut");
        assert!(error.to_string().contains(what), "{what}: {error}");
        assert_eq!(
            fs::read_dir(dir.path()).expect("list").count(),
            1,
            "{what}: nothing written"
        );
    }
}
