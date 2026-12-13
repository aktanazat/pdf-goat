//! Type 2 charstring interpreter (CFF), producing cubic outlines.
//!
//! A glyph runs in two passes. The first records what it draws as steps, and records each
//! subroutine call once for each state it starts from: run again from the same state, a
//! subroutine draws the same and leaves the same state, so the second call replays the first.
//! Subroutines that call each other twice over cost one run per state, not one per call, and
//! the outline's size is known before any of it is drawn. The second pass draws it, if the
//! memory available holds it.
//!
//! Subroutines that never repeat a state (each adds to a counter, or declares a stem hint,
//! before it calls the next twice) defeat that, so a glyph also stops when it runs more
//! operations since it last drew than ten times the bytes of the charstring and every
//! subroutine it has reached: Type 2
//! nests subroutines ten deep (Adobe TN5177, appendix B), so a program that draws runs every
//! byte at every depth the format allows and has drawn by then; past that it repeats itself and
//! draws nothing. The ten is not enforced as a depth: fonts that nest deeper still draw. Hints
//! draw nothing, so they do not count as drawing. The steps, the effects and the states
//! remembered grow, at their size in memory, while the memory available holds them.

use std::collections::{HashMap, HashSet};

use crate::cff::Index;
use crate::error::{FontError, Result};
use crate::outline::{Outline, OutlineBuilder, PathOp};

/// Type 2 operand stack limit.
const MAX_STACK: usize = 48;

pub(crate) struct Type2Context<'a> {
    pub(crate) cff: &'a [u8],
    pub(crate) global_subrs: &'a Index,
    pub(crate) local_subrs: Option<&'a Index>,
}

/// Accent composition requested by an `endchar` with four arguments.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seac {
    pub(crate) adx: f64,
    pub(crate) ady: f64,
    pub(crate) base_code: u8,
    pub(crate) accent_code: u8,
}

pub(crate) struct Type2Output {
    pub(crate) outline: Outline,
    /// Width argument relative to nominalWidthX, when the charstring gave one.
    pub(crate) width: Option<f64>,
    pub(crate) seac: Option<Seac>,
}

#[cfg(test)]
thread_local! {
    /// The most operations any glyph ran without drawing, as a share of what it may, for
    /// measuring how far real fonts stay from the bound.
    pub(crate) static QUIETEST: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// What a glyph may run since it last drew, per byte of code it reached: the depth
/// Type 1 and Type 2 nest subroutines to.
pub(crate) const NESTING: u64 = 10;

pub(crate) fn subr_bias(count: u32) -> i64 {
    if count < 1240 {
        107
    } else if count < 33900 {
        1131
    } else {
        32768
    }
}

/// Runs glyph `glyph`'s `charstring`.
pub(crate) fn run_type2(
    ctx: &Type2Context<'_>,
    charstring: &[u8],
    glyph: u32,
) -> Result<Type2Output> {
    let mut m = Machine {
        ctx,
        stack: Vec::with_capacity(MAX_STACK),
        transient: [0.0; 32],
        stems: 0,
        width: None,
        width_done: false,
        seac: None,
        calls: Vec::new(),
        seed: 0x2545_F491,
        frames: vec![Frame::default()],
        effects: Vec::new(),
        memo: HashMap::new(),
        held: 0,
        glyph,
        code: charstring.len() as u64,
        reached: HashSet::new(),
        quiet: 0,
        #[cfg(test)]
        loudest: 0.0,
    };
    m.exec(charstring)?;
    let steps = m.frames.pop().unwrap_or_default().steps;
    // Each step draws at most two segments: a move can close the contour before it.
    let segments = steps
        .iter()
        .fold(0_u64, |sum, step| sum.saturating_add(m.segments(step)));
    pdf_host::memory::check_items(segments.saturating_mul(2), size_of::<PathOp>() as u64).map_err(
        |_| FontError::LimitExceeded("Type 2 glyph outline larger than the memory available"),
    )?;
    #[cfg(test)]
    QUIETEST.with(|quietest| quietest.set(quietest.get().max(m.loudest)));
    Ok(Type2Output {
        outline: m.draw(&steps)?,
        width: m.width,
        seac: m.seac,
    })
}

#[derive(Clone, Copy)]
enum Flow {
    Continue,
    Return,
    End,
}

/// One thing a charstring does to the outline, relative to where the pen is.
enum Step {
    Move(f64, f64),
    Line(f64, f64),
    Curve([f64; 6]),
    Close,
    /// Everything the subroutine call recorded as this effect did.
    Call(usize),
}

/// The steps a charstring or subroutine records while it runs.
#[derive(Default)]
struct Frame {
    steps: Vec<Step>,
    /// Whether it drew, itself or through its calls.
    output: bool,
}

/// What a subroutine call did from the state it started in.
struct Effect {
    steps: Vec<Step>,
    /// Segments its steps draw, with those of the calls among them.
    segments: u64,
    /// Whether it drew.
    output: bool,
    exit: Exit,
}

/// The state a subroutine call left, and how it ended.
#[derive(Clone)]
struct Exit {
    flow: Flow,
    stack: Vec<f64>,
    transient: [f64; 32],
    stems: usize,
    width: Option<f64>,
    width_done: bool,
    seac: Option<Seac>,
    seed: u32,
}

/// Everything a subroutine's run depends on: which one, and the state it starts from.
#[derive(PartialEq, Eq, Hash)]
struct Entry {
    global: bool,
    index: u32,
    stack: Vec<u64>,
    /// The transient array, `None` while every slot holds zero.
    transient: Option<Box<[u64; 32]>>,
    stems: usize,
    width_done: bool,
    seed: u32,
}

struct Machine<'a, 'c> {
    ctx: &'a Type2Context<'c>,
    stack: Vec<f64>,
    transient: [f64; 32],
    stems: usize,
    width: Option<f64>,
    width_done: bool,
    seac: Option<Seac>,
    /// The subroutines running, outermost first: calling one of them again would never end.
    calls: Vec<(bool, u32)>,
    seed: u32,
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
    reached: HashSet<(bool, u32)>,
    /// Operations run since the glyph last drew.
    quiet: u64,
    /// The most `quiet` came to, as a share of what it may.
    #[cfg(test)]
    loudest: f64,
}

fn byte(code: &[u8], i: &mut usize) -> Result<u8> {
    let b = *code
        .get(*i)
        .ok_or(FontError::Truncated("Type 2 charstring"))?;
    *i += 1;
    Ok(b)
}

impl Machine<'_, '_> {
    fn push(&mut self, v: f64) -> Result<()> {
        if self.stack.len() >= MAX_STACK {
            return Err(FontError::LimitExceeded("Type 2 operand stack"));
        }
        self.stack.push(v);
        Ok(())
    }

    fn pop(&mut self) -> Result<f64> {
        self.stack
            .pop()
            .ok_or(FontError::Malformed("Type 2 operand stack underflow"))
    }

    /// Takes the optional leading width operand before the first stack-clearing operator.
    fn take_width(&mut self, has_extra: bool) {
        if !self.width_done {
            self.width_done = true;
            if has_extra && !self.stack.is_empty() {
                self.width = Some(self.stack.remove(0));
            }
        }
    }

    /// Counts one operation run since the glyph last drew, failing past ten per byte of the code
    /// it has reached.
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

    /// Counts `bytes` more held, checking the memory available holds the whole each time it
    /// doubles.
    fn hold(&mut self, bytes: usize) -> Result<()> {
        let before = self.held;
        self.held = self.held.saturating_add(bytes as u64);
        if self.held.ilog2() != before.max(1).ilog2() {
            pdf_host::memory::check(self.held).map_err(|_| {
                FontError::LimitExceeded("Type 2 glyph steps beyond the memory available")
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

    /// Records a step that draws.
    fn draws(&mut self, step: Step) -> Result<()> {
        self.produced();
        self.record(step)
    }

    fn move_rel(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.draws(Step::Move(dx, dy))
    }

    fn line_rel(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.draws(Step::Line(dx, dy))
    }

    fn curve_rel(&mut self, d: [f64; 6]) -> Result<()> {
        self.draws(Step::Curve(d))
    }

    fn segments(&self, step: &Step) -> u64 {
        match step {
            Step::Call(id) => self.effects[*id].segments,
            _ => 1,
        }
    }

    fn entry(&self, global: bool, index: u32) -> Entry {
        Entry {
            global,
            index,
            stack: self.stack.iter().map(|value| value.to_bits()).collect(),
            transient: self
                .transient
                .iter()
                .any(|value| value.to_bits() != 0)
                .then(|| Box::new(self.transient.map(f64::to_bits))),
            stems: self.stems,
            width_done: self.width_done,
            seed: self.seed,
        }
    }

    fn call_subr(&mut self, global: bool) -> Result<Flow> {
        let index = if global {
            Some(self.ctx.global_subrs)
        } else {
            self.ctx.local_subrs
        };
        let index = index.ok_or(FontError::Missing("Type 2 local subroutines"))?;
        let n = self.pop()? as i64 + subr_bias(index.count());
        let n = u32::try_from(n).map_err(|_| FontError::Malformed("Type 2 subroutine index"))?;
        let entry = self.entry(global, n);
        if let Some(&id) = self.memo.get(&entry) {
            if self.effects[id].output {
                self.produced();
            }
            let exit = self.effects[id].exit.clone();
            self.stack = exit.stack;
            self.transient = exit.transient;
            self.stems = exit.stems;
            self.width = exit.width;
            self.width_done = exit.width_done;
            self.seac = exit.seac;
            self.seed = exit.seed;
            self.record(Step::Call(id))?;
            return Ok(exit.flow);
        }
        if self.calls.contains(&(global, n)) {
            return Err(FontError::Malformed("Type 2 subroutine calls itself"));
        }
        pdf_host::stack::check().map_err(|_| {
            FontError::LimitExceeded("Type 2 subroutines nested deeper than the stack holds")
        })?;
        let subr = index
            .get(self.ctx.cff, n)
            .ok_or(FontError::Malformed("Type 2 subroutine index"))?;
        if self.reached.insert((global, n)) {
            self.code += subr.len() as u64;
        }
        self.calls.push((global, n));
        self.frames.push(Frame::default());
        let flow = self.exec(subr);
        let Frame { steps, output } = self.frames.pop().unwrap_or_default();
        self.calls.pop();
        let flow = flow?;
        if output {
            self.produced();
        }
        let segments = steps
            .iter()
            .fold(0_u64, |sum, step| sum.saturating_add(self.segments(step)));
        // The effect's steps were held as they were recorded; its vector's spare room, its
        // exit state and the memo entry that finds it are held here.
        self.hold(
            size_of::<Effect>()
                + (steps.capacity() - steps.len()) * size_of::<Step>()
                + self.stack.len() * size_of::<f64>()
                + size_of::<(Entry, usize)>()
                + entry.stack.capacity() * size_of::<u64>()
                + entry
                    .transient
                    .as_ref()
                    .map_or(0, |_| size_of::<[u64; 32]>()),
        )?;
        let id = self.effects.len();
        self.effects.push(Effect {
            steps,
            segments,
            output,
            exit: Exit {
                flow,
                stack: self.stack.clone(),
                transient: self.transient,
                stems: self.stems,
                width: self.width,
                width_done: self.width_done,
                seac: self.seac,
                seed: self.seed,
            },
        });
        self.memo.insert(entry, id);
        self.record(Step::Call(id))?;
        Ok(flow)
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
                // A call that draws nothing costs nothing to replay, however many calls it made.
                Step::Call(id) if self.effects[*id].segments > 0 => {
                    pending.push(self.effects[*id].steps.iter());
                }
                Step::Call(_) => {}
            }
        }
        b.finish()
    }

    fn exec(&mut self, code: &[u8]) -> Result<Flow> {
        let mut i = 0usize;
        while i < code.len() {
            self.tick()?;
            let b0 = code[i];
            i += 1;
            match b0 {
                32..=246 => self.push(f64::from(b0) - 139.0)?,
                247..=250 => {
                    let b1 = byte(code, &mut i)?;
                    self.push(f64::from(b0 - 247) * 256.0 + f64::from(b1) + 108.0)?;
                }
                251..=254 => {
                    let b1 = byte(code, &mut i)?;
                    self.push(-f64::from(b0 - 251) * 256.0 - f64::from(b1) - 108.0)?;
                }
                28 => {
                    let v = i16::from_be_bytes([byte(code, &mut i)?, byte(code, &mut i)?]);
                    self.push(f64::from(v))?;
                }
                255 => {
                    let bytes = [
                        byte(code, &mut i)?,
                        byte(code, &mut i)?,
                        byte(code, &mut i)?,
                        byte(code, &mut i)?,
                    ];
                    self.push(f64::from(i32::from_be_bytes(bytes)) / 65536.0)?;
                }
                1 | 3 | 18 | 23 => {
                    self.take_width(self.stack.len() % 2 == 1);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                }
                19 | 20 => {
                    self.take_width(self.stack.len() % 2 == 1);
                    self.stems += self.stack.len() / 2;
                    self.stack.clear();
                    i += self.stems.div_ceil(8);
                }
                21 => {
                    self.take_width(self.stack.len() > 2);
                    let dy = self.pop()?;
                    let dx = self.pop()?;
                    self.stack.clear();
                    self.move_rel(dx, dy)?;
                }
                22 => {
                    self.take_width(self.stack.len() > 1);
                    let dx = self.pop()?;
                    self.stack.clear();
                    self.move_rel(dx, 0.0)?;
                }
                4 => {
                    self.take_width(self.stack.len() > 1);
                    let dy = self.pop()?;
                    self.stack.clear();
                    self.move_rel(0.0, dy)?;
                }
                5 => {
                    let args = std::mem::take(&mut self.stack);
                    for &[dx, dy] in args.as_chunks::<2>().0 {
                        self.line_rel(dx, dy)?;
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                6 | 7 => {
                    let args = std::mem::take(&mut self.stack);
                    let mut horizontal = b0 == 6;
                    for &d in &args {
                        if horizontal {
                            self.line_rel(d, 0.0)?;
                        } else {
                            self.line_rel(0.0, d)?;
                        }
                        horizontal = !horizontal;
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                8 => {
                    let args = std::mem::take(&mut self.stack);
                    for c in args.as_chunks::<6>().0 {
                        self.curve_rel(*c)?;
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                24 => {
                    let args = std::mem::take(&mut self.stack);
                    if args.len() >= 8 {
                        let curves = (args.len() - 2) / 6;
                        for c in args[..curves * 6].as_chunks::<6>().0 {
                            self.curve_rel(*c)?;
                        }
                        let rest = &args[curves * 6..];
                        if rest.len() >= 2 {
                            self.line_rel(rest[0], rest[1])?;
                        }
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                25 => {
                    let args = std::mem::take(&mut self.stack);
                    if args.len() >= 8 {
                        let lines = (args.len() - 6) / 2;
                        for &[dx, dy] in args[..lines * 2].as_chunks::<2>().0 {
                            self.line_rel(dx, dy)?;
                        }
                        let c = &args[lines * 2..];
                        if c.len() >= 6 {
                            self.curve_rel([c[0], c[1], c[2], c[3], c[4], c[5]])?;
                        }
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                26 => {
                    let args = std::mem::take(&mut self.stack);
                    let (mut dx1, rest) = if args.len() % 4 == 1 {
                        (args[0], &args[1..])
                    } else {
                        (0.0, &args[..])
                    };
                    for &[a, b, c, d] in rest.as_chunks::<4>().0 {
                        self.curve_rel([dx1, a, b, c, 0.0, d])?;
                        dx1 = 0.0;
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                27 => {
                    let args = std::mem::take(&mut self.stack);
                    let (mut dy1, rest) = if args.len() % 4 == 1 {
                        (args[0], &args[1..])
                    } else {
                        (0.0, &args[..])
                    };
                    for &[a, b, c, d] in rest.as_chunks::<4>().0 {
                        self.curve_rel([a, dy1, b, c, d, 0.0])?;
                        dy1 = 0.0;
                    }
                    self.stack = args;
                    self.stack.clear();
                }
                30 | 31 => {
                    let args = std::mem::take(&mut self.stack);
                    self.alternating_curves(&args, b0 == 31)?;
                    self.stack = args;
                    self.stack.clear();
                }
                10 | 29 => match self.call_subr(b0 == 29)? {
                    Flow::End => return Ok(Flow::End),
                    Flow::Continue | Flow::Return => {}
                },
                11 => return Ok(Flow::Return),
                14 => {
                    self.take_width(self.stack.len() == 1 || self.stack.len() == 5);
                    if self.stack.len() >= 4 {
                        let n = self.stack.len();
                        let code_of = |v: f64| u8::try_from(v as i64).ok();
                        if let (Some(base_code), Some(accent_code)) =
                            (code_of(self.stack[n - 2]), code_of(self.stack[n - 1]))
                        {
                            self.seac = Some(Seac {
                                adx: self.stack[n - 4],
                                ady: self.stack[n - 3],
                                base_code,
                                accent_code,
                            });
                        }
                    }
                    self.stack.clear();
                    self.draws(Step::Close)?;
                    return Ok(Flow::End);
                }
                12 => {
                    let b1 = byte(code, &mut i)?;
                    self.escape(b1)?;
                }
                // Reserved operators: clear the operands and carry on.
                _ => self.stack.clear(),
            }
        }
        Ok(Flow::Continue)
    }

    fn alternating_curves(&mut self, args: &[f64], start_horizontal: bool) -> Result<()> {
        let mut horizontal = start_horizontal;
        let mut k = 0usize;
        while args.len() - k >= 4 {
            let last = args.len() - k == 5;
            let extra = if last { args[k + 4] } else { 0.0 };
            if horizontal {
                self.curve_rel([args[k], 0.0, args[k + 1], args[k + 2], extra, args[k + 3]])?;
            } else {
                self.curve_rel([0.0, args[k], args[k + 1], args[k + 2], args[k + 3], extra])?;
            }
            k += if last { 5 } else { 4 };
            horizontal = !horizontal;
        }
        Ok(())
    }

    fn escape(&mut self, op: u8) -> Result<()> {
        match op {
            // dotsection (deprecated)
            0 => self.stack.clear(),
            3 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(f64::from(u8::from(a != 0.0 && b != 0.0)))?;
            }
            4 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(f64::from(u8::from(a != 0.0 || b != 0.0)))?;
            }
            5 => {
                let a = self.pop()?;
                self.push(f64::from(u8::from(a == 0.0)))?;
            }
            9 => {
                let a = self.pop()?;
                self.push(a.abs())?;
            }
            10 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(a + b)?;
            }
            11 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(a - b)?;
            }
            12 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(if b == 0.0 { 0.0 } else { a / b })?;
            }
            14 => {
                let a = self.pop()?;
                self.push(-a)?;
            }
            15 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(f64::from(u8::from(a == b)))?;
            }
            18 => {
                self.pop()?;
            }
            20 => {
                let idx = self.pop()?;
                let val = self.pop()?;
                if let Some(slot) = usize::try_from(idx as i64)
                    .ok()
                    .and_then(|i| self.transient.get_mut(i))
                {
                    *slot = val;
                }
            }
            21 => {
                let idx = self.pop()?;
                let val = usize::try_from(idx as i64)
                    .ok()
                    .and_then(|i| self.transient.get(i))
                    .copied()
                    .unwrap_or(0.0);
                self.push(val)?;
            }
            22 => {
                let (v2, v1, s2, s1) = (self.pop()?, self.pop()?, self.pop()?, self.pop()?);
                self.push(if v1 <= v2 { s1 } else { s2 })?;
            }
            23 => {
                // Deterministic xorshift in (0, 1].
                self.seed ^= self.seed << 13;
                self.seed ^= self.seed >> 17;
                self.seed ^= self.seed << 5;
                self.push((f64::from(self.seed % 65535) + 1.0) / 65536.0)?;
            }
            24 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(a * b)?;
            }
            26 => {
                let a = self.pop()?;
                self.push(a.abs().sqrt())?;
            }
            27 => {
                let a = *self
                    .stack
                    .last()
                    .ok_or(FontError::Malformed("Type 2 operand stack underflow"))?;
                self.push(a)?;
            }
            28 => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(b)?;
                self.push(a)?;
            }
            29 => {
                let idx = self.pop()?;
                let len = self.stack.len();
                if len == 0 {
                    return Err(FontError::Malformed("Type 2 operand stack underflow"));
                }
                let k = if idx < 0.0 {
                    0
                } else {
                    (idx as usize).min(len - 1)
                };
                let v = self.stack[len - 1 - k];
                self.push(v)?;
            }
            30 => {
                let j = self.pop()? as i64;
                let n = self.pop()? as i64;
                let len = self.stack.len() as i64;
                if n > 0 && n <= len {
                    let n = n as usize;
                    let start = self.stack.len() - n;
                    let shift = j.rem_euclid(n as i64) as usize;
                    self.stack[start..].rotate_right(shift);
                }
            }
            34 => {
                let a = self.take_args(7)?;
                self.curve_rel([a[0], 0.0, a[1], a[2], a[3], 0.0])?;
                self.curve_rel([a[4], 0.0, a[5], -a[2], a[6], 0.0])?;
            }
            35 => {
                let a = self.take_args(13)?;
                self.curve_rel([a[0], a[1], a[2], a[3], a[4], a[5]])?;
                self.curve_rel([a[6], a[7], a[8], a[9], a[10], a[11]])?;
            }
            36 => {
                let a = self.take_args(9)?;
                self.curve_rel([a[0], a[1], a[2], a[3], a[4], 0.0])?;
                self.curve_rel([a[5], 0.0, a[6], a[7], a[8], -(a[1] + a[3] + a[7])])?;
            }
            37 => {
                let a = self.take_args(11)?;
                let dx: f64 = a[0] + a[2] + a[4] + a[6] + a[8];
                let dy: f64 = a[1] + a[3] + a[5] + a[7] + a[9];
                let (dx6, dy6) = if dx.abs() > dy.abs() {
                    (a[10], -dy)
                } else {
                    (-dx, a[10])
                };
                self.curve_rel([a[0], a[1], a[2], a[3], a[4], a[5]])?;
                self.curve_rel([a[6], a[7], a[8], a[9], dx6, dy6])?;
            }
            // Reserved escape operators.
            _ => self.stack.clear(),
        }
        Ok(())
    }

    /// Removes the bottom `n` operands for a flex operator; the rest of the stack is dropped.
    fn take_args(&mut self, n: usize) -> Result<Vec<f64>> {
        if self.stack.len() < n {
            return Err(FontError::Malformed("Type 2 flex operands"));
        }
        let out = self.stack[..n].to_vec();
        self.stack.clear();
        Ok(out)
    }
}

#[cfg(test)]
mod headroom {
    use std::path::{Path, PathBuf};

    use super::QUIETEST;
    use crate::font::Font;

    /// Every file under `dir`.
    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    /// The embedded font programs of the PDF at `path`.
    fn embedded(path: &Path) -> Vec<(String, Vec<u8>)> {
        let Ok(doc) = pdf_core::Document::open(path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for id in doc.object_ids() {
            let Ok(object) = doc.get(id) else { continue };
            let Some(dict) = object.as_dict() else {
                continue;
            };
            if dict.get_name(b"Type") != Some(b"FontDescriptor") {
                continue;
            }
            for key in [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"] {
                let Some(program) = dict.get(key) else {
                    continue;
                };
                let Ok(Some(stream)) = doc.resolve_stream(program) else {
                    continue;
                };
                if let Ok(decoded) = doc.decode_stream(&stream) {
                    out.push((
                        format!(
                            "{} {} {}",
                            path.display(),
                            id.num,
                            String::from_utf8_lossy(key)
                        ),
                        decoded.data,
                    ));
                }
            }
        }
        out
    }

    /// Runs every glyph of every font this Mac has and every font the PDFs named in
    /// `PDF_GOAT_FONT_DIRS` (colon-separated directories) embed, and prints the most
    /// operations any glyph ran without drawing as a share of its bound.
    #[test]
    #[ignore = "reads the machine's fonts; run by hand to measure the bound's headroom"]
    fn real_fonts_stay_far_from_the_work_bound() {
        let home = std::env::var("HOME").unwrap_or_default();
        let mut paths = Vec::new();
        for dir in [
            "/System/Library/Fonts",
            "/Library/Fonts",
            &format!("{home}/Library/Fonts"),
        ] {
            files(Path::new(dir), &mut paths);
        }
        for dir in std::env::var("PDF_GOAT_FONT_DIRS")
            .unwrap_or_default()
            .split(':')
        {
            if !dir.is_empty() {
                files(Path::new(dir), &mut paths);
            }
        }
        let mut programs: Vec<(String, Vec<u8>)> = Vec::new();
        for path in &paths {
            let lower = path.to_string_lossy().to_lowercase();
            if lower.ends_with(".pdf") {
                programs.extend(embedded(path));
            } else if let Ok(data) = std::fs::read(path) {
                programs.push((path.display().to_string(), data));
            }
        }
        let (mut fonts, mut glyphs, mut fired) = (0, 0_u64, Vec::new());
        let mut kinds = std::collections::BTreeMap::new();
        let mut ranked: Vec<(f64, String)> = Vec::new();
        for (name, data) in programs {
            let faces = Font::face_count(&data).unwrap_or(1);
            for face in 0..faces {
                let Ok(font) = Font::parse_face(data.clone(), face) else {
                    continue;
                };
                fonts += 1;
                if !matches!(
                    font.kind(),
                    crate::FontKind::Cff | crate::FontKind::OpenTypeCff | crate::FontKind::Type1
                ) {
                    continue;
                }
                *kinds.entry(format!("{:?}", font.kind())).or_insert(0) += 1;
                QUIETEST.with(|quietest| quietest.set(0.0));
                for gid in 0..font.num_glyphs() {
                    glyphs += 1;
                    if let Err(error @ crate::FontError::Unproductive { .. }) =
                        font.glyph_bounds(gid)
                    {
                        fired.push(format!("{name} face {face}: {error}"));
                    }
                }
                ranked.push((
                    QUIETEST.with(std::cell::Cell::get),
                    format!("{name} face {face}"),
                ));
            }
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("fonts parsed {fonts}, with charstrings {kinds:?}, glyphs run {glyphs}");
        for (ratio, name) in ranked.iter().take(15) {
            println!("{ratio:.6} {name}");
        }
        for line in &fired {
            println!("FIRED {line}");
        }
        assert!(fired.is_empty(), "the bound fired on a real font");
    }
}
