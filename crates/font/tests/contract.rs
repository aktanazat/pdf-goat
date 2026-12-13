//! Public font contracts. The system-font cases require the macOS Helvetica
//! collection and an installed face covering Japanese; missing assets fail.

use pdf_font::{
    BaseEncoding, CMap, CharCode, CidCollection, EmbedGlyph, Encoding, Font, FontKind, FontLocator,
    FontRequest, MatchQuality, PathOp, Rect, Script, Standard14, ToUnicodeMap, embed_font,
    glyph_name_to_unicode, subset_truetype, write_to_unicode_cmap,
};

const HELVETICA_TTC: &str = "/System/Library/Fonts/Helvetica.ttc";

// ---- Type 1 fixture -------------------------------------------------------------------------

enum Cs {
    N(i32),
    Op(u8),
    Esc(u8),
}

fn encrypt(plain: &[u8], mut r: u16) -> Vec<u8> {
    plain
        .iter()
        .map(|&p| {
            let c = p ^ (r >> 8) as u8;
            r = u16::from(c)
                .wrapping_add(r)
                .wrapping_mul(52845)
                .wrapping_add(22719);
            c
        })
        .collect()
}

fn charstring(items: &[Cs]) -> Vec<u8> {
    let mut plain = vec![0u8; 4];
    for item in items {
        match *item {
            Cs::N(v @ -107..=107) => plain.push((v + 139) as u8),
            Cs::N(v @ 108..=1131) => {
                plain.extend_from_slice(&[((v - 108) / 256 + 247) as u8, ((v - 108) % 256) as u8])
            }
            Cs::N(v @ -1131..=-108) => {
                plain.extend_from_slice(&[((-v - 108) / 256 + 251) as u8, ((-v - 108) % 256) as u8])
            }
            Cs::N(v) => {
                plain.push(255);
                plain.extend_from_slice(&v.to_be_bytes());
            }
            Cs::Op(op) => plain.push(op),
            Cs::Esc(op) => plain.extend_from_slice(&[12, op]),
        }
    }
    encrypt(&plain, 4330)
}

const T1_CLEAR: &str = "%!PS-AdobeFont-1.0: TestT1 001.000\n12 dict begin\n/FontName /TestT1 def\n/FontType 1 def\n\
/FontMatrix [0.001 0 0 0.001 0 0] readonly def\n/FontBBox {0 0 600 900} readonly def\n\
/Encoding StandardEncoding def\ncurrentdict end\ncurrentfile eexec\n";

/// The eexec-encrypted private part: `.notdef`, a square `A`, a square `acute` at (100,800),
/// and `Aacute` built with seac (asb 100, adx 150).
fn t1_encrypted() -> Vec<u8> {
    use Cs::{Esc, N, Op};
    let glyphs = [
        (".notdef", charstring(&[N(0), N(250), Op(13), Op(14)])),
        (
            "A",
            charstring(&[
                N(50),
                N(600),
                Op(13),
                N(0),
                N(0),
                Op(21),
                N(500),
                N(0),
                Op(5),
                N(0),
                N(700),
                Op(5),
                N(-500),
                N(0),
                Op(5),
                Op(9),
                Op(14),
            ]),
        ),
        (
            "acute",
            charstring(&[
                N(100),
                N(300),
                Op(13),
                N(0),
                N(800),
                Op(21),
                N(100),
                N(0),
                Op(5),
                N(0),
                N(100),
                Op(5),
                N(-100),
                N(0),
                Op(5),
                Op(9),
                Op(14),
            ]),
        ),
        (
            "Aacute",
            charstring(&[
                N(50),
                N(600),
                Op(13),
                N(100),
                N(150),
                N(0),
                N(65),
                N(194),
                Esc(6),
            ]),
        ),
    ];
    let mut private = vec![0u8; 4];
    private.extend_from_slice(
        b"dup /Private 8 dict dup begin\n/RD {string currentfile exch readstring pop} executeonly def\n\
/ND {noaccess def} executeonly def\n/NP {noaccess put} executeonly def\n/lenIV 4 def\n/Subrs 0 array\nND\n\
2 index /CharStrings 4 dict dup begin\n",
    );
    for (name, cs) in &glyphs {
        private.extend_from_slice(format!("/{name} {} RD ", cs.len()).as_bytes());
        private.extend_from_slice(cs);
        private.extend_from_slice(b" ND\n");
    }
    private.extend_from_slice(b"end\nend\nreadonly put\nnoaccess put\ndup /FontName get exch definefont pop\nmark currentfile closefile\n");
    encrypt(&private, 55665)
}

/// A Type 1 font whose glyph `A` runs `glyph` and whose `/Subrs` are `subrs`.
fn t1_with_subrs(glyph: &[Cs], subrs: &[Vec<Cs>]) -> Font {
    let mut private = vec![0u8; 4];
    private.extend_from_slice(
        format!(
            "dup /Private 8 dict dup begin\n/RD {{string currentfile exch readstring pop}} executeonly def\n\
/ND {{noaccess def}} executeonly def\n/NP {{noaccess put}} executeonly def\n/lenIV 4 def\n/Subrs {} array\n",
            subrs.len()
        )
        .as_bytes(),
    );
    for (index, subr) in subrs.iter().enumerate() {
        let code = charstring(subr);
        private.extend_from_slice(format!("dup {index} {} RD ", code.len()).as_bytes());
        private.extend_from_slice(&code);
        private.extend_from_slice(b" NP\n");
    }
    private.extend_from_slice(b"ND\n2 index /CharStrings 2 dict dup begin\n");
    for (name, items) in [
        (
            ".notdef",
            &[Cs::N(0), Cs::N(250), Cs::Op(13), Cs::Op(14)][..],
        ),
        ("A", glyph),
    ] {
        let code = charstring(items);
        private.extend_from_slice(format!("/{name} {} RD ", code.len()).as_bytes());
        private.extend_from_slice(&code);
        private.extend_from_slice(b" ND\n");
    }
    private.extend_from_slice(b"end\nend\nreadonly put\nnoaccess put\ndup /FontName get exch definefont pop\nmark currentfile closefile\n");
    let data = [
        T1_CLEAR.as_bytes().to_vec(),
        encrypt(&private, 55665),
        t1_trailer(),
    ]
    .concat();
    Font::parse(data).expect("Type 1 with subroutines")
}

/// Forty subroutines, each running `step` before each of its two calls of the next, the last
/// running `leaf`, then one drawing a square from (0, 0) to (100, 100); glyph `A` runs
/// `before`, calls the first and then the square.
fn t1_subroutine_tree(before: &[Cs], leaf: Vec<Cs>, step: &[Cs]) -> Font {
    use Cs::{N, Op};
    let mut subrs: Vec<Vec<Cs>> = (0..40)
        .map(|level| {
            if level == 39 {
                leaf.iter().map(Cs::copy).collect()
            } else {
                let mut subr = Vec::new();
                for _ in 0..2 {
                    subr.extend(step.iter().map(Cs::copy));
                    subr.extend([N(level + 1), Op(10)]);
                }
                subr.push(Op(11));
                subr
            }
        })
        .collect();
    subrs.push(vec![
        N(0),
        N(0),
        Op(21),
        N(100),
        N(0),
        Op(5),
        N(0),
        N(100),
        Op(5),
        N(-100),
        N(0),
        Op(5),
        Op(9),
        Op(11),
    ]);
    let mut glyph = vec![N(0), N(600), Op(13)];
    glyph.extend(before.iter().map(Cs::copy));
    glyph.extend([N(0), Op(10), N(40), Op(10), Op(14)]);
    t1_with_subrs(&glyph, &subrs)
}

impl Cs {
    fn copy(&self) -> Cs {
        match *self {
            Cs::N(v) => Cs::N(v),
            Cs::Op(op) => Cs::Op(op),
            Cs::Esc(op) => Cs::Esc(op),
        }
    }
}

const T1_SQUARE: Rect = Rect {
    x_min: 0.0,
    y_min: 0.0,
    x_max: 100.0,
    y_max: 100.0,
};

fn t1_trailer() -> Vec<u8> {
    let mut t = Vec::new();
    for _ in 0..8 {
        t.extend_from_slice(&[b'0'; 64]);
        t.push(b'\n');
    }
    t.extend_from_slice(b"cleartomark\n");
    t
}

fn t1_binary() -> Vec<u8> {
    [T1_CLEAR.as_bytes().to_vec(), t1_encrypted(), t1_trailer()].concat()
}

fn t1_hex() -> Vec<u8> {
    let hex: Vec<u8> = t1_encrypted()
        .chunks(32)
        .flat_map(|line| {
            line.iter()
                .map(|b| format!("{b:02x}"))
                .chain(["\n".to_owned()])
                .collect::<String>()
                .into_bytes()
        })
        .collect();
    [T1_CLEAR.as_bytes().to_vec(), hex, t1_trailer()].concat()
}

fn t1_pfb() -> Vec<u8> {
    let segment = |kind: u8, body: &[u8]| {
        let mut s = vec![0x80, kind];
        s.extend_from_slice(&(body.len() as u32).to_le_bytes());
        s.extend_from_slice(body);
        s
    };
    [
        segment(1, T1_CLEAR.as_bytes()),
        segment(2, &t1_encrypted()),
        segment(1, &t1_trailer()),
        vec![0x80, 3],
    ]
    .concat()
}

/// Embeds `wanted` from the Type 1 fixture twice over, then checks that code 1 names
/// and draws it, reads back as "x", and that the subset program holds exactly `kept`.
fn assert_type1_subset(wanted: &str, kept: &[&str]) {
    let font = Font::parse(t1_pfb()).expect("Type 1");
    let glyph = |name: &str| font.glyph_by_name(name).expect(name);
    let mut doc = pdf_core::Document::new();
    let request = EmbedGlyph {
        glyph_id: glyph(wanted),
        unicode: "x",
    };
    let embedded = embed_font(&mut doc, &font, &[request, request]).expect("embed");
    assert_eq!(
        embedded.codes,
        vec![vec![1u8], vec![1u8]],
        "one glyph, one code"
    );

    let dict = doc
        .get(embedded.font)
        .expect("font")
        .as_dict()
        .cloned()
        .expect("dict");
    let resolve = |key: &[u8]| doc.resolve(dict.get(key).expect("key")).expect("resolve");
    let encoding = resolve(b"Encoding");
    let differences = encoding
        .as_dict()
        .and_then(|e| e.get(b"Differences"))
        .and_then(|d| d.as_array())
        .expect("Differences");
    assert_eq!(differences[0].as_f64(), Some(1.0));
    assert_eq!(differences[1].as_name(), Some(wanted.as_bytes()));
    let to_unicode = resolve(b"ToUnicode");
    let to_unicode = doc
        .decode_stream(to_unicode.as_stream().expect("ToUnicode stream"))
        .expect("decode");
    let map = ToUnicodeMap::parse(&to_unicode.data).expect("ToUnicode parses");
    assert_eq!(map.lookup(1).as_deref(), Some("x"));

    let descriptor = resolve(b"FontDescriptor");
    let file = doc
        .resolve(
            descriptor
                .as_dict()
                .and_then(|d| d.get(b"FontFile"))
                .expect("FontFile"),
        )
        .expect("font file");
    let file = file.as_stream().expect("font file stream");
    let length = |key: &[u8]| file.dict.get(key).and_then(|v| v.as_f64()).expect("length");
    let program = doc.decode_stream(file).expect("decode").data;
    assert_eq!(
        length(b"Length1") + length(b"Length2") + length(b"Length3"),
        program.len() as f64
    );
    let subset = Font::parse(program).expect("the subset parses");
    let mut names: Vec<String> = (0..subset.num_glyphs())
        .filter_map(|id| subset.glyph_name(id))
        .collect();
    names.sort();
    assert_eq!(names, kept);
    let drawn = subset.glyph_by_name(wanted).expect("kept glyph");
    assert_eq!(
        subset.glyph_bounds(drawn).expect("subset bounds"),
        font.glyph_bounds(glyph(wanted)).expect("bounds"),
        "{wanted} draws as in the full font"
    );
}

#[test]
fn type1_embedding_keeps_an_accented_glyph_with_its_seac_parts() {
    assert_type1_subset("Aacute", &[".notdef", "A", "Aacute", "acute"]);
}

#[test]
fn type1_embedding_drops_the_glyphs_no_request_draws() {
    assert_type1_subset("acute", &[".notdef", "acute"]);
}

fn rect(x_min: f32, y_min: f32, x_max: f32, y_max: f32) -> Rect {
    Rect {
        x_min,
        y_min,
        x_max,
        y_max,
    }
}

#[test]
fn type1_binary_hex_and_pfb_forms_decode_the_same_glyphs() {
    for (form, data) in [
        ("binary", t1_binary()),
        ("hex", t1_hex()),
        ("pfb", t1_pfb()),
    ] {
        let font = Font::parse(data).unwrap_or_else(|e| panic!("{form}: {e}"));
        assert_eq!(font.kind(), FontKind::Type1, "{form}");
        assert_eq!(font.postscript_name().as_deref(), Some("TestT1"), "{form}");
        assert_eq!(font.num_glyphs(), 4, "{form}");
        assert_eq!(font.glyph_name(0).as_deref(), Some(".notdef"), "{form}");
        let a = font
            .glyph_by_name("A")
            .unwrap_or_else(|| panic!("{form}: no A"));
        assert_eq!(font.advance(a), Some(600.0), "{form}");
        assert_eq!(
            font.outline(a).ok().and_then(|o| o.bounds()),
            Some(rect(50.0, 0.0, 550.0, 700.0)),
            "{form}"
        );
        assert_eq!(font.units_per_em(), 1000, "{form}");
    }
}

#[test]
fn type1_seac_places_accent_at_adx_plus_sidebearing_difference() {
    let font = Font::parse(t1_binary()).expect("fixture parses");
    let gid = font.glyph_by_name("Aacute").expect("Aacute");
    let outline = font.outline(gid).expect("seac outline");
    assert_eq!(outline.contour_count(), 2);
    // Accent origin = adx + sbx - asb = 150 + 50 - 100; its own hsbw puts the contour at x 100.
    assert!(
        outline.ops().contains(&PathOp::MoveTo(200.0, 800.0)),
        "{:?}",
        outline.ops()
    );
    assert_eq!(outline.bounds(), Some(rect(50.0, 0.0, 550.0, 900.0)));
    assert_eq!(font.advance(gid), Some(600.0));
}

#[test]
fn type1_glyph_bounds_preserve_seac_accent_placement() {
    let font = Font::parse(t1_binary()).expect("fixture parses");
    let gid = font.glyph_by_name("Aacute").expect("Aacute");
    assert_eq!(
        font.glyph_bounds(gid),
        Ok(Some(rect(50.0, 0.0, 550.0, 900.0)))
    );
}

#[test]
fn type1_empty_charstring_has_no_bounds() {
    let font = Font::parse(t1_binary()).expect("fixture parses");
    assert_eq!(font.glyph_bounds(0), Ok(None));
}

#[test]
fn type1_builtin_standard_encoding_selects_glyphs_by_code() {
    let font = Font::parse(t1_binary()).expect("fixture parses");
    let encoding = font.builtin_encoding().expect("built-in encoding");
    assert_eq!(encoding.glyph_name(65), Some("A"));
    assert_eq!(font.simple_glyph(65, None, false), font.glyph_by_name("A"));
    assert_eq!(
        font.simple_glyph(200, Some("Aacute"), false),
        font.glyph_by_name("Aacute")
    );
}

#[test]
fn a_forgotten_type1_glyph_leaves_its_charstrings_and_its_encoding_code() {
    let clear = T1_CLEAR.replace(
        "/Encoding StandardEncoding def",
        "/Encoding 256 array 0 1 255 {1 index exch /.notdef put} for \
         dup 65 /A put dup 66 /acute put readonly def",
    );
    let program = [clear.into_bytes(), t1_encrypted(), t1_trailer()].concat();
    let font = Font::parse(program.clone()).expect("custom encoding parses");
    assert_eq!(
        font.builtin_encoding().expect("encoding").glyph_name(66),
        Some("acute")
    );
    let a = font.glyph_by_name("A").expect("A");
    let forgotten = pdf_font::forget_glyphs(program, &std::collections::BTreeSet::from([0, a]))
        .expect("forget");
    let [clear, binary, trailer] = forgotten.lengths.expect("Type 1 lengths");
    assert_eq!(clear + binary + trailer, forgotten.data.len());
    let font = Font::parse(forgotten.data).expect("the program still parses");
    assert!(
        font.glyph_bounds(font.glyph_by_name("A").expect("A"))
            .expect("A")
            .is_some()
    );
    assert_eq!(font.glyph_by_name("acute"), None);
    assert_eq!(font.glyph_by_name("Aacute"), None);
    let encoding = font.builtin_encoding().expect("encoding");
    assert_eq!(encoding.glyph_name(65), Some("A"));
    assert_ne!(encoding.glyph_name(66), Some("acute"));
}

#[test]
fn truncated_type1_never_yields_a_different_glyph() {
    let full = t1_binary();
    let reference = Font::parse(full.clone()).expect("fixture parses");
    let a_outline = reference
        .outline(reference.glyph_by_name("A").expect("A"))
        .expect("A outline");
    for len in 0..full.len() {
        let Ok(font) = Font::parse(full[..len].to_vec()) else {
            continue;
        };
        for gid in 0..font.num_glyphs() {
            let outline = font.outline(gid);
            if font.glyph_name(gid).as_deref() == Some("A")
                && let Ok(outline) = outline
            {
                assert_eq!(outline, a_outline, "prefix of {len} bytes");
            }
        }
    }
}

#[test]
fn malformed_font_programs_are_rejected() {
    let cases: [(&str, Vec<u8>); 7] = [
        ("empty", Vec::new()),
        ("text", b"hello world".to_vec()),
        (
            "sfnt directory cut short",
            vec![0, 1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0],
        ),
        (
            "OTTO without tables",
            vec![b'O', b'T', b'T', b'O', 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            "collection without faces",
            b"ttcf\x00\x01\x00\x00\x00\x00\x00\x00".to_vec(),
        ),
        (
            "collection face past end",
            b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\xFF\xFF\xFF\x00".to_vec(),
        ),
        (
            "pfb segment longer than data",
            vec![0x80, 1, 0xFF, 0xFF, 0xFF, 0x7F, b'%', b'!'],
        ),
    ];
    for (label, data) in cases {
        assert!(Font::parse(data).is_err(), "{label} parsed");
    }
}

// ---- CMaps and ToUnicode ----------------------------------------------------------------

#[test]
fn to_unicode_handles_array_ranges_surrogates_and_ligatures() {
    let map = ToUnicodeMap::parse(
        b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
1 begincodespacerange <0000> <FFFF> endcodespacerange\n\
2 beginbfchar\n<0003> <0020>\n<0010> <D83DDE00>\nendbfchar\n\
2 beginbfrange\n<0041> <0043> [<0061> <0066006C> <0063>]\n<0100> <0102> <0041>\nendbfrange\n\
endcmap CMapName currentdict /CMap defineresource pop end end",
    )
    .expect("parses");
    let cases: [(u32, Option<&str>); 8] = [
        (0x03, Some(" ")),
        (0x10, Some("\u{1F600}")),
        (0x41, Some("a")),
        (0x42, Some("fl")),
        (0x43, Some("c")),
        (0x100, Some("A")),
        (0x102, Some("C")),
        (0x103, None),
    ];
    for (code, want) in cases {
        assert_eq!(map.lookup(code).as_deref(), want, "code {code:#x}");
    }
}

#[test]
fn written_to_unicode_cmap_reads_back() {
    let mut entries: Vec<(u16, String)> = (1..=250u16)
        .map(|c| {
            (
                c,
                char::from_u32(0x4E00 + u32::from(c))
                    .map(String::from)
                    .unwrap_or_default(),
            )
        })
        .collect();
    entries.push((300, "ffi".to_owned()));
    entries.push((301, "\u{1D400}".to_owned()));
    let borrowed: Vec<(u16, &str)> = entries.iter().map(|(c, t)| (*c, t.as_str())).collect();
    let map = ToUnicodeMap::parse(&write_to_unicode_cmap(&borrowed)).expect("parses");
    for (code, text) in &entries {
        assert_eq!(
            map.lookup(u32::from(*code)).as_deref(),
            Some(text.as_str()),
            "code {code}"
        );
    }
    assert_eq!(map.lookup(0), None);
}

#[test]
fn identity_h_splits_bytes_into_two_byte_cids() {
    let cmap = CMap::predefined("Identity-H").expect("Identity-H");
    assert_eq!(
        cmap.decode(&[0x00, 0x41, 0x30, 0x42]),
        vec![
            (CharCode { code: 0x41, len: 2 }, 0x41),
            (
                CharCode {
                    code: 0x3042,
                    len: 2
                },
                0x3042
            )
        ]
    );
}

#[test]
fn unijis_ucs2_h_maps_known_codes() {
    let cmap = CMap::predefined("UniJIS-UCS2-H").expect("UniJIS-UCS2-H");
    for (code, cid) in [
        (0x0020, 1),
        (0x005C, 97),
        (0x00A5, 61),
        (0x00A7, 720),
        (0x0100, 9366),
        (0x0131, 146),
    ] {
        assert_eq!(cmap.cid(CharCode { code, len: 2 }), cid, "code {code:#06x}");
    }
    assert_eq!(cmap.collection(), Some(CidCollection::Japan1));
}

#[test]
fn japan1_cids_map_back_to_their_unicode() {
    let cmap = CMap::predefined("UniJIS-UCS2-H").expect("UniJIS-UCS2-H");
    for ch in ['A', 'あ', 'ア', '漢', '。'] {
        let cid = cmap.cid(CharCode {
            code: u32::from(ch),
            len: 2,
        });
        assert_ne!(cid, 0, "{ch}");
        assert_eq!(
            CidCollection::Japan1.cid_to_unicode(cid, false),
            Some(ch),
            "cid {cid}"
        );
    }
}

#[test]
fn embedded_cmap_splits_mixed_length_codes() {
    let cmap = CMap::parse(
        b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n\
/CMapName /Test-Mixed def\n\
2 begincodespacerange\n<00> <80>\n<8140> <9FFC>\nendcodespacerange\n\
1 begincidrange\n<20> <7E> 1\nendcidrange\n\
1 begincidchar\n<8140> 633\nendcidchar\nendcmap",
    )
    .expect("parses");
    assert_eq!(
        cmap.decode(&[0x41, 0x81, 0x40, 0x42]),
        vec![
            (CharCode { code: 0x41, len: 1 }, 34),
            (
                CharCode {
                    code: 0x8140,
                    len: 2
                },
                633
            ),
            (CharCode { code: 0x42, len: 1 }, 35),
        ]
    );
}

#[test]
fn usecmap_layers_embedded_mappings_over_a_predefined_cmap() {
    let cmap = CMap::parse(
        b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n/CMapName /Test-Over def\n\
/UniJIS-UCS2-H usecmap\n1 begincidchar\n<0041> 5000\nendcidchar\nendcmap",
    )
    .expect("parses");
    assert_eq!(cmap.cid(CharCode { code: 0x41, len: 2 }), 5000);
    assert_eq!(cmap.cid(CharCode { code: 0x20, len: 2 }), 1);
    assert_eq!(
        cmap.decode(&[0x00, 0x20]),
        vec![(CharCode { code: 0x20, len: 2 }, 1)]
    );
}

// ---- Encodings and standard-14 metrics -----------------------------------------------------

#[test]
fn differences_resolve_through_agl_and_uni_names() {
    let mut encoding = Encoding::new(Some(BaseEncoding::WinAnsi));
    encoding.apply_differences([(0x41u8, &["uni0391", "u1F600", "f_i"][..])]);
    assert_eq!(encoding.to_unicode(0x41).as_deref(), Some("\u{391}"));
    assert_eq!(encoding.to_unicode(0x42).as_deref(), Some("\u{1F600}"));
    assert_eq!(encoding.to_unicode(0x43).as_deref(), Some("fi"));
    assert_eq!(encoding.to_unicode(0x80).as_deref(), Some("€"));
    assert_eq!(glyph_name_to_unicode("a.sc").as_deref(), Some("a"));
}

#[test]
fn base_encodings_round_trip_unicode() {
    let cases: [(BaseEncoding, u8, char); 4] = [
        (BaseEncoding::WinAnsi, 0x80, '€'),
        (BaseEncoding::MacRoman, 0xA5, '•'),
        (BaseEncoding::Symbol, 0x61, 'α'),
        (BaseEncoding::ZapfDingbats, 0x21, '✁'),
    ];
    for (encoding, code, ch) in cases {
        assert_eq!(
            encoding.to_unicode(code),
            Some(ch),
            "{encoding:?} {code:#x}"
        );
        assert_eq!(encoding.from_unicode(ch), Some(code), "{encoding:?} {ch}");
    }
}

#[test]
fn standard14_text_width_matches_pymupdf_helv() {
    for (text, units) in [("Hello World", 5167.0f32), ("Page 1 of 3", 5115.0)] {
        let width = Standard14::Helvetica.text_width(text, 11.0);
        assert!((width - units * 0.011).abs() < 1e-3, "{text}: {width}");
    }
    assert_eq!(Standard14::Courier.code_width(b'A'), 600);
    assert_eq!(Standard14::Symbol.code_width(0x61), 631);
    assert_eq!(
        Standard14::from_base_font("ABCDEF+Helvetica-Bold"),
        Some(Standard14::HelveticaBold)
    );
}

// ---- TrueType subsetting and system fonts ----------------------------------------------------

#[test]
fn truetype_subset_keeps_composite_components_and_reparses() {
    let data = std::fs::read(HELVETICA_TTC)
        .expect("font contracts require the macOS Helvetica collection");
    let font = Font::parse_face(data, 0).expect("Helvetica face 0");
    let aring = font.glyph_for_char('Å').expect("Å");
    let b = font.glyph_for_char('b').expect("b");
    let subset = subset_truetype(&font, &[aring, b]).expect("subset");
    // .notdef, Å, b, and Å's components.
    assert!(subset.glyph_map.len() > 3, "{:?}", subset.glyph_map);

    let words: u32 = subset
        .data
        .chunks(4)
        .map(|c| {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_be_bytes(w)
        })
        .fold(0u32, u32::wrapping_add);
    assert_eq!(words, 0xB1B0_AFBA, "whole-font checksum");

    let reparsed = Font::parse(subset.data.clone()).expect("subset parses");
    assert_eq!(usize::from(reparsed.num_glyphs()), subset.glyph_map.len());
    for (old, ch) in [(aring, 'Å'), (b, 'b')] {
        let new = subset.new_gid(old).expect("mapped");
        assert_eq!(reparsed.glyph_for_char(ch), Some(new), "{ch}");
        assert_eq!(
            reparsed.outline(new).expect("outline"),
            font.outline(old).expect("outline"),
            "{ch}"
        );
        assert_eq!(reparsed.advance(new), font.advance(old), "{ch}");
        let expected =
            font.advance(old).expect("advance") * 1000.0 / f32::from(font.units_per_em());
        assert!(
            (subset.pdf_widths()[usize::from(new)] - expected).abs() < 1e-3,
            "{ch}"
        );
    }
}

#[test]
fn system_locator_finds_exact_standard_faces() {
    let request = FontRequest {
        base_font: "ABCDEF+Helvetica-Bold",
        flags: 0,
        weight: None,
        script: Script::Latin,
    };
    let found = FontLocator::system().find(&request).expect("substitute");
    assert_eq!(found.quality, MatchQuality::Exact);
    let font = found.load().expect("loads");
    assert_eq!(font.postscript_name().as_deref(), Some("Helvetica-Bold"));
}

#[test]
fn system_locator_covers_japanese_requests_with_kana() {
    let request = FontRequest {
        base_font: "MS-Mincho",
        flags: 0,
        weight: None,
        script: Script::Japanese,
    };
    let found = FontLocator::system()
        .find(&request)
        .expect("font contracts require a system face covering Japanese");
    let font = found.load().expect("loads");
    assert!(
        font.glyph_for_char('あ').is_some(),
        "{}",
        found.path.display()
    );
}

// ---- Type 1 subroutines ------------------------------------------------------------------------

/// A Type 1 program whose `A` runs `glyph` and whose Subrs array of `count` entries holds
/// `subrs` (number, encrypted charstring).
fn type1_with_subrs(count: usize, subrs: &[(usize, Vec<u8>)], glyph: &[u8]) -> Font {
    use Cs::{N, Op};
    let mut private = vec![0u8; 4];
    private.extend_from_slice(
        b"dup /Private 8 dict dup begin\n/RD {string currentfile exch readstring pop} executeonly def\n\
/ND {noaccess def} executeonly def\n/NP {noaccess put} executeonly def\n/lenIV 4 def\n",
    );
    private.extend_from_slice(format!("/Subrs {count} array\n").as_bytes());
    for (number, cs) in subrs {
        private.extend_from_slice(format!("dup {number} {} RD ", cs.len()).as_bytes());
        private.extend_from_slice(cs);
        private.extend_from_slice(b" NP\n");
    }
    private.extend_from_slice(b"ND\n2 index /CharStrings 2 dict dup begin\n");
    let notdef = charstring(&[N(0), N(250), Op(13), Op(14)]);
    for (name, cs) in [(".notdef", notdef.as_slice()), ("A", glyph)] {
        private.extend_from_slice(format!("/{name} {} RD ", cs.len()).as_bytes());
        private.extend_from_slice(cs);
        private.extend_from_slice(b" ND\n");
    }
    private.extend_from_slice(b"end\nend\nreadonly put\nnoaccess put\ndup /FontName get exch definefont pop\nmark currentfile closefile\n");
    let program = [
        T1_CLEAR.as_bytes().to_vec(),
        encrypt(&private, 55665),
        t1_trailer(),
    ]
    .concat();
    Font::parse(program).expect("Type 1")
}

/// A subroutine drawing the square from (100, 200) to (150, 300), then returning.
fn type1_square() -> Vec<u8> {
    use Cs::{N, Op};
    charstring(&[
        N(100),
        N(200),
        Op(21),
        N(50),
        N(0),
        Op(5),
        N(0),
        N(100),
        Op(5),
        Op(9),
        Op(11),
    ])
}

/// Subroutines 0 to 3, which flex and hint replacement reserve, as plain returns.
fn reserved_subrs() -> Vec<(usize, Vec<u8>)> {
    (0..4)
        .map(|number| (number, charstring(&[Cs::Op(11)])))
        .collect()
}

fn bounds_of_a(font: &Font) -> Option<Rect> {
    font.glyph_bounds(font.glyph_by_name("A").expect("A"))
        .expect("A draws")
}

#[test]
fn type1_subroutines_twenty_deep_draw_their_glyph() {
    // Twenty subroutines, each calling the next: deeper than the 16 levels a Type 1
    // charstring ran.
    use Cs::{N, Op};
    let mut subrs = reserved_subrs();
    for level in 0..20 {
        let number = 4 + level;
        let body = if level == 19 {
            type1_square()
        } else {
            charstring(&[N(i32::try_from(number + 1).expect("small")), Op(10), Op(11)])
        };
        subrs.push((number, body));
    }
    let glyph = charstring(&[N(0), N(500), Op(13), N(4), Op(10), Op(14)]);
    let font = type1_with_subrs(24, &subrs, &glyph);
    assert_eq!(bounds_of_a(&font), Some(rect(100.0, 200.0, 150.0, 300.0)));
}

#[test]
fn a_type1_subroutine_numbered_seventy_thousand_draws_its_glyph() {
    // A Subrs array of 70,001 entries whose last draws the glyph: past the 65,536
    // subroutines a program kept.
    use Cs::{N, Op};
    let mut subrs = reserved_subrs();
    subrs.push((70_000, type1_square()));
    let glyph = charstring(&[N(0), N(500), Op(13), N(70_000), Op(10), Op(14)]);
    let font = type1_with_subrs(70_001, &subrs, &glyph);
    assert_eq!(bounds_of_a(&font), Some(rect(100.0, 200.0, 150.0, 300.0)));
}

#[test]
fn a_type1_glyph_calling_a_subroutine_four_hundred_thousand_times_draws() {
    // 400,000 calls of a subroutine that only returns run 1.2 million charstring bytes: past
    // the 1,000,000 a Type 1 glyph was allowed.
    use Cs::{N, Op};
    let mut subrs = reserved_subrs();
    subrs.push((4, charstring(&[Op(11)])));
    subrs.push((5, type1_square()));
    let mut items = vec![N(0), N(500), Op(13)];
    for _ in 0..400_000 {
        items.push(N(4));
        items.push(Op(10));
    }
    items.extend([N(5), Op(10), Op(14)]);
    let font = type1_with_subrs(6, &subrs, &charstring(&items));
    assert_eq!(bounds_of_a(&font), Some(rect(100.0, 200.0, 150.0, 300.0)));
}

// ---- Font directories --------------------------------------------------------------------------

/// A font file, placed `at` bytes into its file, holding only a `name` table that gives
/// `postscript` as both family and PostScript name.
fn named_sfnt(postscript: &str, at: u32) -> Vec<u8> {
    let text: Vec<u8> = postscript
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let length = u16::try_from(text.len()).expect("short name");
    let mut name = vec![0, 0, 0, 2, 0, 30];
    for id in [1u16, 6] {
        name.extend_from_slice(&[0, 3, 0, 1, 0x04, 0x09]);
        name.extend_from_slice(&id.to_be_bytes());
        name.extend_from_slice(&length.to_be_bytes());
        name.extend_from_slice(&[0, 0]);
    }
    name.extend_from_slice(&text);
    let mut font = vec![0, 1, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0];
    font.extend_from_slice(b"name");
    font.extend_from_slice(&[0; 4]);
    font.extend_from_slice(&(at + 28).to_be_bytes());
    font.extend_from_slice(&u32::try_from(name.len()).expect("size").to_be_bytes());
    font.extend_from_slice(&name);
    font
}

fn finds(locator: &FontLocator, postscript: &str) -> bool {
    locator
        .find(&FontRequest {
            base_font: postscript,
            flags: 0,
            weight: None,
            script: Script::Latin,
        })
        .is_some_and(|found| found.quality == MatchQuality::Exact)
}

#[test]
fn a_font_ten_directories_down_is_indexed() {
    // Ten nested directories: past the 8 levels the font directories were read to.
    let root = tempfile::tempdir().expect("directory");
    let mut directory = root.path().to_path_buf();
    for level in 0..10 {
        directory.push(format!("d{level}"));
    }
    std::fs::create_dir_all(&directory).expect("directories");
    std::fs::write(
        directory.join("deep.ttf"),
        named_sfnt("DeepFace-Regular", 0),
    )
    .expect("font");
    assert!(finds(
        &FontLocator::scan(&[root.path()]),
        "DeepFace-Regular"
    ));
}

#[test]
fn a_font_under_a_directory_of_a_hundred_thousand_files_is_indexed() {
    // 100,001 other files beside its directory: past the 100,000 entries the font
    // directories were read to.
    let root = tempfile::tempdir().expect("directory");
    for file in 0..100_001 {
        std::fs::File::create(root.path().join(format!("f{file}"))).expect("file");
    }
    let fonts = root.path().join("fonts");
    std::fs::create_dir(&fonts).expect("directory");
    std::fs::write(
        fonts.join("beside.ttf"),
        named_sfnt("BesideFace-Regular", 0),
    )
    .expect("font");
    assert!(finds(
        &FontLocator::scan(&[root.path()]),
        "BesideFace-Regular"
    ));
}

#[test]
fn a_collection_of_three_hundred_faces_is_indexed_whole() {
    // A collection of 300 faces: past the 256 read from one file.
    let faces = 300u32;
    let at = 12 + 4 * faces;
    let mut collection = b"ttcf".to_vec();
    collection.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    collection.extend_from_slice(&faces.to_be_bytes());
    for _ in 0..faces {
        collection.extend_from_slice(&at.to_be_bytes());
    }
    collection.extend_from_slice(&named_sfnt("ManyFaces-Regular", at));
    let root = tempfile::tempdir().expect("directory");
    std::fs::write(root.path().join("many.ttc"), collection).expect("collection");
    assert_eq!(FontLocator::scan(&[root.path()]).face_count(), 300);
}

#[test]
fn type1_subroutines_that_call_each_other_twice_over_run_once_a_state() {
    // 2^40 calls of subroutines that draw nothing: each runs once from the one state it is
    // called in, and the glyph draws its square. They used to run every call.
    let font = t1_subroutine_tree(&[], vec![Cs::Op(11)], &[]);
    let gid = font.glyph_by_name("A").expect("A");
    assert_eq!(font.glyph_bounds(gid), Ok(Some(T1_SQUARE)));
}

#[test]
fn a_type1_glyph_that_would_draw_more_than_memory_holds_fails_before_drawing() {
    // A line at each leaf of the same tree: 2^39 lines, known before any is drawn.
    let font = t1_subroutine_tree(&[], vec![Cs::N(1), Cs::N(0), Cs::Op(5), Cs::Op(11)], &[]);
    let gid = font.glyph_by_name("A").expect("A");
    let error = font
        .glyph_bounds(gid)
        .expect_err("more than the memory available");
    assert!(error.to_string().contains("memory"), "{error}");
}

#[test]
fn type1_subroutines_that_keep_computing_without_drawing_fail_naming_the_glyph() {
    // Each call halves a number first, so calls start from new states until it reaches zero:
    // past ten operations per byte of code without drawing, the glyph fails.
    let font = t1_subroutine_tree(&[Cs::N(1000)], vec![Cs::Op(11)], &[Cs::N(2), Cs::Esc(12)]);
    let gid = font.glyph_by_name("A").expect("A");
    match font.glyph_bounds(gid) {
        Err(pdf_font::FontError::Unproductive {
            glyph,
            operations,
            limit,
        }) => {
            assert_eq!(glyph, u32::from(gid));
            assert!(operations > limit, "{operations} > {limit}");
        }
        other => panic!("{other:?}"),
    }
}
