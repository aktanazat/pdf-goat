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

/// A 400 by 400 picture with the grain a scanned page has, so nothing codes it for free.
fn grain() -> Vec<u8> {
    let mut state = 7u32;
    (0..400 * 400)
        .flat_map(|at| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let ink = (at / 400 / 12) % 3 == 0 && (at % 400 / 7) % 2 == 0;
            let level = if ink { 60 } else { 200 } + (state >> 28) as u8;
            [level, level - 10, level - 30]
        })
        .collect()
}

/// Redacts `region` (points of a 200 by 200 page) of the one image `image` draws over it all;
/// the images of the result, and the sizes of both files.
fn cut(image: Stream, region: &str) -> (Vec<Stream>, Document, [u64; 2]) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(200.0, 200.0)
        .image_xobject([0.0, 0.0, 200.0, 200.0], image);
    let source = builder.save(dir.path().join("scan.pdf"));
    let digest = goat_common::selection::sha256(&fs::read(&source).expect("source"));
    let source = source.to_string_lossy();
    let region = format!("1:{region}");
    let args = [
        "redact",
        &source,
        "--region",
        &region,
        "--if-sha256",
        &digest,
    ];
    let result = run(dir.path(), &args).expect("redact");
    assert_eq!(result["removed"]["images"], 1);
    let sizes = [&*source, output(&result)].map(|path| fs::metadata(path).expect("file").len());
    let doc = Document::open(output(&result)).expect("open");
    let images = doc
        .object_ids()
        .into_iter()
        .filter_map(|id| doc.get(id).ok()?.as_stream().cloned())
        .filter(|stream| stream.dict.get_name(b"Subtype") == Some(b"Image"))
        .collect();
    (images, doc, sizes)
}

fn jpeg_scan(rgb: &[u8], quality: u8) -> Stream {
    let color = pdf_codec::JpegColor::Rgb;
    let jpeg = pdf_codec::encode_jpeg(rgb, 400, 400, color, quality, None).expect("encode");
    let mut dict = Dict::new();
    dict.insert("Subtype", Object::name("Image"));
    dict.insert("Width", 400);
    dict.insert("Height", 400);
    dict.insert("BitsPerComponent", 8);
    dict.insert("ColorSpace", Object::name("DeviceRGB"));
    dict.insert("Filter", Object::name("DCTDecode"));
    Stream::new(dict, jpeg)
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
    // A preview refuses the output its run would refuse, and creates nothing on the way.
    let refused = run(dir.path(), &[args.as_slice(), &["--dry-run"]].concat())
        .expect_err("the run it previews would be refused");
    assert!(refused.to_string().contains("File exists"), "{refused}");
    let unmade = dir.path().join("unmade");
    let nested = unmade.join("candidate.pdf");
    let mut fresh = args;
    fresh[7] = nested.to_str().expect("path");
    run(dir.path(), &[fresh.as_slice(), &["--dry-run"]].concat()).expect("a new output");
    assert!(!unmade.exists(), "a preview creates no directory");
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
        self.finish_pages(path, &[3], catalog)
    }

    /// Writes a document whose pages are the objects `pages`, already set, with `catalog`
    /// entries added; returns its path and SHA-256.
    fn finish_pages(&mut self, path: &Path, pages: &[usize], catalog: &str) -> (String, String) {
        let kids: Vec<String> = pages.iter().map(|page| format!("{page} 0 R")).collect();
        self.set(
            2,
            &format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                pages.len()
            ),
        );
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
    let pixels = pdf_render::render_page(
        &candidate,
        &pdf_interp::Interpreter::new(),
        &page,
        &pdf_render::RenderOptions::default(),
    )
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
    let pixels = pdf_render::render_page(
        &candidate,
        &pdf_interp::Interpreter::new(),
        &page,
        &pdf_render::RenderOptions::default(),
    )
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

/// A region in the `search` frame (y down from the top of a 792 pt page) as
/// PDF user space.
fn user_space(x0: f64, top: f64, x1: f64, bottom: f64) -> (f64, f64, f64, f64) {
    (x0, 792.0 - bottom, x1, 792.0 - top)
}

/// Every point the path operators of `ops` name, with `re` corners, in the
/// space they are written in.
fn path_points(ops: &[pdf_core::Operation]) -> Vec<(f64, f64)> {
    let mut points = Vec::new();
    for op in ops {
        let n: Vec<f64> = op.operands.iter().filter_map(Object::as_f64).collect();
        match op.operator.as_slice() {
            b"m" | b"l" | b"c" | b"v" | b"y" => {
                points.extend(n.chunks(2).map(|pair| (pair[0], pair[1])));
            }
            b"re" => {
                let [x, y, w, h] = n[..] else {
                    panic!("re takes four numbers")
                };
                points.extend([(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
            }
            _ => {}
        }
    }
    points
}

fn strictly_inside(point: (f64, f64), region: (f64, f64, f64, f64)) -> bool {
    point.0 > region.0 && point.0 < region.2 && point.1 > region.1 && point.1 < region.3
}

#[test]
fn paths_in_a_region_are_cut_at_its_edges_whatever_the_order_of_the_regions() {
    // A stroked polyline and a fill crossing the first region's left and right edges, a
    // signature stroked wholly inside the second (its box plus 10 pt is the region), and a
    // mark inside the fourth region that the third one also overlaps.
    let content = b"q 0 0 0 RG 3 w 1 J 1 j 100 520 m 130 580 l 160 505 l 190 590 l 220 510 l \
        250 585 l 280 515 l 300 560 l S Q \
        q 0 0 0.6 rg 110 450 m 290 450 l 290 470 l 110 470 l h f Q \
        q 0 0 0 RG 2 w 150 640 m 170 680 l 190 620 l 210 675 l 230 625 l 250 660 l S Q \
        q 0.6 0 0 rg 180 300 m 290 300 l 290 360 l 180 360 l h f Q ";
    let regions = [
        "1:120,192,280,352",
        "1:140,102,260,182",
        "1:100,422,200,502",
        "1:150,422,300,502",
    ];
    let boxes = [
        user_space(120.0, 192.0, 280.0, 352.0),
        user_space(140.0, 102.0, 260.0, 182.0),
        user_space(100.0, 422.0, 200.0, 502.0),
        user_space(150.0, 422.0, 300.0, 502.0),
    ];
    let mut written = Vec::new();
    for order in [[0, 1, 2, 3], [3, 2, 1, 0]] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        let mut data = content.to_vec();
        data.extend_from_slice(UNRELATED);
        let stream = pdf.stream("", &data);
        let (src, digest) = pdf.finish(
            &dir.path().join("paths.pdf"),
            &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
            "",
        );
        let selected: Vec<&str> = order.iter().map(|&index| regions[index]).collect();
        let result = redact_regions(dir.path(), &src, &digest, &selected).expect("redact");
        assert_eq!(result["removed"]["paths"], 4, "{order:?}");
        let candidate = Document::open(output(&result)).expect("candidate");
        let ops = first_content(&candidate);
        let points = path_points(&ops);
        for region in boxes {
            assert!(
                points.iter().all(|point| !strictly_inside(*point, region)),
                "{order:?}: a path point inside {region:?}"
            );
        }
        // What lies outside stays: the polyline's ends and the fill's sides.
        for kept in [
            (100.0, 520.0),
            (300.0, 560.0),
            (110.0, 450.0),
            (290.0, 470.0),
        ] {
            assert!(points.contains(&kept), "{order:?}: {kept:?} lost");
        }
        let page = candidate.page(0).expect("page");
        let pixels = pdf_render::render_page(
            &candidate,
            &pdf_interp::Interpreter::new(),
            &page,
            &pdf_render::RenderOptions::default(),
        )
        .expect("render");
        // On the polyline's kept start (x 105, y 530) and the fill's kept side (x 112, y 460).
        assert_eq!(pixels.pixel(105, 262), Some([0, 0, 0, 255]), "{order:?}");
        assert_eq!(pixels.pixel(112, 332), Some([0, 0, 153, 255]), "{order:?}");
        written.push(ops);
    }
    assert_eq!(
        written[0], written[1],
        "the cut does not depend on region order"
    );
}

#[test]
fn a_cut_dashed_line_keeps_its_dashes_where_they_were() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let mut data = b"q 0 0 0 RG 2 w [6 4] 1 d 50 400 m 400 400 l S Q ".to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, digest) = pdf.finish(
        &dir.path().join("dashed.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:150,382,250,402"]).expect("redact");
    assert_eq!(result["removed"]["paths"], 1);
    let candidate = Document::open(output(&result)).expect("candidate");
    let region = user_space(150.0, 382.0, 250.0, 402.0);
    // No kept piece of the line runs through the region, not just no vertex in it.
    let mut start = None;
    for op in first_content(&candidate) {
        let numbers: Vec<f64> = op.operands.iter().filter_map(Object::as_f64).collect();
        match (op.operator.as_slice(), numbers.as_slice()) {
            (b"m", &[x, y]) => start = Some((x, y)),
            (b"l", &[x, y]) => {
                let (x0, y0) = start.expect("a segment start");
                for step in 0..=100 {
                    let t = f64::from(step) / 100.0;
                    let point = (x0 + (x - x0) * t, y0 + (y - y0) * t);
                    assert!(!strictly_inside(point, region), "{point:?} is drawn");
                }
                start = Some((x, y));
            }
            _ => {}
        }
    }
    let render = |doc: &Document| {
        let page = doc.page(0).expect("page");
        pdf_render::render_page(
            doc,
            &pdf_interp::Interpreter::new(),
            &page,
            &pdf_render::RenderOptions::default(),
        )
        .expect("render")
    };
    let (before, after) = (
        render(&Document::open(&src).expect("source")),
        render(&candidate),
    );
    // Row 392 is the line; outside the region and the box's edge the dashes match.
    for x in (40..148).chain(253..410) {
        assert_eq!(before.pixel(x, 392), after.pixel(x, 392), "x {x}");
    }
}

#[test]
fn a_type3_glyph_goes_when_its_procedure_paints_inside_a_region() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    // The glyph's box is x 100..110; its procedure paints a bar at x 120..140, y 516..524.
    let proc = pdf.stream(
        "",
        b"1000 0 0 0 1000 1000 d1 0 0 0 rg 2000 -400 m 4000 -400 l 4000 400 l 2000 400 l h f",
    );
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] \
         /CharProcs << /bar {proc} 0 R >> /Encoding << /Type /Encoding /Differences [65 /bar] >> \
         /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << >> >>"
    ));
    let mut data = b"BT /T3 10 Tf 100 520 Td (A) Tj ET ".to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, digest) = pdf.finish(
        &dir.path().join("type3.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R /T3 {font} 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:115,262,145,280"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 1);
    let candidate = Document::open(output(&result)).expect("candidate");
    // The glyph's name has no Unicode, so look for its code in what the page shows.
    let shown: Vec<Vec<u8>> = first_content(&candidate)
        .iter()
        .filter(|op| matches!(op.operator.as_slice(), b"Tj" | b"TJ"))
        .flat_map(|op| match &op.operands[0] {
            Object::Array(items) => items.clone(),
            other => vec![other.clone()],
        })
        .filter_map(|item| item.as_string().map(|s| s.as_bytes().to_vec()))
        .collect();
    assert_eq!(shown, [b"unrelated-visible-line".to_vec()]);
}

#[test]
fn a_removed_span_leaves_one_displacement_across_font_changes_scaling_and_kerns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let bold = pdf.add(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>",
    );
    let lines = [
        // JOHN in Helvetica, WILLIAMS in Helvetica-Bold.
        "BT /F1 14 Tf 72 700 Td (Patient: JOHN ) Tj /F2 14 Tf (WILLIAMS) Tj /F1 14 Tf ( born 1970.) Tj ET",
        // A typesetter's pair kern between the kept A and the removed V.
        "BT /F1 14 Tf 72 650 Td [(Signed by A) -80 (VERY) 40 ( on 3 May.)] TJ ET",
        // A size change and horizontal scaling inside the removed span.
        "BT /F1 14 Tf 72 600 Td (Size ) Tj 150 Tz (WI) Tj /F1 10 Tf (DE) Tj 100 Tz /F1 14 Tf ( text) Tj ET",
    ];
    let data = format!("{} {}", lines.join(" "), String::from_utf8_lossy(UNRELATED));
    let stream = pdf.stream("", data.as_bytes());
    let (src, digest) = pdf.finish(
        &dir.path().join("spans.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R /F2 {bold} 0 R >> >>"),
        "",
    );
    let source = Document::open(&src).expect("source");
    let before = pdf_text::extract_page(&source, 0, TextFlags::WORDS)
        .expect("words")
        .words();
    let rect = |text: &str| {
        before
            .iter()
            .find(|word| word.text == text)
            .unwrap_or_else(|| panic!("{text}"))
            .rect
    };
    let (john, williams, wide) = (rect("JOHN"), rect("WILLIAMS"), rect("WIDE"));
    // VERY runs from x 148.6 (the A before it ends at 147.5) to 186.7.
    let very = rect("AVERY");
    let regions = [
        format!("1:{},{},{},{}", john.x0, john.y0, williams.x1, williams.y1),
        format!("1:149,{},186,{}", very.y0, very.y1),
        format!("1:{},{},{},{}", wide.x0, wide.y0, wide.x1, wide.y1),
    ];
    let selected: Vec<&str> = regions.iter().map(String::as_str).collect();
    let result = redact_regions(dir.path(), &src, &digest, &selected).expect("redact");
    let candidate = Document::open(output(&result)).expect("candidate");
    let after = pdf_text::extract_page(&candidate, 0, TextFlags::WORDS)
        .expect("words")
        .words();
    let texts: Vec<&str> = after.iter().map(|word| word.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Patient:",
            "born",
            "1970.",
            "Signed",
            "by",
            "A",
            "on",
            "3",
            "May.",
            "Size",
            "text",
            "unrelated-visible-line"
        ]
    );
    // Every kept word stays where it was.
    for word in &after {
        let old = before
            .iter()
            .find(|old| old.text == word.text || old.text == "AVERY" && word.text == "A")
            .expect("a kept word");
        assert!(
            (word.rect.x0 - old.rect.x0).abs() < 1e-3 && (word.rect.y0 - old.rect.y0).abs() < 1e-3,
            "{} moved",
            word.text
        );
    }
    let ops = first_content(&candidate);
    let numbers: Vec<f64> = ops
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
    // One number per removed span; the kern before VERY is part of its gap.
    assert_eq!(numbers.len(), 3, "{numbers:?}");
    assert!(numbers.contains(&-2763.0), "{numbers:?}");
    // The bold font showed only removed glyphs, so nothing selects it any more.
    assert!(
        !ops.iter()
            .any(|op| op.operator == b"Tf" && op.operands[0].as_name() == Some(b"F2".as_slice())),
        "{ops:?}"
    );
}

#[test]
fn redaction_keeps_optional_content_bound_to_its_layer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let layer = pdf.add("<< /Type /OCG /Name (Draft layer) >>");
    let mut data = b"/OC /L1 BDC BT /F1 24 Tf 100 520 Td (secret-in-region) Tj ET \
        BT /F1 24 Tf 100 300 Td (DRAFT-LAYER-OFF) Tj ET EMC \
        /Span /P1 BDC BT /F1 12 Tf 100 600 Td (secret-span) Tj ET EMC \
        /Span /P1 BDC BT /F1 12 Tf 400 600 Td (kept-span) Tj ET EMC "
        .to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, digest) = pdf.finish(
        &dir.path().join("layer.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> \
             /Properties << /L1 {layer} 0 R /P1 << /ActualText (the span's words) >> >> >>"
        ),
        &format!("/OCProperties << /OCGs [{layer} 0 R] /D << /OFF [{layer} 0 R] >> >>"),
    );
    let result = redact_regions(
        dir.path(),
        &src,
        &digest,
        &["1:90,240,320,290", "1:90,180,200,200"],
    )
    .expect("redact");
    let candidate = Document::open(output(&result)).expect("candidate");
    let ops = first_content(&candidate);
    let tags: Vec<&Object> = ops
        .iter()
        .filter(|op| op.operator == b"BDC")
        .map(|op| &op.operands[1])
        .collect();
    assert_eq!(tags[0].as_name(), Some(b"L1".as_slice()), "{tags:?}");
    let page = candidate.page(0).expect("page");
    let properties = candidate
        .resolve_key(&page.resources, b"Properties")
        .expect("properties");
    let properties = properties.as_dict().expect("a dictionary");
    let ocgs = candidate
        .resolve_key(&candidate.catalog().expect("catalog"), b"OCProperties")
        .expect("OCProperties");
    let bound = candidate
        .resolve_key(ocgs.as_dict().expect("OCProperties"), b"OCGs")
        .expect("OCGs");
    assert_eq!(
        properties.get(b"L1").and_then(Object::as_reference),
        bound.as_array().expect("OCGs")[0].as_reference()
    );
    // The span that lost its text names a copy without the replacement text; the one
    // that kept its text keeps the shared list.
    let removed = tags[1].as_name().expect("a name");
    assert_ne!(removed, b"P1");
    let copy = candidate
        .resolve(properties.get(removed).expect("the copy"))
        .expect("resolve");
    assert!(!copy.as_dict().expect("dict").contains_key(b"ActualText"));
    assert_eq!(tags[2].as_name(), Some(b"P1".as_slice()));
    // The layer stays off: nothing shows where its line outside the region is.
    let pixels = pdf_render::render_page(
        &candidate,
        &pdf_interp::Interpreter::new(),
        &page,
        &pdf_render::RenderOptions::default(),
    )
    .expect("render");
    for x in (100..300).step_by(4) {
        for y in (470..500).step_by(2) {
            assert_eq!(pixels.pixel(x, y), Some([255, 255, 255, 255]), "({x}, {y})");
        }
    }
}

#[test]
fn indirect_form_matrices_and_mask_boxes_are_read_and_unreadable_masks_fail_closed() {
    // A form whose /Matrix moves its text 300 pt right through an indirect number.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let shift = pdf.add("300");
    let form = pdf.stream(
        &format!(
            "/Type /XObject /Subtype /Form /BBox [-1000 -1000 2000 2000] /Matrix [1 0 0 1 {shift} 0 R 0] \
             /Resources << /Font << /F1 4 0 R >> >>"
        ),
        b"BT /F1 24 Tf 100 520 Td (SECRET-IN-FORM) Tj ET",
    );
    let mut data = b"q /Fm1 Do Q ".to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, digest) = pdf.finish(
        &dir.path().join("matrix.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> /XObject << /Fm1 {form} 0 R >> >>"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:395,247,600,280"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], "SECRET-IN-FORM".len());
    assert_streams_omit(
        &Document::open(output(&result)).expect("candidate"),
        b"SECRET-IN-FORM",
    );

    // A mask group with an indirect /BBox, and one without a /BBox at all.
    for (bbox, readable) in [("/BBox {box} 0 R", true), ("", false)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        let area = pdf.add("[0 0 612 792]");
        let group = pdf.stream(
            &format!(
                "/Type /XObject /Subtype /Form {} /Group << /S /Transparency /CS /DeviceGray >>",
                bbox.replace("{box}", &area.to_string())
            ),
            b"0 g 0 0 612 792 re f",
        );
        let mut data = b"q /GS1 gs BT /F1 24 Tf 100 300 Td (MASKED-AWAY-TEXT) Tj ET Q ".to_vec();
        data.extend_from_slice(UNRELATED);
        let stream = pdf.stream("", &data);
        let (src, digest) = pdf.finish(
            &dir.path().join("mask.pdf"),
            &format!(
                "/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> \
                 /ExtGState << /GS1 << /SMask << /S /Luminosity /G {group} 0 R >> >> >> >>"
            ),
            "",
        );
        // The region is over the unrelated line, away from what the mask hides.
        let outcome = redact_regions(dir.path(), &src, &digest, &["1:90,40,400,60"]);
        if readable {
            let result = outcome.expect("a mask that can be read is kept");
            let candidate = Document::open(output(&result)).expect("candidate");
            let page = candidate.page(0).expect("page");
            let states = candidate
                .resolve_key(&page.resources, b"ExtGState")
                .expect("ExtGState");
            let masks: Vec<Object> = states
                .as_dict()
                .expect("dict")
                .iter()
                .map(|(_, state)| {
                    let state = candidate
                        .resolve_dict(state)
                        .expect("resolve")
                        .expect("dict");
                    candidate.resolve_key(&state, b"SMask").expect("SMask")
                })
                .collect();
            assert!(
                masks
                    .iter()
                    .all(|mask| mask.as_dict().is_some_and(|mask| mask.get(b"G").is_some())),
                "{masks:?}"
            );
        } else {
            let error = outcome.expect_err("text paints through a mask that cannot be read");
            assert!(
                error.to_string().contains("the soft mask cannot be read"),
                "{error}"
            );
            assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 1);
        }
    }
}

/// The font the first page's resources name `name`.
fn page_font(doc: &Document, name: &[u8]) -> Dict {
    let page = doc.page(0).expect("page");
    let resources = doc
        .resolve_key(&page.dict, b"Resources")
        .expect("resources");
    let fonts = doc
        .resolve_key(resources.as_dict().expect("resource dictionary"), b"Font")
        .expect("fonts");
    doc.resolve_dict(
        fonts
            .as_dict()
            .expect("font dictionary")
            .get(name)
            .expect("font"),
    )
    .expect("resolve font")
    .expect("font dictionary")
}

fn decoded(doc: &Document, object: &Object) -> Vec<u8> {
    let stream = doc
        .resolve_stream(object)
        .expect("resolve stream")
        .expect("stream");
    doc.decode_stream(&stream).expect("decode").data
}

/// The CIDs a `/W` array gives widths.
fn listed_cids(doc: &Document, widths: &[Object]) -> Vec<u32> {
    let number = |object: &Object| {
        doc.resolve(object)
            .expect("resolve")
            .as_i64()
            .map(|value| value as u32)
    };
    let mut cids = Vec::new();
    let mut i = 0;
    while i < widths.len() {
        let first = number(&widths[i]).expect("first CID");
        match doc.resolve(&widths[i + 1]).expect("resolve") {
            Object::Array(values) => {
                cids.extend(first..first + values.len() as u32);
                i += 2;
            }
            last => {
                cids.extend(first..=last.as_i64().expect("last CID") as u32);
                i += 3;
            }
        }
    }
    cids
}

#[cfg(target_os = "macos")]
#[test]
fn a_redacted_words_letters_leave_the_subset_fonts_that_drew_them() {
    const KEPT: &str = "Patient name";
    // Helvetica draws "é" from "e" and an acute accent: the accent goes with it.
    const GONE: &str = "XQZvw\u{e9}";
    // A subset without its tag is still a subset.
    for (path, tagged) in [
        ("/System/Library/Fonts/Helvetica.ttc", true),
        ("/System/Library/Fonts/Helvetica.ttc", false),
        ("/System/Library/Fonts/Supplemental/STIXGeneral.otf", true),
    ] {
        let source = pdf_font::Font::parse(fs::read(path).expect("macOS font")).expect("font");
        let mut letters: Vec<char> = Vec::new();
        for letter in KEPT.chars().chain(GONE.chars()) {
            if !letters.contains(&letter) {
                letters.push(letter);
            }
        }
        let texts: Vec<String> = letters.iter().map(char::to_string).collect();
        let glyphs: Vec<pdf_font::EmbedGlyph<'_>> = letters
            .iter()
            .zip(&texts)
            .map(|(&letter, text)| pdf_font::EmbedGlyph {
                glyph_id: source.glyph_for_char(letter).expect("glyph"),
                unicode: text,
            })
            .collect();
        let mut builder = PdfBuilder::new();
        builder.page(612.0, 792.0);
        let mut doc = builder.build();
        let embedded = pdf_font::embed_font(&mut doc, &source, &glyphs).expect("embed");
        if !tagged {
            let untag =
                |name: &[u8]| Object::name(String::from_utf8_lossy(&name[7..]).into_owned());
            let font_ref = embedded.font;
            let mut font = doc
                .resolve_dict(&Object::Reference(font_ref))
                .expect("font")
                .expect("dict");
            let descendant_ref = font.get_array(b"DescendantFonts").expect("descendants")[0]
                .as_reference()
                .expect("descendant object");
            let mut descendant = doc
                .resolve_dict(&Object::Reference(descendant_ref))
                .expect("descendant")
                .expect("dict");
            let descriptor_ref = descendant.get_ref(b"FontDescriptor").expect("descriptor");
            let mut descriptor = doc
                .resolve_dict(&Object::Reference(descriptor_ref))
                .expect("descriptor")
                .expect("dict");
            font.insert("BaseFont", untag(font.get_name(b"BaseFont").expect("name")));
            descendant.insert(
                "BaseFont",
                untag(descendant.get_name(b"BaseFont").expect("name")),
            );
            descriptor.insert(
                "FontName",
                untag(descriptor.get_name(b"FontName").expect("name")),
            );
            doc.set(font_ref, font);
            doc.set(descendant_ref, descendant);
            doc.set(descriptor_ref, descriptor);
        }
        let code = |letter: char| {
            let index = letters.iter().position(|&l| l == letter).expect("letter");
            embedded.codes[index]
                .iter()
                .fold(0u32, |code, &byte| code << 8 | u32::from(byte))
        };
        let hex = |text: &str| -> String {
            text.chars()
                .map(|letter| format!("{:04X}", code(letter)))
                .collect()
        };
        let content = format!(
            "BT /G1 24 Tf 72 700 Td <{}> Tj 0 -60 Td <{}> Tj ET",
            hex(KEPT),
            hex(GONE)
        );
        let page = doc.page(0).expect("page");
        let stream = doc.add(Stream::new(Dict::new(), content.into_bytes()));
        let mut dict = page.dict.clone();
        dict.insert("Contents", stream);
        let mut fonts = Dict::new();
        fonts.insert("G1", embedded.font);
        let mut resources = Dict::new();
        resources.insert("Font", fonts);
        dict.insert("Resources", resources);
        doc.set(page.id, dict);
        let bytes = doc
            .save_to_bytes(&pdf_core::SaveOptions::default())
            .expect("save");
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("subset.pdf");
        fs::write(&src, &bytes).expect("write");
        let source_doc = Document::open(&src).expect("source");
        // The second line, baseline at 640: 128 to 162 from the top.
        let result = redact_regions(
            dir.path(),
            &src.to_string_lossy(),
            &goat_common::selection::sha256(&bytes),
            &["1:66,128,250,162"],
        )
        .expect("redact");
        assert_eq!(result["removed"]["glyphs"], GONE.chars().count(), "{path}");
        let candidate = Document::open(output(&result)).expect("candidate");
        let font = page_font(&candidate, b"G1");
        let unicode = pdf_font::ToUnicodeMap::parse(&decoded(
            &candidate,
            font.get(b"ToUnicode").expect("ToUnicode"),
        ))
        .expect("ToUnicode map");
        let descendant = candidate
            .resolve_dict(&font.get_array(b"DescendantFonts").expect("descendants")[0])
            .expect("resolve descendant")
            .expect("descendant");
        let widths = candidate.resolve_key(&descendant, b"W").expect("widths");
        let cids = listed_cids(&candidate, widths.as_array().expect("W array"));
        let descriptor = candidate
            .resolve_dict(descendant.get(b"FontDescriptor").expect("descriptor"))
            .expect("resolve descriptor")
            .expect("descriptor");
        let file = descriptor
            .get(b"FontFile2")
            .or_else(|| descriptor.get(b"FontFile3"))
            .expect("font program");
        let program = pdf_font::Font::parse(decoded(&candidate, file)).expect("program");
        let map = descendant
            .get(b"CIDToGIDMap")
            .filter(|map| map.as_name().is_none())
            .map(|map| decoded(&candidate, map));
        let cid_to_gid = match &map {
            Some(map) => pdf_font::CidToGid::Map(map),
            None => pdf_font::CidToGid::Identity,
        };
        // The font holds the kept letters alone, numbered 1, 2, … in an order of their own.
        let mut kept: Vec<char> = KEPT.chars().collect();
        kept.sort_unstable();
        kept.dedup();
        assert_eq!(
            cids,
            (1..=kept.len() as u32).collect::<Vec<_>>(),
            "{path}: /W lists other CIDs"
        );
        let texts: Vec<Option<String>> = cids.iter().map(|&cid| unicode.lookup(cid)).collect();
        for letter in GONE.chars() {
            assert!(
                !texts.contains(&Some(letter.to_string())),
                "{path}: {letter} kept in ToUnicode"
            );
            assert!(
                program
                    .glyph_for_char(letter)
                    .is_none_or(|gid| program.glyph_bounds(gid).expect("outline").is_none()),
                "{path}: the program still maps {letter}"
            );
        }
        for letter in KEPT.chars().filter(|letter| *letter != ' ') {
            let cid = cids
                .iter()
                .copied()
                .find(|&cid| unicode.lookup(cid) == Some(letter.to_string()))
                .unwrap_or_else(|| panic!("{path}: no code shows {letter}"));
            let gid = program.glyph_for_cid(cid, cid_to_gid).expect("glyph id");
            assert!(
                program.glyph_bounds(gid).expect("outline").is_some(),
                "{path}: {letter} lost its outline"
            );
        }
        // Every glyph left is one a kept letter draws or is built from: no accent is left
        // over from a removed letter.
        let drawn: std::collections::BTreeSet<u16> = cids
            .iter()
            .map(|&cid| program.glyph_for_cid(cid, cid_to_gid).expect("glyph id"))
            .collect();
        let closure = pdf_font::glyph_closure(decoded(&candidate, file), &drawn).expect("closure");
        assert_eq!(
            closure.len(),
            usize::from(program.num_glyphs()),
            "{path}: the program holds glyphs nothing draws"
        );
        // The kept line draws as it did.
        let render = |doc: &Document| {
            let page = doc.page(0).expect("page");
            pdf_render::render_page(
                doc,
                &pdf_interp::Interpreter::new(),
                &page,
                &pdf_render::RenderOptions::default(),
            )
            .expect("render")
        };
        let (before, after) = (render(&source_doc), render(&candidate));
        for y in 66..104 {
            for x in 60..320 {
                assert_eq!(before.pixel(x, y), after.pixel(x, y), "{path}: ({x}, {y})");
            }
        }
    }
}

#[test]
fn a_full_width_table_keeps_the_widths_of_redacted_letters() {
    // `/Widths` gives every printable code a width, not only the ones the page shows: a
    // zero where the redacted word's letters were would single them out.
    let dir = tempfile::tempdir().expect("tempdir");
    let widths = vec!["500"; 95].join(" ");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding \
         /FirstChar 32 /LastChar 126 /Widths [{widths}] >>"
    ));
    let stream = pdf.stream(
        "",
        b"BT /F1 12 Tf 72 700 Td (kept) Tj 0 -60 Td (XQZvw) Tj ET",
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("widths.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,140,200,160"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 5);
    let candidate = Document::open(output(&result)).expect("candidate");
    let font = page_font(&candidate, b"F1");
    let kept = candidate.resolve_key(&font, b"Widths").expect("widths");
    let kept: Vec<i64> = kept
        .as_array()
        .expect("widths array")
        .iter()
        .map(|width| width.as_i64().expect("width"))
        .collect();
    assert_eq!(kept, vec![500; 95]);
}

#[test]
fn an_encoding_two_fonts_share_keeps_the_names_the_other_font_still_shows() {
    // Codes 65 and 66 swap their glyphs through one /Differences both fonts name. The
    // redaction removes the first font's "AB"; the second font still shows code 66.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let encoding =
        pdf.add("<< /Type /Encoding /BaseEncoding /WinAnsiEncoding /Differences [65 /B /A] >>");
    let regular = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding {encoding} 0 R >>"
    ));
    let bold = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding {encoding} 0 R >>"
    ));
    let stream = pdf.stream(
        "",
        b"BT /F1 24 Tf 72 500 Td (AB) Tj ET BT /F2 24 Tf 72 700 Td (B) Tj ET",
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("shared.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 {regular} 0 R /F2 {bold} 0 R >> >>"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,262,140,302"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 2);
    let candidate = Document::open(output(&result)).expect("candidate");
    let font = page_font(&candidate, b"F2");
    let encoding = candidate.resolve_key(&font, b"Encoding").expect("encoding");
    let differences = candidate
        .resolve_key(
            encoding.as_dict().expect("encoding dictionary"),
            b"Differences",
        )
        .expect("differences");
    assert_eq!(
        differences.as_array().expect("differences array"),
        &[Object::Integer(66), Object::name("A")],
        "code 65 went with the removed text, code 66 stays for the bold line"
    );
    let render = |doc: &Document| {
        let page = doc.page(0).expect("page");
        pdf_render::render_page(
            doc,
            &pdf_interp::Interpreter::new(),
            &page,
            &pdf_render::RenderOptions::default(),
        )
        .expect("render")
    };
    let (before, after) = (
        render(&Document::open(&src).expect("source")),
        render(&candidate),
    );
    for y in 64..104 {
        for x in 60..130 {
            assert_eq!(before.pixel(x, y), after.pixel(x, y), "({x}, {y})");
        }
    }
}

#[test]
fn a_stroke_under_a_stretched_matrix_is_cut_at_the_region_edge() {
    // A 1 pt line stretched tenfold in y is 10 pt tall but still 1 pt wide along x: it is cut
    // half a point outside the region's sides, not five.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let mut data = b"q 1 0 0 10 0 0 cm 0 0 1 RG 1 w 100 45 m 400 45 l S Q ".to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, digest) = pdf.finish(
        &dir.path().join("stretched.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:200,312,300,372"]).expect("redact");
    assert_eq!(result["removed"]["paths"], 1);
    let candidate = Document::open(output(&result)).expect("candidate");
    let xs: Vec<f64> = path_points(&first_content(&candidate))
        .into_iter()
        .filter(|&(_, y)| y == 45.0)
        .map(|(x, _)| x)
        .collect();
    let left = xs
        .iter()
        .copied()
        .filter(|&x| x < 250.0)
        .fold(f64::MIN, f64::max);
    let right = xs
        .iter()
        .copied()
        .filter(|&x| x > 250.0)
        .fold(f64::MAX, f64::min);
    assert!(
        (199.0..=200.0).contains(&left),
        "kept up to x {left}: {xs:?}"
    );
    assert!(
        (300.0..=301.0).contains(&right),
        "kept from x {right}: {xs:?}"
    );
}

#[test]
fn a_page_clip_and_background_around_many_matches_cost_a_rectangle_each() {
    // LibreOffice pages start with a clip of the whole page; producers often paint a page
    // background too. Neither is cut into a grid around every match.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let words = vec!["zq"; 60].join(" ");
    let content = format!(
        "q 0 0 612 792 re W n 1 1 1 rg 0 0 612 792 re f Q BT /F1 6 Tf 40 700 Td ({words}) Tj ET"
    );
    let stream = pdf.stream("", content.as_bytes());
    let (src, _) = pdf.finish(
        &dir.path().join("dense.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> >>"),
        "",
    );
    let result = run(dir.path(), &["redact", &src, "--find", "zq"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 120);
    let ops = first_content(&Document::open(output(&result)).expect("candidate"));
    let clip = ops.windows(3).any(|three| {
        three[0].operator == b"re"
            && three[0]
                .operands
                .iter()
                .filter_map(Object::as_f64)
                .collect::<Vec<_>>()
                == [0.0, 0.0, 612.0, 792.0]
            && three[1].operator == b"W"
            && three[2].operator == b"n"
    });
    assert!(clip, "the page clip was rewritten");
    let path_ops = ops
        .iter()
        .filter(|op| matches!(op.operator.as_slice(), b"m" | b"l" | b"c" | b"h" | b"re"))
        .count();
    // The background and one hole per match, five operations each, and the clip.
    assert!(path_ops <= 6 * 60 + 20, "{path_ops} path operations");
}

#[test]
fn invisible_text_under_a_soft_mask_is_kept_without_the_mask_being_read() {
    // An OCR layer is invisible text (`3 Tr`): nothing paints through the soft mask its
    // graphics state sets, so the mask is never run and the text needs none of it.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let group = pdf.stream(
        "/Type /XObject /Subtype /Form /BBox [0 0 612 792] \
         /Group << /S /Transparency /CS /DeviceGray >>",
        b"1 g 0 0 612 792 re f",
    );
    let mut data = b"q /GS1 gs BT 3 Tr /F1 12 Tf 72 600 Td (invisible ocr layer) Tj ET Q \
        BT /F1 18 Tf 72 700 Td (Patient: SECRET-NAME) Tj ET "
        .to_vec();
    data.extend_from_slice(UNRELATED);
    let stream = pdf.stream("", &data);
    let (src, _) = pdf.finish(
        &dir.path().join("ocr.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 4 0 R >> \
             /ExtGState << /GS1 << /SMask << /S /Luminosity /G {group} 0 R >> >> >> >>"
        ),
        "",
    );
    let result = run(dir.path(), &["redact", &src, "--find", "SECRET-NAME"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 11);
    let kept = words(&Document::open(output(&result)).expect("candidate"));
    for word in [
        "invisible",
        "ocr",
        "layer",
        "Patient:",
        "unrelated-visible-line",
    ] {
        assert!(
            kept.iter().any(|kept| kept == word),
            "{word} is gone: {kept:?}"
        );
    }
    assert!(!kept.iter().any(|kept| kept.contains("SECRET")), "{kept:?}");
}

/// The texts a font's ToUnicode map gives its codes.
fn font_texts(doc: &Document, font: &Dict) -> Vec<String> {
    let map =
        pdf_font::ToUnicodeMap::parse(&decoded(doc, font.get(b"ToUnicode").expect("ToUnicode")))
            .expect("ToUnicode map");
    map.ranges()
        .into_iter()
        .flat_map(|(lo, hi)| lo..=hi)
        .filter_map(|code| map.lookup(code))
        .collect()
}

/// A ToUnicode stream for one-byte codes that stand for the ASCII letters of `letters`.
fn letters_to_unicode(letters: &str) -> Vec<u8> {
    let texts: Vec<(u8, String)> = letters
        .bytes()
        .map(|b| (b, (b as char).to_string()))
        .collect();
    let entries: Vec<(u8, &str)> = texts
        .iter()
        .map(|(code, text)| (*code, text.as_str()))
        .collect();
    pdf_font::write_simple_to_unicode_cmap(&entries)
}

#[test]
fn a_cid_keyed_font_keeps_the_outline_of_every_glyph_it_still_shows() {
    // XeLaTeX writes Latin Modern as a CID-keyed CFF subset whose CIDs are the full font's
    // glyph ids, not the subset's: CID 27 draws glyph 12 and glyph 27 draws CID 118. Removing
    // "Anna Ørsted" must leave every glyph the rest of the page draws as it was.
    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("xelatex.pdf");
    fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/xelatex-cid-cff.pdf"
        ),
        &src,
    )
    .expect("fixture");
    let result = run(
        dir.path(),
        &[
            "redact",
            src.to_str().expect("path"),
            "--find",
            "Anna Ørsted",
        ],
    )
    .expect("redact");
    assert_eq!(result["removed"]["glyphs"], 10);
    let regions: Vec<Vec<f64>> = result["regions"]
        .as_array()
        .expect("regions")
        .iter()
        .map(|region| {
            region["rect"]
                .as_array()
                .expect("rect")
                .iter()
                .map(|value| value.as_f64().expect("number"))
                .collect()
        })
        .collect();
    let render = |doc: &Document| {
        let page = doc.page(0).expect("page");
        pdf_render::render_page(
            doc,
            &pdf_interp::Interpreter::new(),
            &page,
            &pdf_render::RenderOptions::default(),
        )
        .expect("render")
    };
    let before = render(&Document::open(&src).expect("source"));
    let after = render(&Document::open(output(&result)).expect("candidate"));
    let mut changed = Vec::new();
    for y in 0..before.height() {
        for x in 0..before.width() {
            let (px, py) = (f64::from(x), f64::from(y));
            // A removed glyph's edge can shade the pixels just outside its box.
            let removed = regions
                .iter()
                .any(|r| px + 3.0 > r[0] && px - 2.0 < r[2] && py + 3.0 > r[1] && py - 2.0 < r[3]);
            if !removed && before.pixel(x, y) != after.pixel(x, y) {
                changed.push((x, y));
            }
        }
    }
    assert!(
        changed.is_empty(),
        "{} pixels changed outside the name: {:?}",
        changed.len(),
        &changed[..changed.len().min(10)]
    );
}

#[test]
fn a_glyph_only_an_appearance_state_not_in_force_shows_keeps_its_records() {
    // A check box draws "J" only when it is checked: its /On appearance is not the one in force,
    // but the glyph is still the font's to show.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let unicode = pdf.stream("", &letters_to_unicode("XJQkep"));
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Helvetica \
         /Encoding /WinAnsiEncoding /ToUnicode {unicode} 0 R >>"
    ));
    let off = pdf.stream("/Type /XObject /Subtype /Form /BBox [0 0 20 20]", b"");
    let on = pdf.stream(
        &format!(
            "/Type /XObject /Subtype /Form /BBox [0 0 20 20] /Resources << /Font << /F1 {font} 0 R >> >>"
        ),
        b"BT /F1 12 Tf 2 4 Td (J) Tj ET",
    );
    let annot = pdf.add(&format!(
        "<< /Type /Annot /Subtype /Widget /FT /Btn /T (box) /Rect [300 600 320 620] /AS /Off \
         /AP << /N << /Off {off} 0 R /On {on} 0 R >> >> >>"
    ));
    let stream = pdf.stream("", b"BT /F1 12 Tf 72 700 Td (XJQ) Tj 0 -40 Td (keep) Tj ET");
    let (src, digest) = pdf.finish(
        &dir.path().join("states.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 {font} 0 R >> >> /Annots [{annot} 0 R]"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,80,110,100"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 3);
    let candidate = Document::open(output(&result)).expect("candidate");
    let texts = font_texts(&candidate, &page_font(&candidate, b"F1"));
    assert!(texts.iter().any(|text| text == "J"), "{texts:?}");
    for gone in ["X", "Q"] {
        assert!(!texts.iter().any(|text| text == gone), "{gone}: {texts:?}");
    }
}

#[test]
fn a_font_written_into_the_resources_loses_the_records_of_removed_letters() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let unicode = pdf.stream("", &letters_to_unicode("XQZkep"));
    let stream = pdf.stream("", b"BT /F1 12 Tf 72 700 Td (XQZ) Tj 0 -40 Td (keep) Tj ET");
    let (src, digest) = pdf.finish(
        &dir.path().join("direct.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 \
             /BaseFont /ABCDEF+Helvetica /Encoding /WinAnsiEncoding /ToUnicode {unicode} 0 R >> >> >>"
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,80,110,100"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 3);
    let candidate = Document::open(output(&result)).expect("candidate");
    let texts = font_texts(&candidate, &page_font(&candidate, b"F1"));
    for kept in ["k", "e", "p"] {
        assert!(texts.iter().any(|text| text == kept), "{kept}: {texts:?}");
    }
    for gone in ["X", "Q", "Z"] {
        assert!(!texts.iter().any(|text| text == gone), "{gone}: {texts:?}");
    }
}

#[test]
fn a_page_that_cannot_be_read_fails_a_redaction_only_when_it_can_show_the_pruned_font() {
    for shares in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = Raw::default();
        for _ in 0..3 {
            pdf.reserve();
        }
        let unicode = pdf.stream("", &letters_to_unicode("XQZkep"));
        let font = pdf.add(&format!(
            "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Helvetica \
             /Encoding /WinAnsiEncoding /ToUnicode {unicode} 0 R >>"
        ));
        // Forms nested deeper than any thread's stack holds: the page cannot be read.
        let mut inner = pdf.stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 1 1]",
            b"0 0 1 1 re f",
        );
        for _ in 0..20_000 {
            inner = pdf.stream(
                &format!(
                    "/Type /XObject /Subtype /Form /BBox [0 0 1 1] /Resources << /XObject << /Fm {inner} 0 R >> >>"
                ),
                b"/Fm Do",
            );
        }
        let first = pdf.stream("", b"BT /F1 12 Tf 72 700 Td (XQZ) Tj 0 -40 Td (keep) Tj ET");
        let second = pdf.stream("", b"/Fm Do");
        pdf.set(
            3,
            &format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {first} 0 R \
                 /Resources << /Font << /F1 {font} 0 R >> >> >>"
            ),
        );
        let fonts = if shares {
            format!("/Font << /F1 {font} 0 R >>")
        } else {
            String::new()
        };
        let page = pdf.add(&format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {second} 0 R \
             /Resources << /XObject << /Fm {inner} 0 R >> {fonts} >> >>"
        ));
        let (src, digest) = pdf.finish_pages(&dir.path().join("pages.pdf"), &[3, page], "");
        let outcome = redact_regions(dir.path(), &src, &digest, &["1:66,80,110,100"]);
        if shares {
            let error = outcome.expect_err("page 2 may show what the font would lose");
            assert!(error.to_string().contains("cannot read page 2"), "{error}");
        } else {
            let result = outcome.expect("page 2 cannot show the font");
            assert_eq!(result["removed"]["glyphs"], 3);
        }
    }
}

#[test]
fn a_font_without_a_program_that_lost_letters_is_named_in_the_receipt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let unicode = pdf.stream("", &letters_to_unicode("XQZkep"));
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Helvetica \
         /Encoding /WinAnsiEncoding /ToUnicode {unicode} 0 R >>"
    ));
    let content = pdf.stream("", b"BT /F1 12 Tf 72 700 Td (XQZ) Tj 0 -40 Td (keep) Tj ET");
    pdf.set(
        3,
        &format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content} 0 R \
             /Resources << /Font << /F1 {font} 0 R >> >> >>"
        ),
    );
    let (src, digest) = pdf.finish_pages(&dir.path().join("page.pdf"), &[3], "");
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,80,110,100"]).expect("redacts");
    assert_eq!(result["removed"]["glyphs"], 3);
    let warnings = result["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().filter_map(Value::as_str).any(|warning| warning
            == "Font ABCDEF+Helvetica has no embedded program, so it keeps its codes, which a reader needs to find its glyphs: what it recorded about the removed text is gone."),
        "{warnings:?}"
    );
}

/// CPU time the calling thread has used.
fn thread_cpu() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into `now`.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
    assert_eq!(status, 0, "thread CPU clock");
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

#[test]
fn a_page_sharing_the_pruned_font_is_read_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let unicode = pdf.stream("", &letters_to_unicode("XQZkep"));
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type1 /BaseFont /ABCDEF+Helvetica \
         /Encoding /WinAnsiEncoding /ToUnicode {unicode} 0 R >>"
    ));
    // Each form shows the one below twice: page 2 shows the font 2^17 times.
    let mut form = pdf.stream(
        &format!("/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /Font << /F1 {font} 0 R >> >>"),
        b"BT /F1 12 Tf 72 700 Td (keep) Tj ET",
    );
    for _ in 0..17 {
        form = pdf.stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /XObject << /A {form} 0 R >> >>"
            ),
            b"/A Do /A Do",
        );
    }
    let first = pdf.stream("", b"BT /F1 12 Tf 72 700 Td (XQZ) Tj 0 -40 Td (keep) Tj ET");
    let second = pdf.stream("", b"/A Do");
    pdf.set(
        3,
        &format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {first} 0 R \
             /Resources << /Font << /F1 {font} 0 R >> >> >>"
        ),
    );
    let page = pdf.add(&format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {second} 0 R \
         /Resources << /XObject << /A {form} 0 R >> /Font << /F1 {font} 0 R >> >> >>"
    ));
    let (src, digest) = pdf.finish_pages(&dir.path().join("pages.pdf"), &[3, page], "");
    // One reading of page 2, for scale.
    struct Nothing;
    impl pdf_interp::Device for Nothing {}
    let doc = Document::open(&src).expect("open");
    let start = thread_cpu();
    pdf_interp::run_page_contents(
        &doc,
        &doc.page(1).expect("page 2"),
        &mut Nothing,
        &pdf_interp::RunOptions::default(),
    )
    .expect("page 2 reads");
    let once = thread_cpu() - start;
    let start = thread_cpu();
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,80,110,100"]).expect("redacts");
    let redacting = thread_cpu() - start;
    assert_eq!(result["removed"]["glyphs"], 3);
    // Reading page 2 a second time, to check what it shows after the fonts changed, took
    // twice the time of one reading.
    assert!(
        redacting < once * 3 / 2,
        "redacting took {redacting:?} of CPU time; one reading of page 2 takes {once:?}"
    );
}

#[test]
fn files_that_only_look_like_temporary_files_are_never_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let src = fixture(dir.path(), "secret-value unrelated");
    let lookalikes = [
        ".notes.2024-01-02.part",
        ".redacted.pdf.12345.0.part",
        ".pdf-goat.99999999.0.part",
    ];
    for name in lookalikes {
        fs::write(dir.path().join(name), b"the user's own data").expect("lookalike");
    }
    let out = dir.path().join("redacted.pdf");
    run(
        dir.path(),
        &[
            "redact",
            &src,
            "--find",
            "secret-value",
            "-o",
            out.to_str().expect("path"),
        ],
    )
    .expect("redact");
    for name in lookalikes {
        assert_eq!(
            fs::read(dir.path().join(name)).expect("still there"),
            b"the user's own data",
            "{name}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_simple_subset_font_is_renumbered_around_the_letters_left() {
    // A simple TrueType subset shows its letters at their WinAnsiEncoding codes, 32 to 233.
    // Once "XQZvwé" goes, its codes run 1, 2, … over the letters left, and its widths with them.
    const KEPT: &str = "Patient name";
    const GONE: &str = "XQZvw\u{e9}";
    let source =
        pdf_font::Font::parse(fs::read("/System/Library/Fonts/Helvetica.ttc").expect("font"))
            .expect("parse");
    let mut letters: Vec<char> = Vec::new();
    for letter in KEPT.chars().chain(GONE.chars()) {
        if !letters.contains(&letter) {
            letters.push(letter);
        }
    }
    let gids: Vec<u16> = letters
        .iter()
        .map(|&letter| source.glyph_for_char(letter).expect("glyph"))
        .collect();
    let subset = pdf_font::subset_truetype(&source, &gids).expect("subset");
    let widths_by_glyph = subset.pdf_widths();
    let code = |letter: char| pdf_font::cp1252_from_unicode(letter).expect("WinAnsi code");
    let first = letters.iter().map(|&l| code(l)).min().expect("codes");
    let last = letters.iter().map(|&l| code(l)).max().expect("codes");
    let mut widths = vec!["0".to_owned(); usize::from(last - first) + 1];
    for (&letter, &gid) in letters.iter().zip(&gids) {
        let new = subset.new_gid(gid).expect("subset glyph");
        widths[usize::from(code(letter) - first)] =
            format!("{}", widths_by_glyph[usize::from(new)].round());
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let file = pdf.stream(&format!("/Length1 {}", subset.data.len()), &subset.data);
    let descriptor = pdf.add(&format!(
        "<< /Type /FontDescriptor /FontName /ABCDEF+Helvetica /Flags 32 \
         /FontBBox [-951 -481 1445 1122] /ItalicAngle 0 /Ascent 770 /Descent -230 \
         /CapHeight 717 /StemV 80 /FontFile2 {file} 0 R >>"
    ));
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Helvetica /FirstChar {first} \
         /LastChar {last} /Widths [{}] /Encoding /WinAnsiEncoding /FontDescriptor {descriptor} 0 R >>",
        widths.join(" ")
    ));
    let mut content = b"BT /T1 24 Tf 72 700 Td (Patient name) Tj 0 -60 Td (XQZvw".to_vec();
    content.extend_from_slice(&[0xE9]);
    content.extend_from_slice(b") Tj ET");
    let stream = pdf.stream("", &content);
    let (src, digest) = pdf.finish(
        &dir.path().join("simple.pdf"),
        &format!("/Contents {stream} 0 R /Resources << /Font << /T1 {font} 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,128,250,162"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 6);
    let candidate = Document::open(output(&result)).expect("candidate");
    let font = page_font(&candidate, b"T1");
    let mut kept: Vec<char> = KEPT.chars().collect();
    kept.sort_unstable();
    kept.dedup();
    let number = |key: &[u8]| candidate.resolve_key(&font, key).expect("entry").as_i64();
    assert_eq!(number(b"FirstChar"), Some(1));
    assert_eq!(number(b"LastChar"), Some(kept.len() as i64));
    let widths = candidate.resolve_key(&font, b"Widths").expect("widths");
    let widths = widths.as_array().expect("array");
    assert_eq!(widths.len(), kept.len());
    assert!(
        widths
            .iter()
            .all(|width| width.as_f64().is_some_and(|width| width > 0.0)),
        "{widths:?}"
    );
    let texts = font_texts(&candidate, &font);
    let mut sorted = texts.clone();
    sorted.sort();
    assert_eq!(
        texts, sorted,
        "codes follow what they show, not the producer's order"
    );
    for gone in GONE.chars() {
        assert!(!texts.contains(&gone.to_string()), "{gone}: {texts:?}");
    }
    let render = |doc: &Document| {
        let page = doc.page(0).expect("page");
        pdf_render::render_page(
            doc,
            &pdf_interp::Interpreter::new(),
            &page,
            &pdf_render::RenderOptions::default(),
        )
        .expect("render")
    };
    let (before, after) = (
        render(&Document::open(&src).expect("source")),
        render(&candidate),
    );
    for y in 66..104 {
        for x in 60..320 {
            assert_eq!(before.pixel(x, y), after.pixel(x, y), "({x}, {y})");
        }
    }
}

#[test]
fn a_page_whose_parent_chain_runs_long_is_redacted() {
    // A page's /Parent can lead through any number of nodes before the root: inherited
    // resources come off all of them, however many there are.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let stream = pdf.stream(
        "",
        b"BT /F1 12 Tf 72 700 Td (SECRET) Tj 0 -40 Td (keep) Tj ET",
    );
    let mut parent = 2;
    for _ in 0..200 {
        parent = pdf.add(&format!(
            "<< /Type /Pages /Parent {parent} 0 R /Resources << /Font << /F1 4 0 R >> >> >>"
        ));
    }
    pdf.set(
        3,
        &format!(
            "<< /Type /Page /Parent {parent} 0 R /MediaBox [0 0 612 792] /Contents {stream} 0 R \
             /Resources << /Font << /F1 4 0 R >> >> >>"
        ),
    );
    let (src, _) = pdf.finish_pages(&dir.path().join("chain.pdf"), &[3], "");
    let result = run(dir.path(), &["redact", &src, "--find", "SECRET"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 6);
    let candidate = Document::open(output(&result)).expect("candidate");
    let mut node = candidate.page(0).expect("page").dict.get_ref(b"Parent");
    let mut nodes = 0;
    while let Some(id) = node {
        let dict = candidate
            .resolve_dict(&Object::Reference(id))
            .expect("node")
            .expect("dict");
        assert!(
            dict.get(b"Resources").is_none(),
            "node {} keeps resources",
            id.num
        );
        node = dict.get_ref(b"Parent");
        nodes += 1;
    }
    assert_eq!(nodes, 201);
}

/// The inline-string values of each row of worksheet `path` in the workbook `xlsx`.
fn sheet_rows(xlsx: &Path, path: &str) -> Vec<Vec<String>> {
    let mut archive = zip::ZipArchive::new(fs::File::open(xlsx).expect("workbook")).expect("zip");
    let mut xml = String::new();
    std::io::Read::read_to_string(&mut archive.by_name(path).expect("sheet"), &mut xml)
        .expect("sheet text");
    let parsed = roxmltree::Document::parse(&xml).expect("sheet XML");
    parsed
        .descendants()
        .filter(|node| node.has_tag_name("row"))
        .map(|row| {
            row.children()
                .filter(|cell| cell.has_tag_name("c"))
                .map(|cell| {
                    cell.descendants()
                        .filter(|node| node.has_tag_name("t"))
                        .filter_map(|node| node.text())
                        .collect()
                })
                .collect()
        })
        .collect()
}

#[test]
fn a_table_cell_longer_than_excel_holds_is_named_and_kept_whole() {
    // One cell of forty lines of a thousand letters, 40,039 characters with the line
    // breaks: more than the 32,767 an Excel cell holds. The cell keeps the first 32,767,
    // the receipt names it and its length, and the sheet "full text" holds all of it in
    // parts. The cut used to be silent, and the rest was lost.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    let page = builder.page(612.0, 792.0);
    for x in [36.0, 540.0, 576.0] {
        page.line((x, 36.0), (x, 230.0), Paint::stroke([0.0; 3], 1.0));
    }
    for y in [36.0, 210.0, 230.0] {
        page.line((36.0, y), (576.0, y), Paint::stroke([0.0; 3], 1.0));
    }
    let style = goat_fixtures::TextStyle::new(goat_fixtures::Standard14::Courier, 0.8);
    for line in 0..40_u8 {
        let letter = char::from(b'a' + line % 26);
        page.styled_text(
            40.0,
            42.0 + f64::from(line) * 4.0,
            &letter.to_string().repeat(1000),
            style,
        );
    }
    let src = builder
        .save(dir.path().join("long-cell.pdf"))
        .to_string_lossy()
        .into_owned();
    let out = dir.path().join("long-cell.xlsx");
    let result = run(
        dir.path(),
        &["convert", "xlsx", &src, "-o", out.to_str().expect("path")],
    )
    .expect("xlsx");
    let warnings: Vec<&str> = result
        .get("warnings")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(warnings.len(), 1, "{result:?}");
    assert!(
        warnings[0].starts_with("page1!A1 holds 40039 characters"),
        "{}",
        warnings[0]
    );
    let cell = &sheet_rows(&out, "xl/worksheets/sheet1.xml")[0][0];
    assert_eq!(cell.chars().count(), 32_767);
    let full = sheet_rows(&out, "xl/worksheets/sheet2.xml");
    assert_eq!(full[0], ["sheet", "cell", "characters", "part", "text"]);
    assert_eq!(full[1][..4], ["page1", "A1", "40039", "1 of 2"]);
    assert_eq!(full[2][..4], ["page1", "A1", "40039", "2 of 2"]);
    let whole: String = full[1..].iter().map(|row| row[4].as_str()).collect();
    assert_eq!(whole.chars().count(), 40_039);
    assert!(whole.starts_with(cell.as_str()));
    assert!(whole.ends_with(&"n".repeat(1000)));
}

#[test]
fn a_pattern_chain_deeper_than_the_stack_fails_the_redaction() {
    // Each tiling pattern fills its cell with the next; the innermost shows a name inside the
    // region. Where the stack ran out, the chain used to read as "not a pattern": the region's
    // fill was cut as a plain fill and the redaction succeeded with the name still in the file.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let mut inner = pdf.stream(
        "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 612 792] \
         /XStep 612 /YStep 792 /Resources << /Font << /F1 4 0 R >> >>",
        b"BT /F1 24 Tf 100 520 Td (SECRET-DEEP) Tj ET",
    );
    for _ in 0..3000 {
        inner = pdf.stream(
            &format!(
                "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 612 792] \
                 /XStep 612 /YStep 792 /Resources << /Pattern << /P {inner} 0 R >> >>"
            ),
            b"/Pattern cs /P scn 0 0 612 792 re f",
        );
    }
    let content = pdf.stream("", b"/Pattern cs /P scn 0 0 612 792 re f");
    let (src, digest) = pdf.finish(
        &dir.path().join("chain.pdf"),
        &format!("/Contents {content} 0 R /Resources << /Pattern << /P {inner} 0 R >> >>"),
        "",
    );
    let home = dir.path().to_path_buf();
    // A known stack, so how deep it holds does not depend on the test harness's.
    let result = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || redact_regions(&home, &src, &digest, &["1:90,240,400,290"]))
        .expect("thread")
        .join()
        .expect("no overflow");
    let error = result.expect_err("a chain the stack cannot hold is not read as a plain fill");
    assert!(
        error
            .to_string()
            .contains("deeper than the thread's stack holds"),
        "{error}"
    );
    assert_eq!(
        fs::read_dir(dir.path()).expect("list").count(),
        1,
        "nothing written"
    );
}

#[test]
fn content_the_reader_cannot_read_fails_the_redaction() {
    // Each page draws something damaged over the region: a viewer that reads it differently
    // could show what this reader skipped. Each used to be passed over and the redaction
    // reported success.
    for (what, resources, content) in [
        (
            "pattern",
            "/Pattern << /P 5 0 R >>",
            "/Pattern cs /P scn 0 0 612 792 re f",
        ),
        (
            "image",
            "/XObject << /Im 6 0 R >>",
            "q 300 0 0 100 90 500 cm /Im Do Q",
        ),
        (
            "glyph procedure",
            "/Font << /T3 8 0 R >>",
            "BT /T3 50 Tf 100 520 Td (A) Tj ET",
        ),
        (
            "font",
            "/Font << /F0 9 0 R >>",
            "BT /F0 24 Tf 100 520 Td <0041> Tj ET",
        ),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        // 5: a tiling pattern without its /BBox.
        pdf.stream(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /XStep 612 /YStep 792 \
             /Resources << /Font << /F1 4 0 R >> >>",
            b"BT /F1 24 Tf 100 520 Td (SECRET-DAMAGED) Tj ET",
        );
        // 6: an image whose samples cannot be decoded.
        pdf.stream(
            "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
             /BitsPerComponent 8 /Filter /FlateDecode",
            b"not a deflate stream",
        );
        // 7, 8: a Type 3 font whose procedure for A is not a stream.
        pdf.add("<< /Length 0 >>");
        pdf.add(
            "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
             /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /a 7 0 R >> \
             /Encoding << /Type /Encoding /Differences [65 /a] >> /FirstChar 65 /LastChar 65 \
             /Widths [1000] /Resources << >> >>",
        );
        // 9: a Type 0 font without its descendant.
        pdf.add("<< /Type /Font /Subtype /Type0 /BaseFont /Damaged /Encoding /Identity-H >>");
        let content = pdf.stream("", content.as_bytes());
        let (src, digest) = pdf.finish(
            &dir.path().join("damaged.pdf"),
            &format!("/Contents {content} 0 R /Resources << {resources} >>"),
            "",
        );
        let error = redact_regions(dir.path(), &src, &digest, &["1:90,240,400,290"])
            .expect_err("content that cannot be read fails the redaction");
        assert!(
            error.to_string().contains(&format!("the {what} ")),
            "{what}: {error}"
        );
        assert_eq!(
            fs::read_dir(dir.path()).expect("list").count(),
            1,
            "{what}: nothing written"
        );
    }
}

#[test]
fn find_fails_when_a_page_shows_text_in_a_font_it_cannot_read() {
    // A page shows a name in a damaged font: its words cannot all be found, so a redaction
    // that promises every match cannot run. It used to find the other words and succeed.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let damaged =
        pdf.add("<< /Type /Font /Subtype /Type0 /BaseFont /Damaged /Encoding /Identity-H >>");
    let mut content = b"BT /F0 24 Tf 100 520 Td <00530045> Tj ET ".to_vec();
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    let (src, _) = pdf.finish(
        &dir.path().join("find.pdf"),
        &format!(
            "/Contents {content} 0 R /Resources << /Font << /F0 {damaged} 0 R /F1 4 0 R >> >>"
        ),
        "",
    );
    let error = run(dir.path(), &["redact", &src, "--find", "unrelated"])
        .expect_err("words that cannot all be read cannot all be found");
    assert!(error.to_string().contains("cannot be read"), "{error}");
    assert_eq!(
        fs::read_dir(dir.path()).expect("list").count(),
        1,
        "nothing written"
    );
}

/// A page showing the secret and an unrelated line, with an image whose samples cannot be
/// decoded placed at `place`, the lower left corner of a 100 pt square in page space (the
/// secret's region, `1:90,240,400,290` from the top, spans 502 to 552 from the bottom).
fn page_with_a_damaged_image(dir: &Path, place: &str) -> (String, String) {
    let mut pdf = one_page();
    let image = pdf.stream(
        "/Type /XObject /Subtype /Image /Width 4 /Height 4 /ColorSpace /DeviceGray \
         /BitsPerComponent 8 /Filter /FlateDecode",
        b"not a deflate stream",
    );
    let mut content = format!("q 100 0 0 100 {place} cm /Im Do Q ").into_bytes();
    content.extend_from_slice(b"BT /F1 24 Tf 100 520 Td (SECRET-DEEP) Tj ET ");
    content.extend_from_slice(UNRELATED);
    let content = pdf.stream("", &content);
    pdf.finish(
        &dir.join("damaged-image.pdf"),
        &format!(
            "/Contents {content} 0 R /Resources << /Font << /F1 4 0 R >> \
             /XObject << /Im {image} 0 R >> >>"
        ),
        "",
    )
}

#[test]
fn find_redacts_beside_an_image_it_cannot_read() {
    // The image cannot hold words, so every word can still be found: the secret goes and the
    // image stays as it was. A page with any unreadable image used to refuse.
    let dir = tempfile::tempdir().expect("tempdir");
    let (src, _) = page_with_a_damaged_image(dir.path(), "450 50");
    let result = run(dir.path(), &["redact", &src, "--find", "SECRET-DEEP"]).expect("redact");
    assert_eq!(hits(&result), 1);
    let doc = Document::open(output(&result)).expect("redacted PDF");
    assert_eq!(words(&doc), ["unrelated-visible-line"]);
    assert_streams_omit(&doc, b"SECRET");
}

#[test]
fn a_region_refuses_an_image_it_cannot_read_only_where_the_image_meets_it() {
    // Away from the region the image cannot change what the region shows; over it, what the
    // image draws there cannot be checked, so nothing is written.
    let away = tempfile::tempdir().expect("tempdir");
    let (src, digest) = page_with_a_damaged_image(away.path(), "450 50");
    let result = redact_regions(away.path(), &src, &digest, &["1:90,240,400,290"]).expect("redact");
    let doc = Document::open(output(&result)).expect("redacted PDF");
    assert_eq!(words(&doc), ["unrelated-visible-line"]);
    let over = tempfile::tempdir().expect("tempdir");
    let (src, digest) = page_with_a_damaged_image(over.path(), "150 480");
    let error = redact_regions(over.path(), &src, &digest, &["1:90,240,400,290"])
        .expect_err("an image over the region that cannot be read");
    assert!(error.to_string().contains("the image "), "{error}");
    assert_eq!(
        fs::read_dir(over.path()).expect("list").count(),
        1,
        "nothing written"
    );
}

#[test]
fn an_image_only_a_removed_type3_glyph_drew_leaves_the_file() {
    // Glyph a of a Type 3 font draws an image, glyph b a bar; the page shows both, and the
    // region covers only a. The image went on sitting in the font's resources after its glyph
    // was removed.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = one_page();
    let image = pdf.stream(
        "/Type /XObject /Subtype /Image /Width 4 /Height 2 /BitsPerComponent 8 \
         /ColorSpace /DeviceGray",
        b"SIGNATUR",
    );
    let a = pdf.stream(
        "",
        b"1000 0 0 0 0 0 1000 1000 d1 q 1000 0 0 1000 0 0 cm /Sig Do Q",
    );
    let b = pdf.stream("", b"1000 0 0 0 1000 1000 d1 0 0 1000 200 re f");
    let font = pdf.add(&format!(
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
         /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /a {a} 0 R /b {b} 0 R >> \
         /Encoding << /Type /Encoding /Differences [65 /a /b] >> /FirstChar 65 /LastChar 66 \
         /Widths [1000 1000] /Resources << /XObject << /Sig {image} 0 R >> >> >>"
    ));
    let content = pdf.stream(
        "",
        b"BT /T 40 Tf 100 520 Td (A) Tj ET BT /T 40 Tf 100 300 Td (B) Tj ET",
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("type3.pdf"),
        &format!("/Contents {content} 0 R /Resources << /Font << /T {font} 0 R /F1 4 0 R >> >>"),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:90,210,150,280"]).expect("redact");
    let bytes = fs::read(output(&result)).expect("output");
    let doc = Document::load(bytes).expect("redacted PDF");
    for id in doc.object_ids() {
        if let Ok(Some(stream)) = doc.resolve_stream(&Object::Reference(id)) {
            let data = doc.decode_stream(&stream).expect("decode").data;
            assert!(
                !data.windows(8).any(|window| window == b"SIGNATUR"),
                "the image only the removed glyph drew is still in object {}",
                id.num
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_font_sharing_a_pruned_program_loses_the_records_of_the_glyphs_it_lost() {
    // Two font dictionaries, as a producer writes one per page, share one subset program and
    // keep a ToUnicode and widths each. Font A shows "XQZvw", which goes; font B never showed
    // it, and its records went on naming the letters the program no longer draws.
    const KEPT: &str = "Patient name";
    const GONE: &str = "XQZvw";
    const OTHER: &str = "Monday";
    // A letter the subset holds and nothing shows, so neither font's widths are a record of
    // shown glyphs alone.
    const NEVER: &str = "F";
    let source =
        pdf_font::Font::parse(fs::read("/System/Library/Fonts/Helvetica.ttc").expect("font"))
            .expect("parse");
    let mut letters: Vec<char> = Vec::new();
    for letter in KEPT
        .chars()
        .chain(GONE.chars())
        .chain(OTHER.chars())
        .chain(NEVER.chars())
    {
        if !letters.contains(&letter) {
            letters.push(letter);
        }
    }
    let gids: Vec<u16> = letters
        .iter()
        .map(|&letter| source.glyph_for_char(letter).expect("glyph"))
        .collect();
    let subset = pdf_font::subset_truetype(&source, &gids).expect("subset");
    let widths_by_glyph = subset.pdf_widths();
    let first = letters.iter().map(|&l| l as u32).min().expect("codes");
    let last = letters.iter().map(|&l| l as u32).max().expect("codes");
    let mut widths = vec!["0".to_owned(); (last - first) as usize + 1];
    for (&letter, &gid) in letters.iter().zip(&gids) {
        let new = subset.new_gid(gid).expect("subset glyph");
        widths[(letter as u32 - first) as usize] =
            format!("{}", widths_by_glyph[usize::from(new)].round());
    }
    let all: String = letters.iter().collect();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pdf = Raw::default();
    for _ in 0..3 {
        pdf.reserve();
    }
    let file = pdf.stream(&format!("/Length1 {}", subset.data.len()), &subset.data);
    let descriptor = pdf.add(&format!(
        "<< /Type /FontDescriptor /FontName /ABCDEF+Helvetica /Flags 32 \
         /FontBBox [-951 -481 1445 1122] /ItalicAngle 0 /Ascent 770 /Descent -230 \
         /CapHeight 717 /StemV 80 /FontFile2 {file} 0 R >>"
    ));
    let mut fonts = Vec::new();
    for _ in 0..2 {
        let to_unicode = pdf.stream("", &letters_to_unicode(&all));
        fonts.push(pdf.add(&format!(
            "<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Helvetica /FirstChar {first} \
             /LastChar {last} /Widths [{}] /Encoding /WinAnsiEncoding \
             /FontDescriptor {descriptor} 0 R /ToUnicode {to_unicode} 0 R >>",
            widths.join(" ")
        )));
    }
    let stream = pdf.stream(
        "",
        format!(
            "BT /A 24 Tf 72 700 Td ({KEPT}) Tj 0 -60 Td ({GONE}) Tj ET \
             BT /B 24 Tf 72 520 Td ({OTHER}) Tj ET"
        )
        .as_bytes(),
    );
    let (src, digest) = pdf.finish(
        &dir.path().join("shared.pdf"),
        &format!(
            "/Contents {stream} 0 R /Resources << /Font << /A {} 0 R /B {} 0 R >> >>",
            fonts[0], fonts[1]
        ),
        "",
    );
    let result = redact_regions(dir.path(), &src, &digest, &["1:66,128,250,162"]).expect("redact");
    assert_eq!(result["removed"]["glyphs"], 5);
    let candidate = Document::open(output(&result)).expect("candidate");
    let other = page_font(&candidate, b"B");
    let texts = font_texts(&candidate, &other);
    for gone in GONE.chars() {
        assert!(!texts.contains(&gone.to_string()), "{gone}: {texts:?}");
    }
    for kept in OTHER.chars() {
        assert!(texts.contains(&kept.to_string()), "{kept}: {texts:?}");
    }
    let first = candidate
        .resolve_key(&other, b"FirstChar")
        .expect("first")
        .as_i64()
        .expect("number");
    let widths = candidate.resolve_key(&other, b"Widths").expect("widths");
    let widths = widths.as_array().expect("array");
    for gone in GONE.chars() {
        let width = usize::try_from(gone as i64 - first)
            .ok()
            .and_then(|at| widths.get(at))
            .and_then(Object::as_f64)
            .unwrap_or(0.0);
        assert_eq!(width, 0.0, "{gone}'s width stays");
    }
}

/// A page image under text that is replaced stays as it is, whether or not it can be read: the
/// white box covers it. Cutting every scan behind a common word made a book's file fifty times
/// as large.
#[test]
fn editing_text_over_an_image_leaves_the_image_alone() {
    let home = tempfile::tempdir().expect("temporary home");
    let mut image = pdf_core::Dict::new();
    image.insert("Subtype", Object::name("Image"));
    image.insert("Width", 4);
    image.insert("Height", 4);
    image.insert("BitsPerComponent", 8);
    image.insert("ColorSpace", Object::name("DeviceRGB"));
    image.insert("Filter", Object::name("DCTDecode"));
    let bytes = b"not a JPEG, kept to the byte".to_vec();
    let mut builder = PdfBuilder::new();
    builder
        .page(200.0, 200.0)
        .image_xobject(
            [0.0, 0.0, 200.0, 200.0],
            pdf_core::Stream::new(image, bytes.clone()),
        )
        .text(40.0, 100.0, "old word");
    let source = builder.save(home.path().join("scan.pdf"));
    let args = [
        "edit",
        "text",
        &source.to_string_lossy(),
        "--find",
        "old",
        "--replace",
        "new",
    ];
    let result = run(home.path(), &args).expect("edit over an image");
    assert_eq!(result["replacements"], 1);
    let doc = Document::open(output(&result)).expect("open output");
    assert!(words(&doc).contains(&"new".to_owned()));
    let kept = doc.object_ids().into_iter().any(
        |id| matches!(doc.get(id), Ok(Object::Stream(stream)) if stream.raw() == bytes.as_slice()),
    );
    assert!(kept, "the image is still there");
}

/// A JPEG scan stays a JPEG when it is cut, rounded as it was: about its size, the same to look
/// at, and white inside the region. Kept to the last bit it was several times as large.
#[test]
fn a_cut_jpeg_scan_keeps_its_size_and_its_look() {
    let before = jpeg_scan(&grain(), 70);
    let shown = |jpeg: &[u8]| {
        pdf_codec::decode_dct(jpeg, &pdf_codec::DctParams::default())
            .expect("a JPEG")
            .data
    };
    let old = shown(before.raw());
    let (images, doc, [source, cut]) = cut(before, "20,40,120,60");
    assert!(cut < source * 5 / 4, "{source} bytes became {cut}");
    let [image] = images.as_slice() else {
        panic!("{} images", images.len());
    };
    let new = shown(&doc.decode_stream(image).expect("image").data);
    let (mut most, mut inside) = (0, 0);
    for (at, (old, new)) in old.iter().zip(&new).enumerate() {
        let (x, y) = (at / 3 % 400, at / 3 / 400);
        if (40..240).contains(&x) && (80..120).contains(&y) {
            inside += 1;
            assert_eq!(*new, 255, "a sample of {x}, {y} shows");
        } else if !(32..248).contains(&x) || !(72..128).contains(&y) {
            most = most.max(old.abs_diff(*new));
        }
    }
    assert_eq!(inside, 200 * 40 * 3);
    assert!(most <= 12, "a kept sample moved by {most}");
}

/// No whole block of a JPEG lies in a region this thin, so none could prove it was cut: the
/// image is kept to the last bit instead.
#[test]
fn a_region_thinner_than_a_jpeg_block_is_cut_exactly() {
    let (images, doc, _) = cut(jpeg_scan(&grain(), 70), "20,41,120,43");
    let data = doc.decode_stream(&images[0]).expect("image").data;
    assert_eq!(data.len(), 400 * 400 * 3, "samples, not a JPEG");
    let row = |y: usize| &data[(y * 400 + 40) * 3..(y * 400 + 240) * 3];
    assert!((82..86).all(|y| row(y).iter().all(|&sample| sample == 255)));
    assert!(row(81).iter().chain(row(86)).any(|&sample| sample != 255));
}

/// The colour a mask hides is evened out from the cut image: a region in the hidden part stays
/// white, and the colour it held is not spread over the rest.
#[test]
fn a_masked_scan_is_white_where_it_was_cut() {
    let mut rgb = grain();
    for (at, pixel) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        if (40..240).contains(&(at % 400)) && (80..120).contains(&(at / 400)) {
            *pixel = [255, 0, 0];
        }
    }
    let mut image = jpeg_scan(&rgb, 60);
    let coded = image.raw().len();
    let mut mask = Dict::new();
    mask.insert("Subtype", Object::name("Image"));
    mask.insert("Width", 400);
    mask.insert("Height", 400);
    mask.insert("BitsPerComponent", 8);
    mask.insert("ColorSpace", Object::name("DeviceGray"));
    let alpha = (0..400 * 400).map(|at| if at / 400 < 300 { 0 } else { 255 });
    let mask = Stream::new(mask, alpha.collect());
    image.dict.insert("SMask", mask);
    let (images, doc, [source, cut]) = cut(image, "20,40,120,60");
    assert!(cut < source, "{source} bytes became {cut}");
    let (masks, colours): (Vec<_>, Vec<_>) = images
        .iter()
        .partition(|image| image.dict.get_i64(b"BitsPerComponent") == Some(1));
    assert_eq!(
        (masks.len(), colours.len()),
        (1, 1),
        "the mask has two levels"
    );
    let left = colours[0].raw().len();
    assert!(
        left < coded / 3,
        "a colour layer of {coded} bytes became {left}"
    );
    let jpeg = doc.decode_stream(colours[0]).expect("colour").data;
    let shown = pdf_codec::decode_dct(&jpeg, &pdf_codec::DctParams::default())
        .expect("a JPEG")
        .data;
    for (at, [red, green, _]) in shown.as_chunks::<3>().0.iter().enumerate() {
        let (x, y) = (at % 400, at / 400);
        if (40..240).contains(&x) && (80..120).contains(&y) {
            assert_eq!([*red, *green], [255, 255], "{x}, {y} shows");
        }
        // The scan's own blocks had spread its red as far as one of them reaches.
        let far = !(24..256).contains(&x) || !(64..136).contains(&y);
        assert!(
            !far || red.abs_diff(*green) < 60,
            "{x}, {y} took the colour of the cut"
        );
    }
}

/// A black and white scan stays one bit to a sample.
#[test]
fn a_cut_fax_page_is_still_black_and_white() {
    let mut dict = Dict::new();
    dict.insert("Subtype", Object::name("Image"));
    dict.insert("Width", 400);
    dict.insert("Height", 400);
    dict.insert("BitsPerComponent", 1);
    dict.insert("ColorSpace", Object::name("DeviceGray"));
    let rows = (0..400).flat_map(|y| [if y % 40 < 8 { 0x0F } else { 0xFF }; 50]);
    let (images, doc, _) = cut(Stream::new(dict, rows.collect()), "20,40,120,60");
    assert!(
        images[0].raw().len() < 1000,
        "20,000 bytes of bits are coded"
    );
    assert_eq!(images[0].dict.get_i64(b"BitsPerComponent"), Some(1));
    let page = doc.page(0).expect("page");
    let image = pdf_render::render_page(
        &doc,
        &pdf_interp::Interpreter::new(),
        &page,
        &pdf_render::RenderOptions {
            dpi: 144.0,
            ..Default::default()
        },
    )
    .expect("render");
    assert_eq!(
        image.pixel(2, 82),
        Some([0, 0, 0, 255]),
        "ink beside the cut"
    );
    assert_eq!(image.pixel(6, 82), Some([255, 255, 255, 255]), "paper");
    assert_eq!(image.pixel(2, 100), Some([255, 255, 255, 255]), "paper");
}

/// However coarse a scan was, and with a region on it too thin to hold a block of a JPEG, it
/// does not grow by half.
#[test]
fn a_coarse_scan_and_a_thin_region_do_not_grow_the_file() {
    for quality in [30, 50, 85] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut builder = PdfBuilder::new();
        builder
            .page(200.0, 200.0)
            .image_xobject([0.0, 0.0, 200.0, 200.0], jpeg_scan(&grain(), quality));
        let source = builder.save(dir.path().join("scan.pdf"));
        let bytes = fs::read(&source).expect("source");
        let digest = goat_common::selection::sha256(&bytes);
        let source = source.to_string_lossy();
        let args = [
            "redact",
            &source,
            "--region",
            "1:20,40,120,60",
            "--region",
            "1:20,101,120,103",
            "--if-sha256",
            &digest,
        ];
        let result = run(dir.path(), &args).expect("redact");
        let cut = fs::metadata(output(&result)).expect("result").len();
        assert!(
            cut < bytes.len() as u64 * 3 / 2,
            "{quality}: {} became {cut}",
            bytes.len()
        );
    }
}

/// Two pages that differ only in what is cut from them come out the same to the last byte, in
/// the colour a mask hides too: a mask read before it was cut decided what became of that.
#[test]
fn nothing_outside_a_region_tells_what_was_inside() {
    let scan = |letters: bool| {
        let mut rgb = grain();
        let mut alpha = vec![0; 400 * 400];
        for at in 0..400 * 400 {
            let (x, y) = (at % 400, at / 400);
            if letters && (42..238).contains(&x) && (82..118).contains(&y) && x % 9 < 4 {
                alpha[at] = 255;
                rgb[at * 3..at * 3 + 3].copy_from_slice(&[10, 0, 90]);
            }
            if y > 300 && x % 11 < 5 {
                alpha[at] = 255;
            }
        }
        // Coded exactly, so the two differ in the region alone before they are cut.
        let color = pdf_codec::JpegColor::Rgb;
        let rounding = pdf_codec::JpegRounding::Quality(70);
        let jpeg = pdf_codec::encode_jpeg_blocks(&rgb, 400, 400, color, rounding).expect("encode");
        let mut image = Stream::new(jpeg_scan(&rgb, 70).dict, jpeg);
        let mut mask = Dict::new();
        mask.insert("Subtype", Object::name("Image"));
        mask.insert("Width", 400);
        mask.insert("Height", 400);
        mask.insert("BitsPerComponent", 8);
        mask.insert("ColorSpace", Object::name("DeviceGray"));
        image.dict.insert("SMask", Stream::new(mask, alpha));
        let (images, ..) = cut(image, "20,40,120,60");
        let mut images: Vec<Vec<u8>> = images.iter().map(|image| image.raw().to_vec()).collect();
        images.sort();
        images
    };
    assert!(scan(true) == scan(false), "the cut images differ");
}

/// A JPEG whose numbers are not its colours is not rounded a second time as coarsely as the
/// first: that would lose as much again.
#[test]
fn a_scan_in_other_colours_is_not_rounded_as_coarsely_twice() {
    let gray: Vec<u8> = grain().iter().step_by(3).copied().collect();
    let color = pdf_codec::JpegColor::Gray;
    let jpeg = pdf_codec::encode_jpeg(&gray, 400, 400, color, 40, None).expect("encode");
    let shown = |jpeg: &[u8]| {
        pdf_codec::decode_dct(jpeg, &pdf_codec::DctParams::default())
            .expect("a JPEG")
            .data
    };
    let held = shown(&jpeg);
    let mut dict = jpeg_scan(&grain(), 70).dict;
    dict.insert("ColorSpace", Object::name("DeviceGray"));
    dict.insert("Decode", vec![Object::Real(0.5), Object::Integer(1)]);
    let (images, doc, _) = cut(Stream::new(dict, jpeg), "20,40,120,60");
    let new = shown(&doc.decode_stream(&images[0]).expect("image").data);
    let (mut sum, mut count) = (0.0, 0.0);
    for (at, (&held, &new)) in held.iter().zip(&new).enumerate() {
        if at / 400 > 136 {
            let meant = 127.5 + f64::from(held) / 2.0;
            sum += (meant - f64::from(new)).powi(2);
            count += 1.0;
        }
    }
    assert!(sum < count * 4.0, "off by {} on average", sum / count);
}

/// A scan of three printed lines, one word each, as wide as its letters, at 2 samples a point
/// on a page 200 points square. Its hidden text sits `low` points low. In `joined` the i of the
/// middle word, whose dot is all that rises above it, touches the i below.
fn low_text_scan(
    dir: &Path,
    low: f64,
    [joined, upright, large]: [bool; 3],
    words: [&str; 3],
) -> (String, Vec<u8>) {
    let mut gray = vec![230u8; 400 * 400];
    let mut ink = |x: std::ops::Range<usize>, y: std::ops::Range<usize>| {
        for y in y {
            for x in x.clone() {
                gray[if upright {
                    x * 400 + 399 - y
                } else {
                    y * 400 + x
                }] = 40;
            }
        }
    };
    for line in 0..3 {
        let top = 100 + line * 32;
        // Letters 16 samples tall, the first 24 but in a word that is `joined`, and an i with
        // its dot.
        let short = if joined && line == 1 { 8 } else { 0 };
        ink(100..108, top + short..top + 24);
        for letter in 1..4 {
            ink(100 + letter * 14..108 + letter * 14, top + 8..top + 24);
        }
        ink(158..163, top + 11..top + 24);
        ink(158..163, top + 1..top + 6);
    }
    if joined {
        ink(159..162, 150..176);
    }
    let mut content = String::from("q 200 0 0 200 0 0 cm /Im1 Do Q BT 3 Tr /F1 12 Tf ");
    for (line, word) in words.iter().enumerate() {
        let down = 50.0 + line as f64 * 16.0 + 12.0 + low;
        let matrix = if upright {
            format!("0 -1 1 0 {} 150", 200.0 - down)
        } else {
            format!("1 0 0 1 50 {}", 200.0 - down)
        };
        content += &format!("{matrix} Tm ({word}) Tj ");
    }
    content += "ET";
    let mut pdf = one_page();
    let image = pdf.stream(
        "/Subtype /Image /Width 400 /Height 400 /BitsPerComponent 8 /ColorSpace /DeviceGray",
        &gray,
    );
    let stream = pdf.stream("", content.as_bytes());
    let (source, _) = pdf.finish(
        &dir.join("scan.pdf"),
        &format!(
            "/MediaBox [0 0 200 200] /UserUnit {} /Contents {stream} 0 R /Resources << \
             /Font << /F1 4 0 R >> /XObject << /Im1 {image} 0 R >> >>",
            if large { 2 } else { 1 }
        ),
        "",
    );
    (source, gray)
}

/// The text of a scan sits beside what is printed: the box covers the printed word, its dot
/// too, and leaves the lines beside it and what they say.
#[test]
fn a_match_on_a_scan_covers_the_printed_word() {
    for how in [
        [false, false, false],
        [true, false, false],
        [false, true, false],
        [false, false, true],
    ] {
        let [_, upright, _] = how;
        let dir = tempfile::tempdir().expect("tempdir");
        let (source, gray) = low_text_scan(dir.path(), 3.0, how, ["above", "secret", "below"]);
        let result = run(dir.path(), &["redact", &source, "--find", "secret"]).expect("redact");
        let doc = Document::open(output(&result)).expect("open");
        assert_eq!(words(&doc), ["above", "below"], "{how:?}");
        let image = doc
            .object_ids()
            .into_iter()
            .filter_map(|id| doc.get(id).ok()?.as_stream().cloned())
            .find(|stream| stream.dict.get_name(b"Subtype") == Some(b"Image"))
            .expect("the image");
        let left = doc.decode_stream(&image).expect("samples").data;
        let at = |data: &[u8], x: usize, y: usize| {
            data[if upright {
                x * 400 + 399 - y
            } else {
                y * 400 + x
            }]
        };
        for y in 100..190 {
            for x in 95..170 {
                let (now, before) = (at(&left, x, y), at(&gray, x, y));
                if (132..156).contains(&y) && before == 40 {
                    assert_eq!(now, 255, "{how:?}: {x}, {y} still shows");
                } else if y < 125 {
                    assert_eq!(now, before, "{how:?}: {x}, {y} of the line above");
                }
            }
        }
        // Most of the line below stays: the text of the match reached 3 points into it.
        let kept = (172..188).filter(|&y| at(&left, 102, y) == 40).count();
        assert!(kept >= 12, "{how:?}: {kept} rows of the line below");
        let warnings = result["warnings"].to_string();
        assert!(!warnings.contains("not certain"), "{warnings}");
    }
}

/// Text said to be where nothing is printed, or squeezed to less than its letters take, is
/// named, for its word may show elsewhere.
#[test]
fn a_match_that_does_not_fit_the_print_of_a_scan_is_reported() {
    for (gray, squeeze) in [([230; 4], 100), ([230, 40, 230, 230], 20)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        let image = pdf.stream(
            "/Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace /DeviceGray",
            &gray,
        );
        let stream = pdf.stream(
        "",
        format!("q 200 0 0 200 0 0 cm /Im1 Do Q BT 3 Tr {squeeze} Tz /F1 12 Tf 95 95 Td (secret) Tj ET").as_bytes(),
    );
        let (source, _) = pdf.finish(
            &dir.path().join("blank.pdf"),
            &format!(
                "/MediaBox [0 0 200 200] /Contents {stream} 0 R /Resources << \
             /Font << /F1 4 0 R >> /XObject << /Im1 {image} 0 R >> >>"
            ),
            "",
        );
        let result = run(dir.path(), &["redact", &source, "--find", "secret"]).expect("redact");
        let warning = result["warnings"][0].as_str().expect("a warning");
        assert!(warning.starts_with("It is not certain"), "{warning}");
    }
}

/// A signature or a watermark over text a reader sees hides none of it: the box stays that of
/// the text, and so do the words beside it.
#[test]
fn an_image_that_lets_text_through_does_not_grow_its_box() {
    let redacted = |over: &str| {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pdf = one_page();
        // One stroke that rises across the page.
        let stroke: Vec<u8> = (0..60u32 * 60)
            .map(|at| {
                if (at / 60 + at % 60 / 2).abs_diff(40) < 2 {
                    255
                } else {
                    0
                }
            })
            .collect();
        let mask = pdf.stream(
            "/Subtype /Image /Width 60 /Height 60 /BitsPerComponent 8 /ColorSpace /DeviceGray",
            &stroke,
        );
        let image = pdf.stream(
            &format!(
                "/Subtype /Image /Width 60 /Height 60 /BitsPerComponent 8 \
                 /ColorSpace /DeviceGray /SMask {mask} 0 R"
            ),
            &[20; 60 * 60],
        );
        let content = format!(
            "BT /F1 12 Tf 50 120 Td (line above) Tj 0 -20 Td (the secret word) Tj \
             0 -20 Td (line below) Tj ET {over}"
        );
        let stream = pdf.stream("", content.as_bytes());
        let (source, _) = pdf.finish(
            &dir.path().join("signed.pdf"),
            &format!(
                "/MediaBox [0 0 200 200] /Contents {stream} 0 R /Resources << \
                 /Font << /F1 4 0 R >> /XObject << /Im1 {image} 0 R >> >>"
            ),
            "",
        );
        let result = run(dir.path(), &["redact", &source, "--find", "secret"]).expect("redact");
        let doc = Document::open(output(&result)).expect("open");
        (
            result["regions"][0]["rect"].clone(),
            words(&doc),
            result["warnings"].clone(),
        )
    };
    let plain = redacted("");
    assert_eq!(plain.1, ["line", "above", "the", "word", "line", "below"]);
    assert_eq!(redacted("q 110 0 0 60 45 80 cm /Im1 Do Q"), plain);
}

/// Text halfway between two printed lines may stand for a word on either: its box is named.
#[test]
fn a_match_between_two_lines_of_a_scan_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let how = [false; 3];
    let (source, _) = low_text_scan(dir.path(), 7.5, how, ["above", "secret", "below"]);
    let result = run(dir.path(), &["redact", &source, "--find", "secret"]).expect("redact");
    let warning = result["warnings"][0].as_str().expect("a warning");
    assert!(warning.starts_with("It is not certain"), "{warning}");
}
