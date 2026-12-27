//! Where the printed words of a scan stand. Its text layer is a reading laid over the picture,
//! often a little low or high, so a box around the text leaves the tops or tails of the letters.

use pdf_core::{Document, Matrix, Page, Rect};
use pdf_interp::{
    BlendMode, Device, ImageEvent, ImageNeed, ImagePlacement, Interpreter, RunOptions, TextRun,
};
use pdf_render::{Budget, RenderOptions};

use crate::EditError;
use crate::redact::{Region, glyph_area};

/// Pixels per inch a page is rendered at to look for ink: 8 pt print is 22 pixels tall.
const DPI: f64 = 200.0;
/// How much of a line's height a word's ink may lie outside its text's box, above or below it
/// and before or after it. More would reach into other lines and words.
const ACROSS: f64 = 0.6;
const ALONG: f64 = 0.3;
/// The levels of 255 ink and paper differ by at least.
const CONTRAST: f64 = 30.0;
/// Square points words may span to be looked for in one rendering: about a tabloid sheet.
const SHEET: f64 = 1_000_000.0;

fn union(a: Rect, b: Rect) -> Rect {
    Rect::new(
        a.x0.min(b.x0),
        a.y0.min(b.y0),
        a.x1.max(b.x1),
        a.y1.max(b.y1),
    )
}

/// What to cover for `rects`, the boxes of text matched on page `index` (in the `search`
/// frame): each grown to hold the printed letters it stands for where the text is a scan's.
/// Rendering waits for room in `budget`.
pub(crate) fn place(
    doc: &Document,
    interpreter: &Interpreter,
    budget: &Budget,
    index: usize,
    rects: &[Rect],
) -> Result<Vec<Region>, EditError> {
    let mut page = doc.page(index)?;
    // The `search` frame is the page before it is turned.
    page.dict.insert("Rotate", 0);
    let mut layer = Layer {
        rects,
        words: vec![Word::default(); rects.len()],
    };
    interpreter.run_page(
        doc,
        &page,
        &mut layer,
        &RunOptions {
            annotations: false,
            ..RunOptions::default()
        },
    )?;
    let words = layer.words;
    // Words near each other share a rendering; ones far apart on a large sheet do not.
    let mut areas: Vec<Rect> = Vec::new();
    for (rect, word) in rects.iter().zip(&words).filter(|(_, word)| word.scanned) {
        let line = word.line(*rect);
        let mut area = Rect::new(
            rect.x0 - line,
            rect.y0 - line,
            rect.x1 + line,
            rect.y1 + line,
        );
        areas.retain(|other| {
            let both = union(area, *other);
            let near = both.width() * both.height() <= SHEET;
            if near {
                area = both;
            }
            !near
        });
        areas.push(area);
    }
    let mut regions: Vec<Region> = rects.iter().copied().map(Region::from).collect();
    for area in areas {
        // A part too large to render keeps the boxes of its text, and says so.
        let picture = Picture::of(doc, interpreter, budget, &page, area);
        for (region, word) in regions.iter_mut().zip(&words) {
            let rect = region.text;
            if !word.scanned || rect.intersect(&area) != rect {
                continue;
            }
            let print = picture
                .as_ref()
                .and_then(|picture| picture.word(rect, word));
            region.shown = print.map_or(rect, |print| print.rect);
            region.lost = print.is_none_or(|print| !print.sure) || !word.fits(rect);
        }
    }
    Ok(regions)
}

/// What the page says of one match.
#[derive(Clone, Copy, Default)]
struct Word {
    /// Its text is not what a reader sees: it is invisible, or an image hides it.
    scanned: bool,
    /// The line runs up or down the page.
    upright: bool,
    /// Its letters.
    letters: usize,
}

impl Word {
    /// The height of its line of text.
    fn line(&self, rect: Rect) -> f64 {
        if self.upright {
            rect.width()
        } else {
            rect.height()
        }
    }

    /// Whether `rect` is as long as the word's letters need: an `i` takes a sixth of a line's
    /// height, and a letter alone cannot tell. Text recognized badly is squeezed to less, and
    /// stands beside its word.
    fn fits(&self, rect: Rect) -> bool {
        let long = if self.upright {
            rect.height()
        } else {
            rect.width()
        };
        self.letters < 2 || long >= self.letters as f64 * self.line(rect) * 0.17
    }
}

struct Layer<'a> {
    rects: &'a [Rect],
    words: Vec<Word>,
}

impl Layer<'_> {
    /// The words whose boxes `area` holds.
    fn under(&mut self, area: Rect) -> impl Iterator<Item = &mut Word> {
        self.rects
            .iter()
            .zip(&mut self.words)
            .filter(move |(rect, _)| rect.intersect(&area) == **rect)
            .map(|(_, word)| word)
    }
}

impl Device for Layer<'_> {
    fn text(&mut self, run: &TextRun<'_>) {
        let brushes = [run.fill, run.stroke];
        let painted = brushes.into_iter().flatten().any(|brush| brush.alpha > 0.0);
        for (rect, word) in self.rects.iter().zip(&mut self.words) {
            for glyph in run.glyphs {
                // A neighbour's box may reach in; its middle does not.
                let area = glyph_area(run, glyph);
                let (x, y) = ((area.x0 + area.x1) / 2.0, (area.y0 + area.y1) / 2.0);
                if (rect.x0..=rect.x1).contains(&x) && (rect.y0..=rect.y1).contains(&y) {
                    word.scanned = !painted;
                    word.letters += 1;
                    word.upright = (glyph.trm.b.abs() > glyph.trm.a.abs()) != (run.wmode == 1);
                }
            }
        }
    }

    /// Only an image drawn over text that would show is decoded, to tell whether it hides it.
    fn wants_image(&mut self, placement: &ImagePlacement<'_>) -> ImageNeed {
        if placement.stencil.is_none()
            && placement.soft_mask.is_none()
            && self
                .under(placement.bbox)
                .any(|word| word.letters > 0 && !word.scanned)
        {
            ImageNeed::Shown
        } else {
            ImageNeed::Nothing
        }
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        if event.alpha >= 1.0 && event.blend == BlendMode::Normal && !event.image.has_alpha() {
            for word in self.under(event.bbox).filter(|word| word.letters > 0) {
                word.scanned = true;
            }
        }
    }
}

/// A box in pixels, the last row and column in it.
#[derive(Clone, Copy)]
struct Span {
    x: [usize; 2],
    y: [usize; 2],
}

fn length(span: [usize; 2]) -> f64 {
    (span[1] - span[0] + 1) as f64
}

fn join(a: [usize; 2], b: [usize; 2]) -> [usize; 2] {
    [a[0].min(b[0]), a[1].max(b[1])]
}

/// How many pixels two spans share.
fn shared(a: [usize; 2], b: [usize; 2]) -> f64 {
    (a[1].min(b[1]) + 1).saturating_sub(a[0].max(b[0])) as f64
}

/// How many pixels lie between two spans.
fn gap(a: [usize; 2], b: [usize; 2]) -> f64 {
    a[0].max(b[0]).saturating_sub(a[1].min(b[1]) + 1) as f64
}

/// Ink that hangs together: a letter, a dot, or letters that touch.
struct Blob {
    span: Span,
    /// Its samples on each row of the window.
    rows: Vec<u32>,
}

impl Blob {
    /// Its rows that belong to a line whose letters stand on the rows of `line` and whose
    /// tails, stems and accents end within `limits`. Letters that touch the next line's end
    /// where they are thinnest; of rows as thin, the outermost keeps the whole letter.
    fn rows(&self, line: [usize; 2], limits: [usize; 2]) -> [usize; 2] {
        let [first, last] = self.span.y;
        let center = usize::midpoint(line[0], line[1]);
        let thinnest = |&row: &usize| self.rows[row];
        let above = (limits[0]..=center).min_by_key(thinnest);
        let below = (center..=limits[1]).rev().min_by_key(thinnest);
        [
            if first < limits[0] {
                above.unwrap_or(first)
            } else {
                first
            },
            if last > limits[1] {
                below.unwrap_or(last)
            } else {
                last
            },
        ]
    }
}

/// The printed word of a match.
#[derive(Clone, Copy)]
struct Print {
    rect: Rect,
    /// It is the only line of print the text can stand for, and it is as long as the text.
    sure: bool,
}

/// Part of a page's rendering in gray.
struct Picture {
    gray: Vec<u8>,
    width: usize,
    height: usize,
    /// From the `search` frame to its pixels.
    pixels: Matrix,
}

impl Picture {
    fn of(
        doc: &Document,
        interpreter: &Interpreter,
        budget: &Budget,
        page: &Page,
        area: Rect,
    ) -> Option<Picture> {
        let options = RenderOptions {
            dpi: DPI,
            alpha: false,
            annotations: false,
        };
        let _reservation = budget.reserve_area(page, options.dpi, Some(area));
        let (drawn, pixels) =
            pdf_render::render_clip(doc, interpreter, page, &options, area).ok()?;
        Some(Picture {
            gray: drawn.to_gray8(255),
            width: drawn.width() as usize,
            height: drawn.height() as usize,
            pixels,
        })
    }

    /// The printed word `word`'s text, in the box `rect`, stands for: `rect` grown to hold its
    /// letters. `None` when no ink stands there.
    fn word(&self, rect: Rect, word: &Word) -> Option<Print> {
        let own = rect.transform(&self.pixels);
        // All is read as if the line ran across: `x` along it and `y` across it.
        let turn = |r: Rect| {
            if word.upright {
                Rect::new(r.y0, r.x0, r.y1, r.x1)
            } else {
                r
            }
        };
        let own = turn(own);
        let (width, height) = if word.upright {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let line = own.height();
        // Room for the letters of the next lines and words to be seen whole.
        let window = Rect::new(
            (own.x0 - line).max(0.0).floor(),
            (own.y0 - line).max(0.0).floor(),
            (own.x1 + line).min(width as f64).ceil(),
            (own.y1 + line).min(height as f64).ceil(),
        );
        if window.is_empty() {
            return None;
        }
        let (left, top) = (window.x0 as usize, window.y0 as usize);
        let (columns, rows) = (window.width() as usize, window.height() as usize);
        let mut gray = Vec::with_capacity(columns * rows);
        for y in top..top + rows {
            gray.extend((left..left + columns).map(|x| {
                let (x, y) = if word.upright { (y, x) } else { (x, y) };
                self.gray[y * self.width + x]
            }));
        }
        let own = Rect::new(
            own.x0 - window.x0,
            own.y0 - window.y0,
            own.x1 - window.x0,
            own.y1 - window.y0,
        );
        let (found, sure) = printed(
            &mended(blobs(ink(&gray, columns)?, columns), line),
            own,
            [columns, rows],
        )?;
        // The render and the scan both soften an edge over about a pixel.
        let soft = 1.0 + line * 0.03;
        let grown = Rect::new(
            own.x0
                .min(found.x[0] as f64 - soft)
                .max(own.x0 - ALONG * line),
            own.y0
                .min(found.y[0] as f64 - soft)
                .max(own.y0 - ACROSS * line),
            own.x1
                .max((found.x[1] + 1) as f64 + soft)
                .min(own.x1 + ALONG * line),
            own.y1
                .max((found.y[1] + 1) as f64 + soft)
                .min(own.y1 + ACROSS * line),
        );
        let grown = turn(Rect::new(
            (grown.x0 + window.x0).max(0.0),
            (grown.y0 + window.y0).max(0.0),
            (grown.x1 + window.x0).min(width as f64),
            (grown.y1 + window.y0).min(height as f64),
        ))
        .transform(&self.pixels.invert()?);
        // What the text covers stays covered to the last digit.
        let rect = union(grown, rect);
        Some(Print { rect, sure })
    }
}

/// The box of the word printed in a window of `size` where its text stands in `own`, and
/// whether no other line could be meant and the print is as long as the text.
fn printed(blobs: &[Blob], own: Rect, size: [usize; 2]) -> Option<(Span, bool)> {
    let line = own.height();
    let pixel = |at: f64, end: usize| at.clamp(0.0, end as f64 - 1.0) as usize;
    let text = Span {
        x: [pixel(own.x0, size[0]), pixel(own.x1 - 1.0, size[0])],
        y: [pixel(own.y0, size[1]), pixel(own.y1 - 1.0, size[1])],
    };
    let inside = |blob: &Blob| shared(blob.span.x, text.x) > 0.0;
    // A letter is no taller than a line. What is lower than a fifth of one is a dot, a comma, a
    // dash or a speck.
    let letter = |blob: &Blob| (line * 0.2..=line * 1.3).contains(&length(blob.span.y));
    // A frame about the word reaches past it on both sides; so does a word all of one piece,
    // but nothing else is inside that.
    let around = |blob: &Blob| blob.span.x[0] < text.x[0] && blob.span.x[1] > text.x[1];
    let framed = blobs
        .iter()
        .any(|blob| letter(blob) && inside(blob) && !around(blob));
    let letters: Vec<&Blob> = blobs
        .iter()
        .filter(|blob| letter(blob) && !(framed && around(blob)))
        .collect();
    // Letters that share half the height of the lower one stand on one line.
    let mut lines: Vec<([usize; 2], bool)> = Vec::new();
    let mut sorted = letters.clone();
    sorted.sort_by(|a, b| length(b.span.y).total_cmp(&length(a.span.y)));
    for letter in &sorted {
        let y = letter.span.y;
        let same = lines
            .iter_mut()
            .filter(|(line, _)| shared(*line, y) * 2.0 >= length(y))
            .max_by(|a, b| shared(a.0, y).total_cmp(&shared(b.0, y)));
        match same {
            Some((line, here)) => {
                *line = join(*line, y);
                *here |= inside(letter);
            }
            None => lines.push((y, inside(letter))),
        }
    }
    // The line the text stands on most. Where it stands nearly half as much on another, the one
    // whose print has a space where the text starts and where it ends is meant.
    let on = |line: [usize; 2]| shared(line, text.y);
    lines.sort_by(|a, b| on(b.0).total_cmp(&on(a.0)));
    let (here, beside): (Vec<_>, Vec<_>) = lines
        .into_iter()
        .filter(|(print, _)| on(*print) > 0.0)
        .partition(|(_, here)| *here);
    let much = |other: [usize; 2], first: [usize; 2]| on(other) * 2.5 >= on(first);
    let spaces = |print: [usize; 2]| {
        let mut inked = vec![false; size[0]];
        for letter in &letters {
            if shared(letter.span.y, print) * 2.0 >= length(letter.span.y) {
                inked[letter.span.x[0]..=letter.span.x[1]].fill(true);
            }
        }
        [own.x0, own.x1]
            .into_iter()
            .filter(|edge| {
                let about = pixel(edge - line * 0.2, size[0])..=pixel(edge + line * 0.2, size[0]);
                let space = (line * 0.12).ceil() as usize;
                inked[about].windows(space).any(|run| !run.contains(&true))
            })
            .count()
    };
    let (print, clear) = match here.as_slice() {
        // Nothing here is as tall as a letter of the text, or letters all touch another line's.
        [] => (None, false),
        [(first, _), (second, _), ..] if much(*second, *first) => {
            let (here, there) = (spaces(*first), spaces(*second));
            let meant = if here == 0 && there == 2 {
                second
            } else {
                first
            };
            (Some(*meant), here == 2 && there == 0)
        }
        // A line that stops before the text and goes on after it may have the word in print too
        // faint to be seen.
        [(first, _), ..] => {
            let faint = beside.iter().any(|(other, _)| much(*other, *first));
            (Some(*first), !faint && on(*first) * 1.7 >= length(*first))
        }
    };
    let reach = |rows: [usize; 2], part: f64| {
        [
            pixel(rows[0] as f64 - part * line, size[1]),
            pixel(rows[1] as f64 + part * line, size[1]),
        ]
    };
    // Letters that all touch another line's leave the text to tell where theirs is.
    let limits = print.map_or_else(|| reach(text.y, 0.25), |print| reach(print, 0.3));
    let print = print.unwrap_or(text.y);
    let mut members: Vec<Span> = Vec::new();
    let mut covered = vec![false; size[0]];
    for blob in blobs.iter().filter(|blob| inside(blob)) {
        let tall = length(blob.span.y) > line * 1.3;
        let center = usize::midpoint(print[0], print[1]);
        let mine = if tall {
            (blob.span.y[0]..=blob.span.y[1]).contains(&center)
        } else {
            shared(blob.span.y, print) * 2.0 >= length(blob.span.y)
        };
        if !mine {
            continue;
        }
        let y = if framed && around(blob) {
            // The tails of letters that touch a frame are part of it.
            join(blob.rows(print, reach(print, 0.22)), print)
        } else if tall && framed && length(blob.span.y) >= size[1] as f64 {
            // A rule beside the word.
            continue;
        } else if tall {
            blob.rows(print, limits)
        } else {
            blob.span.y
        };
        // Words that touch are parted where the text is.
        let middle = usize::midpoint(blob.span.x[0], blob.span.x[1]);
        let whole = (text.x[0]..=text.x[1]).contains(&middle)
            && length(blob.span.x) <= own.width() + 2.0 * ALONG * line;
        let x = if whole {
            blob.span.x
        } else {
            // The letter that ends a word may touch its frame past the text.
            let past = if framed && around(blob) {
                ALONG * line
            } else {
                0.0
            };
            [
                blob.span.x[0].max(pixel(own.x0 - past, size[0])),
                blob.span.x[1].min(pixel(own.x1 - 1.0 + past, size[0])),
            ]
        };
        members.push(Span { x, y });
        covered[x[0]..=x[1]].fill(true);
    }
    // Letters the text stops short of: the word goes on while the next one is nearer than a
    // space.
    let mut word = members.iter().map(|member| member.x).reduce(join)?;
    loop {
        let next = letters.iter().find(|letter| {
            let x = letter.span.x;
            shared(letter.span.y, print) * 2.0 >= length(letter.span.y)
                && (x[0] < word[0] || x[1] > word[1])
                && gap(x, word) <= line * 0.12
        });
        let Some(next) = next else {
            break;
        };
        word = join(word, next.span.x);
        members.push(next.span);
    }
    let whole =
        word[0] as f64 + 1.0 >= own.x0 - ALONG * line && word[1] as f64 <= own.x1 + ALONG * line;
    let accents = blobs
        .iter()
        .filter(|blob| accent(blob, blobs, &members, limits, line))
        .map(|blob| blob.span);
    let found = members.iter().copied().chain(accents).reduce(|a, b| Span {
        x: join(a.x, b.x),
        y: join(a.y, b.y),
    })?;
    let inked = covered.iter().filter(|&&column| column).count() as f64;
    Some((found, clear && whole && inked >= own.width() * 0.35))
}

/// Whether `blob` is a dot or an accent of one of `letters`: small, close over or under it, and
/// not a letter of smaller print. That has another of its size right beside it, or stands in a
/// row of them of which most are over no letter of the line.
fn accent(blob: &Blob, blobs: &[Blob], letters: &[Span], limits: [usize; 2], line: f64) -> bool {
    let small = |span: Span| length(span.x).max(length(span.y)) <= line * 0.35;
    let over = |letter: Span, span: Span| {
        shared(letter.x, span.x) * 2.0 >= length(span.x) && gap(letter.y, span.y) <= line * 0.18
    };
    let Span { x, y } = blob.span;
    if !small(blob.span)
        || y[0] < limits[0]
        || y[1] > limits[1]
        || !letters.iter().any(|&letter| over(letter, blob.span))
    {
        return false;
    }
    let size = length(x).max(length(y));
    let (mut row, mut loose) = (0, 0);
    for other in blobs.iter().map(|other| other.span) {
        let alike = small(other)
            && shared(other.y, y) * 2.0 >= length(y)
            && length(other.y) <= length(y) * 2.0;
        if !alike {
            continue;
        }
        let beside = gap(other.x, x);
        if beside > 0.0 && beside <= size * 0.35 {
            return false;
        }
        row += 1;
        let held = blobs
            .iter()
            .any(|base| !small(base.span) && over(base.span, other));
        loose += usize::from(!held);
    }
    loose * 2 <= row
}

/// `blobs` with a `g` whose loop is printed apart made whole: the loop is right under the rest,
/// and lower than a fifth of a line it is a dot or an accent of the line below.
///
/// Any blob shorter than `0.22 * line` (halftone specks, periods) or taller than `0.9 * line`
/// (frames, touching multi-line strokes) can never participate as either half of a mend, so
/// partitioning them out first turns `O(blobs^3)` halftone scans into `O(candidates^2)`.
fn mended(blobs: Vec<Blob>, line: f64) -> Vec<Blob> {
    let (mut active, untouched): (Vec<Blob>, Vec<Blob>) = blobs
        .into_iter()
        .partition(|blob| (line * 0.22..=line * 0.9).contains(&length(blob.span.y)));
    let mut at = 0;
    while at < active.len() {
        let Span { x, y } = active[at].span;
        let rest = (0..active.len()).find(|&other| {
            let span = active[other].span;
            other != at
                && length(y) <= length(span.y)
                && length(y) >= line * 0.22
                && span.y[0] < y[0]
                && length(span.y) >= line * 0.27
                && shared(span.x, x) * 2.0 >= length(x).min(length(span.x))
                && gap(span.y, y) <= line * 0.06
                && length(join(span.y, y)) <= line * 0.9
        });
        let Some(rest) = rest else {
            at += 1;
            continue;
        };
        let piece = active.swap_remove(at);
        // The last blob took the piece's place.
        let rest = if rest == active.len() { at } else { rest };
        let rest = &mut active[rest];
        rest.span = Span {
            x: join(rest.span.x, x),
            y: join(rest.span.y, y),
        };
        for (sum, count) in rest.rows.iter_mut().zip(piece.rows) {
            *sum += count;
        }
        at = 0;
    }
    active.extend(untouched);
    active
}

/// Which samples of `gray` (`columns` wide) are ink: parted where light and dark differ most
/// (Otsu), using the window's outer perimeter ring when decisive so dense bold black print
/// filling >50% of a tight box on white paper does not invert polarity. `None` for bare paper.
fn ink(gray: &[u8], columns: usize) -> Option<Vec<bool>> {
    let mut histogram = [0u32; 256];
    for &level in gray {
        histogram[usize::from(level)] += 1;
    }
    let count = gray.len() as f64;
    let total: f64 = (0..256)
        .map(|level| level as f64 * f64::from(histogram[level]))
        .sum();
    let (mut dark, mut sum) = (0.0, 0.0);
    let (mut best, mut split, mut contrast) = (0.0, 0, 0.0);
    for (level, &here) in histogram.iter().enumerate() {
        dark += f64::from(here);
        sum += level as f64 * f64::from(here);
        let light = count - dark;
        if dark == 0.0 || light == 0.0 {
            continue;
        }
        let apart = (total - sum) / light - sum / dark;
        let score = dark * light * apart * apart;
        if score > best {
            (best, split, contrast) = (score, level, apart);
        }
    }
    if contrast < CONTRAST {
        return None;
    }
    let rows = gray.len().checked_div(columns).unwrap_or(0);
    let mut border_dark = 0usize;
    let mut border_total = 0usize;
    if columns >= 3 && rows >= 3 {
        for x in 0..columns {
            border_dark += usize::from(usize::from(gray[x]) <= split);
            border_dark += usize::from(usize::from(gray[(rows - 1) * columns + x]) <= split);
            border_total += 2;
        }
        for y in 1..(rows - 1) {
            border_dark += usize::from(usize::from(gray[y * columns]) <= split);
            border_dark += usize::from(usize::from(gray[y * columns + columns - 1]) <= split);
            border_total += 2;
        }
    }
    let dark_ink = if border_total > 0 && border_dark * 3 <= border_total {
        true
    } else if border_total > 0 && (border_total - border_dark) * 3 <= border_total {
        false
    } else {
        let dark_all: u32 = histogram[..=split].iter().sum();
        f64::from(dark_all) * 2.0 <= count
    };
    Some(
        gray.iter()
            .map(|&level| (usize::from(level) <= split) == dark_ink)
            .collect(),
    )
}

/// The connected parts of `ink`, `columns` wide, corners touching too.
fn blobs(mut ink: Vec<bool>, columns: usize) -> Vec<Blob> {
    let rows = ink.len() / columns;
    let mut blobs = Vec::new();
    let mut stack = Vec::new();
    for start in 0..ink.len() {
        if !std::mem::take(&mut ink[start]) {
            continue;
        }
        stack.push(start);
        let (x, y) = (start % columns, start / columns);
        let mut blob = Blob {
            span: Span {
                x: [x, x],
                y: [y, y],
            },
            rows: vec![0; rows],
        };
        while let Some(at) = stack.pop() {
            let (x, y) = (at % columns, at / columns);
            blob.span.x = join(blob.span.x, [x, x]);
            blob.span.y = join(blob.span.y, [y, y]);
            blob.rows[y] += 1;
            for y in y.saturating_sub(1)..(y + 2).min(rows) {
                for x in x.saturating_sub(1)..(x + 2).min(columns) {
                    if std::mem::take(&mut ink[y * columns + x]) {
                        stack.push(y * columns + x);
                    }
                }
            }
        }
        blobs.push(blob);
    }
    blobs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window drawn, `#` for ink, each mark `SCALE` pixels square, a row of `-` one
    /// blank pixel deep, and the word printed
    /// where the text stands between the columns `x` and the rows `y`, in marks.
    fn read(rows: &[&str], x: [usize; 2], y: [usize; 2]) -> Option<(Span, bool)> {
        const SCALE: usize = 3;
        let columns = rows[0].len() * SCALE;
        let ink: Vec<bool> = rows
            .iter()
            .flat_map(|row| {
                let line = row
                    .chars()
                    .flat_map(|mark| std::iter::repeat_n(mark == '#', SCALE));
                let deep = if row.starts_with('-') { 1 } else { SCALE };
                std::iter::repeat_n(line.collect::<Vec<_>>(), deep).flatten()
            })
            .collect();
        let size = [columns, ink.len() / columns];
        let own = Rect::new(
            (x[0] * SCALE) as f64,
            (y[0] * SCALE) as f64,
            (x[1] * SCALE) as f64,
            (y[1] * SCALE) as f64,
        );
        let blobs = mended(blobs(ink, columns), own.height());
        let (found, sure) = printed(&blobs, own, size)?;
        let marks = |span: [usize; 2]| [span[0] / SCALE, span[1] / SCALE + 1];
        let found = Span {
            x: marks(found.x),
            y: marks(found.y),
        };
        Some((found, sure))
    }

    #[test]
    fn a_dot_right_under_the_line_above_belongs_to_its_letter() {
        let window = [
            "..................",
            ".#..#..#..#..#....",
            ".#..#..#..#..#....",
            ".#..#..#..#..#....",
            ".#..#..#..#..#....",
            ".#..#..#..#..#....",
            "------------------",
            "....#.............",
            "..................",
            "....#..##..##.....",
            "....#..##..##.....",
            "....#..##..##.....",
            "....#..##..##.....",
            "....#..##..##.....",
            "..................",
            "..................",
        ];
        let (found, _) = read(&window, [4, 13], [8, 16]).expect("a word");
        assert_eq!((found.x, found.y), ([4, 13], [6, 14]));
    }

    #[test]
    fn small_print_under_a_large_word_stays() {
        let window = [
            "..............................",
            "..............................",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "......#####..#####..#####.....",
            "..............................",
            ".####.####.####.####.####.###.",
            ".####.####.####.####.####.###.",
            ".####.####.####.####.####.###.",
            "..............................",
            "..............................",
        ];
        let (found, sure) = read(&window, [6, 25], [1, 15]).expect("a word");
        assert_eq!((found.y, sure), ([2, 14], true));
    }

    /// The word stands between the letters of the second line, too faint to be ink.
    #[test]
    fn a_word_too_faint_beside_its_line_is_not_sure() {
        let window = [
            "....................",
            "#.##.##.##.##.##.##.",
            "#.##.##.##.##.##.##.",
            "#.##.##.##.##.##.##.",
            "#.##.##.##.##.##.##.",
            "#.##.##.##.##.##.##.",
            "....................",
            "....................",
            "#.##............##.#",
            "#.##............##.#",
            "#.##............##.#",
            "#.##............##.#",
            "#.##............##.#",
            "....................",
            "....................",
        ];
        assert!(read(&window, [5, 15], [3, 11]).is_none_or(|(_, sure)| !sure));
    }

    #[test]
    fn print_taller_than_its_text_is_not_sure() {
        let window = ["..###..###..###.."; 14];
        assert!(read(&window, [2, 15], [5, 9]).is_none_or(|(_, sure)| !sure));
    }

    #[test]
    fn heavy_dark_letters_over_half_the_window_keep_dark_ink_polarity() {
        let (cols, rows) = (10usize, 10usize);
        // White 1-px border (36 px = 250), solid dark interior 8x8 (64 px = 20 -> 64% dark!).
        let mut gray = vec![250u8; cols * rows];
        for y in 1..(rows - 1) {
            for x in 1..(cols - 1) {
                gray[y * cols + x] = 20;
            }
        }
        let mask = ink(&gray, cols).expect("high contrast");
        assert!(
            mask[5 * cols + 5],
            "dark interior on light paper border is ink"
        );
        assert!(!mask[0], "light border is paper");

        // Inverted: dark border (20), light interior (250) -> light interior is ink.
        let mut banner = vec![20u8; cols * rows];
        for y in 1..(rows - 1) {
            for x in 1..(cols - 1) {
                banner[y * cols + x] = 250;
            }
        }
        let banner_mask = ink(&banner, cols).expect("high contrast");
        assert!(
            banner_mask[5 * cols + 5],
            "light interior on dark banner border is ink"
        );
        assert!(!banner_mask[0], "dark banner border is background");
    }
}
