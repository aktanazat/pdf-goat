//! `convert markdown`: the text of a PDF as Markdown, read column by column, with the headings,
//! lists, tables, links and emphasis its layout shows.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use pdf_core::Rect;

use crate::word::{Element, Layout, Line, Paragraph, Run, Table};

/// The text of one page.
pub(crate) struct Page {
    /// Its 1-based number in the document.
    pub number: usize,
    pub layout: Layout,
}

pub(crate) struct Markdown {
    pub text: String,
    /// The lines left out because several pages repeat them at their top or bottom.
    pub repeated: usize,
    /// The numbers of the pages with no text.
    pub empty: Vec<usize>,
}

/// `pages` as Markdown, each after a comment that gives its number.
pub(crate) fn write(pages: &[Page]) -> Markdown {
    let style = Style::of(pages);
    let mut out = Markdown {
        text: String::new(),
        repeated: 0,
        empty: Vec::new(),
    };
    for page in pages {
        let kept = page.layout.elements.iter().filter(|element| {
            let repeats = style.repeats(page, element);
            out.repeated += usize::from(repeats);
            !repeats
        });
        let mut blocks: Vec<Block> = Vec::new();
        for element in rows(reading_order(kept.map(Placed::of).collect())) {
            blocks.extend(match element {
                Placing::Paragraph(paragraph) => style.paragraph(&paragraph.lines),
                Placing::Table(table) => style.table(table),
            });
        }
        let mut blocks = style.joined(blocks);
        for line in &page.layout.turned {
            let text = style.inline(std::slice::from_ref(line), 0);
            blocks.push(Block::Text(text));
        }
        if page.layout.elements.is_empty() && page.layout.turned.is_empty() {
            out.empty.push(page.number);
        }
        if !out.text.is_empty() {
            out.text.push('\n');
        }
        let _ = writeln!(out.text, "<!-- page {} -->", page.number);
        write_blocks(&mut out.text, &blocks);
    }
    out
}

enum Block {
    /// A paragraph, which the next may go on with.
    Prose(String),
    /// A heading, a table or code.
    Text(String),
    /// A list item and where its marker stands across the page.
    Item(f64, String),
}

/// Writes `blocks` a blank line apart, items of one list on lines of their own, an item further
/// right than the one before it inside that one.
fn write_blocks(out: &mut String, blocks: &[Block]) {
    let mut depths: Vec<f64> = Vec::new();
    for block in blocks {
        match block {
            Block::Prose(text) | Block::Text(text) => {
                depths.clear();
                let _ = write!(out, "\n{text}\n");
            }
            Block::Item(x, text) => {
                if depths.is_empty() {
                    out.push('\n');
                }
                while depths.last().is_some_and(|depth| *depth > x + SAME_EDGE) {
                    depths.pop();
                }
                if depths.last().is_none_or(|depth| *depth < x - SAME_EDGE) {
                    depths.push(*x);
                }
                let _ = writeln!(out, "{}{text}", "    ".repeat(depths.len() - 1));
            }
        }
    }
}

/// Points two left edges may differ by and still be one.
const SAME_EDGE: f64 = 4.0;

/// What the whole document says of its style.
struct Style {
    /// The size most characters have.
    body: f64,
    /// Sizes of headings in half points, largest first.
    headings: Vec<i64>,
    /// Lower-case words with a hyphen inside a line: one cut at its hyphen keeps it.
    hyphenated: HashSet<String>,
    /// Single lines at the top or bottom of several pages, numbers in them aside.
    repeated: HashSet<String>,
}

impl Style {
    fn of(pages: &[Page]) -> Style {
        let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
        let mut hyphenated = HashSet::new();
        for line in pages
            .iter()
            .flat_map(|page| &page.layout.elements)
            .flat_map(lines)
        {
            for run in &line.runs {
                *sizes.entry(half_points(run.size)).or_default() += run.text.chars().count();
                for word in run.text.split_whitespace().filter(|word| {
                    word.trim_matches(|c: char| !c.is_alphanumeric())
                        .contains('-')
                }) {
                    hyphenated.insert(bare_word(word));
                }
            }
        }
        let body = sizes
            .iter()
            .max_by_key(|(_, count)| **count)
            .map_or(12.0, |(size, _)| *size as f64 / 2.0);
        let mut style = Style {
            body,
            headings: Vec::new(),
            hyphenated,
            repeated: HashSet::new(),
        };
        let mut seen: HashMap<(String, bool), usize> = HashMap::new();
        for page in pages {
            let edges: HashSet<(String, bool)> = page
                .layout
                .elements
                .iter()
                .filter_map(|element| style.edge_line(page, element))
                .collect();
            for line in edges {
                *seen.entry(line).or_default() += 1;
            }
        }
        style.repeated = seen
            .into_iter()
            .filter(|((_, large), count)| {
                *count > if *large { (pages.len() / 2).max(2) } else { 2 }
            })
            .map(|((line, _), _)| line)
            .collect();
        let headings: BTreeSet<i64> = pages
            .iter()
            .flat_map(|page| &page.layout.elements)
            .filter_map(|element| match element {
                Element::Paragraph(paragraph) => Some(pieces(&paragraph.lines)),
                Element::Table(_) => None,
            })
            .flatten()
            .filter(|lines| style.is_large(lines))
            .map(|lines| half_points(line_size(lines)))
            .collect();
        style.headings = headings.into_iter().rev().collect();
        style
    }

    /// The text of `element`, its numbers all written alike, when it is a few lines at the very
    /// top or bottom of `page`, and whether it is large: a title that three slides share is no
    /// running head, one on most pages is.
    fn edge_line(&self, page: &Page, element: &Element) -> Option<(String, bool)> {
        let Element::Paragraph(Paragraph { rect, lines }) = element else {
            return None;
        };
        let sheet = page.layout.rect;
        let margin = sheet.height() / 8.0;
        let inside = rect.y0 > sheet.y0 + margin && rect.y1 < sheet.y1 - margin;
        if inside || lines.len() > 3 {
            return None;
        }
        let mut text = String::new();
        for c in plain_text(lines).chars() {
            if !c.is_numeric() {
                text.push(c);
            } else if !text.ends_with('#') {
                text.push('#');
            }
        }
        Some((text, line_size(lines) > self.body * 1.1))
    }

    fn repeats(&self, page: &Page, element: &Element) -> bool {
        self.edge_line(page, element)
            .is_some_and(|(line, _)| self.repeated.contains(&line))
    }

    /// Whether `lines` are few and larger than the body.
    fn is_large(&self, lines: &[Line]) -> bool {
        is_short(lines) && line_size(lines) > self.body * 1.15
    }

    /// The level of the heading `lines` are, 1 at the top.
    fn heading(&self, lines: &[Line]) -> Option<usize> {
        if self.is_large(lines) {
            let size = half_points(line_size(lines));
            let level = self.headings.iter().position(|heading| *heading == size)?;
            return Some((level + 1).min(5));
        }
        let [line] = lines else {
            return None;
        };
        let text = plain_text(lines);
        let sentence = text.ends_with(['.', ',', ';', ':']);
        if sentence || line.size < self.body * 0.95 || !text.contains(char::is_alphabetic) {
            return None;
        }
        // Emphasis alone may be a remark; a section number before it makes it a heading.
        let numbered = text.starts_with(|c: char| c.is_ascii_digit());
        let deeper = match emphasis(line)? {
            Emphasis::Bold => 1,
            Emphasis::Italic if numbered => 2,
            Emphasis::Italic => return None,
        };
        Some((self.headings.len() + deeper).min(6))
    }

    /// `blocks` with each paragraph that a column, page foot or figure cut in two made whole.
    fn joined(&self, blocks: Vec<Block>) -> Vec<Block> {
        let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
        for block in blocks {
            if let (Some(Block::Prose(before) | Block::Item(_, before)), Block::Prose(after)) =
                (out.last_mut(), &block)
                && after.starts_with(char::is_lowercase)
                && !before.ends_with(['.', '?', '!', ':', ';', '*'])
            {
                self.end_line(before, after);
                before.push_str(after);
            } else {
                out.push(block);
            }
        }
        out
    }

    fn paragraph(&self, lines: &[Line]) -> Vec<Block> {
        pieces(lines)
            .into_iter()
            .filter_map(|lines| self.piece(lines))
            .collect()
    }

    fn piece(&self, lines: &[Line]) -> Option<Block> {
        let first = lines.first()?;
        if lines.len() > 1 && lines.iter().flat_map(|line| &line.runs).all(|run| run.mono) {
            return Some(Block::Text(code(lines)));
        }
        let heading = self.heading(lines);
        if heading.is_none()
            && let Some((marker, skip)) = list_marker(first)
        {
            let text = self.inline(lines, skip);
            return Some(Block::Item(first.rect.x0, format!("{marker} {text}")));
        }
        if let Some(level) = heading {
            let plain = plain_text(lines);
            return Some(Block::Text(format!(
                "{} {}",
                "#".repeat(level),
                escaped(&plain)
            )));
        }
        let text = self.inline(lines, 0);
        (!text.is_empty()).then(|| {
            // Would be read as a heading, quote or list the page does not show.
            let cut = text.starts_with(['#', '>', '+', '-', '=']);
            Block::Prose(if cut { format!("\\{text}") } else { text })
        })
    }

    /// `table` as a Markdown table, or its text when it is only a frame round it.
    fn table(&self, table: &Table) -> Vec<Block> {
        let grid = &table.geometry;
        let mut grid_rows = vec![vec![String::new(); grid.widths.len()]; grid.heights.len()];
        for (cell, paragraphs) in grid.cells.iter().zip(&table.cells) {
            let mut text: Vec<String> = Vec::new();
            for element in rows(reading_order(paragraphs.iter().map(Placed::text).collect())) {
                if let Placing::Paragraph(paragraph) = element {
                    text.extend(
                        pieces(&paragraph.lines)
                            .into_iter()
                            .map(|lines| self.inline(lines, 0).replace('|', "\\|")),
                    );
                }
            }
            text.retain(|text| !text.is_empty());
            if let Some(place) = grid_rows
                .get_mut(cell.row)
                .and_then(|row| row.get_mut(cell.column))
            {
                *place = text.join("<br>");
            }
        }
        grid_rows.retain(|row| row.iter().any(|cell| !cell.is_empty()));
        let used: Vec<usize> = (0..grid.widths.len())
            .filter(|&column| grid_rows.iter().any(|row| !row[column].is_empty()))
            .collect();
        if grid_rows.len() < 2 || used.len() < 2 {
            let text = table.cells.iter().flatten().map(Placed::text).collect();
            return rows(reading_order(text))
                .into_iter()
                .flat_map(|element| match element {
                    Placing::Paragraph(paragraph) => self.paragraph(&paragraph.lines),
                    Placing::Table(_) => Vec::new(),
                })
                .collect();
        }
        let mut out = String::new();
        for (number, row) in grid_rows.iter().enumerate() {
            for &column in &used {
                let _ = write!(out, "| {} ", row[column]);
            }
            out.push_str("|\n");
            if number == 0 {
                out.push_str(&"| --- ".repeat(used.len()));
                out.push_str("|\n");
            }
        }
        out.pop();
        vec![Block::Text(out)]
    }

    /// `lines` as one run of text, without its first `skip` characters.
    fn inline(&self, lines: &[Line], mut skip: usize) -> String {
        let mut spans: Vec<(Look, String)> = Vec::new();
        for (number, line) in lines.iter().enumerate() {
            if number > 0 {
                self.join(&mut spans, line);
            }
            for run in &line.runs {
                let mut chars = run.text.chars();
                while skip > 0 && chars.next().is_some() {
                    skip -= 1;
                }
                let look = Look::of(run, line);
                match spans.last_mut() {
                    Some((last, text)) if *last == look => text.push_str(chars.as_str()),
                    _ => spans.push((look, chars.as_str().to_owned())),
                }
            }
        }
        let mut out = String::new();
        for (look, text) in &spans {
            look.write(&mut out, text);
        }
        let out: Vec<&str> = out.split_whitespace().collect();
        out.join(" ")
    }

    /// Ends the line `spans` hold before `next`: a space, or nothing where a word was cut.
    fn join(&self, spans: &mut [(Look, String)], next: &Line) {
        if let Some((_, text)) = spans.last_mut() {
            let after = next.runs.first().map_or("", |run| run.text.trim_start());
            self.end_line(text, after);
        }
    }

    fn end_line(&self, text: &mut String, after: &str) {
        text.truncate(text.trim_end().len());
        let cut = text
            .strip_suffix(['-', '\u{ad}', '\u{2010}'])
            .filter(|before| {
                before.ends_with(char::is_alphabetic) && after.starts_with(char::is_lowercase)
            });
        let Some(before) = cut else {
            text.push(' ');
            return;
        };
        let head = before.rsplit(char::is_whitespace).next().unwrap_or(before);
        let tail = after.split(char::is_whitespace).next().unwrap_or(after);
        let whole = bare_word(&format!("{head}-{tail}"));
        if !self.hyphenated.contains(&whole) {
            text.truncate(before.len());
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Emphasis {
    Bold,
    Italic,
}

/// The emphasis all of `line` has.
fn emphasis(line: &Line) -> Option<Emphasis> {
    let all = |has: fn(&Run) -> bool| {
        let mut runs = line.runs.iter().filter(|run| !run.text.trim().is_empty());
        runs.all(|run| has(run) && !run.mono)
    };
    if all(|run| run.bold) {
        Some(Emphasis::Bold)
    } else if all(|run| run.italic) {
        Some(Emphasis::Italic)
    } else {
        None
    }
}

/// How a run looks beside the text around it.
#[derive(Clone, PartialEq)]
struct Look {
    bold: bool,
    italic: bool,
    mono: bool,
    /// Raised above the line (1), below it (-1), or on it.
    raised: i8,
    link: Option<Arc<str>>,
}

impl Look {
    fn of(run: &Run, line: &Line) -> Look {
        let small = run.size < line.size * 0.85;
        let raised = if small && run.rise > line.size * 0.1 {
            1
        } else if small && run.rise < -line.size * 0.05 {
            -1
        } else {
            0
        };
        Look {
            bold: run.bold,
            italic: run.italic,
            mono: run.mono,
            raised,
            link: run.link.clone(),
        }
    }

    /// Writes `text` in its marks, which stand against its first and last letters: a space
    /// inside them would undo them. A lone letter keeps no emphasis: in a formula every
    /// letter would have it.
    fn write(&self, out: &mut String, text: &str) {
        let inner = text.trim();
        if inner.is_empty() {
            out.push_str(text);
            return;
        }
        let start = text.len() - text.trim_start().len();
        out.push_str(&text[..start]);
        let word = inner.chars().filter(|c| c.is_alphanumeric()).count() > 1;
        let (open, close) = match (word && self.bold, word && self.italic, self.raised) {
            (_, _, 1) => ("<sup>", "</sup>"),
            (_, _, -1) => ("<sub>", "</sub>"),
            (true, true, _) => ("***", "***"),
            (true, false, _) => ("**", "**"),
            (false, true, _) => ("*", "*"),
            (false, false, _) => ("", ""),
        };
        let link = self
            .link
            .as_ref()
            .map(|uri| uri.replace(' ', "%20").replace(')', "%29"));
        if link.is_some() {
            out.push('[');
        }
        if self.mono && !inner.contains('`') {
            let _ = write!(out, "`{inner}`");
        } else {
            let _ = write!(out, "{open}{}{close}", escaped(inner));
        }
        if let Some(uri) = link {
            let _ = write!(out, "]({uri})");
        }
        out.push_str(&text[start + inner.len()..]);
    }
}

/// `text` with the characters Markdown would read as marks written out.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut before = ' ';
    while let Some(c) = chars.next() {
        let after = chars.peek().copied().unwrap_or(' ');
        let marks = match c {
            '\\' | '*' | '`' => true,
            '_' => !(before.is_alphanumeric() && after.is_alphanumeric()),
            '<' => after.is_alphabetic() || matches!(after, '/' | '!'),
            _ => false,
        };
        if marks {
            out.push('\\');
        }
        out.push(c);
        before = c;
    }
    out
}

fn half_points(size: f64) -> i64 {
    (size * 2.0).round() as i64
}

fn bare_word(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

fn lines(element: &Element) -> Vec<&Line> {
    match element {
        Element::Paragraph(paragraph) => paragraph.lines.iter().collect(),
        Element::Table(table) => table
            .cells
            .iter()
            .flatten()
            .flat_map(|paragraph| &paragraph.lines)
            .collect(),
    }
}

fn plain_text(lines: &[Line]) -> String {
    let text: Vec<String> = lines
        .iter()
        .map(|line| line.runs.iter().map(|run| run.text.as_str()).collect())
        .collect();
    let words: Vec<&str> = text
        .iter()
        .flat_map(|line| line.split_whitespace())
        .collect();
    words.join(" ")
}

/// The size most of the letters of `lines` have.
fn line_size(lines: &[Line]) -> f64 {
    let mut sizes: BTreeMap<i64, usize> = BTreeMap::new();
    for run in lines.iter().flat_map(|line| &line.runs) {
        *sizes.entry(half_points(run.size)).or_default() += run.text.trim().chars().count();
    }
    sizes
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map_or(0.0, |(size, _)| size as f64 / 2.0)
}

/// Whether `lines` are no more than a heading would be, with a letter among them.
fn is_short(lines: &[Line]) -> bool {
    let text = || lines.iter().flat_map(|line| &line.runs);
    lines.len() <= 3
        && text().map(|run| run.text.chars().count()).sum::<usize>() <= 200
        && text().any(|run| run.text.contains(char::is_alphabetic))
}

/// `lines` as a code block, each line as far in as it stands on the page.
fn code(lines: &[Line]) -> String {
    let left = lines
        .iter()
        .map(|line| line.rect.x0)
        .fold(f64::INFINITY, f64::min);
    let mut out = "```\n".to_owned();
    for line in lines {
        let text: String = line.runs.iter().map(|run| run.text.as_str()).collect();
        let letters = text.chars().count().max(1) as f64;
        let letter = (line.rect.width() / letters).max(1.0);
        let indent = ((line.rect.x0 - left) / letter).round() as usize;
        let _ = writeln!(out, "{}{}", " ".repeat(indent), text.trim_end());
    }
    out.push_str("```");
    out
}

/// The Markdown marker of the list item `line` begins, and the characters it takes on the page.
fn list_marker(line: &Line) -> Option<(String, usize)> {
    let text: String = line.runs.iter().map(|run| run.text.as_str()).collect();
    let mut chars = text.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let spaces = |rest: &str| rest.chars().take_while(|c| c.is_whitespace()).count();
    if matches!(
        first,
        '•' | '◦' | '▪' | '▫' | '‣' | '●' | '○' | '■' | '□' | '➢' | '➤' | '\u{f0b7}' | '\u{f0a7}'
    ) || (matches!(first, '-' | '–' | '*') && rest.starts_with(char::is_whitespace))
    {
        return Some(("-".to_owned(), 1 + spaces(rest)));
    }
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let after = &text[digits..];
    let marked = (1..=3).contains(&digits)
        && after.starts_with(['.', ')'])
        && after[1..].starts_with(char::is_whitespace);
    marked.then(|| {
        (
            format!("{}.", &text[..digits]),
            digits + 1 + spaces(&after[1..]),
        )
    })
}

/// The paragraphs a reader sees in `paragraph`, a column of evenly spaced lines: one begins at a
/// list marker, after a heading of one line, at a first line set in or, where the lines after it are, set out, and after a
/// line that ends short of where the next word would have fitted.
fn pieces(lines: &[Line]) -> Vec<&[Line]> {
    let left = lines
        .iter()
        .map(|line| line.rect.x0)
        .fold(f64::INFINITY, f64::min);
    let right = lines
        .iter()
        .map(|line| line.rect.x1)
        .fold(f64::NEG_INFINITY, f64::max);
    let set_in = |line: &Line| line.rect.x0 - left > line.size * 0.8;
    let inner = lines.iter().filter(|line| set_in(line)).count();
    let hanging = inner * 2 >= lines.len();
    let listed = lines.iter().any(|line| list_marker(line).is_some());
    let mut starts = vec![0];
    for (number, pair) in lines.windows(2).enumerate() {
        let [before, line] = pair else {
            continue;
        };
        let alone = number == *starts.last().unwrap_or(&0) && emphasis(before).is_some();
        let begins = if list_marker(line).is_some() {
            true
        } else if alone && emphasis(line) != emphasis(before) {
            // A heading of one line over the text it heads.
            true
        } else if hanging {
            !set_in(line) && (set_in(before) || inner > 0)
        } else if listed {
            false
        } else {
            (set_in(line) && !set_in(before))
                || (lines.len() > 2 && right - before.rect.x1 > first_word_width(line) * 1.5)
        };
        if begins {
            starts.push(number + 1);
        }
    }
    starts.push(lines.len());
    starts
        .windows(2)
        .map(|pair| &lines[pair[0]..pair[1]])
        .filter(|lines| !lines.is_empty())
        .collect()
}

/// About how wide the first word of `line` and a space are.
fn first_word_width(line: &Line) -> f64 {
    let text: String = line.runs.iter().map(|run| run.text.as_str()).collect();
    let word = text.split_whitespace().next().unwrap_or("").chars().count();
    line.rect.width() * (word + 1) as f64 / text.chars().count().max(1) as f64
}

/// A paragraph or table and where it stands.
struct Placed<'a> {
    rect: Rect,
    what: Placing<'a>,
}

enum Placing<'a> {
    Paragraph(Cow<'a, Paragraph>),
    Table(&'a Table),
}

impl<'a> Placed<'a> {
    fn of(element: &'a Element) -> Placed<'a> {
        match element {
            Element::Paragraph(paragraph) => Placed::text(paragraph),
            Element::Table(table) => Placed {
                rect: table.geometry.rect,
                what: Placing::Table(table),
            },
        }
    }

    fn text(paragraph: &'a Paragraph) -> Placed<'a> {
        Placed {
            rect: paragraph.rect,
            what: Placing::Paragraph(Cow::Borrowed(paragraph)),
        }
    }
}

/// `elements`, in reading order, with lines that stand side by side on one baseline, a label
/// and its value or a title and its page, made one line.
fn rows(elements: Vec<Placed<'_>>) -> Vec<Placing<'_>> {
    let mut out: Vec<Placing<'_>> = Vec::with_capacity(elements.len());
    for element in elements {
        if let (Some(Placing::Paragraph(before)), Placing::Paragraph(after)) =
            (out.last_mut(), &element.what)
            && let ([left], [right]) = (before.lines.as_slice(), after.lines.as_slice())
            && (left.baseline - right.baseline).abs() < 1.0
            && left.rect.x1 <= right.rect.x0
        {
            let before = before.to_mut();
            before.rect = before.rect.union(&after.rect);
            for line in &mut before.lines {
                line.rect = line.rect.union(&right.rect);
                line.size = line.size.max(right.size);
                if let Some(run) = line.runs.last_mut() {
                    run.text.push(' ');
                }
                line.runs.extend(right.runs.iter().cloned());
            }
        } else {
            out.push(element.what);
        }
    }
    out
}

/// `elements` as a reader takes them: down each column in turn where the page has columns, with
/// what runs across them read where it stands.
fn reading_order(elements: Vec<Placed<'_>>) -> Vec<Placed<'_>> {
    let Some(gutter) = gutter(&elements) else {
        return across_rows(elements);
    };
    let count = elements.len();
    let across =
        |element: &Placed<'_>| element.rect.x0 < gutter - 2.0 && element.rect.x1 > gutter + 2.0;
    let (mut spanning, mut rest): (Vec<_>, Vec<_>) = elements.into_iter().partition(across);
    spanning.sort_by(|a, b| a.rect.y0.total_cmp(&b.rect.y0));
    let middle = |rect: Rect| (rect.y0 + rect.y1) / 2.0;
    let mut out = Vec::with_capacity(spanning.len() + rest.len());
    for divider in spanning.into_iter().map(Some).chain([None]) {
        let end = divider
            .as_ref()
            .map_or(f64::INFINITY, |divider| middle(divider.rect));
        let (above, below): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .partition(|element| middle(element.rect) < end);
        rest = below;
        let (left, right): (Vec<_>, Vec<_>) = above
            .into_iter()
            .partition(|element| element.rect.x1 <= gutter + 2.0);
        for column in [left, right] {
            // Letters finer than the gap is measured can all fall on one side of it.
            let whole = column.len() == count;
            out.extend(if whole {
                across_rows(column)
            } else {
                reading_order(column)
            });
        }
        out.extend(divider);
    }
    out
}

/// `elements` from top to bottom, those that begin at one height read across.
fn across_rows(mut elements: Vec<Placed<'_>>) -> Vec<Placed<'_>> {
    elements.sort_by(|a, b| a.rect.y0.total_cmp(&b.rect.y0));
    let mut row = 0;
    for end in 1..=elements.len() {
        let same = |at: usize| elements[at].rect.y0 - elements[row].rect.y0 < SAME_EDGE;
        if end == elements.len() || !same(end) {
            elements[row..end].sort_by(|a, b| a.rect.x0.total_cmp(&b.rect.x0));
            row = end;
        }
    }
    elements
}

/// Where the gap between two columns of prose stands: few lines cross it, and the lines on each
/// side stand beside each other and mostly fill their column. Labels beside their values do not,
/// and are read row by row.
fn gutter(elements: &[Placed<'_>]) -> Option<f64> {
    let rects: Vec<Rect> = elements
        .iter()
        .flat_map(|element| match &element.what {
            Placing::Paragraph(paragraph) => paragraph.lines.iter().map(|line| line.rect).collect(),
            Placing::Table(_) => vec![element.rect],
        })
        .collect();
    let left_edge = rects.iter().map(|r| r.x0).fold(f64::INFINITY, f64::min);
    let right_edge = rects.iter().map(|r| r.x1).fold(f64::NEG_INFINITY, f64::max);
    let width = right_edge - left_edge;
    let mut edges: Vec<i64> = rects
        .iter()
        .map(|rect| rect.x0)
        .filter(|x| (left_edge + width * 0.2..=left_edge + width * 0.8).contains(x))
        .map(|x| x.round() as i64)
        .collect();
    edges.sort_unstable();
    edges.dedup();
    edges
        .into_iter()
        .filter_map(|edge| {
            let edge = edge as f64 - 1.0;
            let left: Vec<&Rect> = rects.iter().filter(|r| r.x1 <= edge + 1.0).collect();
            let right: Vec<&Rect> = rects.iter().filter(|r| r.x0 >= edge - 1.0).collect();
            let crossing = rects.len() - left.len() - right.len();
            let filled = |side: &[&Rect], room: f64| {
                side.iter().map(|r| r.width()).sum::<f64>() >= room * side.len() as f64 * 0.5
            };
            let top = |side: &[&Rect]| side.iter().map(|r| r.y0).fold(f64::INFINITY, f64::min);
            let bottom =
                |side: &[&Rect]| side.iter().map(|r| r.y1).fold(f64::NEG_INFINITY, f64::max);
            let columns = left.len() >= 4
                && right.len() >= 4
                && crossing * 5 <= rects.len() * 2
                && filled(&left, edge - left_edge)
                && filled(&right, right_edge - edge)
                && top(&left).max(top(&right)) < bottom(&left).min(bottom(&right));
            columns.then_some((crossing, left.len().abs_diff(right.len()), edge))
        })
        .min_by_key(|(crossing, uneven, _)| (*crossing, *uneven))
        .map(|(_, _, edge)| edge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_cut_after_a_space_of_several_bytes_is_joined() {
        let style = Style {
            body: 12.0,
            headings: Vec::new(),
            hyphenated: HashSet::from(["well-known".to_owned()]),
            repeated: HashSet::new(),
        };
        for (line, next, joined) in [
            ("foo\u{a0}exam-", "ple runs", "foo\u{a0}exam"),
            ("foo\u{3000}well-", "known\u{202f}it", "foo\u{3000}well-"),
            ("exam-", "ple", "exam"),
        ] {
            let mut text = line.to_owned();
            style.end_line(&mut text, next);
            assert_eq!(text, joined);
        }
    }
}
