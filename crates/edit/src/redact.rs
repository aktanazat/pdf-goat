//! Redaction rewrites character strings and image samples; a cover is not removal.
//! Provenance from pdf-interp keeps font decoding and glyph geometry in one owner.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use pdf_core::{
    Dict, Document, Matrix, Name, ObjRef, Object, Operation, Page, Rect, Stream, parse_content,
    write_content,
};
use pdf_interp::{
    AnnotationEvent, Brush, ClipEvent, ContentSource, Device, FillEvent, FormCall, FormEvent,
    Glyph, GlyphPos, GroupEvent, ImageEvent, ImageMaskEvent, InterpError, Paint, Path, PdfImage,
    Provenance, RunOptions, Shading, ShadingEvent, SoftMask, StrokeEvent, TextRun, TilingPaint,
    unrotated_transform,
};

use crate::{EditError, image_redact, path_redact};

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
}

/// How [`apply`] treats what a rectangle touches besides page content.
pub(crate) struct Policy<'a> {
    /// The colour of the box painted over each rectangle.
    pub fill: [f64; 3],
    /// Widget annotations to delete; `None` keeps every widget.
    pub widgets: Option<&'a HashSet<ObjRef>>,
    /// Fail rather than keep content that lies partly inside a rectangle and
    /// cannot be cut at its edge: a tiling pattern that draws text or images,
    /// or a function-based or mesh shading.
    pub strict: bool,
}

#[derive(Clone)]
struct GlyphEdit {
    pos: GlyphPos,
    /// The rectangles the glyph touches; removed when not empty.
    regions: Vec<usize>,
    adjustment: f64,
}

impl GlyphEdit {
    fn removed(&self) -> bool {
        !self.regions.is_empty()
    }
}

struct Show {
    glyphs: Vec<GlyphEdit>,
    clips: bool,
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
fn glyph_area(run: &TextRun<'_>, glyph: &Glyph) -> Rect {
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

    fn fill_image(&mut self, _event: &ImageEvent<'_>) {
        self.found = true;
    }

    fn fill_image_mask(&mut self, _event: &ImageMaskEvent<'_>) {
        self.found = true;
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }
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
    rects: &'a [Rect],
    strict: bool,
    shows: HashMap<Provenance, Show>,
    images: HashMap<Provenance, (Option<Stream>, Vec<usize>)>,
    /// `sh` operations a rectangle covers, with that rectangle.
    shadings: HashMap<Provenance, usize>,
    /// `gs` operations whose soft mask something painted through.
    masks: HashSet<Provenance>,
    replayed: HashSet<u64>,
    replaying: bool,
    clips: Clips,
    error: Option<EditError>,
}

impl Device for Collector<'_> {
    fn fill_path(&mut self, path: &Path, event: &FillEvent<'_>) {
        self.paint(path.bounds(&event.ctm), &event.brush);
    }

    fn stroke_path(&mut self, path: &Path, event: &StrokeEvent<'_>) {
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
                GlyphEdit {
                    pos: glyph.pos,
                    regions: regions_meeting(glyph_area(run, glyph), self.rects),
                    adjustment: -(thousandths(glyph.width)
                        + if run.size == 0.0 {
                            0.0
                        } else {
                            1000.0 * spacing / run.size
                        }),
                }
            })
            .collect();
        self.shows.insert(
            run.source.clone(),
            Show {
                glyphs,
                clips: run.clip,
            },
        );
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
        let area = shading_area(event, self.clips.current());
        if !self.rects.iter().any(|rect| meets(area, *rect)) {
            return;
        }
        if let Some(region) = covered(area, self.rects) {
            self.shadings.insert(event.source.clone(), region);
        } else if self.strict && image_like(event.shading) {
            self.fail("a function-based or mesh shading");
        }
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.mask(event.soft_mask);
        self.image(event.image, event.ctm, event.source);
    }

    fn fill_image_mask(&mut self, event: &ImageMaskEvent<'_>) {
        self.mask(event.brush.soft_mask);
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
}

impl Collector<'_> {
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
                self.images.insert(source.clone(), (replacement, regions));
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

    fn fail(&mut self, what: &str) {
        self.error.get_or_insert(EditError::Message(format!(
            "cannot cut {what} at a region's edge; nothing was written. Extend the region over all of it"
        )));
    }
}

pub(crate) fn apply(
    doc: &mut Document,
    index: usize,
    rects: &[Rect],
    policy: &Policy<'_>,
) -> Result<Report, EditError> {
    let page = doc.page(index)?;
    let inverse = unrotated_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    let rects = rects
        .iter()
        .map(|r| r.transform(&inverse))
        .collect::<Vec<_>>();
    let mut collector = Collector {
        rects: &rects,
        strict: policy.strict,
        shows: HashMap::new(),
        images: HashMap::new(),
        shadings: HashMap::new(),
        masks: HashSet::new(),
        replayed: HashSet::new(),
        replaying: false,
        clips: Clips::new(page.crop_box()),
        error: None,
    };
    let transform = pdf_interp::page_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    pdf_interp::run_page_contents(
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
    let contents = doc.resolve_key(&page.dict, b"Contents")?;
    let streams = match contents {
        Object::Array(parts) => parts
            .into_iter()
            .map(|part| doc.resolve(&part))
            .collect::<Result<Vec<_>, _>>()?,
        Object::Null => Vec::new(),
        value => vec![value],
    };
    let mut filter = Filter::new(&page.resources, Matrix::IDENTITY, 0.0);
    let mut context = Context {
        doc,
        rects: &rects,
        shows: &collector.shows,
        images: collector.images,
        shadings: &collector.shadings,
        masks: &collector.masks,
        report: Report {
            regions: vec![Removed::default(); rects.len()],
            ..Report::default()
        },
        page_struct_parent: page.dict.get_i64(b"StructParents"),
        parents: None,
        edited_structure: HashSet::new(),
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
    filter.finish();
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
    context.remove_annotations(&page, &mut dict, policy.widgets)?;
    context.doc.set(page.id, dict);
    Ok(context.report)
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
    shows: &'a HashMap<Provenance, Show>,
    images: HashMap<Provenance, (Option<Stream>, Vec<usize>)>,
    shadings: &'a HashMap<Provenance, usize>,
    masks: &'a HashSet<Provenance>,
    report: Report,
    page_struct_parent: Option<i64>,
    parents: Option<HashMap<i64, Object>>,
    edited_structure: HashSet<ObjRef>,
}

/// Structure and marked-content keys that carry a reading of the content.
const TEXT_KEYS: [&[u8]; 3] = [b"ActualText", b"Alt", b"E"];

impl Context<'_> {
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

    fn count_paths(&mut self, regions: &[usize]) {
        self.report.total.paths += regions.len();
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
            let regions =
                areas[index].map_or_else(Vec::new, |area| regions_meeting(area, self.rects));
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

#[derive(Clone, Copy)]
struct State {
    ctm: Matrix,
    width: f64,
    join: i64,
    miter: f64,
    /// `TL`, the move `T*`, `'` and `"` make.
    leading: f64,
    /// The `scn` record whose pattern fills, if any.
    fill: Option<usize>,
    /// The `SCN` record whose pattern strokes, if any.
    stroke: Option<usize>,
}

/// One `scn`/`SCN` that selects a pattern. Unless a kept paint uses it, the
/// operation and the pattern are dropped.
struct PatternUse {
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

/// The space removed glyphs leave in a text object, carried until the next
/// kept glyph so that no number in the output describes one removed glyph:
/// the positioning inside it becomes one move, and the advance after that
/// move one `TJ` displacement, in the font's units.
#[derive(Default)]
struct Gap {
    open: bool,
    moved: Option<Move>,
    advance: f64,
}

struct Filter<'a> {
    old_resources: &'a Dict,
    resources: Dict,
    state: State,
    stack: Vec<State>,
    path: Vec<Operation>,
    out: Vec<Operation>,
    clipping: bool,
    text_removed: bool,
    text_kept: bool,
    text_clip: bool,
    tags: Vec<(usize, bool)>,
    patterns: Vec<PatternUse>,
    gap: Gap,
    removed: bool,
}

/// Operations inside a text object that neither move the text position nor
/// change the units a `TJ` displacement is counted in.
fn keeps_gap(operator: &[u8]) -> bool {
    matches!(
        operator,
        b"Tc"
            | b"Tw"
            | b"TL"
            | b"Ts"
            | b"Tr"
            | b"BMC"
            | b"BDC"
            | b"EMC"
            | b"MP"
            | b"DP"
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
            | b"Td"
            | b"TD"
            | b"Tm"
            | b"T*"
            | b"Tj"
            | b"TJ"
            | b"'"
            | b"\""
            | b"BT"
            | b"ET"
    )
}

impl<'a> Filter<'a> {
    fn new(resources: &'a Dict, transform: Matrix, leading: f64) -> Self {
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
            state: State {
                ctm: transform,
                width: 1.0,
                join: 0,
                miter: 10.0,
                leading,
                fill: None,
                stroke: None,
            },
            stack: Vec::new(),
            path: Vec::new(),
            out: vec![op("q", vec![])],
            clipping: false,
            text_removed: false,
            text_kept: false,
            text_clip: false,
            tags: Vec::new(),
            patterns: Vec::new(),
            gap: Gap::default(),
            removed: false,
        }
    }

    /// Something in an open marked-content sequence was removed, so its
    /// replacement and alternate text no longer describe what is left.
    fn mark_removed(&mut self) {
        self.removed = true;
        for (_, removed) in &mut self.tags {
            *removed = true;
        }
    }

    fn use_patterns(&mut self, fill: bool, stroke: bool) {
        for (wanted, record) in [(fill, self.state.fill), (stroke, self.state.stroke)] {
            if wanted && let Some(record) = record {
                self.patterns[record].used = true;
            }
        }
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

    /// Emits the move a gap collected and its displacement as a `TJ` of its
    /// own, before an operation that ends the gap's units; then closes the gap.
    fn flush_gap(&mut self) {
        if !self.gap.open {
            return;
        }
        self.emit_move();
        let advance = settle(self.gap.advance, 1e3);
        if advance != 0.0 {
            self.out
                .push(op("TJ", vec![Object::Array(vec![num(advance)])]));
        }
        self.gap = Gap::default();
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
    /// displacement before it no longer matters: a move starts from the line,
    /// not from where the last glyph left the pen.
    fn position(&mut self, to: Move) {
        self.gap.moved = Some(match (self.gap.moved, to) {
            (_, Move::To(m)) => Move::To(m),
            (Some(Move::By(a, b)), Move::By(x, y)) => Move::By(a + x, b + y),
            (Some(Move::To(m)), Move::By(x, y)) => Move::To(Matrix::translate(x, y).concat(&m)),
            (None, by) => by,
        });
        self.gap.advance = 0.0;
    }

    /// The `T*` that `'` and `"` begin with.
    fn next_line(&mut self) {
        if self.gap.open {
            self.position(Move::By(0.0, -self.state.leading));
        } else {
            self.out.push(op("T*", vec![]));
        }
    }

    fn process(
        &mut self,
        context: &mut Context<'_>,
        ops: Vec<Operation>,
        source: ContentSource,
        forms: &[FormCall],
    ) -> Result<bool, EditError> {
        if forms.len() > 64 {
            return Err(EditError::Message("form nesting limit exceeded".into()));
        }
        let chain: Arc<[FormCall]> = Arc::from(forms);
        for (index, mut operation) in ops.into_iter().enumerate() {
            let provenance = Provenance {
                source,
                op: index,
                glyph: None,
                forms: Arc::clone(&chain),
            };
            if self.gap.open && !keeps_gap(&operation.operator) {
                self.flush_gap();
            }
            match operation.operator.as_slice() {
                b"q" => {
                    if self.stack.len() >= 1024 {
                        return Err(EditError::Message(
                            "graphics state nesting limit exceeded".into(),
                        ));
                    }
                    self.stack.push(self.state);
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
                b"w" => self.state.width = number(&operation, 0),
                b"j" => self.state.join = number(&operation, 0) as i64,
                b"M" => self.state.miter = number(&operation, 0),
                b"TL" => self.state.leading = number(&operation, 0),
                b"cs" | b"g" | b"rg" | b"k" | b"sc" => self.state.fill = None,
                b"CS" | b"G" | b"RG" | b"K" | b"SC" => self.state.stroke = None,
                b"scn" | b"SCN" => {
                    let stroke = operation.operator == b"SCN";
                    let record = match operation.operands.last().and_then(Object::as_name) {
                        Some(name) => {
                            let patterns =
                                context.doc.resolve_key(self.old_resources, b"Pattern")?;
                            self.patterns.push(PatternUse {
                                op: self.out.len(),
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
                }
                b"gs" => {
                    if let Some(name) = operation.operands.first().and_then(Object::as_name) {
                        let states = context.doc.resolve_key(self.old_resources, b"ExtGState")?;
                        if let Some(value) = states.as_dict().and_then(|d| d.get(name)).cloned() {
                            let state = context.doc.resolve_dict(&value)?.unwrap_or_default();
                            if let Some(width) = state.get_f64(b"LW") {
                                self.state.width = width;
                            }
                            if let Some(join) = state.get_i64(b"LJ") {
                                self.state.join = join;
                            }
                            if let Some(miter) = state.get_f64(b"ML") {
                                self.state.miter = miter;
                            }
                            let mask = context.doc.resolve_key(&state, b"SMask")?;
                            match mask.as_dict().filter(|mask| mask.get(b"G").is_some()) {
                                Some(mask) => {
                                    let mask = self.soft_mask(context, mask, &provenance)?;
                                    let mut state = state.clone();
                                    state.insert("SMask", mask);
                                    let built = self.resources.get(b"ExtGState").cloned();
                                    let fresh = fresh_name(&states, built.as_ref(), "RGS");
                                    self.keep("ExtGState", fresh.as_bytes(), Object::Dict(state));
                                    operation.operands = vec![Object::name(fresh.as_str())];
                                }
                                None => self.keep("ExtGState", name, value),
                            }
                        }
                    }
                }
                b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" => {
                    self.path.push(operation);
                    continue;
                }
                b"W" | b"W*" => {
                    self.clipping = true;
                    self.path.push(operation);
                    continue;
                }
                b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                    let stroke = matches!(
                        operation.operator.as_slice(),
                        b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*"
                    ) && !self.clipping;
                    let style =
                        stroke.then_some((self.state.width, self.state.join, self.state.miter));
                    let drop = operation.operator != b"n";
                    let path = std::mem::take(&mut self.path);
                    let (kept, removed) = path_redact::filter(
                        path,
                        self.state.ctm,
                        style,
                        if drop { context.rects } else { &[] },
                    );
                    self.clipping = false;
                    if !removed.is_empty() {
                        self.mark_removed();
                        context.count_paths(&removed);
                    }
                    if kept.is_empty() {
                        continue;
                    }
                    self.out.extend(kept);
                    let fill = !matches!(operation.operator.as_slice(), b"S" | b"s" | b"n");
                    self.use_patterns(fill, stroke);
                }
                b"BT" | b"ET" => {
                    // A text object's position starts and ends with it.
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
                            self.out.push(op("TL", vec![num(-y)]));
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
                    let strings = operation
                        .operands
                        .last()
                        .map(|value| {
                            value.as_array().map_or_else(
                                || value.as_string().is_some_and(|s| !s.as_bytes().is_empty()),
                                |array| {
                                    array.iter().any(|v| {
                                        v.as_string().is_some_and(|s| !s.as_bytes().is_empty())
                                    })
                                },
                            )
                        })
                        .unwrap_or(false);
                    let next_line = matches!(operation.operator.as_slice(), b"'" | b"\"");
                    let show = if strings {
                        Some(context.shows.get(&provenance).ok_or_else(|| {
                            EditError::Message(
                                "cannot safely redact text without glyph provenance".into(),
                            )
                        })?)
                    } else {
                        None
                    };
                    let removed =
                        show.is_some_and(|show| show.glyphs.iter().any(GlyphEdit::removed));
                    let kept = show.is_some_and(|show| show.glyphs.iter().any(|g| !g.removed()));
                    if let Some(show) = show {
                        self.text_removed |= removed;
                        self.text_kept |= kept;
                        self.text_clip |= show.clips;
                    }
                    if kept {
                        self.use_patterns(true, true);
                    }
                    if !removed && !self.gap.open {
                        self.out.push(operation);
                        continue;
                    }
                    if removed {
                        self.mark_removed();
                    }
                    if let Some(show) = show {
                        context.count_glyphs(show);
                    }
                    if operation.operator == b"\"" {
                        self.out.push(op("Tw", vec![num(number(&operation, 0))]));
                        self.out.push(op("Tc", vec![num(number(&operation, 1))]));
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
                    let empty = Show {
                        glyphs: Vec::new(),
                        clips: false,
                    };
                    // An operation that draws nothing only moves by its numbers.
                    self.rewrite_show(input, show.unwrap_or(&empty))?;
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
                        self.use_patterns(true, false);
                        Object::Reference(add_image(context.doc, image))
                    } else {
                        if stream.dict.get_name(b"Subtype") == Some(b"Image")
                            && context
                                .rects
                                .iter()
                                .any(|rect| image_redact::intersects(self.state.ctm, *rect))
                        {
                            return Err(EditError::Message(
                                "cannot safely redact image without decoded samples".into(),
                            ));
                        }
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
                    } else if context
                        .rects
                        .iter()
                        .any(|rect| image_redact::intersects(self.state.ctm, *rect))
                    {
                        return Err(EditError::Message(
                            "cannot safely redact inline image without decoded samples".into(),
                        ));
                    }
                    self.use_patterns(true, false);
                }
                b"sh" => {
                    if let Some(&region) = context.shadings.get(&provenance) {
                        self.mark_removed();
                        context.count_paths(&[region]);
                        continue;
                    }
                    if let Some(name) = operation.operands.first().and_then(Object::as_name) {
                        let shadings = context.doc.resolve_key(self.old_resources, b"Shading")?;
                        if let Some(value) = shadings.as_dict().and_then(|d| d.get(name)) {
                            self.keep("Shading", name, value.clone());
                        }
                    }
                }
                b"BDC" | b"DP" => {
                    if let Some(name) = operation.operands.get(1).and_then(Object::as_name) {
                        let old = context.doc.resolve_key(self.old_resources, b"Properties")?;
                        if let Some(value) = old.as_dict().and_then(|d| d.get(name)) {
                            let value = context.doc.resolve(value)?;
                            if value
                                .as_dict()
                                .is_some_and(|d| TEXT_KEYS.iter().any(|key| d.contains_key(key)))
                            {
                                operation.operands[1] = value;
                            } else if let Some(original) = old.as_dict().and_then(|d| d.get(name)) {
                                self.keep("Properties", name, original.clone());
                            }
                        }
                    }
                    if operation.operator == b"BDC" {
                        self.tags.push((self.out.len(), false));
                    }
                }
                b"BMC" => self.tags.push((self.out.len(), false)),
                b"EMC" => {
                    if let Some((start, true)) = self.tags.pop() {
                        // Replacement strings in marked content must not retain the
                        // removed text. Clone a named property before changing it.
                        if let Some(tag) = self.out.get_mut(start)
                            && let Some(properties) = tag.operands.get_mut(1)
                        {
                            let value = if let Some(name) = properties.as_name() {
                                let resources =
                                    context.doc.resolve_key(self.old_resources, b"Properties")?;
                                resources
                                    .as_dict()
                                    .and_then(|d| d.get(name))
                                    .cloned()
                                    .unwrap_or(Object::Null)
                            } else {
                                properties.clone()
                            };
                            let value = context.doc.resolve(&value)?;
                            if let Some(dict) = value.as_dict() {
                                context.clear_marked(source, dict)?;
                                let mut dict = dict.clone();
                                for key in TEXT_KEYS {
                                    dict.remove(key);
                                }
                                *properties = Object::Dict(dict);
                            }
                        }
                    }
                }
                _ => {}
            }
            self.out.push(operation);
        }
        Ok(self.removed)
    }

    /// Writes the kept part of one show operation as a `TJ`. Removed glyphs and
    /// the numbers between them join the open gap; the first kept glyph after a
    /// gap gets its move and one displacement.
    fn rewrite_show(&mut self, input: Vec<Object>, show: &Show) -> Result<(), EditError> {
        let mut array = Vec::new();
        for (element, item) in input.into_iter().enumerate() {
            let Some(string) = item.as_string() else {
                match item.as_f64() {
                    Some(value) if self.gap.open => self.gap.advance += value,
                    _ => array.push(item),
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
                    self.kept_text(&mut array, &bytes[start..offset]);
                }
                self.gap.open = true;
                self.gap.advance += glyph.adjustment;
                start = end;
            }
            if start < bytes.len() {
                self.kept_text(&mut array, &bytes[start..]);
            }
        }
        if !array.is_empty() {
            self.out.push(op("TJ", vec![Object::Array(array)]));
        }
        Ok(())
    }

    fn kept_text(&mut self, array: &mut Vec<Object>, bytes: &[u8]) {
        if self.gap.open {
            // The move goes out ahead of the `TJ` this array becomes.
            self.emit_move();
            let advance = settle(self.gap.advance, 1e3);
            if advance != 0.0 {
                array.push(num(advance));
            }
            self.gap = Gap::default();
        }
        array.push(Object::string(bytes.to_vec()));
    }

    /// Rewrites a form, or a soft mask's group, the way the page is rewritten.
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
            matrix.concat(&self.state.ctm),
            self.state.leading,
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
        nested.finish();
        let mut dict = stream.dict.clone();
        dict.remove(b"Filter");
        dict.remove(b"DecodeParms");
        dict.insert("Resources", nested.resources);
        let reference = context
            .doc
            .add(Stream::new(dict, write_content(&nested.out)));
        Ok((reference, removed))
    }

    /// The `/SMask` to write for the soft mask a `gs` sets: its group rewritten
    /// when something painted through it, else `/None`, which nothing showed.
    fn soft_mask(
        &mut self,
        context: &mut Context<'_>,
        mask: &Dict,
        gs: &Provenance,
    ) -> Result<Object, EditError> {
        if !context.masks.contains(gs) {
            return Ok(Object::name("None"));
        }
        let group = mask.get(b"G").cloned().unwrap_or(Object::Null);
        let Some(stream) = context.doc.resolve_stream(&group)? else {
            return Ok(Object::name("None"));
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
        Ok(Object::Dict(mask))
    }

    fn add_xobject(&mut self, value: Object, form: bool) -> String {
        let mut objects = self.take("XObject");
        let name = format!("{}{}", if form { "Fm" } else { "Im" }, objects.len() + 1);
        objects.insert(name.as_str(), value);
        self.resources.insert("XObject", objects);
        name
    }

    fn finish(&mut self) {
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

/// MuPDF's covered rule: the first rectangle that touches `area` decides, even
/// when a later one would completely contain it. The index of that rectangle
/// when it covers `area`.
pub(crate) fn covered(area: Rect, rects: &[Rect]) -> Option<usize> {
    let index = rects
        .iter()
        .position(|rect| !area.intersect(rect).is_empty())?;
    let rect = rects[index];
    (rect.x0 <= area.x0 && rect.y0 <= area.y0 && rect.x1 >= area.x1 && rect.y1 >= area.y1)
        .then_some(index)
}

/// Reads a reopened candidate's page the way a reader shows it, annotations
/// and hidden content included, and fails when anything but the redaction
/// fill still shows inside one of `rects` (in the `search` frame): a glyph,
/// image samples that were not blanked, an annotation (a widget too when
/// `widgets`), or pattern or shading content that cannot be cut.
pub(crate) fn verify(
    doc: &Document,
    index: usize,
    rects: &[Rect],
    widgets: bool,
) -> Result<(), EditError> {
    let page = doc.page(index)?;
    let inverse = unrotated_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    let rects = rects
        .iter()
        .map(|r| r.transform(&inverse))
        .collect::<Vec<_>>();
    let annots = doc.resolve_key(&page.dict, b"Annots")?;
    for annot in annots.as_array().unwrap_or(&[]) {
        let Some(dict) = doc.resolve_dict(annot)? else {
            continue;
        };
        if (widgets || dict.get_name(b"Subtype") != Some(b"Widget"))
            && pdf_interp::annotation_area(doc, &page, &dict)?
                .is_some_and(|area| rects.iter().any(|rect| meets(area, *rect)))
        {
            return Err(left("an annotation"));
        }
    }
    let mut checker = Checker {
        rects: &rects,
        widgets,
        clips: Clips::new(page.crop_box()),
        replayed: HashSet::new(),
        problem: None,
    };
    let transform = pdf_interp::page_transform(&page)
        .invert()
        .ok_or_else(|| EditError::Message("page has a singular transform".into()))?;
    pdf_interp::run_page(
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
    rects: &'a [Rect],
    widgets: bool,
    clips: Clips,
    replayed: HashSet<u64>,
    problem: Option<EditError>,
}

impl Checker<'_> {
    fn report(&mut self, problem: EditError) {
        self.problem.get_or_insert(problem);
    }

    fn hit(&self, area: Rect) -> bool {
        self.rects.iter().any(|rect| meets(area, *rect))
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
            match uncut(area, &brush.paint, self.rects) {
                Ok(Some(what)) => self.report(left(what)),
                Ok(None) => {}
                Err(error) => self.report(error.into()),
            }
        }
    }

    fn image(&mut self, image: &PdfImage, ctm: Matrix) {
        match image_redact::residue(image, ctm, self.rects) {
            Ok(true) => self.report(left("image content")),
            Ok(false) => {}
            Err(error) => self.report(error),
        }
    }
}

impl Device for Checker<'_> {
    fn fill_path(&mut self, path: &Path, event: &FillEvent<'_>) {
        self.paint(path.bounds(&event.ctm), &event.brush);
    }

    fn stroke_path(&mut self, path: &Path, event: &StrokeEvent<'_>) {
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
        if run
            .glyphs
            .iter()
            .any(|glyph| self.hit(glyph_area(run, glyph)))
        {
            self.report(left("text"));
        }
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
        let area = shading_area(event, self.clips.current());
        if self.hit(area) && (covered(area, self.rects).is_some() || image_like(event.shading)) {
            self.report(left("a shading"));
        }
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.mask(event.soft_mask);
        self.image(event.image, event.ctm);
    }

    fn fill_image_mask(&mut self, event: &ImageMaskEvent<'_>) {
        self.mask(event.brush.soft_mask);
        self.image(event.image, event.ctm);
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn begin_annotation(&mut self, event: &AnnotationEvent<'_>) {
        if (self.widgets || event.subtype.as_bytes() != b"Widget") && self.hit(event.rect) {
            self.report(left("an annotation"));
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
        for _ in 0..128 {
            let Some(id) = parent else {
                break;
            };
            if !parents.insert(id) {
                parent = None;
                break;
            }
            parent = doc.get(id)?.as_dict().and_then(|d| d.get_ref(b"Parent"));
        }
        if parent.is_some() {
            return Err(EditError::Message(
                "page parent nesting limit exceeded".into(),
            ));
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
