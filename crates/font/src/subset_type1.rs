//! Type 1 subsets. [`subset_type1`] keeps the cleartext part as it is and, in the private
//! part, every subroutine but only the CharStrings of `.notdef`, the requested glyphs and the
//! base and accent glyphs their `seac` composites name, encrypted again. [`renumber_type1`]
//! writes those CharStrings alone, in the order asked, with the subroutines they call.

use std::collections::BTreeSet;
use std::ops::Range;

use crate::BaseEncoding;
use crate::error::{FontError, Result};
use crate::font::Font;
use crate::type1::{C1, C2, CHARSTRING_KEY, EEXEC_KEY, decrypt, find, is_space, split_program};

/// A Type 1 program laid out as a PDF `FontFile` stream holds it.
pub(crate) struct Type1Program {
    pub(crate) data: Vec<u8>,
    /// `Length1` to `Length3`: the cleartext part, the binary eexec part and the trailer.
    pub(crate) lengths: [usize; 3],
}

/// One `/name len RD <charstring> ND` entry of the CharStrings dictionary.
struct Entry<'a> {
    name: &'a [u8],
    /// The entry in the decrypted private part.
    span: Range<usize>,
    charstring: &'a [u8],
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn skip_space(&mut self) {
        while self.data.get(self.pos).is_some_and(|&b| is_space(b)) {
            self.pos += 1;
        }
    }

    /// The next whitespace-delimited word; empty at the end of the data.
    fn word(&mut self) -> &'a [u8] {
        self.skip_space();
        let start = self.pos;
        while self.data.get(self.pos).is_some_and(|&b| !is_space(b)) {
            self.pos += 1;
        }
        &self.data[start..self.pos]
    }

    fn number(&mut self) -> Option<i64> {
        std::str::from_utf8(self.word()).ok()?.parse().ok()
    }
}

/// The subset of the PFA or PFB `program` that draws the glyphs `names`.
pub(crate) fn subset_type1(program: &[u8], names: &[&str]) -> Result<Type1Program> {
    let (mut clear, private) = split_program(program)?;
    // PFA splitting stops before `eexec` and PFB keeps it: end the part with it either way.
    while clear.last().is_some_and(|&b| is_space(b)) {
        clear.pop();
    }
    if !clear.ends_with(b"eexec") {
        clear.extend_from_slice(b" eexec");
    }
    clear.push(b'\n');
    // Decryption runs on past the encrypted part into the trailer's zeros.
    let private = match rfind(&private, b"closefile") {
        Some(at) => &private[..at + b"closefile".len()],
        None => &private[..],
    };
    let len_iv = find(private, b"/lenIV")
        .and_then(|at| {
            Cursor {
                data: private,
                pos: at + b"/lenIV".len(),
            }
            .number()
        })
        .unwrap_or(4);
    let CharStrings {
        count,
        first,
        end,
        entries,
    } = charstring_entries(private)?;

    let mut keep: BTreeSet<&[u8]> = names.iter().map(|name| name.as_bytes()).collect();
    keep.insert(b".notdef");
    for entry in entries
        .iter()
        .filter(|entry| names.iter().any(|name| name.as_bytes() == entry.name))
    {
        let code = if len_iv < 0 {
            entry.charstring.to_vec()
        } else {
            decrypt(entry.charstring, CHARSTRING_KEY, len_iv as usize)
        };
        for component in seac(&code).into_iter().flatten() {
            if let Some(name) = BaseEncoding::Standard.glyph_name(component) {
                keep.insert(name.as_bytes());
            }
        }
    }
    let mut seen = BTreeSet::new();
    let kept: Vec<&Entry<'_>> = entries
        .iter()
        .filter(|entry| keep.contains(entry.name) && seen.insert(entry.name))
        .collect();

    let mut plain = Vec::with_capacity(private.len());
    plain.extend_from_slice(&private[..count.start]);
    plain.extend_from_slice(kept.len().to_string().as_bytes());
    plain.extend_from_slice(&private[count.end..first]);
    for entry in &kept {
        plain.push(b'\n');
        plain.extend_from_slice(&private[entry.span.clone()]);
    }
    plain.push(b'\n');
    plain.extend_from_slice(&private[end..]);
    plain.push(b'\n');
    let encrypted = eexec(&plain);
    let mut trailer = Vec::with_capacity(8 * 65 + 12);
    for _ in 0..8 {
        trailer.extend_from_slice(&[b'0'; 64]);
        trailer.push(b'\n');
    }
    trailer.extend_from_slice(b"cleartomark\n");
    let lengths = [clear.len(), encrypted.len(), trailer.len()];
    let mut data = clear;
    data.extend(encrypted);
    data.extend(trailer);
    Ok(Type1Program { data, lengths })
}

/// `program` without the `dup <code> /<name> put` entries of its cleartext encoding that
/// name one of `names`.
pub(crate) fn forget_type1_encoding(
    program: Type1Program,
    names: &BTreeSet<String>,
) -> Type1Program {
    let [clear_len, binary, trailer] = program.lengths;
    let clear = &program.data[..clear_len];
    let mut kept = Vec::with_capacity(clear.len());
    let mut copied = 0;
    let mut cursor = Cursor {
        data: clear,
        pos: 0,
    };
    loop {
        cursor.skip_space();
        let start = cursor.pos;
        let word = cursor.word();
        if word.is_empty() {
            break;
        }
        if word != b"dup" {
            continue;
        }
        let after = cursor.pos;
        let code = cursor.number();
        let name = cursor.word().strip_prefix(b"/");
        let named = cursor.word() == b"put"
            && code.is_some()
            && name
                .and_then(|name| std::str::from_utf8(name).ok())
                .is_some_and(|name| names.contains(name));
        if named {
            kept.extend_from_slice(&clear[copied..start]);
            copied = cursor.pos;
        } else {
            cursor.pos = after;
        }
    }
    kept.extend_from_slice(&clear[copied..]);
    let lengths = [kept.len(), binary, trailer];
    kept.extend_from_slice(&program.data[clear_len..]);
    Type1Program {
        data: kept,
        lengths,
    }
}

fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len())
        .rposition(|window| window == needle)
}

/// The StandardEncoding codes of the base and accent glyphs a decrypted charstring's
/// `seac` names.
fn seac(code: &[u8]) -> Option<[u8; 2]> {
    let mut stack: Vec<f64> = Vec::new();
    let mut i = 0;
    while let Some(&v) = code.get(i) {
        match v {
            32..=246 => {
                stack.push(f64::from(v) - 139.0);
                i += 1;
            }
            247..=250 => {
                stack.push((f64::from(v) - 247.0) * 256.0 + f64::from(*code.get(i + 1)?) + 108.0);
                i += 2;
            }
            251..=254 => {
                stack.push(-(f64::from(v) - 251.0) * 256.0 - f64::from(*code.get(i + 1)?) - 108.0);
                i += 2;
            }
            255 => {
                let b = code.get(i + 1..i + 5)?;
                stack.push(f64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])));
                i += 5;
            }
            12 if code.get(i + 1) == Some(&6) => {
                let n = stack.len();
                return (n >= 2).then(|| [stack[n - 2] as u8, stack[n - 1] as u8]);
            }
            12 => {
                stack.clear();
                i += 2;
            }
            _ => {
                stack.clear();
                i += 1;
            }
        }
    }
    None
}

/// eexec encryption with four lead bytes whose cipher is not all hex digits, so every
/// reader takes the part as binary.
fn eexec(plain: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for lead in 0..=u8::MAX {
        out = encrypt(&[&[lead; 4][..], plain].concat(), EEXEC_KEY);
        if !out[..4].iter().all(u8::is_ascii_hexdigit) {
            break;
        }
    }
    out
}

fn encrypt(plain: &[u8], mut r: u16) -> Vec<u8> {
    plain
        .iter()
        .map(|&p| {
            let c = p ^ (r >> 8) as u8;
            r = u16::from(c)
                .wrapping_add(r)
                .wrapping_mul(C1)
                .wrapping_add(C2);
            c
        })
        .collect()
}

/// The CharStrings dictionary of a decrypted private part: where its count's bytes are, where
/// its entries start and end, and the entries.
struct CharStrings<'a> {
    count: Range<usize>,
    first: usize,
    end: usize,
    entries: Vec<Entry<'a>>,
}

fn charstring_entries(private: &[u8]) -> Result<CharStrings<'_>> {
    let start = find(private, b"/CharStrings").ok_or(FontError::Missing("Type 1 CharStrings"))?;
    let mut cursor = Cursor {
        data: private,
        pos: start + b"/CharStrings".len(),
    };
    cursor.skip_space();
    let count_at = cursor.pos;
    cursor
        .number()
        .ok_or(FontError::Malformed("Type 1 CharStrings count"))?;
    let count = count_at..cursor.pos;
    loop {
        match cursor.word() {
            b"begin" => break,
            b"" => return Err(FontError::Malformed("Type 1 CharStrings dictionary")),
            _ => {}
        }
    }
    let first = cursor.pos;
    let mut entries = Vec::new();
    let end = loop {
        cursor.skip_space();
        let at = cursor.pos;
        // `end` closes the dictionary.
        let Some(name) = cursor.word().strip_prefix(b"/") else {
            break at;
        };
        let len = cursor
            .number()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(FontError::Malformed("Type 1 charstring length"))?;
        // The RD word, then one separator byte before the charstring.
        cursor.word();
        let body = cursor.pos + 1;
        let charstring = private
            .get(body..)
            .and_then(|rest| rest.get(..len))
            .ok_or(FontError::Truncated("Type 1 charstring"))?;
        cursor.pos = body + len;
        if cursor.word() == b"noaccess" {
            cursor.word();
        }
        entries.push(Entry {
            name,
            span: at..cursor.pos,
            charstring,
        });
    };
    Ok(CharStrings {
        count,
        first,
        end,
        entries,
    })
}

/// One `dup <index> len RD <charstring> NP` entry of the Subrs array.
struct Subr {
    index: usize,
    /// The length's and the charstring's bytes in the decrypted private part.
    len: Range<usize>,
    body: Range<usize>,
}

/// The Subrs entries of a decrypted private part.
fn subrs(private: &[u8]) -> Vec<Subr> {
    let Some(start) = find(private, b"/Subrs") else {
        return Vec::new();
    };
    let mut cursor = Cursor {
        data: private,
        pos: start + b"/Subrs".len(),
    };
    // `/Subrs <count> array`
    cursor.number();
    cursor.word();
    let mut out = Vec::new();
    loop {
        cursor.skip_space();
        if cursor.word() != b"dup" {
            break;
        }
        let (Some(index), len_start) = (cursor.number(), {
            cursor.skip_space();
            cursor.pos
        }) else {
            break;
        };
        let Some(len) = cursor.number().and_then(|n| usize::try_from(n).ok()) else {
            break;
        };
        let len_end = cursor.pos;
        // The RD word, then one separator byte before the charstring.
        cursor.word();
        let body = cursor.pos + 1;
        if body + len > private.len() {
            break;
        }
        cursor.pos = body + len;
        // `NP`, `|` or `noaccess put`.
        if cursor.word() == b"noaccess" {
            cursor.word();
        }
        let Ok(index) = usize::try_from(index) else {
            break;
        };
        out.push(Subr {
            index,
            len: len_start..len_end,
            body: body..body + len,
        });
    }
    out
}

/// The subroutines a decrypted Type 1 charstring reaches, added to `used` along with those
/// they reach. `None` when a subroutine number cannot be known.
fn walk_subrs(code: &[u8], subrs: &[Option<Vec<u8>>], used: &mut BTreeSet<usize>) -> Option<()> {
    // Subroutines may call subroutines; a chain that leads back to itself is followed once.
    let mut stack: Vec<f64> = Vec::new();
    let mut ps: Vec<f64> = Vec::new();
    let mut i = 0;
    while let Some(&v) = code.get(i) {
        match v {
            32..=246 => {
                stack.push(f64::from(v) - 139.0);
                i += 1;
            }
            247..=250 => {
                stack.push((f64::from(v) - 247.0) * 256.0 + f64::from(*code.get(i + 1)?) + 108.0);
                i += 2;
            }
            251..=254 => {
                stack.push(-(f64::from(v) - 251.0) * 256.0 - f64::from(*code.get(i + 1)?) - 108.0);
                i += 2;
            }
            255 => {
                let b = code.get(i + 1..i + 5)?;
                stack.push(f64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])));
                i += 5;
            }
            // callsubr
            10 => {
                let n = stack.pop()?;
                if n.fract() != 0.0 || n < 0.0 {
                    return None;
                }
                let n = n as usize;
                let body = subrs.get(n)?.as_ref()?;
                if used.insert(n) {
                    walk_subrs(body, subrs, used)?;
                }
                i += 1;
            }
            // return
            11 => return Some(()),
            12 => {
                match *code.get(i + 1)? {
                    // div
                    12 => {
                        let b = stack.pop()?;
                        let a = stack.pop()?;
                        stack.push(a / b);
                    }
                    // callothersubr: its arguments go to the PostScript stack, from which `pop`
                    // takes them back; hint replacement (othersubr 3) so hands a subroutine
                    // number to the `callsubr` after it.
                    16 => {
                        let _othersubr = stack.pop()?;
                        let n = stack.pop()?;
                        let n = usize::try_from(n as i64).ok()?;
                        let at = stack.len().checked_sub(n)?;
                        ps.extend(stack.drain(at..));
                    }
                    // pop
                    17 => stack.push(ps.pop().unwrap_or(f64::NAN)),
                    // seac and the other operators end the operands they take.
                    _ => stack.clear(),
                }
                i += 2;
            }
            _ => {
                stack.clear();
                i += 1;
            }
        }
    }
    Some(())
}

/// The Type 1 program `program` rebuilt with the CharStrings of `.notdef`, of `names` in their
/// order and of the base and accent glyphs their `seac` composites name, and nothing else of
/// the other glyphs: subroutines only they reach become a bare `return` (0 to 3 stay, for
/// flex and hint replacement), the built-in encoding becomes StandardEncoding, the unique ids
/// that tie a program to its source go, the bounding box covers the kept glyphs and the font
/// takes the name `name`. Returns the program and the glyph names in their new order.
pub(crate) fn renumber_type1(
    program: &[u8],
    names: &[&str],
    name: &str,
) -> Result<(Type1Program, Vec<String>)> {
    let (clear, private) = split_program(program)?;
    let private = match rfind(&private, b"closefile") {
        Some(at) => private[..at + b"closefile".len()].to_vec(),
        None => private,
    };
    let len_iv = find(&private, b"/lenIV")
        .and_then(|at| {
            Cursor {
                data: &private,
                pos: at + b"/lenIV".len(),
            }
            .number()
        })
        .unwrap_or(4);
    let decrypted = |bytes: &[u8]| {
        if len_iv < 0 {
            bytes.to_vec()
        } else {
            decrypt(bytes, CHARSTRING_KEY, len_iv as usize)
        }
    };
    let CharStrings {
        count,
        first,
        end,
        entries,
    } = charstring_entries(&private)?;
    let by_name = |wanted: &[u8]| entries.iter().find(|entry| entry.name == wanted);

    let mut order: Vec<&[u8]> = vec![b".notdef"];
    for name in names {
        let name = name.as_bytes();
        if order.contains(&name) {
            return Err(FontError::Malformed("glyph asked for twice"));
        }
        by_name(name).ok_or(FontError::Missing("Type 1 glyph"))?;
        order.push(name);
    }
    let mut next = 0;
    while next < order.len() {
        if let Some(entry) = by_name(order[next]) {
            for component in seac(&decrypted(entry.charstring)).into_iter().flatten() {
                if let Some(component) = BaseEncoding::Standard.glyph_name(component)
                    && by_name(component.as_bytes()).is_some()
                    && !order.contains(&component.as_bytes())
                {
                    order.push(component.as_bytes());
                }
            }
        }
        next += 1;
    }
    let kept: Vec<&Entry<'_>> = order.iter().filter_map(|name| by_name(name)).collect();

    // The subroutines the kept glyphs reach.
    let entries_of_subrs = subrs(&private);
    let mut bodies: Vec<Option<Vec<u8>>> = Vec::new();
    for subr in &entries_of_subrs {
        if bodies.len() <= subr.index {
            bodies.resize(subr.index + 1, None);
        }
        bodies[subr.index] = Some(decrypted(&private[subr.body.clone()]));
    }
    let mut used: BTreeSet<usize> = (0..4).collect();
    let known = kept
        .iter()
        .all(|entry| walk_subrs(&decrypted(entry.charstring), &bodies, &mut used).is_some());

    let mut lead = vec![0u8; usize::try_from(len_iv.max(0)).unwrap_or(0)];
    lead.push(11);
    let empty = if len_iv < 0 {
        vec![11]
    } else {
        encrypt(&lead, CHARSTRING_KEY)
    };
    let mut plain = Vec::with_capacity(private.len());
    let mut copied = 0;
    for subr in entries_of_subrs
        .iter()
        .filter(|subr| known && !used.contains(&subr.index))
    {
        plain.extend_from_slice(&private[copied..subr.len.start]);
        plain.extend_from_slice(empty.len().to_string().as_bytes());
        plain.extend_from_slice(&private[subr.len.end..subr.body.start]);
        plain.extend_from_slice(&empty);
        copied = subr.body.end;
    }
    plain.extend_from_slice(&private[copied..count.start]);
    plain.extend_from_slice(kept.len().to_string().as_bytes());
    plain.extend_from_slice(&private[count.end..first]);
    for entry in &kept {
        plain.push(b'\n');
        plain.extend_from_slice(&private[entry.span.clone()]);
    }
    plain.push(b'\n');
    plain.extend_from_slice(&private[end..]);
    plain.push(b'\n');
    let plain = without_definitions(&plain, &[b"/UniqueID".as_slice(), b"/XUID"]);

    let mut clear = without_definitions(&clear, &[b"/UniqueID".as_slice(), b"/XUID"]);
    clear = with_definition(&clear, b"/Encoding", b"StandardEncoding");
    clear = with_definition(&clear, b"/FontName", format!("/{name}").as_bytes());
    while clear.last().is_some_and(|&b| is_space(b)) {
        clear.pop();
    }
    if !clear.ends_with(b"eexec") {
        clear.extend_from_slice(b" eexec");
    }
    clear.push(b'\n');
    let assemble = |clear: &[u8]| {
        let encrypted = eexec(&plain);
        let mut trailer = Vec::with_capacity(8 * 65 + 12);
        for _ in 0..8 {
            trailer.extend_from_slice(&[b'0'; 64]);
            trailer.push(b'\n');
        }
        trailer.extend_from_slice(b"cleartomark\n");
        let lengths = [clear.len(), encrypted.len(), trailer.len()];
        let mut data = clear.to_vec();
        data.extend(encrypted);
        data.extend(trailer);
        Type1Program { data, lengths }
    };
    let built = assemble(&clear);
    // The bounding box over the glyphs the program now has.
    let font = Font::parse(built.data.clone())?;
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
    let bbox = format!(
        "{{{} {} {} {}}} readonly",
        x0.floor() as i64,
        y0.floor() as i64,
        x1.ceil() as i64,
        y1.ceil() as i64
    );
    let clear = with_definition(&clear, b"/FontBBox", bbox.as_bytes());
    let names = kept
        .iter()
        .map(|entry| String::from_utf8_lossy(entry.name).into_owned())
        .collect();
    Ok((assemble(&clear), names))
}

/// `names` and the base and accent glyphs their `seac` composites name.
pub(crate) fn type1_closure(program: &[u8], names: &[String]) -> Result<Vec<String>> {
    let (_, private) = split_program(program)?;
    let len_iv = find(&private, b"/lenIV")
        .and_then(|at| {
            Cursor {
                data: &private,
                pos: at + b"/lenIV".len(),
            }
            .number()
        })
        .unwrap_or(4);
    let entries = charstring_entries(&private)?.entries;
    let mut out: Vec<String> = names.to_vec();
    for entry in entries
        .iter()
        .filter(|entry| names.iter().any(|name| name.as_bytes() == entry.name))
    {
        let code = if len_iv < 0 {
            entry.charstring.to_vec()
        } else {
            decrypt(entry.charstring, CHARSTRING_KEY, len_iv as usize)
        };
        for component in seac(&code).into_iter().flatten() {
            if let Some(name) = BaseEncoding::Standard.glyph_name(component)
                && !out.iter().any(|kept| kept == name)
            {
                out.push(name.to_string());
            }
        }
    }
    Ok(out)
}

/// `data` without each `<key> … def` definition of the keys in `keys`.
fn without_definitions(data: &[u8], keys: &[&[u8]]) -> Vec<u8> {
    let mut out = data.to_vec();
    for key in keys {
        while let Some((start, end)) = definition(&out, key) {
            out.drain(start..end);
        }
    }
    out
}

/// `data` with the value of its `<key> … def` definition replaced by `value`.
fn with_definition(data: &[u8], key: &[u8], value: &[u8]) -> Vec<u8> {
    let Some((start, end)) = definition(data, key) else {
        return data.to_vec();
    };
    let mut out = data[..start].to_vec();
    out.extend_from_slice(key);
    out.push(b' ');
    out.extend_from_slice(value);
    out.extend_from_slice(b" def");
    out.extend_from_slice(&data[end..]);
    out
}

/// The bytes of the first `<key> … def` definition in `data`, from the key to the end of its
/// `def`.
fn definition(data: &[u8], key: &[u8]) -> Option<(usize, usize)> {
    let mut from = 0;
    let start = loop {
        let at = from + find(&data[from..], key)?;
        // The key itself, not a longer name it begins.
        let after = data.get(at + key.len()).copied();
        if after.is_none_or(|b| is_space(b) || b"[{(/".contains(&b)) {
            break at;
        }
        from = at + key.len();
    };
    let mut cursor = Cursor {
        data,
        pos: start + key.len(),
    };
    loop {
        let word = cursor.word();
        if word.is_empty() {
            return None;
        }
        if word == b"def" {
            return Some((start, cursor.pos));
        }
    }
}
