//! Continuous CSS layout with line-safe pagination and table-header repetition.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use goat_common::GoatError;
use unicode_bidi::{BidiInfo, Level};
use unicode_linebreak::{BreakOpportunity, linebreaks};
use unicode_script::{Script, UnicodeScript};

use super::boxes::{Anchor, Block, Fixed, Inline, Kind, Link, Marks, SharedStyle};
use super::draw::{Matrix, Paint, Path, Stroke};
use super::fonts::{FaceId, Fonts};
use super::image::{ImageId, Images};
use super::position::{FloatArea, Overlay, Positioned};
use super::style::{
    BorderStyle, Break, Color, Decoration, Display, Leader, Len, LineHeight, PageStyle, Position,
    Style, TabAlign, TextAlign, Transform, VAlign, WhiteSpace,
};

pub use super::shaping::Glyph;
use super::shaping::{self, Unicode};

#[derive(Clone)]
pub enum Item {
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: Color,
        radius: f32,
    },
    Text {
        x: f32,
        y: f32,
        width: f32,
        face: FaceId,
        size: f32,
        color: Color,
        glyphs: Vec<Glyph>,
    },
    Image {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        id: ImageId,
    },
    /// A border band `w` by `h` painted in dashes `dash` long with gaps as long, along its
    /// length: across when `horizontal`, else down. The first dash starts at the band's
    /// start and the last one ends at its end.
    Dashes {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        dash: f32,
        horizontal: bool,
        color: Color,
    },
    Link {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        target: Link,
    },
    Anchor {
        x: f32,
        y: f32,
        name: String,
    },
    Bookmark {
        x: f32,
        y: f32,
        level: u8,
        title: String,
    },
    /// A path filled, stroked, or both, its coordinates relative to (x, y).
    Path {
        x: f32,
        y: f32,
        shape: Rc<Shape>,
    },
    /// Items drawn together, moved, turned, clipped, or faded as one.
    Group(Box<Group>),
    /// The place of the reference to note `id`: the note goes on the page this lands on.
    Note {
        id: usize,
    },
}

/// What [`Item::Path`] draws.
#[derive(Clone, Debug)]
pub struct Shape {
    pub path: Path,
    pub fill: Option<Paint>,
    pub even_odd: bool,
    pub stroke: Option<Stroke>,
}

/// What [`Item::Group`] draws: `items` in coordinates relative to (x, y), mapped through
/// `transform` first.
#[derive(Clone)]
pub struct Group {
    pub x: f32,
    pub y: f32,
    /// Whether `x`, and `y`, are page coordinates that moving the flow leaves alone.
    pub page_x: bool,
    pub page_y: bool,
    /// Painted before the page's other content.
    pub behind: bool,
    pub transform: Matrix,
    /// A clip in the group's coordinates, before `transform`.
    pub clip: Option<Rc<Path>>,
    /// Opacity applied to every item.
    pub alpha: f32,
    pub items: Vec<Item>,
}

impl Group {
    /// A group of `items` at (x, y) with nothing else applied.
    pub fn at(x: f32, y: f32, items: Vec<Item>) -> Self {
        Self {
            x,
            y,
            page_x: false,
            page_y: false,
            behind: false,
            transform: Matrix::IDENTITY,
            clip: None,
            alpha: 1.0,
            items,
        }
    }
}

impl Item {
    pub fn translate(&mut self, dx: f32, dy: f32) {
        let (x, y) = match self {
            Item::Rect { x, y, .. }
            | Item::Dashes { x, y, .. }
            | Item::Text { x, y, .. }
            | Item::Image { x, y, .. }
            | Item::Link { x, y, .. }
            | Item::Anchor { x, y, .. }
            | Item::Bookmark { x, y, .. }
            | Item::Path { x, y, .. } => (x, y),
            Item::Group(group) => {
                if !group.page_x {
                    group.x += dx;
                }
                if !group.page_y {
                    group.y += dy;
                }
                return;
            }
            Item::Note { .. } => return,
        };
        *x += dx;
        *y += dy;
    }
}

pub struct Unit {
    pub top: f32,
    pub bottom: f32,
    pub start: f32,
    pub forced: bool,
    /// The unit starts a new column.
    pub column: bool,
    pub avoid: bool,
    pub items: Vec<Item>,
}

pub struct Deco {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub background: Color,
    pub radius: f32,
    pub border: [f32; 4],
    pub colors: [Color; 4],
    pub styles: [BorderStyle; 4],
}

impl Deco {
    pub fn translate(&mut self, x: f32, y: f32) {
        self.x += x;
        self.y += y;
    }
}

impl Deco {
    pub fn items(&self, top: f32, bottom: f32) -> Vec<Item> {
        let y = self.y.max(top);
        let end = (self.y + self.h).min(bottom);
        if end <= y {
            return Vec::new();
        }
        let mut items = Vec::new();
        if self.background.visible() {
            items.push(Item::Rect {
                x: self.x,
                y,
                w: self.w,
                h: end - y,
                color: self.background,
                radius: self.radius,
            });
        }
        let mut border = self.border;
        if self.y < top {
            border[0] = 0.0;
        }
        if self.y + self.h > bottom {
            border[2] = 0.0;
        }
        borders(
            &mut items,
            [self.x, y, self.w, end - y],
            border,
            self.colors,
            self.styles,
        );
        items
    }
}

pub struct Canvas {
    pub units: Vec<Unit>,
    pub decos: Vec<Deco>,
    pub overlays: Vec<Overlay>,
    pub fixed: Vec<Item>,
    pub repeats: Vec<Repeat>,
    pub background: Color,
    pub height: f32,
}

pub struct Page {
    pub units: Range<usize>,
    pub start: f32,
    pub end: f32,
    pub header: f32,
    pub repeats: Vec<usize>,
}

pub struct Repeat {
    pub top: f32,
    pub body_top: f32,
    pub bottom: f32,
    pub height: f32,
    pub items: Vec<Item>,
}

impl Repeat {
    fn translate(&mut self, x: f32, y: f32) {
        self.top += y;
        self.body_top += y;
        self.bottom += y;
        for item in &mut self.items {
            item.translate(x, y);
        }
    }
}

pub fn paginate(canvas: &Canvas, height: f32) -> Vec<Page> {
    let mut pages = Vec::new();
    let mut start = 0;
    let mut y = 0.0;
    while start < canvas.units.len() {
        let top = canvas.units[start].top;
        let repeats: Vec<usize> = canvas
            .repeats
            .iter()
            .enumerate()
            .filter(|(_, repeat)| {
                top >= repeat.body_top - 0.001
                    && top < repeat.bottom - 0.001
                    && repeat.height < height
            })
            .map(|(index, _)| index)
            .collect();
        let header = repeats
            .iter()
            .map(|&index| canvas.repeats[index].height)
            .sum::<f32>();
        let mut end = start + 1;
        while end < canvas.units.len() {
            let unit = &canvas.units[end];
            if unit.forced {
                break;
            }
            if unit.bottom - y > height - header {
                let mut allowed = end;
                while allowed > start && canvas.units[allowed].avoid {
                    allowed -= 1;
                }
                if allowed > start {
                    end = allowed;
                }
                break;
            }
            end += 1;
        }
        let next_y = canvas
            .units
            .get(end)
            .map_or(canvas.height.max(y + height), |unit| unit.start);
        pages.push(Page {
            units: start..end,
            start: y,
            end: next_y,
            header,
            repeats,
        });
        start = end;
        y = next_y;
    }
    if pages.is_empty() {
        pages.push(Page {
            units: 0..0,
            start: 0.0,
            end: height,
            header: 0.0,
            repeats: Vec::new(),
        });
    }
    pages
}

#[derive(Default)]
pub(super) struct State<'a> {
    pub units: Vec<Unit>,
    pub decos: Vec<Deco>,
    pub floats: Vec<FloatArea>,
    pub positioned: Vec<Positioned<'a>>,
    pub overlays: Vec<Overlay>,
    pub fixed: Vec<Item>,
    pub repeats: Vec<Repeat>,
    frames: Vec<Option<f32>>,
    pending_start: Option<f32>,
    forced: bool,
    column: bool,
    avoid: bool,
    inside: Vec<usize>,
    pub pending: Vec<Item>,
    markers: Vec<(String, SharedStyle, f32)>,
    pub first_baseline: Option<f32>,
    pub last_baseline: Option<f32>,
}

#[derive(Default, Clone, Copy)]
pub(super) struct Margin {
    positive: f32,
    negative: f32,
}

impl Margin {
    fn add(&mut self, value: f32) {
        self.positive = self.positive.max(value);
        self.negative = self.negative.min(value);
    }
    pub fn value(self) -> f32 {
        self.positive + self.negative
    }
}

#[derive(Default)]
pub(super) struct Cursor {
    pub y: f32,
    pub margin: Margin,
}

#[cfg(test)]
thread_local! {
    /// How many times a block's content was laid out, for the tests that bound it.
    pub(super) static SUB_LAYOUTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What laying out a block's content at one width found, for measuring it.
#[derive(Clone, Copy)]
pub(super) struct Measured {
    pub height: f32,
    pub first_baseline: f32,
    pub last_baseline: f32,
}

pub(super) struct Engine<'a> {
    pub fonts: &'a mut Fonts,
    pub images: &'a Images,
    pub state: State<'a>,
    pub page: PageStyle,
    pub error: Option<GoatError>,
    /// Flex and grid items measured, by block and width. Every container around an item
    /// asks for its min-content and max-content widths again; measured afresh each time,
    /// nested containers laid out their innermost content twice more for each level.
    pub measured: HashMap<(*const Block, u32), Measured>,
    /// Min-content and max-content widths, by block.
    pub intrinsics: HashMap<*const Block, (f32, f32)>,
}

pub fn layout<'a>(
    block: &'a Block,
    fonts: &'a mut Fonts,
    images: &'a Images,
    page: PageStyle,
    background: Color,
) -> Result<Canvas, GoatError> {
    let mut engine = Engine {
        fonts,
        images,
        state: State::default(),
        page,
        error: None,
        measured: HashMap::new(),
        intrinsics: HashMap::new(),
    };
    let mut cursor = Cursor::default();
    let width = (page.width - page.margin[1] - page.margin[3]).max(1.0);
    engine.block(block, 0.0, width, &mut cursor);
    if !engine.state.pending.is_empty() {
        engine.push_unit(cursor.y, cursor.y, Vec::new());
    }
    let content_height = (page.height - page.margin[0] - page.margin[2]).max(1.0);
    while !engine.state.positioned.is_empty() {
        engine.resolve_positioned(0, [0.0, 0.0, width, content_height], true);
    }
    if let Some(error) = engine.error {
        return Err(error);
    }
    let height = engine
        .state
        .floats
        .iter()
        .map(|area| area.y + area.height)
        .fold(cursor.y + cursor.margin.value(), f32::max);
    Ok(Canvas {
        units: engine.state.units,
        decos: engine.state.decos,
        overlays: engine.state.overlays,
        fixed: engine.state.fixed,
        repeats: engine.state.repeats,
        background,
        height,
    })
}

pub(super) struct SubLayout<'a> {
    pub units: Vec<Unit>,
    pub decos: Vec<Deco>,
    pub overlays: Vec<Overlay>,
    pub fixed: Vec<Item>,
    pub positioned: Vec<Positioned<'a>>,
    pub repeats: Vec<Repeat>,
    pub height: f32,
    pub first_baseline: f32,
    pub last_baseline: f32,
}

impl SubLayout<'_> {
    pub fn translate(&mut self, x: f32, y: f32) {
        for unit in &mut self.units {
            unit.top += y;
            unit.bottom += y;
            unit.start += y;
            for item in &mut unit.items {
                item.translate(x, y);
            }
        }
        for deco in &mut self.decos {
            deco.translate(x, y);
        }
        for overlay in &mut self.overlays {
            overlay.anchor += y;
            if let Some(align) = &mut overlay.align {
                align.bottom += y;
            }
            for item in &mut overlay.items {
                item.translate(x, y);
            }
        }
        for positioned in &mut self.positioned {
            positioned.translate(x, y);
        }
        for repeat in &mut self.repeats {
            repeat.translate(x, y);
        }
        self.first_baseline += y;
        self.last_baseline += y;
    }

    pub fn into_items(self) -> Vec<Item> {
        let mut items = Vec::new();
        for deco in self.decos {
            items.extend(deco.items(f32::NEG_INFINITY, f32::INFINITY));
        }
        for unit in self.units {
            items.extend(unit.items);
        }
        for overlay in self.overlays {
            items.extend(overlay.items);
        }
        items
    }
}

impl<'a> Engine<'a> {
    pub fn resolve(&mut self, cursor: &mut Cursor) {
        cursor.y += cursor.margin.value();
        cursor.margin = Margin::default();
        for top in self.state.frames.iter_mut().rev() {
            if top.is_some() {
                break;
            }
            *top = Some(cursor.y);
        }
    }

    fn note_start(&mut self, y: f32) {
        self.state.pending_start = Some(self.state.pending_start.map_or(y, |start| start.min(y)));
    }

    pub fn push_unit(&mut self, top: f32, bottom: f32, mut items: Vec<Item>) {
        let start = self.state.pending_start.take().unwrap_or(top).min(top);
        let forced = std::mem::take(&mut self.state.forced);
        let column = std::mem::take(&mut self.state.column);
        let avoid = std::mem::take(&mut self.state.avoid)
            || self
                .state
                .inside
                .first()
                .is_some_and(|&first| self.state.units.len() > first);
        if !self.state.pending.is_empty() {
            let mut pending = std::mem::take(&mut self.state.pending);
            pending.append(&mut items);
            items = pending;
        }
        self.state.units.push(Unit {
            top,
            bottom,
            start,
            forced,
            column,
            avoid,
            items,
        });
    }

    pub fn block(&mut self, block: &'a Block, x: f32, available: f32, cursor: &mut Cursor) {
        if self.error.is_some() {
            return;
        }
        if matches!(block.style.position, Position::Absolute | Position::Fixed) {
            self.state.positioned.push(Positioned {
                block,
                x,
                y: cursor.y + cursor.margin.value(),
            });
            return;
        }
        self.clear_floats(block.style.clear, cursor);
        if block.style.float.is_some() {
            self.place_float(block, x, available, cursor);
            return;
        }
        self.flow_block(block, x, available, cursor);
    }

    /// False, with the error noted, when the stack cannot hold another level of nesting:
    /// boxes nest as deep as the stack holds while they are laid out, measured and placed
    /// in flex and grid containers.
    pub(super) fn deeper(&mut self) -> bool {
        if pdf_host::stack::check().is_ok() {
            return true;
        }
        self.error.get_or_insert_with(|| {
            GoatError::message("HTML elements nest deeper than the stack holds")
        });
        false
    }

    fn flow_block(&mut self, block: &'a Block, x: f32, available: f32, cursor: &mut Cursor) {
        if !self.deeper() {
            return;
        }
        let s = &block.style;
        let geom = match &block.kind {
            Kind::Table(table) => Some(self.table_geometry(table, s, available)),
            _ => None,
        };
        let border = geom.as_ref().map_or(s.border_width, |g| g.border);
        let padding = geom.as_ref().map_or_else(
            || s.padding.map(|len| len.or_zero(available)),
            |g| g.padding,
        );
        let frame = border[1] + border[3] + padding[1] + padding[3];
        let margins = s.margin.map(|len| len.or_zero(available));
        let auto_width = (available - margins[1] - margins[3] - frame).max(0.0);
        let image_size = match &block.kind {
            Kind::Image(id) => Some(self.image_size(*id, s, available)),
            Kind::Fixed(fixed) => Some((fixed.width, fixed.height)),
            _ => None,
        };
        let mut width = geom.as_ref().map_or_else(
            || image_size.map_or_else(|| used_width(s, available, auto_width, frame), |(w, _)| w),
            |g| g.width,
        );
        width = width.max(0.0);
        let free = available - width - frame - margins[1] - margins[3];
        let left = margins[3]
            + match (s.margin[3], s.margin[1]) {
                (Len::Auto, Len::Auto) => free.max(0.0) / 2.0,
                (Len::Auto, _) => free.max(0.0),
                _ => 0.0,
            };
        let bx = x + left;
        let cx = bx + border[3] + padding[3];
        let first = self.state.units.len();
        let first_positioned = self.state.positioned.len();
        let first_overlay = self.state.overlays.len();
        let first_repeat = self.state.repeats.len();
        match s.break_before {
            Break::Page => self.state.forced = true,
            Break::Column => self.state.column = true,
            Break::Avoid => self.state.avoid = true,
            Break::Auto => {}
        }
        if matches!(s.break_before, Break::Page | Break::Column)
            || ((self.state.forced || self.state.column) && self.state.pending_start.is_none())
        {
            cursor.margin = Margin::default();
            self.state.pending_start = Some(cursor.y);
        }
        if s.avoid_break_inside {
            self.state.inside.push(first);
        }
        cursor.margin.add(margins[0]);
        self.state.frames.push(None);
        let frame_index = self.state.frames.len() - 1;
        let deco_index = self.state.decos.len();
        // Collapsed table perimeters belong to the cells; the frame still takes up space.
        let painted_border = if geom.is_some() && s.border_collapse {
            [0.0; 4]
        } else {
            border
        };
        self.state.decos.push(Deco {
            x: bx,
            y: 0.0,
            w: width + frame,
            h: 0.0,
            background: s.background,
            radius: s.radius,
            border: painted_border,
            colors: s.border_color,
            styles: s.border_style,
        });
        let top_edge = border[0] + padding[0];
        if top_edge != 0.0
            || s.float.is_some()
            || matches!(s.position, Position::Absolute | Position::Fixed)
            || matches!(block.kind, Kind::Table(_) | Kind::Image(_) | Kind::Fixed(_))
            || matches!(s.display, Display::Flex | Display::Grid)
        {
            self.resolve(cursor);
            self.note_start(cursor.y);
            cursor.y += top_edge;
        }
        let marker_start = self.state.markers.len();
        if let Some(marker) = &block.marker {
            self.state.markers.push((marker.clone(), Rc::clone(s), cx));
        }
        match &block.kind {
            Kind::Flow(children) => self.flow_children(children, s, cx, width, cursor),
            Kind::Inline(inline) => self.inline(inline, s, cx, width, cursor),
            Kind::Table(table) => {
                if let Some(geom) = geom {
                    self.table(table, cx, geom, cursor);
                }
            }
            Kind::Image(id) => {
                let (_, height) = image_size.unwrap_or((0.0, 0.0));
                let items = vec![Item::Image {
                    x: cx,
                    y: cursor.y,
                    w: width,
                    h: height,
                    id: *id,
                }];
                self.push_unit(cursor.y, cursor.y + height, items);
                cursor.y += height;
            }
            Kind::Fixed(fixed) => {
                let items = fixed_items(fixed, cx, cursor.y);
                self.push_unit(cursor.y, cursor.y + fixed.height, items);
                cursor.y += fixed.height;
            }
        }
        if self.state.markers.len() > marker_start {
            self.resolve(cursor);
            let (ascent, descent) = self.strut(s);
            let items = self.marker_items(cursor.y + ascent);
            self.push_unit(cursor.y, cursor.y + ascent + descent, items);
            cursor.y += ascent + descent;
        }
        let bottom_edge = border[2] + padding[2];
        let specified_height = s.height.resolve(0.0);
        let minimum = s.min_height.or_zero(0.0);
        if bottom_edge != 0.0 || specified_height.is_some() || minimum > 0.0 {
            self.resolve(cursor);
        }
        let top = self.state.frames[frame_index];
        if let Some(top) = top {
            let content_top = top + top_edge;
            let height_frame = top_edge + bottom_edge;
            let height = specified_height.map(|h| {
                if s.border_box {
                    (h - height_frame).max(0.0)
                } else {
                    h
                }
            });
            let min = if s.border_box {
                (minimum - height_frame).max(0.0)
            } else {
                minimum
            };
            let mut used = height.unwrap_or(cursor.y - content_top).max(min);
            if let Some(maximum) = s.max_height.resolve(0.0) {
                used = used.min(maximum.max(min));
            }
            cursor.y = content_top + used;
            cursor.y += bottom_edge;
            let bottom = cursor.y;
            self.state.decos[deco_index].y = top;
            self.state.decos[deco_index].h = (bottom - top).max(0.0);
            if self.state.units.len() == first && bottom > top {
                self.push_unit(top, bottom, Vec::new());
            }
            let mut marks = mark_items(&block.marks, bx, top, width + frame, bottom - top);
            if let Some(unit) = self.state.units.get_mut(first) {
                marks.append(&mut unit.items);
                unit.items = marks;
            } else {
                self.state.pending.extend(marks);
            }
        } else {
            self.state
                .pending
                .extend(mark_items(&block.marks, bx, cursor.y, width + frame, 0.0));
        }
        if s.position != Position::Static {
            let deco = &self.state.decos[deco_index];
            self.resolve_positioned(
                first_positioned,
                [
                    bx + border[3],
                    deco.y + border[0],
                    width + padding[1] + padding[3],
                    (deco.h - border[0] - border[2]).max(0.0),
                ],
                false,
            );
        }
        if s.position == Position::Relative {
            let (dx, dy) = relative_offset(s, available);
            for unit in &mut self.state.units[first..] {
                for item in &mut unit.items {
                    item.translate(dx, dy);
                }
            }
            for deco in &mut self.state.decos[deco_index..] {
                deco.translate(dx, dy);
            }
            for overlay in &mut self.state.overlays[first_overlay..] {
                for item in &mut overlay.items {
                    item.translate(dx, dy);
                }
            }
            for positioned in &mut self.state.positioned[first_positioned..] {
                positioned.translate(dx, dy);
            }
            for repeat in &mut self.state.repeats[first_repeat..] {
                repeat.translate(dx, dy);
            }
        }
        self.state.frames.pop();
        if s.avoid_break_inside {
            self.state.inside.pop();
        }
        cursor.margin.add(margins[2]);
        match s.break_after {
            Break::Page => self.state.forced = true,
            Break::Column => self.state.column = true,
            Break::Avoid => self.state.avoid = true,
            Break::Auto => {}
        }
    }

    fn flow_children(
        &mut self,
        children: &'a [Block],
        style: &Style,
        x: f32,
        width: f32,
        cursor: &mut Cursor,
    ) {
        if matches!(style.display, Display::Flex | Display::Grid) {
            if let Err(error) = self.formatting(children, style, x, width, cursor) {
                self.error = Some(GoatError::message(error.to_string()));
            }
        } else {
            for child in children {
                self.block(child, x, width, cursor);
            }
        }
    }

    pub fn sub_content(&mut self, block: &'a Block, width: f32) -> SubLayout<'a> {
        #[cfg(test)]
        SUB_LAYOUTS.with(|count| count.set(count.get() + 1));
        let saved = std::mem::take(&mut self.state);
        let mut cursor = Cursor::default();
        if !self.deeper() {
            return self.finish_sub(saved, 0.0);
        }
        match &block.kind {
            Kind::Flow(children) => {
                self.flow_children(children, &block.style, 0.0, width, &mut cursor)
            }
            Kind::Inline(inline) => self.inline(inline, &block.style, 0.0, width, &mut cursor),
            Kind::Image(id) => {
                let (w, h) = self.image_size(*id, &block.style, width);
                self.push_unit(
                    0.0,
                    h,
                    vec![Item::Image {
                        x: 0.0,
                        y: 0.0,
                        w,
                        h,
                        id: *id,
                    }],
                );
                cursor.y = h;
            }
            Kind::Table(table) => {
                let geom = self.table_geometry(table, &block.style, width);
                self.table(table, 0.0, geom, &mut cursor);
            }
            Kind::Fixed(fixed) => {
                self.push_unit(0.0, fixed.height, fixed_items(fixed, 0.0, 0.0));
                cursor.y = fixed.height;
            }
        }
        if block.style.position != Position::Static {
            let padding = block.style.padding.map(|value| value.or_zero(width));
            self.resolve_positioned(
                0,
                [
                    -padding[3],
                    -padding[0],
                    width + padding[1] + padding[3],
                    cursor.y + cursor.margin.value() + padding[0] + padding[2],
                ],
                false,
            );
        }
        self.finish_sub(saved, cursor.y + cursor.margin.value())
    }

    pub fn sub_flow_block(&mut self, block: &'a Block, width: f32) -> SubLayout<'a> {
        let saved = std::mem::take(&mut self.state);
        let mut cursor = Cursor::default();
        self.flow_block(block, 0.0, width, &mut cursor);
        self.finish_sub(saved, cursor.y + cursor.margin.value())
    }

    fn finish_sub(&mut self, saved: State<'a>, height: f32) -> SubLayout<'a> {
        if !self.state.pending.is_empty() {
            self.push_unit(height, height, Vec::new());
        }
        let state = std::mem::replace(&mut self.state, saved);
        let height = state
            .floats
            .iter()
            .map(|area| area.y + area.height)
            .fold(height, f32::max);
        SubLayout {
            units: state.units,
            decos: state.decos,
            overlays: state.overlays,
            fixed: state.fixed,
            positioned: state.positioned,
            repeats: state.repeats,
            height,
            first_baseline: state.first_baseline.unwrap_or(height),
            last_baseline: state.last_baseline.unwrap_or(height),
        }
    }

    pub fn absorb(&mut self, mut sub: SubLayout<'a>, units: &mut Vec<Unit>) {
        self.state.first_baseline.get_or_insert(sub.first_baseline);
        self.state.last_baseline = Some(sub.last_baseline);
        units.append(&mut sub.units);
        self.state.decos.append(&mut sub.decos);
        self.state.overlays.append(&mut sub.overlays);
        self.state.fixed.append(&mut sub.fixed);
        self.state.positioned.append(&mut sub.positioned);
        self.state.repeats.append(&mut sub.repeats);
    }

    pub fn merge_units(&mut self, mut units: Vec<Unit>) {
        units.sort_by(|left, right| left.top.total_cmp(&right.top));
        let mut merged: Vec<Unit> = Vec::with_capacity(units.len());
        for mut unit in units {
            if let Some(previous) = merged.last_mut()
                && unit.top < previous.bottom - 0.001
            {
                previous.bottom = previous.bottom.max(unit.bottom);
                previous.start = previous.start.min(unit.start);
                previous.forced |= unit.forced;
                previous.column |= unit.column;
                previous.avoid |= unit.avoid;
                previous.items.append(&mut unit.items);
            } else {
                merged.push(unit);
            }
        }
        for unit in merged {
            self.state.forced |= unit.forced;
            self.state.column |= unit.column;
            self.state.avoid |= unit.avoid;
            self.note_start(unit.start);
            self.push_unit(unit.top, unit.bottom, unit.items);
        }
    }

    pub fn image_size(&self, id: ImageId, s: &Style, available: f32) -> (f32, f32) {
        let image = &self.images.list[id];
        let ratio = image.intrinsic.0 / image.intrinsic.1.max(1.0);
        let w = s.width.resolve(available);
        let h = s.height.resolve(0.0);
        let mut width = w.unwrap_or_else(|| h.map_or(image.intrinsic.0, |h| h * ratio));
        let mut height = h.unwrap_or(width / ratio);
        if let Some(maximum) = s.max_width.resolve(available)
            && width > maximum
        {
            width = maximum;
            if h.is_none() {
                height = width / ratio;
            }
        }
        let minimum = s.min_width.or_zero(available);
        if width < minimum {
            width = minimum;
            if h.is_none() {
                height = width / ratio;
            }
        }
        if let Some(maximum) = s.max_height.resolve(0.0)
            && height > maximum
        {
            height = maximum;
            if w.is_none() {
                width = height * ratio;
            }
        }
        (width.max(0.0), height.max(0.0))
    }

    fn strut(&mut self, style: &Style) -> (f32, f32) {
        if !style.strut {
            return (0.0, 0.0);
        }
        let face = self.fonts.primary(style.family, style.weight, style.italic);
        self.extents(style, face)
    }

    fn extents(&self, style: &Style, face: Option<FaceId>) -> (f32, f32) {
        let (ascent, descent, gap) = face.map_or((0.8, 0.2, 0.0), |id| {
            let face = &self.fonts.faces[id];
            (face.ascent, face.descent, face.line_gap)
        });
        let a = ascent * style.font_size;
        let d = descent * style.font_size;
        // Word processors measure a line with the font's line gap and put any extra
        // space above the text.
        let natural = a + d + gap * style.font_size;
        match style.line_height {
            LineHeight::Font(_) | LineHeight::AtLeast(_) => {
                let line = style.used_line_height(natural);
                (line - d, d)
            }
            LineHeight::Exact(px) => {
                let below = if px < natural && natural > 0.0 {
                    d * px / natural
                } else {
                    d
                };
                (px - below, below)
            }
            _ => {
                let leading = (style.used_line_height(a + d) - a - d) / 2.0;
                (a + leading, d + leading)
            }
        }
    }

    fn marker_items(&mut self, baseline: f32) -> Vec<Item> {
        let mut items = Vec::new();
        for (text, style, right) in std::mem::take(&mut self.state.markers) {
            let mut shaped = Vec::new();
            let mut width = 0.0;
            for ch in text.chars() {
                if let Some(face) =
                    self.fonts
                        .face_for(style.family, style.weight, style.italic, ch)
                {
                    let f = &self.fonts.faces[face];
                    let gid = f.font.glyph_for_char(ch).unwrap_or(0);
                    let advance = f.advance_em(gid) * style.font_size;
                    shaped.push((
                        face,
                        Glyph {
                            gid,
                            unicode: Unicode::Scalar(ch),
                            advance,
                            x_offset: 0.0,
                            y_offset: 0.0,
                        },
                    ));
                    width += advance;
                }
            }
            let mut x = right - width;
            for (face, glyph) in shaped {
                let advance = glyph.advance;
                append_glyph(&mut items, [x, baseline], face, &style, glyph);
                x += advance;
            }
        }
        items
    }

    pub fn intrinsic(&mut self, block: &Block) -> (f32, f32) {
        let (mut min, mut max) = self.intrinsic_content(block);
        let s = &block.style;
        if let Len::Px(width) = s.width {
            min = width;
            max = width;
        }
        if let Len::Px(width) = s.max_width {
            min = min.min(width);
            max = max.min(width);
        }
        let frame = s.frame(1, 0.0) + s.frame(3, 0.0);
        (min + frame, max + frame)
    }

    pub fn intrinsic_content(&mut self, block: &Block) -> (f32, f32) {
        let key = std::ptr::from_ref(block);
        if let Some(&known) = self.intrinsics.get(&key) {
            return known;
        }
        let sizes = self.measure_intrinsic(block);
        self.intrinsics.insert(key, sizes);
        sizes
    }

    fn measure_intrinsic(&mut self, block: &Block) -> (f32, f32) {
        if !self.deeper() {
            return (0.0, 0.0);
        }
        match &block.kind {
            Kind::Image(id) => {
                let (w, _) = self.image_size(*id, &block.style, 1.0e6);
                (w, w)
            }
            Kind::Fixed(fixed) => (fixed.width, fixed.width),
            Kind::Table(table) => self.table_intrinsic(table, &block.style),
            Kind::Flow(children) => {
                let (mut min, mut max) = (0.0f32, 0.0f32);
                for child in children {
                    let (a, b) = self.intrinsic(child);
                    min = min.max(a);
                    max = max.max(b);
                }
                (min, max)
            }
            Kind::Inline(inline) => {
                let prepared = self.prepare(inline, 0.0, block.style.rtl);
                let mut sizes = Vec::with_capacity(prepared.atoms.len());
                for atom in &prepared.atoms {
                    sizes.push(match atom {
                        Atom::Image(id, s) => {
                            let (w, _) = self.image_size(*id, s, 1.0e6);
                            (w, w)
                        }
                        Atom::Block(block) => self.intrinsic(block),
                        Atom::Fixed(fixed) => (fixed.width, fixed.width),
                    });
                }
                let breaks = prepared.breaks();
                let (mut min, mut max, mut line) = (0.0f32, 0.0f32, 0.0f32);
                let mut previous = 0;
                for (end, mandatory) in breaks {
                    let visible = prepared.trim_end(previous, end);
                    let mut small = 0.0;
                    let mut large = 0.0;
                    for ch in &prepared.chars[previous..visible] {
                        let (a, b) = ch.atom.map_or((ch.advance, ch.advance), |id| sizes[id]);
                        small += a + ch.before + ch.after;
                        large += b + ch.before + ch.after;
                    }
                    min = min.max(small);
                    // Spaces between words remain in max-content width.
                    for ch in &prepared.chars[visible..end] {
                        large += ch.advance + ch.before + ch.after;
                    }
                    line += large;
                    if mandatory {
                        max = max.max(line);
                        line = 0.0;
                    }
                    previous = end;
                }
                (min, max.max(line))
            }
        }
    }

    fn prepare<'b>(&mut self, inline: &'b [Inline], width: f32, rtl: bool) -> Prepared<'b> {
        let mut p = Prepared {
            chars: Vec::new(),
            styles: Vec::new(),
            boxes: Vec::new(),
            atoms: Vec::new(),
            glyphs: Vec::new(),
            anchored: Vec::new(),
            tabs: false,
        };
        let mut stack: Vec<usize> = Vec::new();
        for item in inline {
            match item {
                Inline::Open(s, marks) => {
                    let shift = stack.last().map_or(0.0, |&id| p.boxes[id].shift) + raise(s);
                    let inherited = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    let own = relative_offset(s, width);
                    let offset = (inherited.0 + own.0, inherited.1 + own.1);
                    let id = p.boxes.len();
                    p.boxes.push(Span {
                        start: p.chars.len(),
                        end: p.chars.len(),
                        style: s,
                        marks,
                        shift,
                        offset,
                    });
                    stack.push(id);
                }
                Inline::Close => {
                    if let Some(id) = stack.pop() {
                        p.boxes[id].end = p.chars.len();
                    }
                }
                Inline::Text(text, s) => {
                    let style = p.styles.len();
                    p.styles.push(s);
                    let shift = stack.last().map_or(0.0, |&id| p.boxes[id].shift);
                    let offset = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    let text = transform(text, s.transform);
                    let office = s.white_space == WhiteSpace::Office;
                    let mut column = 0;
                    for ch in text.chars() {
                        if matches!(ch, '\u{00ad}' | '\r') {
                            continue;
                        }
                        if office {
                            if ch == '\t' {
                                p.tabs = true;
                                self.special(&mut p, style, (shift, offset), Special::Tab);
                            } else {
                                let ch = if matches!(ch, '\n' | '\x0b' | '\x0c') {
                                    ' '
                                } else {
                                    ch
                                };
                                self.character(&mut p, ch, style, shift, false, offset);
                                if let Some(last) = p.chars.last_mut() {
                                    last.hang = matches!(ch, ' ' | '\u{3000}');
                                }
                            }
                            continue;
                        }
                        if ch == '\t' && !s.white_space.collapses() {
                            let count = 8 - column % 8;
                            for _ in 0..count {
                                self.character(&mut p, ' ', style, shift, false, offset);
                            }
                            column += count;
                            continue;
                        }
                        let ch = if ch.is_ascii_whitespace()
                            && !(ch == '\n' && s.white_space.keeps_newlines())
                        {
                            ' '
                        } else {
                            ch
                        };
                        let collapsible = ch == ' ' && s.white_space.collapses();
                        if collapsible && p.chars.last().is_some_and(|c| c.collapsible) {
                            continue;
                        }
                        self.character(&mut p, ch, style, shift, collapsible, offset);
                        // Preserved spaces that wrap hang past the line's end (CSS Text 3).
                        if ch == ' '
                            && s.white_space == WhiteSpace::PreWrap
                            && let Some(last) = p.chars.last_mut()
                        {
                            last.hang = true;
                        }
                        if ch == '\n' {
                            column = 0;
                        } else {
                            column += 1;
                        }
                    }
                }
                Inline::Break(s) => {
                    let style = p.styles.len();
                    p.styles.push(s);
                    self.character(&mut p, '\n', style, 0.0, false, (0.0, 0.0));
                }
                Inline::Strut(s) | Inline::Note(_, s) | Inline::Anchored(_, s) => {
                    let style = p.styles.len();
                    p.styles.push(s);
                    let shift = stack.last().map_or(0.0, |&id| p.boxes[id].shift);
                    let offset = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    let special = match item {
                        Inline::Note(id, _) => Special::Note(*id),
                        Inline::Anchored(anchored, _) => {
                            p.anchored.push(anchored.as_ref());
                            Special::Anchored(p.anchored.len() - 1)
                        }
                        _ => Special::Strut,
                    };
                    self.special(&mut p, style, (shift, offset), special);
                }
                Inline::Fixed(fixed, s) => {
                    let atom = p.atoms.len();
                    p.atoms.push(Atom::Fixed(fixed.as_ref()));
                    let style = p.styles.len();
                    p.styles.push(s);
                    let shift = stack.last().map_or(0.0, |&id| p.boxes[id].shift);
                    let offset = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    p.chars.push(Character {
                        ch: '\u{fffc}',
                        style,
                        face: None,
                        glyphs: 0..0,
                        level: Level::ltr(),
                        advance: 0.0,
                        before: 0.0,
                        after: 0.0,
                        shift,
                        offset,
                        collapsible: false,
                        hang: false,
                        atom: Some(atom),
                        special: Special::None,
                    });
                }
                Inline::Image(id, s) => {
                    let atom = p.atoms.len();
                    p.atoms.push(Atom::Image(*id, s));
                    let style = p.styles.len();
                    p.styles.push(s);
                    let shift = stack.last().map_or(0.0, |&id| p.boxes[id].shift);
                    let offset = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    p.chars.push(Character {
                        ch: '\u{fffc}',
                        style,
                        face: None,
                        glyphs: 0..0,
                        level: Level::ltr(),
                        advance: 0.0,
                        before: 0.0,
                        after: 0.0,
                        shift,
                        offset,
                        collapsible: false,
                        hang: false,
                        atom: Some(atom),
                        special: Special::None,
                    });
                }
                Inline::Block(block) => {
                    let atom = p.atoms.len();
                    p.atoms.push(Atom::Block(block));
                    let style = p.styles.len();
                    p.styles.push(&block.style);
                    let shift =
                        stack.last().map_or(0.0, |&id| p.boxes[id].shift) + raise(&block.style);
                    let offset = stack.last().map_or((0.0, 0.0), |&id| p.boxes[id].offset);
                    p.chars.push(Character {
                        ch: '\u{fffc}',
                        style,
                        face: None,
                        glyphs: 0..0,
                        level: Level::ltr(),
                        advance: 0.0,
                        before: 0.0,
                        after: 0.0,
                        shift,
                        offset,
                        collapsible: false,
                        hang: false,
                        atom: Some(atom),
                        special: Special::None,
                    });
                }
            }
        }
        for span in &p.boxes {
            if span.end > span.start {
                p.chars[span.start].before += span.style.frame(3, width);
                p.chars[span.end - 1].after += span.style.frame(1, width);
            }
        }
        p.shape(self.fonts, rtl);
        p
    }

    fn character(
        &mut self,
        p: &mut Prepared<'_>,
        ch: char,
        style: usize,
        shift: f32,
        collapsible: bool,
        offset: (f32, f32),
    ) {
        let s = p.styles[style];
        let face = if matches!(ch, '\n' | '\u{200b}' | PLACE) {
            None
        } else {
            self.fonts.face_for(s.family, s.weight, s.italic, ch)
        };
        p.chars.push(Character {
            ch,
            style,
            face,
            glyphs: 0..0,
            level: Level::ltr(),
            advance: 0.0,
            before: 0.0,
            after: 0.0,
            shift,
            offset,
            collapsible,
            hang: false,
            atom: None,
            special: Special::None,
        });
    }

    /// A character standing for `special`: a tab, or a mark with no width.
    fn special(
        &mut self,
        p: &mut Prepared<'_>,
        style: usize,
        (shift, offset): (f32, (f32, f32)),
        special: Special,
    ) {
        p.chars.push(Character {
            ch: if special == Special::Tab { '\t' } else { PLACE },
            style,
            face: None,
            glyphs: 0..0,
            level: Level::ltr(),
            advance: 0.0,
            before: 0.0,
            after: 0.0,
            shift,
            offset,
            collapsible: false,
            hang: false,
            atom: None,
            special,
        });
    }

    fn atoms(&mut self, p: &Prepared<'a>, available: f32) -> Vec<AtomBox<'a>> {
        let mut out = Vec::with_capacity(p.atoms.len());
        for atom in &p.atoms {
            out.push(match atom {
                Atom::Image(id, style) => {
                    let (w, h) = self.image_size(*id, style, available);
                    let left = style.frame(3, available);
                    let right = style.frame(1, available);
                    let top = style.frame(0, available);
                    let bottom = style.frame(2, available);
                    AtomBox {
                        w: left + w + right,
                        h: top + h + bottom,
                        baseline: top + h + bottom,
                        items: vec![Item::Image {
                            x: left,
                            y: top,
                            w,
                            h,
                            id: *id,
                        }],
                        positioned: Vec::new(),
                        fixed: Vec::new(),
                    }
                }
                Atom::Block(block) => {
                    let (min, max) = self.intrinsic(block);
                    let width = max.min(available).max(min);
                    let mut sub = self.sub_flow_block(block, width);
                    let positioned = std::mem::take(&mut sub.positioned);
                    let fixed = std::mem::take(&mut sub.fixed);
                    AtomBox {
                        w: width,
                        h: sub.height,
                        baseline: sub.last_baseline,
                        items: sub.into_items(),
                        positioned,
                        fixed,
                    }
                }
                Atom::Fixed(fixed) => AtomBox {
                    w: fixed.width,
                    h: fixed.height,
                    baseline: fixed.baseline,
                    items: fixed_items(fixed, 0.0, 0.0),
                    positioned: Vec::new(),
                    fixed: Vec::new(),
                },
            });
        }
        out
    }

    fn inline(
        &mut self,
        inline: &'a [Inline],
        style: &Style,
        x: f32,
        width: f32,
        cursor: &mut Cursor,
    ) {
        let mut p = self.prepare(inline, width, style.rtl);
        if p.chars.is_empty() {
            return;
        }
        let atoms = self.atoms(&p, width);
        for ch in &mut p.chars {
            if let Some(id) = ch.atom {
                ch.advance = atoms[id].w;
            }
        }
        let breaks = p.breaks();
        let first_unit = self.state.units.len();
        let (above, below) = self.strut(style);
        let mut start = 0;
        let mut line_index = 0;
        self.resolve(cursor);
        let top = cursor.y;
        while start < p.chars.len() {
            while start < p.chars.len() && p.chars[start].collapsible {
                start += 1;
            }
            if start == p.chars.len() {
                break;
            }
            let indent = if line_index == 0 {
                style.text_indent.or_zero(width)
            } else {
                0.0
            };
            let (left, right, next_float) =
                self.float_space(x, width, cursor.y, (above + below).max(0.001));
            let available = (right - left).max(0.0);
            let origin = left - x + indent;
            let line = p.line(start, (available - indent).max(0.0), origin, &breaks);
            if p.measure(start, p.trim_end(start, line.end), origin, None) > available
                && available < width
                && next_float.is_finite()
            {
                cursor.y = next_float;
                continue;
            }
            let context = LineContext {
                p: &p,
                atoms: &atoms,
                style,
                x: left,
                width: available,
                indent,
                last: line.end == p.chars.len(),
                top,
                origin,
            };
            self.line(&line, context, cursor);
            start = line.end;
            line_index += 1;
        }
        let count = self.state.units.len() - first_unit;
        for index in 1..count {
            if index < style.orphans as usize || count - index < style.widows as usize {
                self.state.units[first_unit + index].avoid = true;
            }
        }
    }

    fn line(&mut self, line: &Line, context: LineContext<'_, 'a>, cursor: &mut Cursor) {
        let LineContext {
            p,
            atoms,
            style,
            x,
            width,
            indent,
            last,
            top,
            origin,
        } = context;
        let start = line.start;
        let end = p.trim_end(start, line.end);
        let marks = &p.chars[start..line.end];
        if start == end
            && !marks
                .iter()
                .any(|c| c.ch == '\n' || matches!(c.special, Special::Strut))
        {
            // Notes and drawings anchored in a line with nothing else still need a place.
            if marks
                .iter()
                .any(|c| matches!(c.special, Special::Note(_) | Special::Anchored(_)))
            {
                self.resolve(cursor);
                let items = self.line_marks(p, marks, (x + indent, cursor.y), top);
                self.push_unit(cursor.y, cursor.y, items);
            }
            return;
        }
        let mut tabs = Vec::new();
        let measured = p.measure(start, end, origin, Some(&mut tabs));
        let free = (width - indent - measured).max(0.0);
        // Justification stretches only the spaces after a line's last tab.
        let last_tab = tabs.last().map_or(start, |&(index, _, _)| index + 1);
        let spaces = p.chars[last_tab..end]
            .iter()
            .filter(|ch| ch.ch == ' ')
            .count();
        let extra = if style.text_align == TextAlign::Justify && !last && !line.hard && spaces > 0 {
            free / spaces as f32
        } else {
            0.0
        };
        let offset = match style.text_align {
            TextAlign::Right => free,
            TextAlign::Start if style.rtl => free,
            TextAlign::End if !style.rtl => free,
            TextAlign::Center => free / 2.0,
            _ => 0.0,
        };
        let levels: Vec<Level> = p.chars[start..end].iter().map(|ch| ch.level).collect();
        let visual = BidiInfo::reorder_visual(&levels);
        let mut positions = vec![(0.0, 0.0); end - start];
        let mut px = x + indent + offset;
        for &index in &visual {
            let ch = &p.chars[start + index];
            let advance = if ch.special == Special::Tab {
                tabs.iter()
                    .find(|&&(at, _, _)| at == start + index)
                    .map_or(0.0, |&(_, advance, _)| advance)
            } else {
                ch.advance
            };
            let stretch = if ch.ch == ' ' && start + index >= last_tab {
                extra
            } else {
                0.0
            };
            let right = px + ch.before + advance + ch.after + stretch;
            positions[index] = (px, right);
            px = right;
        }
        let (mut above, mut below) = self.strut(style);
        // The line's text, and the paragraph mark when it ends the line. Without a strut
        // (Office text), a line break's font sets the height of the line it ends.
        let measured_chars = p.chars[start..end].iter().chain(
            marks[end - start..]
                .iter()
                .filter(|ch| ch.special == Special::Strut || (!style.strut && ch.ch == '\n')),
        );
        for ch in measured_chars {
            if matches!(ch.special, Special::Note(_) | Special::Anchored(_)) {
                continue;
            }
            let s = p.styles[ch.style];
            let (a, d) = match ch.atom {
                Some(id) => (atoms[id].baseline, atoms[id].h - atoms[id].baseline),
                None if matches!(ch.special, Special::Tab | Special::Strut) || ch.ch == '\n' => {
                    let face = self.fonts.primary(s.family, s.weight, s.italic);
                    self.extents(s, face)
                }
                None => self.extents(s, ch.face),
            };
            above = above.max(a + ch.shift);
            below = below.max(d - ch.shift);
        }
        for span in &p.boxes {
            if span.start < end && span.end > start {
                let (a, d) = self.strut(span.style);
                above = above.max(a + span.shift);
                below = below.max(d - span.shift);
            }
        }
        self.resolve(cursor);
        let y = cursor.y;
        let baseline = y + above;
        let height = (above + below).max(0.0);
        self.state.first_baseline.get_or_insert(baseline);
        self.state.last_baseline = Some(baseline);
        let mut items = self.marker_items(baseline);
        for span in &p.boxes {
            if span.end <= start || span.start >= end {
                continue;
            }
            let s = span.style;
            let begin = span.start.max(start);
            let finish = span.end.min(end);
            let first = span.start >= start;
            let final_piece = span.end <= end;
            let left_margin = if first {
                s.margin[3].or_zero(width)
            } else {
                0.0
            };
            let right_margin = if final_piece {
                s.margin[1].or_zero(width)
            } else {
                0.0
            };
            let (left, right) = span_bounds(&positions[begin - start..finish - start]);
            let (left, right) = (
                left + left_margin + span.offset.0,
                right - right_margin + span.offset.0,
            );
            let face = self.fonts.primary(s.family, s.weight, s.italic);
            let (ascent, descent) = face.map_or((0.8, 0.2), |id| {
                (self.fonts.faces[id].ascent, self.fonts.faces[id].descent)
            });
            let content_top = baseline - span.shift + span.offset.1
                - (ascent - descent + 1.0) * s.font_size / 2.0;
            let top_padding = s.padding[0].or_zero(width) + s.border_width[0];
            let bottom_padding = s.padding[2].or_zero(width) + s.border_width[2];
            let mut border = s.border_width;
            if !first {
                border[3] = 0.0;
            }
            if !final_piece {
                border[1] = 0.0;
            }
            let deco = Deco {
                x: left,
                y: content_top - top_padding,
                w: right - left,
                h: s.font_size + top_padding + bottom_padding,
                background: s.background,
                radius: s.radius,
                border,
                colors: s.border_color,
                styles: s.border_style,
            };
            if s.visible {
                items.extend(deco.items(f32::NEG_INFINITY, f32::INFINITY));
            }
            let (a, d) = self.extents(s, face);
            let mut marks = span.marks.clone();
            if !first {
                marks.anchor = None;
                marks.bookmark = None;
            }
            items.extend(mark_items(
                &marks,
                left,
                baseline - span.shift + span.offset.1 - a,
                right - left,
                a + d,
            ));
        }
        for &index in &visual {
            let ch = &p.chars[start + index];
            let s = p.styles[ch.style];
            if !s.visible {
                continue;
            }
            let cx = positions[index].0 + ch.before + ch.offset.0;
            if let Some(id) = ch.atom {
                let atom = &atoms[id];
                for positioned in &atom.positioned {
                    let mut positioned = *positioned;
                    positioned.translate(cx, baseline - ch.shift + ch.offset.1 - atom.baseline);
                    self.state.positioned.push(positioned);
                }
                self.state.fixed.extend(atom.fixed.iter().cloned());
                for item in &atom.items {
                    let mut item = item.clone();
                    item.translate(cx, baseline - ch.shift + ch.offset.1 - atom.baseline);
                    items.push(item);
                }
                continue;
            }
            if ch.special == Special::Tab {
                let leader = tab_leader(&tabs, start + index);
                if leader != Leader::None {
                    let (from, to) = positions[index];
                    self.leader_items(&mut items, s, leader, [from, to], baseline - ch.shift);
                }
                continue;
            }
            let Some(face) = ch.face else { continue };
            let mut gx = cx;
            let stretched = start + index >= last_tab;
            for (index, glyph) in p.glyphs[ch.glyphs.clone()].iter().enumerate() {
                let mut glyph = glyph.clone();
                if index == 0 && ch.ch == ' ' && stretched {
                    glyph.advance += extra;
                }
                let advance = glyph.advance;
                append_glyph(
                    &mut items,
                    [gx, baseline - ch.shift + ch.offset.1],
                    face,
                    s,
                    glyph,
                );
                gx += advance;
            }
        }
        items.extend(self.line_marks(p, marks, (x + indent + offset, y), top));
        // Decorations propagate over descendants without becoming inherited CSS values.
        decoration_items(
            &mut items,
            style.decoration,
            style.decoration_color.unwrap_or(style.color),
            [x + indent + offset, baseline, measured, style.font_size],
        );
        for span in &p.boxes {
            if span.start >= end || span.end <= start {
                continue;
            }
            let (left, right) =
                span_bounds(&positions[span.start.max(start) - start..span.end.min(end) - start]);
            decoration_items(
                &mut items,
                span.style.decoration,
                span.style.decoration_color.unwrap_or(span.style.color),
                [
                    left + span.offset.0,
                    baseline - span.shift + span.offset.1,
                    right - left,
                    span.style.font_size,
                ],
            );
        }
        self.push_unit(y, y + height, items);
        cursor.y += height;
    }
}

pub(super) fn used_width(s: &Style, available: f32, auto: f32, frame: f32) -> f32 {
    let adjust = |width: f32| {
        if s.border_box {
            (width - frame).max(0.0)
        } else {
            width
        }
    };
    let min = adjust(s.min_width.or_zero(available));
    let mut width = s.width.resolve(available).map_or(auto, adjust);
    if let Some(max) = s.max_width.resolve(available) {
        width = width.min(adjust(max));
    }
    width.max(min)
}

fn transform(text: &str, mode: Transform) -> Cow<'_, str> {
    match mode {
        Transform::None => Cow::Borrowed(text),
        Transform::Upper => Cow::Owned(text.to_uppercase()),
        Transform::Lower => Cow::Owned(text.to_lowercase()),
        Transform::Capitalize => {
            let mut out = String::new();
            let mut word_start = true;
            for ch in text.chars() {
                if word_start {
                    out.extend(ch.to_uppercase());
                } else {
                    out.push(ch);
                }
                word_start = ch.is_whitespace();
            }
            Cow::Owned(out)
        }
    }
}

fn raise(style: &Style) -> f32 {
    match style.vertical_align {
        VAlign::Px(px) => px,
        VAlign::Super => style.font_size * 0.5,
        VAlign::Sub => -style.font_size * 0.5,
        _ => 0.0,
    }
}

fn relative_offset(style: &Style, width: f32) -> (f32, f32) {
    if style.position != Position::Relative {
        return (0.0, 0.0);
    }
    (
        style.inset[3]
            .resolve(width)
            .unwrap_or_else(|| -style.inset[1].or_zero(width)),
        style.inset[0]
            .resolve(0.0)
            .unwrap_or_else(|| -style.inset[2].or_zero(0.0)),
    )
}

struct Character {
    ch: char,
    style: usize,
    face: Option<FaceId>,
    glyphs: Range<usize>,
    level: Level,
    advance: f32,
    before: f32,
    after: f32,
    shift: f32,
    offset: (f32, f32),
    collapsible: bool,
    /// A space that hangs past the end of its line instead of counting toward it.
    hang: bool,
    atom: Option<usize>,
    special: Special,
}

/// A character that stands for something other than a glyph.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Special {
    None,
    /// A tab advancing to the next tab stop.
    Tab,
    /// A paragraph mark: line height, no glyph.
    Strut,
    /// A note reference.
    Note(usize),
    /// An anchored drawing, by index in `Prepared::anchored`.
    Anchored(usize),
}

/// The character that holds a place for a [`Special`] without changing line breaks.
const PLACE: char = '\u{2060}';

struct Span<'a> {
    start: usize,
    end: usize,
    style: &'a Style,
    marks: &'a Marks,
    shift: f32,
    offset: (f32, f32),
}

enum Atom<'a> {
    Image(ImageId, &'a Style),
    Block(&'a Block),
    Fixed(&'a Fixed),
}
struct AtomBox<'a> {
    w: f32,
    h: f32,
    baseline: f32,
    items: Vec<Item>,
    positioned: Vec<Positioned<'a>>,
    fixed: Vec<Item>,
}
struct Prepared<'a> {
    chars: Vec<Character>,
    styles: Vec<&'a Style>,
    boxes: Vec<Span<'a>>,
    atoms: Vec<Atom<'a>>,
    glyphs: Vec<Glyph>,
    anchored: Vec<&'a super::boxes::Anchored>,
    /// Whether any character is a tab, so widths depend on where a line starts.
    tabs: bool,
}
struct Line {
    start: usize,
    end: usize,
    hard: bool,
}
struct LineContext<'a, 'b> {
    p: &'a Prepared<'b>,
    atoms: &'a [AtomBox<'b>],
    style: &'a Style,
    x: f32,
    width: f32,
    indent: f32,
    last: bool,
    /// The top of the paragraph, for drawings anchored to it.
    top: f32,
    /// Where the line starts, from the start of the content box: tab stops are measured
    /// from there.
    origin: f32,
}

/// Items for a fixed box with its top-left corner at (x, y).
pub(super) fn fixed_items(fixed: &Fixed, x: f32, y: f32) -> Vec<Item> {
    fixed
        .items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            item.translate(x, y);
            item
        })
        .collect()
}

impl Prepared<'_> {
    fn shape(&mut self, fonts: &Fonts, rtl: bool) {
        let mut text = String::new();
        let mut bytes = Vec::with_capacity(self.chars.len() + 1);
        for ch in &self.chars {
            bytes.push(text.len());
            text.push(ch.ch);
        }
        bytes.push(text.len());
        let bidi = BidiInfo::new(&text, Some(if rtl { Level::rtl() } else { Level::ltr() }));
        for (index, ch) in self.chars.iter_mut().enumerate() {
            ch.level = bidi.levels[bytes[index]];
        }
        let mut start = 0;
        while start < self.chars.len() {
            let first = &self.chars[start];
            let Some(face) = first.face else {
                start += 1;
                continue;
            };
            let mut script = first.ch.script();
            let mut end = start + 1;
            while end < self.chars.len() {
                let next = &self.chars[end];
                if next.face != Some(face) || next.style != first.style || next.level != first.level
                {
                    break;
                }
                let next_script = next.ch.script();
                if !matches!(next_script, Script::Common | Script::Inherited) {
                    if !matches!(script, Script::Common | Script::Inherited)
                        && script != next_script
                    {
                        break;
                    }
                    script = next_script;
                }
                end += 1;
            }
            let s = self.styles[first.style];
            let run = &text[bytes[start]..bytes[end]];
            let shaped = shaping::shape(
                &fonts.faces[face],
                run,
                first.level.is_rtl(),
                s.font_size,
                s.letter_spacing,
                s.word_spacing,
            );
            for shaped in shaped {
                let byte = bytes[start] + shaped.cluster;
                let Ok(index) = bytes.binary_search(&byte) else {
                    continue;
                };
                let ch = &mut self.chars[index];
                if ch.glyphs.is_empty() {
                    ch.glyphs.start = self.glyphs.len();
                }
                ch.advance += shaped.glyph.advance;
                self.glyphs.push(shaped.glyph);
                ch.glyphs.end = self.glyphs.len();
            }
            start = end;
        }
    }
    fn trim_end(&self, start: usize, mut end: usize) -> usize {
        while end > start && {
            let ch = &self.chars[end - 1];
            ch.collapsible
                || ch.hang
                || ch.ch == '\n'
                || matches!(
                    ch.special,
                    Special::Strut | Special::Note(_) | Special::Anchored(_)
                )
        } {
            end -= 1;
        }
        end
    }
    fn width(&self, start: usize, end: usize) -> f32 {
        self.chars[start..end]
            .iter()
            .map(|ch| ch.before + ch.advance + ch.after)
            .sum()
    }
    /// The width of `chars[start..end]` set on a line that starts `origin` px from the
    /// start of the content box, each tab advancing to its stop. `tabs` receives every
    /// tab's index, advance, and leader.
    fn measure(
        &self,
        start: usize,
        end: usize,
        origin: f32,
        mut tabs: Option<&mut Vec<(usize, f32, Leader)>>,
    ) -> f32 {
        if !self.tabs {
            return self.width(start, end);
        }
        let mut x = 0.0f32;
        let mut index = start;
        while index < end {
            let ch = &self.chars[index];
            if ch.special != Special::Tab {
                x += ch.before + ch.advance + ch.after;
                index += 1;
                continue;
            }
            let style = self.styles[ch.style];
            let at = origin + x;
            let stop = style
                .tabs
                .iter()
                .find(|stop| stop.position > at + 0.01)
                .copied()
                .unwrap_or_else(|| {
                    let interval = if style.tab_interval > 0.0 {
                        style.tab_interval
                    } else {
                        style.font_size * 4.0
                    };
                    let steps = ((at - style.tab_origin) / interval).floor() + 1.0;
                    super::style::TabStop {
                        position: style.tab_origin + steps * interval,
                        align: TabAlign::Left,
                        leader: Leader::None,
                    }
                });
            // The text after the tab, up to the next tab or the end of the line.
            let next = (index + 1..end)
                .find(|&i| self.chars[i].special == Special::Tab)
                .unwrap_or(end);
            let segment = match stop.align {
                TabAlign::Left => 0.0,
                TabAlign::Right => self.width(index + 1, next),
                TabAlign::Center => self.width(index + 1, next) / 2.0,
                TabAlign::Decimal => {
                    let point = (index + 1..next)
                        .find(|&i| self.chars[i].ch == '.')
                        .or_else(|| (index + 1..next).find(|&i| self.chars[i].ch == ','))
                        .unwrap_or(next);
                    self.width(index + 1, point)
                }
            };
            let advance = (stop.position - at - segment).max(0.0);
            if let Some(tabs) = tabs.as_deref_mut() {
                tabs.push((index, advance, stop.leader));
            }
            x += advance;
            index += 1;
        }
        x
    }
    fn breaks(&self) -> Vec<(usize, bool)> {
        let mut text = String::new();
        let mut ends = Vec::with_capacity(self.chars.len());
        for ch in &self.chars {
            text.push(ch.ch);
            ends.push(text.len());
        }
        linebreaks(&text)
            .filter_map(|(byte, opportunity)| {
                let end = ends.binary_search(&byte).ok()? + 1;
                let hard = opportunity == BreakOpportunity::Mandatory;
                (hard || self.styles[self.chars[end - 1].style].white_space.wraps())
                    .then_some((end, hard))
            })
            .collect()
    }
    fn line(&self, start: usize, available: f32, origin: f32, breaks: &[(usize, bool)]) -> Line {
        let break_index = breaks.partition_point(|&(end, _)| end <= start);
        let mut chosen = (self.chars.len(), true);
        let mut previous = None;
        for &(end, hard) in &breaks[break_index..] {
            let visible = self.trim_end(start, end);
            if self.measure(start, visible, origin, None) > available {
                if let Some(prior) = previous {
                    chosen = prior;
                } else if self.styles[self.chars[start].style].break_words {
                    let mut split = start + 1;
                    while split < visible
                        && self.measure(start, split + 1, origin, None) <= available
                    {
                        split += 1;
                    }
                    while split < visible && self.chars[split].glyphs.is_empty() {
                        split += 1;
                    }
                    chosen = (split, false);
                } else {
                    chosen = (end, hard);
                }
                break;
            }
            chosen = (end, hard);
            previous = Some((end, hard));
            if hard {
                break;
            }
        }
        Line {
            start,
            end: chosen.0,
            hard: chosen.1,
        }
    }
}

/// The leader of the tab at `index`, as measuring the line found it.
fn tab_leader(tabs: &[(usize, f32, Leader)], index: usize) -> Leader {
    tabs.iter()
        .find(|&&(at, _, _)| at == index)
        .map_or(Leader::None, |&(_, _, leader)| leader)
}

impl Engine<'_> {
    /// Leader characters repeated across a tab's span, `[from, to]`, on `baseline`.
    fn leader_items(
        &mut self,
        items: &mut Vec<Item>,
        style: &Style,
        leader: Leader,
        [from, to]: [f32; 2],
        baseline: f32,
    ) {
        let ch = match leader {
            Leader::None => return,
            Leader::Dot => '.',
            Leader::Hyphen => '-',
            Leader::Underscore => '_',
            Leader::Middle => '·',
        };
        let Some(face) = self
            .fonts
            .face_for(style.family, style.weight, style.italic, ch)
        else {
            return;
        };
        let font = &self.fonts.faces[face];
        let Some(gid) = font.font.glyph_for_char(ch) else {
            return;
        };
        let advance = font.advance_em(gid) * style.font_size;
        if advance <= 0.0 {
            return;
        }
        // Whole characters, ending a little before the text the tab leads to.
        let gap = advance * 0.5;
        let count = ((to - from - gap) / advance).floor();
        if count < 1.0 {
            return;
        }
        let mut x = to - gap - count * advance;
        for _ in 0..count as usize {
            append_glyph(
                items,
                [x, baseline],
                face,
                style,
                Glyph {
                    gid,
                    unicode: Unicode::Scalar(ch),
                    advance,
                    x_offset: 0.0,
                    y_offset: 0.0,
                },
            );
            x += advance;
        }
    }

    /// The note references and anchored drawings among `marks`, the characters of a line
    /// that starts at `line`; `top` is the paragraph's top.
    fn line_marks(
        &self,
        p: &Prepared<'_>,
        marks: &[Character],
        line: (f32, f32),
        top: f32,
    ) -> Vec<Item> {
        let mut items = Vec::new();
        for ch in marks {
            match ch.special {
                Special::Note(id) => items.push(Item::Note { id }),
                Special::Anchored(index) => {
                    let anchored = p.anchored[index];
                    let (x, page_x) = match anchored.x {
                        Anchor::Page(x) => (x, true),
                        Anchor::Flow(x) => (x, false),
                        Anchor::Line(x) => (line.0 + x, false),
                    };
                    let (y, page_y) = match anchored.y {
                        Anchor::Page(y) => (y, true),
                        Anchor::Flow(y) => (top + y, false),
                        Anchor::Line(y) => (line.1 + y, false),
                    };
                    items.push(Item::Group(Box::new(Group {
                        x,
                        y,
                        page_x,
                        page_y,
                        behind: anchored.behind,
                        transform: Matrix::IDENTITY,
                        clip: None,
                        alpha: 1.0,
                        items: anchored.items.clone(),
                    })));
                }
                _ => {}
            }
        }
        items
    }
}

fn span_bounds(positions: &[(f32, f32)]) -> (f32, f32) {
    positions.iter().fold(
        (f32::INFINITY, f32::NEG_INFINITY),
        |(left, right), &(x0, x1)| (left.min(x0), right.max(x1)),
    )
}

fn append_glyph(items: &mut Vec<Item>, pos: [f32; 2], face: FaceId, style: &Style, glyph: Glyph) {
    if let Some(Item::Text {
        x,
        y,
        width,
        face: last_face,
        size,
        color,
        glyphs,
    }) = items.last_mut()
        && *last_face == face
        && *size == style.font_size
        && *color == style.color
        && (*y - pos[1]).abs() < 0.001
        && (*x + *width - pos[0]).abs() < 0.001
    {
        *width += glyph.advance;
        glyphs.push(glyph);
    } else {
        items.push(Item::Text {
            x: pos[0],
            y: pos[1],
            width: glyph.advance,
            face,
            size: style.font_size,
            color: style.color,
            glyphs: vec![glyph],
        });
    }
}

pub(super) fn mark_items(marks: &Marks, x: f32, y: f32, w: f32, h: f32) -> Vec<Item> {
    let mut items = Vec::new();
    if let Some(name) = &marks.anchor {
        items.push(Item::Anchor {
            x,
            y,
            name: name.clone(),
        });
    }
    if let Some((level, title)) = &marks.bookmark {
        items.push(Item::Bookmark {
            x,
            y,
            level: *level,
            title: title.clone(),
        });
    }
    if let Some(target) = &marks.link {
        items.push(Item::Link {
            x,
            y,
            w,
            h,
            target: target.clone(),
        });
    }
    items
}

fn decoration_items(items: &mut Vec<Item>, decoration: Decoration, color: Color, dims: [f32; 4]) {
    let [x, baseline, width, size] = dims;
    for (draw, offset) in [
        (decoration.underline, 0.09),
        (decoration.overline, -0.8),
        (decoration.line_through, -0.3),
    ] {
        if draw {
            items.push(Item::Rect {
                x,
                y: baseline + offset * size,
                w: width,
                h: (size / 18.0).max(0.5),
                color,
                radius: 0.0,
            });
        }
    }
}

pub(super) fn borders(
    items: &mut Vec<Item>,
    rect: [f32; 4],
    widths: [f32; 4],
    colors: [Color; 4],
    styles: [BorderStyle; 4],
) {
    let [x, y, w, h] = rect;
    for side in 0..4 {
        let size = widths[side];
        if size <= 0.0 || styles[side] == BorderStyle::None || !colors[side].visible() {
            continue;
        }
        let (bx, by, bw, bh) = match side {
            0 => (x, y, w, size),
            1 => (x + w - size, y, size, h),
            2 => (x, y + h - size, w, size),
            _ => (x, y, size, h),
        };
        let horizontal = side.is_multiple_of(2);
        let length = if horizontal { bw } else { bh };
        match styles[side] {
            BorderStyle::Double => {
                for offset in [0.0, size * 2.0 / 3.0] {
                    items.push(Item::Rect {
                        x: bx + if horizontal { 0.0 } else { offset },
                        y: by + if horizontal { offset } else { 0.0 },
                        w: if horizontal { bw } else { size / 3.0 },
                        h: if horizontal { size / 3.0 } else { bh },
                        color: colors[side],
                        radius: 0.0,
                    });
                }
            }
            BorderStyle::Dashed | BorderStyle::Dotted => {
                let dash = if styles[side] == BorderStyle::Dashed {
                    size * 3.0
                } else {
                    size
                };
                if length > 0.0 {
                    items.push(Item::Dashes {
                        x: bx,
                        y: by,
                        w: bw,
                        h: bh,
                        dash,
                        horizontal,
                        color: colors[side],
                    });
                }
            }
            _ => items.push(Item::Rect {
                x: bx,
                y: by,
                w: bw,
                h: bh,
                color: colors[side],
                radius: 0.0,
            }),
        }
    }
}
