//! CFF subsets. [`subset_cff`] keeps glyph ids as they are, so a name-keyed subset's CIDs
//! (its glyph ids) and a CID-keyed subset's charset select the same glyphs as the full
//! font: the charstrings of unused glyphs become a bare `endchar`. [`renumber_cff`] writes
//! the kept glyphs alone, numbered anew. Either way subroutines no kept charstring calls
//! become a bare `return`, and every offset structure is rebuilt around the smaller INDEXes.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::cff::{Cff, Index, parse_fd_select};
use crate::charstring::subr_bias;
use crate::data::cff_tables::STANDARD_STRINGS;
use crate::error::{FontError, Result};
use crate::font::Font;
use crate::reader::read_u16;

const OP_FONT_BBOX: u16 = 5;
const OP_UNIQUE_ID: u16 = 13;
const OP_XUID: u16 = 14;
const OP_CHARSET: u16 = 15;
const OP_ENCODING: u16 = 16;
const OP_CHARSTRINGS: u16 = 17;
const OP_PRIVATE: u16 = 18;
const OP_SUBRS: u16 = 19;
const OP_ROS: u16 = 0x0C1E;
const OP_CID_COUNT: u16 = 0x0C22;
const OP_FDARRAY: u16 = 0x0C24;
const OP_FDSELECT: u16 = 0x0C25;
const OP_FONT_NAME: u16 = 0x0C26;
/// Top DICT operators whose first operand is a string: version, Notice, FullName,
/// FamilyName, Weight, Copyright, PostScript and BaseFontName.
const TOP_STRINGS: [u16; 8] = [0, 1, 2, 3, 4, 0x0C00, 0x0C15, 0x0C16];

const ENDCHAR: &[u8] = &[14];
const RETURN: &[u8] = &[11];

/// A DICT entry: operator, the operands' bytes as stored, and their integer values
/// (`None` for a real).
struct Entry<'a> {
    op: u16,
    raw: &'a [u8],
    ints: Vec<Option<i64>>,
}

fn parse_dict(data: &[u8]) -> Result<Vec<Entry<'_>>> {
    let byte = |p: usize| data.get(p).copied().ok_or(FontError::Truncated("CFF DICT"));
    let mut entries = Vec::new();
    let mut ints = Vec::new();
    let (mut start, mut pos) = (0, 0);
    while pos < data.len() {
        let b0 = data[pos];
        match b0 {
            0..=21 => {
                let (op, len) = if b0 == 12 {
                    (0x0C00 | u16::from(byte(pos + 1)?), 2)
                } else {
                    (u16::from(b0), 1)
                };
                entries.push(Entry {
                    op,
                    raw: &data[start..pos],
                    ints: std::mem::take(&mut ints),
                });
                pos += len;
                start = pos;
            }
            28 => {
                ints.push(Some(i64::from(i16::from_be_bytes([
                    byte(pos + 1)?,
                    byte(pos + 2)?,
                ]))));
                pos += 3;
            }
            29 => {
                ints.push(Some(i64::from(i32::from_be_bytes([
                    byte(pos + 1)?,
                    byte(pos + 2)?,
                    byte(pos + 3)?,
                    byte(pos + 4)?,
                ]))));
                pos += 5;
            }
            30 => {
                pos += 1;
                loop {
                    let b = byte(pos)?;
                    pos += 1;
                    if b >> 4 == 0x0F || b & 0x0F == 0x0F {
                        break;
                    }
                }
                ints.push(None);
            }
            32..=246 => {
                ints.push(Some(i64::from(b0) - 139));
                pos += 1;
            }
            247..=250 => {
                ints.push(Some(
                    (i64::from(b0) - 247) * 256 + i64::from(byte(pos + 1)?) + 108,
                ));
                pos += 2;
            }
            251..=254 => {
                ints.push(Some(
                    -(i64::from(b0) - 251) * 256 - i64::from(byte(pos + 1)?) - 108,
                ));
                pos += 2;
            }
            _ => return Err(FontError::Malformed("CFF DICT operand")),
        }
    }
    Ok(entries)
}

fn entry<'e, 'a>(entries: &'e [Entry<'a>], op: u16) -> Option<&'e Entry<'a>> {
    entries.iter().rev().find(|e| e.op == op)
}

/// The non-negative integer operand `index` of `op`.
fn operand(entries: &[Entry<'_>], op: u16, index: usize) -> Option<usize> {
    let value = (*entry(entries, op)?.ints.get(index)?)?;
    usize::try_from(value).ok()
}

/// Serialises `entries`, writing the operands of each operator in `values` as five-byte
/// integers so the DICT's length does not depend on them, and dropping operators in `drop`.
fn write_dict(entries: &[Entry<'_>], values: &[(u16, Vec<i64>)], drop: &[u16]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for entry in entries.iter().filter(|e| !drop.contains(&e.op)) {
        match values.iter().find(|(op, _)| *op == entry.op) {
            Some((_, operands)) => {
                for &value in operands {
                    let value = i32::try_from(value)
                        .map_err(|_| FontError::LimitExceeded("CFF DICT operand"))?;
                    out.push(29);
                    out.extend_from_slice(&value.to_be_bytes());
                }
            }
            None => out.extend_from_slice(entry.raw),
        }
        if entry.op >= 0x0C00 {
            out.extend_from_slice(&[12, (entry.op & 0xFF) as u8]);
        } else {
            out.push(entry.op as u8);
        }
    }
    Ok(out)
}

/// An offset as a DICT operand.
fn at(offset: usize) -> Result<i64> {
    i64::try_from(offset).map_err(|_| FontError::LimitExceeded("CFF offset"))
}

fn write_index(items: &[&[u8]]) -> Result<Vec<u8>> {
    let count =
        u16::try_from(items.len()).map_err(|_| FontError::LimitExceeded("CFF INDEX count"))?;
    let mut out = count.to_be_bytes().to_vec();
    if items.is_empty() {
        return Ok(out);
    }
    let last = items.iter().map(|item| item.len()).sum::<usize>() + 1;
    let off_size = match last {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFF_FFFF => 3,
        _ => 4,
    };
    let last = u32::try_from(last).map_err(|_| FontError::LimitExceeded("CFF INDEX size"))?;
    out.push(off_size as u8);
    let mut offset = 1u32;
    out.extend_from_slice(&offset.to_be_bytes()[4 - off_size..]);
    for item in items {
        offset += item.len() as u32;
        out.extend_from_slice(&offset.to_be_bytes()[4 - off_size..]);
    }
    debug_assert_eq!(offset, last);
    for item in items {
        out.extend_from_slice(item);
    }
    Ok(out)
}

/// Bytes of a custom charset covering `glyphs` glyphs.
fn charset_len(cff: &[u8], offset: usize, glyphs: usize) -> Result<usize> {
    let byte = |p: usize| {
        cff.get(p)
            .copied()
            .ok_or(FontError::Truncated("CFF charset"))
    };
    let format = byte(offset)?;
    if format == 0 {
        return Ok(1 + 2 * glyphs.saturating_sub(1));
    }
    let record = match format {
        1 => 3,
        2 => 4,
        _ => return Err(FontError::Malformed("CFF charset format")),
    };
    let (mut pos, mut covered) = (offset + 1, 0usize);
    while covered < glyphs.saturating_sub(1) {
        let left = if format == 1 {
            usize::from(byte(pos + 2)?)
        } else {
            usize::from(read_u16(cff, pos + 2).ok_or(FontError::Truncated("CFF charset"))?)
        };
        covered += left + 1;
        pos += record;
    }
    Ok(pos - offset)
}

/// Bytes of a custom encoding, supplements included.
fn encoding_len(cff: &[u8], offset: usize) -> Result<usize> {
    let byte = |p: usize| {
        cff.get(p)
            .copied()
            .ok_or(FontError::Truncated("CFF Encoding"))
    };
    let format = byte(offset)?;
    let mut len = match format & 0x7F {
        0 => 2 + usize::from(byte(offset + 1)?),
        1 => 2 + 2 * usize::from(byte(offset + 1)?),
        _ => return Err(FontError::Unsupported("CFF encoding format")),
    };
    if format & 0x80 != 0 {
        len += 1 + 3 * usize::from(byte(offset + len)?);
    }
    Ok(len)
}

/// The SID (name-keyed) or CID (CID-keyed) a custom charset gives each glyph from glyph 1 on.
fn charset_entries(cff: &[u8], offset: usize, glyphs: usize) -> Result<Vec<u16>> {
    let truncated = || FontError::Truncated("CFF charset");
    let format = *cff.get(offset).ok_or_else(truncated)?;
    let wanted = glyphs.saturating_sub(1);
    let mut out = Vec::with_capacity(wanted);
    if format == 0 {
        for i in 0..wanted {
            out.push(read_u16(cff, offset + 1 + 2 * i).ok_or_else(truncated)?);
        }
        return Ok(out);
    }
    if !matches!(format, 1 | 2) {
        return Err(FontError::Malformed("CFF charset format"));
    }
    let mut pos = offset + 1;
    while out.len() < wanted {
        let first = read_u16(cff, pos).ok_or_else(truncated)?;
        let left = if format == 1 {
            u16::from(*cff.get(pos + 2).ok_or_else(truncated)?)
        } else {
            read_u16(cff, pos + 2).ok_or_else(truncated)?
        };
        for k in 0..=left {
            if out.len() == wanted {
                break;
            }
            out.push(first.wrapping_add(k));
        }
        pos += if format == 1 { 3 } else { 4 };
    }
    Ok(out)
}

/// A format 0 charset that gives the glyphs outside `kept` nothing of theirs: `.notdef` in a
/// name-keyed font; in a CID-keyed one, CIDs no kept glyph has, from the top down.
fn forget_charset(entries: &[u16], kept: &BTreeSet<u16>, cid: bool) -> Vec<u8> {
    let is_kept = |index: usize| u16::try_from(index + 1).is_ok_and(|gid| kept.contains(&gid));
    let taken: BTreeSet<u16> = entries
        .iter()
        .enumerate()
        .filter(|(index, _)| is_kept(*index))
        .map(|(_, &value)| value)
        .collect();
    let mut spare = (1..=u16::MAX).rev().filter(|value| !taken.contains(value));
    let mut out = Vec::with_capacity(1 + 2 * entries.len());
    out.push(0);
    for (index, &value) in entries.iter().enumerate() {
        let value = match (is_kept(index), cid) {
            (true, _) => value,
            (false, true) => spare.next().unwrap_or(0),
            (false, false) => 0,
        };
        out.extend_from_slice(&value.to_be_bytes());
    }
    out
}

/// A custom encoding in which no code selects a glyph outside `kept`: their codes become one
/// code no kept glyph has, and supplements naming them go. `names` are the glyphs' SIDs from
/// glyph 1 on.
fn forget_encoding(
    cff: &[u8],
    offset: usize,
    kept: &BTreeSet<u16>,
    names: &[u16],
) -> Result<Vec<u8>> {
    let truncated = || FontError::Truncated("CFF Encoding");
    let byte = |p: usize| cff.get(p).copied().ok_or_else(truncated);
    let format = byte(offset)?;
    let count = usize::from(byte(offset + 1)?);
    // The code of each glyph from glyph 1 on.
    let mut codes = Vec::new();
    let mut pos = offset + 2;
    match format & 0x7F {
        0 => {
            for i in 0..count {
                codes.push(byte(pos + i)?);
            }
            pos += count;
        }
        1 => {
            for range in 0..count {
                let first = byte(pos + 2 * range)?;
                let left = byte(pos + 2 * range + 1)?;
                for k in 0..=left {
                    codes.push(first.wrapping_add(k));
                }
            }
            pos += 2 * count;
        }
        _ => return Err(FontError::Unsupported("CFF encoding format")),
    }
    let is_kept = |index: usize| u16::try_from(index + 1).is_ok_and(|gid| kept.contains(&gid));
    let mut supplements = Vec::new();
    if format & 0x80 != 0 {
        for s in 0..usize::from(byte(pos)?) {
            let at = pos + 1 + 3 * s;
            let code = byte(at)?;
            let sid = read_u16(cff, at + 1).ok_or_else(truncated)?;
            // A supplement names its glyph by SID, and goes with it.
            if names
                .iter()
                .position(|&name| name == sid)
                .is_none_or(is_kept)
            {
                supplements.push((code, sid));
            }
        }
    }
    let used: BTreeSet<u8> = codes
        .iter()
        .enumerate()
        .filter(|(index, _)| is_kept(*index))
        .map(|(_, &code)| code)
        .chain(supplements.iter().map(|&(code, _)| code))
        .collect();
    let spare = (0..=u8::MAX).find(|code| !used.contains(code)).unwrap_or(0);
    let length =
        u8::try_from(codes.len()).map_err(|_| FontError::Malformed("CFF encoding size"))?;
    let mut out = vec![if supplements.is_empty() { 0 } else { 0x80 }, length];
    out.extend(
        codes
            .iter()
            .enumerate()
            .map(|(index, &code)| if is_kept(index) { code } else { spare }),
    );
    if !supplements.is_empty() {
        out.push(supplements.len() as u8);
        for (code, sid) in supplements {
            out.push(code);
            out.extend_from_slice(&sid.to_be_bytes());
        }
    }
    Ok(out)
}

fn fd_select_len(cff: &[u8], offset: usize, glyphs: usize) -> Result<usize> {
    match cff.get(offset) {
        Some(0) => Ok(1 + glyphs),
        Some(3) => {
            let ranges = read_u16(cff, offset + 1).ok_or(FontError::Truncated("CFF FDSelect"))?;
            Ok(3 + 3 * usize::from(ranges) + 2)
        }
        Some(_) => Err(FontError::Malformed("CFF FDSelect format")),
        None => Err(FontError::Truncated("CFF FDSelect")),
    }
}

/// A Private DICT and its local subroutines.
struct Private<'a> {
    entries: Vec<Entry<'a>>,
    subrs: Option<Index>,
}

impl<'a> Private<'a> {
    /// The Private DICT a Top or Font DICT points to, if any.
    fn of(cff: &'a [u8], dict: &[Entry<'_>]) -> Result<Option<Private<'a>>> {
        let (Some(size), Some(offset)) =
            (operand(dict, OP_PRIVATE, 0), operand(dict, OP_PRIVATE, 1))
        else {
            return Ok(None);
        };
        let data = cff
            .get(offset..offset.saturating_add(size))
            .ok_or(FontError::Truncated("CFF Private DICT"))?;
        let entries = parse_dict(data)?;
        let subrs = match operand(&entries, OP_SUBRS, 0) {
            Some(rel) if rel > 0 => Some(Index::parse(cff, offset + rel)?),
            _ => None,
        };
        Ok(Some(Private { entries, subrs }))
    }
}

#[derive(Clone, Copy)]
enum Flow {
    Continue,
    End,
}

/// What a subroutine did: how it ended, the operand stack and stem count it left, and the
/// codes an accent composition in it named.
#[derive(Clone)]
struct Outcome {
    flow: Flow,
    stack: Vec<f64>,
    stems: usize,
    seac: Vec<u8>,
}

/// Subroutine outcomes by whether the subroutine is local, the font dict its local
/// subroutines belong to, its number, and the operand stack and stem count it starts from:
/// run again from the same state it does the same, so it is followed once. `None`: the calls
/// it makes cannot be known.
type Memo = HashMap<(bool, usize, u32, Vec<u64>, usize), Option<Outcome>>;

/// Follows a Type 2 charstring's subroutine calls, recording each subroutine it reaches and
/// the StandardEncoding codes an `endchar` accent composition names.
struct Walker<'a, 'u> {
    cff: &'a [u8],
    global: &'a Index,
    local: Option<&'a Index>,
    fd: usize,
    used_global: &'u mut BTreeSet<u32>,
    used_local: &'u mut BTreeSet<u32>,
    memo: &'u mut Memo,
    seac: Vec<u8>,
    stack: Vec<f64>,
    stems: usize,
}

impl Walker<'_, '_> {
    /// `None` when the charstring computes operands (arithmetic or storage operators),
    /// cannot be read, or calls subroutines deeper than the stack holds, so the calls it
    /// makes are unknown.
    fn run(&mut self, code: &[u8]) -> Option<Flow> {
        pdf_host::stack::check().ok()?;
        let mut pos = 0;
        while pos < code.len() {
            let b0 = code[pos];
            pos += 1;
            match b0 {
                28 => {
                    let v = i16::from_be_bytes([*code.get(pos)?, *code.get(pos + 1)?]);
                    pos += 2;
                    self.stack.push(f64::from(v));
                }
                32..=246 => self.stack.push(f64::from(b0) - 139.0),
                247..=250 => {
                    let b1 = *code.get(pos)?;
                    pos += 1;
                    self.stack
                        .push(f64::from(b0 - 247) * 256.0 + f64::from(b1) + 108.0);
                }
                251..=254 => {
                    let b1 = *code.get(pos)?;
                    pos += 1;
                    self.stack
                        .push(-f64::from(b0 - 251) * 256.0 - f64::from(b1) - 108.0);
                }
                255 => {
                    let v = i32::from_be_bytes(code.get(pos..pos + 4)?.try_into().ok()?);
                    pos += 4;
                    self.stack.push(f64::from(v) / 65536.0);
                }
                // hstem, vstem, hstemhm, vstemhm: a pair of operands per stem.
                1 | 3 | 18 | 23 => {
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                }
                // hintmask, cntrmask: pending operands are vstems; one mask bit per stem.
                19 | 20 => {
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                    pos += self.stems.div_ceil(8);
                }
                10 | 29 => {
                    let local = b0 == 10;
                    let subrs = if local { self.local? } else { self.global };
                    let index = self.stack.pop()?;
                    let n = u32::try_from(index as i64 + subr_bias(subrs.count())).ok()?;
                    let body = subrs.get(self.cff, n)?;
                    if local {
                        self.used_local.insert(n);
                    } else {
                        self.used_global.insert(n);
                    }
                    let key = (
                        local,
                        self.fd,
                        n,
                        self.stack.iter().map(|v| v.to_bits()).collect(),
                        self.stems,
                    );
                    let flow = match self.memo.get(&key).cloned() {
                        Some(outcome) => {
                            let outcome = outcome?;
                            self.stack = outcome.stack;
                            self.stems = outcome.stems;
                            self.seac.extend(outcome.seac);
                            outcome.flow
                        }
                        None => {
                            let from = self.seac.len();
                            let flow = self.run(body);
                            let outcome = flow.map(|flow| Outcome {
                                flow,
                                stack: self.stack.clone(),
                                stems: self.stems,
                                seac: self.seac[from..].to_vec(),
                            });
                            self.memo.insert(key, outcome);
                            flow?
                        }
                    };
                    if let Flow::End = flow {
                        return Some(Flow::End);
                    }
                }
                11 => return Some(Flow::Continue),
                14 => {
                    if let [.., base, accent] = self.stack[..]
                        && self.stack.len() >= 4
                    {
                        self.seac.extend([base as u8, accent as u8]);
                    }
                    return Some(Flow::End);
                }
                12 => {
                    let b1 = *code.get(pos)?;
                    pos += 1;
                    match b1 {
                        // dotsection, hflex, flex, hflex1, flex1
                        0 | 34..=37 => self.stack.clear(),
                        _ => return None,
                    }
                }
                _ => self.stack.clear(),
            }
        }
        Some(Flow::Continue)
    }
}

/// The first font of a CFF program, read.
struct Source<'a> {
    cff: &'a [u8],
    names: Index,
    top_index: Index,
    strings: Index,
    global: Index,
    top: Vec<Entry<'a>>,
    charstrings: Index,
    glyphs: usize,
    cid: bool,
    font_dicts: Vec<Vec<Entry<'a>>>,
    privates: Vec<Option<Private<'a>>>,
    select_at: Option<usize>,
    select: Vec<u8>,
}

/// The subroutines kept charstrings call. Unless `known`, a charstring computes its
/// operands, so the calls it makes cannot be followed and every subroutine stays.
struct Used {
    global: BTreeSet<u32>,
    local: Vec<BTreeSet<u32>>,
    known: bool,
}

impl<'a> Source<'a> {
    fn parse(cff: &'a [u8]) -> Result<Source<'a>> {
        let header_size = usize::from(*cff.get(2).ok_or(FontError::Truncated("CFF header"))?);
        let names = Index::parse(cff, header_size)?;
        let top_index = Index::parse(cff, names.end())?;
        let strings = Index::parse(cff, top_index.end())?;
        let global = Index::parse(cff, strings.end())?;
        let top = parse_dict(
            top_index
                .get(cff, 0)
                .ok_or(FontError::Missing("CFF Top DICT"))?,
        )?;
        let charstrings = Index::parse(
            cff,
            operand(&top, OP_CHARSTRINGS, 0).ok_or(FontError::Missing("CFF CharStrings"))?,
        )?;
        let glyphs = charstrings.count() as usize;
        let cid = entry(&top, OP_ROS).is_some();
        let font_dicts = if cid {
            let fd_array = Index::parse(
                cff,
                operand(&top, OP_FDARRAY, 0).ok_or(FontError::Missing("CFF FDArray"))?,
            )?;
            (0..fd_array.count())
                .map(|i| {
                    parse_dict(
                        fd_array
                            .get(cff, i)
                            .ok_or(FontError::Malformed("CFF FDArray entry"))?,
                    )
                })
                .collect::<Result<Vec<_>>>()?
        } else {
            Vec::new()
        };
        let privates = if cid {
            font_dicts
                .iter()
                .map(|fd| Private::of(cff, fd))
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![Private::of(cff, &top)?]
        };
        let select_at = if cid {
            Some(operand(&top, OP_FDSELECT, 0).ok_or(FontError::Missing("CFF FDSelect"))?)
        } else {
            None
        };
        let select = match select_at {
            Some(at) => parse_fd_select(cff, at, glyphs)?,
            None => Vec::new(),
        };
        Ok(Source {
            cff,
            names,
            top_index,
            strings,
            global,
            top,
            charstrings,
            glyphs,
            cid,
            font_dicts,
            privates,
            select_at,
            select,
        })
    }

    /// The font dict glyph `gid`'s subroutines come from.
    fn fd(&self, gid: u16) -> usize {
        self.select
            .get(usize::from(gid))
            .map_or(0, |&fd| usize::from(fd))
    }

    /// Follows the charstrings of `glyphs` for the subroutines they call, adding the glyphs
    /// their accent compositions name (`seac_glyph` maps a StandardEncoding code to a glyph)
    /// to the end of `glyphs` as first met.
    fn walk(&self, glyphs: &mut Vec<u16>, seac_glyph: &dyn Fn(u8) -> Option<u16>) -> Result<Used> {
        let mut used = Used {
            global: BTreeSet::new(),
            local: vec![BTreeSet::new(); self.privates.len()],
            known: true,
        };
        let mut memo = Memo::new();
        let mut met: HashSet<u16> = glyphs.iter().copied().collect();
        let mut next = 0;
        while next < glyphs.len() {
            let gid = glyphs[next];
            next += 1;
            let code = self
                .charstrings
                .get(self.cff, u32::from(gid))
                .ok_or(FontError::Missing("CFF glyph"))?;
            let fd = self.fd(gid);
            let private = self
                .privates
                .get(fd)
                .ok_or(FontError::Malformed("CFF FDSelect entry"))?;
            let mut walker = Walker {
                cff: self.cff,
                global: &self.global,
                local: private.as_ref().and_then(|p| p.subrs.as_ref()),
                fd,
                used_global: &mut used.global,
                used_local: &mut used.local[fd],
                memo: &mut memo,
                seac: Vec::new(),
                stack: Vec::new(),
                stems: 0,
            };
            let known = walker.run(code).is_some();
            let seac = std::mem::take(&mut walker.seac);
            used.known &= known;
            for code in seac {
                if let Some(g) = seac_glyph(code)
                    && usize::from(g) < self.glyphs
                    && met.insert(g)
                {
                    glyphs.push(g);
                }
            }
        }
        Ok(used)
    }

    /// The subroutines of `index`, those `used` does not name a bare `return`.
    fn subrs(&self, index: &Index, used: &BTreeSet<u32>, known: bool) -> Vec<&'a [u8]> {
        (0..index.count())
            .map(|i| match index.get(self.cff, i) {
                Some(body) if !known || used.contains(&i) => body,
                _ => RETURN,
            })
            .collect()
    }

    /// Each Private DICT followed by the local subroutines it addresses relative to its start,
    /// with the DICT's length.
    fn private_blocks(&self, used: &Used) -> Result<Vec<Option<Block>>> {
        let mut blocks = Vec::new();
        for (private, local) in self.privates.iter().zip(&used.local) {
            let Some(private) = private else {
                blocks.push(None);
                continue;
            };
            let block = match &private.subrs {
                Some(index) => {
                    let len = write_dict(&private.entries, &[(OP_SUBRS, vec![0])], &[])?.len();
                    let mut block =
                        write_dict(&private.entries, &[(OP_SUBRS, vec![at(len)?])], &[])?;
                    block.extend(write_index(&self.subrs(index, local, used.known))?);
                    (block, len)
                }
                None => {
                    let block = write_dict(&private.entries, &[], &[OP_SUBRS])?;
                    let len = block.len();
                    (block, len)
                }
            };
            blocks.push(Some(block));
        }
        Ok(blocks)
    }
}

/// What a rebuilt program holds that is not copied from its source as it was.
struct Assembly<'a> {
    name: &'a [u8],
    /// Operand values for Top DICT operators other than the offsets, and operators dropped.
    top_values: Vec<(u16, Vec<i64>)>,
    top_drop: Vec<u16>,
    /// The String INDEX, as written.
    strings: Cow<'a, [u8]>,
    global: Vec<u8>,
    charset: Option<Cow<'a, [u8]>>,
    encoding: Option<Cow<'a, [u8]>>,
    fd_select: Option<Cow<'a, [u8]>>,
    charstrings: Vec<u8>,
    /// Operand values for each Font DICT besides its Private offset.
    fd_values: Vec<Vec<(u16, Vec<i64>)>>,
    blocks: Vec<Option<Block>>,
}

/// A Private DICT with its local subroutines after it, and the DICT's own length.
type Block = (Vec<u8>, usize);

/// Offsets in the program of each section placed after the Global Subrs INDEX.
struct Layout {
    charset: Option<usize>,
    encoding: Option<usize>,
    fd_select: Option<usize>,
    charstrings: usize,
    fd_array: Option<usize>,
    privates: Vec<Option<usize>>,
}

/// A CFF program of one font: `source`'s Top and Font DICTs with `parts`, and the offsets of
/// the sections laid out after the Global Subrs INDEX.
fn write_cff(source: &Source<'_>, parts: &Assembly<'_>) -> Result<Vec<u8>> {
    let cid = source.cid;
    let top_values = |layout: &Layout| -> Result<Vec<(u16, Vec<i64>)>> {
        let mut values = parts.top_values.clone();
        values.push((OP_CHARSTRINGS, vec![at(layout.charstrings)?]));
        if let Some(offset) = layout.charset {
            values.push((OP_CHARSET, vec![at(offset)?]));
        }
        if let Some(offset) = layout.encoding {
            values.push((OP_ENCODING, vec![at(offset)?]));
        }
        if let Some(offset) = layout.fd_select {
            values.push((OP_FDSELECT, vec![at(offset)?]));
        }
        if let Some(offset) = layout.fd_array {
            values.push((OP_FDARRAY, vec![at(offset)?]));
        }
        if !cid
            && let (Some(Some(offset)), Some(Some((_, len)))) =
                (layout.privates.first(), parts.blocks.first())
        {
            values.push((OP_PRIVATE, vec![at(*len)?, at(*offset)?]));
        }
        Ok(values)
    };
    let font_dict_bytes = |layout: &Layout| -> Result<Vec<Vec<u8>>> {
        source
            .font_dicts
            .iter()
            .zip(&layout.privates)
            .zip(&parts.blocks)
            .zip(&parts.fd_values)
            .map(|(((fd, offset), block), extra)| {
                let mut values = extra.clone();
                match (offset, block) {
                    (Some(offset), Some((_, len))) => {
                        values.push((OP_PRIVATE, vec![at(*len)?, at(*offset)?]));
                        write_dict(fd, &values, &[])
                    }
                    _ => write_dict(fd, &values, &[OP_PRIVATE]),
                }
            })
            .collect()
    };
    let name_index = write_index(&[parts.name])?;
    // Five-byte operands fix the DICTs' lengths, so a placeholder layout sizes them.
    let placeholder = Layout {
        charset: parts.charset.as_ref().map(|_| 0),
        encoding: parts.encoding.as_ref().map(|_| 0),
        fd_select: parts.fd_select.as_ref().map(|_| 0),
        charstrings: 0,
        fd_array: cid.then_some(0),
        privates: parts.blocks.iter().map(|b| b.as_ref().map(|_| 0)).collect(),
    };
    let top_len = write_index(&[&write_dict(
        &source.top,
        &top_values(&placeholder)?,
        &parts.top_drop,
    )?])?
    .len();
    let fd_array_len = if cid {
        let dicts = font_dict_bytes(&placeholder)?;
        write_index(&dicts.iter().map(Vec::as_slice).collect::<Vec<_>>())?.len()
    } else {
        0
    };
    let mut pos = 4 + name_index.len() + top_len + parts.strings.len() + parts.global.len();
    let mut place = |len: usize| {
        let offset = pos;
        pos += len;
        offset
    };
    let layout = Layout {
        charset: parts.charset.as_ref().map(|c| place(c.len())),
        encoding: parts.encoding.as_ref().map(|e| place(e.len())),
        fd_select: parts.fd_select.as_ref().map(|f| place(f.len())),
        charstrings: place(parts.charstrings.len()),
        fd_array: cid.then(|| place(fd_array_len)),
        privates: parts
            .blocks
            .iter()
            .map(|b| b.as_ref().map(|(block, _)| place(block.len())))
            .collect(),
    };

    let mut out = vec![1, 0, 4, 4];
    out.extend(name_index);
    out.extend(write_index(&[&write_dict(
        &source.top,
        &top_values(&layout)?,
        &parts.top_drop,
    )?])?);
    out.extend_from_slice(&parts.strings);
    out.extend_from_slice(&parts.global);
    for section in [&parts.charset, &parts.encoding, &parts.fd_select]
        .into_iter()
        .flatten()
    {
        out.extend_from_slice(section);
    }
    out.extend_from_slice(&parts.charstrings);
    if cid {
        let dicts = font_dict_bytes(&layout)?;
        out.extend(write_index(
            &dicts.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        )?);
    }
    for (block, _) in parts.blocks.iter().flatten() {
        out.extend_from_slice(block);
    }
    debug_assert_eq!(out.len(), pos);
    Ok(out)
}

/// A subset of the first font of the CFF data `cff` that keeps the outlines of `keep`, of
/// glyph 0, and of the glyphs they compose with `endchar` accents; `seac_glyph` maps a
/// StandardEncoding code to a glyph. With `forget`, a custom charset and encoding also stop
/// naming the other glyphs: their names become `.notdef`, their CIDs ones no kept glyph has,
/// and their codes one code no kept glyph has.
pub(crate) fn subset_cff(
    cff: &[u8],
    keep: &BTreeSet<u16>,
    seac_glyph: &dyn Fn(u8) -> Option<u16>,
    forget: bool,
) -> Result<Vec<u8>> {
    let source = Source::parse(cff)?;
    let glyphs = source.glyphs;
    let mut walked: Vec<u16> = std::iter::once(0)
        .chain(
            keep.iter()
                .copied()
                .filter(|&g| g != 0 && usize::from(g) < glyphs),
        )
        .collect();
    let used = source.walk(&mut walked, seac_glyph)?;
    let kept: BTreeSet<u16> = walked.into_iter().collect();

    let custom =
        |op: u16, predefined: usize| operand(&source.top, op, 0).filter(|&at| at > predefined);
    let charset_at = custom(OP_CHARSET, 2);
    let charset: Option<Cow<'_, [u8]>> = match charset_at {
        Some(at) if forget => Some(Cow::Owned(forget_charset(
            &charset_entries(cff, at, glyphs)?,
            &kept,
            source.cid,
        ))),
        Some(at) => Some(Cow::Borrowed(&cff[at..at + charset_len(cff, at, glyphs)?])),
        None => None,
    };
    let encoding: Option<Cow<'_, [u8]>> = match custom(OP_ENCODING, 1).filter(|_| !source.cid) {
        Some(at) if forget => {
            let names = match charset_at {
                Some(at) => charset_entries(cff, at, glyphs)?,
                None => Vec::new(),
            };
            Some(Cow::Owned(forget_encoding(cff, at, &kept, &names)?))
        }
        Some(at) => Some(Cow::Borrowed(&cff[at..at + encoding_len(cff, at)?])),
        None => None,
    };
    let fd_select = match source.select_at {
        Some(at) => Some(Cow::Borrowed(
            &cff[at..at + fd_select_len(cff, at, glyphs)?],
        )),
        None => None,
    };
    let glyph_items: Vec<&[u8]> = (0..source.charstrings.count())
        .map(|g| match source.charstrings.get(cff, g) {
            Some(code) if kept.contains(&(g as u16)) => code,
            _ => ENDCHAR,
        })
        .collect();
    let parts = Assembly {
        name: source
            .names
            .get(cff, 0)
            .ok_or(FontError::Missing("CFF name"))?,
        top_values: Vec::new(),
        // A CID-keyed font has no encoding; a stray Encoding offset would point into the new
        // data.
        top_drop: if source.cid {
            vec![OP_ENCODING]
        } else {
            Vec::new()
        },
        strings: Cow::Borrowed(&cff[source.top_index.end()..source.strings.end()]),
        global: write_index(&source.subrs(&source.global, &used.global, used.known))?,
        charset,
        encoding,
        fd_select,
        charstrings: write_index(&glyph_items)?,
        fd_values: vec![Vec::new(); source.font_dicts.len()],
        blocks: source.private_blocks(&used)?,
    };
    write_cff(&source, &parts)
}

/// The first font of the CFF data `cff` rebuilt with glyph 0 and the glyphs of `order` (old
/// ids) as glyphs 0, 1, … in that order, then the base and accent glyphs their `endchar`
/// accent compositions name, and nothing else: no other charstring, glyph name, string,
/// subroutine or encoding, no unique id that would tie it to the old program, and a font
/// bounding box over its own glyphs. `cids` gives a CID-keyed font's CID for each glyph of
/// `order`; `name` is the font's new name. Returns the program and the old id of each glyph.
pub(crate) fn renumber_cff(
    cff: &[u8],
    order: &[u16],
    cids: Option<&[u16]>,
    seac_glyph: &dyn Fn(u8) -> Option<u16>,
    name: &str,
) -> Result<(Vec<u8>, Vec<u16>)> {
    let source = Source::parse(cff)?;
    if order.iter().any(|&g| usize::from(g) >= source.glyphs) {
        return Err(FontError::Missing("glyph id out of range"));
    }
    let cids = match (source.cid, cids) {
        (true, Some(cids)) if cids.len() == order.len() => Some(cids),
        (false, None) => None,
        _ => {
            return Err(FontError::Malformed(
                "CIDs for a CID-keyed program only, one per glyph",
            ));
        }
    };
    if cids.is_none() {
        let distinct: HashSet<u16> = order.iter().copied().collect();
        if distinct.len() != order.len() || distinct.contains(&0) {
            return Err(FontError::Malformed("glyph asked for twice"));
        }
    }
    let mut glyphs = vec![0u16];
    glyphs.extend_from_slice(order);
    let used = source.walk(&mut glyphs, seac_glyph)?;
    let parsed = Cff::parse(cff)?;

    // The strings the DICTs name, then the glyph names that are not standard strings.
    let mut strings: Vec<Vec<u8>> = Vec::new();
    let sid = |bytes: &[u8], strings: &mut Vec<Vec<u8>>| -> i64 {
        if let Some(standard) = STANDARD_STRINGS.iter().position(|s| s.as_bytes() == bytes) {
            return standard as i64;
        }
        let index = match strings.iter().position(|s| s == bytes) {
            Some(index) => index,
            None => {
                strings.push(bytes.to_vec());
                strings.len() - 1
            }
        };
        (STANDARD_STRINGS.len() + index) as i64
    };
    let old_string = |old: i64| -> Option<&[u8]> {
        let old = usize::try_from(old).ok()?;
        match STANDARD_STRINGS.get(old) {
            Some(standard) => Some(standard.as_bytes()),
            None => source
                .strings
                .get(cff, u32::try_from(old - STANDARD_STRINGS.len()).ok()?),
        }
    };
    let renamed = |dict: &[Entry<'_>],
                   ops: &[(u16, usize)],
                   strings: &mut Vec<Vec<u8>>|
     -> Result<Vec<(u16, Vec<i64>)>> {
        let mut values = Vec::new();
        for &(op, count) in ops {
            let Some(entry) = entry(dict, op) else {
                continue;
            };
            let mut operands = Vec::with_capacity(entry.ints.len());
            for (index, value) in entry.ints.iter().enumerate() {
                let value = value.ok_or(FontError::Malformed("CFF string operand"))?;
                operands.push(if index < count {
                    sid(
                        old_string(value).ok_or(FontError::Missing("CFF string"))?,
                        strings,
                    )
                } else {
                    value
                });
            }
            values.push((op, operands));
        }
        Ok(values)
    };
    let top_ops: Vec<(u16, usize)> = TOP_STRINGS
        .iter()
        .map(|&op| (op, 1))
        .chain([(OP_ROS, 2)])
        .collect();
    let mut top_values = renamed(&source.top, &top_ops, &mut strings)?;
    // CIDCount follows the CIDs the program now has, not the ones its source had: two
    // documents that differed only in removed text then carry the same program.
    if let Some(cids) = cids {
        let count = cids.iter().max().map_or(1, |&cid| i64::from(cid) + 1);
        top_values.push((OP_CID_COUNT, vec![count]));
    }
    let fd_values = source
        .font_dicts
        .iter()
        .map(|fd| renamed(fd, &[(OP_FONT_NAME, 1)], &mut strings))
        .collect::<Result<Vec<_>>>()?;
    let mut charset = vec![0u8];
    for (index, &old) in glyphs.iter().enumerate().skip(1) {
        let value = match cids {
            Some(cids) => i64::from(cids[index - 1]),
            None => {
                let glyph_name = parsed
                    .glyph_name(cff, old)
                    .ok_or(FontError::Missing("CFF glyph name"))?;
                sid(glyph_name.as_bytes(), &mut strings)
            }
        };
        let value = u16::try_from(value).map_err(|_| FontError::LimitExceeded("CFF charset"))?;
        charset.extend_from_slice(&value.to_be_bytes());
    }
    let fd_select = if source.cid {
        let mut select = vec![0u8];
        for &old in &glyphs {
            select.push(
                u8::try_from(source.fd(old)).map_err(|_| FontError::Malformed("CFF FDSelect"))?,
            );
        }
        Some(Cow::Owned(select))
    } else {
        None
    };
    let items: Vec<&[u8]> = glyphs
        .iter()
        .map(|&g| source.charstrings.get(cff, u32::from(g)).unwrap_or(ENDCHAR))
        .collect();
    let string_items: Vec<&[u8]> = strings.iter().map(Vec::as_slice).collect();
    let bbox_present = entry(&source.top, OP_FONT_BBOX).is_some();
    if bbox_present {
        top_values.push((OP_FONT_BBOX, vec![0; 4]));
    }
    let mut parts = Assembly {
        name: name.as_bytes(),
        top_values,
        top_drop: vec![OP_ENCODING, OP_UNIQUE_ID, OP_XUID],
        strings: Cow::Owned(write_index(&string_items)?),
        global: write_index(&source.subrs(&source.global, &used.global, used.known))?,
        charset: Some(Cow::Owned(charset)),
        encoding: None,
        fd_select,
        charstrings: write_index(&items)?,
        fd_values,
        blocks: source.private_blocks(&used)?,
    };
    let program = write_cff(&source, &parts)?;
    if !bbox_present {
        return Ok((program, glyphs));
    }
    // The bounding box over the glyphs the program now has; the operands' width is fixed, so
    // the program's layout does not change.
    let font = Font::parse(program)?;
    let mut bbox: Option<[f32; 4]> = None;
    for gid in 0..font.num_glyphs() {
        if let Some(b) = font.glyph_bounds(gid)? {
            bbox = Some(bbox.map_or([b.x_min, b.y_min, b.x_max, b.y_max], |a| {
                [
                    a[0].min(b.x_min),
                    a[1].min(b.y_min),
                    a[2].max(b.x_max),
                    a[3].max(b.y_max),
                ]
            }));
        }
    }
    let [x0, y0, x1, y1] = bbox.unwrap_or_default();
    let values = vec![
        x0.floor() as i64,
        y0.floor() as i64,
        x1.ceil() as i64,
        y1.ceil() as i64,
    ];
    if let Some(slot) = parts
        .top_values
        .iter_mut()
        .find(|(op, _)| *op == OP_FONT_BBOX)
    {
        slot.1 = values;
    }
    Ok((write_cff(&source, &parts)?, glyphs))
}

/// `gids` and the glyphs their accent compositions name, with glyph 0.
pub(crate) fn cff_closure(
    cff: &[u8],
    gids: &BTreeSet<u16>,
    seac_glyph: &dyn Fn(u8) -> Option<u16>,
) -> Result<BTreeSet<u16>> {
    let source = Source::parse(cff)?;
    let mut glyphs: Vec<u16> = std::iter::once(0)
        .chain(
            gids.iter()
                .copied()
                .filter(|&g| g != 0 && usize::from(g) < source.glyphs),
        )
        .collect();
    source.walk(&mut glyphs, seac_glyph)?;
    Ok(glyphs.into_iter().collect())
}

#[cfg(all(test, target_os = "macos"))]
mod cid_count {
    use super::{Source, entry, renumber_cff};
    use crate::font::Font;

    #[test]
    fn a_renumbered_cid_program_counts_only_the_cids_it_has() {
        // Apple SD Gothic Neo's program counts 18,662 CIDs. Renumbered to three glyphs at
        // CIDs 1 to 3 it used to keep that count, which differs from document to document with
        // the glyphs a producer's subset had.
        let data = std::fs::read("/System/Library/Fonts/AppleSDGothicNeo.ttc").expect("font");
        let font = Font::parse_face(data, 0).expect("face");
        let (program, _) = renumber_cff(
            font.cff_bytes(),
            &[10, 20, 30],
            Some(&[1, 2, 3]),
            &|_| None,
            "Test",
        )
        .expect("renumbered");
        let source = Source::parse(&program).expect("program");
        let count =
            entry(&source.top, 0x0C22).and_then(|count| count.ints.first().copied().flatten());
        assert_eq!(count, Some(4));
    }
}
