use goat_fixtures::PdfBuilder;
use pdf_core::{Dict, Document, Matrix, Object, Rect, Stream};
use pdf_interp::{
    ContentSource, Device, FillEvent, Glyph, ImageEvent, Paint, Path, Provenance, RunOptions,
    TextRun, run_page_contents,
};

#[derive(Default)]
struct Events {
    glyphs: Vec<(Glyph, Provenance, bool)>,
    fills: Vec<([f32; 3], Rect)>,
    images: Vec<pdf_interp::ImagePixels>,
}
impl Device for Events {
    fn text(&mut self, run: &TextRun<'_>) {
        for glyph in run.glyphs {
            self.glyphs.push((
                *glyph,
                run.glyph_source(glyph),
                run.fill.is_some() || run.stroke.is_some(),
            ));
        }
    }
    fn fill_path(&mut self, path: &Path, event: &FillEvent<'_>) {
        if let Paint::Color(color) = event.brush.paint {
            self.fills.push((
                color,
                path.bounds(&event.ctm)
                    .expect("a painted fixture path has bounds"),
            ));
        }
    }
    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.images
            .push(event.image.decode_rgb().expect("fixture image decodes"));
    }
}
fn font() -> Object {
    let mut dict = Dict::new();
    dict.insert("Type", Object::name("Font"));
    dict.insert("Subtype", Object::name("Type1"));
    dict.insert("BaseFont", Object::name("Helvetica"));
    dict.insert("FirstChar", 32);
    dict.insert("LastChar", 90);
    dict.insert("Widths", vec![Object::Integer(500); 59]);
    Object::Dict(dict)
}
fn document(content: &[u8]) -> Document {
    let mut b = PdfBuilder::new();
    b.page(100.0, 100.0)
        .resource("Font", "F", font())
        .raw_content(content);
    b.build()
}
fn events(doc: &Document) -> Events {
    let mut e = Events::default();
    run_page_contents(
        doc,
        &doc.page(0).expect("page"),
        &mut e,
        &RunOptions::default(),
    )
    .expect("interpret fixture");
    e
}

#[test]
fn text_positions_include_kerning_horizontal_scale_character_and_word_spacing() {
    let e = events(&document(
        b"BT /F 10 Tf 50 Tz 2 Tc 3 Tw 20 70 Td [(A) 100 (B C)] TJ ET",
    ));
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, _)| g.unicode.first())
            .collect::<String>(),
        "AB C"
    );
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, _)| (g.trm.e, g.trm.f))
            .collect::<Vec<_>>(),
        vec![(20.0, 30.0), (23.0, 30.0), (26.5, 30.0), (31.5, 30.0)]
    );
    assert_eq!(
        e.glyphs[0].0.quad.rect(),
        Rect::new(20.0, 19.25, 22.5, 32.9900016784668)
    );
}

#[test]
fn graphics_restore_recovers_transform_and_fill_color() {
    let e = events(&document(
        b"1 0 0 rg q 2 0 0 2 10 20 cm 0 0 1 rg 0 0 10 10 re f Q 0 0 10 10 re f",
    ));
    assert_eq!(
        e.fills,
        vec![
            ([0.0, 0.0, 1.0], Rect::new(10.0, 60.0, 30.0, 80.0)),
            ([1.0, 0.0, 0.0], Rect::new(0.0, 90.0, 10.0, 100.0))
        ]
    );
}

#[test]
fn form_matrix_precedes_calling_transform_and_resources_inherit() {
    let mut form = Dict::new();
    form.insert("Subtype", Object::name("Form"));
    form.insert("BBox", Rect::new(0.0, 0.0, 20.0, 20.0).to_object());
    form.insert(
        "Matrix",
        Matrix::new(2.0, 0.0, 0.0, 3.0, 10.0, 5.0).to_object(),
    );
    let mut b = PdfBuilder::new();
    b.page(100.0, 100.0)
        .resource("Font", "F", font())
        .resource(
            "XObject",
            "Fm",
            Object::Stream(Stream::new(form, b"BT /F 10 Tf 1 2 Td (A) Tj ET".to_vec())),
        )
        .raw_content(b"1 0 0 1 20 0 cm /Fm Do BT /F 10 Tf 1 2 Td (B) Tj ET");
    let e = events(&b.build());
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, _)| (g.trm.e, g.trm.f))
            .collect::<Vec<_>>(),
        vec![(32.0, 89.0), (21.0, 98.0)]
    );
    assert!(matches!(e.glyphs[0].1.source, ContentSource::Form(_)));
    assert_eq!(e.glyphs[0].1.forms[0].op, 1);
}

/// `run` on a thread with the main thread's stack, as the command line runs pages.
fn on_a_full_stack<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(pdf_host::stack::size())
            .spawn_scoped(scope, run)
            .expect("spawn")
            .join()
            .expect("no panic")
    })
}

#[test]
fn forms_nest_past_sixty_four_levels() {
    // Seventy forms, each drawing the next: deeper than the 64 levels reading stopped at.
    let form_dict = || {
        let mut dict = Dict::new();
        dict.insert("Subtype", Object::name("Form"));
        dict.insert("BBox", Rect::new(0.0, 0.0, 10.0, 10.0).to_object());
        dict
    };
    let mut form = Stream::new(form_dict(), b"0 0 1 1 re f".to_vec());
    for _ in 0..70 {
        let mut xobjects = Dict::new();
        xobjects.insert("Fm", Object::Stream(form));
        let mut resources = Dict::new();
        resources.insert("XObject", Object::Dict(xobjects));
        let mut dict = form_dict();
        dict.insert("Resources", Object::Dict(resources));
        form = Stream::new(dict, b"/Fm Do".to_vec());
    }
    let mut b = PdfBuilder::new();
    b.page(100.0, 100.0)
        .resource("XObject", "Fm", Object::Stream(form))
        .raw_content(b"/Fm Do");
    let doc = b.build();
    let e = on_a_full_stack(|| events(&doc));
    assert_eq!(e.fills.len(), 1, "the innermost form's square");
}

#[test]
fn graphics_states_nest_past_two_thousand_levels() {
    // Three thousand saved states: past the 2,047 reading stopped at.
    let content = format!("{}0 0 1 1 re f {}", "q ".repeat(3000), "Q ".repeat(3000));
    let e = events(&document(content.as_bytes()));
    assert_eq!(e.fills.len(), 1);
}

#[test]
fn hidden_layers_preserve_editable_text_without_painting_it() {
    let mut b = PdfBuilder::new();
    let layer = b.layer("secret", false);
    b.page(100.0, 100.0)
        .resource("Font", "F", font())
        .begin_layer(layer)
        .raw_content(b"BT /F 10 Tf 10 50 Td (A) Tj ET 0 0 5 5 re f")
        .end_layer()
        .raw_content(b"BT /F 10 Tf 20 50 Td (B) Tj ET 10 0 5 5 re f");
    let e = events(&b.build());
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, paint)| (g.unicode.first(), *paint))
            .collect::<Vec<_>>(),
        vec![('A', false), ('B', true)]
    );
    assert_eq!(
        e.fills,
        vec![([0.0, 0.0, 0.0], Rect::new(10.0, 95.0, 15.0, 100.0))]
    );
}

#[test]
fn glyph_provenance_identifies_array_elements_and_byte_offsets() {
    let e = events(&document(b"BT /F 10 Tf [(AB) 10 (C)] TJ ET"));
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, p, _)| (
                p.op,
                g.pos.index,
                g.pos.element,
                g.pos.byte_offset,
                g.pos.byte_len
            ))
            .collect::<Vec<_>>(),
        vec![(2, 0, 0, 0, 1), (2, 1, 0, 1, 1), (2, 2, 2, 0, 1)]
    );
    assert_eq!(e.glyphs[2].1.glyph, Some(e.glyphs[2].0.pos));
}

#[test]
fn image_decode_reverses_samples_and_applies_color_key_mask() {
    let mut image = Dict::new();
    image.insert("Subtype", Object::name("Image"));
    image.insert("Width", 2);
    image.insert("Height", 1);
    image.insert("BitsPerComponent", 8);
    image.insert("ColorSpace", Object::name("DeviceRGB"));
    image.insert(
        "Decode",
        Object::Array([1, 0, 1, 0, 1, 0].map(Object::from).to_vec()),
    );
    image.insert(
        "Mask",
        Object::Array([255, 255, 0, 0, 0, 0].map(Object::from).to_vec()),
    );
    let mut b = PdfBuilder::new();
    b.page(100.0, 100.0)
        .resource(
            "XObject",
            "Im",
            Object::Stream(Stream::new(image, vec![255, 0, 0, 0, 255, 0])),
        )
        .raw_content(b"/Im Do");
    let e = events(&b.build());
    assert_eq!(e.images[0].rgb, vec![0, 255, 255, 255, 0, 255]);
    assert_eq!(
        e.images[0].alpha.as_ref().expect("color key opacity").data,
        vec![0, 255]
    );
}

#[test]
fn removal_mode_includes_hidden_form_paths_text_and_both_image_kinds() {
    let mut form = Dict::new();
    form.insert("Subtype", Object::name("Form"));
    form.insert("BBox", Rect::new(0.0, 0.0, 20.0, 20.0).to_object());
    let mut image = Dict::new();
    image.insert("Subtype", Object::name("Image"));
    image.insert("Width", 1);
    image.insert("Height", 1);
    image.insert("BitsPerComponent", 8);
    image.insert("ColorSpace", Object::name("DeviceRGB"));
    let mut b = PdfBuilder::new();
    let hidden = b.layer("hidden", false);
    b.page(100.0, 100.0)
        .resource("Font", "F", font())
        .resource(
            "XObject",
            "Fm",
            Object::Stream(Stream::new(
                form,
                b"BT /F 10 Tf (A) Tj ET 0 0 5 5 re f".to_vec(),
            )),
        )
        .resource(
            "XObject",
            "Im",
            Object::Stream(Stream::new(image, vec![0, 255, 0])),
        )
        .begin_layer(hidden)
        .raw_content(b"/Fm Do /Im Do BI /W 1 /H 1 /CS /RGB /BPC 8 ID \xff\x00\x00 EI")
        .end_layer();
    let doc = b.build();
    let visible = events(&doc);
    assert_eq!(
        visible
            .glyphs
            .iter()
            .map(|(g, _, paint)| (g.unicode.first(), *paint))
            .collect::<Vec<_>>(),
        vec![('A', false)]
    );
    assert!(visible.fills.is_empty() && visible.images.is_empty());
    let mut all = Events::default();
    run_page_contents(
        &doc,
        &doc.page(0).expect("page"),
        &mut all,
        &RunOptions {
            include_hidden_content: true,
            ..RunOptions::default()
        },
    )
    .expect("removal traversal");
    assert_eq!(
        all.glyphs
            .iter()
            .map(|(g, _, paint)| (g.unicode.first(), *paint))
            .collect::<Vec<_>>(),
        vec![('A', true)]
    );
    assert_eq!(
        all.fills,
        vec![([0.0, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
    assert_eq!(
        all.images
            .iter()
            .map(|p| p.rgb.as_slice())
            .collect::<Vec<_>>(),
        vec![&[0, 255, 0][..], &[255, 0, 0][..]]
    );
}

fn proportional_document(content: &[u8]) -> Document {
    let mut font = Dict::new();
    font.insert("Subtype", Object::name("Type1"));
    font.insert("BaseFont", Object::name("Helvetica"));
    let mut b = PdfBuilder::new();
    b.page(300.0, 300.0)
        .resource("Font", "F", Object::Dict(font))
        .raw_content(content);
    b.build()
}

#[test]
fn proportional_advances_preserve_mupdf_rounding_at_a_word_boundary() {
    let e = events(&proportional_document(
        b"BT /F 12 Tf 40 200 Td (abcde) Tj ET",
    ));
    assert_eq!(
        e.glyphs.iter().map(|(g, _, _)| g.trm.e).collect::<Vec<_>>(),
        vec![
            40.0,
            46.672000885009766,
            53.34400177001953,
            59.34400177001953,
            66.01600646972656
        ]
    );
    assert_eq!(e.glyphs[3].0.quad.rect().x1, 66.01599884033203);
    assert!(e.glyphs[3].0.quad.rect().x1 < e.glyphs[4].0.trm.e);
}

#[test]
fn text_matrix_spacing_and_kerning_keep_float32_operation_order() {
    let e = events(&proportional_document(
        b"BT /F 12.3 Tf 87.5 Tz 0.1 Tc 0.2 Tw 1 0.3 -0.2 1 40.2 200.4 Tm [(ab) 37 ( c)] TJ ET",
    ));
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, _)| (g.trm.e, g.trm.f))
            .collect::<Vec<_>>(),
        vec![
            (40.20000076293945, 99.60000610351562),
            (46.27145004272461, 97.778564453125),
            (51.94468688964844, 96.07658386230469),
            (55.199161529541016, 95.10023498535156)
        ]
    );
    assert_eq!(
        e.glyphs[0].0.quad.rect(),
        Rect::new(
            37.55550003051758,
            84.58231353759766,
            46.919490814208984,
            103.2777099609375
        )
    );
}

#[test]
fn combined_graphics_and_text_matrices_keep_native_rounding() {
    let e = events(&proportional_document(b"0.731 -0.287 0.142 1.139 13.437 27.291 cm BT /F 12.3 Tf 87.5 Tz 0.1 Tc 0.2 Tw 1.123 0.337 -0.217 0.913 40.213 200.427 Tm [(ab) 37 ( c)] TJ ET"));
    assert_eq!(
        e.glyphs
            .iter()
            .map(|(g, _, _)| (g.trm.e, g.trm.f))
            .collect::<Vec<_>>(),
        vec![
            (71.2933349609375, 55.96376037597656),
            (76.5680160522461, 55.59010314941406),
            (81.49673461914062, 55.240966796875),
            (84.32412719726562, 55.040679931640625)
        ]
    );
    assert_eq!(
        e.glyphs[0].0.quad.rect(),
        Rect::new(
            70.9101333618164,
            41.02184295654297,
            76.59857940673828,
            60.017269134521484
        )
    );
}

/// A document of `objects` numbered from 1 (object 1 the catalog) with a cross-reference
/// table.
fn file_of(objects: &[Vec<u8>]) -> Document {
    let mut data = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(data.len());
        data.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        data.extend_from_slice(body);
        data.extend_from_slice(b"\nendobj\n");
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
    Document::load(data).expect("fixture document")
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut body = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    body.extend_from_slice(data);
    body.extend_from_slice(b"\nendstream");
    body
}

/// A one-page document (objects 1 to 4: catalog, pages, page, contents) whose page has
/// `resources` and `content`, followed by `extra` objects numbered from 5.
fn page_of(resources: &str, content: &[u8], extra: Vec<Vec<u8>>) -> Document {
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << {resources} >> >>"
        )
        .into_bytes(),
        stream("", content),
    ];
    objects.extend(extra);
    file_of(&objects)
}

#[test]
fn a_separation_twelve_alternates_deep_paints_its_colour() {
    // Each separation's alternate is the next one: twelve levels, past the 8 a colour space
    // was loaded through. The last maps its tint to red.
    let mut space = "[/Separation /S12 /DeviceRGB << /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 0 0] /N 1 >>]".to_owned();
    for level in 0..12 {
        space = format!(
            "[/Separation /S{level} {space} << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >>]"
        );
    }
    let doc = page_of(
        &format!("/ColorSpace << /CS {space} >>"),
        b"/CS cs 0.25 scn 0 0 5 5 re f",
        Vec::new(),
    );
    assert_eq!(
        events(&doc).fills,
        vec![([0.25, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

#[test]
fn a_sampled_tint_of_twenty_million_samples_paints_its_first() {
    // Size 20,000,000 with three outputs: more than the 2^24 samples a sampled function held.
    // Only the samples the stream carries are stored; tint 0 reads the first.
    let doc = page_of(
        "/ColorSpace << /CS [/Separation /Red /DeviceRGB 5 0 R] >>",
        b"/CS cs 0 scn 0 0 5 5 re f",
        vec![stream(
            "/FunctionType 0 /Domain [0 1] /Range [0 1 0 1 0 1] /Size [20000000] /BitsPerSample 8",
            &[0xFF, 0x00, 0x00],
        )],
    );
    assert_eq!(
        events(&doc).fills,
        vec![([1.0, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

#[test]
fn a_tint_stitched_twelve_functions_deep_paints_its_colour() {
    // Stitching functions nested twelve deep: past the 8 levels a function was loaded through.
    let mut function =
        "<< /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 0 0] /N 1 >>".to_owned();
    for _ in 0..12 {
        function = format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{function}] /Bounds [] /Encode [0 1] >>"
        );
    }
    let doc = page_of(
        &format!("/ColorSpace << /CS [/Separation /Red /DeviceRGB {function}] >>"),
        b"/CS cs 0.5 scn 0 0 5 5 re f",
        Vec::new(),
    );
    assert_eq!(
        events(&doc).fills,
        vec![([0.5, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

#[test]
fn a_calculator_tint_of_seventy_thousand_operators_paints_its_colour() {
    // 70,002 operators: past the 65,536 a calculator function was parsed to.
    let program = format!("{{ {}pop 1 0 0 }}", "0 add ".repeat(35_000));
    let doc = page_of(
        "/ColorSpace << /CS [/Separation /Red /DeviceRGB 5 0 R] >>",
        b"/CS cs 0.5 scn 0 0 5 5 re f",
        vec![stream(
            "/FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1]",
            program.as_bytes(),
        )],
    );
    assert_eq!(
        events(&doc).fills,
        vec![([1.0, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

#[test]
fn content_hidden_through_forty_membership_dictionaries_stays_hidden() {
    // Forty membership dictionaries, each naming the next, the last an OFF group: past the
    // 32 levels after which membership counted as visible.
    let mut extra = vec![b"<< /Type /OCG /Name (secret) >>".to_vec()];
    for level in 0..40 {
        let next = if level == 39 { 5 } else { 7 + level };
        extra.push(format!("<< /Type /OCMD /OCGs {next} 0 R >>").into_bytes());
    }
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [5 0 R] /D << /OFF [5 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Resources << /Properties << /M 6 0 R >> >> >>".to_vec(),
        stream("", b"/OC /M BDC 0 0 5 5 re f EMC 10 0 5 5 re f"),
    ];
    objects.extend(extra);
    let doc = file_of(&objects);
    assert_eq!(
        events(&doc).fills,
        vec![([0.0, 0.0, 0.0], Rect::new(10.0, 95.0, 15.0, 100.0))]
    );
}

#[derive(Default)]
struct Shadings(Vec<Option<Rect>>);
impl Device for Shadings {
    fn fill_shading(&mut self, event: &pdf_interp::ShadingEvent<'_>) {
        self.0.push(event.shading.bound());
    }
}

fn shadings(doc: &Document) -> Vec<Option<Rect>> {
    let mut device = Shadings::default();
    run_page_contents(
        doc,
        &doc.page(0).expect("page"),
        &mut device,
        &RunOptions::default(),
    )
    .expect("interpret fixture");
    device.0
}

#[test]
fn a_mesh_of_more_than_a_million_triangles_is_painted() {
    // A strip of 1,050,000 triangles: past the 1,000,000 a free-form mesh was cut at, after
    // which the shading was not painted at all.
    let mut data = Vec::new();
    for vertex in 0..1_050_002u32 {
        data.push(u8::from(vertex >= 3));
        let x = (vertex % 2) * 65_535;
        let y = (vertex / 2 % 2) * 65_535;
        data.extend_from_slice(&u16::try_from(x).expect("16 bits").to_be_bytes());
        data.extend_from_slice(&u16::try_from(y).expect("16 bits").to_be_bytes());
        data.extend_from_slice(&[255, 0, 0]);
    }
    let doc = page_of(
        "/Shading << /Sh 5 0 R >>",
        b"/Sh sh",
        vec![stream(
            "/ShadingType 4 /ColorSpace /DeviceRGB /BitsPerCoordinate 16 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [0 100 0 100 0 1 0 1 0 1]",
            &data,
        )],
    );
    assert_eq!(
        shadings(&doc),
        vec![Some(Rect::new(0.0, 0.0, 100.0, 100.0))]
    );
}

#[test]
fn a_mesh_of_seventy_thousand_patches_is_painted() {
    // 70,000 Coons patches: past the 65,536 a patch mesh was cut at.
    let mut data = Vec::new();
    for _ in 0..70_000 {
        data.push(0);
        for point in 0..12u32 {
            let x = (point % 4) * 21_845;
            let y = (point / 4) * 21_845;
            data.extend_from_slice(&u16::try_from(x).expect("16 bits").to_be_bytes());
            data.extend_from_slice(&u16::try_from(y).expect("16 bits").to_be_bytes());
        }
        for _ in 0..4 {
            data.extend_from_slice(&[0, 0, 255]);
        }
    }
    let doc = page_of(
        "/Shading << /Sh 5 0 R >>",
        b"/Sh sh",
        vec![stream(
            "/ShadingType 6 /ColorSpace /DeviceRGB /BitsPerCoordinate 16 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [0 100 0 100 0 1 0 1 0 1]",
            &data,
        )],
    );
    assert_eq!(shadings(&doc).len(), 1);
}

#[test]
fn an_image_masked_twenty_deep_is_drawn() {
    // Each soft mask has a soft mask of its own, twenty deep: past the 16 levels an image's
    // masks were loaded through, after which the image was not drawn.
    let mut extra = vec![stream(
        "/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 6 0 R",
        &[255, 0, 0],
    )];
    for level in 0..20 {
        let mask = if level < 19 {
            format!(" /SMask {} 0 R", 7 + level)
        } else {
            String::new()
        };
        extra.push(stream(
            &format!(
                "/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8{mask}"
            ),
            &[255],
        ));
    }
    let doc = page_of(
        "/XObject << /Im 5 0 R >>",
        b"q 10 0 0 10 0 0 cm /Im Do Q",
        extra,
    );
    let drawn = events(&doc).images;
    assert_eq!(drawn.len(), 1);
    assert_eq!(drawn[0].rgb, vec![255, 0, 0]);
}

#[test]
fn an_image_whose_mask_comes_back_to_it_is_skipped() {
    // The soft mask's soft mask is the image itself: the chain stops there instead of
    // running until the stack runs out.
    let doc = page_of(
        "/XObject << /Im 5 0 R >>",
        b"q 10 0 0 10 0 0 cm /Im Do Q",
        vec![
            stream(
                "/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /SMask 6 0 R",
                &[255],
            ),
            stream(
                "/Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /SMask 5 0 R",
                &[255],
            ),
        ],
    );
    assert!(events(&doc).images.is_empty());
}

#[test]
fn a_widget_whose_field_type_is_seventy_parents_up_is_drawn() {
    // The widget's /FT and /T sit on its seventieth ancestor: past the 64 parents the
    // inheritance was followed, after which the widget counted as no field and was skipped.
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R /Annots [5 0 R] >>"
            .to_vec(),
        stream("", b""),
        b"<< /Type /Annot /Subtype /Widget /Rect [0 0 10 10] /F 4 /Parent 7 0 R /AP << /N 6 0 R >> >>"
            .to_vec(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 10 10]",
            b"1 0 0 rg 0 0 10 10 re f",
        ),
    ];
    for level in 0..70 {
        objects.push(if level == 69 {
            format!("<< /FT /Tx /T (top) /Kids [{} 0 R] >>", 6 + level).into_bytes()
        } else {
            format!("<< /Parent {} 0 R /Kids [{} 0 R] >>", 8 + level, 6 + level).into_bytes()
        });
    }
    let doc = file_of(&objects);
    let mut drawn = Events::default();
    pdf_interp::run_annotations(
        &doc,
        &doc.page(0).expect("page"),
        &mut drawn,
        &RunOptions::default(),
    )
    .expect("interpret fixture");
    assert_eq!(
        drawn.fills,
        vec![([1.0, 0.0, 0.0], Rect::new(0.0, 90.0, 10.0, 100.0))]
    );
}

#[test]
fn a_tint_of_thirteen_inputs_is_interpolated() {
    // Thirteen colorants feed a sampled tint transform whose red follows the first one.
    // Past 12 inputs the nearest lower sample was taken: tint 0.5 painted black.
    let samples: Vec<u8> = (0..1 << 13)
        .flat_map(|index: u32| [if index & 1 == 1 { 255 } else { 0 }, 0, 0])
        .collect();
    let names: Vec<String> = (0..13).map(|i| format!("/C{i}")).collect();
    let doc = page_of(
        &format!(
            "/ColorSpace << /CS [/DeviceN [{}] /DeviceRGB 5 0 R] >>",
            names.join(" ")
        ),
        b"/CS cs 0.5 0 0 0 0 0 0 0 0 0 0 0 0 scn 0 0 5 5 re f",
        vec![stream(
            &format!(
                "/FunctionType 0 /Domain [{}] /Range [0 1 0 1 0 1] /Size [{}] /BitsPerSample 8",
                ["0 1"; 13].join(" "),
                ["2"; 13].join(" ")
            ),
            &samples,
        )],
    );
    assert_eq!(
        events(&doc).fills,
        vec![([0.5, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

#[test]
fn a_fill_after_a_hundred_unknown_operators_is_painted() {
    // A hundred and one unknown operators come before the fill; the rest of the stream used
    // to be dropped after the hundredth.
    let mut content = "foo ".repeat(101).into_bytes();
    content.extend_from_slice(b"1 0 0 rg 0 0 5 5 re f");
    let doc = page_of("", &content, Vec::new());
    assert_eq!(
        events(&doc).fills,
        vec![([1.0, 0.0, 0.0], Rect::new(0.0, 95.0, 5.0, 100.0))]
    );
}

/// Paints a tiling pattern by running its cell, as a renderer does.
struct Tiles;
impl Device for Tiles {
    fn fill_path(&mut self, _path: &Path, event: &FillEvent<'_>) {
        if let Paint::Tiling(tile) = event.brush.paint {
            let _ = tile.run_cell(self);
        }
    }
}

#[test]
fn a_run_that_ran_out_of_stack_anywhere_fails() {
    // Three thousand tiling patterns, each filling its cell with the next. Loading the one at
    // the depth where the stack ran out read it as "not a pattern", painted a plain colour, and
    // the run succeeded as if the page were whole.
    let pattern = "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
                   /BBox [0 0 10 10] /XStep 10 /YStep 10";
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        Vec::new(),
        stream("", b"/Pattern cs /P scn 0 0 10 10 re f"),
        stream(pattern, b"0 0 1 1 re f"),
    ];
    for _ in 0..3000 {
        let inner = objects.len();
        objects.push(stream(
            &format!("{pattern} /Resources << /Pattern << /P {inner} 0 R >> >>"),
            b"/Pattern cs /P scn 0 0 10 10 re f",
        ));
    }
    objects[2] = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R \
         /Resources << /Pattern << /P {} 0 R >> >> >>",
        objects.len()
    )
    .into_bytes();
    let doc = file_of(&objects);
    let error = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            run_page_contents(
                &doc,
                &doc.page(0).expect("page"),
                &mut Tiles,
                &RunOptions::default(),
            )
            .map_err(|error| error.to_string())
        })
        .expect("thread")
        .join()
        .expect("no overflow")
        .expect_err("a run cut short by the stack is not the page");
    assert!(
        error.contains("deeper than the thread's stack holds"),
        "{error}"
    );
}

/// A one-page scan as fax and archive software writes it: JBIG2 gives 1 for black where a PDF
/// image gives 0, so the filter turns the bits over once. Twice, and the page is a negative.
#[test]
fn a_jbig2_scan_is_black_ink_on_white_paper() {
    // Eight rows, the left half ink.
    let mmr = pdf_codec::encode_ccitt_g4(&[0xF0; 8], 8, 8, true).expect("encode the rows");
    let mut data = Vec::new();
    let mut segment = |number: u32, kind: u8, body: &[u8]| {
        data.extend_from_slice(&number.to_be_bytes());
        data.extend_from_slice(&[kind, 0, 1]);
        data.extend_from_slice(&(body.len() as u32).to_be_bytes());
        data.extend_from_slice(body);
    };
    let size = [0, 0, 0, 8, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0];
    segment(0, 48, &[&size[..], &[0, 0, 0]].concat());
    segment(1, 38, &[&size[..], &[0, 1], &mmr[..]].concat());
    let mut image = Dict::new();
    image.insert("Subtype", Object::name("Image"));
    image.insert("Width", 8);
    image.insert("Height", 8);
    image.insert("BitsPerComponent", 1);
    image.insert("ColorSpace", Object::name("DeviceGray"));
    image.insert("Filter", Object::name("JBIG2Decode"));
    let mut b = PdfBuilder::new();
    b.page(100.0, 100.0)
        .resource("XObject", "Im", Object::Stream(Stream::new(image, data)))
        .raw_content(b"/Im Do");
    let rgb = &events(&b.build()).images[0].rgb;
    assert_eq!(rgb[..3], [0, 0, 0], "ink");
    assert_eq!(rgb[7 * 3..8 * 3], [255, 255, 255], "paper");
}
