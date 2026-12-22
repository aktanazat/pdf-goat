use pdf_core::{
    Dict, Document, ObjRef, Object, PdfString, Rect, SaveOptions, Stream, parse_indirect_at,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn dict(entries: impl IntoIterator<Item = (&'static str, Object)>) -> Dict {
    entries
        .into_iter()
        .map(|(key, value)| (key.into(), value))
        .collect()
}

fn sample() -> Result<Document, pdf_core::Error> {
    let mut doc = Document::new();
    let font = doc.add(dict([
        ("Type", Object::name("Font")),
        ("Subtype", Object::name("Type1")),
        ("BaseFont", Object::name("Helvetica")),
    ]));
    let resources = doc.add(dict([("Font", dict([("F1", font.into())]).into())]));
    for index in 0..3 {
        let id = doc.insert_blank_page(index, Rect::new(0.0, 0.0, 300.0, 400.0))?;
        let mut page = doc.page(index)?.dict;
        let content = doc.add(Stream::new(
            Dict::new(),
            format!("BT /F1 12 Tf 20 30 Td (Page {index}) Tj ET").into_bytes(),
        ));
        page.insert("Contents", content);
        page.remove(b"MediaBox");
        page.remove(b"Resources");
        doc.set(id, page);
    }
    let root = doc
        .catalog()?
        .get_ref(b"Pages")
        .ok_or_else(|| pdf_core::Error::Invalid("Pages".into()))?;
    let mut pages = doc
        .get(root)?
        .as_dict()
        .cloned()
        .ok_or_else(|| pdf_core::Error::Invalid("pages dict".into()))?;
    pages.insert("MediaBox", Rect::new(0.0, 0.0, 300.0, 400.0).to_object());
    pages.insert("Rotate", 90);
    pages.insert("Resources", resources);
    doc.set(root, pages);
    let binary = doc.add(Stream::new(Dict::new(), (0..=255).collect()));
    let extra = doc.add(vec![
        Object::Null,
        false.into(),
        (-15).into(),
        0.125.into(),
        PdfString::literal(b"a (b) \\ \n\r\0".to_vec()).into(),
        PdfString::hex(vec![0, 128, 255]).into(),
        Object::name("a/#b"),
        dict([("Nested", vec![Object::from(binary)].into())]).into(),
    ]);
    let mut catalog = doc.catalog()?;
    catalog.insert("Extra", extra);
    doc.set(doc.catalog_ref()?, catalog);
    doc.set_info(dict([("Title", Object::text("Original title \u{3bb}"))]));
    Ok(doc)
}

fn comparable(doc: &Document, id: ObjRef) -> Result<Object, pdf_core::Error> {
    let mut object = doc.get(id)?;
    if let Object::Stream(stream) = &mut object {
        stream.set_decoded(doc.decode_stream(stream)?.data);
        stream.dict.remove(b"Length");
    }
    Ok(object)
}

macro_rules! roundtrip {
    ($name:ident, $packed:expr) => {
        #[test]
        fn $name() -> TestResult {
            // A full rewrite preserves every object and loads using its advertised xref format without repair.
            let source = sample()?;
            let bytes = source.save_to_bytes(&SaveOptions {
                object_streams: $packed,
                ..SaveOptions::default()
            })?;
            let loaded = Document::load(bytes.clone())?;
            assert!(!loaded.was_repaired());
            for id in source.object_ids() {
                assert_eq!(comparable(&loaded, id)?, comparable(&source, id)?, "{id}");
            }
            assert_eq!(bytes.windows(5).any(|s| s == b"\nxref"), !$packed);
            assert_eq!(
                loaded.object_ids().into_iter().any(|id| {
                    loaded
                        .get(id)
                        .is_ok_and(|o| o.as_stream().is_some_and(|s| s.dict.has_type(b"ObjStm")))
                }),
                $packed
            );
            Ok(())
        }
    };
}
roundtrip!(classic_xref_roundtrip, false);
roundtrip!(xref_and_object_stream_roundtrip, true);

macro_rules! incremental {
    ($name:ident, $packed:expr) => {
        #[test]
        fn $name() -> TestResult {
            // An incremental save preserves the original bytes and uses its new section to override an existing object.
            let bytes = sample()?.save_to_bytes(&SaveOptions {
                object_streams: $packed,
                ..SaveOptions::default()
            })?;
            let mut doc = Document::load(bytes.clone())?;
            let info_id = doc.trailer().get_ref(b"Info").ok_or("info reference")?;
            doc.set_info(dict([("Title", Object::text("Revised title"))]));
            let update = doc.save_incremental(false)?;
            assert_eq!(update.update_offset, bytes.len());
            assert_eq!(&update.data[..update.update_offset], bytes);
            let offset = update
                .offsets
                .iter()
                .find(|(id, _)| *id == info_id)
                .ok_or("updated info offset")?
                .1;
            let (id, object, _) = parse_indirect_at(&update.data, offset)?;
            assert_eq!((id, object), (info_id, doc.get(info_id)?));
            assert_eq!(
                update.data[update.xref_offset..].starts_with(b"xref"),
                !$packed
            );
            let loaded = Document::load(update.data)?;
            assert!(!loaded.was_repaired());
            assert_eq!(loaded.get(info_id)?, doc.get(info_id)?);
            assert_eq!(loaded.page_count()?, 3);
            Ok(())
        }
    };
}
incremental!(incremental_table_overrides_object, false);
incremental!(incremental_stream_overrides_object, true);

macro_rules! repair {
    ($name:ident, $packed:expr, $replacement:expr) => {
        #[test]
        fn $name() -> TestResult {
            // Reconstructing a damaged startxref recovers the document's indirect objects, including packed ones.
            let source = sample()?;
            let mut bytes = source.save_to_bytes(&SaveOptions {
                object_streams: $packed,
                ..SaveOptions::default()
            })?;
            let start = bytes
                .windows(9)
                .rposition(|s| s == b"startxref")
                .ok_or("startxref")?;
            bytes.truncate(start);
            bytes.extend_from_slice($replacement);
            let loaded = Document::load(bytes)?;
            assert!(loaded.was_repaired());
            assert_eq!(loaded.page_count()?, 3);
            for id in source.object_ids() {
                assert_eq!(comparable(&loaded, id)?, comparable(&source, id)?, "{id}");
            }
            Ok(())
        }
    };
}
repair!(
    repair_offset_past_eof,
    false,
    b"startxref\n999999999\n%%EOF\n"
);
repair!(repair_missing_startxref, false, b"%%EOF\n");
repair!(repair_packed_objects, true, b"startxref\n0\n%%EOF\n");

#[test]
fn linearized_offsets_and_inherited_pages() -> TestResult {
    // Linearization locates the first page and hint stream correctly while preserving inherited page appearance.
    let source = sample()?;
    let bytes = source.save_to_bytes(&SaveOptions {
        linearize: true,
        compress_streams: true,
        ..SaveOptions::default()
    })?;
    let first = bytes
        .split_inclusive(|&b| b == b'\n')
        .take(2)
        .map(<[u8]>::len)
        .sum();
    let (_, object, _) = parse_indirect_at(&bytes, first)?;
    let linear = object.as_dict().ok_or("linearization dictionary")?;
    let loaded = Document::load(bytes.clone())?;
    assert!(!loaded.was_repaired());
    assert_eq!(linear.get_i64(b"Linearized"), Some(1));
    assert_eq!(linear.get_i64(b"L"), Some(bytes.len() as i64));
    assert_eq!(linear.get_i64(b"N"), Some(3));
    assert_eq!(
        linear.get_i64(b"O"),
        Some(i64::from(loaded.page(0)?.id.num))
    );
    let hints = linear.get_array(b"H").ok_or("hint range")?;
    let hint_offset = hints[0].as_i64().ok_or("hint offset")? as usize;
    let (hint_id, hint, _) = parse_indirect_at(&bytes, hint_offset)?;
    assert!(
        hint.as_stream()
            .is_some_and(|s| s.dict.get_i64(b"S").is_some())
    );
    assert_eq!(loaded.get(hint_id)?, hint);
    let mut xref_zero = linear.get_i64(b"T").ok_or("xref offset")? as usize;
    while bytes[xref_zero].is_ascii_whitespace() {
        xref_zero += 1;
    }
    assert!(bytes[xref_zero..].starts_with(b"0000000000 65535 f"));
    for index in 0..3 {
        let before = source.page(index)?;
        let after = loaded.page(index)?;
        assert_eq!(loaded.page_content(&after)?, source.page_content(&before)?);
        assert_eq!(
            (after.media_box(), after.rotation()),
            (before.media_box(), before.rotation())
        );
        let fonts = loaded.resolve_key(&after.resources, b"Font")?;
        let font = loaded.resolve_key(fonts.as_dict().ok_or("font resources")?, b"F1")?;
        assert_eq!(
            font.as_dict().and_then(|d| d.get_name(b"BaseFont")),
            Some(b"Helvetica".as_slice())
        );
    }
    Ok(())
}

#[test]
fn concurrent_reads_share_a_consistent_document() -> TestResult {
    // Concurrent page readers observe the same decoded content through the lazy object cache.
    let doc = Document::load(sample()?.save_to_bytes(&SaveOptions {
        object_streams: true,
        ..SaveOptions::default()
    })?)?;
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let doc = &doc;
                scope.spawn(move || {
                    let page = doc.page(index % 3)?;
                    doc.page_content(&page)
                })
            })
            .collect();
        for (index, handle) in handles.into_iter().enumerate() {
            let content = handle.join().map_err(|_| "page reader panicked")??;
            assert_eq!(
                content,
                format!("BT /F1 12 Tf 20 30 Td (Page {}) Tj ET", index % 3).as_bytes()
            );
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}

#[test]
fn changing_trailer_root_invalidates_cached_pages() -> TestResult {
    // Replacing the trailer's catalog makes subsequent page queries use the new page tree.
    let mut doc = sample()?;
    let empty = doc.add(dict([
        ("Type", Object::name("Pages")),
        ("Kids", Vec::<Object>::new().into()),
        ("Count", 0.into()),
    ]));
    let catalog = doc.add(dict([
        ("Type", Object::name("Catalog")),
        ("Pages", empty.into()),
    ]));
    assert_eq!(doc.page_count()?, 3);
    doc.trailer_mut().insert("Root", catalog);
    assert_eq!(doc.page_count()?, 0);
    Ok(())
}

/// A file of `objects` in order, numbered from 1, and its cross-reference table; object 1
/// is the catalog.
fn file_of(objects: &[String]) -> Vec<u8> {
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
    data
}

#[test]
fn a_chain_of_forty_references_resolves() -> TestResult {
    // Forty references, each to the next: longer than the 32 a chain was cut at.
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Chain 4 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [] /Count 0 >>".to_owned(),
        "(the end of the chain)".to_owned(),
    ];
    for link in 0..40 {
        let next = if link == 39 { 3 } else { 5 + link };
        objects.push(format!("{next} 0 R"));
    }
    let doc = Document::load(file_of(&objects))?;
    let chained = doc.resolve_key(&doc.catalog()?, b"Chain")?;
    assert_eq!(
        chained.as_string().map(PdfString::as_bytes),
        Some(&b"the end of the chain"[..])
    );
    Ok(())
}

#[test]
fn a_page_tree_seventy_levels_deep_lists_its_page() -> TestResult {
    // Seventy page-tree nodes, each the only kid of the one above: deeper than the 64 levels
    // a page tree was cut at. The page inherits its media box from the root.
    let mut objects = vec!["<< /Type /Catalog /Pages 2 0 R >>".to_owned()];
    for level in 0..70 {
        let kid = 3 + level;
        let parent = if level == 0 {
            String::new()
        } else {
            format!("/Parent {} 0 R", 1 + level)
        };
        let media = if level == 0 {
            "/MediaBox [0 0 300 400]"
        } else {
            ""
        };
        objects.push(format!(
            "<< /Type /Pages /Kids [{kid} 0 R] /Count 1 {parent} {media} >>"
        ));
    }
    objects.push("<< /Type /Page /Parent 71 0 R >>".to_owned());
    let doc = Document::load(file_of(&objects))?;
    assert_eq!(doc.page_count()?, 1);
    assert_eq!(doc.page(0)?.media_box(), Rect::new(0.0, 0.0, 300.0, 400.0));
    Ok(())
}

#[test]
fn a_name_tree_seventy_levels_deep_is_read_whole() -> TestResult {
    // A destination name tree whose leaf sits seventy intermediate nodes down: deeper than the
    // 64 levels a name tree was cut at.
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Names << /Dests 4 0 R >> >>".to_owned(),
        "<< /Type /Pages /Kids [] /Count 0 >>".to_owned(),
        "[null /Fit]".to_owned(),
    ];
    for level in 0..70 {
        objects.push(format!("<< /Kids [{} 0 R] >>", 5 + level));
    }
    objects.push("<< /Names [(deep) 3 0 R] /Limits [(deep) (deep)] >>".to_owned());
    let doc = Document::load(file_of(&objects))?;
    let names = doc.names(b"Dests")?;
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].0, b"deep");
    Ok(())
}

#[test]
fn a_file_of_five_thousand_updates_loads() -> TestResult {
    // Each update adds a section to the cross-reference chain: more than the 4,096 sections
    // a file was cut at.
    let mut data = file_of(&[
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [] /Count 0 >>".to_owned(),
    ]);
    let mut previous = data
        .windows(9)
        .rposition(|window| window == b"startxref")
        .and_then(|at| {
            std::str::from_utf8(&data[at + 10..])
                .ok()?
                .split_whitespace()
                .next()?
                .parse::<usize>()
                .ok()
        })
        .expect("startxref");
    for update in 0..5000 {
        let object = data.len();
        data.extend_from_slice(format!("3 0 obj\n({update})\nendobj\n").as_bytes());
        let xref = data.len();
        data.extend_from_slice(
            format!(
                "xref\n3 1\n{object:010} 00000 n \ntrailer\n<< /Size 4 /Root 1 0 R /Prev {previous} >>\nstartxref\n{xref}\n%%EOF\n"
            )
            .as_bytes(),
        );
        previous = xref;
    }
    let doc = Document::load(data)?;
    assert!(!doc.was_repaired(), "every section was followed");
    let last = doc.get(ObjRef::new(3, 0))?;
    assert_eq!(
        last.as_string().map(PdfString::as_bytes),
        Some(&b"4999"[..])
    );
    Ok(())
}

#[test]
fn a_stream_whose_endstream_follows_a_hundred_spaces_keeps_its_declared_length() -> TestResult {
    // The five declared bytes are followed by a hundred spaces before `endstream`. Past 64
    // whitespace bytes the declared length was dropped and the spaces read as data.
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R /Data 3 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [] /Count 0 >>".to_owned(),
        format!(
            "<< /Length 5 >>\nstream\nhello{}\nendstream",
            " ".repeat(100)
        ),
    ];
    let doc = Document::load(file_of(&objects))?;
    let Object::Stream(stream) = doc.get(ObjRef::new(3, 0))? else {
        return Err("object 3 is a stream".into());
    };
    assert_eq!(doc.decode_stream(&stream)?.data, b"hello");
    Ok(())
}

/// The page list is kept from one call to the next, so each change to the tree has to reach it.
#[test]
fn pages_are_the_tree_as_it_stands_after_every_kind_of_edit() -> TestResult {
    let widths = |doc: &Document| -> Result<Vec<f64>, pdf_core::Error> {
        (0..doc.page_count()?)
            .map(|index| Ok(doc.page(index)?.media_box().width()))
            .collect()
    };
    let mut doc = Document::new();
    for (at, width) in [(0, 10.0), (1, 30.0), (1, 20.0)] {
        doc.insert_blank_page(at, Rect::new(0.0, 0.0, width, 50.0))?;
        doc.page_count()?;
    }
    assert_eq!(widths(&doc)?, [10.0, 20.0, 30.0]);

    // A page changed in place, through `set`.
    let page = doc.page(1)?;
    let mut dict = page.dict;
    dict.insert("MediaBox", Rect::new(0.0, 0.0, 25.0, 50.0).to_object());
    doc.set(page.id, dict);
    assert_eq!(widths(&doc)?, [10.0, 25.0, 30.0]);

    doc.remove_page(0)?;
    assert_eq!(widths(&doc)?, [25.0, 30.0]);

    // The tree rewritten under the pages: a box they inherit, and their order.
    let root = doc.catalog()?.get_ref(b"Pages").ok_or("no page tree")?;
    let last = doc.page(1)?;
    let mut dict = last.dict;
    dict.remove(b"MediaBox");
    doc.set(last.id, dict);
    let mut tree = doc.get(root)?.as_dict().cloned().ok_or("no tree")?;
    tree.insert("MediaBox", Rect::new(0.0, 0.0, 77.0, 50.0).to_object());
    let kids = tree.get(b"Kids").and_then(Object::as_array).ok_or("kids")?;
    let turned: Vec<Object> = kids.iter().rev().cloned().collect();
    tree.insert("Kids", turned);
    doc.set(root, tree);
    assert_eq!(widths(&doc)?, [77.0, 25.0]);
    let saved = Document::load(doc.save_to_bytes(&SaveOptions::default())?)?;
    assert_eq!(widths(&saved)?, [77.0, 25.0]);
    Ok(())
}

/// Numbers in page content are read by a short path of their own; it must give what the
/// standard parser gives, to the last bit.
#[test]
fn content_numbers_are_read_exactly() -> TestResult {
    let numbers = [
        "0",
        "-0",
        "7",
        "-17",
        "+4",
        "123456789",
        "2147483647",
        "-2147483648",
        "0.1",
        "-.5",
        "4.",
        "00012.500",
        "595.276",
        "0.000001",
        "123456.789012",
        "3.14159265358979",
        "9007199254740993",
        "0.30000000000000004",
        "99999999999999999999.5",
    ];
    for text in numbers {
        let operations = pdf_core::parse_content(format!("{text} w").as_bytes())?;
        let [operation] = operations.as_slice() else {
            return Err(format!("{text}: {operations:?}").into());
        };
        let read = operation.operands[0].as_f64().ok_or("not a number")?;
        let expected: f64 = text.parse()?;
        assert_eq!(
            read.to_bits() & !(1 << 63),
            expected.to_bits() & !(1 << 63),
            "{text}"
        );
        assert_eq!(read < 0.0, expected < 0.0, "{text}");
    }
    let long = "x".repeat(300);
    let operations = pdf_core::parse_content(format!("1 {long} 2 w").as_bytes())?;
    assert_eq!(operations[0].operator.as_ref(), long.as_bytes());
    Ok(())
}
