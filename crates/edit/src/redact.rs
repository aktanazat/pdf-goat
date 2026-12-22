//! Redaction rewrites character strings and image samples; a cover is not removal.
//! Provenance from pdf-interp keeps font decoding and glyph geometry in one owner.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pdf_core::{
    Dict, Document, Matrix, Name, ObjRef, Object, Operation, Page, Rect, Stream, parse_content,
    write_content,
};
use pdf_interp::{
    AnnotationEvent, Brush, ClipEvent, ClipOrigin, ContentSource, Device, FillEvent, FillRule,
    FormCall, FormEvent, Glyph, GlyphPos, GroupEvent, ImageEvent, ImageMaskEvent, ImageNeed,
    ImagePlacement, InterpError, Interpreter, LineCap, LineJoin, Paint, Path, PdfImage, Provenance,
    RunOptions, Shading, ShadingEvent, SoftMask, StrokeEvent, StrokeStyle, TextRun, TilingPaint,
    Type3GlyphEvent, UnreadEvent, Unreadable, unrotated_transform,
};

use crate::path_redact::Pen;
use crate::{EditError, font_redact, image_redact, path_redact};

/// What one redaction took out: glyphs, image draws deleted or blanked, path
/// segments and shading fills, annotations (with their popups and replies),
/// and widgets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Removed {
    pub glyphs: usize,
    pub images: usize,
    pub paths: usize,
    pub annotations: usize,
    pub widgets: usize,
}

impl Removed {
    pub(crate) fn add(&mut self, other: &Removed) {
        self.glyphs += other.glyphs;
        self.images += other.images;
        self.paths += other.paths;
        self.annotations += other.annotations;
        self.widgets += other.widgets;
    }
}

/// Why an annotation was deleted.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Reason {
    /// It shows inside a region.
    Region,
    /// It replies (`/IRT`) to a deleted annotation.
    Reply(ObjRef),
    /// It is the popup (`/Parent`) of a deleted annotation.
    Popup(ObjRef),
}

/// One annotation [`apply`] deleted.
#[derive(Clone, Debug)]
pub(crate) struct Deleted {
    /// `None` for a dictionary written directly in `/Annots`.
    pub object: Option<ObjRef>,
    pub subtype: String,
    /// Where it can show, in PDF user space.
    pub area: Option<Rect>,
    pub reason: Reason,
}

/// What [`apply`] removed from one page.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub total: Removed,
    /// One entry per rectangle, in the order given; an item touching two
    /// rectangles counts in both.
    pub regions: Vec<Removed>,
    pub annotations: Vec<Deleted>,
    /// The codes, CIDs and glyphs of removed glyphs, by font object.
    pub fonts: HashMap<ObjRef, font_redact::Glyphs>,
}

/// How [`apply`] treats what a rectangle touches besides page content.
pub(crate) struct Policy<'a> {
    /// The colour of the box painted over each rectangle.
    pub fill: [f64; 3],
    /// Widget annotations to delete; `None` keeps every widget.
    pub widgets: Option<&'a HashSet<ObjRef>>,
    /// Fail rather than keep content that lies partly inside a rectangle and
    /// cannot be cut at its edge: a tiling pattern that draws text or images,
    /// or a function-based or mesh shading. Else the box painted over a
    /// rectangle hides that, and what an image shows there.
    pub strict: bool,
}

#[derive(Clone)]
struct GlyphEdit {
    pos: GlyphPos,
    /// The rectangles the glyph touches, or that its Type 3 procedure paints in;
    /// removed when not empty.
    regions: Vec<usize>,
    /// How far the glyph moves the pen in text space: along the line, or down it
    /// for vertical writing.
    advance: f64,
    code: u32,
    cid: u32,
    /// The glyph of the font's program it draws: for a CID-keyed CFF program the glyph its
    /// charset gives the CID, not the CID.
    program: Option<u16>,
}

impl GlyphEdit {
    fn removed(&self) -> bool {
        !self.regions.is_empty()
    }
}

struct Show {
    glyphs: Vec<GlyphEdit>,
    clips: bool,
    /// Whether the text fills or strokes: invisible (`3 Tr`) and clip-only (`7 Tr`) text
    /// paints nothing, so neither a soft mask nor a pattern is painted through.
    paints: bool,
    /// The text-space length of a `TJ` number of 1000: the `Tf` size, times
    /// `Tz` / 100 for horizontal writing.
    unit: f64,
    vertical: bool,
    font: Option<ObjRef>,
}

/// What one redaction covers, in the `search` frame of the page or in its user space.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Region {
    /// The box painted: no picture or path stays in it.
    pub shown: Rect,
    /// The box of the text selected, which `shown` holds. Text and annotations are judged by
    /// it, so that what stands beside a word whose box grew to its ink stays.
    pub text: Rect,
    /// The text is a scan's, and it is not sure which printed word it stands for.
    pub lost: bool,
}

impl From<Rect> for Region {
    fn from(rect: Rect) -> Region {
        Region {
            shown: rect,
            text: rect,
            lost: false,
        }
    }
}

/// The boxes painted and the boxes of the text, each through `matrix`.
fn boxes(regions: &[Region], matrix: &Matrix) -> (Vec<Rect>, Vec<Rect>) {
    regions
        .iter()
        .map(|region| {
            (
                region.shown.transform(matrix),
                region.text.transform(matrix),
            )
        })
        .unzip()
}

/// Whether two rectangles meet, edges included.
fn meets(area: Rect, rect: Rect) -> bool {
    let overlap = area.intersect(&rect);
    overlap.x0 <= overlap.x1 && overlap.y0 <= overlap.y1
}

fn regions_meeting(area: Rect, rects: &[Rect]) -> Vec<usize> {
    (0..rects.len())
        .filter(|&index| meets(area, rects[index]))
        .collect()
}

/// The box a glyph is tested with: its advance by the font's ascender and
/// descender, inset by a tenth on every side so a neighbour that only touches
/// a region keeps its glyphs.
pub(crate) fn glyph_area(run: &TextRun<'_>, glyph: &Glyph) -> Rect {
    let bbox = if run.wmode == 0 {
        Rect::new(
            0.0,
            run.font.descender(),
            glyph.advance,
            run.font.ascender(),
        )
    } else {
        let font = run.font.bbox();
        Rect::new(font.x0, 0.0, font.x1, glyph.advance)
    };
    let mut bbox = bbox.transform(&glyph.trm);
    let dx = bbox.width() / 10.0;
    let dy = bbox.height() / 10.0;
    bbox.x0 += dx;
    bbox.x1 -= dx;
    bbox.y0 += dy;
    bbox.y1 -= dy;
    bbox
}

/// A shading that can carry a picture: anything but an axial or radial
/// gradient, whose colours along one line say nothing hidden.
fn image_like(shading: &Shading) -> bool {
    !matches!(shading.shading_type(), 2 | 3)
}

/// A painted area that meets a rectangle without being covered by it, filled
/// with something the rewrite cannot cut at the rectangle's edge.
fn uncut(
    area: Rect,
    paint: &Paint<'_>,
    rects: &[Rect],
) -> Result<Option<&'static str>, InterpError> {
    if !rects.iter().any(|rect| meets(area, *rect)) || covered(area, rects).is_some() {
        return Ok(None);
    }
    Ok(match paint {
        Paint::Tiling(tile) if draws_content(tile)? => {
            Some("a tiling pattern that draws text or images")
        }
        Paint::Shading(shading) if image_like(&shading.shading) => {
            Some("a function-based or mesh shading")
        }
        _ => None,
    })
}

/// A stroke's area: the path bounds grown by half the line width, by the miter
/// limit at most, through the CTM's largest scale.
fn stroke_area(path: &Path, event: &StrokeEvent<'_>) -> Option<Rect> {
    let mut area = path.bounds(&event.ctm)?;
    let ctm = event.ctm;
    let grow = event.style.width.max(1.0) / 2.0
        * event.style.miter_limit.max(1.0)
        * ctm
            .a
            .abs()
            .max(ctm.b.abs())
            .max(ctm.c.abs())
            .max(ctm.d.abs());
    area.x0 -= grow;
    area.y0 -= grow;
    area.x1 += grow;
    area.y1 += grow;
    Some(area)
}

fn pen(style: &StrokeStyle) -> Pen {
    Pen {
        width: style.width,
        cap: style.cap,
        join: style.join,
        miter_limit: style.miter_limit,
        dash: style.dash.clone(),
        dash_phase: style.dash_phase,
    }
}

/// The area a `sh` paints: the shading's own bound, if it has one, within the
/// current clip.
fn shading_area(event: &ShadingEvent<'_>, clip: Rect) -> Rect {
    match event.shading.bound() {
        Some(bound) => bound.transform(&event.matrix).intersect(&clip),
        None => clip,
    }
}

/// Whether replayed content draws text or images.
#[derive(Default)]
struct Probe {
    found: bool,
    error: Option<InterpError>,
}

impl Probe {
    fn brush(&mut self, brush: Option<&Brush<'_>>) {
        let Some(brush) = brush else {
            return;
        };
        self.mask(brush.soft_mask);
        match brush.paint {
            Paint::Tiling(tile) if !self.found => {
                if let Err(error) = tile.run_cell(self) {
                    self.error.get_or_insert(error);
                }
            }
            Paint::Shading(shading) => self.found |= image_like(&shading.shading),
            _ => {}
        }
    }

    fn mask(&mut self, mask: Option<&SoftMask<'_>>) {
        if let Some(mask) = mask
            && !self.found
            && let Err(error) = mask.run(self)
        {
            self.error.get_or_insert(error);
        }
    }
}

impl Device for Probe {
    fn fill_path(&mut self, _path: &Path, event: &FillEvent<'_>) {
        self.brush(Some(&event.brush));
    }

    fn stroke_path(&mut self, _path: &Path, event: &StrokeEvent<'_>) {
        self.brush(Some(&event.brush));
    }

    fn text(&mut self, run: &TextRun<'_>) {
        self.found |= !run.glyphs.is_empty();
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.found |= image_like(event.shading);
        self.mask(event.soft_mask);
    }

    fn wants_image(&mut self, _placement: &ImagePlacement<'_>) -> ImageNeed {
        self.found = true;
        ImageNeed::Nothing
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    /// What content that cannot be read would draw is not known, so it may be text or images.
    fn unread(&mut self, _event: &UnreadEvent<'_>) {
        self.found = true;
    }
}

/// Whether content `event` reports it could not read may draw in `rect`: an image fills only the
/// unit square its CTM places and a shading painted with `sh` only the clip, `clip`; where
/// anything else would draw is not known.
fn may_reach(event: &UnreadEvent<'_>, clip: Rect, rect: Rect) -> bool {
    match event.what {
        Unreadable::Image => image_redact::intersects(event.ctm, rect),
        Unreadable::Shading => meets(clip, rect),
        Unreadable::Pattern
        | Unreadable::Font
        | Unreadable::GlyphProcedure
        | Unreadable::SoftMask => true,
    }
}

/// All of an image drawn through `ctm` when one of `rects` meets it, else nothing.
fn image_need(ctm: Matrix, rects: &[Rect]) -> ImageNeed {
    if rects
        .iter()
        .any(|&rect| image_redact::intersects(ctm, rect))
    {
        ImageNeed::Whole
    } else {
        ImageNeed::Nothing
    }
}

/// Why a redaction stops at content `event` reports it could not read: what that content
/// draws, where, cannot be checked.
pub(crate) fn unreadable(event: &UnreadEvent<'_>) -> EditError {
    EditError::Message(format!(
        "cannot redact: {event}, so what it draws cannot be checked; nothing was written"
    ))
}

fn draws_content(tile: &TilingPaint<'_>) -> Result<bool, InterpError> {
    let mut probe = Probe::default();
    tile.run_cell(&mut probe)?;
    match probe.error {
        Some(error) => Err(error),
        None => Ok(probe.found),
    }
}

/// The clip bounds in force while a page or a replayed group runs.
struct Clips {
    page: Rect,
    stack: Vec<Rect>,
}

impl Clips {
    fn new(page: Rect) -> Self {
        Self {
            page,
            stack: Vec::new(),
        }
    }

    fn current(&self) -> Rect {
        self.stack.last().copied().unwrap_or(self.page)
    }

    fn push(&mut self, path: &Path, event: &ClipEvent<'_>) {
        let current = self.current();
        let area = path
            .bounds(&event.ctm)
            .map_or(current, |bounds| bounds.intersect(&current));
        self.stack.push(area);
    }

    fn pop(&mut self) {
        self.stack.pop();
    }

    /// A soft mask's group runs with its own clips, from the page's.
    fn fresh(&self) -> Self {
        Self::new(self.page)
    }
}

struct Collector<'a> {
    /// [`Region::shown`].
    rects: &'a [Rect],
    /// [`Region::text`].
    texts: &'a [Rect],
    strict: bool,
    shows: HashMap<Provenance, Show>,
    images: HashMap<Provenance, (Option<Stream>, Vec<usize>)>,
    /// `sh` operations the rectangles cover together, with the rectangles that
    /// meet them.
    shadings: HashMap<Provenance, Vec<usize>>,
    /// `gs` operations whose soft mask something painted through.
    masks: HashSet<Provenance>,
    replayed: HashSet<u64>,
    replaying: bool,
    clips: Clips,
    /// The glyphs whose Type 3 procedures are running, outermost first. What a
    /// procedure paints inside a rectangle removes the outermost glyph: the one
    /// in content the rewrite cuts.
    type3: Vec<(Provenance, GlyphPos)>,
    error: Option<EditError>,
    /// Bytes the shows and images held take: a page whose forms draw each other twice over
    /// holds twice as many at every level, so they must fit the memory available as they come.
    held: u64,
}

impl Device for Collector<'_> {
    fn fill_path(&mut self, path: &Path, event: &FillEvent<'_>) {
        if !self.type3.is_empty() {
            self.mask(event.brush.soft_mask);
            self.glyph_paints(|rect| {
                path_redact::fill_meets(path, &event.ctm, event.rule, rect, 0.0)
            });
            return;
        }
        self.paint(path.bounds(&event.ctm), &event.brush);
    }

    fn stroke_path(&mut self, path: &Path, event: &StrokeEvent<'_>) {
        if !self.type3.is_empty() {
            self.mask(event.brush.soft_mask);
            let pen = pen(event.style);
            self.glyph_paints(|rect| path_redact::stroke_meets(path, &event.ctm, &pen, rect, 0.0));
            return;
        }
        self.paint(stroke_area(path, event), &event.brush);
    }

    fn clip_path(&mut self, path: &Path, event: &ClipEvent<'_>) {
        self.clips.push(path, event);
    }

    fn pop_clip(&mut self) {
        self.clips.pop();
    }

    fn text(&mut self, run: &TextRun<'_>) {
        for brush in [run.fill, run.stroke].into_iter().flatten() {
            self.mask(brush.soft_mask);
        }
        if !self.type3.is_empty() {
            self.glyph_paints(|rect| {
                run.glyphs
                    .iter()
                    .any(|glyph| meets(glyph_area(run, glyph), rect))
            });
            return;
        }
        let vertical = run.wmode == 1;
        let glyphs = run
            .glyphs
            .iter()
            .map(|glyph| {
                let spacing = run.char_spacing
                    + if glyph.word_space {
                        run.word_spacing
                    } else {
                        0.0
                    };
                let along = thousandths(glyph.width) / 1000.0 * run.size + spacing;
                GlyphEdit {
                    pos: glyph.pos,
                    regions: regions_meeting(glyph_area(run, glyph), self.texts),
                    advance: if vertical {
                        along
                    } else {
                        along * run.horizontal_scale
                    },
                    code: glyph.code,
                    cid: glyph.cid,
                    program: run.font.program_glyph(glyph.gid),
                }
            })
            .collect::<Vec<_>>();
        if !self.hold(
            (size_of::<Provenance>()
                + size_of::<Show>()
                + glyphs.len() * size_of::<GlyphEdit>()
                + run.source.forms.len() * size_of::<FormCall>()) as u64,
        ) {
            return;
        }
        self.shows.insert(
            run.source.clone(),
            Show {
                glyphs,
                clips: run.clip,
                paints: run.fill.is_some() || run.stroke.is_some(),
                unit: if vertical {
                    run.size
                } else {
                    run.size * run.horizontal_scale
                },
                vertical,
                font: run.font.object(),
            },
        );
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
        let area = shading_area(event, self.clips.current());
        if !self.type3.is_empty() {
            self.glyph_paints(|rect| meets(area, rect));
            return;
        }
        if !self.rects.iter().any(|rect| meets(area, *rect)) {
            return;
        }
        if let Some(regions) = covered(area, self.rects) {
            self.shadings.insert(event.source.clone(), regions);
        } else if self.strict && image_like(event.shading) {
            self.fail("a function-based or mesh shading");
        }
    }

    /// Only an image a rectangle meets is decoded.
    fn wants_image(&mut self, placement: &ImagePlacement<'_>) -> ImageNeed {
        self.mask(placement.soft_mask);
        if !self.type3.is_empty() {
            self.glyph_paints(|rect| image_redact::intersects(placement.ctm, rect));
            return ImageNeed::Nothing;
        }
        if !self.strict {
            return ImageNeed::Nothing;
        }
        image_need(placement.ctm, self.rects)
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.image(event.image, event.ctm, event.source);
    }

    fn fill_image_mask(&mut self, event: &ImageMaskEvent<'_>) {
        self.image(event.image, event.ctm, event.source);
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn begin_form(&mut self, event: &FormEvent<'_>) {
        if std::mem::take(&mut self.replaying) {
            self.masks.insert(event.source.clone());
        }
    }

    fn wants_type3_procs(&self) -> bool {
        true
    }

    fn begin_type3_glyph(&mut self, event: &Type3GlyphEvent<'_>) {
        self.type3.push((event.source.clone(), event.glyph.pos));
    }

    fn end_type3_glyph(&mut self) {
        self.type3.pop();
    }

    fn unread(&mut self, event: &UnreadEvent<'_>) {
        if self
            .rects
            .iter()
            .any(|&rect| may_reach(event, self.clips.current(), rect))
        {
            self.error.get_or_insert_with(|| unreadable(event));
        }
    }
}

impl Collector<'_> {
    /// Removes the glyph whose Type 3 procedure is running when what the
    /// procedure paints meets a rectangle.
    fn glyph_paints(&mut self, meets: impl Fn(Rect) -> bool) {
        let regions: Vec<usize> = (0..self.texts.len())
            .filter(|&index| meets(self.texts[index]))
            .collect();
        let Some((show, pos)) = self.type3.first() else {
            return;
        };
        let Some(glyph) = self
            .shows
            .get_mut(show)
            .and_then(|show| show.glyphs.iter_mut().find(|glyph| glyph.pos == *pos))
        else {
            return;
        };
        for region in regions {
            if !glyph.regions.contains(&region) {
                glyph.regions.push(region);
            }
        }
    }

    fn image(&mut self, image: &PdfImage, ctm: Matrix, source: &Provenance) {
        if self.error.is_some() {
            return;
        }
        let regions = (0..self.rects.len())
            .filter(|&index| image_redact::intersects(ctm, self.rects[index]))
            .collect::<Vec<_>>();
        if regions.is_empty() {
            return;
        }
        match image_redact::redact(image, ctm, self.rects) {
            Ok(replacement) => {
                let bytes = replacement.as_ref().map_or(0, |stream| stream.raw().len());
                if self.hold((size_of::<Provenance>() + bytes) as u64) {
                    self.images.insert(source.clone(), (replacement, regions));
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn paint(&mut self, area: Option<Rect>, brush: &Brush<'_>) {
        self.mask(brush.soft_mask);
        if !self.strict || self.error.is_some() {
            return;
        }
        let Some(area) = area else {
            return;
        };
        match uncut(area, &brush.paint, self.rects) {
            Ok(Some(what)) => self.fail(what),
            Ok(None) => {}
            Err(error) => self.error = Some(error.into()),
        }
    }

    /// Replays a soft mask's group once, so its glyphs and images are judged
    /// like the page's and the `gs` that set it is known to be painted with.
    fn mask(&mut self, mask: Option<&SoftMask<'_>>) {
        let Some(mask) = mask else {
            return;
        };
        if !self.replayed.insert(mask.key) {
            return;
        }
        let fresh = self.clips.fresh();
        let clips = std::mem::replace(&mut self.clips, fresh);
        self.replaying = true;
        let result = mask.run(self);
        self.replaying = false;
        self.clips = clips;
        if let Err(error) = result {
            self.error.get_or_insert(error.into());
        }
    }

    /// Counts `bytes` more held, failing the collection when they pass the memory available.
    fn hold(&mut self, bytes: u64) -> bool {
        let before = self.held;
        self.held = self.held.saturating_add(bytes);
        if self.held.checked_ilog2() > before.checked_ilog2()
            && let Err(shortfall) = pdf_host::memory::check(self.held)
        {
            self.error.get_or_insert_with(|| {
                EditError::Message(format!(
                    "cannot redact: what the page shows {shortfall}; nothing was written"
                ))
            });
            return false;
        }
        true
    }

    fn fail(&mut self, what: &str) {
        self.error.get_or_insert(EditError::Message(format!(
            "cannot cut {what} at a region's edge; nothing was written. Extend the region over all of it"
        )));
    }
}

/// What page `index` draws inside its regions (in the `search` frame), for [`apply`] to take
/// out.
pub(crate) struct Found {
    page: Page,
    /// [`Region::shown`] and [`Region::text`], in the page's user space.
    rects: Vec<Rect>,
    texts: Vec<Rect>,
    shows: HashMap<Provenance, Show>,
    images: HashMap<Provenance, (Option<Stream>, Vec<usize>)>,
    shadings: HashMap<Provenance, Vec<usize>>,
    masks: HashSet<Provenance>,
}

/// Reads what page `index` draws inside `regions`; `strict` is [`Policy::strict`].
pub(crate) fn find(
    doc: &Document,
    interpreter: &Interpreter,
    index: usize,
    regions: &[Region],
    strict: bool,
) -> Result<Found, EditError> {
    let page = doc.page(index)?;
    let inverse = unrotated_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    let (rects, texts) = boxes(regions, &inverse);
    let mut collector = Collector {
        rects: &rects,
        texts: &texts,
        strict,
        shows: HashMap::new(),
        images: HashMap::new(),
        shadings: HashMap::new(),
        masks: HashSet::new(),
        replayed: HashSet::new(),
        replaying: false,
        clips: Clips::new(page.crop_box()),
        type3: Vec::new(),
        error: None,
        held: 0,
    };
    let transform = pdf_interp::page_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    interpreter.run_page_contents(
        doc,
        &page,
        &mut collector,
        &RunOptions {
            transform,
            annotations: false,
            include_hidden_content: true,
            ..RunOptions::default()
        },
    )?;
    if let Some(error) = collector.error {
        return Err(error);
    }
    let Collector {
        shows,
        images,
        shadings,
        masks,
        ..
    } = collector;
    Ok(Found {
        page,
        rects,
        texts,
        shows,
        images,
        shadings,
        masks,
    })
}

/// Rewrites a page without what [`find`] found on it. It only adds objects a reader of other
/// pages could have seen and changes none, so what was found on the others stays true.
pub(crate) fn apply(
    doc: &mut Document,
    found: Found,
    policy: &Policy<'_>,
) -> Result<Report, EditError> {
    let Found {
        page,
        rects,
        texts,
        shows,
        images,
        shadings,
        masks,
    } = found;
    let contents = doc.resolve_key(&page.dict, b"Contents")?;
    let streams = match contents {
        Object::Array(parts) => parts
            .into_iter()
            .map(|part| doc.resolve(&part))
            .collect::<Result<Vec<_>, _>>()?,
        Object::Null => Vec::new(),
        value => vec![value],
    };
    let mut filter = Filter::new(&page.resources, State::initial());
    let mut context = Context {
        doc,
        rects: &rects,
        strict: policy.strict,
        shows: &shows,
        images,
        shadings: &shadings,
        masks: &masks,
        report: Report {
            regions: vec![Removed::default(); rects.len()],
            ..Report::default()
        },
        page_struct_parent: page.dict.get_i64(b"StructParents"),
        parents: None,
        edited_structure: HashSet::new(),
        written: 0,
    };
    for (part, value) in streams.into_iter().enumerate() {
        let stream = value
            .as_stream()
            .ok_or_else(|| EditError::Message("page contents is not a stream".into()))?;
        let decoded = context.doc.decode_stream(stream)?;
        filter.process(
            &mut context,
            parse_content(&decoded.data)?,
            ContentSource::Page { part },
            &[],
        )?;
    }
    filter.finish(&mut context)?;
    let resource = filter.resources;
    let content = context
        .doc
        .add(Stream::new(Dict::new(), write_content(&filter.out)));
    let mut overlay = Vec::with_capacity(rects.len() * 6);
    for rect in &rects {
        overlay.push(op("q", vec![]));
        overlay.push(op(
            "re",
            numbers(&[rect.x0, rect.y0, rect.width(), rect.height()]),
        ));
        overlay.push(op("RG", numbers(&policy.fill)));
        overlay.push(op("rg", numbers(&policy.fill)));
        overlay.push(op("B", vec![]));
        overlay.push(op("Q", vec![]));
    }
    let boxes = context
        .doc
        .add(Stream::new(Dict::new(), write_content(&overlay)));
    let mut dict = page.dict.clone();
    dict.insert("Resources", resource);
    dict.insert(
        "Contents",
        vec![Object::Reference(content), Object::Reference(boxes)],
    );
    // A thumbnail is a picture of the page before the rewrite.
    dict.remove(b"Thumb");
    context.remove_annotations(&page, &mut dict, policy.widgets, &texts)?;
    context.doc.set(page.id, dict);
    let mut report = context.report;
    for show in shows.values() {
        let Some(font) = show.font else {
            continue;
        };
        for glyph in show.glyphs.iter().filter(|glyph| glyph.removed()) {
            let glyphs = report.fonts.entry(font).or_default();
            glyphs.codes.insert(glyph.code);
            glyphs.cids.insert(glyph.cid);
            glyphs.gids.extend(glyph.program.map(u32::from));
        }
    }
    Ok(report)
}

/// The widgets on page `index` that show inside one of `rects` (in the
/// `search` frame), as [`apply`] selects annotations.
pub(crate) fn touched_widgets(
    doc: &Document,
    index: usize,
    rects: &[Rect],
) -> Result<Vec<ObjRef>, EditError> {
    let page = doc.page(index)?;
    let inverse = unrotated_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    let rects = rects
        .iter()
        .map(|r| r.transform(&inverse))
        .collect::<Vec<_>>();
    let annots = doc.resolve_key(&page.dict, b"Annots")?;
    let mut widgets = Vec::new();
    for annot in annots.as_array().unwrap_or(&[]) {
        let Some(id) = annot.as_reference() else {
            continue;
        };
        let Some(dict) = doc.resolve_dict(annot)? else {
            continue;
        };
        if dict.get_name(b"Subtype") == Some(b"Widget")
            && pdf_interp::annotation_area(doc, &page, &dict)?
                .is_some_and(|area| rects.iter().any(|rect| meets(area, *rect)))
        {
            widgets.push(id);
        }
    }
    Ok(widgets)
}

struct Context<'a> {
    doc: &'a mut Document,
    rects: &'a [Rect],
    /// [`Policy::strict`].
    strict: bool,
    shows: &'a HashMap<Provenance, Show>,
    images: HashMap<Provenance, (Option<Stream>, Vec<usize>)>,
    shadings: &'a HashMap<Provenance, Vec<usize>>,
    masks: &'a HashSet<Provenance>,
    report: Report,
    page_struct_parent: Option<i64>,
    parents: Option<HashMap<i64, Object>>,
    edited_structure: HashSet<ObjRef>,
    /// Bytes of the forms rewritten so far: a form drawn through each of its callers is
    /// rewritten once per call, so forms that draw each other twice over double at every level
    /// and must fit the memory available as they come.
    written: u64,
}

/// Structure and marked-content keys that carry a reading of the content.
const TEXT_KEYS: [&[u8]; 3] = [b"ActualText", b"Alt", b"E"];

impl Context<'_> {
    /// Whether an image drawn by `ctm` shows inside a rectangle that may keep nothing.
    fn must_cut_image(&self, ctm: Matrix) -> bool {
        self.strict
            && self
                .rects
                .iter()
                .any(|rect| image_redact::intersects(ctm, *rect))
    }

    fn count_glyphs(&mut self, show: &Show) {
        for glyph in show.glyphs.iter().filter(|glyph| glyph.removed()) {
            self.report.total.glyphs += 1;
            for &region in &glyph.regions {
                self.report.regions[region].glyphs += 1;
            }
        }
    }

    fn count_image(&mut self, regions: &[usize]) {
        self.report.total.images += 1;
        for &region in regions {
            self.report.regions[region].images += 1;
        }
    }

    /// One cut path or removed shading, in the total once and in each region
    /// it met.
    fn count_paths(&mut self, regions: &[usize]) {
        self.report.total.paths += 1;
        for &region in regions {
            self.report.regions[region].paths += 1;
        }
    }

    /// The `/StructTreeRoot /ParentTree` value for `key`.
    fn parent_entry(&mut self, key: i64) -> Result<Option<Object>, EditError> {
        if self.parents.is_none() {
            let catalog = self.doc.catalog()?;
            let root = self.doc.resolve_key(&catalog, b"StructTreeRoot")?;
            let tree = match root.as_dict().and_then(|root| root.get(b"ParentTree")) {
                Some(tree) => self.doc.number_tree(tree)?.into_iter().collect(),
                None => HashMap::new(),
            };
            self.parents = Some(tree);
        }
        Ok(self
            .parents
            .as_ref()
            .and_then(|tree| tree.get(&key))
            .cloned())
    }

    fn clear_element(&mut self, id: ObjRef) -> Result<(), EditError> {
        if self.edited_structure.insert(id) {
            let object = self.doc.get(id)?;
            if let Some(dict) = object.as_dict() {
                let mut dict = dict.clone();
                for key in TEXT_KEYS.into_iter().chain([b"T".as_slice()]) {
                    dict.remove(key);
                }
                self.doc.set(id, dict);
            }
        }
        Ok(())
    }

    /// Clears the structure element marked content with `properties` belongs to.
    fn clear_marked(&mut self, source: ContentSource, properties: &Dict) -> Result<(), EditError> {
        let Some(mcid) = properties
            .get_i64(b"MCID")
            .and_then(|n| usize::try_from(n).ok())
        else {
            return Ok(());
        };
        let parent = match source {
            ContentSource::Form(id) => self
                .doc
                .get(id)?
                .as_stream()
                .and_then(|s| s.dict.get_i64(b"StructParents")),
            _ => self.page_struct_parent,
        };
        let Some(parent) = parent else {
            return Ok(());
        };
        let Some(value) = self.parent_entry(parent)? else {
            return Ok(());
        };
        let array = self.doc.resolve(&value)?;
        let Some(element) = array.as_array().and_then(|array| array.get(mcid)) else {
            return Ok(());
        };
        let Some(id) = element.as_reference() else {
            return Err(EditError::Message(
                "cannot safely redact a direct structure element".into(),
            ));
        };
        self.clear_element(id)
    }

    /// Clears the structure element an XObject or annotation with
    /// `/StructParent key` belongs to as a whole.
    fn clear_object(&mut self, dict: &Dict) -> Result<(), EditError> {
        let Some(key) = dict.get_i64(b"StructParent") else {
            return Ok(());
        };
        match self.parent_entry(key)? {
            Some(Object::Reference(id)) => self.clear_element(id),
            Some(Object::Null) | None => Ok(()),
            Some(_) => Err(EditError::Message(
                "cannot safely redact a direct structure element".into(),
            )),
        }
    }

    /// Deletes the annotations that show inside a rectangle, with the popups
    /// and replies that can repeat their contents elsewhere. Widgets go only
    /// when `widgets` names them, or a direct widget dictionary touches.
    fn remove_annotations(
        &mut self,
        page: &Page,
        dict: &mut Dict,
        widgets: Option<&HashSet<ObjRef>>,
        texts: &[Rect],
    ) -> Result<(), EditError> {
        let value = self.doc.resolve_key(dict, b"Annots")?;
        let Some(annots) = value.as_array() else {
            return Ok(());
        };
        let mut entries = Vec::with_capacity(annots.len());
        let mut areas = Vec::with_capacity(annots.len());
        for annot in annots {
            let entry = self.doc.resolve_dict(annot)?.unwrap_or_default();
            areas.push(pdf_interp::annotation_area(self.doc, page, &entry)?);
            entries.push(entry);
        }
        let mut deleted: Vec<(usize, Reason)> = Vec::new();
        let mut remove = HashSet::new();
        // A popup's owner: the deleted annotation whose /Popup names it.
        let mut owners = HashMap::new();
        for (index, (annot, entry)) in annots.iter().zip(&entries).enumerate() {
            let widget = entry.get_name(b"Subtype") == Some(b"Widget");
            let regions = areas[index].map_or_else(Vec::new, |area| regions_meeting(area, texts));
            let selected = match (widget, widgets, annot.as_reference()) {
                (false, _, _) => !regions.is_empty(),
                (true, None, _) => false,
                (true, Some(set), Some(id)) => set.contains(&id),
                (true, Some(_), None) => !regions.is_empty(),
            };
            if !selected {
                continue;
            }
            for &region in &regions {
                if widget {
                    self.report.regions[region].widgets += 1;
                } else {
                    self.report.regions[region].annotations += 1;
                }
            }
            deleted.push((index, Reason::Region));
            if let Some(reference) = annot.as_reference() {
                remove.insert(reference);
                if let Some(popup) = entry.get_ref(b"Popup") {
                    owners.insert(popup, reference);
                }
            }
            if let Some(popup) = entry.get_ref(b"Popup") {
                remove.insert(popup);
            }
        }
        // Replies and popups can carry the removed note's contents outside its visible rectangle.
        loop {
            let previous = remove.len();
            for (index, (annot, entry)) in annots.iter().zip(&entries).enumerate() {
                if deleted.iter().any(|(done, _)| *done == index)
                    || (widgets.is_none() && entry.get_name(b"Subtype") == Some(b"Widget"))
                {
                    continue;
                }
                let own = annot.as_reference();
                let reason = if let Some(id) =
                    entry.get_ref(b"IRT").filter(|id| remove.contains(id))
                {
                    Reason::Reply(id)
                } else if let Some(id) = entry.get_ref(b"Parent").filter(|id| remove.contains(id)) {
                    Reason::Popup(id)
                } else if let Some(owner) = own.and_then(|id| owners.get(&id)) {
                    Reason::Popup(*owner)
                } else {
                    continue;
                };
                deleted.push((index, reason));
                if let Some(reference) = own {
                    remove.insert(reference);
                    if let Some(popup) = entry.get_ref(b"Popup") {
                        owners.insert(popup, reference);
                    }
                }
                if let Some(popup) = entry.get_ref(b"Popup") {
                    remove.insert(popup);
                }
            }
            if remove.len() == previous {
                break;
            }
        }
        for &(index, reason) in &deleted {
            let entry = &entries[index];
            if entry.get_name(b"Subtype") == Some(b"Widget") {
                self.report.total.widgets += 1;
            } else {
                self.report.total.annotations += 1;
            }
            self.clear_object(entry)?;
            self.report.annotations.push(Deleted {
                object: annots[index].as_reference(),
                subtype: String::from_utf8_lossy(entry.get_name(b"Subtype").unwrap_or(b"Unknown"))
                    .into_owned(),
                area: areas[index],
                reason,
            });
        }
        let positions: HashSet<usize> = deleted.iter().map(|(index, _)| *index).collect();
        dict.insert(
            "Annots",
            annots
                .iter()
                .enumerate()
                .filter(|(index, annot)| {
                    !positions.contains(index)
                        && !annot.as_reference().is_some_and(|id| remove.contains(&id))
                })
                .map(|(_, annot)| annot.clone())
                .collect::<Vec<_>>(),
        );
        // Structure-tree object references must not keep detached annotation bodies recoverable.
        for id in remove {
            self.doc.set(id, Object::Null);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct State {
    ctm: Matrix,
    pen: Pen,
    /// `TL`, the move `T*`, `'` and `"` make.
    leading: f64,
    /// The `Tf` size and `Tz` / 100: the units a `TJ` number counts in.
    font_size: f64,
    scale: f64,
    /// The `scn` record whose pattern fills, if any.
    fill: Option<usize>,
    /// The `SCN` record whose pattern strokes, if any.
    stroke: Option<usize>,
    /// A `gs` set a soft mask nothing was seen painting through, written as
    /// `/None`: right only while nothing paints.
    unread_mask: bool,
}

impl State {
    fn initial() -> State {
        State {
            ctm: Matrix::IDENTITY,
            pen: Pen {
                width: 1.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                miter_limit: 10.0,
                dash: Vec::new(),
                dash_phase: 0.0,
            },
            leading: 0.0,
            font_size: 0.0,
            scale: 1.0,
            fill: None,
            stroke: None,
            unread_mask: false,
        }
    }
}

/// One `scn`/`SCN` that selects a pattern. Unless a kept paint uses it, the
/// operation and the pattern are dropped.
struct PatternUse {
    /// The operation's index in the output; `usize::MAX` once a gap dropped it.
    op: usize,
    name: Name,
    value: Option<Object>,
    used: bool,
}

/// A text position move inside a gap: by an offset in the line matrix, or to
/// a whole new matrix.
#[derive(Clone, Copy)]
enum Move {
    By(f64, f64),
    To(Matrix),
}

/// A state operation met inside a gap, with the `scn`/`SCN` record it selects
/// a pattern with.
struct Held {
    operation: Operation,
    pattern: Option<usize>,
}

/// The space removed glyphs leave in a text object, carried until the next
/// kept glyph so that no number in the output describes one removed glyph,
/// whatever font, size or scale each was shown in: the positioning inside it
/// becomes one move, the pen's travel after that move one `TJ` displacement
/// in the units of what follows, and the state operations inside it the last
/// of each kind.
#[derive(Default)]
struct Gap {
    open: bool,
    moved: Option<Move>,
    /// The pen's travel since the move, in text space.
    shift: (f64, f64),
    /// Whether the last removed glyph was written vertically.
    vertical: bool,
    held: Vec<Held>,
}

/// The numbers that end the last `TJ` written, and the units they count in: a
/// removed glyph right after them takes them into its gap.
struct Trailing {
    op: usize,
    unit: f64,
    vertical: bool,
}

/// An open marked-content sequence.
struct Tag {
    /// Its `BMC` or `BDC` in the output.
    op: usize,
    source: ContentSource,
    /// Something inside it was removed.
    removed: bool,
    /// The named property list it refers to, kept in `/Properties` once the
    /// sequence ends: unchanged, or without the text of what was removed.
    name: Option<Name>,
}

struct Filter<'a> {
    old_resources: &'a Dict,
    resources: Dict,
    state: State,
    stack: Vec<State>,
    path: Vec<Operation>,
    /// The `W` or `W*` that came with the path.
    clip: Option<FillRule>,
    out: Vec<Operation>,
    text_removed: bool,
    text_kept: bool,
    text_clip: bool,
    tags: Vec<Tag>,
    patterns: Vec<PatternUse>,
    gap: Gap,
    trailing: Option<Trailing>,
    removed: bool,
}

/// State operations: inside a gap they are held, and the last of each kind is
/// written when it closes.
fn holds(operator: &[u8]) -> bool {
    matches!(
        operator,
        b"Tc"
            | b"Tw"
            | b"Tz"
            | b"TL"
            | b"Tf"
            | b"Tr"
            | b"Ts"
            | b"g"
            | b"G"
            | b"rg"
            | b"RG"
            | b"k"
            | b"K"
            | b"cs"
            | b"CS"
            | b"sc"
            | b"SC"
            | b"scn"
            | b"SCN"
            | b"ri"
            | b"i"
            | b"d"
            | b"w"
            | b"J"
            | b"j"
            | b"M"
            | b"gs"
    )
}

fn marks(operator: &[u8]) -> bool {
    matches!(operator, b"BMC" | b"BDC" | b"EMC" | b"MP" | b"DP")
}

fn shows(operator: &[u8]) -> bool {
    matches!(operator, b"Tj" | b"TJ" | b"'" | b"\"")
}

/// Operations inside a text object that leave a gap open: state, marked
/// content, positioning, showing, and the ends of the text object.
fn keeps_gap(operator: &[u8]) -> bool {
    holds(operator)
        || marks(operator)
        || shows(operator)
        || matches!(operator, b"Td" | b"TD" | b"Tm" | b"T*" | b"BT" | b"ET")
}

/// The `TJ` number that moves the pen by `shift` (text space), in text whose
/// numbers count `unit` per thousand.
fn displacement(shift: (f64, f64), unit: f64, vertical: bool) -> Result<f64, EditError> {
    let (along, across) = if vertical { (shift.1, shift.0) } else { shift };
    if settle(across, 1e6) != 0.0 {
        return Err(EditError::Message(
            "cannot rewrite text whose writing direction changes inside a removed span".into(),
        ));
    }
    // Text shown at size 0 takes no space, and no number can move its pen.
    if unit == 0.0 {
        return Ok(0.0);
    }
    Ok(settle(-along * 1000.0 / unit, 1e3))
}

fn line_cap(value: &Object) -> LineCap {
    match integer(value).clamp(0, 2) {
        1 => LineCap::Round,
        2 => LineCap::Square,
        _ => LineCap::Butt,
    }
}

fn line_join(value: &Object) -> LineJoin {
    match integer(value).clamp(0, 2) {
        1 => LineJoin::Round,
        2 => LineJoin::Bevel,
        _ => LineJoin::Miter,
    }
}

/// An integer operand as the interpreter reads it: reals round half up.
fn integer(value: &Object) -> i64 {
    match value {
        Object::Integer(value) => *value,
        Object::Real(value) => (value + 0.5).floor() as i64,
        _ => 0,
    }
}

fn dash_array(value: Option<&Object>) -> Vec<f64> {
    value
        .and_then(Object::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_f64().unwrap_or(0.0).max(0.0))
                .collect()
        })
        .unwrap_or_default()
}

impl<'a> Filter<'a> {
    fn new(resources: &'a Dict, state: State) -> Self {
        let mut kept = resources.clone();
        for kind in [
            b"XObject".as_slice(),
            b"Properties",
            b"ExtGState",
            b"Pattern",
            b"Shading",
        ] {
            kept.remove(kind);
        }
        Self {
            old_resources: resources,
            resources: kept,
            state,
            stack: Vec::new(),
            path: Vec::new(),
            clip: None,
            out: vec![op("q", vec![])],
            text_removed: false,
            text_kept: false,
            text_clip: false,
            tags: Vec::new(),
            patterns: Vec::new(),
            gap: Gap::default(),
            trailing: None,
            removed: false,
        }
    }

    /// Something in an open marked-content sequence was removed, so its
    /// replacement and alternate text no longer describe what is left.
    fn mark_removed(&mut self) {
        self.removed = true;
        for tag in &mut self.tags {
            tag.removed = true;
        }
    }

    fn use_patterns(&mut self, fill: bool, stroke: bool) {
        for (wanted, record) in [(fill, self.state.fill), (stroke, self.state.stroke)] {
            if wanted && let Some(record) = record {
                self.patterns[record].used = true;
            }
        }
    }

    /// Fails when content paints through a soft mask written as `/None`.
    fn paints(&self) -> Result<(), EditError> {
        if self.state.unread_mask {
            return Err(EditError::Message(
                "cannot read the soft mask that content is painted through; nothing was written"
                    .into(),
            ));
        }
        Ok(())
    }

    /// A resource kept under its own name because a kept operation uses it.
    fn keep(&mut self, kind: &str, name: &[u8], value: Object) {
        let mut entries = self.take(kind);
        entries.insert(name, value);
        self.resources.insert(kind, entries);
    }

    fn take(&mut self, kind: &str) -> Dict {
        self.resources
            .remove(kind.as_bytes())
            .and_then(|o| match o {
                Object::Dict(d) => Some(d),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// The units a `TJ` number counts in for horizontal text set now.
    fn unit(&self) -> f64 {
        self.state.font_size * self.state.scale
    }

    /// Writes an operation, or holds it while a gap is open.
    fn emit(&mut self, operation: Operation, pattern: Option<usize>) {
        if self.gap.open && holds(&operation.operator) {
            self.gap.held.push(Held { operation, pattern });
            return;
        }
        if let Some(record) = pattern {
            self.patterns[record].op = self.out.len();
        }
        self.out.push(operation);
    }

    /// Writes the last held operation of each kind, in order: the last colour
    /// space and the colour set in it after that, per fill and stroke; every
    /// `gs`, whose entries differ.
    fn release(&mut self) {
        let held = std::mem::take(&mut self.gap.held);
        let mut keep = vec![false; held.len()];
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let (mut fill_space, mut fill_colour) = (false, false);
        let (mut stroke_space, mut stroke_colour) = (false, false);
        for (index, entry) in held.iter().enumerate().rev() {
            keep[index] = match entry.operation.operator.as_slice() {
                b"gs" => true,
                b"g" | b"rg" | b"k" | b"cs" => !std::mem::replace(&mut fill_space, true),
                b"sc" | b"scn" => !fill_space && !std::mem::replace(&mut fill_colour, true),
                b"G" | b"RG" | b"K" | b"CS" => !std::mem::replace(&mut stroke_space, true),
                b"SC" | b"SCN" => !stroke_space && !std::mem::replace(&mut stroke_colour, true),
                other => seen.insert(other.to_vec()),
            };
        }
        for (entry, keep) in held.into_iter().zip(keep) {
            match (keep, entry.pattern) {
                (true, pattern) => {
                    if let Some(record) = pattern {
                        self.patterns[record].op = self.out.len();
                    }
                    self.out.push(entry.operation);
                }
                (false, Some(record)) => self.patterns[record].op = usize::MAX,
                (false, None) => {}
            }
        }
    }

    /// Ends the gap ahead of what follows it: the held state, then the move.
    /// Returns the pen's travel since the move.
    fn close_gap(&mut self) -> (f64, f64) {
        self.release();
        self.emit_move();
        let shift = self.gap.shift;
        self.gap = Gap::default();
        shift
    }

    /// Ends the gap before an operation that is not text: its travel becomes a
    /// `TJ` of its own, in the units in force.
    fn flush_gap(&mut self) -> Result<(), EditError> {
        if !self.gap.open {
            return Ok(());
        }
        let vertical = self.gap.vertical;
        let shift = self.close_gap();
        let unit = if vertical {
            self.state.font_size
        } else {
            self.unit()
        };
        let number = displacement(shift, unit, vertical)?;
        if number != 0.0 {
            self.out
                .push(op("TJ", vec![Object::Array(vec![num(number)])]));
        }
        Ok(())
    }

    fn emit_move(&mut self) {
        match self.gap.moved.take() {
            Some(Move::By(x, y)) => self
                .out
                .push(op("Td", numbers(&[settle(x, 1e6), settle(y, 1e6)]))),
            Some(Move::To(m)) => self.out.push(op(
                "Tm",
                numbers(&[m.a, m.b, m.c, m.d, m.e, m.f].map(|value| settle(value, 1e6))),
            )),
            None => {}
        }
    }

    /// Positioning inside an open gap joins the gap's one move. The
    /// travel before it no longer matters: a move starts from the line,
    /// not from where the last glyph left the pen.
    fn position(&mut self, to: Move) {
        self.gap.moved = Some(match (self.gap.moved, to) {
            (_, Move::To(m)) => Move::To(m),
            (Some(Move::By(a, b)), Move::By(x, y)) => Move::By(a + x, b + y),
            (Some(Move::To(m)), Move::By(x, y)) => Move::To(Matrix::translate(x, y).concat(&m)),
            (None, by) => by,
        });
        self.gap.shift = (0.0, 0.0);
    }

    /// Moves the gap's pen along the line, or down it for vertical writing.
    fn travel(&mut self, distance: f64, vertical: bool) {
        if vertical {
            self.gap.shift.1 += distance;
        } else {
            self.gap.shift.0 += distance;
        }
    }

    /// The `T*` that `'` and `"` begin with.
    fn next_line(&mut self) {
        if self.gap.open {
            self.position(Move::By(0.0, -self.state.leading));
        } else {
            self.out.push(op("T*", vec![]));
        }
    }

    /// Moves the numbers that end the last `TJ` into the gap a removed glyph
    /// right after them opens: they kern it against the kept text before.
    fn take_trailing(&mut self) {
        let Some(trailing) = self.trailing.take() else {
            return;
        };
        let Some(Object::Array(items)) = self
            .out
            .get_mut(trailing.op)
            .and_then(|operation| operation.operands.first_mut())
        else {
            return;
        };
        let mut travel = 0.0;
        while let Some(value) = items.last().and_then(Object::as_f64) {
            items.pop();
            travel -= value / 1000.0 * trailing.unit;
        }
        self.travel(travel, trailing.vertical);
    }

    fn process(
        &mut self,
        context: &mut Context<'_>,
        ops: Vec<Operation>,
        source: ContentSource,
        forms: &[FormCall],
    ) -> Result<bool, EditError> {
        // Forms nest as deep as the stack holds.
        pdf_host::stack::check()
            .map_err(|_| EditError::Message("forms nested deeper than the stack holds".into()))?;
        let chain: Arc<[FormCall]> = Arc::from(forms);
        for (index, mut operation) in ops.into_iter().enumerate() {
            let provenance = Provenance {
                source,
                op: index,
                glyph: None,
                forms: Arc::clone(&chain),
            };
            if self.gap.open && !keeps_gap(&operation.operator) {
                self.flush_gap()?;
            }
            if !(holds(&operation.operator)
                || marks(&operation.operator)
                || shows(&operation.operator))
            {
                self.trailing = None;
            }
            let mut pattern = None;
            match operation.operator.as_slice() {
                b"q" => {
                    // Saved states double while the memory available holds them.
                    if self.stack.len() == self.stack.capacity() {
                        let more = self.stack.capacity().max(8) * size_of_val(&self.state);
                        pdf_host::memory::check(more as u64).map_err(|shortfall| {
                            EditError::Message(format!("saved graphics states {shortfall}"))
                        })?;
                    }
                    self.stack.push(self.state.clone());
                }
                b"Q" => {
                    if let Some(state) = self.stack.pop() {
                        self.state = state;
                    } else {
                        continue;
                    }
                }
                b"cm" => {
                    if let Some(matrix) = Matrix::from_array(&operation.operands) {
                        self.state.ctm = matrix.concat(&self.state.ctm);
                    }
                }
                b"w" => self.state.pen.width = number(&operation, 0).abs(),
                b"J" => {
                    self.state.pen.cap =
                        line_cap(operation.operands.first().unwrap_or(&Object::Null));
                }
                b"j" => {
                    self.state.pen.join =
                        line_join(operation.operands.first().unwrap_or(&Object::Null));
                }
                b"M" => self.state.pen.miter_limit = number(&operation, 0),
                b"d" => {
                    self.state.pen.dash = dash_array(operation.operands.first());
                    self.state.pen.dash_phase = number(&operation, 1);
                }
                b"TL" => self.state.leading = number(&operation, 0),
                b"Tf" => self.state.font_size = number(&operation, 1),
                b"Tz" => self.state.scale = number(&operation, 0) / 100.0,
                b"cs" | b"g" | b"rg" | b"k" | b"sc" => self.state.fill = None,
                b"CS" | b"G" | b"RG" | b"K" | b"SC" => self.state.stroke = None,
                b"scn" | b"SCN" => {
                    let stroke = operation.operator == b"SCN";
                    let record = match operation.operands.last().and_then(Object::as_name) {
                        Some(name) => {
                            let patterns =
                                context.doc.resolve_key(self.old_resources, b"Pattern")?;
                            self.patterns.push(PatternUse {
                                op: usize::MAX,
                                name: Name::new(name.to_vec()),
                                value: patterns.as_dict().and_then(|d| d.get(name)).cloned(),
                                used: false,
                            });
                            Some(self.patterns.len() - 1)
                        }
                        None => None,
                    };
                    if stroke {
                        self.state.stroke = record;
                    } else {
                        self.state.fill = record;
                    }
                    pattern = record;
                }
                b"gs" => self.graphics_state(context, &mut operation, &provenance)?,
                b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" => {
                    self.path.push(operation);
                    continue;
                }
                b"W" | b"W*" => {
                    self.clip = Some(if operation.operator == b"W*" {
                        FillRule::EvenOdd
                    } else {
                        FillRule::NonZero
                    });
                    continue;
                }
                b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                    self.paint_path(context, operation)?;
                    continue;
                }
                b"BT" | b"ET" => {
                    // A text object's position starts and ends with it; the
                    // state set inside a gap outlives it.
                    if self.gap.open {
                        self.release();
                    }
                    self.gap = Gap::default();
                    if operation.operator == b"BT" {
                        self.text_removed = false;
                        self.text_kept = false;
                        self.text_clip = false;
                    } else if self.text_clip && self.text_removed && !self.text_kept {
                        self.out.push(operation);
                        self.out.push(op("re", numbers(&[0.0; 4])));
                        self.out.push(op("W", vec![]));
                        self.out.push(op("n", vec![]));
                        continue;
                    }
                }
                b"Td" | b"TD" => {
                    let (x, y) = (number(&operation, 0), number(&operation, 1));
                    if operation.operator == b"TD" {
                        self.state.leading = -y;
                        if self.gap.open {
                            self.emit(op("TL", vec![num(-y)]), None);
                        }
                    }
                    if self.gap.open {
                        self.position(Move::By(x, y));
                        continue;
                    }
                }
                b"T*" if self.gap.open => {
                    self.position(Move::By(0.0, -self.state.leading));
                    continue;
                }
                b"Tm" if self.gap.open => {
                    if let Some(matrix) = Matrix::from_array(&operation.operands) {
                        self.position(Move::To(matrix));
                        continue;
                    }
                }
                b"Tj" | b"TJ" | b"'" | b"\"" => {
                    self.show(context, operation, &provenance)?;
                    continue;
                }
                b"Do" => {
                    let Some(name) = operation.operands.first().and_then(Object::as_name) else {
                        continue;
                    };
                    let old = context.doc.resolve_key(self.old_resources, b"XObject")?;
                    let Some(value) = old.as_dict().and_then(|d| d.get(name)) else {
                        continue;
                    };
                    let object = context.doc.resolve(value)?;
                    let Some(stream) = object.as_stream() else {
                        continue;
                    };
                    let form = stream.dict.get_name(b"Subtype") == Some(b"Form");
                    let replacement = if form {
                        self.paints()?;
                        let id = value.as_reference().unwrap_or(ObjRef {
                            num: 0,
                            generation: 0,
                        });
                        let (reference, removed) =
                            self.nested(context, stream, id, source, index, forms)?;
                        if removed {
                            self.mark_removed();
                            context.clear_object(&stream.dict)?;
                        }
                        // The form paints with the colours and patterns it inherits.
                        self.use_patterns(true, true);
                        Object::Reference(reference)
                    } else if let Some((image, regions)) = context.images.remove(&provenance) {
                        self.mark_removed();
                        context.count_image(&regions);
                        context.clear_object(&stream.dict)?;
                        let Some(image) = image else {
                            continue;
                        };
                        self.paints()?;
                        self.use_patterns(true, false);
                        Object::Reference(add_image(context.doc, image))
                    } else {
                        if stream.dict.get_name(b"Subtype") == Some(b"Image")
                            && context.must_cut_image(self.state.ctm)
                        {
                            return Err(EditError::Message(
                                "cannot safely redact image without decoded samples".into(),
                            ));
                        }
                        self.paints()?;
                        self.use_patterns(true, false);
                        value.clone()
                    };
                    let name = self.add_xobject(replacement, form);
                    operation.operands = vec![Object::name(name)];
                }
                b"BI" => {
                    if let Some((image, regions)) = context.images.remove(&provenance) {
                        self.mark_removed();
                        context.count_image(&regions);
                        let Some(image) = image else {
                            continue;
                        };
                        let reference = add_image(context.doc, image);
                        let name = self.add_xobject(Object::Reference(reference), false);
                        operation = op("Do", vec![Object::name(name)]);
                    } else if context.must_cut_image(self.state.ctm) {
                        return Err(EditError::Message(
                            "cannot safely redact inline image without decoded samples".into(),
                        ));
                    }
                    self.paints()?;
                    self.use_patterns(true, false);
                }
                b"sh" => {
                    if let Some(regions) = context.shadings.get(&provenance) {
                        self.mark_removed();
                        context.count_paths(regions);
                        continue;
                    }
                    self.paints()?;
                    if let Some(name) = operation.operands.first().and_then(Object::as_name) {
                        let shadings = context.doc.resolve_key(self.old_resources, b"Shading")?;
                        if let Some(value) = shadings.as_dict().and_then(|d| d.get(name)) {
                            self.keep("Shading", name, value.clone());
                        }
                    }
                }
                b"BDC" | b"DP" => {
                    let optional =
                        operation.operands.first().and_then(Object::as_name) == Some(b"OC");
                    let mut deferred = None;
                    if let Some(name) = operation.operands.get(1).and_then(Object::as_name) {
                        let name = Name::new(name.to_vec());
                        // An optional-content group is bound by reference, and a
                        // point has no content to remove: both keep their names.
                        if optional || operation.operator == b"DP" {
                            self.keep_property(context, &name)?;
                        } else {
                            deferred = Some(name);
                        }
                    }
                    if operation.operator == b"BDC" {
                        self.tags.push(Tag {
                            op: self.out.len(),
                            source,
                            removed: false,
                            name: deferred,
                        });
                    }
                }
                b"BMC" => self.tags.push(Tag {
                    op: self.out.len(),
                    source,
                    removed: false,
                    name: None,
                }),
                b"EMC" => {
                    if let Some(tag) = self.tags.pop() {
                        self.end_tag(context, tag)?;
                    }
                }
                _ => {}
            }
            self.emit(operation, pattern);
        }
        Ok(self.removed)
    }

    /// `gs`: tracks the line style and font size it sets, and writes the soft
    /// mask it sets rewritten, or `/None` when nothing painted through it.
    fn graphics_state(
        &mut self,
        context: &mut Context<'_>,
        operation: &mut Operation,
        provenance: &Provenance,
    ) -> Result<(), EditError> {
        let Some(name) = operation
            .operands
            .first()
            .and_then(Object::as_name)
            .map(<[u8]>::to_vec)
        else {
            return Ok(());
        };
        let states = context.doc.resolve_key(self.old_resources, b"ExtGState")?;
        let Some(value) = states.as_dict().and_then(|d| d.get(&name)).cloned() else {
            return Ok(());
        };
        let state = context.doc.resolve_dict(&value)?.unwrap_or_default();
        let entry = |key: &[u8]| context.doc.resolve_key(&state, key);
        if let Some(width) = entry(b"LW")?.as_f64() {
            self.state.pen.width = width.abs();
        }
        let cap = entry(b"LC")?;
        if !cap.is_null() {
            self.state.pen.cap = line_cap(&cap);
        }
        let join = entry(b"LJ")?;
        if !join.is_null() {
            self.state.pen.join = line_join(&join);
        }
        if let Some(miter) = entry(b"ML")?.as_f64() {
            self.state.pen.miter_limit = miter;
        }
        if let Some(dash) = entry(b"D")?.as_array() {
            self.state.pen.dash = dash_array(dash.first());
            self.state.pen.dash_phase = dash.get(1).and_then(Object::as_f64).unwrap_or(0.0);
        }
        if let Some(size) = entry(b"Font")?
            .as_array()
            .and_then(|font| font.get(1))
            .and_then(Object::as_f64)
        {
            self.state.font_size = size;
        }
        let mask = entry(b"SMask")?;
        if state.get(b"SMask").is_some() {
            self.state.unread_mask = false;
        }
        match mask.as_dict().filter(|mask| mask.get(b"G").is_some()) {
            Some(mask) => {
                let written = match self.soft_mask(context, mask, provenance)? {
                    Some(mask) => mask,
                    None => {
                        self.state.unread_mask = true;
                        Object::name("None")
                    }
                };
                let mut state = state.clone();
                state.insert("SMask", written);
                let built = self.resources.get(b"ExtGState").cloned();
                let fresh = fresh_name(&states, built.as_ref(), "RGS");
                self.keep("ExtGState", fresh.as_bytes(), Object::Dict(state));
                operation.operands = vec![Object::name(fresh.as_str())];
            }
            None => self.keep("ExtGState", &name, value),
        }
        Ok(())
    }

    /// A path's painting operator: the path written as it was, or cut where it
    /// meets a region.
    fn paint_path(
        &mut self,
        context: &mut Context<'_>,
        operation: Operation,
    ) -> Result<(), EditError> {
        let path = std::mem::take(&mut self.path);
        let clip = self.clip.take();
        let operator = operation.operator.as_slice();
        let fills = matches!(operator, b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*");
        let strokes = matches!(operator, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
        match path_redact::cut(
            &path,
            operator,
            clip,
            self.state.ctm,
            &self.state.pen,
            context.rects,
        ) {
            Some(cut) => {
                self.mark_removed();
                context.count_paths(&cut.regions);
                if cut.fills || cut.strokes {
                    self.paints()?;
                }
                self.use_patterns(cut.fills, cut.strokes);
                self.out.extend(cut.ops);
            }
            None => {
                if fills || strokes {
                    self.paints()?;
                }
                self.use_patterns(fills, strokes);
                self.out.extend(path);
                if let Some(rule) = clip {
                    let clip = if rule == FillRule::EvenOdd { "W*" } else { "W" };
                    self.out.push(op(clip, vec![]));
                }
                self.out.push(operation);
            }
        }
        Ok(())
    }

    /// A show operation: written as it was, or as the `TJ` of its kept glyphs.
    fn show(
        &mut self,
        context: &mut Context<'_>,
        operation: Operation,
        provenance: &Provenance,
    ) -> Result<(), EditError> {
        let strings = operation
            .operands
            .last()
            .map(|value| {
                value.as_array().map_or_else(
                    || value.as_string().is_some_and(|s| !s.as_bytes().is_empty()),
                    |array| {
                        array
                            .iter()
                            .any(|v| v.as_string().is_some_and(|s| !s.as_bytes().is_empty()))
                    },
                )
            })
            .unwrap_or(false);
        let next_line = matches!(operation.operator.as_slice(), b"'" | b"\"");
        let shows = context.shows;
        let show = if strings {
            Some(shows.get(provenance).ok_or_else(|| {
                EditError::Message("cannot safely redact text without glyph provenance".into())
            })?)
        } else {
            None
        };
        let removed = show.is_some_and(|show| show.glyphs.iter().any(GlyphEdit::removed));
        let kept = show.is_some_and(|show| show.glyphs.iter().any(|g| !g.removed()));
        if let Some(show) = show {
            self.text_removed |= removed;
            self.text_kept |= kept;
            self.text_clip |= show.clips;
        }
        if kept && show.is_some_and(|show| show.paints) {
            self.paints()?;
            self.use_patterns(true, true);
        }
        if !removed && !self.gap.open {
            let ends_with_number = operation.operator == b"TJ"
                && operation
                    .operands
                    .first()
                    .and_then(Object::as_array)
                    .and_then(<[Object]>::last)
                    .is_some_and(|last| last.as_f64().is_some());
            self.trailing = ends_with_number.then(|| Trailing {
                op: self.out.len(),
                unit: show.map_or_else(|| self.unit(), |show| show.unit),
                vertical: show.is_some_and(|show| show.vertical),
            });
            self.out.push(operation);
            return Ok(());
        }
        if removed {
            self.mark_removed();
        }
        if let Some(show) = show {
            context.count_glyphs(show);
        }
        if operation.operator == b"\"" {
            self.emit(op("Tw", vec![num(number(&operation, 0))]), None);
            self.emit(op("Tc", vec![num(number(&operation, 1))]), None);
        }
        if next_line {
            self.next_line();
        }
        let input = if operation.operator == b"TJ" {
            operation
                .operands
                .first()
                .and_then(Object::as_array)
                .map(<[Object]>::to_vec)
                .unwrap_or_default()
        } else {
            operation.operands.last().cloned().into_iter().collect()
        };
        // An operation that draws nothing only moves by its numbers.
        let empty = Show {
            glyphs: Vec::new(),
            clips: false,
            paints: false,
            unit: self.unit(),
            vertical: false,
            font: None,
        };
        self.rewrite_show(input, show.unwrap_or(&empty))
    }

    /// Writes the kept part of one show operation as a `TJ`. Removed glyphs,
    /// the numbers between them and the kern before the first of them join the
    /// open gap; the first kept glyph after a gap gets its move and one
    /// displacement.
    fn rewrite_show(&mut self, input: Vec<Object>, show: &Show) -> Result<(), EditError> {
        let mut array = Vec::new();
        // Numbers since the last kept glyph: a kern before a removed glyph
        // belongs to its gap.
        let mut pending: Vec<Object> = Vec::new();
        let mut kept_any = false;
        for (element, item) in input.into_iter().enumerate() {
            let Some(string) = item.as_string() else {
                match item.as_f64() {
                    Some(value) if self.gap.open => {
                        self.travel(-value / 1000.0 * show.unit, show.vertical);
                    }
                    Some(_) => pending.push(item),
                    None => array.push(item),
                }
                continue;
            };
            let bytes = string.as_bytes();
            let mut start = 0;
            for glyph in show
                .glyphs
                .iter()
                .filter(|g| g.pos.element as usize == element && g.removed())
            {
                let offset = glyph.pos.byte_offset as usize;
                let end = offset + glyph.pos.byte_len as usize;
                if offset < start || end > bytes.len() {
                    return Err(EditError::Message(
                        "glyph provenance does not match the content string".into(),
                    ));
                }
                if offset > start {
                    self.kept_text(&mut array, &mut pending, &bytes[start..offset], show)?;
                    kept_any = true;
                }
                if !self.gap.open {
                    if !kept_any {
                        self.take_trailing();
                    }
                    for number in pending.drain(..) {
                        let value = number.as_f64().unwrap_or(0.0);
                        self.travel(-value / 1000.0 * show.unit, show.vertical);
                    }
                    self.gap.open = true;
                }
                self.gap.vertical = show.vertical;
                self.travel(glyph.advance, show.vertical);
                start = end;
            }
            if start < bytes.len() {
                self.kept_text(&mut array, &mut pending, &bytes[start..], show)?;
                kept_any = true;
            }
        }
        array.append(&mut pending);
        self.trailing = None;
        if !array.is_empty() {
            if array.last().is_some_and(|last| last.as_f64().is_some()) {
                self.trailing = Some(Trailing {
                    op: self.out.len(),
                    unit: show.unit,
                    vertical: show.vertical,
                });
            }
            self.out.push(op("TJ", vec![Object::Array(array)]));
        }
        Ok(())
    }

    fn kept_text(
        &mut self,
        array: &mut Vec<Object>,
        pending: &mut Vec<Object>,
        bytes: &[u8],
        show: &Show,
    ) -> Result<(), EditError> {
        if self.gap.open {
            // The held state and the move go out ahead of the `TJ` this array
            // becomes.
            let shift = self.close_gap();
            let number = displacement(shift, show.unit, show.vertical)?;
            if number != 0.0 {
                array.push(num(number));
            }
        }
        array.append(pending);
        array.push(Object::string(bytes.to_vec()));
        Ok(())
    }

    /// Keeps a named property list unchanged.
    fn keep_property(&mut self, context: &mut Context<'_>, name: &Name) -> Result<(), EditError> {
        let old = context.doc.resolve_key(self.old_resources, b"Properties")?;
        if let Some(value) = old.as_dict().and_then(|d| d.get(name.as_bytes())) {
            self.keep("Properties", name.as_bytes(), value.clone());
        }
        Ok(())
    }

    /// The end of a marked-content sequence. When something inside it was
    /// removed, its replacement and alternate text go: from the structure it
    /// marks, and from its property list, which a named list gets as a copy
    /// under a fresh name so other users of the name keep theirs.
    fn end_tag(&mut self, context: &mut Context<'_>, tag: Tag) -> Result<(), EditError> {
        match (tag.name, tag.removed) {
            (Some(name), false) => self.keep_property(context, &name)?,
            (Some(name), true) => {
                let old = context.doc.resolve_key(self.old_resources, b"Properties")?;
                let Some(original) = old.as_dict().and_then(|d| d.get(name.as_bytes())).cloned()
                else {
                    return Ok(());
                };
                let value = context.doc.resolve(&original)?;
                let Some(dict) = value.as_dict() else {
                    self.keep("Properties", name.as_bytes(), original);
                    return Ok(());
                };
                context.clear_marked(tag.source, dict)?;
                if TEXT_KEYS.iter().any(|key| dict.contains_key(key)) {
                    let mut dict = dict.clone();
                    for key in TEXT_KEYS {
                        dict.remove(key);
                    }
                    let built = self.resources.get(b"Properties").cloned();
                    let fresh = fresh_name(&old, built.as_ref(), "RP");
                    self.keep("Properties", fresh.as_bytes(), Object::Dict(dict));
                    if let Some(operand) = self
                        .out
                        .get_mut(tag.op)
                        .and_then(|operation| operation.operands.get_mut(1))
                    {
                        *operand = Object::name(fresh.as_str());
                    }
                } else {
                    self.keep("Properties", name.as_bytes(), original);
                }
            }
            (None, true) => {
                let inline = self
                    .out
                    .get(tag.op)
                    .and_then(|operation| operation.operands.get(1))
                    .and_then(Object::as_dict)
                    .cloned();
                if let Some(mut dict) = inline {
                    context.clear_marked(tag.source, &dict)?;
                    for key in TEXT_KEYS {
                        dict.remove(key);
                    }
                    if let Some(operand) = self
                        .out
                        .get_mut(tag.op)
                        .and_then(|operation| operation.operands.get_mut(1))
                    {
                        *operand = Object::Dict(dict);
                    }
                }
            }
            (None, false) => {}
        }
        Ok(())
    }

    /// Rewrites a form, or a soft mask's group, the way the page is rewritten,
    /// starting from the state in force where it is drawn.
    fn nested(
        &mut self,
        context: &mut Context<'_>,
        stream: &Stream,
        id: ObjRef,
        caller: ContentSource,
        op: usize,
        forms: &[FormCall],
    ) -> Result<(ObjRef, bool), EditError> {
        if forms.iter().any(|call| call.form == id) {
            return Err(EditError::Message(
                "cyclic form cannot be safely redacted".into(),
            ));
        }
        let resources = context.doc.resolve_key(&stream.dict, b"Resources")?;
        let resources = resources.as_dict().unwrap_or(self.old_resources);
        let matrix = context
            .doc
            .resolve_numbers(&stream.dict, b"Matrix")?
            .as_deref()
            .and_then(Matrix::from_array)
            .unwrap_or(Matrix::IDENTITY);
        let mut nested = Filter::new(
            resources,
            State {
                ctm: matrix.concat(&self.state.ctm),
                fill: None,
                stroke: None,
                unread_mask: false,
                ..self.state.clone()
            },
        );
        let mut calls = forms.to_vec();
        calls.push(FormCall {
            caller,
            op,
            form: id,
        });
        let decoded = context.doc.decode_stream(stream)?;
        let removed = nested.process(
            context,
            parse_content(&decoded.data)?,
            ContentSource::Form(id),
            &calls,
        )?;
        nested.finish(context)?;
        let mut dict = stream.dict.clone();
        dict.remove(b"Filter");
        dict.remove(b"DecodeParms");
        dict.insert("Resources", nested.resources);
        let content = write_content(&nested.out);
        let before = context.written;
        context.written = context
            .written
            .saturating_add((content.len() + size_of::<Stream>()) as u64);
        if context.written.checked_ilog2() > before.checked_ilog2() {
            pdf_host::memory::check(context.written).map_err(|shortfall| {
                EditError::Message(format!(
                    "cannot redact: the forms rewritten {shortfall}; nothing was written"
                ))
            })?;
        }
        let reference = context.doc.add(Stream::new(dict, content));
        Ok((reference, removed))
    }

    /// The `/SMask` to write for the soft mask a `gs` sets: its group
    /// rewritten when something painted through it; `None` when nothing was
    /// seen painting through it, or its group cannot be read.
    fn soft_mask(
        &mut self,
        context: &mut Context<'_>,
        mask: &Dict,
        gs: &Provenance,
    ) -> Result<Option<Object>, EditError> {
        if !context.masks.contains(gs) {
            return Ok(None);
        }
        let group = mask.get(b"G").cloned().unwrap_or(Object::Null);
        let Some(stream) = context.doc.resolve_stream(&group)? else {
            return Ok(None);
        };
        let id = group.as_reference().unwrap_or(ObjRef {
            num: 0,
            generation: 0,
        });
        let (reference, removed) =
            self.nested(context, &stream, id, gs.source, gs.op, &gs.forms)?;
        if removed {
            self.mark_removed();
        }
        // The group paints with the colours and patterns in force at the `gs`.
        self.use_patterns(true, true);
        let mut mask = mask.clone();
        mask.insert("G", Object::Reference(reference));
        Ok(Some(Object::Dict(mask)))
    }

    fn add_xobject(&mut self, value: Object, form: bool) -> String {
        let mut objects = self.take("XObject");
        let name = format!("{}{}", if form { "Fm" } else { "Im" }, objects.len() + 1);
        objects.insert(name.as_str(), value);
        self.resources.insert("XObject", objects);
        name
    }

    fn finish(&mut self, context: &mut Context<'_>) -> Result<(), EditError> {
        if self.gap.open {
            self.release();
            self.gap = Gap::default();
        }
        while let Some(tag) = self.tags.pop() {
            self.end_tag(context, tag)?;
        }
        for _ in self.stack.drain(..) {
            self.out.push(op("Q", vec![]));
        }
        self.out.push(op("Q", vec![]));
        let unused: HashSet<usize> = self
            .patterns
            .iter()
            .filter(|record| !record.used)
            .map(|record| record.op)
            .collect();
        if !unused.is_empty() {
            self.out = std::mem::take(&mut self.out)
                .into_iter()
                .enumerate()
                .filter(|(index, _)| !unused.contains(index))
                .map(|(_, operation)| operation)
                .collect();
        }
        let used: Vec<_> = self
            .patterns
            .iter()
            .filter(|record| record.used)
            .filter_map(|record| Some((record.name.clone(), record.value.clone()?)))
            .collect();
        for (name, value) in used {
            self.keep("Pattern", name.as_bytes(), value);
        }
        Ok(())
    }
}

/// A name for a rewritten resource that neither the original dictionary nor
/// the one being built uses.
fn fresh_name(old: &Object, new: Option<&Object>, prefix: &str) -> String {
    let used = |name: &str| {
        [Some(old), new]
            .into_iter()
            .flatten()
            .filter_map(Object::as_dict)
            .any(|dict| dict.contains_key(name.as_bytes()))
    };
    (1..)
        .map(|n| format!("{prefix}{n}"))
        .find(|name| !used(name))
        .unwrap_or_default()
}

fn add_image(doc: &mut Document, mut image: Stream) -> ObjRef {
    if let Some(Object::Stream(mask)) = image.dict.remove(b"SMask") {
        let reference = doc.add(mask);
        image.dict.insert("SMask", reference);
    }
    doc.add(image)
}

/// A glyph's PDF width in thousandths of an em. The interpreter carries it as
/// float32, so the width the font gave (an integer, or a real with three
/// decimals at most) is recovered by rounding: float32 noise summed over a
/// removed run would differ between runs of different glyphs with the same
/// total, and tell them apart.
fn thousandths(width: f64) -> f64 {
    (width * 1e6).round() / 1e3
}

/// A gap's displacement or move, rounded to `1 / scale` so the rounding
/// residue of the sum it stands for does not reach the output.
fn settle(value: f64, scale: f64) -> f64 {
    (value * scale).round() / scale
}

/// The rectangles that meet `area`, when together they cover it; `None` when
/// part of it lies outside all of them. Their order does not matter.
pub(crate) fn covered(area: Rect, rects: &[Rect]) -> Option<Vec<usize>> {
    let meeting: Vec<usize> = (0..rects.len())
        .filter(|&index| !area.intersect(&rects[index]).is_empty())
        .collect();
    if meeting.is_empty() {
        return None;
    }
    let parts: Vec<Rect> = meeting.iter().map(|&index| rects[index]).collect();
    path_redact::cells(area, &parts)
        .is_empty()
        .then_some(meeting)
}

/// How far inside a region the check starts looking at paths: the content
/// writer keeps coordinates to float32 precision, so a cut lands within this
/// of the region's edge.
const CUT_MARGIN: f64 = 0.01;

/// Reads a reopened candidate's page the way a reader shows it, annotations
/// and hidden content included, and fails when anything but the redaction
/// fill is still inside one of `regions` (in the `search` frame): a glyph,
/// a filled, stroked or clipping path, a Type 3 glyph's procedure, image
/// samples that were not blanked, an annotation (a widget too when
/// `widgets`), or pattern or shading content that cannot be cut.
pub(crate) fn verify(
    doc: &Document,
    interpreter: &Interpreter,
    index: usize,
    regions: &[Region],
    widgets: bool,
) -> Result<(), EditError> {
    let page = doc.page(index)?;
    let inverse = unrotated_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    let (rects, texts) = boxes(regions, &inverse);
    let annots = doc.resolve_key(&page.dict, b"Annots")?;
    for annot in annots.as_array().unwrap_or(&[]) {
        let Some(dict) = doc.resolve_dict(annot)? else {
            continue;
        };
        if (widgets || dict.get_name(b"Subtype") != Some(b"Widget"))
            && pdf_interp::annotation_area(doc, &page, &dict)?
                .is_some_and(|area| texts.iter().any(|rect| meets(area, *rect)))
        {
            return Err(left("an annotation"));
        }
    }
    let mut checker = Checker {
        rects: &rects,
        texts: &texts,
        widgets,
        clips: Clips::new(page.crop_box()),
        replayed: HashSet::new(),
        // `apply` writes the boxes over the regions as the page's last stream.
        overlay: page.content_refs().len().checked_sub(1),
        annotations: 0,
        glyphs: 0,
        problem: None,
    };
    let transform = pdf_interp::page_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    interpreter.run_page(
        doc,
        &page,
        &mut checker,
        &RunOptions {
            transform,
            annotations: true,
            include_hidden_content: true,
            ..RunOptions::default()
        },
    )?;
    checker.problem.map_or(Ok(()), Err)
}

fn left(what: &str) -> EditError {
    EditError::Message(format!(
        "redaction check failed: {what} still shows inside a selected region; nothing was written"
    ))
}

struct Checker<'a> {
    /// [`Region::shown`].
    rects: &'a [Rect],
    /// [`Region::text`].
    texts: &'a [Rect],
    widgets: bool,
    clips: Clips,
    replayed: HashSet<u64>,
    /// The `/Contents` part holding the boxes painted over the regions.
    overlay: Option<usize>,
    /// How deep in annotation appearances: an annotation that meets a region
    /// is reported whole, and a kept widget's look is not cut.
    annotations: usize,
    /// How deep in Type 3 glyph procedures, whose clips the rewrite cannot cut.
    glyphs: usize,
    problem: Option<EditError>,
}

impl Checker<'_> {
    fn report(&mut self, problem: EditError) {
        self.problem.get_or_insert(problem);
    }

    /// What is painted now is judged by: a Type 3 glyph is text.
    fn judges(&self) -> &[Rect] {
        if self.glyphs > 0 {
            self.texts
        } else {
            self.rects
        }
    }

    fn hit(&self, area: Rect) -> bool {
        self.judges().iter().any(|rect| meets(area, *rect))
    }

    /// The boxes `apply` painted over the regions.
    fn overlay(&self, source: &Provenance) -> bool {
        source.forms.is_empty()
            && matches!(source.source, ContentSource::Page { part } if Some(part) == self.overlay)
    }

    fn mask(&mut self, mask: Option<&SoftMask<'_>>) {
        let Some(mask) = mask else {
            return;
        };
        if !self.replayed.insert(mask.key) {
            return;
        }
        let fresh = self.clips.fresh();
        let clips = std::mem::replace(&mut self.clips, fresh);
        let result = mask.run(self);
        self.clips = clips;
        if let Err(error) = result {
            self.report(error.into());
        }
    }

    fn paint(&mut self, area: Option<Rect>, brush: &Brush<'_>) {
        self.mask(brush.soft_mask);
        if let Some(area) = area {
            match uncut(area, &brush.paint, self.judges()) {
                Ok(Some(what)) => self.report(left(what)),
                Ok(None) => {}
                Err(error) => self.report(error.into()),
            }
        }
    }

    fn image(&mut self, image: &PdfImage, ctm: Matrix) {
        match image_redact::residue(image, ctm, self.judges()) {
            Ok(true) => self.report(left("image content")),
            Ok(false) => {}
            Err(error) => self.report(error),
        }
    }
}

impl Device for Checker<'_> {
    fn fill_path(&mut self, path: &Path, event: &FillEvent<'_>) {
        self.paint(path.bounds(&event.ctm), &event.brush);
        if self.annotations == 0
            && !self.overlay(event.source)
            && self.judges().iter().any(|rect| {
                path_redact::fill_meets(path, &event.ctm, event.rule, *rect, CUT_MARGIN)
            })
        {
            self.report(left("a filled path"));
        }
    }

    fn stroke_path(&mut self, path: &Path, event: &StrokeEvent<'_>) {
        self.paint(stroke_area(path, event), &event.brush);
        let pen = pen(event.style);
        if self.annotations == 0
            && !self.overlay(event.source)
            && self
                .judges()
                .iter()
                .any(|rect| path_redact::stroke_meets(path, &event.ctm, &pen, *rect, CUT_MARGIN))
        {
            self.report(left("a stroked path"));
        }
    }

    fn clip_path(&mut self, path: &Path, event: &ClipEvent<'_>) {
        self.clips.push(path, event);
        // A clip paints nothing: what it keeps of a region is the outline it draws there.
        if event.origin == ClipOrigin::Path
            && self.annotations == 0
            && self.glyphs == 0
            && self
                .rects
                .iter()
                .any(|rect| path_redact::clip_meets(path, &event.ctm, *rect, CUT_MARGIN))
        {
            self.report(left("a clipping path"));
        }
    }

    fn pop_clip(&mut self) {
        self.clips.pop();
    }

    fn text(&mut self, run: &TextRun<'_>) {
        for brush in [run.fill, run.stroke].into_iter().flatten() {
            self.mask(brush.soft_mask);
        }
        if run
            .glyphs
            .iter()
            .any(|glyph| !regions_meeting(glyph_area(run, glyph), self.texts).is_empty())
        {
            self.report(left("text"));
        }
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
        let area = shading_area(event, self.clips.current());
        if self.hit(area) && (covered(area, self.judges()).is_some() || image_like(event.shading)) {
            self.report(left("a shading"));
        }
    }

    fn wants_image(&mut self, placement: &ImagePlacement<'_>) -> ImageNeed {
        self.mask(placement.soft_mask);
        image_need(placement.ctm, self.rects)
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.image(event.image, event.ctm);
    }

    fn fill_image_mask(&mut self, event: &ImageMaskEvent<'_>) {
        self.image(event.image, event.ctm);
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn begin_annotation(&mut self, event: &AnnotationEvent<'_>) {
        self.annotations += 1;
        if (self.widgets || event.subtype.as_bytes() != b"Widget")
            && self.texts.iter().any(|rect| meets(event.rect, *rect))
        {
            self.report(left("an annotation"));
        }
    }

    fn end_annotation(&mut self) {
        self.annotations -= 1;
    }

    fn wants_type3_procs(&self) -> bool {
        true
    }

    fn begin_type3_glyph(&mut self, _event: &Type3GlyphEvent<'_>) {
        self.glyphs += 1;
    }

    fn end_type3_glyph(&mut self) {
        self.glyphs -= 1;
    }

    fn unread(&mut self, event: &UnreadEvent<'_>) {
        if self
            .rects
            .iter()
            .any(|&rect| may_reach(event, self.clips.current(), rect))
        {
            self.report(unreadable(event));
        }
    }
}

pub(crate) fn num(value: f64) -> Object {
    Object::Real(value)
}
pub(crate) fn numbers(values: &[f64]) -> Vec<Object> {
    values.iter().copied().map(num).collect()
}
pub(crate) fn op(operator: &str, operands: Vec<Object>) -> Operation {
    Operation::new(operator, operands)
}
fn number(operation: &Operation, index: usize) -> f64 {
    operation
        .operands
        .get(index)
        .and_then(Object::as_f64)
        .unwrap_or(0.0)
}

pub(crate) fn append_content(
    doc: &mut Document,
    index: usize,
    bytes: Vec<u8>,
) -> Result<(), EditError> {
    let page = doc.page(index)?;
    let mut dict = page.dict;
    let contents = doc.resolve_key(&dict, b"Contents")?;
    let mut parts = if let Object::Array(parts) = contents {
        parts
    } else {
        dict.get(b"Contents").cloned().into_iter().collect()
    };
    parts.push(Object::Reference(doc.add(Stream::new(Dict::new(), bytes))));
    dict.insert("Contents", parts);
    doc.set(page.id, dict);
    Ok(())
}

/// Once every leaf has its effective resources, inherited dictionaries can be
/// removed. Otherwise they keep the unredacted form/image reachable during GC.
pub(crate) fn materialize_resources(doc: &mut Document) -> Result<(), EditError> {
    let pages = (0..doc.page_count()?)
        .map(|index| doc.page(index))
        .collect::<Result<Vec<_>, _>>()?;
    let mut parents = HashSet::new();
    for page in pages {
        let mut parent = page.dict.get_ref(b"Parent");
        let mut dict = page.dict;
        dict.insert("Resources", page.resources);
        doc.set(page.id, dict);
        // The chain ends where it does or where it comes back on itself.
        while let Some(id) = parent {
            if !parents.insert(id) {
                break;
            }
            parent = doc.get(id)?.as_dict().and_then(|d| d.get_ref(b"Parent"));
        }
    }
    for id in parents {
        let object = doc.get(id)?;
        if let Some(dict) = object.as_dict() {
            let mut dict = dict.clone();
            dict.remove(b"Resources");
            doc.set(id, dict);
        }
    }
    Ok(())
}
