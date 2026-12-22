//! A sheet cut into printed pages and drawn: the grid of cells with their fills, text,
//! and borders, conditional formats, print titles, gridlines and headings when printed,
//! headers and footers, and the sheet's drawings.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use goat_common::GoatError;
use pdf_compose::print::{
    Block, Cap, Color, Composer, Decoration, Display, Group, Inline, Item, Join, Kind, LineHeight,
    Matrix, PageOut, Paint, Path, Shape, Stroke, Style, VAlign, WhiteSpace, measure,
};

use crate::drawing::{self, Ctx};
use crate::numfmt;
use crate::report::Warnings;
use crate::xml::{Ns, Xml};

use super::cells::{Cell, Range, Sheet, Value};
use super::cf::{Applied, Formats};
use super::styles::{Borders, Edge, Font, Xf};
use super::{ImageCache, Workbook};

/// Px between a cell's edge and its text.
const PAD: f32 = 2.0;
const PX_PER_INCH: f32 = 96.0;

/// The paper of a `paperSize` code, portrait, in inches.
fn paper(code: u32) -> (f32, f32) {
    let mm = |w: f32, h: f32| (w / 25.4, h / 25.4);
    match code {
        3 | 17 => (11.0, 17.0),
        4 => (17.0, 11.0),
        5 => (8.5, 14.0),
        6 => (5.5, 8.5),
        7 => (7.25, 10.5),
        8 => mm(297.0, 420.0),
        9 | 10 => mm(210.0, 297.0),
        11 => mm(148.0, 210.0),
        12 => mm(250.0, 353.0),
        13 => mm(176.0, 250.0),
        14 => (8.5, 13.0),
        15 => mm(215.0, 275.0),
        16 => (10.0, 14.0),
        18 => (8.5, 11.0),
        25 => (17.0, 22.0),
        26 => (22.0, 34.0),
        27 => (34.0, 44.0),
        66 => mm(420.0, 594.0),
        70 => mm(105.0, 148.0),
        _ => (8.5, 11.0),
    }
}

/// Text laid out once: its natural width, height, baseline, and items at (0, 0).
struct Laid {
    width: f32,
    height: f32,
    items: Vec<Item>,
}

/// One printed page of a sheet: the bands of columns and rows it shows.
struct PagePlan {
    cols: (u32, u32),
    rows: (u32, u32),
}

/// What printing a sheet needs throughout.
struct Printer<'b, 'p> {
    book: &'b Workbook<'p>,
    /// The widest digit of the default font, px.
    digit: f32,
    styles: HashMap<String, Rc<Style>>,
    texts: HashMap<(Rc<str>, String, u32), Rc<Laid>>,
}

fn font_key(font: &Font) -> String {
    format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        font.name,
        font.size,
        font.bold,
        font.italic,
        font.underline,
        font.strike,
        font.color,
        font.vertical
    )
}

impl<'b, 'p> Printer<'b, 'p> {
    fn new(book: &'b Workbook<'p>, composer: &mut Composer) -> Self {
        let mut printer = Self {
            book,
            digit: 7.0,
            styles: HashMap::new(),
            texts: HashMap::new(),
        };
        let font = book.styles.default_font();
        let style = printer.style(composer, &font);
        let digits = printer.laid(composer, &style, "0123456789", None);
        printer.digit = (digits.width / 10.0).round().max(1.0);
        printer
    }

    /// The compose style of a cell font.
    fn style(&mut self, composer: &mut Composer, font: &Font) -> Rc<Style> {
        let key = font_key(font);
        if let Some(style) = self.styles.get(&key) {
            return Rc::clone(style);
        }
        let name = font.name.clone().unwrap_or_else(|| {
            self.book
                .theme
                .font("+mn-lt")
                .unwrap_or("Calibri")
                .to_owned()
        });
        let family = composer.fonts.intern(crate::fonts::chain(&[name], &[]));
        let mut style = Style::new(family);
        style.display = Display::Block;
        style.white_space = WhiteSpace::Pre;
        let mut size = font.size.unwrap_or(11.0) * 4.0 / 3.0;
        match font.vertical.as_deref() {
            Some("superscript") => {
                style.vertical_align = VAlign::Super;
                size *= 0.65;
            }
            Some("subscript") => {
                style.vertical_align = VAlign::Sub;
                size *= 0.65;
            }
            _ => {}
        }
        style.font_size = size.max(1.0);
        style.weight = if font.bold == Some(true) { 700 } else { 400 };
        style.italic = font.italic == Some(true);
        style.color = font.color.unwrap_or(Color::BLACK);
        style.decoration = Decoration {
            underline: font.underline == Some(true),
            overline: false,
            line_through: font.strike == Some(true),
        };
        style.line_height = LineHeight::Normal;
        let style = Rc::new(style);
        self.styles.insert(key, Rc::clone(&style));
        style
    }

    /// `text` laid out in `style`, wrapped at `wrap` px when given.
    fn laid(
        &mut self,
        composer: &mut Composer,
        style: &Rc<Style>,
        text: &str,
        wrap: Option<f32>,
    ) -> Rc<Laid> {
        let key = (
            Rc::from(text),
            format!("{:p}", Rc::as_ptr(style)),
            wrap.map_or(u32::MAX, f32::to_bits),
        );
        if let Some(found) = self.texts.get(&key) {
            return Rc::clone(found);
        }
        let mut block_style = (**style).clone();
        if wrap.is_some() {
            block_style.white_space = WhiteSpace::PreWrap;
            block_style.break_words = true;
        }
        let block_style = Rc::new(block_style);
        let block = Block::new(
            Rc::clone(&block_style),
            Kind::Inline(vec![Inline::Text(text.to_owned(), Rc::clone(&block_style))]),
        );
        let laid = measure(
            &mut composer.fonts,
            &composer.images,
            &block,
            wrap.unwrap_or(1.0e6),
        );
        let width = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        let laid = Rc::new(Laid {
            width,
            height: laid.height,
            items: laid.items,
        });
        self.texts.insert(key, Rc::clone(&laid));
        laid
    }

    /// Rich text laid out with each run in its font.
    fn laid_rich(
        &mut self,
        composer: &mut Composer,
        base: &Font,
        rich: &super::cells::Rich,
        wrap: Option<f32>,
    ) -> Rc<Laid> {
        let base_style = self.style(composer, base);
        let mut block_style = (*base_style).clone();
        if wrap.is_some() {
            block_style.white_space = WhiteSpace::PreWrap;
            block_style.break_words = true;
        }
        let block_style = Rc::new(block_style);
        let mut inlines = Vec::new();
        for (range, font) in &rich.runs {
            let mut merged = base.clone();
            merged.merge(font);
            let style = self.style(composer, &merged);
            let mut inline_style = (*style).clone();
            inline_style.display = Display::Inline;
            if let Some(text) = rich.text.get(range.clone()) {
                inlines.push(Inline::Text(text.to_owned(), Rc::new(inline_style)));
            }
        }
        let block = Block::new(block_style, Kind::Inline(inlines));
        let laid = measure(
            &mut composer.fonts,
            &composer.images,
            &block,
            wrap.unwrap_or(1.0e6),
        );
        let width = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        Rc::new(Laid {
            width,
            height: laid.height,
            items: laid.items,
        })
    }

    /// A column width in characters as px.
    fn chars_to_px(&self, width: f32) -> f32 {
        let digit = self.digit;
        (((256.0 * width + (128.0 / digit).trunc()) / 256.0) * digit).trunc()
    }

    fn column_px(&self, sheet: &Sheet, col: u32) -> f32 {
        match sheet.col_spec(col) {
            Some(spec) if spec.hidden => 0.0,
            Some(spec) => spec.width.map_or_else(
                || self.default_column_px(sheet),
                |width| self.chars_to_px(width),
            ),
            None => self.default_column_px(sheet),
        }
    }

    fn default_column_px(&self, sheet: &Sheet) -> f32 {
        if let Some(width) = sheet.default_col_width {
            return self.chars_to_px(width);
        }
        // The base width in digits plus margins, rounded up to a multiple of 8 px.
        let base = sheet.base_col_width.unwrap_or(8.0);
        let px = (base * self.digit + 5.0).trunc();
        (px / 8.0).ceil() * 8.0
    }
}

/// The format of a cell, its row, or its column.
fn xf_of<'s>(
    book: &'s Workbook<'_>,
    sheet: &Sheet,
    col: u32,
    row: u32,
    cell: Option<&Cell>,
) -> Option<&'s Xf> {
    let index = cell
        .map(|c| c.style)
        .or_else(|| sheet.row(row).and_then(|r| r.style))
        .or_else(|| sheet.col_spec(col).map(|c| c.style))?;
    book.styles.xf(index)
}

/// Whether a format draws anything on an empty cell.
fn visible_format(book: &Workbook<'_>, xf: &Xf) -> bool {
    book.styles.fills.get(xf.fill).copied().flatten().is_some()
        || book.styles.borders.get(xf.border).is_some_and(|b| {
            b.left.is_some() || b.right.is_some() || b.top.is_some() || b.bottom.is_some()
        })
}

/// The range a sheet prints when it names no print area: every cell with a value or a
/// visible format, every merge, and every drawing anchor.
fn used_range(book: &Workbook<'_>, sheet: &Sheet, anchors: &[Range]) -> Option<Range> {
    let mut found: Option<Range> = None;
    let mut grow = |col: u32, row: u32| {
        let range = found.get_or_insert(Range::cell(col, row));
        range.c1 = range.c1.min(col);
        range.c2 = range.c2.max(col);
        range.r1 = range.r1.min(row);
        range.r2 = range.r2.max(row);
    };
    for row in &sheet.rows {
        for cell in &row.cells {
            let shown = !cell.value.is_empty()
                || book
                    .styles
                    .xf(cell.style)
                    .is_some_and(|xf| visible_format(book, xf));
            if shown {
                grow(cell.col, row.index);
            }
        }
    }
    for merge in &sheet.merges {
        if sheet
            .cell(merge.c1, merge.r1)
            .is_some_and(|c| !c.value.is_empty())
        {
            grow(merge.c1, merge.r1);
            grow(merge.c2, merge.r2);
        }
    }
    for anchor in anchors {
        grow(anchor.c1, anchor.r1);
        grow(anchor.c2, anchor.r2);
    }
    found.map(|mut range| {
        // Printing starts at A1 when the data does not start far from it.
        range.c1 = 0;
        range.r1 = 0;
        range
    })
}

/// A drawing on a sheet: its anchor in sheet px and its element.
struct Anchor {
    cells: Range,
    rect: [f32; 4],
    node: crate::xml::NodeId,
}

/// The sheet's drawing part, its relationships, and its anchors.
struct Drawings {
    part: String,
    xml: Xml,
    rels: crate::package::Rels,
    anchors: Vec<Anchor>,
}

fn emu(xml: &Xml, node: crate::xml::NodeId, name: &str) -> f32 {
    xml.child(node, Ns::Xdr, name)
        .map_or(0.0, |n| drawing::emu(xml.text(n).trim()))
}

fn index_of(xml: &Xml, node: crate::xml::NodeId, name: &str) -> u32 {
    xml.child(node, Ns::Xdr, name)
        .and_then(|n| xml.text(n).trim().parse().ok())
        .unwrap_or(0)
}

/// Positions in sheet px of column and row boundaries, from the sheet's sizes.
struct Grid {
    xs: Vec<f32>,
    ys: Vec<f32>,
}

impl Grid {
    fn x(&self, col: u32) -> f32 {
        let col = col as usize;
        if col < self.xs.len() {
            self.xs[col]
        } else {
            let last = self.xs.len().saturating_sub(1);
            let step = if last > 0 {
                self.xs[last] - self.xs[last - 1]
            } else {
                64.0
            };
            self.xs[last] + step * (col - last) as f32
        }
    }

    fn y(&self, row: u32) -> f32 {
        let row = row as usize;
        if row < self.ys.len() {
            self.ys[row]
        } else {
            let last = self.ys.len().saturating_sub(1);
            let step = if last > 0 {
                self.ys[last] - self.ys[last - 1]
            } else {
                20.0
            };
            self.ys[last] + step * (row - last) as f32
        }
    }

    fn w(&self, col: u32) -> f32 {
        self.x(col + 1) - self.x(col)
    }

    fn h(&self, row: u32) -> f32 {
        self.y(row + 1) - self.y(row)
    }
}

fn load_drawings(book: &Workbook<'_>, index: usize, sheet: &Sheet) -> Option<Drawings> {
    let id = sheet.drawing.as_ref()?;
    let sheet_part = book.sheets.get(index)?.part.clone()?;
    let rels = book.package.rels(&sheet_part).ok()?;
    let part = rels.get(id)?.target.clone();
    let xml = book.package.xml(&part).ok()?;
    let drawing_rels = book.package.rels(&part).unwrap_or_default();
    let root = xml.root();
    let mut anchors = Vec::new();
    for anchor in xml.children(root) {
        let local = xml.local(anchor);
        let content = xml.children(anchor).find(|&c| {
            matches!(
                xml.local(c),
                "pic" | "sp" | "graphicFrame" | "grpSp" | "cxnSp" | "AlternateContent"
            )
        });
        let Some(node) = content else { continue };
        let from = xml.child(anchor, Ns::Xdr, "from");
        let (cells, rect) = match local {
            "twoCellAnchor" | "oneCellAnchor" => {
                let Some(from) = from else { continue };
                let c1 = index_of(&xml, from, "col");
                let r1 = index_of(&xml, from, "row");
                let (c2, r2) = xml.child(anchor, Ns::Xdr, "to").map_or((c1, r1), |to| {
                    (index_of(&xml, to, "col"), index_of(&xml, to, "row"))
                });
                (Range { c1, r1, c2, r2 }, [0.0; 4])
            }
            "absoluteAnchor" => {
                let pos = xml.child(anchor, Ns::Xdr, "pos");
                let ext = xml.child(anchor, Ns::Xdr, "ext");
                let attr = |n: Option<crate::xml::NodeId>, name: &str| {
                    n.and_then(|n| xml.attr(n, Ns::None, name))
                        .map_or(0.0, |v| drawing::emu(&v))
                };
                (
                    Range::cell(0, 0),
                    [
                        attr(pos, "x"),
                        attr(pos, "y"),
                        attr(ext, "cx"),
                        attr(ext, "cy"),
                    ],
                )
            }
            _ => continue,
        };
        anchors.push(Anchor { cells, rect, node });
    }
    Some(Drawings {
        part,
        xml,
        rels: drawing_rels,
        anchors,
    })
}

/// The last column text reaches when it runs from its cell through empty neighbours past
/// `last`, the last used column: left-aligned, unwrapped text in a row's last cell.
fn overflow_end(
    printer: &mut Printer<'_, '_>,
    composer: &mut Composer,
    sheet: &Sheet,
    last: u32,
) -> u32 {
    let book = printer.book;
    let mut end = last;
    for row in &sheet.rows {
        let Some(cell) = row.cells.iter().rev().find(|c| !c.value.is_empty()) else {
            continue;
        };
        if !matches!(cell.value, Value::Text(_) | Value::Rich(_)) {
            continue;
        }
        let Some(xf) = book.styles.xf(cell.style) else {
            continue;
        };
        let horizontal = xf.align.horizontal.as_deref().unwrap_or("general");
        if xf.align.wrap || !matches!(horizontal, "general" | "left") || xf.align.rotation != 0.0 {
            continue;
        }
        let font = book.styles.fonts.get(xf.font).cloned().unwrap_or_default();
        let (text, _, _) = display(book, cell, book.styles.format_code(xf.num_fmt));
        // No glyph is wider than an em: text that short cannot pass the last column.
        let room: f32 = (cell.col..=last)
            .map(|col| printer.column_px(sheet, col))
            .sum();
        let em = font.size.unwrap_or(11.0) * 4.0 / 3.0;
        if text.chars().count() as f32 * em + 2.0 * PAD <= room {
            continue;
        }
        let style = printer.style(composer, &font);
        let mut need = printer.laid(composer, &style, &text, None).width + 2.0 * PAD;
        let mut col = cell.col;
        while col < 16_383 {
            let width = printer.column_px(sheet, col);
            if need <= width {
                break;
            }
            need -= width;
            col += 1;
        }
        end = end.max(col);
    }
    end
}

/// The cells a one-cell or absolute anchor covers, from its offset and size and the
/// sheet's column widths and row heights, so that the printed range takes it in.
fn extend_anchors(printer: &Printer<'_, '_>, sheet: &Sheet, drawings: &mut Drawings) {
    let xml = &drawings.xml;
    let row_px = |row: u32| {
        sheet
            .rows
            .binary_search_by_key(&row, |r| r.index)
            .ok()
            .and_then(|i| sheet.rows[i].height)
            .map_or(20.0, |pt| pt * 4.0 / 3.0)
    };
    // The cell a distance `offset` px past the start of column (row) `start` falls in.
    let walk = |start: u32, offset: f32, size: &dyn Fn(u32) -> f32, last: u32| {
        let mut index = start;
        let mut left = offset;
        while left > 0.0 && index < last {
            let step = size(index);
            if left < step {
                break;
            }
            left -= step.max(0.0);
            index += 1;
        }
        index
    };
    let column = |col: u32| printer.column_px(sheet, col);
    const LAST_COLUMN: u32 = 16_383;
    const LAST_ROW: u32 = 1_048_575;
    for anchor in &mut drawings.anchors {
        let node = anchor.node;
        let Some(parent) = xml.parent(node) else {
            continue;
        };
        let local = xml.local(parent);
        let ext = xml.child(parent, Ns::Xdr, "ext");
        let size = |name: &str| {
            ext.and_then(|e| xml.attr(e, Ns::None, name))
                .map_or(0.0, |v| drawing::emu(&v))
        };
        match local {
            "oneCellAnchor" => {
                let Some(from) = xml.child(parent, Ns::Xdr, "from") else {
                    continue;
                };
                let col_off = xml
                    .child(from, Ns::Xdr, "colOff")
                    .map_or(0.0, |n| drawing::emu(&xml.text(n)));
                let row_off = xml
                    .child(from, Ns::Xdr, "rowOff")
                    .map_or(0.0, |n| drawing::emu(&xml.text(n)));
                anchor.cells.c2 = walk(anchor.cells.c1, col_off + size("cx"), &column, LAST_COLUMN);
                anchor.cells.r2 = walk(anchor.cells.r1, row_off + size("cy"), &row_px, LAST_ROW);
            }
            "absoluteAnchor" => {
                let pos = xml.child(parent, Ns::Xdr, "pos");
                let at = |name: &str| {
                    pos.and_then(|p| xml.attr(p, Ns::None, name))
                        .map_or(0.0, |v| drawing::emu(&v))
                };
                anchor.cells.c1 = walk(0, at("x"), &column, LAST_COLUMN);
                anchor.cells.r1 = walk(0, at("y"), &row_px, LAST_ROW);
                anchor.cells.c2 = walk(0, at("x") + size("cx"), &column, LAST_COLUMN);
                anchor.cells.r2 = walk(0, at("y") + size("cy"), &row_px, LAST_ROW);
            }
            _ => {}
        }
    }
}

/// Resolves each anchor's rectangle on the grid.
fn place_anchors(drawings: &mut Drawings, grid: &Grid) {
    let xml = &drawings.xml;
    let root = xml.root();
    let anchors: Vec<crate::xml::NodeId> = xml
        .children(root)
        .filter(|&a| {
            xml.children(a).any(|c| {
                matches!(
                    xml.local(c),
                    "pic" | "sp" | "graphicFrame" | "grpSp" | "cxnSp" | "AlternateContent"
                )
            })
        })
        .collect();
    for (anchor, node) in drawings.anchors.iter_mut().zip(anchors) {
        let local = xml.local(node);
        if local == "absoluteAnchor" {
            continue;
        }
        let Some(from) = xml.child(node, Ns::Xdr, "from") else {
            continue;
        };
        let x1 = grid.x(anchor.cells.c1) + emu(xml, from, "colOff");
        let y1 = grid.y(anchor.cells.r1) + emu(xml, from, "rowOff");
        let (x2, y2) = if local == "twoCellAnchor" {
            match xml.child(node, Ns::Xdr, "to") {
                Some(to) => (
                    grid.x(anchor.cells.c2) + emu(xml, to, "colOff"),
                    grid.y(anchor.cells.r2) + emu(xml, to, "rowOff"),
                ),
                None => (x1, y1),
            }
        } else {
            let ext = xml.child(node, Ns::Xdr, "ext");
            let size = |name: &str| {
                ext.and_then(|e| xml.attr(e, Ns::None, name))
                    .map_or(0.0, |v| drawing::emu(&v))
            };
            (x1 + size("cx"), y1 + size("cy"))
        };
        anchor.rect = [x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0)];
    }
}

/// The section texts of a header or footer and the formatting codes in them.
fn header_footer(
    printer: &mut Printer<'_, '_>,
    composer: &mut Composer,
    code: &str,
    page: i64,
    total: i64,
    sheet_name: &str,
) -> [Option<Rc<Laid>>; 3] {
    let mut sections: [Vec<Inline>; 3] = Default::default();
    let mut current = 1usize;
    let base_font = printer.book.styles.default_font();
    let mut font = base_font.clone();
    let mut text = String::new();
    let chars: Vec<char> = code.chars().collect();
    let mut index = 0;
    macro_rules! flush {
        () => {
            if !text.is_empty() {
                let style = printer.style(composer, &font);
                let mut inline = (*style).clone();
                inline.display = Display::Inline;
                sections[current].push(Inline::Text(std::mem::take(&mut text), Rc::new(inline)));
            }
        };
    }
    while index < chars.len() {
        let ch = chars[index];
        if ch != '&' || index + 1 >= chars.len() {
            text.push(ch);
            index += 1;
            continue;
        }
        let next = chars[index + 1];
        index += 2;
        match next {
            'L' | 'C' | 'R' => {
                flush!();
                current = match next {
                    'L' => 0,
                    'C' => 1,
                    _ => 2,
                };
            }
            'P' | 'N' => {
                let mut value = if next == 'P' { page } else { total };
                // `&P+1` and `&P-1` offset the number.
                if index < chars.len() && matches!(chars[index], '+' | '-') {
                    let sign = if chars[index] == '-' { -1 } else { 1 };
                    let start = index + 1;
                    let mut end = start;
                    while end < chars.len() && chars[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end > start {
                        let offset: i64 = chars[start..end]
                            .iter()
                            .collect::<String>()
                            .parse()
                            .unwrap_or(0);
                        value += sign * offset;
                        index = end;
                    }
                }
                text.push_str(&value.to_string());
            }
            'A' => text.push_str(sheet_name),
            'F' | 'Z' => text.push_str(printer.book.main.rsplit('/').next().unwrap_or("")),
            'D' => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64());
                let serial = now / 86_400.0 + 25_569.0;
                text.push_str(&numfmt::format(serial, "m/d/yyyy", false).text);
            }
            'T' => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64());
                let serial = now / 86_400.0 + 25_569.0;
                text.push_str(&numfmt::format(serial, "h:mm AM/PM", false).text);
            }
            '&' => text.push('&'),
            'B' => {
                flush!();
                font.bold = Some(font.bold != Some(true));
            }
            'I' => {
                flush!();
                font.italic = Some(font.italic != Some(true));
            }
            'U' | 'E' => {
                flush!();
                font.underline = Some(font.underline != Some(true));
            }
            'S' => {
                flush!();
                font.strike = Some(font.strike != Some(true));
            }
            'X' | 'Y' => {
                flush!();
                font.vertical = Some(
                    if next == 'X' {
                        "superscript"
                    } else {
                        "subscript"
                    }
                    .to_owned(),
                );
            }
            '"' => {
                flush!();
                let start = index;
                while index < chars.len() && chars[index] != '"' {
                    index += 1;
                }
                let spec: String = chars[start..index].iter().collect();
                index += 1;
                let (name, kind) = spec.split_once(',').unwrap_or((&spec, ""));
                if name != "-" && !name.is_empty() {
                    font.name = Some(name.to_owned());
                }
                let kind = kind.to_ascii_lowercase();
                if !kind.is_empty() {
                    font.bold = Some(kind.contains("bold"));
                    font.italic = Some(kind.contains("italic"));
                }
            }
            'K' => {
                flush!();
                let hex: String = chars[index..].iter().take(6).collect();
                if let Some(color) = crate::theme::hex_color(&hex) {
                    font.color = Some(color);
                    index += 6;
                } else {
                    index += 6.min(chars.len() - index);
                }
            }
            'G' => {}
            d if d.is_ascii_digit() => {
                flush!();
                let start = index - 1;
                let mut end = index;
                while end < chars.len() && chars[end].is_ascii_digit() {
                    end += 1;
                }
                font.size = chars[start..end].iter().collect::<String>().parse().ok();
                index = end;
            }
            _ => {}
        }
    }
    flush!();
    let mut out: [Option<Rc<Laid>>; 3] = Default::default();
    for (slot, inlines) in sections.into_iter().enumerate() {
        if inlines.is_empty() {
            continue;
        }
        let style = printer.style(composer, &base_font);
        let mut block_style = (*style).clone();
        block_style.white_space = WhiteSpace::Pre;
        let block = Block::new(Rc::new(block_style), Kind::Inline(inlines));
        let laid = measure(&mut composer.fonts, &composer.images, &block, 1.0e6);
        let width = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        out[slot] = Some(Rc::new(Laid {
            width,
            height: laid.height,
            items: laid.items,
        }));
    }
    out
}

fn line(x1: f32, y1: f32, x2: f32, y2: f32, edge: &Edge) -> Item {
    let width = edge.width();
    let dash = match edge.style.as_str() {
        "dashed" | "mediumDashed" => vec![3.0 * width.max(1.0), 1.5 * width.max(1.0)],
        "dotted" | "hair" => vec![1.0, 1.0],
        "dashDot" | "mediumDashDot" | "slantDashDot" => vec![4.0, 2.0, 1.0, 2.0],
        "dashDotDot" | "mediumDashDotDot" => vec![4.0, 2.0, 1.0, 2.0, 1.0, 2.0],
        _ => Vec::new(),
    };
    let mut path = Path::new();
    if edge.style == "double" {
        // Two hairlines a px apart either side of the edge.
        let (dx, dy) = if (y1 - y2).abs() < f32::EPSILON {
            (0.0, 1.0)
        } else {
            (1.0, 0.0)
        };
        path.move_to(x1 - dx, y1 - dy);
        path.line_to(x2 - dx, y2 - dy);
        path.move_to(x1 + dx, y1 + dy);
        path.line_to(x2 + dx, y2 + dy);
    } else {
        path.move_to(x1, y1);
        path.line_to(x2, y2);
    }
    Item::Path {
        x: 0.0,
        y: 0.0,
        shape: Rc::new(Shape {
            path,
            fill: None,
            even_odd: false,
            stroke: Some(Stroke {
                color: edge.color,
                width: if edge.style == "double" { 0.75 } else { width },
                dash,
                cap: Cap::Butt,
                join: Join::Miter,
            }),
        }),
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32, color: Color) -> Item {
    Item::Path {
        x,
        y,
        shape: Rc::new(Shape {
            path: Path::rect(0.0, 0.0, w, h),
            fill: Some(Paint::Solid(color)),
            even_odd: false,
            stroke: None,
        }),
    }
}

/// A clip-path rectangle.
fn clip(x: f32, y: f32, w: f32, h: f32) -> Rc<Path> {
    Rc::new(Path::rect(x, y, w.max(0.0), h.max(0.0)))
}

/// How a cell's value reads, and the colour its number format gives it.
fn display(book: &Workbook<'_>, cell: &Cell, code: &str) -> (String, Option<Color>, bool) {
    match &cell.value {
        Value::Number(n) => {
            let shown = numfmt::format(*n, code, book.date1904);
            (shown.text, shown.color, true)
        }
        Value::Text(text) => (numfmt::format_text(text, code), None, false),
        Value::Rich(rich) => (rich.text.clone(), None, false),
        Value::Bool(b) => (if *b { "TRUE" } else { "FALSE" }.to_owned(), None, false),
        Value::Error(e) => (e.to_string(), None, false),
        Value::Empty => (String::new(), None, false),
    }
}

/// Draws sheet `index` as printed pages.
pub fn sheet(
    book: &Workbook<'_>,
    index: usize,
    sheet: &Sheet,
    composer: &mut Composer,
    images: &mut ImageCache,
    warnings: &mut Warnings,
) -> Result<(), GoatError> {
    let mut printer = Printer::new(book, composer);
    let name = book.sheets[index].name.clone();
    let mut drawings = load_drawings(book, index, sheet);
    if let Some(drawings) = drawings.as_mut() {
        extend_anchors(&printer, sheet, drawings);
    }
    let anchor_cells: Vec<Range> = drawings
        .as_ref()
        .map(|d| d.anchors.iter().map(|a| a.cells).collect())
        .unwrap_or_default();
    // What prints: the print area, else the used range.
    let mut areas = book.local_ranges(index, "_xlnm.Print_Area");
    let mut extent = used_range(book, sheet, &anchor_cells).unwrap_or(Range::cell(0, 0));
    // Text running past the last used column into empty cells prints with it.
    extent.c2 = overflow_end(&mut printer, composer, sheet, extent.c2);
    if areas.is_empty() {
        match used_range(book, sheet, &anchor_cells) {
            Some(range) => areas.push(Range {
                c2: extent.c2,
                ..range
            }),
            None => return Ok(()),
        }
    }
    for area in &mut areas {
        // Whole columns or rows end where the data ends.
        area.c2 = area.c2.min(extent.c2.max(area.c1));
        area.r2 = area.r2.min(extent.r2.max(area.r1));
    }
    let titles = book.local_ranges(index, "_xlnm.Print_Titles");
    let title_rows = titles
        .iter()
        .find(|r| r.c1 == 0 && r.c2 >= 16_383)
        .map(|r| (r.r1, r.r2));
    let title_cols = titles
        .iter()
        .find(|r| r.r1 == 0 && r.r2 >= 1_048_575)
        .map(|r| (r.c1, r.c2));
    let max_col = areas
        .iter()
        .map(|a| a.c2)
        .max()
        .unwrap_or(0)
        .max(title_cols.map_or(0, |t| t.1))
        + 1;
    let max_row = areas
        .iter()
        .map(|a| a.r2)
        .max()
        .unwrap_or(0)
        .max(title_rows.map_or(0, |t| t.1))
        + 1;
    pdf_host::memory::check_items(u64::from(max_col) + u64::from(max_row), 8)
        .map_err(|shortfall| GoatError::message(format!("the sheet's grid {shortfall}")))?;
    // Column and row boundaries.
    let mut xs = Vec::with_capacity(max_col as usize + 2);
    let mut x = 0.0;
    for col in 0..=max_col {
        xs.push(x);
        x += printer.column_px(sheet, col);
    }
    xs.push(x);
    let default_height = {
        let font = book.styles.default_font();
        let style = printer.style(composer, &font);
        let laid = printer.laid(composer, &style, "0", None);
        sheet
            .default_row_height
            .map_or((laid.height + 2.0).round(), |pt| pt * 4.0 / 3.0)
    };
    let formats = Formats::new(book, index, sheet);
    let merges = Merges::new(&sheet.merges);
    let mut ys = Vec::with_capacity(max_row as usize + 2);
    let mut y = 0.0;
    let mut row_cursor = 0usize;
    for row in 0..=max_row {
        ys.push(y);
        while row_cursor < sheet.rows.len() && sheet.rows[row_cursor].index < row {
            row_cursor += 1;
        }
        let data = sheet.rows.get(row_cursor).filter(|r| r.index == row);
        let height = match data {
            Some(r) if r.hidden => 0.0,
            _ if data.is_none() && sheet.zero_height => 0.0,
            Some(r) if r.height.is_some() => r.height.unwrap_or(0.0) * 4.0 / 3.0,
            Some(r) => {
                // A row with no stored height is as tall as its tallest text.
                let mut tallest = default_height;
                for cell in &r.cells {
                    if cell.value.is_empty()
                        || merges.covered(cell.col, row)
                        || merges.anchor(cell.col, row).is_some()
                    {
                        continue;
                    }
                    let Some(xf) = book.styles.xf(cell.style) else {
                        continue;
                    };
                    let font = book.styles.fonts.get(xf.font).cloned().unwrap_or_default();
                    let style = printer.style(composer, &font);
                    let wrap = xf.align.wrap.then(|| {
                        (xs.get(cell.col as usize + 1).copied().unwrap_or(0.0)
                            - xs.get(cell.col as usize).copied().unwrap_or(0.0)
                            - 2.0 * PAD)
                            .max(1.0)
                    });
                    let (text, _, _) = display(book, cell, book.styles.format_code(xf.num_fmt));
                    // Unwrapped text on one line is as tall as its font's line whatever it
                    // says, so Latin text needs no layout of its own; other scripts may
                    // fall back to taller faces.
                    let sample = if wrap.is_none() && text.is_ascii() && !text.contains('\n') {
                        "0"
                    } else {
                        text.as_str()
                    };
                    let laid = printer.laid(composer, &style, sample, wrap);
                    tallest = tallest.max(laid.height + 2.0);
                }
                tallest
            }
            None => default_height,
        };
        y += height;
    }
    ys.push(y);
    let grid = Grid { xs, ys };
    if let Some(drawings) = drawings.as_mut() {
        place_anchors(drawings, &grid);
    }
    // The page and what fits on it.
    let setup = &sheet.page;
    let (paper_w, paper_h) = setup.paper_size.unwrap_or_else(|| paper(setup.paper));
    let (page_w, page_h) = if setup.landscape {
        (paper_h.max(paper_w), paper_w.min(paper_h))
    } else {
        (paper_w, paper_h)
    };
    let (page_w, page_h) = (page_w * PX_PER_INCH, page_h * PX_PER_INCH);
    let [ml, mr, mt, mb, mh, mf] = setup.margins.map(|m| m * PX_PER_INCH);
    let avail_w = (page_w - ml - mr).max(PX_PER_INCH);
    let avail_h = (page_h - mt - mb).max(PX_PER_INCH);
    let title_w = title_cols.map_or(0.0, |(a, b)| grid.x(b + 1) - grid.x(a));
    let title_h = title_rows.map_or(0.0, |(a, b)| grid.y(b + 1) - grid.y(a));
    let headings = setup.headings;
    let heading_w = if headings {
        printer.digit * 4.0 + 2.0 * PAD
    } else {
        0.0
    };
    let heading_h = if headings { default_height } else { 0.0 };
    let mut plans: Vec<(Range, f32, Vec<PagePlan>)> = Vec::new();
    for area in &areas {
        let content_w = grid.x(area.c2 + 1) - grid.x(area.c1) + title_w + heading_w;
        let content_h = grid.y(area.r2 + 1) - grid.y(area.r1) + title_h + heading_h;
        let scale = if setup.fit {
            let fit_w = if setup.fit_width > 0 {
                f32::from(u16::try_from(setup.fit_width).unwrap_or(u16::MAX)) * avail_w
                    / content_w.max(1.0)
            } else {
                f32::INFINITY
            };
            let fit_h = if setup.fit_height > 0 {
                f32::from(u16::try_from(setup.fit_height).unwrap_or(u16::MAX)) * avail_h
                    / content_h.max(1.0)
            } else {
                f32::INFINITY
            };
            fit_w.min(fit_h).clamp(0.1, 1.0)
        } else {
            (setup.scale / 100.0).clamp(0.1, 4.0)
        };
        let room_w = avail_w / scale - title_w - heading_w;
        let room_h = avail_h / scale - title_h - heading_h;
        let col_bands = bands(area.c1, area.c2, room_w, &sheet.col_breaks, |c| grid.w(c));
        let row_bands = bands(area.r1, area.r2, room_h, &sheet.row_breaks, |r| grid.h(r));
        let mut pages = Vec::new();
        if setup.over_then_down {
            for rows in &row_bands {
                for cols in &col_bands {
                    pages.push(PagePlan {
                        cols: *cols,
                        rows: *rows,
                    });
                }
            }
        } else {
            for cols in &col_bands {
                for rows in &row_bands {
                    pages.push(PagePlan {
                        cols: *cols,
                        rows: *rows,
                    });
                }
            }
        }
        // Pages with nothing on them are not printed.
        pages.retain(|page| page_has_content(book, sheet, &merges, page, drawings.as_ref()));
        plans.push((*area, scale, pages));
    }
    let total: i64 = plans.iter().map(|(_, _, p)| p.len() as i64).sum();
    let first_number = setup.first_page.unwrap_or(1);
    let mut number = first_number;
    for (_, scale, pages) in plans {
        for page in pages {
            let mut items = Vec::new();
            let content = paint_page(
                &mut printer,
                composer,
                PageContext {
                    book,
                    sheet,
                    grid: &grid,
                    formats: &formats,
                    merges: &merges,
                    drawings: drawings.as_ref(),
                    title_rows,
                    title_cols,
                    headings: (heading_w, heading_h),
                },
                &page,
                images,
                warnings,
            );
            let used_w = content.1 * scale;
            let used_h = content.2 * scale;
            let offset_x = if setup.center_h {
                ((avail_w - used_w) / 2.0).max(0.0)
            } else {
                0.0
            };
            let offset_y = if setup.center_v {
                ((avail_h - used_h) / 2.0).max(0.0)
            } else {
                0.0
            };
            let mut group = Group::at(ml + offset_x, mt + offset_y, content.0);
            if (scale - 1.0).abs() > f32::EPSILON {
                group.transform = Matrix::scale(scale, scale);
            }
            items.push(Item::Group(Box::new(group)));
            // Header and footer.
            let first = number == first_number;
            let even = number % 2 == 0;
            let (header, footer) = if setup.different_first && first {
                (setup.first_header.as_ref(), setup.first_footer.as_ref())
            } else if setup.different_odd_even && even {
                (setup.even_header.as_ref(), setup.even_footer.as_ref())
            } else {
                (setup.header.as_ref(), setup.footer.as_ref())
            };
            for (code, is_header) in [(header, true), (footer, false)] {
                let Some(code) = code else { continue };
                let sections = header_footer(
                    &mut printer,
                    composer,
                    code,
                    number,
                    total + first_number - 1,
                    &name,
                );
                for (slot, laid) in sections.iter().enumerate() {
                    let Some(laid) = laid else { continue };
                    let x = match slot {
                        0 => ml,
                        1 => (page_w - laid.width) / 2.0,
                        _ => page_w - mr - laid.width,
                    };
                    let y = if is_header {
                        mh
                    } else {
                        page_h - mf - laid.height
                    };
                    items.push(Item::Group(Box::new(Group::at(x, y, laid.items.clone()))));
                }
            }
            composer.page(PageOut {
                width: page_w,
                height: page_h,
                background: Color::TRANSPARENT,
                items,
            });
            number += 1;
        }
    }
    formats.report(warnings);
    Ok(())
}

/// Cuts `first..=last` into runs that fit `room` px, starting new runs at manual breaks.
fn bands(
    first: u32,
    last: u32,
    room: f32,
    breaks: &[u32],
    size: impl Fn(u32) -> f32,
) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut start = first;
    let mut used = 0.0;
    for index in first..=last {
        let s = size(index);
        let manual = index > start && breaks.contains(&index);
        if index > start && (used + s > room + 0.01 || manual) {
            out.push((start, index - 1));
            start = index;
            used = 0.0;
        }
        used += s;
    }
    out.push((start, last));
    out
}

/// Merged ranges by their top-left cell and the cells they cover.
struct Merges {
    by_anchor: HashMap<(u32, u32), Range>,
    covered: HashSet<(u32, u32)>,
}

impl Merges {
    fn new(merges: &[Range]) -> Self {
        let mut by_anchor = HashMap::new();
        let mut covered = HashSet::new();
        for range in merges {
            by_anchor.insert((range.c1, range.r1), *range);
            let cells = u64::from(range.c2 - range.c1 + 1) * u64::from(range.r2 - range.r1 + 1);
            if cells <= 1 {
                continue;
            }
            // Large merges are tested by range below; small ones are kept as cells.
            if cells <= 4096 {
                for row in range.r1..=range.r2 {
                    for col in range.c1..=range.c2 {
                        if (col, row) != (range.c1, range.r1) {
                            covered.insert((col, row));
                        }
                    }
                }
            }
        }
        Self { by_anchor, covered }
    }

    fn anchor(&self, col: u32, row: u32) -> Option<Range> {
        self.by_anchor.get(&(col, row)).copied()
    }

    fn covered(&self, col: u32, row: u32) -> bool {
        self.covered.contains(&(col, row))
            || self.by_anchor.values().any(|r| {
                u64::from(r.c2 - r.c1 + 1) * u64::from(r.r2 - r.r1 + 1) > 4096
                    && r.contains(col, row)
                    && (col, row) != (r.c1, r.r1)
            })
    }

    /// The merge a cell belongs to.
    fn containing(&self, col: u32, row: u32) -> Option<Range> {
        self.by_anchor
            .values()
            .copied()
            .find(|r| r.contains(col, row))
    }
}

fn page_has_content(
    book: &Workbook<'_>,
    sheet: &Sheet,
    merges: &Merges,
    page: &PagePlan,
    drawings: Option<&Drawings>,
) -> bool {
    let (c1, c2) = page.cols;
    let (r1, r2) = page.rows;
    let start = sheet.rows.partition_point(|r| r.index < r1);
    let cells = sheet.rows[start..]
        .iter()
        .take_while(|r| r.index <= r2)
        .any(|row| {
            row.cells.iter().any(|cell| {
                (c1..=c2).contains(&cell.col)
                    && (!cell.value.is_empty()
                        || book
                            .styles
                            .xf(cell.style)
                            .is_some_and(|xf| visible_format(book, xf)))
            })
        });
    cells
        || merges
            .by_anchor
            .values()
            .any(|m| m.c1 <= c2 && m.c2 >= c1 && m.r1 <= r2 && m.r2 >= r1)
        || drawings.is_some_and(|d| {
            d.anchors.iter().any(|a| {
                a.cells.c1 <= c2 && a.cells.c2 >= c1 && a.cells.r1 <= r2 && a.cells.r2 >= r1
            })
        })
}

struct PageContext<'a, 'b, 'p> {
    book: &'b Workbook<'p>,
    sheet: &'a Sheet,
    grid: &'a Grid,
    formats: &'a Formats<'b, 'p>,
    merges: &'a Merges,
    drawings: Option<&'a Drawings>,
    title_rows: Option<(u32, u32)>,
    title_cols: Option<(u32, u32)>,
    headings: (f32, f32),
}

/// One cell's box on the page.
struct Placed {
    col: u32,
    row: u32,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// The page's content at (0, 0), unscaled, with its width and height.
fn paint_page(
    printer: &mut Printer<'_, '_>,
    composer: &mut Composer,
    page: PageContext<'_, '_, '_>,
    plan: &PagePlan,
    images: &mut ImageCache,
    warnings: &mut Warnings,
) -> (Vec<Item>, f32, f32) {
    let grid = page.grid;
    let (heading_w, heading_h) = page.headings;
    // Columns and rows on the page, titles first, with their page positions.
    let mut columns: Vec<(u32, f32, f32)> = Vec::new();
    let mut x = heading_w;
    let push_cols = |first: u32, last: u32, x: &mut f32, out: &mut Vec<(u32, f32, f32)>| {
        for col in first..=last {
            let w = grid.w(col);
            out.push((col, *x, w));
            *x += w;
        }
    };
    if let Some((a, b)) = page.title_cols
        && plan.cols.0 > b
    {
        push_cols(a, b, &mut x, &mut columns);
    }
    push_cols(plan.cols.0, plan.cols.1, &mut x, &mut columns);
    let width = x;
    let mut rows: Vec<(u32, f32, f32)> = Vec::new();
    let mut y = heading_h;
    if let Some((a, b)) = page.title_rows
        && plan.rows.0 > b
    {
        for row in a..=b {
            let h = grid.h(row);
            rows.push((row, y, h));
            y += h;
        }
    }
    for row in plan.rows.0..=plan.rows.1 {
        let h = grid.h(row);
        rows.push((row, y, h));
        y += h;
    }
    let height = y;
    let col_at: HashMap<u32, (f32, f32)> = columns.iter().map(|&(c, x, w)| (c, (x, w))).collect();
    // A merged cell's box: from its first visible column and row, sized by the grid.
    let span = |range: Range| -> Option<(f32, f32, f32, f32)> {
        let left = (range.c1..=range.c2).find_map(|c| col_at.get(&c).map(|&(x, _)| (c, x)))?;
        let top = (range.r1..=range.r2).find_map(|r| {
            rows.iter()
                .find(|(row, _, _)| *row == r)
                .map(|&(_, y, _)| (r, y))
        })?;
        let x = left.1 - (grid.x(left.0) - grid.x(range.c1));
        let y = top.1 - (grid.y(top.0) - grid.y(range.r1));
        Some((
            x,
            y,
            grid.x(range.c2 + 1) - grid.x(range.c1),
            grid.y(range.r2 + 1) - grid.y(range.r1),
        ))
    };
    let book = page.book;
    let sheet = page.sheet;
    let mut fills = Vec::new();
    let mut gridlines = Vec::new();
    let mut texts = Vec::new();
    let mut borders = Vec::new();
    let print_grid = sheet.page.gridlines;
    if print_grid {
        let color = Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        };
        let edge = Edge {
            style: "hair".into(),
            color,
        };
        for &(_, cx, w) in &columns {
            gridlines.push(line(cx + w, heading_h, cx + w, height, &edge));
        }
        gridlines.push(line(heading_w, heading_h, heading_w, height, &edge));
        for &(_, ry, h) in &rows {
            gridlines.push(line(heading_w, ry + h, width, ry + h, &edge));
        }
        gridlines.push(line(heading_w, heading_h, width, heading_h, &edge));
    }
    let mut seen_merges: HashSet<(u32, u32)> = HashSet::new();
    let cells_on_row = |row: u32| -> &[Cell] { sheet.row(row).map_or(&[][..], |r| &r.cells[..]) };
    for &(row, ry, rh) in &rows {
        // Every column of the page, empty ones too when the row or column is formatted.
        let row_cells = cells_on_row(row);
        let row_style = sheet.row(row).and_then(|r| r.style);
        for &(col, cx, cw) in &columns {
            let cell = row_cells
                .binary_search_by_key(&col, |c| c.col)
                .ok()
                .map(|i| &row_cells[i]);
            if cell.is_none()
                && row_style.is_none()
                && sheet.col_spec(col).is_none_or(|c| c.style == 0)
                && page.formats.is_empty()
            {
                continue;
            }
            let merge = page
                .merges
                .containing(col, row)
                .filter(|m| m.c1 != m.c2 || m.r1 != m.r2);
            let placed = match merge {
                Some(range) => {
                    if !seen_merges.insert((range.c1, range.r1)) {
                        continue;
                    }
                    let Some((x, y, w, h)) = span(range) else {
                        continue;
                    };
                    Placed {
                        col: range.c1,
                        row: range.r1,
                        x,
                        y,
                        w,
                        h,
                    }
                }
                None => Placed {
                    col,
                    row,
                    x: cx,
                    y: ry,
                    w: cw,
                    h: rh,
                },
            };
            if placed.w <= 0.0 || placed.h <= 0.0 {
                continue;
            }
            let cell = if merge.is_some() {
                sheet.cell(placed.col, placed.row)
            } else {
                cell
            };
            let Some(xf) = xf_of(book, sheet, placed.col, placed.row, cell) else {
                if cell.is_none_or(|c| c.value.is_empty()) && page.formats.is_empty() {
                    continue;
                }
                let default = Xf::default();
                paint_cell(
                    printer,
                    composer,
                    &page,
                    &placed,
                    cell,
                    &default,
                    merge,
                    &col_at,
                    &mut fills,
                    &mut texts,
                    &mut borders,
                );
                continue;
            };
            let xf = xf.clone();
            paint_cell(
                printer,
                composer,
                &page,
                &placed,
                cell,
                &xf,
                merge,
                &col_at,
                &mut fills,
                &mut texts,
                &mut borders,
            );
        }
    }
    // Text that runs out of a column left of the page continues on it, clipped at the
    // page's first column, as Excel prints it.
    let first = plan.cols.0;
    if first > 0
        && let Some(&(first_x, _)) = col_at.get(&first)
    {
        let mut carried: Vec<Item> = Vec::new();
        let mut reach: Option<HashMap<u32, (f32, f32)>> = None;
        for &(row, ry, rh) in &rows {
            let row_cells = cells_on_row(row);
            let before = row_cells.partition_point(|c| c.col < first);
            let Some(cell) = row_cells[..before]
                .iter()
                .rev()
                .find(|c| !c.value.is_empty())
            else {
                continue;
            };
            if !matches!(cell.value, Value::Text(_) | Value::Rich(_))
                || page.merges.containing(cell.col, row).is_some()
                || row_cells
                    .get(before)
                    .is_some_and(|c| c.col == first && !c.value.is_empty())
            {
                continue;
            }
            let Some(xf) = xf_of(book, sheet, cell.col, row, Some(cell)).cloned() else {
                continue;
            };
            // No glyph is wider than an em: text that short cannot reach the page.
            let font = book.styles.fonts.get(xf.font).cloned().unwrap_or_default();
            let em = font.size.unwrap_or(11.0) * 4.0 / 3.0;
            let distance = grid.x(first) - grid.x(cell.col);
            let (text, _, _) = display(book, cell, book.styles.format_code(xf.num_fmt));
            if (text.chars().count() as f32) * em <= distance {
                continue;
            }
            let reach = reach.get_or_insert_with(|| {
                let mut all = col_at.clone();
                for col in 0..first {
                    all.insert(col, (first_x - (grid.x(first) - grid.x(col)), grid.w(col)));
                }
                all
            });
            let placed = Placed {
                col: cell.col,
                row,
                x: first_x - distance,
                y: ry,
                w: grid.w(cell.col),
                h: rh,
            };
            let (mut no_fills, mut no_borders) = (Vec::new(), Vec::new());
            paint_cell(
                printer,
                composer,
                &page,
                &placed,
                Some(cell),
                &xf,
                None,
                reach,
                &mut no_fills,
                &mut carried,
                &mut no_borders,
            );
        }
        if !carried.is_empty() {
            let mut group = Group::at(0.0, 0.0, carried);
            group.clip = Some(clip(
                first_x,
                heading_h,
                width - first_x,
                height - heading_h,
            ));
            texts.push(Item::Group(Box::new(group)));
        }
    }
    let mut items = Vec::new();
    if heading_w > 0.0 {
        items.extend(headings_items(
            printer, composer, &columns, &rows, heading_w, heading_h,
        ));
    }
    items.extend(fills);
    items.extend(gridlines);
    items.extend(texts);
    items.extend(borders);
    // Drawings on the page's columns and rows.
    if let Some(drawings) = page.drawings {
        let x0 = grid.x(plan.cols.0);
        let y0 = grid.y(plan.rows.0);
        let x_shift = columns
            .iter()
            .find(|(c, _, _)| *c == plan.cols.0)
            .map_or(0.0, |&(_, x, _)| x);
        let y_shift = rows
            .iter()
            .find(|(r, _, _)| *r == plan.rows.0)
            .map_or(0.0, |&(_, y, _)| y);
        let band_w = grid.x(plan.cols.1 + 1) - x0;
        let band_h = grid.y(plan.rows.1 + 1) - y0;
        let mut drawn = Vec::new();
        for anchor in &drawings.anchors {
            let [ax, ay, aw, ah] = anchor.rect;
            if ax + aw < x0 || ax > x0 + band_w || ay + ah < y0 || ay > y0 + band_h {
                continue;
            }
            let shape = drawing_items(page.book, drawings, anchor, composer, images, warnings);
            drawn.push(Item::Group(Box::new(Group::at(ax - x0, ay - y0, shape))));
        }
        if !drawn.is_empty() {
            let mut group = Group::at(x_shift, y_shift, drawn);
            group.clip = Some(clip(0.0, 0.0, band_w, band_h));
            items.push(Item::Group(Box::new(group)));
        }
    }
    (items, width, height)
}

/// Column letters and row numbers drawn around the page's cells.
fn headings_items(
    printer: &mut Printer<'_, '_>,
    composer: &mut Composer,
    columns: &[(u32, f32, f32)],
    rows: &[(u32, f32, f32)],
    heading_w: f32,
    heading_h: f32,
) -> Vec<Item> {
    let mut items = Vec::new();
    let font = printer.book.styles.default_font();
    let style = printer.style(composer, &font);
    let edge = Edge {
        style: "thin".into(),
        color: Color {
            r: 0.6,
            g: 0.6,
            b: 0.6,
            a: 1.0,
        },
    };
    for &(col, x, w) in columns {
        let text = super::cells::column_name(col);
        let laid = printer.laid(composer, &style, &text, None);
        items.push(Item::Group(Box::new(Group::at(
            x + (w - laid.width) / 2.0,
            (heading_h - laid.height) / 2.0,
            laid.items.clone(),
        ))));
        items.push(line(x + w, 0.0, x + w, heading_h, &edge));
    }
    for &(row, y, h) in rows {
        let laid = printer.laid(composer, &style, &(row + 1).to_string(), None);
        items.push(Item::Group(Box::new(Group::at(
            (heading_w - laid.width) / 2.0,
            y + (h - laid.height) / 2.0,
            laid.items.clone(),
        ))));
        items.push(line(0.0, y + h, heading_w, y + h, &edge));
    }
    items
}

#[allow(clippy::too_many_arguments)]
fn paint_cell(
    printer: &mut Printer<'_, '_>,
    composer: &mut Composer,
    page: &PageContext<'_, '_, '_>,
    placed: &Placed,
    cell: Option<&Cell>,
    xf: &Xf,
    merge: Option<Range>,
    col_at: &HashMap<u32, (f32, f32)>,
    fills: &mut Vec<Item>,
    texts: &mut Vec<Item>,
    borders: &mut Vec<Item>,
) {
    let book = page.book;
    let sheet = page.sheet;
    let applied: Option<Applied> = if page.formats.is_empty() {
        None
    } else {
        page.formats
            .at(placed.col, placed.row, cell, &book.styles.dxfs)
    };
    // Fill.
    let fill = applied
        .as_ref()
        .and_then(|a| a.fill)
        .or_else(|| book.styles.fills.get(xf.fill).copied().flatten());
    if let Some(color) = fill {
        fills.push(rect(placed.x, placed.y, placed.w, placed.h, color));
    }
    if let Some((share, color)) = applied.as_ref().and_then(|a| a.bar) {
        let inset = 2.0;
        fills.push(rect(
            placed.x + inset,
            placed.y + inset,
            ((placed.w - 2.0 * inset) * share).max(0.0),
            (placed.h - 2.0 * inset).max(0.0),
            color,
        ));
    }
    // Borders: the cell's own, and for a merge each edge cell's own on the outside.
    let mut edges = book
        .styles
        .borders
        .get(xf.border)
        .cloned()
        .unwrap_or_default();
    if let Some(applied) = &applied {
        edges.merge(&applied.borders);
    }
    if let Some(range) = merge {
        let edge_of = |col: u32, row: u32| -> Borders {
            sheet
                .cell(col, row)
                .and_then(|c| book.styles.xf(c.style))
                .and_then(|xf| book.styles.borders.get(xf.border))
                .cloned()
                .unwrap_or_default()
        };
        let mut x = placed.x;
        for col in range.c1..=range.c2 {
            let w = page.grid.w(col);
            if let Some(edge) = edge_of(col, range.r1)
                .top
                .or_else(|| (col == range.c1).then(|| edges.top.clone()).flatten())
            {
                borders.push(line(x, placed.y, x + w, placed.y, &edge));
            }
            if let Some(edge) = edge_of(col, range.r2)
                .bottom
                .or_else(|| (col == range.c1).then(|| edges.bottom.clone()).flatten())
            {
                borders.push(line(
                    x,
                    placed.y + placed.h,
                    x + w,
                    placed.y + placed.h,
                    &edge,
                ));
            }
            x += w;
        }
        let mut y = placed.y;
        for row in range.r1..=range.r2 {
            let h = page.grid.h(row);
            if let Some(edge) = edge_of(range.c1, row)
                .left
                .or_else(|| (row == range.r1).then(|| edges.left.clone()).flatten())
            {
                borders.push(line(placed.x, y, placed.x, y + h, &edge));
            }
            if let Some(edge) = edge_of(range.c2, row)
                .right
                .or_else(|| (row == range.r1).then(|| edges.right.clone()).flatten())
            {
                borders.push(line(
                    placed.x + placed.w,
                    y,
                    placed.x + placed.w,
                    y + h,
                    &edge,
                ));
            }
            y += h;
        }
    } else {
        let (x1, y1, x2, y2) = (placed.x, placed.y, placed.x + placed.w, placed.y + placed.h);
        if let Some(edge) = &edges.top {
            borders.push(line(x1, y1, x2, y1, edge));
        }
        if let Some(edge) = &edges.bottom {
            borders.push(line(x1, y2, x2, y2, edge));
        }
        if let Some(edge) = &edges.left {
            borders.push(line(x1, y1, x1, y2, edge));
        }
        if let Some(edge) = &edges.right {
            borders.push(line(x2, y1, x2, y2, edge));
        }
    }
    if let Some(edge) = &edges.diagonal_down {
        borders.push(line(
            placed.x,
            placed.y,
            placed.x + placed.w,
            placed.y + placed.h,
            edge,
        ));
    }
    if let Some(edge) = &edges.diagonal_up {
        borders.push(line(
            placed.x,
            placed.y + placed.h,
            placed.x + placed.w,
            placed.y,
            edge,
        ));
    }
    // Text.
    let Some(cell) = cell.filter(|c| !c.value.is_empty()) else {
        return;
    };
    let mut font = book.styles.fonts.get(xf.font).cloned().unwrap_or_default();
    if let Some(applied) = &applied {
        font.merge(&applied.font);
    }
    let code = applied
        .as_ref()
        .and_then(|a| a.num_fmt.clone())
        .unwrap_or_else(|| book.styles.format_code(xf.num_fmt).to_owned());
    let (text, format_color, numeric) = display(book, cell, &code);
    if text.is_empty() {
        return;
    }
    if let Some(color) = format_color {
        font.color = Some(color);
    }
    let align = &xf.align;
    let horizontal = align.horizontal.as_deref().unwrap_or("general");
    let wrap = align.wrap || matches!(horizontal, "justify" | "distributed");
    let indent = align.indent * printer.digit * 1.3;
    let inner_w = (placed.w - 2.0 * PAD - indent).max(1.0);
    let rotation = align.rotation;
    let style = printer.style(composer, &font);
    let mut laid = match (&cell.value, wrap) {
        (Value::Rich(rich), _) => {
            let mut base = book.styles.fonts.get(xf.font).cloned().unwrap_or_default();
            if let Some(applied) = &applied {
                base.merge(&applied.font);
            }
            printer.laid_rich(composer, &base, rich, wrap.then_some(inner_w))
        }
        (_, true) if rotation == 0.0 => printer.laid(composer, &style, &text, Some(inner_w)),
        _ if rotation == 255.0 => {
            let stacked: String = text
                .chars()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            printer.laid(composer, &style, &stacked, None)
        }
        _ => printer.laid(composer, &style, &text, None),
    };
    // Numbers that do not fit show as #### (General ones lose decimals first).
    if numeric && rotation == 0.0 && laid.width > placed.w - 2.0 * PAD + 0.5 {
        let mut replaced = None;
        if code.eq_ignore_ascii_case("general")
            && let Value::Number(n) = cell.value
        {
            for decimals in (0..10).rev() {
                let candidate = format!("{:.*}", decimals, n);
                let candidate = if candidate.contains('.') {
                    candidate
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_owned()
                } else {
                    candidate
                };
                let attempt = printer.laid(composer, &style, &candidate, None);
                if attempt.width <= placed.w - 2.0 * PAD
                    && candidate
                        .parse::<f64>()
                        .ok()
                        .is_some_and(|v| v != 0.0 || n == 0.0)
                {
                    replaced = Some(attempt);
                    break;
                }
            }
        }
        laid = match replaced {
            Some(fits) => fits,
            None => {
                let hash = printer.laid(composer, &style, "#", None);
                let count = ((placed.w - 2.0 * PAD) / hash.width.max(1.0))
                    .floor()
                    .max(1.0) as usize;
                printer.laid(composer, &style, &"#".repeat(count), None)
            }
        };
    }
    let text_w = laid.width;
    let text_h = laid.height;
    // Horizontal placement, and how far text may run into empty neighbours.
    let general_align = match &cell.value {
        Value::Number(_) => "right",
        Value::Bool(_) | Value::Error(_) => "center",
        _ => "left",
    };
    let horizontal = if horizontal == "general" {
        general_align
    } else {
        horizontal
    };
    let mut clip_left = placed.x;
    let mut clip_right = placed.x + placed.w;
    if !wrap && !numeric && merge.is_none() && rotation == 0.0 && text_w > placed.w - 2.0 * PAD {
        let empty = |col: u32| {
            sheet
                .cell(col, placed.row)
                .is_none_or(|c| c.value.is_empty())
                && page.merges.containing(col, placed.row).is_none()
        };
        let need = text_w + 2.0 * PAD + indent;
        let spill_right = matches!(horizontal, "left" | "center" | "centerContinuous" | "fill");
        let spill_left = matches!(horizontal, "right" | "center" | "centerContinuous");
        if spill_right {
            let mut col = placed.col + 1;
            while clip_right - placed.x < need && empty(col) {
                match col_at.get(&col) {
                    Some(&(_, w)) => clip_right += w,
                    None => break,
                }
                col += 1;
            }
        }
        if spill_left {
            let mut col = placed.col;
            while col > 0 && placed.x + placed.w - clip_left < need && empty(col - 1) {
                match col_at.get(&(col - 1)) {
                    Some(&(_, w)) => clip_left -= w,
                    None => break,
                }
                col -= 1;
            }
        }
    }
    let tx = match horizontal {
        "right" => placed.x + placed.w - PAD - indent - text_w,
        "center" | "centerContinuous" => placed.x + (placed.w - text_w) / 2.0,
        "fill" => placed.x + PAD,
        _ => placed.x + PAD + indent,
    };
    let vertical = align.vertical.as_deref().unwrap_or("bottom");
    let ty = match vertical {
        "top" | "justify" | "distributed" => placed.y + PAD.min(1.0),
        "center" => placed.y + (placed.h - text_h) / 2.0,
        _ => placed.y + placed.h - text_h - 1.0,
    };
    let mut group_items = laid.items.clone();
    if horizontal == "fill" && text_w > 0.0 {
        // Fill repeats the text across the cell.
        let copies = ((placed.w - 2.0 * PAD) / text_w).floor().max(1.0) as usize;
        group_items = (0..copies)
            .map(|i| {
                Item::Group(Box::new(Group::at(
                    i as f32 * text_w,
                    0.0,
                    laid.items.clone(),
                )))
            })
            .collect();
    }
    let mut text_group = Group::at(tx, ty, group_items);
    if rotation != 0.0 && rotation != 255.0 {
        let angle = if rotation <= 90.0 {
            -rotation
        } else {
            rotation - 90.0
        };
        // Rotated text turns about its centre, which stays at the cell's.
        let (cx, cy) = (text_w / 2.0, text_h / 2.0);
        text_group.x = placed.x + placed.w / 2.0;
        text_group.y = placed.y + placed.h / 2.0;
        text_group.transform = Matrix::translate(-cx, -cy).then(&Matrix::rotate(angle));
    }
    if let Some((bucket, count, set)) = applied.as_ref().and_then(|a| a.icon.clone()) {
        texts.push(icon(placed, bucket, count, &set));
    }
    let mut clipped = Group::at(0.0, 0.0, vec![Item::Group(Box::new(text_group))]);
    clipped.clip = Some(clip(clip_left, placed.y, clip_right - clip_left, placed.h));
    texts.push(Item::Group(Box::new(clipped)));
}

/// An icon of an icon set: coloured circles from red (lowest) to green (highest).
fn icon(placed: &Placed, bucket: usize, count: usize, _set: &str) -> Item {
    let t = if count > 1 {
        bucket as f32 / (count - 1) as f32
    } else {
        1.0
    };
    let color = Color {
        r: if t < 0.5 {
            0.86
        } else {
            0.86 * (1.0 - (t - 0.5) * 2.0) + 0.2 * (t - 0.5) * 2.0
        },
        g: if t < 0.5 { 0.2 + t * 1.2 } else { 0.7 },
        b: 0.2,
        a: 1.0,
    };
    let size = (placed.h - 6.0).clamp(4.0, 12.0);
    Item::Path {
        x: placed.x + PAD,
        y: placed.y + (placed.h - size) / 2.0,
        shape: Rc::new(Shape {
            path: Path::ellipse(0.0, 0.0, size, size),
            fill: Some(Paint::Solid(color)),
            even_odd: false,
            stroke: None,
        }),
    }
}

/// The items of one sheet drawing, scaled into its anchor's rectangle at (0, 0).
fn drawing_items(
    book: &Workbook<'_>,
    drawings: &Drawings,
    anchor: &Anchor,
    composer: &mut Composer,
    images: &mut ImageCache,
    warnings: &mut Warnings,
) -> Vec<Item> {
    let xml = &drawings.xml;
    let node = anchor.node;
    let mut ctx = Ctx {
        theme: &book.theme,
        color_map: &HashMap::new(),
        package: book.package,
        part: &drawings.part,
        rels: &drawings.rels,
        fonts: &mut composer.fonts,
        images: &mut composer.images,
        cache: images,
        warnings,
    };
    let own = xml
        .children(node)
        .find(|&c| matches!(xml.local(c), "spPr" | "grpSpPr"))
        .and_then(|pr| xml.child(pr, Ns::A, "xfrm"))
        .or_else(|| xml.children(node).find(|&c| xml.local(c) == "xfrm"))
        .map(|x| drawing::xfrm(xml, x));
    let [_, _, aw, ah] = anchor.rect;
    // A shape without its own placement fills its anchor.
    let fallback = own.is_none().then(|| {
        let emu = |px: f32| (px * drawing::EMU_PER_PX).round() as i64;
        Xml::parse_str(format!(
            "<sp xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"><spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm></spPr></sp>",
            emu(aw),
            emu(ah)
        ))
        .ok()
    });
    let parents: Vec<crate::shapes::Parent<'_>> = fallback
        .as_ref()
        .and_then(Option::as_ref)
        .map(|fallback| crate::shapes::Parent {
            xml: fallback,
            node: fallback.root(),
            rels: &drawings.rels,
        })
        .into_iter()
        .collect();
    let items = crate::shapes::shape(
        &mut ctx,
        xml,
        node,
        &crate::text::Inherited::default(),
        &parents,
    );
    match own.filter(|p| p.w > 0.0 && p.h > 0.0) {
        Some(place) => {
            let mut group = Group::at(0.0, 0.0, items);
            group.transform = Matrix::translate(-place.x, -place.y)
                .then(&Matrix::scale(aw / place.w, ah / place.h));
            vec![Item::Group(Box::new(group))]
        }
        None => items,
    }
}

/// A chart sheet: its chart drawn on one landscape page.
pub fn chart_sheet(
    book: &Workbook<'_>,
    index: usize,
    composer: &mut Composer,
    images: &mut ImageCache,
    warnings: &mut Warnings,
) -> Result<(), GoatError> {
    let Some(part) = book.sheets[index].part.clone() else {
        return Ok(());
    };
    let xml = book.package.xml(&part)?;
    let rels = book.package.rels(&part)?;
    let Some(drawing_part) = xml
        .children(xml.root())
        .find(|&c| xml.local(c) == "drawing")
        .and_then(|d| xml.attr(d, Ns::R, "id"))
        .and_then(|id| rels.get(&id).map(|r| r.target.clone()))
    else {
        return Ok(());
    };
    let drawing = book.package.xml(&drawing_part)?;
    let drawing_rels = book.package.rels(&drawing_part)?;
    let (page_w, page_h) = (11.0 * PX_PER_INCH, 8.5 * PX_PER_INCH);
    let margin = 0.75 * PX_PER_INCH;
    let mut items = Vec::new();
    for frame in drawing
        .descendants(drawing.root())
        .filter(|&n| drawing.local(n) == "graphicFrame")
    {
        let mut ctx = Ctx {
            theme: &book.theme,
            color_map: &HashMap::new(),
            package: book.package,
            part: &drawing_part,
            rels: &drawing_rels,
            fonts: &mut composer.fonts,
            images: &mut composer.images,
            cache: images,
            warnings,
        };
        let chart = drawing
            .descendants(frame)
            .find(|&n| drawing.local(n) == "chart")
            .and_then(|c| drawing.attr(c, Ns::R, "id"))
            .and_then(|id| drawing_rels.get(&id).map(|r| r.target.clone()));
        if let Some(target) = chart {
            let drawn = crate::chart::render(
                &mut ctx,
                &target,
                page_w - 2.0 * margin,
                page_h - 2.0 * margin,
            );
            items.push(Item::Group(Box::new(Group::at(margin, margin, drawn))));
        }
    }
    composer.page(PageOut {
        width: page_w,
        height: page_h,
        background: Color::TRANSPARENT,
        items,
    });
    Ok(())
}
