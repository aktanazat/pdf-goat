//! TrueType subsetting for embedding as a CIDFontType2 with Identity-H encoding.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::data::mac_glyphs::MAC_GLYPH_NAMES;
use crate::encoding::BaseEncoding;
use crate::error::{FontError, Result};
use crate::font::{Font, FontKind};
use crate::glyf::{GlyfTables, composite_refs};
use crate::reader::{read_i16, read_u16, read_u32};
use crate::sfnt;
use crate::subset_cff::{cff_closure, renumber_cff, subset_cff};
use crate::subset_type1::{forget_type1_encoding, renumber_type1, subset_type1, type1_closure};

/// Tables copied unchanged when present.
const COPIED: [&[u8; 4]; 5] = [b"OS/2", b"cvt ", b"fpgm", b"prep", b"gasp"];
/// Name ids kept in the subset's `name` table.
const NAME_IDS: [u16; 5] = [1, 2, 3, 4, 6];

/// A subset TrueType font. Glyphs are renumbered densely in old-id order and old glyph 0
/// (`.notdef`) stays glyph 0, so with Identity-H and `/CIDToGIDMap /Identity` the CIDs are the
/// new glyph ids.
#[derive(Debug, Clone, PartialEq)]
pub struct TrueTypeSubset {
    /// The subset font program, for a FontFile2 stream.
    pub data: Vec<u8>,
    /// (old glyph id, new glyph id), sorted by old id. Includes composite components.
    pub glyph_map: Vec<(u16, u16)>,
    /// Advance width of each new glyph, in font units.
    pub advances: Vec<u16>,
    pub units_per_em: u16,
}

impl TrueTypeSubset {
    /// New glyph id (the CID) of an original glyph id.
    pub fn new_gid(&self, old: u16) -> Option<u16> {
        new_gid(&self.glyph_map, old)
    }

    /// Advance widths of the new glyphs in PDF glyph space (1/1000 em), CID order, for
    /// `/W [0 [w0 w1 ...]]`.
    pub fn pdf_widths(&self) -> Vec<f32> {
        let scale = 1000.0 / f32::from(self.units_per_em);
        self.advances
            .iter()
            .map(|&a| f32::from(a) * scale)
            .collect()
    }
}

fn new_gid(map: &[(u16, u16)], old: u16) -> Option<u16> {
    map.binary_search_by_key(&old, |&(o, _)| o)
        .ok()
        .map(|i| map[i].1)
}

/// Subsets a TrueType (glyf) font to `glyphs` plus `.notdef` and every composite component.
/// Rebuilds glyf, loca (long format), hmtx, cmap, a minimal name table, and a format 3 post
/// table; copies head, hhea, maxp, OS/2, and the hinting tables; fixes all checksums.
pub fn subset_truetype(font: &Font, glyphs: &[u16]) -> Result<TrueTypeSubset> {
    build_subset(font, glyphs, None).map(|(subset, _)| subset)
}

/// Retains canonical component glyphs and returns one metric-bearing GID per
/// requested glyph. Advances are in font units, in the same order as `glyphs`.
pub(crate) fn subset_truetype_with_advances(
    font: &Font,
    glyphs: &[u16],
    advances: &[u16],
) -> Result<(TrueTypeSubset, Vec<u16>)> {
    if advances.len() != glyphs.len() {
        return Err(FontError::Malformed("subset advance count"));
    }
    build_subset(font, glyphs, Some(advances))
}

fn build_subset(
    font: &Font,
    glyphs: &[u16],
    requested: Option<&[u16]>,
) -> Result<(TrueTypeSubset, Vec<u16>)> {
    let face = font.truetype_face().ok_or(FontError::Unsupported(
        "subsetting needs TrueType glyf outlines",
    ))?;
    let glyf = face.glyf.as_ref().ok_or(FontError::Missing("glyf table"))?;
    let data = font.data();
    let num_glyphs = glyf.num_glyphs;
    if num_glyphs == 0 {
        return Err(FontError::Missing("glyphs"));
    }

    let mut keep = BTreeSet::from([0u16]);
    let mut stack = vec![0u16];
    for &g in glyphs {
        if g < num_glyphs && keep.insert(g) {
            stack.push(g);
        }
    }
    while let Some(g) = stack.pop() {
        for child in composite_refs(glyf.glyph_data(data, g)?)?
            .into_iter()
            .map(|c| c.gid)
        {
            if child < num_glyphs && keep.insert(child) {
                stack.push(child);
            }
        }
    }
    let glyph_map: Vec<(u16, u16)> = keep
        .iter()
        .enumerate()
        .map(|(new, &old)| (old, new as u16))
        .collect();
    let hmtx = face
        .hmtx
        .and_then(|(o, l)| data.get(o..o + l))
        .unwrap_or(&[]);
    let num_hmetrics = face.metrics.num_hmetrics;
    let mut aliases = Vec::new();
    let mut mapped = Vec::new();
    if let Some(requested) = requested {
        mapped.reserve(glyphs.len());
        let mut alias_ids = BTreeMap::new();
        for (&old, &advance) in glyphs.iter().zip(requested) {
            let canonical =
                new_gid(&glyph_map, old).ok_or(FontError::Malformed("subset glyph id"))?;
            if sfnt::hmtx_advance(hmtx, num_hmetrics, old).unwrap_or(0) == advance {
                mapped.push(canonical);
                continue;
            }
            let gid = match alias_ids.entry((old, advance)) {
                std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let count = u16::try_from(glyph_map.len() + aliases.len() + 1)
                        .map_err(|_| FontError::LimitExceeded("subset glyph count"))?;
                    aliases.push((old, advance));
                    *entry.insert(count - 1)
                }
            };
            mapped.push(gid);
        }
    }
    let count = u16::try_from(glyph_map.len() + aliases.len())
        .map_err(|_| FontError::LimitExceeded("subset glyph count"))?;
    let mut glyf_out = Vec::new();
    let mut loca = Vec::with_capacity((usize::from(count) + 1) * 4);
    let offset =
        |len: usize| u32::try_from(len).map_err(|_| FontError::LimitExceeded("subset glyf size"));
    for &(old, _) in &glyph_map {
        loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
        let src = glyf.glyph_data(data, old)?;
        let start = glyf_out.len();
        glyf_out.extend_from_slice(src);
        for component in composite_refs(src)? {
            // Components past the glyph count become .notdef.
            let new = new_gid(&glyph_map, component.gid).unwrap_or(0);
            let pos = start + component.gid_offset;
            glyf_out[pos..pos + 2].copy_from_slice(&new.to_be_bytes());
        }
        glyf_out.resize(glyf_out.len().next_multiple_of(4), 0);
    }
    let mut has_compound_alias = false;
    for &(old, _) in &aliases {
        loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
        let src = glyf.glyph_data(data, old)?;
        if let Some(bounds) = src.get(2..10) {
            // An identity composite shares the canonical outline, but deliberately
            // omits USE_MY_METRICS so its own hmtx advance takes effect.
            glyf_out.extend_from_slice(&(-1i16).to_be_bytes());
            glyf_out.extend_from_slice(bounds);
            glyf_out.extend_from_slice(&3u16.to_be_bytes()); // word arguments, XY offsets
            let canonical =
                new_gid(&glyph_map, old).ok_or(FontError::Malformed("subset alias glyph"))?;
            glyf_out.extend_from_slice(&canonical.to_be_bytes());
            glyf_out.extend_from_slice(&[0; 4]);
            glyf_out.resize(glyf_out.len().next_multiple_of(4), 0);
            has_compound_alias = true;
        }
    }
    loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());

    let mut advances = Vec::with_capacity(usize::from(count));
    let mut hmtx_out = Vec::with_capacity(usize::from(count) * 4);
    for &(old, _) in &glyph_map {
        let advance = sfnt::hmtx_advance(hmtx, num_hmetrics, old).unwrap_or(0);
        let lsb = sfnt::hmtx_lsb(hmtx, num_hmetrics, old).unwrap_or(0);
        advances.push(advance);
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
    }
    let mut alias_min_lsb = i16::MAX;
    let mut alias_min_rsb = i32::MAX;
    let mut alias_max_extent = i32::MIN;
    for &(old, advance) in &aliases {
        let src = glyf.glyph_data(data, old)?;
        let old_lsb = sfnt::hmtx_lsb(hmtx, num_hmetrics, old).unwrap_or(0);
        let lsb = match (
            read_i16(src, 2),
            glyf.phantom_origin(data, hmtx, num_hmetrics, old),
        ) {
            (Some(x_min), Some(origin)) => i16::try_from(i32::from(x_min) - origin)
                .map_err(|_| FontError::LimitExceeded("subset alias bearing"))?,
            _ => old_lsb,
        };
        if let (Some(x_min), Some(x_max)) = (read_i16(src, 2), read_i16(src, 6)) {
            let extent = i32::from(lsb) + i32::from(x_max) - i32::from(x_min);
            alias_min_lsb = alias_min_lsb.min(lsb);
            alias_min_rsb = alias_min_rsb.min(i32::from(advance) - extent);
            alias_max_extent = alias_max_extent.max(extent);
        }
        advances.push(advance);
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
    }

    let table = |tag: &[u8; 4]| face.sfnt.table(data, tag);
    let mut head = table(b"head")
        .ok_or(FontError::Missing("head table"))?
        .to_vec();
    if head.len() < 54 {
        return Err(FontError::Truncated("head table"));
    }
    head[8..12].fill(0);
    head[50..52].copy_from_slice(&1u16.to_be_bytes());
    let mut hhea = table(b"hhea")
        .ok_or(FontError::Missing("hhea table"))?
        .to_vec();
    if hhea.len() < 36 {
        return Err(FontError::Truncated("hhea table"));
    }
    hhea[10..12].copy_from_slice(&advances.iter().copied().max().unwrap_or(0).to_be_bytes());
    hhea[34..36].copy_from_slice(&count.to_be_bytes());
    if has_compound_alias {
        for (at, value, minimum) in [
            (12, i32::from(alias_min_lsb), true),
            (14, alias_min_rsb, true),
            (16, alias_max_extent, false),
        ] {
            let old = i32::from(read_i16(&hhea, at).ok_or(FontError::Truncated("hhea bounds"))?);
            let value = if minimum {
                old.min(value)
            } else {
                old.max(value)
            };
            let value = i16::try_from(value)
                .map_err(|_| FontError::LimitExceeded("subset alias extent"))?;
            hhea[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
    }
    let mut maxp = table(b"maxp")
        .ok_or(FontError::Missing("maxp table"))?
        .to_vec();
    if maxp.len() < 6 {
        return Err(FontError::Truncated("maxp table"));
    }
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    if has_compound_alias {
        for (simple, compound) in [(6, 10), (8, 12)] {
            let simple =
                read_u16(&maxp, simple).ok_or(FontError::Truncated("maxp outline limits"))?;
            let old =
                read_u16(&maxp, compound).ok_or(FontError::Truncated("maxp composite limits"))?;
            maxp[compound..compound + 2].copy_from_slice(&old.max(simple).to_be_bytes());
        }
        let elements = read_u16(&maxp, 28)
            .ok_or(FontError::Truncated("maxp component count"))?
            .max(1);
        maxp[28..30].copy_from_slice(&elements.to_be_bytes());
        let depth = read_u16(&maxp, 30)
            .ok_or(FontError::Truncated("maxp component depth"))?
            .checked_add(1)
            .ok_or(FontError::LimitExceeded("subset component depth"))?;
        maxp[30..32].copy_from_slice(&depth.to_be_bytes());
    }

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    if let Some(src) = table(b"post").and_then(|p| p.get(4..16)) {
        post[4..16].copy_from_slice(src);
    }
    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"cmap", build_cmap(font, &glyph_map)),
        (*b"glyf", glyf_out),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx_out),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", build_name(table(b"name"))),
        (*b"post", post),
    ];
    for tag in COPIED {
        if let Some(t) = table(tag) {
            tables.push((*tag, t.to_vec()));
        }
    }
    Ok((
        TrueTypeSubset {
            data: assemble(tables, 0x0001_0000),
            glyph_map,
            advances,
            units_per_em: face.metrics.units_per_em,
        },
        mapped,
    ))
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |acc, c| {
        let mut word = [0u8; 4];
        word[..c.len()].copy_from_slice(c);
        acc.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Writes the table directory with the sfnt `version` and the tables (sorted by tag, 4-byte
/// aligned) and sets head.checkSumAdjustment.
fn assemble(mut tables: Vec<([u8; 4], Vec<u8>)>, version: u32) -> Vec<u8> {
    tables.sort_by_key(|(tag, _)| *tag);
    let num = tables.len() as u16;
    let entry_selector = 15 - num.max(1).leading_zeros() as u16;
    let search_range = (1u16 << entry_selector) * 16;
    let mut out = Vec::new();
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&num.to_be_bytes());
    out.extend_from_slice(&search_range.to_be_bytes());
    out.extend_from_slice(&entry_selector.to_be_bytes());
    out.extend_from_slice(&(num * 16 - search_range).to_be_bytes());
    let mut offset = 12 + tables.len() * 16;
    let mut head_offset = None;
    for (tag, body) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&checksum(body).to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        if tag == b"head" {
            head_offset = Some(offset);
        }
        offset += body.len().next_multiple_of(4);
    }
    for (_, body) in &tables {
        out.extend_from_slice(body);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if let Some(h) = head_offset {
        let adjust = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[h + 8..h + 12].copy_from_slice(&adjust.to_be_bytes());
    }
    out
}

/// A (3,1) format 4 subtable for the BMP, plus (3,10) format 12 when needed; a (3,0) format 4
/// subtable for symbol fonts without a Unicode cmap.
fn build_cmap(font: &Font, glyph_map: &[(u16, u16)]) -> Vec<u8> {
    let remap = |pairs: Vec<(u32, u16)>| -> Vec<(u32, u16)> {
        let mut out: Vec<(u32, u16)> = pairs
            .into_iter()
            .filter_map(|(c, g)| new_gid(glyph_map, g).filter(|&n| n != 0).map(|n| (c, n)))
            .collect();
        out.sort_unstable();
        out.dedup_by_key(|(c, _)| *c);
        out
    };
    let unicode = remap(
        font.unicode_mappings()
            .into_iter()
            .map(|(c, g)| (u32::from(c), g))
            .collect(),
    );
    let mut subtables: Vec<(u16, u16, Vec<u8>)> = Vec::new();
    if unicode.is_empty() {
        let symbol = remap(font.cmap_mappings(3, 0));
        if let Some(t) = format4(&symbol) {
            subtables.push((3, 0, t));
        }
    } else {
        let bmp: Vec<(u32, u16)> = unicode
            .iter()
            .copied()
            .filter(|&(c, _)| c < 0xFFFF)
            .collect();
        let f4 = format4(&bmp);
        let needs_12 = f4.is_none() || unicode.iter().any(|&(c, _)| c > 0xFFFF);
        if let Some(t) = f4 {
            subtables.push((3, 1, t));
        }
        if needs_12 {
            subtables.push((3, 10, format12(&unicode)));
        }
    }
    if subtables.is_empty()
        && let Some(t) = format4(&[])
    {
        subtables.push((3, 1, t));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(subtables.len() as u16).to_be_bytes());
    let mut offset = 4 + subtables.len() * 8;
    for (platform, encoding, body) in &subtables {
        out.extend_from_slice(&platform.to_be_bytes());
        out.extend_from_slice(&encoding.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        offset += body.len();
    }
    for (_, _, body) in subtables {
        out.extend_from_slice(&body);
    }
    out
}

/// Format 4 subtable from (code, glyph) pairs sorted by code, codes below 0xFFFF. `None` when
/// the segments do not fit the 16-bit length.
fn format4(pairs: &[(u32, u16)]) -> Option<Vec<u8>> {
    // (start, end, delta); consecutive codes with consecutive glyphs share a segment.
    let mut segs: Vec<(u16, u16, u16)> = Vec::new();
    for &(code, gid) in pairs {
        let Ok(code) = u16::try_from(code) else {
            continue;
        };
        if code == 0xFFFF {
            continue;
        }
        let delta = gid.wrapping_sub(code);
        match segs.last_mut() {
            Some(last) if last.1.checked_add(1) == Some(code) && last.2 == delta => last.1 = code,
            _ => segs.push((code, code, delta)),
        }
    }
    segs.push((0xFFFF, 0xFFFF, 1));
    let seg_count = segs.len();
    let len = 16 + seg_count * 8;
    let len = u16::try_from(len).ok()?;
    let seg_x2 = (seg_count * 2) as u16;
    let entry_selector = 15 - (seg_count as u16).leading_zeros() as u16;
    let search_range = 2u16 << entry_selector;
    let mut out = Vec::with_capacity(usize::from(len));
    for v in [
        4u16,
        len,
        0,
        seg_x2,
        search_range,
        entry_selector,
        seg_x2 - search_range,
    ] {
        out.extend_from_slice(&v.to_be_bytes());
    }
    for s in &segs {
        out.extend_from_slice(&s.1.to_be_bytes());
    }
    out.extend_from_slice(&0u16.to_be_bytes());
    for s in &segs {
        out.extend_from_slice(&s.0.to_be_bytes());
    }
    for s in &segs {
        out.extend_from_slice(&s.2.to_be_bytes());
    }
    for _ in &segs {
        out.extend_from_slice(&0u16.to_be_bytes());
    }
    Some(out)
}

/// Format 12 subtable from (code, glyph) pairs sorted by code.
fn format12(pairs: &[(u32, u16)]) -> Vec<u8> {
    let mut groups: Vec<(u32, u32, u32)> = Vec::new();
    for &(code, gid) in pairs {
        let gid = u32::from(gid);
        match groups.last_mut() {
            Some(last) if last.1 + 1 == code && last.2 + (code - last.0) == gid => last.1 = code,
            _ => groups.push((code, code, gid)),
        }
    }
    let mut out = Vec::with_capacity(16 + groups.len() * 12);
    out.extend_from_slice(&12u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&((16 + groups.len() * 12) as u32).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&(groups.len() as u32).to_be_bytes());
    for (start, end, gid) in groups {
        for v in [start, end, gid] {
            out.extend_from_slice(&v.to_be_bytes());
        }
    }
    out
}

/// A format 0 name table with the family, style, unique, full, and PostScript names as
/// Windows Unicode (3,1,0x409) records.
fn build_name(original: Option<&[u8]>) -> Vec<u8> {
    let records: Vec<(u16, Vec<u8>)> = NAME_IDS
        .iter()
        .filter_map(|&id| {
            let text = sfnt::name_string(original?, id)?;
            Some((id, text.encode_utf16().flat_map(u16::to_be_bytes).collect()))
        })
        .collect();
    write_name(&records)
}

/// A format 0 name table of Windows Unicode (3,1,0x409) records, each name id with its
/// UTF-16BE text.
fn write_name(records: &[(u16, Vec<u8>)]) -> Vec<u8> {
    let count = records.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&count.to_be_bytes());
    out.extend_from_slice(&(6 + count * 12).to_be_bytes());
    let mut offset = 0usize;
    for (id, bytes) in records {
        let len = bytes.len().min(0xFFFF);
        for v in [3u16, 1, 0x409, *id, len as u16, offset as u16] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        offset += len;
    }
    for (_, bytes) in records {
        out.extend_from_slice(&bytes[..bytes.len().min(0xFFFF)]);
    }
    out
}

/// A font program whose glyphs outside a kept set are emptied for good.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forgotten {
    pub data: Vec<u8>,
    /// `Length1` to `Length3` of a Type 1 program.
    pub lengths: Option<[usize; 3]>,
}

/// The font program `data` with every glyph outside `keep` (glyph ids) emptied for good and
/// every glyph id unchanged. The others lose their outlines and metrics, and so do their cmap
/// mappings, post names, charset names or CIDs, built-in encoding codes, the subroutines only
/// they call, and the tables that describe glyphs one by one (kerning, layout, device and
/// vertical metrics). What selects a kept glyph still selects it; glyph 0 and the glyphs kept
/// glyphs are built from stay. A Type 1 program keeps its subroutines.
pub fn forget_glyphs(data: Vec<u8>, keep: &BTreeSet<u16>) -> Result<Forgotten> {
    let font = Font::parse(data)?;
    let seac_glyph = |code: u8| {
        BaseEncoding::Standard
            .glyph_name(code)
            .and_then(|name| font.glyph_by_name(name))
    };
    let (data, lengths) = match font.kind() {
        FontKind::TrueType => (empty_sfnt(&font, keep, None)?, None),
        FontKind::OpenTypeCff => {
            let cff = subset_cff(font.cff_bytes(), keep, &seac_glyph, true)?;
            (empty_sfnt(&font, keep, Some(cff))?, None)
        }
        FontKind::Cff => (subset_cff(font.data(), keep, &seac_glyph, true)?, None),
        FontKind::Type1 => {
            let kept: BTreeSet<String> = keep
                .iter()
                .filter_map(|&gid| font.glyph_name(gid))
                .collect();
            let gone: BTreeSet<String> = (1..font.num_glyphs())
                .filter(|gid| !keep.contains(gid))
                .filter_map(|gid| font.glyph_name(gid))
                .filter(|name| !kept.contains(name))
                .collect();
            let names: Vec<&str> = kept.iter().map(String::as_str).collect();
            let program = forget_type1_encoding(subset_type1(font.data(), &names)?, &gone);
            (program.data, Some(program.lengths))
        }
    };
    Ok(Forgotten { data, lengths })
}

/// An sfnt program with the glyphs outside `keep` emptied: `cff` replaces an OpenType font's
/// CFF table; a TrueType font's kept composites keep their components.
fn empty_sfnt(font: &Font, keep: &BTreeSet<u16>, cff: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let face = font
        .sfnt_face()
        .ok_or(FontError::Unsupported("not an sfnt font"))?;
    let data = font.data();
    let num_glyphs = font.num_glyphs();
    let mut kept: BTreeSet<u16> = keep
        .iter()
        .copied()
        .filter(|&gid| gid < num_glyphs)
        .collect();
    kept.insert(0);
    let table = |tag: &[u8; 4]| face.sfnt.table(data, tag);
    let mut head = table(b"head")
        .ok_or(FontError::Missing("head table"))?
        .to_vec();
    if head.len() < 54 {
        return Err(FontError::Truncated("head table"));
    }
    head[8..12].fill(0);
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    let version = match cff {
        Some(cff) => {
            tables.push((*b"CFF ", cff));
            u32::from_be_bytes(*b"OTTO")
        }
        None => {
            let glyf = face.glyf.as_ref().ok_or(FontError::Missing("glyf table"))?;
            let mut stack: Vec<u16> = kept.iter().copied().collect();
            while let Some(gid) = stack.pop() {
                for child in composite_refs(glyf.glyph_data(data, gid)?)?
                    .into_iter()
                    .map(|component| component.gid)
                {
                    if child < num_glyphs && kept.insert(child) {
                        stack.push(child);
                    }
                }
            }
            let offset =
                |len: usize| u32::try_from(len).map_err(|_| FontError::LimitExceeded("glyf size"));
            let mut glyf_out = Vec::new();
            let mut loca = Vec::with_capacity((usize::from(num_glyphs) + 1) * 4);
            for gid in 0..num_glyphs {
                loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
                if kept.contains(&gid) {
                    glyf_out.extend_from_slice(glyf.glyph_data(data, gid)?);
                    glyf_out.resize(glyf_out.len().next_multiple_of(4), 0);
                }
            }
            loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
            tables.push((*b"glyf", glyf_out));
            tables.push((*b"loca", loca));
            head[50..52].copy_from_slice(&1u16.to_be_bytes());
            0x0001_0000
        }
    };
    tables.push((*b"head", head));
    let hmtx = face
        .hmtx
        .and_then(|(at, len)| data.get(at..at + len))
        .unwrap_or(&[]);
    let num_hmetrics = face.metrics.num_hmetrics;
    let mut hmtx_out = Vec::with_capacity(usize::from(num_glyphs) * 4);
    let mut widest = 0u16;
    for gid in 0..num_glyphs {
        let (advance, lsb) = if kept.contains(&gid) {
            (
                sfnt::hmtx_advance(hmtx, num_hmetrics, gid).unwrap_or(0),
                sfnt::hmtx_lsb(hmtx, num_hmetrics, gid).unwrap_or(0),
            )
        } else {
            (0, 0)
        };
        widest = widest.max(advance);
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
    }
    tables.push((*b"hmtx", hmtx_out));
    let mut hhea = table(b"hhea")
        .ok_or(FontError::Missing("hhea table"))?
        .to_vec();
    if hhea.len() < 36 {
        return Err(FontError::Truncated("hhea table"));
    }
    hhea[10..12].copy_from_slice(&widest.to_be_bytes());
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());
    tables.push((*b"hhea", hhea));
    tables.push((
        *b"maxp",
        table(b"maxp")
            .ok_or(FontError::Missing("maxp table"))?
            .to_vec(),
    ));
    let (cmap, unicode) = forget_cmap(font, &kept);
    tables.push((*b"cmap", cmap));
    if let Some(post) = table(b"post") {
        let post = forget_post(post, num_glyphs, &kept).unwrap_or_else(|| post.to_vec());
        tables.push((*b"post", post));
    }
    if let Some(os2) = table(b"OS/2") {
        let mut os2 = os2.to_vec();
        // usFirstCharIndex and usLastCharIndex: the code points still mapped.
        if let Some((first, last)) = unicode
            && os2.len() >= 68
        {
            os2[64..66].copy_from_slice(&first.to_be_bytes());
            os2[66..68].copy_from_slice(&last.to_be_bytes());
        }
        tables.push((*b"OS/2", os2));
    }
    for tag in [b"name", b"cvt ", b"fpgm", b"prep", b"gasp"] {
        if let Some(body) = table(tag) {
            tables.push((*tag, body.to_vec()));
        }
    }
    Ok(assemble(tables, version))
}

/// The cmap without its mappings to glyphs outside `kept`, each subtable kept by platform and
/// encoding (variation sequences go), and the lowest and highest code point below U+FFFF its
/// Unicode subtables still map.
fn forget_cmap(font: &Font, kept: &BTreeSet<u16>) -> (Vec<u8>, Option<(u16, u16)>) {
    let mut seen = BTreeSet::new();
    let mut subtables: Vec<(u16, u16, Vec<u8>)> = Vec::new();
    let mut unicode: Option<(u16, u16)> = None;
    for (platform, encoding, format) in font.cmap_subtables() {
        if format == 14 || !seen.insert((platform, encoding)) {
            continue;
        }
        let mut pairs: Vec<(u32, u16)> = font
            .cmap_mappings(platform, encoding)
            .into_iter()
            .filter(|(_, gid)| kept.contains(gid))
            .collect();
        pairs.sort_unstable();
        pairs.dedup_by_key(|(code, _)| *code);
        if platform == 0 || platform == 3 && matches!(encoding, 0 | 1 | 10) {
            for code in pairs
                .iter()
                .filter_map(|&(code, _)| u16::try_from(code).ok())
                .filter(|&code| code < 0xFFFF)
            {
                unicode =
                    Some(unicode.map_or((code, code), |(lo, hi)| (lo.min(code), hi.max(code))));
            }
        }
        let body = if pairs.iter().all(|&(code, _)| code < 0xFFFF) {
            format4(&pairs).unwrap_or_else(|| format12(&pairs))
        } else {
            format12(&pairs)
        };
        subtables.push((platform, encoding, body));
    }
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&(subtables.len() as u16).to_be_bytes());
    let mut offset = 4 + subtables.len() * 8;
    for (platform, encoding, body) in &subtables {
        out.extend_from_slice(&platform.to_be_bytes());
        out.extend_from_slice(&encoding.to_be_bytes());
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        offset += body.len();
    }
    for (_, _, body) in subtables {
        out.extend_from_slice(&body);
    }
    (out, unicode)
}

/// A format 2 post table that names only the glyphs in `kept`; `None` for the other formats,
/// which carry no names of their own.
fn forget_post(post: &[u8], num_glyphs: u16, kept: &BTreeSet<u16>) -> Option<Vec<u8>> {
    if read_u32(post, 0)? != 0x0002_0000 || post.len() < 32 {
        return None;
    }
    let names = sfnt::post_glyph_names(post, num_glyphs)?;
    let mut out = post[..32].to_vec();
    out.extend_from_slice(&num_glyphs.to_be_bytes());
    let mut custom: Vec<&str> = Vec::new();
    for gid in 0..num_glyphs {
        let name = names
            .get(usize::from(gid))
            .and_then(Option::as_deref)
            .filter(|_| kept.contains(&gid));
        let index = match name {
            None => 0,
            Some(name) => match MAC_GLYPH_NAMES.iter().position(|mac| *mac == name) {
                Some(index) => index,
                None => {
                    custom.push(name);
                    MAC_GLYPH_NAMES.len() + custom.len() - 1
                }
            },
        };
        out.extend_from_slice(&u16::try_from(index).ok()?.to_be_bytes());
    }
    for name in custom {
        let bytes = &name.as_bytes()[..name.len().min(255)];
        out.push(bytes.len() as u8);
        out.extend_from_slice(bytes);
    }
    Some(out)
}

/// A font program rebuilt around some of its glyphs and numbered anew.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renumbered {
    pub data: Vec<u8>,
    /// `Length1` to `Length3` of a Type 1 program.
    pub lengths: Option<[usize; 3]>,
    /// The old glyph id of each new glyph: glyph 0, the glyphs asked for in their order, then
    /// the glyphs those are built from.
    pub glyphs: Vec<u16>,
}

/// How the glyphs of a renumbered program are selected and what it is called.
#[derive(Debug, Clone, Copy)]
pub struct Selection<'a> {
    /// A simple TrueType font's codes, each with the old glyph id it shows. They become the
    /// program's only cmaps, (3,0) at 0xF000 plus the code and (1,0), which select glyphs
    /// the way a symbolic font is read.
    pub codes: &'a [(u8, u16)],
    /// A CID-keyed CFF program's CID for each glyph of `order`.
    pub cids: Option<&'a [u16]>,
    /// The PostScript name the program takes.
    pub name: &'a str,
}

/// The font program `data` rebuilt with glyph 0 and the glyphs of `order` (old ids) as glyphs
/// 0, 1, 2, … in that order, then the glyphs they are built from (composite components,
/// accent compositions), and nothing else of the old program: no other glyph's outline,
/// metrics, name, code or subroutine, and no trace of the old numbering. Measures over all
/// glyphs (bounding boxes, maxima, averages) are taken over the new ones; tables that describe
/// glyphs one by one and are not rebuilt (kerning, layout, vertical metrics) go.
///
/// The ids in `order` are distinct, except in a CID-keyed CFF program, where each is one CID
/// of [`Selection::cids`] and a repeated glyph is drawn twice.
pub fn renumber_glyphs(
    data: Vec<u8>,
    order: &[u16],
    selection: &Selection<'_>,
) -> Result<Renumbered> {
    let font = Font::parse(data)?;
    let seac_glyph = |code: u8| {
        BaseEncoding::Standard
            .glyph_name(code)
            .and_then(|name| font.glyph_by_name(name))
    };
    let (data, lengths, glyphs) = match font.kind() {
        FontKind::TrueType => {
            let (data, glyphs) = renumber_glyf(&font, order, selection)?;
            (data, None, glyphs)
        }
        FontKind::OpenTypeCff => {
            let (cff, glyphs) = renumber_cff(
                font.cff_bytes(),
                order,
                selection.cids,
                &seac_glyph,
                selection.name,
            )?;
            (
                renumber_sfnt(&font, &glyphs, selection, Some(cff))?,
                None,
                glyphs,
            )
        }
        FontKind::Cff => {
            let (cff, glyphs) = renumber_cff(
                font.data(),
                order,
                selection.cids,
                &seac_glyph,
                selection.name,
            )?;
            (cff, None, glyphs)
        }
        FontKind::Type1 => {
            let names: Vec<String> = order
                .iter()
                .map(|&gid| {
                    font.glyph_name(gid)
                        .ok_or(FontError::Missing("glyph id out of range"))
                })
                .collect::<Result<_>>()?;
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let (program, kept) = renumber_type1(font.data(), &names, selection.name)?;
            let glyphs = kept
                .iter()
                .map(|name| font.glyph_by_name(name).unwrap_or(0))
                .collect();
            (program.data, Some(program.lengths), glyphs)
        }
    };
    Ok(Renumbered {
        data,
        lengths,
        glyphs,
    })
}

/// `gids` and every glyph they are built from (composite components, accent compositions),
/// with glyph 0.
pub fn glyph_closure(data: Vec<u8>, gids: &BTreeSet<u16>) -> Result<BTreeSet<u16>> {
    let font = Font::parse(data)?;
    let num_glyphs = font.num_glyphs();
    let mut closure: BTreeSet<u16> = gids.iter().copied().filter(|&g| g < num_glyphs).collect();
    closure.insert(0);
    let seac_glyph = |code: u8| {
        BaseEncoding::Standard
            .glyph_name(code)
            .and_then(|name| font.glyph_by_name(name))
    };
    match font.kind() {
        FontKind::TrueType => {
            let glyf = font
                .truetype_face()
                .and_then(|face| face.glyf.as_ref())
                .ok_or(FontError::Missing("glyf table"))?;
            let mut stack: Vec<u16> = closure.iter().copied().collect();
            while let Some(gid) = stack.pop() {
                for component in composite_refs(glyf.glyph_data(font.data(), gid)?)? {
                    if component.gid < num_glyphs && closure.insert(component.gid) {
                        stack.push(component.gid);
                    }
                }
            }
        }
        FontKind::OpenTypeCff => closure = cff_closure(font.cff_bytes(), &closure, &seac_glyph)?,
        FontKind::Cff => closure = cff_closure(font.data(), &closure, &seac_glyph)?,
        FontKind::Type1 => {
            let names: Vec<String> = closure.iter().filter_map(|&g| font.glyph_name(g)).collect();
            for name in type1_closure(font.data(), &names)? {
                closure.extend(font.glyph_by_name(&name));
            }
        }
    }
    Ok(closure)
}

/// The renumbered glyphs of a TrueType program: glyph 0, `order`, then the components they are
/// built from, as first met.
fn renumber_glyf(
    font: &Font,
    order: &[u16],
    selection: &Selection<'_>,
) -> Result<(Vec<u8>, Vec<u16>)> {
    let glyf = font
        .truetype_face()
        .and_then(|face| face.glyf.as_ref())
        .ok_or(FontError::Missing("glyf table"))?;
    let data = font.data();
    let mut glyphs = vec![0u16];
    let mut new_of: HashMap<u16, u16> = HashMap::from([(0, 0)]);
    let count =
        |len: usize| u16::try_from(len).map_err(|_| FontError::LimitExceeded("glyph count"));
    for &gid in order {
        if gid >= glyf.num_glyphs {
            return Err(FontError::Missing("glyph id out of range"));
        }
        if new_of.contains_key(&gid) {
            return Err(FontError::Malformed("glyph asked for twice"));
        }
        new_of.insert(gid, count(glyphs.len())?);
        glyphs.push(gid);
    }
    let mut next = 0;
    while next < glyphs.len() {
        for component in composite_refs(glyf.glyph_data(data, glyphs[next])?)? {
            if component.gid < glyf.num_glyphs && !new_of.contains_key(&component.gid) {
                new_of.insert(component.gid, count(glyphs.len())?);
                glyphs.push(component.gid);
            }
        }
        next += 1;
    }
    let cff = None;
    let program = renumber_sfnt_with(font, &glyphs, selection, cff, Some((glyf, &new_of)))?;
    Ok((program, glyphs))
}

/// An OpenType CFF program around its renumbered `cff` table, whose glyphs are `glyphs` (old
/// ids).
fn renumber_sfnt(
    font: &Font,
    glyphs: &[u16],
    selection: &Selection<'_>,
    cff: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    renumber_sfnt_with(font, glyphs, selection, cff, None)
}

/// What a rebuilt glyph table says about its glyphs: their union bounding box and the
/// maxima `maxp` records.
#[derive(Default)]
struct GlyphStats {
    bbox: Option<(i16, i16, i16, i16)>,
    points: u16,
    contours: u16,
    composite_points: u16,
    composite_contours: u16,
    instructions: u16,
    elements: u16,
    depth: u16,
}

/// Points, contours and nesting depth of glyph `gid` once its components are placed; a
/// component that leads back to the glyph counts for nothing.
fn composed(
    glyf: &GlyfTables,
    data: &[u8],
    gid: u16,
    seen: &mut HashMap<u16, (u32, u32, u16)>,
    visiting: &mut BTreeSet<u16>,
) -> Result<(u32, u32, u16)> {
    if let Some(&known) = seen.get(&gid) {
        return Ok(known);
    }
    if !visiting.insert(gid) {
        return Ok((0, 0, 0));
    }
    let glyph = glyf.glyph_data(data, gid)?;
    let contours = read_i16(glyph, 0).unwrap_or(0);
    let result = if glyph.is_empty() {
        (0, 0, 0)
    } else if contours >= 0 {
        let n = usize::from(contours as u16);
        let points = if n == 0 {
            0
        } else {
            u32::from(read_u16(glyph, 10 + 2 * (n - 1)).unwrap_or(0)) + 1
        };
        (points, u32::from(contours as u16), 0)
    } else {
        let mut total = (0u32, 0u32, 0u16);
        for component in composite_refs(glyph)? {
            if component.gid >= glyf.num_glyphs {
                continue;
            }
            let (points, contours, depth) = composed(glyf, data, component.gid, seen, visiting)?;
            total.0 = total.0.saturating_add(points);
            total.1 = total.1.saturating_add(contours);
            total.2 = total.2.max(depth);
        }
        (total.0, total.1, total.2.saturating_add(1))
    };
    visiting.remove(&gid);
    seen.insert(gid, result);
    Ok(result)
}

/// The bytes of a glyph's instructions, composite or simple.
fn instruction_len(glyph: &[u8]) -> Result<u16> {
    let Some(contours) = read_i16(glyph, 0) else {
        return Ok(0);
    };
    if contours >= 0 {
        let at = 10 + 2 * usize::from(contours as u16);
        return Ok(read_u16(glyph, at).unwrap_or(0));
    }
    let refs = composite_refs(glyph)?;
    let Some(last) = refs.last() else {
        return Ok(0);
    };
    if !refs.iter().any(|component| component.flags & 0x0100 != 0) {
        return Ok(0);
    }
    let flags = last.flags;
    let args = if flags & 0x0001 != 0 { 4 } else { 2 };
    let transform = if flags & 0x0008 != 0 {
        2
    } else if flags & 0x0040 != 0 {
        4
    } else if flags & 0x0080 != 0 {
        8
    } else {
        0
    };
    Ok(read_u16(glyph, last.gid_offset + 2 + args + transform).unwrap_or(0))
}

/// The sfnt tables of a renumbered program whose glyphs are `glyphs` (old ids): `glyf` gives a
/// TrueType program's outlines and the new id of each old glyph; `cff` an OpenType one's.
fn renumber_sfnt_with(
    font: &Font,
    glyphs: &[u16],
    selection: &Selection<'_>,
    cff: Option<Vec<u8>>,
    glyf: Option<(&GlyfTables, &HashMap<u16, u16>)>,
) -> Result<Vec<u8>> {
    let face = font
        .sfnt_face()
        .ok_or(FontError::Unsupported("not an sfnt font"))?;
    let data = font.data();
    let table = |tag: &[u8; 4]| face.sfnt.table(data, tag);
    let count = u16::try_from(glyphs.len()).map_err(|_| FontError::LimitExceeded("glyph count"))?;
    let hmtx = face
        .hmtx
        .and_then(|(at, len)| data.get(at..at + len))
        .unwrap_or(&[]);
    let num_hmetrics = face.metrics.num_hmetrics;
    let mut tables: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    let mut stats = GlyphStats::default();
    let mut extents: Vec<Option<(i16, i16)>> = Vec::with_capacity(glyphs.len());
    let version = match (cff, glyf) {
        (Some(cff), _) => {
            let parsed = Font::parse(cff.clone())?;
            for gid in 0..count {
                let bounds = parsed.glyph_bounds(gid)?;
                extents.push(bounds.map(|b| (b.x_min.floor() as i16, b.x_max.ceil() as i16)));
                if let Some(b) = bounds {
                    let b = (
                        b.x_min.floor() as i16,
                        b.y_min.floor() as i16,
                        b.x_max.ceil() as i16,
                        b.y_max.ceil() as i16,
                    );
                    stats.bbox = Some(stats.bbox.map_or(b, |a| {
                        (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
                    }));
                }
            }
            tables.push((*b"CFF ", cff));
            u32::from_be_bytes(*b"OTTO")
        }
        (None, Some((glyf, new_of))) => {
            let offset =
                |len: usize| u32::try_from(len).map_err(|_| FontError::LimitExceeded("glyf size"));
            let mut glyf_out = Vec::new();
            let mut loca = Vec::with_capacity((glyphs.len() + 1) * 4);
            let mut seen = HashMap::new();
            for &old in glyphs {
                loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
                let src = glyf.glyph_data(data, old)?;
                let start = glyf_out.len();
                glyf_out.extend_from_slice(src);
                let refs = composite_refs(src)?;
                for component in &refs {
                    let new = new_of.get(&component.gid).copied().unwrap_or(0);
                    let at = start + component.gid_offset;
                    glyf_out[at..at + 2].copy_from_slice(&new.to_be_bytes());
                }
                glyf_out.resize(glyf_out.len().next_multiple_of(4), 0);
                let contours = read_i16(src, 0).unwrap_or(0);
                let header = (
                    read_i16(src, 2),
                    read_i16(src, 4),
                    read_i16(src, 6),
                    read_i16(src, 8),
                );
                let bounds = match header {
                    (Some(x0), Some(y0), Some(x1), Some(y1)) if contours != 0 => {
                        Some((x0, y0, x1, y1))
                    }
                    _ => None,
                };
                extents.push(bounds.map(|b| (b.0, b.2)));
                if let Some(b) = bounds {
                    stats.bbox = Some(stats.bbox.map_or(b, |a| {
                        (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
                    }));
                }
                if src.is_empty() {
                    continue;
                }
                let (points, contour_count, depth) =
                    composed(glyf, data, old, &mut seen, &mut BTreeSet::new())?;
                let points = u16::try_from(points).unwrap_or(u16::MAX);
                let contour_count = u16::try_from(contour_count).unwrap_or(u16::MAX);
                if contours >= 0 {
                    stats.points = stats.points.max(points);
                    stats.contours = stats.contours.max(contour_count);
                } else {
                    stats.composite_points = stats.composite_points.max(points);
                    stats.composite_contours = stats.composite_contours.max(contour_count);
                    stats.elements = stats
                        .elements
                        .max(u16::try_from(refs.len()).unwrap_or(u16::MAX));
                    stats.depth = stats.depth.max(depth);
                }
                stats.instructions = stats.instructions.max(instruction_len(src)?);
            }
            loca.extend_from_slice(&offset(glyf_out.len())?.to_be_bytes());
            tables.push((*b"glyf", glyf_out));
            tables.push((*b"loca", loca));
            0x0001_0000
        }
        (None, None) => return Err(FontError::Unsupported("renumbering needs outlines")),
    };

    let mut head = table(b"head")
        .ok_or(FontError::Missing("head table"))?
        .to_vec();
    if head.len() < 54 {
        return Err(FontError::Truncated("head table"));
    }
    head[8..12].fill(0);
    let (x0, y0, x1, y1) = stats.bbox.unwrap_or_default();
    for (at, value) in [(36, x0), (38, y0), (40, x1), (42, y1)] {
        head[at..at + 2].copy_from_slice(&value.to_be_bytes());
    }
    if glyf.is_some() {
        head[50..52].copy_from_slice(&1u16.to_be_bytes());
    }
    tables.push((*b"head", head));

    let mut hmtx_out = Vec::with_capacity(glyphs.len() * 4);
    let (mut widest, mut min_lsb, mut min_rsb, mut max_extent) =
        (0u16, i16::MAX, i32::MAX, i32::MIN);
    let mut advances_sum = 0u64;
    let mut inked = 0u64;
    for (&old, extent) in glyphs.iter().zip(&extents) {
        let advance = sfnt::hmtx_advance(hmtx, num_hmetrics, old).unwrap_or(0);
        let lsb = sfnt::hmtx_lsb(hmtx, num_hmetrics, old).unwrap_or(0);
        hmtx_out.extend_from_slice(&advance.to_be_bytes());
        hmtx_out.extend_from_slice(&lsb.to_be_bytes());
        widest = widest.max(advance);
        if advance > 0 {
            advances_sum += u64::from(advance);
            inked += 1;
        }
        if let Some((x_min, x_max)) = extent {
            let extent = i32::from(lsb) + i32::from(*x_max) - i32::from(*x_min);
            min_lsb = min_lsb.min(lsb);
            min_rsb = min_rsb.min(i32::from(advance) - extent);
            max_extent = max_extent.max(extent);
        }
    }
    tables.push((*b"hmtx", hmtx_out));
    let mut hhea = table(b"hhea")
        .ok_or(FontError::Missing("hhea table"))?
        .to_vec();
    if hhea.len() < 36 {
        return Err(FontError::Truncated("hhea table"));
    }
    let clamp =
        |value: i32| i16::try_from(value).unwrap_or(if value < 0 { i16::MIN } else { i16::MAX });
    let (min_lsb, min_rsb, max_extent) = if max_extent == i32::MIN {
        (0, 0, 0)
    } else {
        (min_lsb, clamp(min_rsb), clamp(max_extent))
    };
    hhea[10..12].copy_from_slice(&widest.to_be_bytes());
    hhea[12..14].copy_from_slice(&min_lsb.to_be_bytes());
    hhea[14..16].copy_from_slice(&min_rsb.to_be_bytes());
    hhea[16..18].copy_from_slice(&max_extent.to_be_bytes());
    hhea[34..36].copy_from_slice(&count.to_be_bytes());
    tables.push((*b"hhea", hhea));

    let mut maxp = table(b"maxp")
        .ok_or(FontError::Missing("maxp table"))?
        .to_vec();
    if maxp.len() < 6 {
        return Err(FontError::Truncated("maxp table"));
    }
    maxp[4..6].copy_from_slice(&count.to_be_bytes());
    if glyf.is_some() && maxp.len() >= 32 {
        for (at, value) in [
            (6, stats.points),
            (8, stats.contours),
            (10, stats.composite_points),
            (12, stats.composite_contours),
            (26, stats.instructions),
            (28, stats.elements),
            (30, stats.depth),
        ] {
            maxp[at..at + 2].copy_from_slice(&value.to_be_bytes());
        }
    }
    tables.push((*b"maxp", maxp));

    let new_of: HashMap<u16, u16> = glyphs
        .iter()
        .enumerate()
        .map(|(new, &old)| (old, new as u16))
        .collect();
    let mut symbol: Vec<(u32, u16)> = selection
        .codes
        .iter()
        .filter_map(|&(code, old)| new_of.get(&old).map(|&new| (0xF000 + u32::from(code), new)))
        .collect();
    symbol.sort_unstable();
    symbol.dedup_by_key(|(code, _)| *code);
    let mut subtables: Vec<(u16, u16, Vec<u8>)> = Vec::new();
    if symbol.is_empty() {
        subtables.extend(format4(&[]).map(|body| (3, 1, body)));
    } else {
        let mut mac = vec![0u8; 262];
        mac[2..4].copy_from_slice(&262u16.to_be_bytes());
        let fits = symbol.iter().all(|&(_, new)| new <= 0xFF);
        if fits {
            for &(code, new) in &symbol {
                mac[6 + (code - 0xF000) as usize] = new as u8;
            }
            subtables.push((1, 0, mac));
        }
        subtables.extend(format4(&symbol).map(|body| (3, 0, body)));
    }
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&(subtables.len() as u16).to_be_bytes());
    let mut offset = 4 + subtables.len() * 8;
    for (platform, encoding, body) in &subtables {
        cmap.extend_from_slice(&platform.to_be_bytes());
        cmap.extend_from_slice(&encoding.to_be_bytes());
        cmap.extend_from_slice(&(offset as u32).to_be_bytes());
        offset += body.len();
    }
    for (_, _, body) in subtables {
        cmap.extend_from_slice(&body);
    }
    tables.push((*b"cmap", cmap));

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());
    if let Some(src) = table(b"post").and_then(|p| p.get(4..16)) {
        post[4..16].copy_from_slice(src);
    }
    tables.push((*b"post", post));
    tables.push((*b"name", renumbered_name(table(b"name"), selection.name)));
    if let Some(os2) = table(b"OS/2") {
        let mut os2 = os2.to_vec();
        if os2.len() >= 68 {
            let average = advances_sum.checked_div(inked).unwrap_or(0);
            os2[2..4].copy_from_slice(&(u16::try_from(average).unwrap_or(u16::MAX)).to_be_bytes());
            // Which Unicode blocks and code pages the old glyphs covered.
            os2[42..58].fill(0);
            let (first, last) = match (symbol.first(), symbol.last()) {
                (Some(&(first, _)), Some(&(last, _))) => (first as u16, last as u16),
                _ => (0, 0),
            };
            os2[64..66].copy_from_slice(&first.to_be_bytes());
            os2[66..68].copy_from_slice(&last.to_be_bytes());
        }
        if os2.len() >= 86 {
            os2[78..86].fill(0);
        }
        tables.push((*b"OS/2", os2));
    }
    for tag in [b"cvt ", b"fpgm", b"prep", b"gasp"] {
        if let Some(body) = table(tag) {
            tables.push((*tag, body.to_vec()));
        }
    }
    Ok(assemble(tables, version))
}

/// A name table with the original family, subfamily and full names, subset tag removed, and
/// `postscript` as the PostScript name; the unique id, which can name the old subset, goes.
fn renumbered_name(original: Option<&[u8]>, postscript: &str) -> Vec<u8> {
    let untagged = |text: String| match text.split_once('+') {
        Some((tag, rest)) if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) => {
            rest.to_string()
        }
        _ => text,
    };
    let mut records: Vec<(u16, Vec<u8>)> = [1u16, 2, 4]
        .iter()
        .filter_map(|&id| {
            let text = untagged(sfnt::name_string(original?, id)?);
            Some((id, text.encode_utf16().flat_map(u16::to_be_bytes).collect()))
        })
        .collect();
    records.push((
        6,
        postscript
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect(),
    ));
    write_name(&records)
}
