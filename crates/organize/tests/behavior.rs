use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::{Arg, ArgAction, Command};
use goat_common::{Cli, Ctx, Registry};
use goat_fixtures::{PdfBuilder, text_pages};
use pdf_core::{Dict, Document, Object, Rect, parse_content};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Case {
    directory: TempDir,
    cli: Cli,
    ctx: Ctx,
}

impl Case {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("isolated test directory");
        let ctx = Ctx::new(directory.path().join("home"));
        let mut registry = Registry::new();
        pdf_organize::register(&mut registry);
        let root = Command::new("pdf-goat")
            .arg(Arg::new("agent").long("agent").action(ArgAction::SetTrue));
        let cli = registry.into_cli(
            root,
            &[],
            &[
                ("pages", "layout"),
                ("get", "assets"),
                ("bookmarks", "outline"),
                ("links", "links"),
            ],
        );
        Self {
            directory,
            cli,
            ctx,
        }
    }
    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }
    fn text(&self, name: &str, labels: &[&str]) -> String {
        let path = self.path(name);
        std::fs::write(&path, text_pages(labels)).expect("write input");
        path.to_string_lossy().into_owned()
    }
    fn run(&self, args: &[&str]) -> Result<Value, String> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let call = self
            .cli
            .parse(&args)
            .map_err(|error| format!("{error:?}"))?;
        call.run(&self.ctx)
            .map(Value::Object)
            .map_err(|error| error.envelope_text())
    }
    fn output(&self, result: &Value) -> Document {
        let path = result["outputs"][0].as_str().expect("output path");
        load(Path::new(path))
    }
}

fn load(path: &Path) -> Document {
    Document::load(std::fs::read(path).expect("read PDF")).expect("valid output PDF")
}

/// Decode actual text-showing operands, including placed Form XObjects, rather than
/// comparing serialization or depending on text extraction's in-flight implementation.
fn shown_text(doc: &Document, content: &[u8], resources: &Dict, depth: usize) -> String {
    assert!(depth < 16, "acyclic fixture Forms");
    let mut text = String::new();
    for op in parse_content(content).expect("PDF content") {
        match op.operator.as_slice() {
            b"Tj" => {
                if let Some(value) = op.operands.first().and_then(Object::as_string) {
                    text.push_str(&value.to_text());
                }
            }
            b"TJ" => {
                for value in op
                    .operands
                    .first()
                    .and_then(Object::as_array)
                    .unwrap_or_default()
                {
                    if let Some(value) = value.as_string() {
                        text.push_str(&value.to_text());
                    }
                }
            }
            b"Do" => {
                let name = op
                    .operands
                    .first()
                    .and_then(Object::as_name)
                    .expect("XObject name");
                if let Some(objects) = resources
                    .get(b"XObject")
                    .and_then(|value| doc.resolve_dict(value).expect("resources"))
                    && let Some(object) = objects.get(name)
                {
                    let value = doc.resolve(object).expect("XObject");
                    if let Some(stream) = value.as_stream()
                        && stream.dict.get_name(b"Subtype") == Some(b"Form".as_slice())
                    {
                        let own = stream
                            .dict
                            .get(b"Resources")
                            .and_then(|value| doc.resolve_dict(value).expect("form resources"))
                            .unwrap_or_default();
                        text.push_str(&shown_text(
                            doc,
                            &doc.decode_stream(stream).expect("decode form").data,
                            &own,
                            depth + 1,
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    text
}

fn labels(doc: &Document) -> Vec<String> {
    doc.pages()
        .expect("pages")
        .iter()
        .map(|page| {
            shown_text(
                doc,
                &doc.page_content(page).expect("content"),
                &page.resources,
                0,
            )
        })
        .collect()
}

fn linked(case: &Case) -> String {
    let mut builder = PdfBuilder::new();
    builder
        .page(612.0, 792.0)
        .text(72.0, 72.0, "alpha")
        .link_uri([72.0, 100.0, 200.0, 120.0], "https://example.org")
        .link_goto([72.0, 130.0, 200.0, 150.0], 2);
    builder
        .page(612.0, 792.0)
        .text(72.0, 72.0, "beta")
        .link_goto([72.0, 130.0, 200.0, 150.0], 0);
    builder.page(612.0, 792.0).text(72.0, 72.0, "gamma");
    builder
        .outline(1, "Alpha", 1)
        .outline(2, "Beta", 2)
        .outline(1, "Gamma", 3);
    builder
        .save(case.path("linked.pdf"))
        .to_string_lossy()
        .into_owned()
}

/// A file of `objects` in order, numbered from 1, and its cross-reference table; object 1
/// is the catalog.
fn file_of(case: &Case, name: &str, objects: &[String]) -> String {
    let mut data = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(data.len());
        data.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
    }
    let xref = data.len();
    data.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        data.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    data.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    let path = case.path(name);
    std::fs::write(&path, data).expect("write input");
    path.to_string_lossy().into_owned()
}

#[test]
fn a_bookmark_to_a_name_forty_tree_levels_down_finds_its_page() {
    // The destination's name sits forty intermediate nodes down the name tree: deeper than
    // the 32 levels the lookup was cut at, after which the bookmark had no page.
    let case = Case::new();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /Names << /Dests 7 0 R >> >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 200 200] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R >>".to_owned(),
        "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>".to_owned(),
        "<< /Title (Deep) /Parent 5 0 R /Dest (deep) >>".to_owned(),
    ];
    for level in 0..40 {
        objects.push(format!("<< /Kids [{} 0 R] >>", 8 + level));
    }
    objects.push("<< /Names [(deep) [4 0 R /Fit]] >>".to_owned());
    let input = file_of(&case, "deep-names.pdf", &objects);
    let bookmarks = case.run(&["get", "bookmarks", &input]).expect("bookmarks");
    assert_eq!(
        bookmarks["bookmarks"],
        json!([{"level": 1, "title": "Deep", "page": 2}])
    );
}

#[test]
fn rotate_adds_to_a_rotation_inherited_seventy_levels_up() {
    // The page's only rotation is on the root, seventy page-tree levels up: deeper than the
    // 64 levels inheritance was followed.
    let case = Case::new();
    let mut objects = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_owned()];
    for level in 0..70 {
        let parent = if level == 0 {
            "/MediaBox [0 0 200 200] /Rotate 90".to_owned()
        } else {
            format!("/Parent {} 0 R", 1 + level)
        };
        objects.push(format!(
            "<< /Type /Pages /Kids [{} 0 R] /Count 1 {parent} >>",
            3 + level
        ));
    }
    objects.push("<< /Type /Page /Parent 71 0 R >>".to_owned());
    let input = file_of(&case, "deep-tree.pdf", &objects);
    let result = case
        .run(&["rotate", &input, "--deg", "90"])
        .expect("rotate");
    let rotated = case.output(&result);
    assert_eq!(rotated.page(0).expect("page").rotation(), 180);
}

#[test]
fn extract_selection_is_required_in_capabilities() {
    let case = Case::new();
    let map = case.cli.capabilities(Some("extract")).expect("schema");
    let pages = map["schemas"]["extract"]["arguments"]
        .as_array()
        .expect("arguments")
        .iter()
        .find(|arg| arg["name"] == "pages")
        .expect("page selector");
    assert_eq!(pages["flags"], json!(["--pages"]));
    assert_eq!(pages["required"], true);
    assert_eq!(pages["type"], "string");
}

#[test]
fn blank_rejects_out_of_range_counts_without_output() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one"]);
    let out = case.path("blank.pdf");
    for count in ["0", "-1"] {
        let error = case
            .run(&[
                "pages",
                "blank",
                &input,
                "--count",
                count,
                "-o",
                out.to_str().expect("path"),
            ])
            .expect_err("invalid count");
        assert_eq!(error, "--count must be 1 or more");
        assert!(!out.exists());
    }
}

#[test]
fn extraction_keeps_order_repeats_links_and_source_bytes() {
    let case = Case::new();
    let input = linked(&case);
    let original = std::fs::read(&input).expect("source bytes");
    let result = case
        .run(&["extract", &input, "--pages", "1,1,3"])
        .expect("extract");
    let out = case.output(&result);
    assert_eq!(labels(&out), ["alpha", "alpha", "gamma"]);
    assert_eq!(result["pages"], json!([1, 1, 3]));
    assert_eq!(out.version(), (1, 3));
    assert_eq!(std::fs::read(&input).expect("source after"), original);
    let output = result["outputs"][0].as_str().expect("path");
    let links = case.run(&["get", "links", output]).expect("links");
    assert_eq!(links["count"], 4);
    assert_eq!(links["links"][1]["target_page"], 2);
    assert_eq!(links["links"][3]["target_page"], 2);
}

#[test]
fn an_extract_whose_output_name_is_taken_leaves_nothing_behind() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two"]);
    let blocked = case.path("out.pdf");
    std::fs::create_dir(&blocked).expect("blocking directory");
    let error = case
        .run(&[
            "extract",
            &input,
            "--pages",
            "1",
            "-o",
            blocked.to_str().expect("path"),
        ])
        .expect_err("the name is taken");
    assert!(error.starts_with("FileExistsError:"), "{error}");
    assert!(blocked.is_dir());
    let left: Vec<_> = std::fs::read_dir(blocked.parent().expect("case directory"))
        .expect("list")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".part"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn deletion_preserves_remaining_order_and_source() {
    let case = Case::new();
    let input = case.text(
        "source.pdf",
        &["page one", "page two", "page three", "page four"],
    );
    let original = std::fs::read(&input).expect("source");
    let result = case
        .run(&["delete", &input, "--pages", "2"])
        .expect("delete");
    assert_eq!(result["deleted_pages"], json!([2]));
    assert_eq!(result["remaining_pages"], 3);
    assert_eq!(
        labels(&case.output(&result)),
        ["page one", "page three", "page four"]
    );
    assert_eq!(std::fs::read(input).expect("source after"), original);
}

#[test]
fn page_deletion_removes_the_page_content_and_refuses_an_empty_document() {
    let case = Case::new();
    let input = case.text(
        "page-removal.pdf",
        &["keep-one", "remove-page-body", "keep-three"],
    );
    let original = std::fs::read(&input).expect("original bytes");
    let out = case.path("candidate.pdf");
    case.run(&[
        "delete",
        &input,
        "--pages",
        "1-3",
        "-o",
        out.to_str().expect("path"),
    ])
    .expect_err("every page cannot be removed");
    assert!(!out.exists());
    let result = case
        .run(&[
            "delete",
            &input,
            "--pages",
            "2",
            "-o",
            out.to_str().expect("path"),
        ])
        .expect("delete");
    let candidate = case.output(&result);
    assert_eq!(candidate.page_count().expect("count"), 2);
    assert_eq!(labels(&candidate), ["keep-one", "keep-three"]);
    for id in candidate.object_ids() {
        let object = candidate.get(id).expect("object");
        if let Some(stream) = object.as_stream() {
            let bytes = candidate
                .decode_stream(stream)
                .expect("decode remaining object")
                .data;
            assert!(
                !bytes
                    .windows(b"remove-page-body".len())
                    .any(|part| part == b"remove-page-body"),
                "removed page stream remained reachable"
            );
        }
    }
    assert_eq!(std::fs::read(&input).expect("original unchanged"), original);
}

#[test]
fn deletion_disables_removed_outline_targets_and_keeps_surviving_links() {
    let case = Case::new();
    let input = linked(&case);
    let result = case
        .run(&["delete", &input, "--pages", "2"])
        .expect("delete");
    let output = result["outputs"][0].as_str().expect("path");
    let bookmarks = case.run(&["get", "bookmarks", output]).expect("bookmarks");
    assert_eq!(
        bookmarks["bookmarks"],
        json!([
            {"level":1,"title":"Alpha","page":1}, {"level":2,"title":"Beta","page":-1}, {"level":1,"title":"Gamma","page":2}
        ])
    );
    let links = case.run(&["get", "links", output]).expect("links");
    assert_eq!(links["count"], 2);
    assert_eq!(links["links"][1]["target_page"], 1);
}

#[test]
fn partial_reorder_retains_unmentioned_pages_and_source() {
    let case = Case::new();
    let input = case.text(
        "source.pdf",
        &["page one", "page two", "page three", "page four"],
    );
    let original = std::fs::read(&input).expect("source");
    let result = case
        .run(&["reorder", &input, "--order", "3,1"])
        .expect("reorder");
    assert_eq!(result["order"], json!([3, 1, 2, 4]));
    assert_eq!(
        labels(&case.output(&result)),
        ["page three", "page one", "page two", "page four"]
    );
    assert_eq!(std::fs::read(input).expect("source after"), original);
}

#[test]
fn invalid_reorder_specs_do_not_create_output() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two"]);
    let out = case.path("out.pdf");
    for (spec, expected) in [
        ("1,1", "--order must not name the same page twice"),
        ("", "--order must name at least one page"),
        (" ", "--order must name at least one page"),
        (",", "--order must name at least one page"),
    ] {
        assert_eq!(
            case.run(&[
                "reorder",
                &input,
                "--order",
                spec,
                "-o",
                out.to_str().expect("path")
            ])
            .expect_err("invalid"),
            expected
        );
        assert!(!out.exists());
    }
}

#[test]
fn malformed_page_ranges_are_rejected() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two"]);
    for (verb, flag, spec) in [
        ("reorder", "--order", "2-"),
        ("delete", "--pages", "x"),
        ("extract", "--pages", "-2"),
        ("reorder", "--order", "1-2-3"),
    ] {
        assert_eq!(
            case.run(&[verb, &input, flag, spec]).expect_err("bad spec"),
            format!("'{spec}' is not a page number or range")
        );
    }
}

#[test]
fn duplicate_omits_links_to_pages_not_copied_but_keeps_originals() {
    let case = Case::new();
    let input = linked(&case);
    let result = case
        .run(&["pages", "duplicate", &input, "--pages", "1,2,1"])
        .expect("duplicate");
    assert_eq!(
        labels(&case.output(&result)),
        ["alpha", "alpha", "beta", "beta", "gamma"]
    );
    let output = result["outputs"][0].as_str().expect("path");
    let links = case.run(&["get", "links", output]).expect("links");
    assert_eq!(links["count"], 4);
    assert_eq!(links["links"][1]["target_page"], 4);
    assert_eq!(links["links"][2]["uri"], "https://example.org");
}

#[test]
fn crop_converts_top_left_coordinates_and_rotation_preserves_content() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two"]);
    let crop = case
        .run(&[
            "pages",
            "crop",
            &input,
            "--box",
            "10,20,400,500",
            "--pages",
            "2",
        ])
        .expect("crop");
    let doc = case.output(&crop);
    assert_eq!(
        doc.page(0).expect("page").crop_box(),
        Rect::new(0.0, 0.0, 595.0, 842.0)
    );
    assert_eq!(
        doc.page(1).expect("page").crop_box(),
        Rect::new(10.0, 342.0, 400.0, 822.0)
    );
    let rotate = case
        .run(&["rotate", &input, "--pages", "2,2", "--deg", "-450"])
        .expect("rotate");
    let doc = case.output(&rotate);
    assert_eq!(doc.page(1).expect("page").rotation(), 270);
    assert_eq!(labels(&doc), ["one", "two"]);
}

#[test]
fn booklet_pads_without_losing_page_order() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two", "three", "four", "five"]);
    let result = case.run(&["pages", "booklet", &input]).expect("booklet");
    let doc = case.output(&result);
    assert_eq!(result["page_order"], json!([8, 1, 2, 7, 6, 3, 4, 5]));
    assert_eq!(labels(&doc), ["one", "two", "three", "fourfive"]);
    assert_eq!(
        doc.page(0).expect("sheet").media_box(),
        Rect::new(0.0, 0.0, 1190.0, 842.0)
    );
}

#[test]
fn outline_replacement_and_clear_are_persistent() {
    let case = Case::new();
    let input = linked(&case);
    let data = case.path("outline.json");
    std::fs::write(
        &data,
        r#"[{"level":1,"title":"café 中文","page":2},{"level":2,"title":"last","page":3}]"#,
    )
    .expect("outline JSON");
    let set = case
        .run(&[
            "bookmarks",
            "set",
            &input,
            "--data",
            data.to_str().expect("path"),
        ])
        .expect("set");
    let output = set["outputs"][0].as_str().expect("path");
    let toc = case.run(&["get", "bookmarks", output]).expect("read");
    assert_eq!(
        toc["bookmarks"][0],
        json!({"level":1,"title":"café 中文","page":2})
    );
    let cleared = case.run(&["bookmarks", "clear", output]).expect("clear");
    assert_eq!(cleared["removed"], 2);
    assert!(
        !case
            .output(&cleared)
            .catalog()
            .expect("catalog")
            .contains_key(b"Outlines")
    );
}

#[test]
fn external_link_removal_leaves_page_navigation() {
    let case = Case::new();
    let input = linked(&case);
    let removed = case
        .run(&["links", "remove", &input, "--external-only"])
        .expect("remove external");
    assert_eq!(removed["removed"], 1);
    let output = removed["outputs"][0].as_str().expect("path");
    let links = case.run(&["get", "links", output]).expect("get");
    assert_eq!(
        links["links"]
            .as_array()
            .expect("links")
            .iter()
            .map(|link| link["target_page"].clone())
            .collect::<Vec<_>>(),
        vec![json!(2), json!(0)]
    );
}

#[test]
fn header_templates_and_bates_negative_numbers_survive_save() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one", "two"]);
    let header = case
        .run(&[
            "pages",
            "header",
            &input,
            "--text",
            "Page {page} of {pages}",
        ])
        .expect("header");
    assert_eq!(
        labels(&case.output(&header)),
        ["onePage 1 of 2", "twoPage 2 of 2"]
    );
    let bates = case
        .run(&[
            "pages", "bates", &input, "--prefix", "ABC-", "--start", "-2", "--digits", "4",
        ])
        .expect("bates");
    assert_eq!(bates["first"], "ABC--002");
    assert_eq!(labels(&case.output(&bates)), ["oneABC--002", "twoABC--001"]);
}

#[test]
fn link_rectangles_follow_clockwise_page_rotation() {
    let case = Case::new();
    let mut builder = PdfBuilder::new();
    let mut action = Dict::new();
    action.insert("S", Object::name("URI"));
    action.insert("URI", Object::text("https://example.org"));
    let mut annot = Dict::new();
    annot.insert("Subtype", Object::name("Link"));
    annot.insert("Rect", Rect::new(100.0, 100.0, 200.0, 150.0).to_object());
    annot.insert("A", action);
    builder.page(612.0, 792.0).rotate(90).annotation(annot);
    let input = builder.save(case.path("rotated.pdf"));
    let links = case
        .run(&["get", "links", input.to_str().expect("path")])
        .expect("links");
    assert_eq!(
        links["links"][0]["rect"],
        json!([100.0, 100.0, 150.0, 200.0])
    );
}

#[test]
fn watermark_treats_line_breaks_as_spaces_not_text_lines() {
    let case = Case::new();
    let input = case.text("source.pdf", &["one"]);
    let result = case
        .run(&[
            "watermark",
            &input,
            "--text",
            "a\nb\nc",
            "--size",
            "24",
            "--angle",
            "0",
        ])
        .expect("watermark");
    assert_eq!(result["text"], "a\nb\nc");
    assert_eq!(labels(&case.output(&result)), ["onea b c"]);
}

#[test]
fn a_bates_number_of_a_million_and_one_digits_is_stamped() {
    // Past the 1,000,000 digits a Bates number was refused at.
    let case = Case::new();
    let input = case.text("source.pdf", &["page one"]);
    let bates = case
        .run(&[
            "pages", "bates", &input, "--prefix", "B", "--start", "1", "--digits", "1000001",
        ])
        .expect("bates");
    let first = bates["first"].as_str().expect("first number");
    assert_eq!(first.len(), 1_000_002);
    assert!(first.ends_with("01"), "{}", &first[first.len() - 4..]);
}

#[test]
fn blank_inserts_more_than_a_hundred_pages_when_asked() {
    // `--count 150` used to be refused: at most 100 blank pages a call.
    let case = Case::new();
    let input = case.text("source.pdf", &["one"]);
    let out = case.path("blank.pdf");
    let result = case
        .run(&[
            "pages",
            "blank",
            &input,
            "--count",
            "150",
            "-o",
            out.to_str().expect("path"),
        ])
        .expect("blank pages");
    assert_eq!(case.output(&result).page_count().expect("pages"), 151);
}

#[test]
fn an_outline_of_more_than_a_hundred_thousand_items_is_written() {
    // A hundred thousand and one bookmarks: the outline used to be refused past 100,000.
    let case = Case::new();
    let input = case.text("source.pdf", &["one"]);
    let items: Vec<Value> = (0..100_001)
        .map(|index| json!({"level": 1, "title": format!("item {index}"), "page": 1}))
        .collect();
    let data = case.path("outline.json");
    std::fs::write(&data, Value::Array(items).to_string()).expect("outline JSON");
    let set = case
        .run(&[
            "bookmarks",
            "set",
            &input,
            "--data",
            data.to_str().expect("path"),
        ])
        .expect("set");
    let output = set["outputs"][0].as_str().expect("path");
    let toc = case.run(&["get", "bookmarks", output]).expect("read");
    let bookmarks = toc["bookmarks"].as_array().expect("bookmarks");
    assert_eq!(bookmarks.len(), 100_001);
    assert_eq!(bookmarks[100_000]["title"], "item 100000");
}

#[test]
fn reordering_drops_an_unusable_bookmark_seventy_levels_down() {
    // Sixty-eight bookmarks each nest in the one before; the last holds one that points at a
    // page and one that points at page number 0, which reordering drops as MuPDF's select
    // does. Past 64 levels the walk stopped and kept both.
    let case = Case::new();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R >>".to_owned(),
        "<< /Type /Outlines /First 5 0 R /Last 5 0 R /Count 70 >>".to_owned(),
    ];
    for level in 0..68 {
        let parent = if level == 0 { 4 } else { 4 + level };
        let (first, last, count) = if level == 67 {
            (73, 74, 2)
        } else {
            (6 + level, 6 + level, 1)
        };
        objects.push(format!(
            "<< /Title (item {level}) /Parent {parent} 0 R /First {first} 0 R /Last {last} 0 R /Count {count} /Dest [3 0 R /Fit] >>"
        ));
    }
    objects.push("<< /Title (keep) /Parent 72 0 R /Next 74 0 R /Dest [3 0 R /Fit] >>".to_owned());
    objects.push("<< /Title (drop) /Parent 72 0 R /Prev 73 0 R /Dest [0 /Fit] >>".to_owned());
    let input = file_of(&case, "deep-outline.pdf", &objects);
    let result = case
        .run(&["reorder", &input, "--order", "1"])
        .expect("reorder");
    let output = result["outputs"][0].as_str().expect("path");
    let toc = case.run(&["get", "bookmarks", output]).expect("read");
    let titles: Vec<&str> = toc["bookmarks"]
        .as_array()
        .expect("bookmarks")
        .iter()
        .filter_map(|bookmark| bookmark["title"].as_str())
        .collect();
    assert_eq!(titles.len(), 69, "{:?}", titles.last());
    assert_eq!(titles.last(), Some(&"keep"));
}

#[test]
fn reordering_drops_the_only_child_bookmark_that_points_nowhere() {
    // The child points at page number 0, which reordering drops; its parent used to be
    // written back with its old /First and /Last, so the child stayed in the outline.
    let case = Case::new();
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Outlines 4 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R >>".to_owned(),
        "<< /Type /Outlines /First 5 0 R /Last 5 0 R /Count 2 >>".to_owned(),
        "<< /Title (parent) /Parent 4 0 R /First 6 0 R /Last 6 0 R /Count 1 /Dest [3 0 R /Fit] >>"
            .to_owned(),
        "<< /Title (child) /Parent 5 0 R /Dest [0 /Fit] >>".to_owned(),
    ];
    let input = file_of(&case, "orphan-child.pdf", &objects);
    let result = case
        .run(&["reorder", &input, "--order", "1"])
        .expect("reorder");
    let output = result["outputs"][0].as_str().expect("path");
    let toc = case.run(&["get", "bookmarks", output]).expect("read");
    assert_eq!(
        toc["bookmarks"],
        json!([{"level": 1, "title": "parent", "page": 1}])
    );
}

/// A split part holds what its own pages use. The names a form without resources of its own
/// takes from its page are used by the page, and a page keeps what its parent lends it.
#[test]
fn split_parts_keep_what_their_pages_draw_and_nothing_else() {
    let case = Case::new();
    let mut builder = PdfBuilder::new();
    builder.page(100.0, 100.0).raw_content(b"/Own1 Do /Form Do");
    builder.page(100.0, 100.0).raw_content(b"/Own2 Do");
    let mut doc = builder.build();
    let mut image = |byte: u8| {
        let mut dict = Dict::new();
        dict.insert("Subtype", Object::name("Image"));
        dict.insert("Width", 1);
        dict.insert("Height", 1);
        dict.insert("BitsPerComponent", 8);
        dict.insert("ColorSpace", Object::name("DeviceGray"));
        doc.add(pdf_core::Stream::new(dict, vec![byte]))
    };
    let mut objects = Dict::new();
    objects.insert("Own1", image(1));
    objects.insert("Own2", image(2));
    objects.insert("Borrowed", image(3));
    let mut form = Dict::new();
    form.insert("Subtype", Object::name("Form"));
    form.insert("BBox", Rect::new(0.0, 0.0, 100.0, 100.0).to_object());
    objects.insert(
        "Form",
        doc.add(pdf_core::Stream::new(form, b"/Borrowed Do".to_vec())),
    );
    let mut resources = Dict::new();
    resources.insert("XObject", objects);
    let shared = doc.add(resources);
    for index in 0..2 {
        let page = doc.page(index).expect("page");
        let mut dict = page.dict;
        dict.insert("Resources", shared);
        doc.set(page.id, dict);
    }
    let input = case.path("shared.pdf");
    doc.save(&input, &pdf_core::SaveOptions::default())
        .expect("save input");
    let out = case.path("parts");
    let result = case
        .run(&[
            "split",
            &input.to_string_lossy(),
            "--outdir",
            &out.to_string_lossy(),
        ])
        .expect("split");
    let images = |at: usize| {
        let part = load(Path::new(result["outputs"][at].as_str().expect("part")));
        let mut bytes: Vec<u8> = part
            .object_ids()
            .into_iter()
            .filter_map(|id| part.get(id).ok()?.as_stream().cloned())
            .filter(|stream| stream.dict.get_name(b"Subtype") == Some(b"Image"))
            .map(|stream| part.decode_stream(&stream).expect("image").data[0])
            .collect();
        bytes.sort_unstable();
        bytes
    };
    assert_eq!(images(0), [1, 3]);
    assert_eq!(images(1), [2]);
}

/// A colour space may be built on another the page names, and a shading on one too.
#[test]
fn an_extract_keeps_the_colour_spaces_others_are_built_on() {
    let case = Case::new();
    let mut builder = PdfBuilder::new();
    builder
        .page(100.0, 100.0)
        .raw_content(b"/Paint cs 1 sc 0 0 50 100 re f /Fade sh");
    let mut doc = builder.build();
    let mut spaces = Dict::new();
    spaces.insert(
        "Paint",
        vec![
            Object::name("Indexed"),
            Object::name("Base"),
            Object::Integer(1),
            pdf_core::PdfString::hex(vec![0, 255]).into(),
        ],
    );
    spaces.insert("Base", vec![Object::name("DeviceGray")]);
    spaces.insert("Ramp", vec![Object::name("DeviceGray")]);
    spaces.insert("Idle", vec![Object::name("DeviceRGB")]);
    let mut function = Dict::new();
    function.insert("FunctionType", 2);
    function.insert("Domain", vec![Object::Integer(0), Object::Integer(1)]);
    function.insert("N", 1);
    let mut fade = Dict::new();
    fade.insert("ShadingType", 2);
    fade.insert("ColorSpace", Object::name("Ramp"));
    fade.insert("Coords", [50, 0, 100, 0].map(Object::from).to_vec());
    fade.insert("Function", function);
    let mut shadings = Dict::new();
    shadings.insert("Fade", fade);
    let mut resources = Dict::new();
    resources.insert("ColorSpace", spaces);
    resources.insert("Shading", shadings);
    let page = doc.page(0).expect("page");
    let mut dict = page.dict;
    dict.insert("Resources", resources);
    doc.set(page.id, dict);
    let input = case.path("spaces.pdf");
    doc.save(&input, &pdf_core::SaveOptions::default())
        .expect("save input");
    let result = case
        .run(&["extract", &input.to_string_lossy(), "--pages", "1"])
        .expect("extract");
    let page = case.output(&result).page(0).expect("page");
    let kept = page
        .resources
        .get(b"ColorSpace")
        .and_then(Object::as_dict)
        .expect("colour spaces");
    let mut names: Vec<String> = kept
        .iter()
        .map(|(name, _)| String::from_utf8_lossy(name.as_bytes()).into_owned())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Base", "Paint", "Ramp"]);
}
