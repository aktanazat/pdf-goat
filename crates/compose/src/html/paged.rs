//! Pages: the slices of a laid-out flow placed on paper, for HTML's single page box and for
//! word processing sections, which change page size, margins, and columns, and carry
//! headers, footers, and notes.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use goat_common::GoatError;

use super::boxes::Block;
use super::draw::{Paint, Path};
use super::fonts::Fonts;
use super::image::Images;
use super::layout::{Canvas, Engine, Item, Shape, State, paginate};
use super::style::{Color, PageStyle};

/// One finished page: its size and its items in page coordinates (px, y down).
pub struct PageOut {
    pub width: f32,
    pub height: f32,
    pub background: Color,
    pub items: Vec<Item>,
}

/// A slice of a flow on one page or column: the units it holds and where it sits.
#[derive(Clone)]
struct Slice {
    units: Range<usize>,
    /// Flow coordinates the slice covers.
    start: f32,
    end: f32,
    /// Height of the repeated table headers above the slice.
    header: f32,
    repeats: Vec<usize>,
}

/// The items of `slice`, moved so that its flow position `slice.start` lands at page
/// position (`x`, `y`) below the repeated headers.
fn slice_items(canvas: &mut Canvas, slice: &Slice, x: f32, y: f32) -> Vec<Item> {
    let dy = y + slice.header - slice.start;
    let mut items = Vec::new();
    for deco in &canvas.decos {
        items.extend(deco.items(slice.start, slice.end));
    }
    let mut top = slice.start - slice.header;
    for &index in &slice.repeats {
        let repeat = &canvas.repeats[index];
        for item in &repeat.items {
            let mut item = item.clone();
            item.translate(0.0, top - repeat.top);
            items.push(item);
        }
        top += repeat.height;
    }
    for unit in &mut canvas.units[slice.units.clone()] {
        items.append(&mut unit.items);
    }
    for overlay in &canvas.overlays {
        if overlay.anchor >= slice.start && overlay.anchor < slice.end {
            let shift = overlay.align.map_or(0.0, |align| {
                (align.bottom.min(slice.end) - overlay.anchor - align.occupied).max(0.0)
                    * align.ratio
            });
            for item in &overlay.items {
                let mut item = item.clone();
                item.translate(0.0, shift);
                items.push(item);
            }
        }
    }
    for item in &mut items {
        item.translate(x, dy);
    }
    items
}

/// HTML's pages: one page box, the flow cut at its content height.
pub fn html_pages(mut canvas: Canvas, page: PageStyle) -> Vec<PageOut> {
    let content_height = (page.height - page.margin[0] - page.margin[2]).max(1.0);
    let pages = paginate(&canvas, content_height);
    let mut out = Vec::with_capacity(pages.len());
    for page_slice in pages {
        let slice = Slice {
            units: page_slice.units,
            start: page_slice.start,
            end: page_slice.end,
            header: page_slice.header,
            repeats: page_slice.repeats,
        };
        let mut items = slice_items(&mut canvas, &slice, page.margin[3], page.margin[0]);
        for item in &canvas.fixed {
            let mut item = item.clone();
            item.translate(page.margin[3], page.margin[0]);
            items.push(item);
        }
        out.push(PageOut {
            width: page.width,
            height: page.height,
            background: canvas.background,
            items,
        });
    }
    out
}

/// A page's size and margins in px: `margin` is top, right, bottom, left; `header` and
/// `footer` are the distances of the header from the top edge and of the footer from the
/// bottom edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageBox {
    pub width: f32,
    pub height: f32,
    pub margin: [f32; 4],
    pub header: f32,
    pub footer: f32,
}

/// One text column: its left edge from the left margin, and its width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    pub x: f32,
    pub width: f32,
}

/// Where a section begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    NewPage,
    /// On the page where the previous section ends, when the pages are the same size.
    Continuous,
    EvenPage,
    OddPage,
}

/// A run of a document with one page geometry.
pub struct Section<'a> {
    pub body: &'a Block,
    pub page: PageBox,
    /// The text columns; none means one column as wide as the margins allow.
    pub columns: Vec<Column>,
    /// A line between columns.
    pub rule: bool,
    pub start: Start,
}

/// Which page a header or footer is wanted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageInfo {
    /// The page's index in the document, from 0.
    pub index: usize,
    pub section: usize,
    /// The page's index in its section, from 0.
    pub in_section: usize,
    /// Pages in the document, or 0 while they are being counted.
    pub total: usize,
}

/// What a document puts around its text on each page.
pub trait Furniture {
    /// The header and footer of a page.
    fn furniture(
        &mut self,
        page: &PageInfo,
        fonts: &mut Fonts,
        images: &mut Images,
    ) -> (Option<Block>, Option<Block>);
}

/// Space above the notes in a column: the separator line and the gap around it.
const NOTE_SEPARATOR: f32 = 16.0;

/// A page being filled.
struct Sheet {
    section: usize,
    in_section: usize,
    page: PageBox,
    /// Body area for this page: top and bottom in page coordinates.
    top: f32,
    bottom: f32,
    items: Vec<Item>,
    /// The lowest point text reached, for a continuous section that follows.
    used: f32,
    /// Column rules: x, top, bottom.
    rules: Vec<(f32, f32, f32)>,
}

/// A slice placed in a column, not yet moved onto its page.
struct Placed {
    slice: Slice,
    column: usize,
    top: f32,
    notes: Vec<usize>,
}

/// How far one column holds a flow starting at unit `start`, flow position `y`: the units
/// that fit in `height`, the repeated headers, and the notes they reference.
struct Fill {
    end: usize,
    header: f32,
    repeats: Vec<usize>,
    notes: Vec<usize>,
    notes_height: f32,
}

/// The laid-out notes and the cost of reserving room for them.
struct Notes<'n> {
    blocks: &'n [Block],
    width: f32,
    cache: HashMap<usize, (f32, Vec<Item>)>,
}

impl Notes<'_> {
    fn height(&mut self, fonts: &mut Fonts, images: &Images, ids: &[usize]) -> f32 {
        if ids.is_empty() {
            return 0.0;
        }
        let mut total = NOTE_SEPARATOR;
        for &id in ids {
            let Some(block) = self.blocks.get(id) else {
                continue;
            };
            let width = self.width;
            total += self
                .cache
                .entry(id)
                .or_insert_with(|| measure(fonts, images, block, width))
                .0;
        }
        total
    }
}

fn unit_notes(canvas: &Canvas, unit: usize) -> impl Iterator<Item = usize> + '_ {
    canvas.units[unit]
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Note { id } => Some(*id),
            _ => None,
        })
}

fn fill(
    canvas: &Canvas,
    start: usize,
    y: f32,
    height: f32,
    notes: &mut Notes<'_>,
    fonts: &mut Fonts,
    images: &Images,
) -> Fill {
    let top_flow = canvas.units[start].top;
    let repeats: Vec<usize> = canvas
        .repeats
        .iter()
        .enumerate()
        .filter(|(_, repeat)| {
            top_flow >= repeat.body_top - 0.001
                && top_flow < repeat.bottom - 0.001
                && repeat.height < height
        })
        .map(|(index, _)| index)
        .collect();
    let header: f32 = repeats
        .iter()
        .map(|&index| canvas.repeats[index].height)
        .sum();
    let mut ids: Vec<usize> = unit_notes(canvas, start).collect();
    let mut notes_height = notes.height(fonts, images, &ids);
    let mut end = start + 1;
    while end < canvas.units.len() {
        let unit = &canvas.units[end];
        if unit.forced || unit.column {
            break;
        }
        let more: Vec<usize> = unit_notes(canvas, end).collect();
        let with_notes = if more.is_empty() {
            notes_height
        } else {
            let mut all = ids.clone();
            all.extend(&more);
            notes.height(fonts, images, &all)
        };
        if unit.bottom - y + with_notes > height - header {
            let mut allowed = end;
            while allowed > start && canvas.units[allowed].avoid {
                allowed -= 1;
            }
            if allowed > start && allowed < end {
                end = allowed;
                ids = (start..end)
                    .flat_map(|unit| unit_notes(canvas, unit))
                    .collect();
                notes_height = notes.height(fonts, images, &ids);
            }
            break;
        }
        ids.extend(more);
        notes_height = with_notes;
        end += 1;
    }
    Fill {
        end,
        header,
        repeats,
        notes: ids,
        notes_height,
    }
}

/// Lays out `sections` with their notes and furniture into pages.
pub fn sections_pages(
    fonts: &mut Fonts,
    images: &mut Images,
    sections: &[Section<'_>],
    notes: &[Block],
    furniture: &mut dyn Furniture,
    background: Color,
) -> Result<Vec<PageOut>, GoatError> {
    let mut sheets: Vec<Sheet> = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        let page = section.page;
        let full_width = (page.width - page.margin[1] - page.margin[3]).max(1.0);
        // The header and footer can push the text area down and up.
        let mut area = |in_section: usize, fonts: &mut Fonts, images: &mut Images| {
            let info = PageInfo {
                index: sheets.len() + in_section,
                section: index,
                in_section,
                total: 0,
            };
            let (header, footer) = furniture.furniture(&info, fonts, images);
            // A page without a header or footer keeps its whole margin for text.
            let top = header.as_ref().map_or(page.margin[0], |block| {
                page.margin[0].max(page.header + measure(fonts, images, block, full_width).0)
            });
            let bottom = page.height
                - footer.as_ref().map_or(page.margin[2], |block| {
                    page.margin[2].max(page.footer + measure(fonts, images, block, full_width).0)
                });
            (top, bottom.max(top + 1.0))
        };
        let areas = [area(0, fonts, images), area(1, fonts, images)];
        let columns: Vec<Column> = if section.columns.is_empty() {
            vec![Column {
                x: 0.0,
                width: full_width,
            }]
        } else {
            section.columns.clone()
        };
        let width = columns[0].width.max(1.0);
        let style = PageStyle {
            width: page.margin[3] + width + page.margin[1],
            height: page.height,
            margin: [
                areas[1].0,
                page.margin[1],
                page.height - areas[1].1,
                page.margin[3],
            ],
        };
        let mut canvas = super::layout::layout(section.body, fonts, images, style, background)?;
        let mut notes = Notes {
            blocks: notes,
            width,
            cache: HashMap::new(),
        };
        // The first column the section fills.
        let continues = section.start == Start::Continuous
            && sheets.last().is_some_and(|sheet| sheet.page == page);
        if !continues {
            let odd_count = sheets.len() % 2 == 1;
            // Page numbers count from 1: page index 0 is odd.
            let blank = match section.start {
                Start::EvenPage => !odd_count,
                Start::OddPage => odd_count,
                _ => false,
            } && !sheets.is_empty();
            if blank {
                new_sheet(&mut sheets, index, page, &areas);
            }
            new_sheet(&mut sheets, index, page, &areas);
        }
        let mut current = sheets.len() - 1;
        let mut section_top = if continues {
            sheets[current].used
        } else {
            sheets[current].top
        };
        let mut column = 0;
        let mut pending: Vec<Placed> = Vec::new();
        let units = canvas.units.len();
        let mut start = 0;
        let mut y = 0.0f32;
        while start < units {
            let bottom = sheets[current].bottom;
            let height = bottom - section_top;
            let filled = fill(&canvas, start, y, height, &mut notes, fonts, images);
            // A column partly used by the previous section takes the first unit only if it
            // fits.
            let partial = section_top > sheets[current].top + 0.5;
            if partial
                && canvas.units[start].bottom - y + filled.notes_height > height - filled.header
            {
                flush(
                    &mut sheets[current],
                    &mut canvas,
                    &mut pending,
                    &columns,
                    page,
                    &notes,
                    section.rule,
                );
                new_sheet(&mut sheets, index, page, &areas);
                current = sheets.len() - 1;
                section_top = sheets[current].top;
                column = 0;
                continue;
            }
            let end = filled.end;
            let next_y = canvas
                .units
                .get(end)
                .map_or(canvas.height.max(y + height), |unit| unit.start);
            pending.push(Placed {
                slice: Slice {
                    units: start..end,
                    start: y,
                    end: next_y,
                    header: filled.header,
                    repeats: filled.repeats,
                },
                column,
                top: section_top,
                notes: filled.notes,
            });
            start = end;
            y = next_y;
            if start < units {
                if !canvas.units[start].forced && column + 1 < columns.len() {
                    column += 1;
                } else {
                    flush(
                        &mut sheets[current],
                        &mut canvas,
                        &mut pending,
                        &columns,
                        page,
                        &notes,
                        section.rule,
                    );
                    new_sheet(&mut sheets, index, page, &areas);
                    current = sheets.len() - 1;
                    section_top = sheets[current].top;
                    column = 0;
                }
            }
        }
        // Columns before a continuous section end level with each other.
        let next_continues = sections
            .get(index + 1)
            .is_some_and(|next| next.start == Start::Continuous && next.page == page);
        if next_continues && columns.len() > 1 && !pending.is_empty() {
            balance(
                &canvas,
                &mut pending,
                columns.len(),
                &mut notes,
                fonts,
                images,
            );
        }
        flush(
            &mut sheets[current],
            &mut canvas,
            &mut pending,
            &columns,
            page,
            &notes,
            section.rule,
        );
        for item in &canvas.fixed {
            let mut item = item.clone();
            item.translate(page.margin[3], sheets[current].top);
            sheets[current].items.push(item);
        }
    }
    let total = sheets.len();
    let mut pages = Vec::with_capacity(total);
    for (index, sheet) in sheets.into_iter().enumerate() {
        let info = PageInfo {
            index,
            section: sheet.section,
            in_section: sheet.in_section,
            total,
        };
        let page = sheet.page;
        let width = (page.width - page.margin[1] - page.margin[3]).max(1.0);
        let (header, footer) = furniture.furniture(&info, fonts, images);
        let mut items = Vec::new();
        if let Some(block) = header {
            let (_, header_items) = measure(fonts, images, &block, width);
            for mut item in header_items {
                item.translate(page.margin[3], page.header);
                items.push(item);
            }
        }
        if let Some(block) = footer {
            let (height, footer_items) = measure(fonts, images, &block, width);
            for mut item in footer_items {
                item.translate(page.margin[3], page.height - page.footer - height);
                items.push(item);
            }
        }
        for (x, top, bottom) in &sheet.rules {
            items.push(Item::Rect {
                x: *x,
                y: *top,
                w: 0.75,
                h: (bottom - top).max(0.0),
                color: Color::BLACK,
                radius: 0.0,
            });
        }
        items.extend(sheet.items);
        pages.push(PageOut {
            width: page.width,
            height: page.height,
            background,
            items,
        });
    }
    Ok(pages)
}

fn new_sheet(sheets: &mut Vec<Sheet>, section: usize, page: PageBox, areas: &[(f32, f32); 2]) {
    let in_section = sheets
        .iter()
        .rev()
        .take_while(|sheet| sheet.section == section)
        .count();
    let (top, bottom) = areas[usize::from(in_section > 0)];
    sheets.push(Sheet {
        section,
        in_section,
        page,
        top,
        bottom,
        items: Vec::new(),
        used: top,
        rules: Vec::new(),
    });
}

/// Moves the pending slices onto `sheet`, each in its column, with its notes at the
/// column's foot.
fn flush(
    sheet: &mut Sheet,
    canvas: &mut Canvas,
    pending: &mut Vec<Placed>,
    columns: &[Column],
    page: PageBox,
    notes: &Notes<'_>,
    rule: bool,
) {
    let mut column_bottoms = vec![f32::NEG_INFINITY; columns.len()];
    for placed in pending.drain(..) {
        let column_box = columns[placed.column.min(columns.len() - 1)];
        let x = page.margin[3] + column_box.x;
        let slice = &placed.slice;
        let used = placed.top
            + slice.header
            + canvas.units[slice.units.clone()]
                .iter()
                .map(|unit| unit.bottom)
                .fold(slice.start, f32::max)
            - slice.start;
        let items = slice_items(canvas, slice, x, placed.top);
        sheet.items.extend(items);
        sheet.used = sheet.used.max(used);
        let bottom = &mut column_bottoms[placed.column.min(columns.len() - 1)];
        *bottom = bottom.max(used);
        if !placed.notes.is_empty() {
            let height: f32 = NOTE_SEPARATOR
                + placed
                    .notes
                    .iter()
                    .filter_map(|id| notes.cache.get(id))
                    .map(|(height, _)| height)
                    .sum::<f32>();
            let mut note_y = sheet.bottom - height + NOTE_SEPARATOR;
            sheet.items.push(Item::Path {
                x,
                y: note_y - NOTE_SEPARATOR / 2.0,
                shape: Rc::new(Shape {
                    path: Path::rect(0.0, 0.0, (column_box.width / 3.0).min(192.0), 0.75),
                    fill: Some(Paint::Solid(Color::BLACK)),
                    even_odd: false,
                    stroke: None,
                }),
            });
            for id in &placed.notes {
                let Some((height, items)) = notes.cache.get(id) else {
                    continue;
                };
                for item in items {
                    let mut item = item.clone();
                    item.translate(x, note_y);
                    sheet.items.push(item);
                }
                note_y += height;
            }
        }
        if rule && placed.column + 1 < columns.len() {
            let next = columns[placed.column + 1];
            let gap_middle = page.margin[3] + (column_box.x + column_box.width + next.x) / 2.0;
            sheet.rules.push((gap_middle, placed.top, sheet.bottom));
        }
    }
}

/// Refills the pending slices of the last page so that its columns end level: the
/// smallest column height that still holds them in as many columns.
fn balance(
    canvas: &Canvas,
    pending: &mut Vec<Placed>,
    columns: usize,
    notes: &mut Notes<'_>,
    fonts: &mut Fonts,
    images: &Images,
) {
    let (Some(first), Some(last)) = (pending.first(), pending.last()) else {
        return;
    };
    let top = first.top;
    let (start, end) = (first.slice.units.start, last.slice.units.end);
    let y0 = first.slice.start;
    let total = canvas.units[end - 1].bottom - y0;
    let full = pending
        .iter()
        .map(|placed| placed.slice.end - placed.slice.start)
        .fold(0.0f32, f32::max)
        .max(total / columns as f32);
    let attempt = |height: f32, notes: &mut Notes<'_>, fonts: &mut Fonts| -> Option<Vec<Placed>> {
        let mut placed = Vec::new();
        let (mut unit, mut y) = (start, y0);
        for column in 0..columns {
            if unit >= end {
                break;
            }
            let filled = fill(canvas, unit, y, height, notes, fonts, images);
            let stop = filled.end.min(end);
            let next_y = canvas.units.get(stop).map_or(y + height, |next| next.start);
            placed.push(Placed {
                slice: Slice {
                    units: unit..stop,
                    start: y,
                    end: next_y,
                    header: filled.header,
                    repeats: filled.repeats,
                },
                column,
                top,
                notes: filled.notes,
            });
            unit = stop;
            y = next_y;
        }
        (unit >= end).then_some(placed)
    };
    // Binary search between the even share and the height the columns used unbalanced.
    let (mut low, mut high) = (total / columns as f32, full);
    let mut best = None;
    while high - low >= 0.5 {
        let middle = (low + high) / 2.0;
        match attempt(middle, notes, fonts) {
            Some(found) => {
                best = Some(found);
                high = middle;
            }
            None => low = middle,
        }
    }
    if let Some(found) = best.or_else(|| attempt(high, notes, fonts)) {
        *pending = found;
    }
}

/// A block laid out on its own.
pub struct BoxLayout {
    pub height: f32,
    /// The baseline of the first line, from the top; the height when there is none.
    pub baseline: f32,
    /// The baseline of the last line.
    pub last_baseline: f32,
    pub items: Vec<Item>,
}

/// A block laid out at `width` on its own: its height and items at (0, 0).
pub fn measure(fonts: &mut Fonts, images: &Images, block: &Block, width: f32) -> (f32, Vec<Item>) {
    let laid = measure_box(fonts, images, block, width);
    (laid.height, laid.items)
}

/// A block laid out at `width` on its own, its top-left corner at (0, 0).
pub fn measure_box(fonts: &mut Fonts, images: &Images, block: &Block, width: f32) -> BoxLayout {
    let mut engine = Engine {
        fonts,
        images,
        state: State::default(),
        page: PageStyle {
            width,
            height: f32::MAX / 4.0,
            margin: [0.0; 4],
        },
        error: None,
        measured: HashMap::new(),
        intrinsics: HashMap::new(),
    };
    let mut sub = engine.sub_flow_block(block, width);
    let height = sub.height;
    let (baseline, last_baseline) = (sub.first_baseline, sub.last_baseline);
    let positioned = std::mem::take(&mut sub.positioned);
    let mut items = sub.into_items();
    if !positioned.is_empty() {
        engine.state.positioned = positioned;
        engine.resolve_positioned(0, [0.0, 0.0, width, height], true);
        for overlay in std::mem::take(&mut engine.state.overlays) {
            items.extend(overlay.items);
        }
    }
    BoxLayout {
        height,
        baseline,
        last_baseline,
        items,
    }
}
