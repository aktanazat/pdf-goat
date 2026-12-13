use pdf_font::{Font, FontError, Rect};

fn header(contours: i16, bounds: [i16; 4]) -> Vec<u8> {
    [contours, bounds[0], bounds[1], bounds[2], bounds[3]]
        .into_iter()
        .flat_map(i16::to_be_bytes)
        .collect()
}

fn simple(points: &[(i16, i16, bool)], bounds: [i16; 4]) -> Vec<u8> {
    let mut glyph = header(1, bounds);
    glyph.extend_from_slice(&((points.len() - 1) as u16).to_be_bytes());
    glyph.extend_from_slice(&[0, 0]);
    glyph.extend(points.iter().map(|point| u8::from(point.2)));
    let mut previous = 0;
    for &(x, _, _) in points {
        glyph.extend_from_slice(&(x - previous).to_be_bytes());
        previous = x;
    }
    previous = 0;
    for &(_, y, _) in points {
        glyph.extend_from_slice(&(y - previous).to_be_bytes());
        previous = y;
    }
    glyph
}

fn rectangle() -> Vec<u8> {
    simple(
        &[
            (100, 200, true),
            (500, 200, true),
            (500, 800, true),
            (100, 800, true),
        ],
        [100, 200, 500, 800],
    )
}

fn composite(child: u16, flags: u16, bounds: [i16; 4]) -> Vec<u8> {
    let mut glyph = header(-1, bounds);
    glyph.extend_from_slice(&(flags | 3).to_be_bytes());
    glyph.extend_from_slice(&child.to_be_bytes());
    glyph.extend_from_slice(&20i16.to_be_bytes());
    glyph.extend_from_slice(&30i16.to_be_bytes());
    glyph
}

fn sfnt(tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    let mut data = vec![0u8; 12 + tables.len() * 16];
    data[..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    data[4..6].copy_from_slice(&(tables.len() as u16).to_be_bytes());
    for (i, (tag, table)) in tables.into_iter().enumerate() {
        let offset = data.len() as u32;
        let record = 12 + i * 16;
        data[record..record + 4].copy_from_slice(&tag);
        data[record + 8..record + 12].copy_from_slice(&offset.to_be_bytes());
        data[record + 12..record + 16].copy_from_slice(&(table.len() as u32).to_be_bytes());
        data.extend_from_slice(&table);
        data.resize(data.len().next_multiple_of(4), 0);
    }
    data
}

fn font_tables(glyphs: &[Vec<u8>], bearings: &[i16]) -> Vec<([u8; 4], Vec<u8>)> {
    let count = glyphs.len() as u16;
    let mut head = vec![0u8; 54];
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[50..52].copy_from_slice(&1i16.to_be_bytes());
    let mut hhea = vec![0u8; 36];
    hhea[34..36].copy_from_slice(&count.to_be_bytes());
    let mut maxp = vec![0, 1, 0, 0];
    maxp.extend_from_slice(&count.to_be_bytes());
    let mut hmtx = Vec::new();
    let mut loca = vec![0u8; 4];
    let mut glyf = Vec::new();
    for (glyph, bearing) in glyphs.iter().zip(bearings) {
        hmtx.extend_from_slice(&600u16.to_be_bytes());
        hmtx.extend_from_slice(&bearing.to_be_bytes());
        glyf.extend_from_slice(glyph);
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
    }
    // A zero-length record still needs the table directory to point inside the file.
    glyf.push(0);
    vec![
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"maxp", maxp),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"glyf", glyf),
    ]
}

fn font(glyphs: &[Vec<u8>], bearings: &[i16]) -> Font {
    Font::parse(sfnt(font_tables(glyphs, bearings))).expect("valid sfnt fixture")
}

macro_rules! empty_glyph {
    ($name:ident, $glyph:expr) => {
        #[test]
        fn $name() {
            let font = font(&[$glyph], &[0]);
            assert_eq!(font.glyph_bounds(0), Ok(None));
        }
    };
}

empty_glyph!(empty_loca_has_no_glyph_bounds, Vec::new());
empty_glyph!(
    zero_contours_ignore_nonzero_header_bounds,
    header(0, [-50, -50, 50, 50])
);
empty_glyph!(
    single_oncurve_hint_point_has_no_glyph_bounds,
    simple(&[(100, 200, true)], [100, 200, 100, 200])
);

#[test]
fn zero_area_offcurve_contour_is_not_an_empty_outline() {
    let font = font(
        &[simple(&[(100, 200, false)], [100, 200, 100, 200])],
        &[100],
    );
    assert_eq!(
        font.glyph_bounds(0),
        Ok(Some(Rect {
            x_min: 100.0,
            y_min: 200.0,
            x_max: 100.0,
            y_max: 200.0
        }))
    );
}

#[test]
fn stored_bounds_receive_the_outline_phantom_origin_shift() {
    let font = font(&[rectangle()], &[50]);
    assert_eq!(
        font.glyph_bounds(0),
        Ok(Some(Rect {
            x_min: 50.0,
            y_min: 200.0,
            x_max: 450.0,
            y_max: 800.0
        }))
    );
}

#[test]
fn composite_bounds_use_the_component_metrics_origin() {
    let font = font(
        &[rectangle(), composite(0, 0x0200, [120, 230, 520, 830])],
        &[50, 5],
    );
    assert_eq!(
        font.glyph_bounds(1),
        Ok(Some(Rect {
            x_min: 70.0,
            y_min: 230.0,
            x_max: 470.0,
            y_max: 830.0
        }))
    );
}

#[test]
fn composite_bounds_without_component_metrics_use_the_parent_origin() {
    let font = font(
        &[rectangle(), composite(0, 0, [120, 230, 520, 830])],
        &[50, 10],
    );
    assert_eq!(
        font.glyph_bounds(1),
        Ok(Some(Rect {
            x_min: 10.0,
            y_min: 230.0,
            x_max: 410.0,
            y_max: 830.0
        }))
    );
}

#[test]
fn composite_of_empty_glyphs_has_no_bounds() {
    let font = font(
        &[Vec::new(), composite(0, 0, [-100, -100, 100, 100])],
        &[0, 0],
    );
    assert_eq!(font.glyph_bounds(1), Ok(None));
}

#[test]
fn missing_glyph_id_is_not_an_empty_outline() {
    let font = font(&[rectangle()], &[100]);
    assert_eq!(
        font.glyph_bounds(1),
        Err(FontError::Missing("glyph id out of range"))
    );
}

#[test]
fn truncated_glyph_coordinates_are_not_an_empty_outline() {
    let mut glyph = rectangle();
    glyph.truncate(18);
    let font = font(&[glyph], &[100]);
    assert!(matches!(font.glyph_bounds(0), Err(FontError::Truncated(_))));
}

#[test]
fn missing_glyf_table_is_not_an_empty_outline() {
    let mut tables = font_tables(&[rectangle()], &[100]);
    tables.retain(|(tag, _)| tag != b"glyf");
    let font = Font::parse(sfnt(tables)).expect("font metrics remain available");
    assert_eq!(font.glyph_bounds(0), Err(FontError::Missing("glyf table")));
}

#[test]
fn composite_cycles_are_malformed() {
    let font = font(&[composite(0, 0x0200, [0, 0, 100, 100])], &[0]);
    assert_eq!(
        font.glyph_bounds(0),
        Err(FontError::Malformed("composite glyph contains itself"))
    );
}

#[test]
fn composites_nest_deeper_than_sixteen_levels() {
    // Forty levels, each placing the one below 20 units right and 30 up: deeper than the
    // sixteen levels composites used to be cut at.
    let mut glyphs = vec![rectangle()];
    glyphs.extend((0..40).map(|child| composite(child, 0, [0, 0, 0, 0])));
    let font = font(&glyphs, &vec![0; glyphs.len()]);
    let bounds = font.glyph_bounds(40).expect("loads").expect("has points");
    assert_eq!(
        (bounds.x_max - bounds.x_min, bounds.y_max - bounds.y_min),
        (400.0, 600.0)
    );
}

#[test]
fn a_composite_of_twenty_thousand_components_loads() {
    // More components than the 16,384 one glyph used to be cut at, all the same glyph.
    const COUNT: usize = 20_000;
    let mut glyph = header(-1, [0, 0, 0, 0]);
    for i in 0..COUNT {
        let more = if i + 1 < COUNT { 0x0020 } else { 0 };
        glyph.extend_from_slice(&(more | 3u16).to_be_bytes());
        glyph.extend_from_slice(&0u16.to_be_bytes());
        glyph.extend_from_slice(&(i as i16 % 100).to_be_bytes());
        glyph.extend_from_slice(&0i16.to_be_bytes());
    }
    let font = font(&[rectangle(), glyph], &[0, 0]);
    let bounds = font.glyph_bounds(1).expect("loads").expect("has points");
    assert_eq!(bounds.x_max - bounds.x_min, 400.0 + 99.0);
}

#[test]
fn a_font_of_six_hundred_tables_parses() {
    // More tables than the 512 a directory was cut at, the extra ones empty.
    let mut tables = font_tables(&[rectangle()], &[100]);
    for index in 0..600_u16 {
        let [a, b] = index.to_be_bytes();
        tables.push(([b'x', b'x', a, b], Vec::new()));
    }
    let font = Font::parse(sfnt(tables)).expect("parses");
    assert!(font.glyph_bounds(0).expect("loads").is_some());
}

#[test]
fn a_glyph_of_more_than_a_million_points_loads() {
    // 10,000 copies of a glyph of 128 points: more points, and segments, than the 2^20 one
    // glyph was cut at.
    let points: Vec<(i16, i16, bool)> =
        (0..128).map(|i| (i % 64 * 10, i / 64 * 10, true)).collect();
    let many = simple(&points, [0, 0, 630, 10]);
    const COUNT: usize = 10_000;
    let mut glyph = header(-1, [0, 0, 0, 0]);
    for i in 0..COUNT {
        let more = if i + 1 < COUNT { 0x0020 } else { 0 };
        glyph.extend_from_slice(&(more | 3u16).to_be_bytes());
        glyph.extend_from_slice(&0u16.to_be_bytes());
        glyph.extend_from_slice(&0i16.to_be_bytes());
        glyph.extend_from_slice(&(i as i16 % 7).to_be_bytes());
    }
    let font = font(&[many, glyph], &[0, 0]);
    let bounds = font.glyph_bounds(1).expect("loads").expect("has points");
    assert_eq!(bounds.y_max - bounds.y_min, 10.0 + 6.0);
}

fn cff() -> Font {
    let data = vec![
        1, 0, 4, 4, 0, 1, 1, 1, 2, b'B', 0, 1, 1, 1, 3, 160, 17, 0, 0, 0, 0, 0, 2, 1, 1, 2, 14, 14,
        239, 247, 92, 21, 189, 139, 139, 239, 89, 139, 5, 14,
    ];
    Font::parse(data).expect("valid CFF fixture")
}

#[test]
fn cff_empty_charstring_has_no_bounds() {
    assert_eq!(cff().glyph_bounds(0), Ok(None));
}

#[test]
fn cff_bounds_follow_charstring_geometry() {
    assert_eq!(
        cff().glyph_bounds(1),
        Ok(Some(Rect {
            x_min: 100.0,
            y_min: 200.0,
            x_max: 150.0,
            y_max: 300.0
        }))
    );
}

/// A Type 2 charstring number.
fn cff_number(value: i32) -> Vec<u8> {
    match value {
        -107..=107 => vec![(value + 139) as u8],
        108..=1131 => vec![
            ((value - 108) / 256 + 247) as u8,
            ((value - 108) % 256) as u8,
        ],
        -1131..=-108 => vec![
            ((-value - 108) / 256 + 251) as u8,
            ((-value - 108) % 256) as u8,
        ],
        _ => {
            let mut bytes = vec![28];
            bytes.extend_from_slice(&i16::try_from(value).expect("16 bits").to_be_bytes());
            bytes
        }
    }
}

/// A CFF INDEX with four-byte offsets.
fn cff_index(items: &[Vec<u8>]) -> Vec<u8> {
    if items.is_empty() {
        return vec![0, 0];
    }
    let mut out = u16::try_from(items.len())
        .expect("count")
        .to_be_bytes()
        .to_vec();
    out.push(4);
    let mut offset = 1u32;
    out.extend_from_slice(&offset.to_be_bytes());
    for item in items {
        offset += u32::try_from(item.len()).expect("size");
        out.extend_from_slice(&offset.to_be_bytes());
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// A dictionary integer in its five-byte form, so offsets can be laid out ahead.
fn cff_int(value: usize) -> Vec<u8> {
    let mut bytes = vec![29];
    bytes.extend_from_slice(&i32::try_from(value).expect("offset").to_be_bytes());
    bytes
}

/// A bare CFF font: glyph 0 an empty `.notdef`, glyph 1 `glyph`, and `subrs` as its local
/// subroutines.
fn cff_with_subrs(glyph: Vec<u8>, subrs: &[Vec<u8>]) -> Font {
    Font::parse(cff_program(glyph, subrs)).expect("valid CFF fixture")
}

/// The program of [`cff_with_subrs`].
fn cff_program(glyph: Vec<u8>, subrs: &[Vec<u8>]) -> Vec<u8> {
    cff_program_with_top(glyph, subrs, &[])
}

/// [`cff_program`] with `extra` entries at the start of its Top DICT.
fn cff_program_with_top(glyph: Vec<u8>, subrs: &[Vec<u8>], extra: &[u8]) -> Vec<u8> {
    let header = [1u8, 0, 4, 4];
    let name = cff_index(&[b"B".to_vec()]);
    let top_size = cff_index(&[vec![0; 17 + extra.len()]]).len();
    let strings = cff_index(&[]);
    let global = cff_index(&[]);
    let charstrings = cff_index(&[vec![14], glyph]);
    let charstrings_at = header.len() + name.len() + top_size + strings.len() + global.len();
    let private_at = charstrings_at + charstrings.len();
    // The private dictionary is six bytes, so the local subroutines start right after it.
    let private = [cff_int(6), vec![19]].concat();
    let top = [
        extra.to_vec(),
        cff_int(charstrings_at),
        vec![17],
        cff_int(private.len()),
        cff_int(private_at),
        vec![18],
    ]
    .concat();
    [
        header.to_vec(),
        name,
        cff_index(&[top]),
        strings,
        global,
        charstrings,
        private,
        cff_index(subrs),
    ]
    .concat()
}

/// A local subroutine drawing the square from (100, 200) to (150, 300), then returning.
fn cff_square() -> Vec<u8> {
    [
        cff_number(100),
        cff_number(200),
        vec![21],
        cff_number(50),
        cff_number(0),
        vec![5],
        cff_number(0),
        cff_number(100),
        vec![5, 11],
    ]
    .concat()
}

const SQUARE: Rect = Rect {
    x_min: 100.0,
    y_min: 200.0,
    x_max: 150.0,
    y_max: 300.0,
};

#[test]
fn cff_subroutines_twenty_deep_draw_their_glyph() {
    // Twenty local subroutines, each calling the next: deeper than the 16 levels a Type 2
    // charstring ran. With fewer than 1,240 subroutines the bias is 107.
    let subrs: Vec<Vec<u8>> = (0..20)
        .map(|level| {
            if level == 19 {
                cff_square()
            } else {
                [cff_number(level + 1 - 107), vec![10, 11]].concat()
            }
        })
        .collect();
    let font = cff_with_subrs([cff_number(-107), vec![10, 14]].concat(), &subrs);
    assert_eq!(font.glyph_bounds(1), Ok(Some(SQUARE)));
}

#[test]
fn a_cff_glyph_calling_a_subroutine_four_hundred_thousand_times_draws() {
    // 400,000 calls of a subroutine that only returns run 1.2 million charstring bytes: past
    // the 1,000,000 a Type 2 glyph was allowed.
    let mut glyph = Vec::new();
    for _ in 0..400_000 {
        glyph.extend_from_slice(&cff_number(-107));
        glyph.push(10);
    }
    glyph.extend_from_slice(&cff_number(-106));
    glyph.extend_from_slice(&[10, 14]);
    let font = cff_with_subrs(glyph, &[vec![11], cff_square()]);
    assert_eq!(font.glyph_bounds(1), Ok(Some(SQUARE)));
}

#[test]
fn subsetting_follows_subroutines_twenty_deep_and_drops_the_unused_one() {
    // Glyph 1 reaches its outline through twenty nested subroutines; a twenty-first, 5,000
    // bytes long, is called by nothing. Past ten levels the subsetter stopped following the
    // calls and kept every subroutine.
    let mut subrs: Vec<Vec<u8>> = (0..20)
        .map(|level| {
            if level == 19 {
                cff_square()
            } else {
                [cff_number(level + 1 - 107), vec![10, 11]].concat()
            }
        })
        .collect();
    subrs.push([vec![139; 5000], vec![11]].concat());
    let program = cff_program([cff_number(-107), vec![10, 14]].concat(), &subrs);
    let keep: std::collections::BTreeSet<u16> = [0, 1].into_iter().collect();
    let forgotten = pdf_font::forget_glyphs(program, &keep).expect("subset");
    assert!(
        forgotten.data.len() < 5000,
        "{} bytes",
        forgotten.data.len()
    );
    let font = Font::parse(forgotten.data).expect("the subset parses");
    assert_eq!(font.glyph_bounds(1), Ok(Some(SQUARE)));
}

#[test]
fn a_cff_real_number_of_seventy_characters_parses() {
    // The italic angle is written with sixty-eight digits after the point: past the 64
    // characters a real number was read to before the font was refused as malformed.
    let mut nibbles = vec![0, 0xa];
    nibbles.extend([1; 68]);
    nibbles.extend([0xf, 0xf]);
    let mut angle = vec![30];
    angle.extend(nibbles.chunks(2).map(|pair| pair[0] << 4 | pair[1]));
    angle.extend([12, 2]);
    let program = cff_program_with_top(
        [cff_number(-107), vec![10, 14]].concat(),
        &[cff_square()],
        &angle,
    );
    let font = Font::parse(program).expect("the font parses");
    assert_eq!(font.glyph_bounds(1), Ok(Some(SQUARE)));
}

#[test]
fn a_cmap_of_three_hundred_encodings_maps_through_its_last() {
    // The only usable encoding record is the three hundredth: past the 256 records a cmap was
    // read to, after which the font mapped no character.
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&300u16.to_be_bytes());
    let unknown_at = 4 + 300 * 8_u32;
    let format4_at = unknown_at + 4;
    for index in 0..300u16 {
        let (platform, encoding, offset) = if index == 299 {
            (3u16, 1u16, format4_at)
        } else {
            (1, 0, unknown_at)
        };
        cmap.extend_from_slice(&platform.to_be_bytes());
        cmap.extend_from_slice(&encoding.to_be_bytes());
        cmap.extend_from_slice(&offset.to_be_bytes());
    }
    // A subtable of a format no reader knows, then format 4 mapping 'A' to glyph 1.
    cmap.extend_from_slice(&[0, 99, 0, 4]);
    for value in [
        4u16, 32, 0, 4, 4, 1, 0, 0x41, 0xFFFF, 0, 0x41, 0xFFFF, 0xFFC0, 1, 0, 0,
    ] {
        cmap.extend_from_slice(&value.to_be_bytes());
    }
    let mut tables = font_tables(&[Vec::new(), rectangle()], &[0, 0]);
    tables.push((*b"cmap", cmap));
    let font = Font::parse(sfnt(tables)).expect("valid sfnt fixture");
    assert_eq!(font.glyph_for_char('A'), Some(1));
}

/// Forty local subroutines, each calling the next twice, the last running `leaf`; the glyph
/// runs `before`, calls the first, then draws the square.
fn cff_subroutine_tree(before: &[u8], leaf: Vec<u8>, step: &[u8]) -> Font {
    let mut subrs: Vec<Vec<u8>> = (0..40)
        .map(|level| {
            if level == 39 {
                leaf.clone()
            } else {
                let next = cff_number(level + 1 - 107);
                [step, &next, &[10], step, &next, &[10, 11]].concat()
            }
        })
        .collect();
    subrs.push(cff_square());
    let glyph = [
        before,
        &cff_number(-107),
        &[10],
        &cff_number(40 - 107),
        &[10, 14],
    ]
    .concat();
    cff_with_subrs(glyph, &subrs)
}

#[test]
fn cff_subroutines_that_call_each_other_twice_over_run_once_a_state() {
    // 2^40 calls of subroutines that draw nothing: each runs once from the one state it is
    // called in, and the glyph draws its square. They used to run every call.
    let font = cff_subroutine_tree(&[], vec![11], &[]);
    assert_eq!(font.glyph_bounds(1), Ok(Some(SQUARE)));
}

#[test]
fn a_cff_glyph_that_would_draw_more_than_memory_holds_fails_before_drawing() {
    // The same tree with a line at each leaf: 2^39 lines. Its size is known before any of it
    // is drawn, so it fails at once instead of drawing until memory runs out.
    let font = cff_subroutine_tree(
        &[],
        [cff_number(1), cff_number(0), vec![5, 11]].concat(),
        &[],
    );
    let error = font
        .glyph_bounds(1)
        .expect_err("more than the memory available");
    assert!(error.to_string().contains("memory"), "{error}");
}

#[test]
fn cff_subroutines_that_never_repeat_a_state_and_draw_nothing_fail_naming_the_glyph() {
    // Each call adds one to a counter first, so no call starts where another did: 2^40 calls,
    // none drawing. Past ten operations per byte of code without drawing, the glyph fails.
    let font = cff_subroutine_tree(
        &cff_number(0),
        vec![11],
        &[cff_number(1), vec![12, 10]].concat(),
    );
    match font.glyph_bounds(1) {
        Err(FontError::Unproductive {
            glyph,
            operations,
            limit,
        }) => {
            assert_eq!(glyph, 1);
            assert!(operations > limit, "{operations} > {limit}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn cff_subroutines_that_only_declare_hints_fail_naming_the_glyph() {
    // Each call declares two stem hints first, so no call starts where another did (the stems
    // declared are part of its state): 2^40 calls, none drawing. Hints draw nothing, so past
    // ten operations per byte of code the glyph fails; counted as drawing, they kept it running
    // until it held most of the memory available.
    let hint = [cff_number(0), cff_number(10), vec![1]].concat();
    let font = cff_subroutine_tree(&[], vec![11], &[hint.clone(), hint].concat());
    match font.glyph_bounds(1) {
        Err(FontError::Unproductive {
            glyph,
            operations,
            limit,
        }) => {
            assert_eq!(glyph, 1);
            assert!(operations > limit, "{operations} > {limit}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_composite_whose_levels_double_fails_before_placing_a_point() {
    // Each of forty levels uses the next twice: 2^40 rectangles from a font of a few hundred
    // bytes. Counted before any is placed, it fails at once; it used to place points until
    // the memory available ran out.
    let mut glyphs = vec![rectangle()];
    for child in 0..40_u16 {
        let mut glyph = header(-1, [0, 0, 0, 0]);
        for more in [0x0020_u16, 0] {
            glyph.extend_from_slice(&(more | 3).to_be_bytes());
            glyph.extend_from_slice(&child.to_be_bytes());
            glyph.extend_from_slice(&0i16.to_be_bytes());
            glyph.extend_from_slice(&0i16.to_be_bytes());
        }
        glyphs.push(glyph);
    }
    let bearings = vec![0; glyphs.len()];
    let font = font(&glyphs, &bearings);
    let error = font
        .glyph_bounds(40)
        .expect_err("more points than memory holds");
    assert_eq!(
        error,
        FontError::LimitExceeded("composite glyph points beyond the memory available")
    );
}
