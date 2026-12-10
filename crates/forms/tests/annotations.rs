use std::ffi::OsString;
use std::path::Path;

use goat_common::{Ctx, GoatError, Registry};
use goat_fixtures::PdfBuilder;
use pdf_core::{Document, Object};
use serde_json::{Map, Value, json};

fn run(home: &Path, args: &[&str]) -> Result<Map<String, Value>, GoatError> {
    let mut registry = Registry::new();
    pdf_forms::register(&mut registry);
    let cli = registry.into_cli(
        clap::Command::new("pdf-goat"),
        &["form", "annotate", "pages"],
        &[],
    );
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    cli.parse(&args)
        .unwrap_or_else(|e| panic!("{e:?}"))
        .run(&Ctx::new(home))
}
fn source(home: &Path) -> String {
    let mut builder = PdfBuilder::new();
    builder
        .page(595.0, 842.0)
        .text(72.0, 72.0, "Hello World")
        .link_uri([72.0, 80.0, 120.0, 100.0], "https://example.com");
    builder.page(595.0, 842.0).text(72.0, 72.0, "hello again");
    builder
        .save(home.join("base.pdf"))
        .to_string_lossy()
        .into_owned()
}
fn output(result: &Map<String, Value>) -> &str {
    result["outputs"][0].as_str().expect("output")
}

#[test]
fn markup_search_respects_page_selection_and_delete_keeps_links() {
    let home = tempfile::tempdir().expect("tempdir");
    let source = source(home.path());
    let marked = run(
        home.path(),
        &[
            "annotate",
            "highlight",
            &source,
            "--find",
            "hello",
            "--pages",
            "2",
        ],
    )
    .expect("highlight");
    assert_eq!(marked["marks"], 1);
    let listed = run(home.path(), &["annotate", "list", output(&marked)]).expect("list");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["annotations"][0]["page"], 2);
    assert_eq!(listed["annotations"][0]["type"], "Highlight");
    let removed = run(
        home.path(),
        &[
            "annotate",
            "delete",
            output(&marked),
            "--type",
            "highlight",
            "--pages",
            "2",
        ],
    )
    .expect("delete");
    assert_eq!(removed["removed"], 1);
    let doc = Document::open(output(&removed)).expect("output");
    let page = doc.page(0).expect("page");
    let annots = doc.resolve_key(&page.dict, b"Annots").expect("annotations");
    let links = annots
        .as_array()
        .expect("array")
        .iter()
        .filter(|a| {
            doc.resolve_dict(a)
                .expect("resolve")
                .is_some_and(|d| d.get_name(b"Subtype") == Some(b"Link"))
        })
        .count();
    assert_eq!(links, 1);
}

#[test]
fn note_delete_removes_its_popup_but_not_other_annotations() {
    let home = tempfile::tempdir().expect("tempdir");
    let source = source(home.path());
    let note = run(
        home.path(),
        &[
            "annotate",
            "note",
            &source,
            "--at",
            "100,200",
            "--text",
            "Keep the source",
        ],
    )
    .expect("note");
    let rectangle = run(
        home.path(),
        &[
            "annotate",
            "rect",
            output(&note),
            "--rect",
            "100,400,200,450",
        ],
    )
    .expect("rect");
    let deleted = run(
        home.path(),
        &["annotate", "delete", output(&rectangle), "--type", "Text"],
    )
    .expect("delete");
    assert_eq!(deleted["removed"], 1);
    let list = run(home.path(), &["annotate", "list", output(&deleted)]).expect("list");
    assert_eq!(list["count"], 1);
    assert_eq!(list["annotations"][0]["type"], "Square");
    let doc = Document::open(output(&deleted)).expect("pdf");
    let page = doc.page(0).expect("page");
    let annots = doc.resolve_key(&page.dict, b"Annots").expect("annotations");
    assert!(annots.as_array().expect("array").iter().all(|a| {
        doc.resolve_dict(a)
            .expect("resolve")
            .is_none_or(|d| !matches!(d.get_name(b"Subtype"), Some(b"Popup" | b"Text")))
    }));
}

#[test]
fn area_highlight_keeps_opacity_color_and_exact_visible_bounds() {
    let home = tempfile::tempdir().expect("tempdir");
    let source = source(home.path());
    let marked = run(
        home.path(),
        &[
            "annotate",
            "area-highlight",
            &source,
            "--rect",
            "50,700,250,750",
            "--color",
            "0,1,0",
            "--opacity",
            "0.4",
        ],
    )
    .expect("area");
    let listed = run(home.path(), &["annotate", "list", output(&marked)]).expect("list");
    assert_eq!(
        listed["annotations"][0]["rect"],
        json!([49.0, 699.0, 251.0, 751.0])
    );
    let doc = Document::open(output(&marked)).expect("pdf");
    let page = doc.page(0).expect("page");
    let annots = doc.resolve_key(&page.dict, b"Annots").expect("annotations");
    let area = annots
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|o| doc.resolve_dict(o).expect("resolve"))
        .find(|d| d.get_name(b"Subtype") == Some(b"Square"))
        .expect("area");
    assert_eq!(area.get_f64(b"CA"), Some(0.4));
    assert_eq!(
        area.get_array(b"IC")
            .expect("color")
            .iter()
            .filter_map(Object::as_f64)
            .collect::<Vec<_>>(),
        vec![0.0, 1.0, 0.0]
    );
    let invalid = run(
        home.path(),
        &[
            "annotate",
            "area-highlight",
            &source,
            "--rect",
            "50,700,250,750",
            "--opacity",
            "2",
        ],
    )
    .expect_err("opacity rejected");
    assert_eq!(invalid.to_string(), "--opacity must be between 0 and 1");
}

#[test]
fn flatten_preserves_textbox_text_and_existing_page_text() {
    let home = tempfile::tempdir().expect("tempdir");
    let source = source(home.path());
    let textbox = run(
        home.path(),
        &[
            "annotate",
            "textbox",
            &source,
            "--rect",
            "100,300,300,360",
            "--text",
            "Retained note",
        ],
    )
    .expect("textbox");
    let flattened = run(home.path(), &["annotate", "flatten", output(&textbox)]).expect("flatten");
    let listed = run(home.path(), &["annotate", "list", output(&flattened)]).expect("list");
    assert_eq!(listed["count"], 0);
    let doc = Document::open(output(&flattened)).expect("pdf");
    let text = pdf_text::extract_page(&doc, 0, pdf_text::TextFlags::TEXT)
        .expect("extract")
        .text();
    assert!(text.contains("Hello World"), "{text}");
    assert!(text.contains("Retained note"), "{text}");
}

#[test]
fn rotated_pages_use_unrotated_annotation_coordinates() {
    let home = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(595.0, 842.0)
        .rotate(90)
        .text(72.0, 72.0, "Hello World");
    let source = builder.save(home.path().join("rotated.pdf"));
    let source = source.to_str().expect("path");
    let rectangle = run(
        home.path(),
        &["annotate", "rect", source, "--rect", "100,200,250,250"],
    )
    .expect("rectangle");
    let listed = run(home.path(), &["annotate", "list", output(&rectangle)]).expect("list");
    assert_eq!(
        listed["annotations"][0]["rect"],
        json!([99.0, 199.0, 251.0, 251.0])
    );
    let note = run(
        home.path(),
        &[
            "annotate",
            "note",
            source,
            "--at",
            "100,200",
            "--text",
            "Rotated note",
        ],
    )
    .expect("note");
    let listed = run(home.path(), &["annotate", "list", output(&note)]).expect("list");
    assert_eq!(
        listed["annotations"][0]["rect"],
        json!([100.0, 184.0, 116.0, 200.0])
    );
    let doc = Document::open(output(&note)).expect("note PDF");
    assert_eq!(doc.page(0).expect("page").rotation(), 90);
}

#[test]
fn exact_markup_keeps_every_selected_occurrence_without_marking_matching_words_elsewhere() {
    let home = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(120.0, 150.0, "repeat first-page");
    builder
        .page(612.0, 792.0)
        .text(120.0, 150.0, "repeat")
        .text(120.0, 220.0, "repeat second-range")
        .set_box("CropBox", [50.0, 100.0, 550.0, 700.0])
        .rotate(90);
    let src = builder.save(home.path().join("repeated.pdf"));
    let bytes = std::fs::read(&src).expect("original bytes");
    let digest = goat_common::selection::sha256(&bytes);
    let original = Document::open(&src).expect("original");
    let first = pdf_text::extract_page(&original, 0, pdf_text::TextFlags::SEARCH_FOR)
        .expect("first text")
        .search("repeat");
    let repeated = pdf_text::extract_page(&original, 1, pdf_text::TextFlags::SEARCH_FOR)
        .expect("second text")
        .search("repeat");
    assert_eq!(first.len(), 1);
    assert_eq!(repeated.len(), 2);
    let selected = [(1, repeated[1]), (0, first[0])];
    let arguments: Vec<_> = selected
        .iter()
        .map(|(page, quad)| {
            format!(
                "{}:{},{},{},{},{},{},{},{}",
                page + 1,
                quad.ul.x,
                quad.ul.y,
                quad.ur.x,
                quad.ur.y,
                quad.ll.x,
                quad.ll.y,
                quad.lr.x,
                quad.lr.y
            )
        })
        .collect();
    for (kind, subtype) in [
        ("highlight", "Highlight"),
        ("underline", "Underline"),
        ("strikeout", "StrikeOut"),
    ] {
        let out = home.path().join(format!("{kind}.pdf"));
        let result = run(
            home.path(),
            &[
                "annotate",
                kind,
                src.to_str().expect("path"),
                "--quad",
                &arguments[0],
                "--quad",
                &arguments[1],
                "--if-sha256",
                &digest,
                "-o",
                out.to_str().expect("path"),
            ],
        )
        .expect("exact selected markup");
        assert_eq!(result["marks"], 2);
        assert_eq!(result["source_sha256"], digest);
        assert_eq!(result["quads"][0]["page"], 2);
        assert_eq!(result["quads"][1]["page"], 1);
        let candidate = Document::open(&out).expect("reopen actual candidate bytes");
        let listed = run(
            home.path(),
            &["annotate", "list", out.to_str().expect("path")],
        )
        .expect("read back persisted markup");
        assert_eq!(listed["count"], 2);
        for (index, quad) in &selected {
            let page = candidate.page(*index).expect("page");
            let array = candidate
                .resolve_key(&page.dict, b"Annots")
                .expect("annotations");
            let annotations = array.as_array().expect("annotation array");
            assert_eq!(
                annotations.len(),
                1,
                "only the selected occurrence on page {}",
                index + 1
            );
            let annotation = candidate
                .resolve_dict(&annotations[0])
                .expect("resolve")
                .expect("annotation");
            assert_eq!(annotation.get_name(b"Subtype"), Some(subtype.as_bytes()));
            let actual: Vec<_> = annotation
                .get_array(b"QuadPoints")
                .expect("actual quads")
                .iter()
                .map(|v| v.as_f64().expect("coordinate"))
                .collect();
            let crop = page.crop_box();
            let expected: Vec<_> = [quad.ul, quad.ur, quad.ll, quad.lr]
                .iter()
                .flat_map(|p| [crop.x0 + p.x, crop.y1 - p.y])
                .collect();
            assert_eq!(actual.len(), 8);
            for (a, b) in actual.iter().zip(&expected) {
                assert!((a - b).abs() < 0.00001, "actual persisted quad {a} != {b}");
            }
            let record = listed["annotations"]
                .as_array()
                .expect("listed marks")
                .iter()
                .find(|record| record["page"].as_u64() == Some((*index + 1) as u64))
                .expect("selected page");
            let quads = record["quads"]
                .as_array()
                .expect("persisted canonical quads");
            assert_eq!(quads.len(), 1);
            let actual = quads[0].as_array().expect("one complete quad");
            let expected: Vec<_> = [quad.ul, quad.ur, quad.ll, quad.lr]
                .iter()
                .flat_map(|p| [p.x, p.y])
                .collect();
            assert_eq!(actual.len(), expected.len());
            for (value, expected) in actual.iter().zip(&expected) {
                assert!(
                    (value.as_f64().expect("coordinate") - expected).abs() < 0.00001,
                    "canonical readback preserves the selected occurrence"
                );
            }
            assert_eq!(
                pdf_text::extract_page(&candidate, *index, pdf_text::TextFlags::TEXT)
                    .expect("candidate text")
                    .text(),
                pdf_text::extract_page(&original, *index, pdf_text::TextFlags::TEXT)
                    .expect("original text")
                    .text()
            );
        }
        assert_eq!(candidate.page(1).expect("rotated page").rotation(), 90);
        assert_eq!(std::fs::read(&src).expect("original preserved"), bytes);
    }
}

#[test]
fn exact_markup_refuses_stale_source_degenerate_outside_and_truncated_quads() {
    let home = tempfile::tempdir().expect("tempdir");
    let src = source(home.path());
    let digest = goat_common::selection::sha256(&std::fs::read(&src).expect("source"));
    let out = home.path().join("rejected.pdf");
    for quad in [
        "1:1,1,2,1,1,2,2",
        "3:1,1,2,1,1,2,2,2",
        "1:1,1,2,1,2,2,1,2",
        "1:0,0,600,0,0,10,600,10",
        "1:1,1,1,1,1,1,1,1",
        "1:NaN,1,2,1,1,2,2,2",
    ] {
        run(
            home.path(),
            &[
                "annotate",
                "highlight",
                &src,
                "--quad",
                quad,
                "--if-sha256",
                &digest,
                "-o",
                out.to_str().expect("path"),
            ],
        )
        .expect_err("invalid exact geometry");
        assert!(!out.exists(), "{quad}");
    }
    run(
        home.path(),
        &[
            "annotate",
            "highlight",
            &src,
            "--quad",
            "1:1,1,2,1,1,2,2,2",
            "--if-sha256",
            &"0".repeat(64),
            "-o",
            out.to_str().expect("path"),
        ],
    )
    .expect_err("stale bytes");
    assert!(!out.exists());
}

#[test]
fn listing_keeps_an_annotation_whose_quadpoints_another_writer_left_incomplete() {
    let home = tempfile::tempdir().expect("tempdir");
    let mut builder = PdfBuilder::new();
    builder.page(200.0, 200.0).text(30.0, 60.0, "marked");
    let mut doc = builder.build();
    let mut highlight = pdf_core::Dict::new();
    highlight.insert("Type", Object::name("Annot"));
    highlight.insert("Subtype", Object::name("Highlight"));
    highlight.insert(
        "Rect",
        pdf_core::Rect::new(20.0, 130.0, 80.0, 150.0).to_object(),
    );
    highlight.insert(
        "QuadPoints",
        (0..6)
            .map(|n| Object::Real(f64::from(n)))
            .collect::<Vec<_>>(),
    );
    let highlight = doc.add(highlight);
    let mut page = doc.page(0).expect("page");
    page.dict
        .insert("Annots", vec![Object::Reference(highlight)]);
    doc.set(page.id, page.dict);
    let src = home.path().join("incomplete.pdf");
    doc.save(&src, &pdf_core::SaveOptions::default())
        .expect("fixture");
    let listed = run(
        home.path(),
        &["annotate", "list", src.to_str().expect("path")],
    )
    .expect("a malformed range does not fail the listing");
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["annotations"][0]["type"], "Highlight");
    assert!(listed["annotations"][0]["quads"].is_null());
}
