//! `convert markdown`, through the public command.

use std::ffi::OsString;

use goat_common::{Ctx, Registry};
use goat_fixtures::{Paint, PdfBuilder, Standard14, TextStyle};
use serde_json::{Map, Value};

fn convert(builder: &PdfBuilder) -> Map<String, Value> {
    let home = tempfile::tempdir().expect("temporary home");
    let source = builder.save(home.path().join("source.pdf"));
    let mut registry = Registry::new();
    pdf_edit::register(&mut registry);
    let cli = registry.into_cli(
        clap::Command::new("pdf-goat"),
        &["convert", "edit", "redact"],
        &[],
    );
    let args: [OsString; 3] = ["convert".into(), "markdown".into(), source.into_os_string()];
    cli.parse(&args)
        .expect("parse")
        .run(&Ctx::new(home.path()))
        .expect("convert")
}

fn markdown(builder: &PdfBuilder) -> String {
    let result = convert(builder);
    result["markdown"].as_str().expect("Markdown").to_owned()
}

fn bold(size: f64) -> TextStyle {
    TextStyle::new(Standard14::HelveticaBold, size)
}

const PROSE: [&str; 6] = [
    "the first words of this column run on to",
    "its second line and go further down past",
    "a third that is as wide as every other, a",
    "fourth that says no more than those that",
    "came before it, a fifth to fill the space",
    "and a sixth where the last words stand.",
];

/// Two columns under a title are read one after the other, the title first, whatever order the
/// lines were drawn in.
#[test]
fn columns_are_read_down_not_across() {
    let mut b = PdfBuilder::new();
    let page = b.page(612.0, 792.0);
    for (row, line) in PROSE.iter().enumerate() {
        let y = 200.0 + row as f64 * 14.0;
        page.text(330.0, y, &line.replace("column", "right column"));
        page.text(60.0, y, &line.replace("column", "left column"));
    }
    page.styled_text(
        60.0,
        150.0,
        "A title across both of the columns below",
        bold(22.0),
    );
    let text = markdown(&b);
    let at = |what: &str| {
        text.find(what)
            .unwrap_or_else(|| panic!("{what} in {text}"))
    };
    assert!(at("# A title") < at("left column"), "{text}");
    assert!(at("left column") < at("right column"), "{text}");
    assert!(
        text.contains("of this left column run on to its second line and go"),
        "{text}"
    );
}

#[test]
fn headings_lists_links_and_cut_words_are_marked() {
    let mut b = PdfBuilder::new();
    let page = b.page(612.0, 792.0);
    page.styled_text(60.0, 100.0, "Annual report", bold(24.0));
    page.styled_text(60.0, 140.0, "1. Results", bold(12.0));
    page.text(60.0, 160.0, "Sales grew in every region that we meas-");
    page.text(60.0, 174.0, "ured, and well-known names led the well-");
    page.text(60.0, 188.0, "known lists. See the site for the rest *.");
    page.text(60.0, 230.0, "- apples");
    page.text(80.0, 244.0, "- green ones");
    page.text(60.0, 258.0, "- pears");
    page.text(60.0, 300.0, "Our site");
    page.link_uri([55.0, 285.0, 120.0, 305.0], "https://example.com/a b");
    assert_eq!(
        markdown(&b),
        "<!-- page 1 -->\n\n# Annual report\n\n## 1. Results\n\n\
         Sales grew in every region that we measured, and well-known names led the well-known \
         lists. See the site for the rest \\*.\n\n\
         - apples\n    - green ones\n- pears\n\n\
         [Our site](https://example.com/a%20b)\n"
    );
}

#[test]
fn a_ruled_grid_becomes_a_table() {
    let mut b = PdfBuilder::new();
    let page = b.page(612.0, 792.0);
    let rule = || Paint::stroke([0.0; 3], 1.0);
    for y in [100.0, 130.0, 160.0] {
        page.line((60.0, y), (360.0, y), rule());
    }
    for x in [60.0, 210.0, 360.0] {
        page.line((x, 100.0), (x, 160.0), rule());
    }
    for (x, y, text) in [
        (70.0, 120.0, "Item"),
        (220.0, 120.0, "Price"),
        (70.0, 150.0, "Tea | black"),
        (220.0, 150.0, "4.20"),
    ] {
        page.text(x, y, text);
    }
    let text = markdown(&b);
    assert!(
        text.contains("| Item | Price |\n| --- | --- |\n| Tea \\| black | 4.20 |\n"),
        "{text}"
    );
}

/// What several pages repeat at an edge is left out and counted; a page with no text is named,
/// so its reader knows to recognize it.
#[test]
fn running_heads_are_left_out_and_empty_pages_named() {
    let mut b = PdfBuilder::new();
    for number in 1..=4 {
        let page = b.page(612.0, 792.0);
        page.text(60.0, 40.0, "Quarterly review");
        page.text(60.0, 300.0, &format!("Body of page {number}"));
        page.text(300.0, 770.0, &format!("{number}"));
    }
    b.page(612.0, 792.0);
    let result = convert(&b);
    let text = result["markdown"].as_str().expect("Markdown");
    assert!(!text.contains("Quarterly"), "{text}");
    assert!(
        text.contains("<!-- page 4 -->\n\nBody of page 4\n"),
        "{text}"
    );
    assert_eq!(result["repeated_lines_left_out"], 8);
    assert_eq!(result["pages_without_text"], serde_json::json!([5]));
}

/// Letters a point or two wide can stand in two columns nearer than the gap is measured.
#[test]
fn hair_thin_columns_are_read() {
    let mut b = PdfBuilder::new();
    let page = b.page(300.0, 300.0);
    for row in 0..4 {
        let y = 100.0 + f64::from(row) * 20.0;
        page.styled_text(100.0, y, "m", TextStyle::new(Standard14::Helvetica, 2.4));
        page.styled_text(
            102.6,
            y + 9.0,
            "i",
            TextStyle::new(Standard14::Helvetica, 4.5),
        );
    }
    let text = markdown(&b);
    assert_eq!(text.matches('m').count(), 4, "{text}");
}
