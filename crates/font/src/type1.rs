//! Type 1 font programs: PFA, PFB, and PDF `FontFile` streams, with eexec and charstring decryption.

use std::collections::{HashMap, HashSet};

use crate::charstring::NESTING;
use crate::encoding::BaseEncoding;
use crate::error::{FontError, Result};
use crate::outline::{Outline, OutlineBuilder, PathOp};
use crate::ps::{Lexer, Token};

pub(crate) const EEXEC_KEY: u16 = 55665;
pub(crate) const CHARSTRING_KEY: u16 = 4330;
pub(crate) const C1: u16 = 52845;
pub(crate) const C2: u16 = 22719;

/// Most glyphs in `/CharStrings`: glyph ids are 16-bit.
const MAX_GLYPHS: usize = 65_535;
/// Operand stack depth: the format allows 24; a few fonts overrun it.
const MAX_STACK: usize = 64;

/// Decrypts eexec or charstring data with key `r`, dropping the first `skip` plain bytes.
pub(crate) fn decrypt(data: &[u8], mut r: u16, skip: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    for &c in data {
        out.push(c ^ (r >> 8) as u8);
        r = u16::from(c)
            .wrapping_add(r)
            .wrapping_mul(C1)
            .wrapping_add(C2);
    }
    out.drain(..skip.min(out.len()));
    out
}

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

pub(crate) fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0)
}

/// Cleartext part and decrypted private part of a Type 1 program.
pub(crate) fn split_program(data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    if data.first() == Some(&0x80) {
        return split_pfb(data);
    }
    split_pfa(data)
}

/// Cleartext followed by `eexec` and the encrypted part, in binary or hex.
fn split_pfa(data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let pos = find(data, b"eexec").ok_or(FontError::Malformed("Type 1 program without eexec"))?;
    let clear = data[..pos].to_vec();
    let mut start = pos + 5;
    while data.get(start).is_some_and(|&b| is_space(b)) {
        start += 1;
    }
    let encrypted = &data[start..];
    let hex = encrypted.len() >= 4 && encrypted[..4].iter().all(|&b| is_hex(b));
    let binary = if hex {
        decode_hex(encrypted)
    } else {
        encrypted.to_vec()
    };
    Ok((clear, decrypt(&binary, EEXEC_KEY, 4)))
}

fn split_pfb(data: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut clear = Vec::new();
    let mut binary = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if data[pos] != 0x80 {
            return Err(FontError::Malformed("PFB segment marker"));
        }
        let kind = *data
            .get(pos + 1)
            .ok_or(FontError::Truncated("PFB segment header"))?;
        if kind == 3 {
            break;
        }
        let len = data
            .get(pos + 2..pos + 6)
            .ok_or(FontError::Truncated("PFB segment header"))?;
        let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
        let body = data
            .get(pos + 6..(pos + 6).saturating_add(len))
            .ok_or(FontError::Truncated("PFB segment"))?;
        match kind {
            1 if binary.is_empty() => clear.extend_from_slice(body),
            1 => {}
            2 => binary.extend_from_slice(body),
            _ => return Err(FontError::Malformed("PFB segment type")),
        }
        pos += 6 + len;
    }
    if binary.is_empty() {
        // Some PFB files keep the eexec section inside an ASCII segment.
        return split_pfa(&clear);
    }
    let hex = binary.len() >= 4 && binary[..4].iter().all(|&b| is_hex(b));
    let binary = if hex { decode_hex(&binary) } else { binary };
    Ok((clear, decrypt(&binary, EEXEC_KEY, 4)))
}

fn decode_hex(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut high: Option<u8> = None;
    for &b in data {
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ if is_space(b) => continue,
            _ => break,
        };
        match high.take() {
            Some(h) => out.push(h << 4 | v),
            None => high = Some(v),
        }
    }
    out
}

pub(crate) fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn number(tok: &Token<'_>) -> Option<f64> {
    match tok {
        Token::Int(v) => Some(*v as f64),
        Token::Real(v) => Some(*v),
        _ => None,
    }
}

/// The cleartext part of a Type 1 program: names, metrics, and the built-in encoding.
#[derive(Debug, Clone)]
pub(crate) struct Type1Header {
    pub(crate) font_name: Option<String>,
    pub(crate) family_name: Option<String>,
    pub(crate) full_name: Option<String>,
    pub(crate) weight: Option<String>,
    pub(crate) font_matrix: [f64; 6],
    pub(crate) bbox: [f64; 4],
    pub(crate) italic_angle: f64,
    pub(crate) is_fixed_pitch: bool,
    /// Built-in encoding: glyph name by code.
    pub(crate) encoding: Vec<Option<String>>,
}

/// A parsed Type 1 font.
#[derive(Debug, Clone)]
pub(crate) struct Type1 {
    pub(crate) header: Type1Header,
    glyphs: Vec<(String, Vec<u8>)>,
    by_name: HashMap<String, u16>,
    /// Subroutines by number; numbers can be sparse.
    subrs: HashMap<usize, Vec<u8>>,
}

impl Type1Header {
    /// Parses the cleartext dictionary. A PFB segment header at the start is skipped, so a
    /// file prefix works too.
    pub(crate) fn parse(clear: &[u8]) -> Type1Header {
        let clear = if clear.first() == Some(&0x80) {
            clear.get(6..).unwrap_or(&[])
        } else {
            clear
        };
        let mut h = Type1Header {
            font_name: None,
            family_name: None,
            full_name: None,
            weight: None,
            font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
            bbox: [0.0; 4],
            italic_angle: 0.0,
            is_fixed_pitch: false,
            encoding: vec![None; 256],
        };
        let mut lx = Lexer::new(clear);
        while let Some(tok) = lx.next_token() {
            if tok == Token::Word(b"eexec") {
                break;
            }
            let Token::Name(key) = tok else { continue };
            match key {
                b"FontName" => {
                    if let Some(Token::Name(n)) = lx.next_token() {
                        h.font_name = Some(String::from_utf8_lossy(n).into_owned());
                    }
                }
                b"FamilyName" | b"FullName" | b"Weight" => {
                    if let Some(Token::Str(s)) = lx.next_token() {
                        let text = Some(String::from_utf8_lossy(&s).into_owned());
                        match key {
                            b"FamilyName" => h.family_name = text,
                            b"FullName" => h.full_name = text,
                            _ => h.weight = text,
                        }
                    }
                }
                b"ItalicAngle" => {
                    if let Some(v) = lx.next_token().as_ref().and_then(number) {
                        h.italic_angle = v;
                    }
                }
                b"isFixedPitch" => {
                    h.is_fixed_pitch = lx.next_token() == Some(Token::Word(b"true"));
                }
                b"FontMatrix" | b"FontBBox" => {
                    let values = read_number_array(&mut lx);
                    if key == b"FontMatrix" {
                        if let Ok(m) = <[f64; 6]>::try_from(values.as_slice())
                            && m[0] * m[3] - m[1] * m[2] != 0.0
                        {
                            h.font_matrix = m;
                        }
                    } else if let Ok(b) = <[f64; 4]>::try_from(values.as_slice()) {
                        h.bbox = b;
                    }
                }
                b"Encoding" => h.parse_encoding(&mut lx),
                _ => {}
            }
        }
        h
    }

    fn parse_encoding(&mut self, lx: &mut Lexer<'_>) {
        match lx.next_token() {
            Some(Token::Word(b"StandardEncoding")) => {
                for code in 0..=255u8 {
                    self.encoding[usize::from(code)] =
                        BaseEncoding::Standard.glyph_name(code).map(str::to_owned);
                }
            }
            Some(Token::Int(_)) => {
                let mut recent: Vec<Token<'_>> = Vec::new();
                while let Some(tok) = lx.next_token() {
                    if tok == Token::Word(b"def") {
                        break;
                    }
                    if tok == Token::Word(b"put")
                        && let [.., Token::Word(b"dup"), Token::Int(code), Token::Name(name)] =
                            recent.as_slice()
                        && let Ok(code) = u8::try_from(*code)
                    {
                        self.encoding[usize::from(code)] =
                            Some(String::from_utf8_lossy(name).into_owned());
                    }
                    recent.push(tok);
                    if recent.len() > 3 {
                        recent.remove(0);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Type1 {
    pub(crate) fn parse(data: &[u8]) -> Result<Type1> {
        let (clear, private) = split_program(data)?;
        let mut font = Type1 {
            header: Type1Header::parse(&clear),
            glyphs: Vec::new(),
            by_name: HashMap::new(),
            subrs: HashMap::new(),
        };
        font.parse_private(&private)?;
        if font.glyphs.is_empty() {
            return Err(FontError::Missing("Type 1 CharStrings"));
        }
        Ok(font)
    }

    fn parse_private(&mut self, private: &[u8]) -> Result<()> {
        let mut lx = Lexer::new(private);
        let mut len_iv: i64 = 4;
        let mut rd_words: Vec<Vec<u8>> = vec![b"RD".to_vec(), b"-|".to_vec()];
        let mut raw_glyphs: Vec<(String, &[u8])> = Vec::new();
        let mut raw_subrs: Vec<(usize, &[u8])> = Vec::new();
        let mut recent: Vec<Token<'_>> = Vec::new();
        while let Some(tok) = lx.next_token() {
            match &tok {
                Token::Word(w) if rd_words.iter().any(|r| r.as_slice() == *w) => {
                    if let [.., prev2, Token::Int(len)] = recent.as_slice()
                        && let Ok(len) = usize::try_from(*len)
                    {
                        // One separator byte follows the RD word, then the charstring bytes.
                        lx.pos += 1;
                        let Some(bytes) = lx.raw(len) else { break };
                        match prev2 {
                            Token::Int(index) => {
                                if let Ok(i) = usize::try_from(*index) {
                                    raw_subrs.push((i, bytes));
                                }
                            }
                            Token::Name(name) => {
                                if raw_glyphs.len() >= MAX_GLYPHS {
                                    return Err(FontError::LimitExceeded("Type 1 glyph count"));
                                }
                                raw_glyphs
                                    .push((String::from_utf8_lossy(name).into_owned(), bytes));
                            }
                            _ => {}
                        }
                        recent.clear();
                        continue;
                    }
                }
                Token::Word(b"string") => {
                    // `/name {string currentfile exch readstring pop} def` defines an RD alias.
                    if let [.., Token::Name(n), Token::OpenProc] = recent.as_slice() {
                        rd_words.push(n.to_vec());
                    }
                }
                Token::Int(v) => {
                    if let [.., Token::Name(b"lenIV")] = recent.as_slice() {
                        len_iv = *v;
                    }
                }
                _ => {}
            }
            recent.push(tok);
            if recent.len() > 4 {
                recent.remove(0);
            }
        }
        let skip = |b: &[u8]| -> Vec<u8> {
            if len_iv < 0 {
                b.to_vec()
            } else {
                decrypt(b, CHARSTRING_KEY, len_iv as usize)
            }
        };
        for (i, bytes) in raw_subrs {
            self.subrs.insert(i, skip(bytes));
        }
        // .notdef goes first so that glyph 0 is the notdef glyph.
        if let Some(p) = raw_glyphs.iter().position(|(n, _)| n == ".notdef") {
            let notdef = raw_glyphs.remove(p);
            raw_glyphs.insert(0, notdef);
        }
        for (name, bytes) in raw_glyphs {
            if self.by_name.contains_key(&name) {
                continue;
            }
            self.by_name.insert(name.clone(), self.glyphs.len() as u16);
            self.glyphs.push((name, skip(bytes)));
        }
        Ok(())
    }

    pub(crate) fn num_glyphs(&self) -> u16 {
        self.glyphs.len() as u16
    }

    pub(crate) fn glyph_name(&self, gid: u16) -> Option<&str> {
        self.glyphs.get(usize::from(gid)).map(|(n, _)| n.as_str())
    }

    pub(crate) fn glyph_by_name(&self, name: &str) -> Option<u16> {
        self.by_name.get(name).copied()
    }

    /// Outline and advance width of a glyph in character space units.
    pub(crate) fn glyph(&self, gid: u16) -> Result<(Outline, f64)> {
        self.glyph_inner(gid, true)
    }

    fn glyph_inner(&self, gid: u16, allow_seac: bool) -> Result<(Outline, f64)> {
        let (_, code) = self
            .glyphs
            .get(usize::from(gid))
            .ok_or(FontError::Missing("Type 1 glyph"))?;
        let mut m = Machine {
            font: self,
            stack: Vec::new(),
            results: Vec::new(),
            x: 0.0,
            y: 0.0,
            lsb: 0.0,
            width: 0.0,
            flex: None,
            seac: None,
            calls: Vec::new(),
            frames: vec![Frame::default()],
            effects: Vec::new(),
            memo: HashMap::new(),
            held: 0,
            glyph: u32::from(gid),
            code: code.len() as u64,
            reached: HashSet::new(),
            quiet: 0,
            #[cfg(test)]
            loudest: 0.0,
        };
        m.exec(code)?;
        #[cfg(test)]
        crate::charstring::QUIETEST.with(|quietest| quietest.set(quietest.get().max(m.loudest)));
        let steps = m.frames.pop().unwrap_or_default().steps;
        // Each step draws at most two segments: a move can close the contour before it.
        let segments = steps
            .iter()
            .fold(0_u64, |sum, step| sum.saturating_add(m.segments(step)));
        pdf_host::memory::check_items(segments.saturating_mul(2), size_of::<PathOp>() as u64)
            .map_err(|_| {
                FontError::LimitExceeded("Type 1 glyph outline larger than the memory available")
            })?;
        let width = m.width;
        let mut outline = m.draw(&steps)?;
        if let Some(s) = m.seac
            && allow_seac
        {
            let gid_of = |code: f64| {
                let code = u8::try_from(code as i64).ok()?;
                self.glyph_by_name(BaseEncoding::Standard.glyph_name(code)?)
            };
            let base = gid_of(s.bchar).ok_or(FontError::Missing("seac base glyph"))?;
            let accent = gid_of(s.achar).ok_or(FontError::Missing("seac accent glyph"))?;
            let (base_outline, _) = self.glyph_inner(base, false)?;
            let (mut accent_outline, _) = self.glyph_inner(accent, false)?;
            // The accent origin sits at (adx - asb) from the composite's left sidebearing point.
            accent_outline.transform(&[1.0, 0.0, 0.0, 1.0, s.adx + m.lsb - s.asb, s.ady]);
            let mut combined = base_outline;
            combined.append(outline);
            combined.append(accent_outline);
            outline = combined;
        }
        Ok((outline, width))
    }
}

fn read_number_array(lx: &mut Lexer<'_>) -> Vec<f64> {
    let mut out = Vec::new();
    match lx.next_token() {
        Some(Token::OpenArray | Token::OpenProc) => {}
        _ => return out,
    }
    while let Some(tok) = lx.next_token() {
        match tok {
            Token::CloseArray | Token::CloseProc => break,
            t => match number(&t) {
                Some(v) => out.push(v),
                _ => break,
            },
        }
    }
    out
}

#[derive(Clone, Copy)]
struct SeacArgs {
    asb: f64,
    adx: f64,
    ady: f64,
    bchar: f64,
    achar: f64,
}

/// One thing a charstring does to the outline.
enum Step {
    Move(f64, f64),
    Line(f64, f64),
    Curve([f64; 6]),
    Close,
    /// `hsbw`, `sbw` or `setcurrentpoint` puts the pen at a place.
    Point(f64, f64),
    /// A flex's two curves, through the points it collected.
    Flex([(f64, f64); 6]),
    /// Everything the subroutine call recorded as this effect did.
    Call(usize),
}

/// The steps a charstring or subroutine records while it runs.
#[derive(Default)]
struct Frame {
    steps: Vec<Step>,
    /// Whether it drew, itself or through its calls.
    output: bool,
    /// Whether it read or set where the pen is (flex, `hsbw`, `sbw`, `setcurrentpoint`).
    placed: bool,
}

/// What a subroutine call did from the state it started in.
struct Effect {
    steps: Vec<Step>,
    /// Segments its steps draw, with those of the calls among them.
    segments: u64,
    output: bool,
    /// Where the pen was when it ran, for an effect that read or set where the pen is: it
    /// replays only from there.
    placed: Option<(u64, u64)>,
    exit: Exit,
}

/// The state a subroutine call left, and how it ended.
#[derive(Clone)]
struct Exit {
    flow: Flow,
    stack: Vec<f64>,
    results: Vec<f64>,
    flex: Option<Vec<(f64, f64)>>,
    lsb: f64,
    width: f64,
    seac: Option<SeacArgs>,
    /// How far the pen moved.
    moved: (f64, f64),
}

/// Everything a subroutine's run depends on, besides where the pen is: which one, the operand
/// stack, what `pop` would take, and the flex points being collected.
#[derive(PartialEq, Eq, Hash)]
struct Entry {
    index: usize,
    stack: Vec<u64>,
    results: Vec<u64>,
    flex: Option<Vec<(u64, u64)>>,
}

struct Machine<'a> {
    font: &'a Type1,
    stack: Vec<f64>,
    /// Values returned by the last `callothersubr`, taken by `pop` in order.
    results: Vec<f64>,
    x: f64,
    y: f64,
    lsb: f64,
    width: f64,
    flex: Option<Vec<(f64, f64)>>,
    seac: Option<SeacArgs>,
    /// The subroutines running, outermost first: calling one of them again would never end.
    calls: Vec<usize>,
    /// The steps the charstring and the subroutines running record, outermost first.
    frames: Vec<Frame>,
    effects: Vec<Effect>,
    memo: HashMap<Entry, usize>,
    /// Bytes the steps, effects and memo entries recorded so far take, which the memory
    /// available must hold.
    held: u64,
    glyph: u32,
    /// Bytes of the charstring and of every subroutine it has reached.
    code: u64,
    reached: HashSet<usize>,
    /// Operations run since the glyph last drew.
    quiet: u64,
    /// The most `quiet` came to, as a share of what it may.
    #[cfg(test)]
    loudest: f64,
}

#[derive(Clone, Copy)]
enum Flow {
    Continue,
    Return,
    End,
}

impl Machine<'_> {
    fn push(&mut self, v: f64) -> Result<()> {
        if self.stack.len() >= MAX_STACK {
            return Err(FontError::LimitExceeded("Type 1 operand stack"));
        }
        self.stack.push(v);
        Ok(())
    }

    fn pop(&mut self) -> Result<f64> {
        self.stack
            .pop()
            .ok_or(FontError::Malformed("Type 1 operand stack underflow"))
    }

    fn args<const N: usize>(&mut self) -> Result<[f64; N]> {
        if self.stack.len() < N {
            return Err(FontError::Malformed("Type 1 operand stack underflow"));
        }
        let start = self.stack.len() - N;
        let mut out = [0.0; N];
        out.copy_from_slice(&self.stack[start..]);
        self.stack.clear();
        Ok(out)
    }

    /// Counts one operation run since the glyph last drew, failing past ten per byte of the code
    /// it has reached (see [`crate::charstring`]).
    fn tick(&mut self) -> Result<()> {
        self.quiet += 1;
        let limit = self.code.saturating_mul(NESTING);
        #[cfg(test)]
        {
            self.loudest = self.loudest.max(self.quiet as f64 / limit as f64);
        }
        if self.quiet > limit {
            let error = FontError::Unproductive {
                glyph: self.glyph,
                operations: self.quiet,
                limit,
            };
            pdf_host::exhaustion::note(&error);
            return Err(error);
        }
        Ok(())
    }

    /// The glyph drew.
    fn produced(&mut self) {
        self.quiet = 0;
        if let Some(frame) = self.frames.last_mut() {
            frame.output = true;
        }
    }

    /// The run read or set where the pen is.
    fn placed(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.placed = true;
        }
    }

    /// Counts `bytes` more held, checking the memory available holds the whole each time it
    /// doubles.
    fn hold(&mut self, bytes: usize) -> Result<()> {
        let before = self.held;
        self.held = self.held.saturating_add(bytes as u64);
        if self.held.ilog2() != before.max(1).ilog2() {
            pdf_host::memory::check(self.held).map_err(|_| {
                FontError::LimitExceeded("Type 1 glyph steps beyond the memory available")
            })?;
        }
        Ok(())
    }

    /// Records a step.
    fn record(&mut self, step: Step) -> Result<()> {
        self.hold(size_of::<Step>())?;
        if let Some(frame) = self.frames.last_mut() {
            frame.steps.push(step);
        }
        Ok(())
    }

    fn draws(&mut self, step: Step) -> Result<()> {
        self.produced();
        self.record(step)
    }

    fn move_rel(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.x += dx;
        self.y += dy;
        if self.flex.is_some() {
            self.placed();
            return Ok(());
        }
        self.draws(Step::Move(dx, dy))
    }

    fn line_rel(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.x += dx;
        self.y += dy;
        self.draws(Step::Line(dx, dy))
    }

    fn curve_rel(&mut self, d: [f64; 6]) -> Result<()> {
        let c1 = (self.x + d[0], self.y + d[1]);
        let c2 = (c1.0 + d[2], c1.1 + d[3]);
        self.x = c2.0 + d[4];
        self.y = c2.1 + d[5];
        self.draws(Step::Curve(d))
    }

    /// Puts the pen at `(x, y)`.
    fn point(&mut self, x: f64, y: f64) -> Result<()> {
        self.x = x;
        self.y = y;
        self.placed();
        self.record(Step::Point(x, y))
    }

    fn segments(&self, step: &Step) -> u64 {
        match step {
            Step::Call(id) => self.effects[*id].segments,
            Step::Flex(_) => 2,
            _ => 1,
        }
    }

    fn call_subr(&mut self) -> Result<Flow> {
        let n = usize::try_from(self.pop()? as i64)
            .map_err(|_| FontError::Malformed("Type 1 subroutine index"))?;
        let font = self.font;
        let subr = font
            .subrs
            .get(&n)
            .ok_or(FontError::Malformed("Type 1 subroutine index"))?;
        let entry = Entry {
            index: n,
            stack: self.stack.iter().map(|value| value.to_bits()).collect(),
            results: self.results.iter().map(|value| value.to_bits()).collect(),
            flex: self.flex.as_ref().map(|points| {
                points
                    .iter()
                    .map(|(x, y)| (x.to_bits(), y.to_bits()))
                    .collect()
            }),
        };
        let here = (self.x.to_bits(), self.y.to_bits());
        if let Some(&id) = self.memo.get(&entry)
            && self.effects[id].placed.is_none_or(|placed| placed == here)
        {
            if self.effects[id].output {
                self.produced();
            }
            if self.effects[id].placed.is_some() {
                self.placed();
            }
            let exit = self.effects[id].exit.clone();
            self.stack = exit.stack;
            self.results = exit.results;
            self.flex = exit.flex;
            self.lsb = exit.lsb;
            self.width = exit.width;
            self.seac = exit.seac;
            self.x += exit.moved.0;
            self.y += exit.moved.1;
            self.record(Step::Call(id))?;
            return Ok(exit.flow);
        }
        if self.calls.contains(&n) {
            return Err(FontError::Malformed("Type 1 subroutine calls itself"));
        }
        pdf_host::stack::check().map_err(|_| {
            FontError::LimitExceeded("Type 1 subroutines nested deeper than the stack holds")
        })?;
        if self.reached.insert(n) {
            self.code += subr.len() as u64;
        }
        let from = (self.x, self.y);
        self.calls.push(n);
        self.frames.push(Frame::default());
        let flow = self.exec(subr);
        let Frame {
            steps,
            output,
            placed,
        } = self.frames.pop().unwrap_or_default();
        self.calls.pop();
        let flow = flow?;
        if output {
            self.produced();
        }
        if placed {
            self.placed();
        }
        let segments = steps
            .iter()
            .fold(0_u64, |sum, step| sum.saturating_add(self.segments(step)));
        // The effect's steps were held as they were recorded; its vector's spare room, its
        // exit state and the memo entry that finds it are held here.
        let flex = self.flex.as_ref().map_or(0, Vec::len);
        self.hold(
            size_of::<Effect>()
                + (steps.capacity() - steps.len()) * size_of::<Step>()
                + (self.stack.len() + self.results.len() + 2 * flex) * size_of::<f64>()
                + size_of::<(Entry, usize)>()
                + (entry.stack.capacity() + entry.results.capacity()) * size_of::<u64>()
                + entry.flex.as_ref().map_or(0, Vec::capacity) * size_of::<(u64, u64)>(),
        )?;
        let id = self.effects.len();
        self.effects.push(Effect {
            steps,
            segments,
            output,
            placed: placed.then_some(here),
            exit: Exit {
                flow,
                stack: self.stack.clone(),
                results: self.results.clone(),
                flex: self.flex.clone(),
                lsb: self.lsb,
                width: self.width,
                seac: self.seac,
                moved: (self.x - from.0, self.y - from.1),
            },
        });
        self.memo.entry(entry).or_insert(id);
        self.record(Step::Call(id))?;
        Ok(flow)
    }

    fn exec(&mut self, code: &[u8]) -> Result<Flow> {
        let mut i = 0usize;
        while i < code.len() {
            self.tick()?;
            let v = code[i];
            i += 1;
            let next = |i: &mut usize| -> Result<u8> {
                let b = *code
                    .get(*i)
                    .ok_or(FontError::Truncated("Type 1 charstring"))?;
                *i += 1;
                Ok(b)
            };
            match v {
                32..=246 => self.push(f64::from(v) - 139.0)?,
                247..=250 => {
                    let w = next(&mut i)?;
                    self.push(f64::from(v - 247) * 256.0 + f64::from(w) + 108.0)?;
                }
                251..=254 => {
                    let w = next(&mut i)?;
                    self.push(-f64::from(v - 251) * 256.0 - f64::from(w) - 108.0)?;
                }
                255 => {
                    let bytes = [next(&mut i)?, next(&mut i)?, next(&mut i)?, next(&mut i)?];
                    self.push(f64::from(i32::from_be_bytes(bytes)))?;
                }
                // hstem, vstem
                1 | 3 => self.stack.clear(),
                4 => {
                    let [dy] = self.args()?;
                    self.move_rel(0.0, dy)?;
                }
                5 => {
                    let [dx, dy] = self.args()?;
                    self.line_rel(dx, dy)?;
                }
                6 => {
                    let [dx] = self.args()?;
                    self.line_rel(dx, 0.0)?;
                }
                7 => {
                    let [dy] = self.args()?;
                    self.line_rel(0.0, dy)?;
                }
                8 => {
                    let d = self.args::<6>()?;
                    self.curve_rel(d)?;
                }
                9 => {
                    self.stack.clear();
                    self.draws(Step::Close)?;
                }
                10 => {
                    if let Flow::End = self.call_subr()? {
                        return Ok(Flow::End);
                    }
                }
                11 => return Ok(Flow::Return),
                13 => {
                    let [sbx, wx] = self.args()?;
                    self.lsb = sbx;
                    self.width = wx;
                    self.point(sbx, 0.0)?;
                }
                14 => {
                    self.stack.clear();
                    self.draws(Step::Close)?;
                    return Ok(Flow::End);
                }
                21 => {
                    let [dx, dy] = self.args()?;
                    self.move_rel(dx, dy)?;
                }
                22 => {
                    let [dx] = self.args()?;
                    self.move_rel(dx, 0.0)?;
                }
                30 => {
                    let [dy1, dx2, dy2, dx3] = self.args()?;
                    self.curve_rel([0.0, dy1, dx2, dy2, dx3, 0.0])?;
                }
                31 => {
                    let [dx1, dx2, dy2, dy3] = self.args()?;
                    self.curve_rel([dx1, 0.0, dx2, dy2, 0.0, dy3])?;
                }
                12 => {
                    let op = next(&mut i)?;
                    if let Flow::End = self.escape(op)? {
                        return Ok(Flow::End);
                    }
                }
                _ => self.stack.clear(),
            }
        }
        Ok(Flow::Continue)
    }

    fn escape(&mut self, op: u8) -> Result<Flow> {
        match op {
            // dotsection, vstem3, hstem3
            0..=2 => self.stack.clear(),
            6 => {
                let [asb, adx, ady, bchar, achar] = self.args()?;
                self.seac = Some(SeacArgs {
                    asb,
                    adx,
                    ady,
                    bchar,
                    achar,
                });
                self.draws(Step::Close)?;
                return Ok(Flow::End);
            }
            7 => {
                let [sbx, sby, wx, _wy] = self.args()?;
                self.lsb = sbx;
                self.width = wx;
                self.point(sbx, sby)?;
            }
            12 => {
                let b = self.pop()?;
                let a = self.pop()?;
                self.push(if b == 0.0 { 0.0 } else { a / b })?;
            }
            16 => self.call_other_subr()?,
            17 => {
                let v = if self.results.is_empty() {
                    0.0
                } else {
                    self.results.remove(0)
                };
                self.push(v)?;
            }
            33 => {
                let [x, y] = self.args()?;
                self.point(x, y)?;
            }
            _ => self.stack.clear(),
        }
        Ok(Flow::Continue)
    }

    fn call_other_subr(&mut self) -> Result<()> {
        let index = self.pop()? as i64;
        let n = self.pop()? as i64;
        let n = usize::try_from(n)
            .map_err(|_| FontError::Malformed("Type 1 othersubr argument count"))?;
        if n > self.stack.len() {
            return Err(FontError::Malformed("Type 1 othersubr argument count"));
        }
        let args = self.stack.split_off(self.stack.len() - n);
        self.results.clear();
        match index {
            0 => {
                let points = self.flex.take().unwrap_or_default();
                if let [_, p1, p2, p3, p4, p5, p6] = points.as_slice() {
                    self.x = p6.0;
                    self.y = p6.1;
                    self.placed();
                    self.draws(Step::Flex([*p1, *p2, *p3, *p4, *p5, *p6]))?;
                } else {
                    return Err(FontError::Malformed("Type 1 flex point count"));
                }
                self.results = vec![self.x, self.y];
            }
            1 => {
                self.placed();
                self.flex = Some(Vec::with_capacity(7));
            }
            2 => {
                self.placed();
                if let Some(points) = self.flex.as_mut()
                    && points.len() < 16
                {
                    points.push((self.x, self.y));
                }
            }
            _ => self.results = args,
        }
        Ok(())
    }

    /// Draws the recorded steps, replaying each call's effect where it was recorded.
    fn draw(&self, steps: &[Step]) -> Result<Outline> {
        let mut b = OutlineBuilder::new();
        let (mut x, mut y) = (0.0_f64, 0.0_f64);
        let mut pending = vec![steps.iter()];
        while let Some(steps) = pending.last_mut() {
            let Some(step) = steps.next() else {
                pending.pop();
                continue;
            };
            match step {
                Step::Move(dx, dy) => {
                    x += dx;
                    y += dy;
                    b.move_to(x as f32, y as f32)?;
                }
                Step::Line(dx, dy) => {
                    x += dx;
                    y += dy;
                    b.line_to(x as f32, y as f32)?;
                }
                Step::Curve(d) => {
                    let c1 = (x + d[0], y + d[1]);
                    let c2 = (c1.0 + d[2], c1.1 + d[3]);
                    x = c2.0 + d[4];
                    y = c2.1 + d[5];
                    b.curve_to(
                        (c1.0 as f32, c1.1 as f32),
                        (c2.0 as f32, c2.1 as f32),
                        x as f32,
                        y as f32,
                    )?;
                }
                Step::Close => b.close()?,
                Step::Point(px, py) => (x, y) = (*px, *py),
                Step::Flex([p1, p2, p3, p4, p5, p6]) => {
                    let c = |p: &(f64, f64)| (p.0 as f32, p.1 as f32);
                    b.curve_to(c(p1), c(p2), p3.0 as f32, p3.1 as f32)?;
                    b.curve_to(c(p4), c(p5), p6.0 as f32, p6.1 as f32)?;
                    (x, y) = *p6;
                }
                // A call that draws nothing and puts the pen nowhere costs nothing to replay.
                Step::Call(id)
                    if self.effects[*id].segments > 0 || self.effects[*id].placed.is_some() =>
                {
                    pending.push(self.effects[*id].steps.iter());
                }
                Step::Call(id) => {
                    let (dx, dy) = self.effects[*id].exit.moved;
                    x += dx;
                    y += dy;
                }
            }
        }
        b.finish()
    }
}
