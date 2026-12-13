//! OCR's deterministic post-recognition boundary: real PDF fonts, content and reader.
#![cfg(target_os = "macos")]

use super::*;
use goat_fixtures::PdfBuilder;
use pdf_core::SaveOptions;

fn recognized(text: &str) -> Vec<pdf_ocr::Line> {
    let point = |x, y| pdf_ocr::Point { x, y };
    let quad = pdf_ocr::Quad {
        top_left: point(200.0, 300.0),
        top_right: point(800.0, 300.0),
        bottom_right: point(800.0, 380.0),
        bottom_left: point(200.0, 380.0),
    };
    vec![pdf_ocr::Line {
        text: text.to_owned(),
        confidence: 1.0,
        quad,
        words: vec![pdf_ocr::Word {
            text: text.to_owned(),
            quad: Some(quad),
        }],
    }]
}

fn reopen(doc: &Document) -> Document {
    Document::load(
        doc.save_to_bytes(&SaveOptions {
            garbage_collect: true,
            ..Default::default()
        })
        .expect("save OCR result"),
    )
    .expect("reopen OCR result")
}

#[test]
fn forced_ocr_replaces_existing_text_instead_of_keeping_two_layers() {
    let mut fixture = PdfBuilder::new();
    fixture.page(300.0, 400.0).text(30.0, 200.0, "OBSOLETE");
    let mut doc = fixture.build();
    let page = doc.page(0).expect("page");
    let raster = render_page(
        &doc,
        &page,
        &RenderOptions {
            dpi: DPI,
            alpha: false,
            annotations: false,
        },
    )
    .expect("raster");
    let gray = raster.to_gray8(255);
    let scan = Scan {
        pixmap: &raster,
        gray: &gray,
        dpi: DPI,
    };
    apply_page(
        &mut doc,
        &page,
        &scan,
        &recognized("replacement"),
        true,
        &mut font::Fonts::default(),
    )
    .expect("apply OCR");
    let doc = reopen(&doc);
    let (text, _) = pdf_text::page_text_and_words(&doc, 0).expect("extract text");
    assert_eq!(text.trim(), "replacement");
}

#[test]
fn unicode_ocr_stays_over_rotated_cropped_userunit_pages() {
    for rotation in [0, 90, 180, 270] {
        let mut fixture = PdfBuilder::new();
        fixture
            .page(420.0, 540.0)
            .rotate(rotation)
            .set_box("CropBox", [30.0, 50.0, 330.0, 450.0]);
        let mut doc = fixture.build();
        let mut page = doc.page(0).expect("page");
        page.dict.insert("UserUnit", 2);
        doc.set(page.id, page.dict);
        let page = doc.page(0).expect("updated page");
        let bounds = pdf_interp::page_bounds(&page);
        let raster = Pixmap::new(
            (bounds.width() * DPI / 72.0).ceil() as u32,
            (bounds.height() * DPI / 72.0).ceil() as u32,
        )
        .expect("bitmap");
        let gray = raster.to_gray8(255);
        let scan = Scan {
            pixmap: &raster,
            gray: &gray,
            dpi: DPI,
        };
        apply_page(
            &mut doc,
            &page,
            &scan,
            &recognized("caféΩЖ"),
            false,
            &mut font::Fonts::default(),
        )
        .expect("apply Unicode OCR");
        let doc = reopen(&doc);
        let (text, words) = pdf_text::page_text_and_words(&doc, 0).expect("extract text");
        assert_eq!(text.trim(), "caféΩЖ", "rotation {rotation}");
        let word = words
            .iter()
            .find(|word| word.text == "caféΩЖ")
            .expect("recognized word");
        // Text extraction clears /Rotate; map its result back to the displayed pixels.
        let mut unrotated = page.clone();
        unrotated.dict.insert("Rotate", 0);
        let extracted_to_pixels = pdf_interp::page_transform(&unrotated)
            .invert()
            .expect("inverse")
            .concat(&pdf_interp::page_transform(&page))
            .concat(&Matrix::scale(DPI / 72.0, DPI / 72.0));
        let rect = word.rect.transform(&extracted_to_pixels);
        for (actual, expected) in [
            (rect.x0, 200.0),
            (rect.y0, 300.0),
            (rect.x1, 800.0),
            (rect.y1, 380.0),
        ] {
            assert!(
                (actual - expected).abs() < 1.0,
                "rotation {rotation}: {rect:?}, expected {expected}"
            );
        }
    }
}

#[test]
fn text_shown_ten_forms_deep_counts_as_text() {
    // The page's only text is in a form nested ten forms deep: past the 8 levels read, after
    // which the page counted as a scan and was read again by OCR.
    let form_dict = || {
        let mut dict = Dict::new();
        dict.insert("Subtype", Object::name("Form"));
        dict.insert("BBox", Rect::new(0.0, 0.0, 100.0, 100.0).to_object());
        dict
    };
    let mut form = Stream::new(form_dict(), b"BT /F 12 Tf 10 10 Td (deep) Tj ET".to_vec());
    for _ in 0..10 {
        let mut xobjects = Dict::new();
        xobjects.insert("Fm", Object::Stream(form));
        let mut resources = Dict::new();
        resources.insert("XObject", Object::Dict(xobjects));
        let mut dict = form_dict();
        dict.insert("Resources", Object::Dict(resources));
        form = Stream::new(dict, b"/Fm Do".to_vec());
    }
    let mut fixture = PdfBuilder::new();
    fixture
        .page(100.0, 100.0)
        .resource("XObject", "Fm", Object::Stream(form))
        .raw_content(b"/Fm Do");
    let doc = fixture.build();
    assert!(page_has_text(&doc, &doc.page(0).expect("page")));
}

#[test]
fn objects_nested_forty_deep_without_fonts_keep_unicode_level() {
    // An array nested forty levels deep in the catalog: past the 32 levels after which an
    // object counted as a font without a Unicode map, which kept the file at PDF/A-2b.
    let mut nested = Object::Array(Vec::new());
    for _ in 0..40 {
        nested = Object::Array(vec![nested]);
    }
    let mut fixture = PdfBuilder::new();
    fixture.page(100.0, 100.0);
    fixture.catalog_entry("Deep", nested);
    assert!(fonts_map_to_unicode(&fixture.build()));
}

#[test]
fn a_scan_is_read_at_its_own_resolution_while_memory_holds_it() {
    // A 600 dpi scan covering a 1000-point page holds 69 million pixels: past the 67,108,864
    // a page was read at, which held it to about 590 dpi.
    let mut image = Dict::new();
    image.insert("Type", Object::name("XObject"));
    image.insert("Subtype", Object::name("Image"));
    image.insert("Width", 8334);
    image.insert("Height", 8334);
    image.insert("ImageMask", true);
    let rows = vec![0; 8334_usize.div_ceil(8) * 8334];
    let mut fixture = PdfBuilder::new();
    fixture
        .page(1000.0, 1000.0)
        .image_xobject([0.0, 0.0, 1000.0, 1000.0], Stream::new(image, rows));
    let doc = fixture.build();
    assert_eq!(page_dpi(&doc, &doc.page(0).expect("page")), MAX_DPI);
}
