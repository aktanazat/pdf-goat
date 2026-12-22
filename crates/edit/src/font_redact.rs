//! Fonts after a redaction: what a font still says about glyphs only removed text used.
//!
//! After the rewrite the document is read once more the way a reader shows it: page content,
//! every appearance state of every annotation whatever its flags, Type 3 glyph procedures,
//! tiling patterns and soft masks. That gives the codes, CIDs and glyphs each font still shows
//! and the show operations that show them. Only pages that can reach a font that lost glyphs
//! (or shares a record with one) are read, and only such a page that cannot be read fails the
//! command.
//!
//! A font that lost glyphs and is a record of what the document showed (its name is tagged as
//! a subset, `ABCDEF+`, or its program, procedures or differences hold nothing the document did
//! not show or build a shown glyph from) is renumbered. Its program is rebuilt around the
//! glyphs still shown, numbered anew in an order that depends only on what they are; its codes
//! become 1, 2, … in the same order (a simple font's code 32, the one word spacing applies to,
//! stays 32); every show operation that uses it is rewritten to the new codes; and its tables
//! (ToUnicode, widths, encoding differences, CharSet, CIDSet, CIDToGIDMap, bounding box) are
//! written anew for exactly those codes, under a new subset tag. Nothing of the removed glyphs,
//! their number or where they sat is left.
//!
//! A font shown where its codes cannot be rewritten (by an operation that also shows another
//! font, or from a stream that is not an object of its own), whose CMap gives code 32 a single
//! byte, or whose program cannot be read, keeps its numbering: it loses what it records about
//! the codes, CIDs and glyphs only removed text used, and the receipt says it kept its numbering.
//! A font without an embedded program keeps the codes its encoding gives, which a reader needs
//! as they are to find its glyphs, and loses the same records. A full font, with glyphs the
//! document never showed, says nothing about the removed text and stays as it is; so do the
//! fonts of an interactive form's default resources, which a viewer uses for any text typed
//! into a field.
//!
//! Every glyph the document still shows is then checked to keep its outline and its place, from
//! the one reading, so no page is read twice: each code the read pages showed must draw, in its
//! font as rewritten, the outline it drew (a Type 3 glyph, the same procedure) and move the pen
//! as far, and each show operation of a renumbered font must hold the new numbers of the codes
//! it showed, in order. Where glyphs sit follows from those widths and the unchanged text
//! state, so what each page shows is unchanged.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};

use pdf_core::{
    Dict, Document, Name, ObjRef, Object, Operation, Page, Stream, parse_content, write_content,
};
use pdf_font::{BaseEncoding, Encoding, Font, FontKind, Selection, ToUnicodeMap};
use pdf_interp::{
    Brush, ContentSource, Device, FillEvent, FontSubtype, GlyphPos, GroupEvent, ImageNeed,
    ImagePlacement, InterpError, Interpreter, Paint, Path, PathEl, RunOptions, ShadingEvent,
    SoftMask, StrokeEvent, TextRun, UnreadEvent, Unreadable,
};

use crate::EditError;

/// Codes, CIDs and glyph ids shown with a font; glyph ids are the font program's.
#[derive(Clone, Debug, Default)]
pub(crate) struct Glyphs {
    pub(crate) codes: BTreeSet<u32>,
    pub(crate) cids: BTreeSet<u32>,
    pub(crate) gids: BTreeSet<u32>,
}

impl Glyphs {
    pub(crate) fn add(&mut self, other: &Glyphs) {
        self.codes.extend(&other.codes);
        self.cids.extend(&other.cids);
        self.gids.extend(&other.gids);
    }

    fn without(&self, other: &Glyphs) -> Glyphs {
        Glyphs {
            codes: self.codes.difference(&other.codes).copied().collect(),
            cids: self.cids.difference(&other.cids).copied().collect(),
            gids: self.gids.difference(&other.gids).copied().collect(),
        }
    }

    fn is_empty(&self) -> bool {
        self.codes.is_empty() && self.cids.is_empty() && self.gids.is_empty()
    }
}

/// What one code of a font stands for where the document shows it.
#[derive(Clone, Debug)]
struct Code {
    cid: u32,
    /// Its length in bytes.
    len: u8,
    /// The glyph of the font's program it draws.
    glyph: Option<u16>,
    text: String,
    /// The width it moved the pen by, in thousandths of the font size.
    width: f64,
    /// The outline it drew, hashed: for a Type 3 glyph, the procedure it ran.
    outline: u64,
}

/// What the document shows with one font.
#[derive(Default)]
struct Shown {
    glyphs: Glyphs,
    codes: BTreeMap<u32, Code>,
    /// Word spacing (`Tw`) was in force where the font showed text.
    word_spacing: bool,
}

/// A show operation: the content stream it is in and its index there.
type ShowAt = (ObjRef, usize);

/// One show operation's glyphs: the font it shows them in, and each code by its place.
struct Show {
    font: ObjRef,
    codes: BTreeMap<u32, (GlyphPos, u32)>,
}

/// What the document shows, read with every font as it stands.
#[derive(Default)]
struct Reading {
    fonts: HashMap<ObjRef, Shown>,
    shows: HashMap<ShowAt, Show>,
    /// Fonts shown where their codes cannot be rewritten: from a stream that is not an object
    /// of its own, or by an operation that shows another font elsewhere.
    fixed: HashSet<ObjRef>,
}

/// Reads what fonts show while the interpreter runs. A soft mask or tiling pattern shows the
/// same glyphs wherever it is painted, so each runs once.
struct Usage<'r> {
    reading: &'r mut Reading,
    /// The page's content streams, by part.
    contents: &'r [Option<ObjRef>],
    /// Outline hashes by font and glyph.
    outlines: HashMap<(u64, u32), u64>,
    replayed: HashSet<u64>,
    patterns: HashSet<ObjRef>,
    error: Option<InterpError>,
}

/// A coordinate to the 64th of a unit, so equal outlines hash equal.
fn quantized(value: f64) -> i64 {
    (value * 64.0).round() as i64
}

/// The outline glyph `gid` of `font` draws, hashed: for a Type 3 font, the procedure it runs.
fn outline_of(font: &pdf_interp::PdfFont, gid: u32) -> u64 {
    let mut hasher = DefaultHasher::new();
    if font.subtype() == FontSubtype::Type3 {
        font.type3_procedure(gid).hash(&mut hasher);
    } else if let Some(path) = font.glyph_path(gid) {
        let scale = pdf_core::Matrix::scale(65536.0 / 64.0, 65536.0 / 64.0);
        hash_path(&path, &scale, &mut hasher);
    }
    hasher.finish()
}

fn hash_path(path: &Path, matrix: &pdf_core::Matrix, hasher: &mut DefaultHasher) {
    for element in path.elements() {
        let points: &[pdf_core::Point] = match element {
            PathEl::MoveTo(p) | PathEl::LineTo(p) => std::slice::from_ref(p),
            PathEl::CurveTo(a, b, c) => &[*a, *b, *c],
            PathEl::Close => &[],
        };
        std::mem::discriminant(element).hash(hasher);
        for point in points {
            let point = point.transform(matrix);
            quantized(point.x).hash(hasher);
            quantized(point.y).hash(hasher);
        }
    }
}

impl Usage<'_> {
    fn brush(&mut self, brush: &Brush<'_>) {
        self.mask(brush.soft_mask);
        if let Paint::Tiling(tile) = brush.paint
            && self.patterns.insert(tile.pattern)
            && let Err(error) = tile.run_cell(self)
        {
            self.error.get_or_insert(error);
        }
    }

    fn mask(&mut self, mask: Option<&SoftMask<'_>>) {
        if let Some(mask) = mask
            && self.replayed.insert(mask.key)
            && let Err(error) = mask.run(self)
        {
            self.error.get_or_insert(error);
        }
    }

    /// The content stream object a show operation is in.
    fn stream(&self, source: &ContentSource) -> Option<ObjRef> {
        let id = match *source {
            ContentSource::Page { part } => self.contents.get(part).copied().flatten()?,
            ContentSource::Form(id) | ContentSource::Pattern(id) | ContentSource::CharProc(id) => {
                id
            }
            ContentSource::Appearance { stream, .. } => stream,
        };
        (id.num != 0).then_some(id)
    }
}

impl Device for Usage<'_> {
    /// Content that cannot be read may show glyphs this reading would miss; an image or a
    /// shading shows none.
    fn unread(&mut self, event: &UnreadEvent<'_>) {
        if matches!(event.what, Unreadable::Image | Unreadable::Shading) {
            return;
        }
        self.error
            .get_or_insert_with(|| InterpError::Pdf(pdf_core::Error::Invalid(event.to_string())));
    }

    fn fill_path(&mut self, _path: &Path, event: &FillEvent<'_>) {
        self.brush(&event.brush);
    }

    fn stroke_path(&mut self, _path: &Path, event: &StrokeEvent<'_>) {
        self.brush(&event.brush);
    }

    fn text(&mut self, run: &TextRun<'_>) {
        for brush in [run.fill, run.stroke].into_iter().flatten() {
            self.brush(&brush);
        }
        let Some(font) = run.font.object() else {
            return;
        };
        let at = self.stream(&run.source.source);
        let shown = self.reading.fonts.entry(font).or_default();
        shown.word_spacing |= run.word_spacing != 0.0;
        for glyph in run.glyphs {
            shown.glyphs.codes.insert(glyph.code);
            shown.glyphs.cids.insert(glyph.cid);
            let program = run.font.program_glyph(glyph.gid);
            if let Some(program) = program {
                shown.glyphs.gids.insert(u32::from(program));
            }
            let outline = *self
                .outlines
                .entry((run.font.id(), glyph.gid))
                .or_insert_with(|| outline_of(run.font, glyph.gid));
            shown.codes.entry(glyph.code).or_insert_with(|| Code {
                cid: glyph.cid,
                len: glyph.pos.byte_len,
                glyph: program,
                text: glyph.unicode.to_string(),
                width: thousandths(glyph.width),
                outline,
            });
        }
        let Some(stream) = at else {
            self.reading.fixed.insert(font);
            return;
        };
        let show = self
            .reading
            .shows
            .entry((stream, run.source.op))
            .or_insert_with(|| Show {
                font,
                codes: BTreeMap::new(),
            });
        if show.font != font {
            let other = show.font;
            self.reading.fixed.extend([font, other]);
        }
        for glyph in run.glyphs {
            show.codes.insert(glyph.pos.index, (glyph.pos, glyph.code));
        }
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
    }

    /// An image shows no glyphs itself; the mask or the paint it is drawn through may.
    fn wants_image(&mut self, placement: &ImagePlacement<'_>) -> ImageNeed {
        match &placement.stencil {
            Some(brush) => self.brush(brush),
            None => self.mask(placement.soft_mask),
        }
        ImageNeed::Nothing
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn wants_type3_procs(&self) -> bool {
        true
    }
}

/// A width in thousandths of the font size, to the thousandth.
fn thousandths(width: f64) -> f64 {
    (width * 1_000_000.0).round() / 1000.0
}

/// The content streams of `page` by part, as the interpreter numbers them.
fn content_streams(doc: &Document, page: &Page) -> Result<Vec<Option<ObjRef>>, EditError> {
    let contents = page.dict.get(b"Contents").cloned().unwrap_or(Object::Null);
    Ok(match doc.resolve(&contents)? {
        Object::Array(items) => items.iter().map(Object::as_reference).collect(),
        Object::Null => Vec::new(),
        _ => vec![contents.as_reference()],
    })
}

/// Every appearance stream of every annotation on `page`: each of `/N`, `/R` and `/D`, every
/// state of each.
fn appearances(doc: &Document, page: &Page) -> Result<Vec<(ObjRef, ObjRef)>, EditError> {
    let mut out = Vec::new();
    let annots = doc.resolve_key(&page.dict, b"Annots")?;
    for item in annots.as_array().unwrap_or(&[]) {
        let Some(annot) = item.as_reference() else {
            continue;
        };
        let Some(dict) = doc.resolve_dict(item)? else {
            continue;
        };
        let ap = doc.resolve_key(&dict, b"AP")?;
        let Some(ap) = ap.as_dict() else {
            continue;
        };
        for key in [b"N".as_slice(), b"R", b"D"] {
            let Some(value) = ap.get(key) else {
                continue;
            };
            if let Some(stream) = value.as_reference()
                && doc.resolve_stream(value)?.is_some()
            {
                out.push((annot, stream));
                continue;
            }
            if let Some(states) = doc.resolve_dict(value)? {
                for (_, state) in states.iter() {
                    if let Some(stream) = state.as_reference()
                        && doc.resolve_stream(state)?.is_some()
                    {
                        out.push((annot, stream));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Reads pages `pages` for what their fonts show. A page that cannot be read fails, naming it.
fn read(doc: &Document, pages: &[usize]) -> Result<Reading, EditError> {
    let interpreter = Interpreter::new();
    let options = RunOptions {
        include_hidden_content: true,
        ..RunOptions::default()
    };
    let mut reading = Reading::default();
    for &index in pages {
        let page = doc.page(index)?;
        let contents = content_streams(doc, &page)?;
        let shown = appearances(doc, &page)?;
        let mut usage = Usage {
            reading: &mut reading,
            contents: &contents,
            outlines: HashMap::new(),
            replayed: HashSet::new(),
            patterns: HashSet::new(),
            error: None,
        };
        let mut result = interpreter.run_page_contents(doc, &page, &mut usage, &options);
        for &(annot, stream) in &shown {
            if result.is_err() {
                break;
            }
            result =
                interpreter.run_appearance_stream(doc, &page, annot, stream, &mut usage, &options);
        }
        if let Some(error) = result.err().or(usage.error.take()) {
            return Err(EditError::Message(format!(
                "cannot read page {} to find which glyphs its fonts still show ({error}); nothing was written",
                index + 1
            )));
        }
    }
    Ok(reading)
}

/// Whether anything page `page` shows can use one of `fonts`: its resources, the resources of
/// the forms, patterns, soft masks and Type 3 fonts they lead to, and its annotations'
/// appearances.
fn reaches(doc: &Document, page: &Page, fonts: &HashSet<ObjRef>) -> Result<bool, EditError> {
    let mut queue: Vec<Object> = vec![Object::Dict(page.resources.clone())];
    for (_, stream) in appearances(doc, page)? {
        queue.push(Object::Reference(stream));
    }
    let mut seen: HashSet<ObjRef> = HashSet::new();
    while let Some(item) = queue.pop() {
        if let Some(id) = item.as_reference()
            && !seen.insert(id)
        {
            continue;
        }
        let object = doc.resolve(&item)?;
        let resources = match &object {
            Object::Stream(stream) => doc.resolve_key(&stream.dict, b"Resources")?,
            Object::Dict(dict) if dict.get_name(b"Type") == Some(b"Font") => {
                // A Type 3 font's procedures use its own resources.
                queue.push(dict.get(b"Resources").cloned().unwrap_or(Object::Null));
                continue;
            }
            Object::Dict(_) => object.clone(),
            _ => continue,
        };
        let Some(resources) = resources.as_dict() else {
            continue;
        };
        let font_map = doc.resolve_key(resources, b"Font")?;
        for (_, value) in font_map.as_dict().into_iter().flat_map(Dict::iter) {
            if let Some(id) = value.as_reference() {
                if fonts.contains(&id) {
                    return Ok(true);
                }
                queue.push(value.clone());
            }
        }
        for key in [b"XObject".as_slice(), b"Pattern"] {
            let map = doc.resolve_key(resources, key)?;
            queue.extend(
                map.as_dict()
                    .into_iter()
                    .flat_map(Dict::iter)
                    .map(|(_, value)| value.clone()),
            );
        }
        let states = doc.resolve_key(resources, b"ExtGState")?;
        for (_, state) in states.as_dict().into_iter().flat_map(Dict::iter) {
            let Some(state) = doc.resolve_dict(state)? else {
                continue;
            };
            if let Some(font) = doc
                .resolve_key(&state, b"Font")?
                .as_array()
                .and_then(|font| font.first())
                .and_then(Object::as_reference)
            {
                if fonts.contains(&font) {
                    return Ok(true);
                }
                queue.push(Object::Reference(font));
            }
            if let Some(mask) = doc.resolve_key(&state, b"SMask")?.as_dict()
                && let Some(group) = mask.get(b"G")
            {
                queue.push(group.clone());
            }
        }
    }
    Ok(false)
}

/// Writes every font dictionary that sits directly in a resource dictionary's `/Font` or a
/// graphics state's `/Font` as an object of its own, so what each font shows can be told
/// apart from what another shows.
pub(crate) fn materialize_fonts(doc: &mut Document) -> Result<(), EditError> {
    fn visit(object: &mut Object, out: &mut Vec<Dict>) -> bool {
        let mut changed = false;
        match object {
            Object::Dict(dict) => changed |= visit_dict(dict, out),
            Object::Array(items) => {
                for item in items {
                    changed |= visit(item, out);
                }
            }
            Object::Stream(stream) => changed |= visit_dict(&mut stream.dict, out),
            _ => {}
        }
        changed
    }
    fn visit_dict(dict: &mut Dict, out: &mut Vec<Dict>) -> bool {
        let mut changed = false;
        if let Some(Object::Dict(fonts)) = dict.get_mut(b"Font") {
            for (_, value) in fonts.iter_mut() {
                if let Object::Dict(font) = value {
                    out.push(font.clone());
                    *value = Object::Null;
                    changed = true;
                }
            }
        }
        if let Some(Object::Array(state)) = dict.get_mut(b"Font")
            && let Some(Object::Dict(font)) = state.first_mut()
        {
            out.push(font.clone());
            state[0] = Object::Null;
            changed = true;
        }
        for (_, value) in dict.iter_mut() {
            changed |= visit(value, out);
        }
        changed
    }
    /// Puts the fonts `refs` gives, in the order `visit` took them, back as references.
    fn place(object: &mut Object, refs: &mut std::vec::IntoIter<ObjRef>) {
        match object {
            Object::Dict(dict) => place_dict(dict, refs),
            Object::Array(items) => {
                for item in items {
                    place(item, refs);
                }
            }
            Object::Stream(stream) => place_dict(&mut stream.dict, refs),
            _ => {}
        }
    }
    fn place_dict(dict: &mut Dict, refs: &mut std::vec::IntoIter<ObjRef>) {
        if let Some(Object::Dict(fonts)) = dict.get_mut(b"Font") {
            for (_, value) in fonts.iter_mut() {
                if matches!(value, Object::Null)
                    && let Some(id) = refs.next()
                {
                    *value = Object::Reference(id);
                }
            }
        }
        if let Some(Object::Array(state)) = dict.get_mut(b"Font")
            && matches!(state.first(), Some(Object::Null))
            && let Some(id) = refs.next()
        {
            state[0] = Object::Reference(id);
        }
        for (_, value) in dict.iter_mut() {
            place(value, refs);
        }
    }
    for id in doc.object_ids() {
        let mut object = doc.get(id)?.clone();
        let mut fonts = Vec::new();
        if !visit(&mut object, &mut fonts) {
            continue;
        }
        let refs: Vec<ObjRef> = fonts.into_iter().map(|font| doc.add(font)).collect();
        place(&mut object, &mut refs.into_iter());
        doc.set(id, object);
    }
    Ok(())
}

/// A kind of glyph record a font keeps, in the order they are pruned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Table {
    ToUnicode,
    /// Before `Program`: it reads glyph names and the built-in encoding from the program.
    CharSet,
    Program,
    CidSet,
    /// `/W` and `/W2` of a CIDFont.
    Metrics,
    Widths,
    CharProcs,
    /// Last: the records above read glyph names through it.
    Differences,
}

/// Where a record lives: an object any number of fonts can name, or the font's own
/// dictionary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Object(ObjRef),
    Font(ObjRef),
}

/// A font dictionary and its parts, as they were before anything changed.
struct Parts {
    font: Dict,
    /// A Type 0 font's CIDFont, and its object when it has one.
    descendant: Option<(Option<ObjRef>, Dict)>,
    /// The font descriptor, and its object when it has one.
    descriptor: Option<(Option<ObjRef>, Dict)>,
    subset: bool,
}

fn font_parts(doc: &Document, font: ObjRef) -> Result<Option<Parts>, EditError> {
    let Some(dict) = doc.resolve_dict(&Object::Reference(font))? else {
        return Ok(None);
    };
    let descendant = if dict.get_name(b"Subtype") == Some(b"Type0") {
        let first = doc
            .resolve_key(&dict, b"DescendantFonts")?
            .as_array()
            .and_then(|items| items.first().cloned());
        match first {
            Some(first) => doc
                .resolve_dict(&first)?
                .map(|descendant| (first.as_reference(), descendant)),
            None => None,
        }
    } else {
        None
    };
    let holder = descendant
        .as_ref()
        .map_or(&dict, |(_, descendant)| descendant);
    let descriptor = match holder.get(b"FontDescriptor") {
        Some(value) => doc
            .resolve_dict(value)?
            .map(|descriptor| (value.as_reference(), descriptor)),
        None => None,
    };
    let subset = tag_len(
        holder
            .get_name(b"BaseFont")
            .or_else(|| dict.get_name(b"BaseFont"))
            .unwrap_or_default(),
    ) > 0;
    Ok(Some(Parts {
        font: dict,
        descendant,
        descriptor,
        subset,
    }))
}

/// Whether two fonts turn the same codes into the same glyphs: the same kind of font with the
/// same encoding, and for a Type 0 font the same CID to glyph map.
fn same_codes(a: &Parts, b: &Parts) -> bool {
    let cid_map = |parts: &Parts| {
        parts
            .descendant
            .as_ref()
            .and_then(|(_, descendant)| descendant.get(b"CIDToGIDMap").cloned())
    };
    a.font.get(b"Subtype") == b.font.get(b"Subtype")
        && a.font.get(b"Encoding") == b.font.get(b"Encoding")
        && cid_map(a) == cid_map(b)
}

/// The length of a subset tag (`ABCDEF+`) `name` starts with: 7, or 0 without one.
fn tag_len(name: &[u8]) -> usize {
    if name.len() > 7 && name[6] == b'+' && name[..6].iter().all(u8::is_ascii_uppercase) {
        7
    } else {
        0
    }
}

impl Parts {
    /// The records font `id` keeps, and where.
    fn records(&self, id: ObjRef) -> Vec<(Table, Place)> {
        let place = |at: Option<ObjRef>| at.map_or(Place::Font(id), Place::Object);
        let mut out = Vec::new();
        if let Some(stream) = self.font.get(b"ToUnicode").and_then(Object::as_reference) {
            out.push((Table::ToUnicode, Place::Object(stream)));
        }
        if let Some((at, descriptor)) = &self.descriptor {
            if let Some((_, stream)) = self.program() {
                out.push((Table::Program, Place::Object(stream)));
            }
            if let Some(stream) = descriptor.get(b"CIDSet").and_then(Object::as_reference) {
                out.push((Table::CidSet, Place::Object(stream)));
            }
            // `/CharSet` belongs to simple fonts, whose descriptor the font names directly.
            if self.descendant.is_none() && descriptor.get(b"CharSet").is_some() {
                out.push((Table::CharSet, place(*at)));
            }
        }
        match &self.descendant {
            Some((at, _)) => out.push((Table::Metrics, place(*at))),
            None => {
                for (table, key) in [
                    (Table::Widths, b"Widths".as_slice()),
                    (Table::CharProcs, b"CharProcs"),
                    (Table::Differences, b"Encoding"),
                ] {
                    if let Some(value) = self.font.get(key)
                        && value.as_name().is_none()
                    {
                        out.push((table, place(value.as_reference())));
                    }
                }
            }
        }
        out
    }

    /// The descriptor key of the font's embedded program and its stream.
    fn program(&self) -> Option<(&'static str, ObjRef)> {
        let (_, descriptor) = self.descriptor.as_ref()?;
        ["FontFile", "FontFile2", "FontFile3"]
            .into_iter()
            .find_map(|key| {
                descriptor
                    .get(key.as_bytes())
                    .and_then(Object::as_reference)
                    .map(|stream| (key, stream))
            })
    }
}

/// Every font object in the document.
fn all_fonts(doc: &Document) -> Result<Vec<ObjRef>, EditError> {
    let mut fonts = Vec::new();
    for id in doc.object_ids() {
        let object = doc.get(id)?;
        if let Some(dict) = object.as_dict()
            && dict.get_name(b"Type") == Some(b"Font")
            && dict.get_name(b"Subtype") != Some(b"CIDFontType0")
            && dict.get_name(b"Subtype") != Some(b"CIDFontType2")
        {
            fonts.push(id);
        }
    }
    Ok(fonts)
}

/// The fonts of the interactive form's default resources.
fn form_fonts(doc: &Document) -> Result<HashSet<ObjRef>, EditError> {
    let catalog = doc.catalog()?;
    let form = doc.resolve_key(&catalog, b"AcroForm")?;
    let Some(form) = form.as_dict() else {
        return Ok(HashSet::new());
    };
    let resources = doc.resolve_key(form, b"DR")?;
    let Some(resources) = resources.as_dict() else {
        return Ok(HashSet::new());
    };
    let fonts = doc.resolve_key(resources, b"Font")?;
    Ok(fonts
        .as_dict()
        .into_iter()
        .flat_map(Dict::iter)
        .map(|(_, value)| value)
        .filter_map(Object::as_reference)
        .collect())
}

/// Drops from the fonts in `removed` (the glyphs a redaction removed, by font object) what
/// they say about the codes, CIDs and glyphs nothing in the document shows any more,
/// renumbering the fonts that record what the document shows. Returns what the receipt says
/// about fonts that kept their numbering.
pub(crate) fn forget(
    doc: &mut Document,
    removed: &HashMap<ObjRef, Glyphs>,
) -> Result<Vec<String>, EditError> {
    if removed.is_empty() {
        return Ok(Vec::new());
    }
    // Fonts named only by a resource entry, without `/Type /Font`, are fonts too.
    let mut fonts: BTreeSet<ObjRef> = all_fonts(doc)?.into_iter().collect();
    fonts.extend(removed.keys().copied());
    let mut parts: HashMap<ObjRef, Parts> = HashMap::new();
    let mut users: BTreeMap<(Table, Place), Vec<ObjRef>> = BTreeMap::new();
    for font in fonts {
        let Some(font_parts) = font_parts(doc, font)? else {
            continue;
        };
        for record in font_parts.records(font) {
            users.entry(record).or_default().push(font);
        }
        parts.insert(font, font_parts);
    }
    // The fonts whose use matters: those that lost glyphs and those sharing a record with one.
    let mut interest: HashSet<ObjRef> = removed.keys().copied().collect();
    for fonts in users.values() {
        if fonts.iter().any(|font| removed.contains_key(font)) {
            interest.extend(fonts.iter().copied());
        }
    }
    let mut pages = Vec::new();
    for index in 0..doc.page_count()? {
        if reaches(doc, &doc.page(index)?, &interest)? {
            pages.push(index);
        }
    }
    let reading = read(doc, &pages)?;
    let pinned = form_fonts(doc)?;
    let none = Shown::default();

    let mut warnings = Vec::new();
    let mut plans: HashMap<ObjRef, Plan> = HashMap::new();
    for (&font, lost) in removed {
        if pinned.contains(&font) {
            continue;
        }
        let Some(font_parts) = parts.get(&font) else {
            continue;
        };
        let shown = reading.fonts.get(&font).unwrap_or(&none);
        let mut before = shown.glyphs.clone();
        before.add(lost);
        let name = || {
            font_parts
                .descendant
                .as_ref()
                .and_then(|(_, d)| d.get_name(b"BaseFont"))
                .or_else(|| font_parts.font.get_name(b"BaseFont"))
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .unwrap_or_else(|| format!("object {}", font.num))
        };
        if !records_use(doc, font_parts, &before)? {
            if font_parts.program().is_none()
                && font_parts.font.get_name(b"Subtype") != Some(b"Type3")
            {
                warnings.push(format!(
                    "Font {} has no embedded program, so it keeps its codes, which a reader needs to find its glyphs: what it recorded about the removed text is gone.",
                    name()
                ));
            }
            continue;
        }
        match renumber(doc, font, font_parts, shown, reading.fixed.contains(&font))? {
            Renumbering::Done(plan) => {
                plans.insert(font, plan);
            }
            Renumbering::Kept(reason) => {
                warnings.push(format!(
                    "Font {} keeps its glyph numbering ({reason}): what it recorded about the removed text is gone, but gaps in its numbering can show where removed characters were.",
                    name()
                ));
            }
        }
    }
    rewrite_shows(doc, &reading.shows, &plans)?;

    // Fonts that share an embedded program and read codes the same way: what leaves the
    // program leaves each one's records too, the copies of a font dictionary a producer
    // writes per page among them.
    let mut peers: HashMap<ObjRef, BTreeSet<ObjRef>> = HashMap::new();
    for (&(table, _), fonts) in &users {
        if table != Table::Program {
            continue;
        }
        for &font in fonts {
            peers.entry(font).or_default().extend(
                fonts
                    .iter()
                    .copied()
                    .filter(|&peer| same_codes(&parts[&font], &parts[&peer])),
            );
        }
    }

    // The records fonts that kept their numbering, and fonts sharing records with renumbered
    // ones, still name.
    for (&(table, place), named_by) in &users {
        let mut fonts: BTreeSet<ObjRef> = named_by.iter().copied().collect();
        for font in named_by {
            fonts.extend(peers.get(font).into_iter().flatten().copied());
        }
        if !fonts
            .iter()
            .any(|font| removed.contains_key(font) || plans.contains_key(font))
            || fonts.iter().any(|font| pinned.contains(font))
        {
            continue;
        }
        let remaining: Vec<ObjRef> = named_by
            .iter()
            .copied()
            .filter(|font| !plans.contains_key(font))
            .collect();
        if remaining.is_empty() {
            // Only renumbered fonts named it: nothing does now.
            continue;
        }
        // What the fonts naming the record showed before, and what only removed text, or a
        // font that left the record, showed.
        let (mut before, mut still, mut gone) =
            (Glyphs::default(), Glyphs::default(), Glyphs::default());
        for font in &fonts {
            let shown = &reading.fonts.get(font).unwrap_or(&none).glyphs;
            before.add(shown);
            if plans.contains_key(font) {
                gone.add(shown);
            } else {
                still.add(shown);
            }
            if let Some(removed) = removed.get(font) {
                before.add(removed);
                gone.add(removed);
            }
        }
        let unused = gone.without(&still);
        if unused.is_empty() {
            continue;
        }
        let subset = remaining.iter().all(|font| parts[font].subset);
        match (table, place) {
            (Table::ToUnicode, Place::Object(id)) => {
                forget_to_unicode(doc, id, subset, &before, &unused)?;
            }
            (Table::Program, Place::Object(id)) => {
                forget_program(doc, id, subset, &before, &still)?;
            }
            (Table::CidSet, Place::Object(id)) => {
                forget_cid_set(doc, id, subset, &before, &unused)?;
            }
            (Table::ToUnicode | Table::Program | Table::CidSet, Place::Font(_)) => {}
            (Table::CharSet, _) => {
                forget_char_set(doc, place, &remaining, &parts, subset, &before, &unused)?;
            }
            (Table::Metrics, _) => forget_metrics(doc, place, subset, &before, &unused)?,
            (Table::Widths, _) => {
                forget_widths(doc, place, &remaining, &parts, subset, &before, &unused)?;
            }
            (Table::CharProcs, _) => {
                forget_char_procs(doc, place, &remaining, &parts, &before, &unused)?;
                for &font in &remaining {
                    if let Some(mut font_dict) = doc.resolve_dict(&Object::Reference(font))?
                        && keep_used_resources(doc, &mut font_dict)?
                    {
                        doc.set(font, font_dict);
                    }
                }
            }
            (Table::Differences, _) => forget_differences(doc, place, subset, &before, &unused)?,
        }
    }

    unchanged(doc, &reading, &plans)?;
    Ok(warnings)
}

/// Every glyph the reading saw keeps its outline and its place, checked font by font (see the
/// module documentation): fails, naming the font, when one would not.
fn unchanged(
    doc: &Document,
    reading: &Reading,
    plans: &HashMap<ObjRef, Plan>,
) -> Result<(), EditError> {
    let changes = |font: ObjRef| {
        EditError::Message(format!(
            "rewriting the fonts that lost glyphs would change the glyphs font object {} shows; nothing was written",
            font.num
        ))
    };
    let mut loaded: HashMap<ObjRef, pdf_interp::PdfFont> = HashMap::new();
    for (&font, shown) in &reading.fonts {
        let now = pdf_interp::PdfFont::load(doc, &Object::Reference(font))?;
        let plan = plans.get(&font);
        for (&code, before) in &shown.codes {
            let (code, len) = match plan {
                Some(plan) => (
                    plan.codes
                        .get(&code)
                        .copied()
                        .ok_or_else(|| changes(font))?,
                    if plan.two_bytes { 2 } else { 1 },
                ),
                None => (code, before.len),
            };
            let same = now.code_glyph(code, len).is_some_and(|(_, gid, width)| {
                thousandths(f64::from(width)) == before.width
                    && outline_of(&now, gid) == before.outline
            });
            if !same {
                return Err(changes(font));
            }
        }
        loaded.insert(font, now);
    }
    let mut by_stream: BTreeMap<ObjRef, Vec<(usize, &Show)>> = BTreeMap::new();
    for (&(stream, op), show) in &reading.shows {
        if plans.contains_key(&show.font) {
            by_stream.entry(stream).or_default().push((op, show));
        }
    }
    for (stream, ops) in by_stream {
        let Some((_, data)) = decoded(doc, stream)? else {
            return Err(changes(ops[0].1.font));
        };
        let operations = parse_content(&data)?;
        for (op, show) in ops {
            let plan = &plans[&show.font];
            let expected: Vec<u32> = show
                .codes
                .values()
                .map(|&(_, code)| plan.codes.get(&code).copied().unwrap_or(0))
                .collect();
            let shows_now = operations
                .get(op)
                .map(|operation| codes_shown(&loaded[&show.font], operation));
            if shows_now.as_ref() != Some(&expected) {
                return Err(changes(show.font));
            }
        }
    }
    Ok(())
}

/// The codes `operation` shows with `font`, in order.
fn codes_shown(font: &pdf_interp::PdfFont, operation: &Operation) -> Vec<u32> {
    let strings: Vec<&[u8]> = if operation.operator == b"TJ" {
        operation
            .operands
            .first()
            .and_then(Object::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Object::as_string)
                    .map(|s| s.as_bytes())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        operation
            .operands
            .last()
            .and_then(Object::as_string)
            .map(|s| vec![s.as_bytes()])
            .unwrap_or_default()
    };
    let mut codes = Vec::new();
    for mut bytes in strings {
        while let Some((code, len)) = font.next_code(bytes) {
            codes.push(code);
            bytes = bytes.get(usize::from(len).max(1)..).unwrap_or_default();
        }
    }
    codes
}

/// Whether a font's glyph numbering is a record of what the document showed with it
/// (`before`): a Type 3 font whose procedures are all shown ones, or an embedded program that
/// is a subset, tagged as one or holding only shown glyphs and the glyphs they are built from.
/// A font without a program has no numbering of its own: its codes are its encoding's, which
/// a reader needs as they are to find its glyphs.
fn records_use(doc: &Document, parts: &Parts, before: &Glyphs) -> Result<bool, EditError> {
    if parts.font.get_name(b"Subtype") == Some(b"Type3") {
        let procs = doc.resolve_key(&parts.font, b"CharProcs")?;
        let encoding = simple_encoding(doc, &parts.font, None)?;
        let used: BTreeSet<Vec<u8>> = before
            .codes
            .iter()
            .filter_map(|&code| u8::try_from(code).ok())
            .filter_map(|code| encoding.glyph_name(code))
            .map(|name| name.as_bytes().to_vec())
            .collect();
        return Ok(procs
            .as_dict()
            .is_some_and(|procs| procs.keys().all(|name| used.contains(name.as_bytes()))));
    }
    let Some((_, program)) = parts.program() else {
        return Ok(false);
    };
    if parts.subset {
        return Ok(true);
    }
    let Some((_, data)) = decoded(doc, program)? else {
        return Ok(false);
    };
    let Ok(font) = Font::parse(data.clone()) else {
        return Ok(false);
    };
    let shown: BTreeSet<u16> = before
        .gids
        .iter()
        .filter_map(|&gid| u16::try_from(gid).ok())
        .collect();
    let Ok(closure) = pdf_font::glyph_closure(data, &shown) else {
        return Ok(false);
    };
    for gid in 1..font.num_glyphs() {
        if !closure.contains(&gid) && font.glyph_bounds(gid).ok().flatten().is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A renumbered font: its new code for each old one, and the bytes a code takes.
struct Plan {
    codes: HashMap<u32, u32>,
    two_bytes: bool,
}

/// A subset tag for what the bytes `seed` hold.
fn new_tag(seed: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    let mut value = hasher.finish();
    (0..6)
        .map(|_| {
            let letter = (b'A' + (value % 26) as u8) as char;
            value /= 26;
            letter
        })
        .collect()
}

/// What became of a font that lost glyphs and records what the document shows.
enum Renumbering {
    /// Renumbered, with its new codes.
    Done(Plan),
    /// It keeps its numbering, for the reason the receipt gives.
    Kept(&'static str),
}

/// Renumbers `font`: writes its new program and tables.
fn renumber(
    doc: &mut Document,
    font: ObjRef,
    parts: &Parts,
    shown: &Shown,
    fixed: bool,
) -> Result<Renumbering, EditError> {
    if fixed {
        return Ok(Renumbering::Kept(
            "it is shown where its codes cannot be rewritten",
        ));
    }
    let subtype = parts.font.get_name(b"Subtype").unwrap_or_default().to_vec();
    let composite = subtype == b"Type0";
    let type3 = subtype == b"Type3";
    let program = parts.program();
    if composite
        && shown.codes.keys().any(|&code| code == 32)
        && !matches!(
            parts.font.get_name(b"Encoding"),
            Some(b"Identity-H" | b"Identity-V")
        )
    {
        // Converting the CMap to Identity would end word spacing on a one-byte code 32.
        let one_byte = reading_one_byte_space(doc, &parts.font)?;
        if one_byte {
            return Ok(Renumbering::Kept("its CMap gives code 32 one byte"));
        }
    }
    // The old program, read.
    let old = match program {
        Some((_, stream)) => match decoded(doc, stream)? {
            Some((dict, data)) => match Font::parse(data.clone()) {
                Ok(parsed) => Some((dict, data, parsed)),
                Err(_) => return Ok(Renumbering::Kept("its program cannot be read")),
            },
            None => return Ok(Renumbering::Kept("its program cannot be read")),
        },
        None => None,
    };
    let encoding = if composite {
        None
    } else {
        Some(simple_encoding(
            doc,
            &parts.font,
            old.as_ref().map(|(_, _, parsed)| parsed),
        )?)
    };
    // Glyph names for codes of a simple font: what selects its glyph.
    let name_of = |code: u32| -> Option<String> {
        let code_info = shown.codes.get(&code);
        if let (Some((_, _, parsed)), Some(glyph)) = (&old, code_info.and_then(|c| c.glyph))
            && !matches!(parsed.kind(), FontKind::TrueType)
        {
            return parsed.glyph_name(glyph);
        }
        let code = u8::try_from(code).ok()?;
        encoding.as_ref()?.glyph_name(code).map(str::to_string)
    };

    // The order of the codes kept: by what they show, then by glyph name.
    let mut kept: Vec<u32> = shown.codes.keys().copied().collect();
    kept.sort_by_cached_key(|&code| {
        (
            shown.codes[&code].text.clone(),
            name_of(code).unwrap_or_default(),
            code,
        )
    });
    // New codes. Word spacing moves the pen after every one-byte code 32: where it is in force,
    // code 32 stays what it was and no other glyph takes it.
    let mut codes: HashMap<u32, u32> = HashMap::new();
    if composite {
        for (index, &code) in kept.iter().enumerate() {
            codes.insert(code, index as u32 + 1);
        }
        if kept.len() > 0xFFFF {
            return Ok(Renumbering::Kept(
                "it shows more glyphs than two-byte codes number",
            ));
        }
    } else {
        let spaced = shown.word_spacing;
        let mut free = (1..=255u32)
            .filter(|&code| code != 32)
            .chain([0])
            .chain((!spaced).then_some(32));
        for &code in &kept {
            if spaced && code == 32 {
                codes.insert(32, 32);
                continue;
            }
            let Some(new) = free.next() else {
                return Ok(Renumbering::Kept(
                    "it shows more glyphs than one-byte codes number",
                ));
            };
            codes.insert(code, new);
        }
    }
    let mut by_new: Vec<(u32, u32)> = codes.iter().map(|(&old, &new)| (new, old)).collect();
    by_new.sort_unstable();

    // The new name.
    let old_base = parts
        .descendant
        .as_ref()
        .and_then(|(_, d)| d.get_name(b"BaseFont"))
        .or_else(|| parts.font.get_name(b"BaseFont"))
        .unwrap_or(b"Font")
        .to_vec();
    let base = &old_base[tag_len(&old_base)..];
    let mut seed = base.to_vec();
    for (new, old) in &by_new {
        seed.extend_from_slice(&new.to_be_bytes());
        seed.extend_from_slice(shown.codes[old].text.as_bytes());
    }
    let embedded = old.is_some() || type3;
    let name = if embedded || parts.subset {
        format!("{}+{}", new_tag(&seed), String::from_utf8_lossy(base))
    } else {
        String::from_utf8_lossy(&old_base).into_owned()
    };

    // The new program, and each new code's new glyph.
    let mut glyph_of: HashMap<u32, u16> = HashMap::new();
    let mut program_stream = None;
    if let Some((dict, data, parsed)) = &old {
        let cid_keyed = composite && parsed.is_cid_keyed();
        let mut order: Vec<u16> = Vec::new();
        let mut cids: Vec<u16> = Vec::new();
        let mut index_of: HashMap<u16, u16> = HashMap::new();
        let mut simple_codes: Vec<(u8, u16)> = Vec::new();
        for &(new, old_code) in &by_new {
            let glyph = shown.codes[&old_code].glyph.unwrap_or(0);
            if glyph == 0 {
                glyph_of.insert(new, 0);
                continue;
            }
            if cid_keyed {
                // Each CID is a glyph of its own, the same outline drawn twice if need be.
                order.push(glyph);
                cids.push(new as u16);
                glyph_of.insert(new, order.len() as u16);
                continue;
            }
            let index = *index_of.entry(glyph).or_insert_with(|| {
                order.push(glyph);
                order.len() as u16
            });
            glyph_of.insert(new, index);
            if !composite && matches!(parsed.kind(), FontKind::TrueType) {
                simple_codes.push((new as u8, glyph));
            }
        }
        let selection = Selection {
            codes: &simple_codes,
            cids: cid_keyed.then_some(cids.as_slice()),
            name: &name,
        };
        let rebuilt = match pdf_font::renumber_glyphs(data.clone(), &order, &selection) {
            Ok(rebuilt) => rebuilt,
            Err(_) => return Ok(Renumbering::Kept("its program cannot be rebuilt")),
        };
        let mut stream_dict = plain(dict.clone());
        for key in [b"Length1".as_slice(), b"Length2", b"Length3"] {
            stream_dict.remove(key);
        }
        match rebuilt.lengths {
            Some([clear, binary, trailer]) => {
                stream_dict.insert("Length1", clear as i64);
                stream_dict.insert("Length2", binary as i64);
                stream_dict.insert("Length3", trailer as i64);
            }
            None if stream_dict.get(b"Subtype").is_none() => {
                stream_dict.insert("Length1", rebuilt.data.len() as i64);
            }
            None => {}
        }
        let names = rebuilt
            .glyphs
            .iter()
            .skip(1)
            .filter_map(|&glyph| parsed.glyph_name(glyph))
            .collect();
        let bbox = program_bbox(&rebuilt.data);
        program_stream = Some(NewProgram {
            stream: doc.add(Stream::new(stream_dict, rebuilt.data)),
            bbox,
            names,
        });
    }

    // Widths by new code, from the old tables.
    let mut font_dict = parts.font.clone();
    font_dict.insert("BaseFont", Object::name(name.as_str()));
    let to_unicode: Vec<(u32, &str)> = by_new
        .iter()
        .map(|&(new, old)| (new, shown.codes[&old].text.as_str()))
        .filter(|(_, text)| !text.is_empty() && *text != "\u{FFFD}")
        .collect();
    let to_unicode = if composite {
        let entries: Vec<(u16, &str)> = to_unicode
            .iter()
            .map(|&(new, text)| (new as u16, text))
            .collect();
        pdf_font::write_to_unicode_cmap(&entries)
    } else {
        let entries: Vec<(u8, &str)> = to_unicode
            .iter()
            .map(|&(new, text)| (new as u8, text))
            .collect();
        pdf_font::write_simple_to_unicode_cmap(&entries)
    };
    font_dict.insert(
        "ToUnicode",
        Object::Reference(doc.add(Stream::new(Dict::new(), to_unicode))),
    );

    let mut widths_kept: Vec<f64> = Vec::new();
    if composite {
        let (_, descendant) = parts
            .descendant
            .as_ref()
            .ok_or_else(|| EditError::Message("a Type 0 font lost its descendant font".into()))?;
        let mut descendant = descendant.clone();
        descendant.insert("BaseFont", Object::name(name.as_str()));
        let identity = matches!(
            parts.font.get_name(b"Encoding"),
            Some(b"Identity-H" | b"Identity-V")
        );
        let vertical = parts.font.get_name(b"Encoding") == Some(b"Identity-V")
            || cmap_vertical(doc, &parts.font)?;
        font_dict.insert(
            "Encoding",
            Object::name(if vertical { "Identity-V" } else { "Identity-H" }),
        );
        if !identity {
            let mut info = Dict::new();
            info.insert("Registry", Object::string(b"Adobe".to_vec()));
            info.insert("Ordering", Object::string(b"Identity".to_vec()));
            info.insert("Supplement", Object::Integer(0));
            descendant.insert("CIDSystemInfo", Object::Dict(info));
        }
        // `/W` and `/W2` by new CID.
        let old_w = cid_values(doc, &descendant, b"W", 1)?;
        let old_w2 = cid_values(doc, &descendant, b"W2", 3)?;
        let default_width = doc
            .resolve_key(&descendant, b"DW")?
            .as_f64()
            .unwrap_or(1000.0);
        let mut w = Vec::new();
        let mut w2 = Vec::new();
        for &(new, old) in &by_new {
            let cid = shown.codes[&old].cid;
            let width = old_w
                .get(&cid)
                .and_then(|values| values.first())
                .and_then(Object::as_f64)
                .unwrap_or(default_width);
            widths_kept.push(width);
            w.push((new, vec![number(width)]));
            if let Some(values) = old_w2.get(&cid) {
                w2.push((new, values.clone()));
            }
        }
        descendant.insert("W", write_cid_values(w));
        if old_w2.is_empty() {
            descendant.remove(b"W2");
        } else {
            descendant.insert("W2", write_cid_values(w2));
        }
        if descendant.get_name(b"Subtype") == Some(b"CIDFontType2") && old.is_some() {
            let identity_map = by_new
                .iter()
                .all(|&(new, _)| glyph_of.get(&new).copied().map(u32::from) == Some(new));
            if identity_map {
                descendant.insert("CIDToGIDMap", Object::name("Identity"));
            } else {
                let top = by_new.last().map_or(0, |&(new, _)| new as usize);
                let mut map = vec![0u8; (top + 1) * 2];
                for &(new, _) in &by_new {
                    let gid = glyph_of.get(&new).copied().unwrap_or(0);
                    map[new as usize * 2..new as usize * 2 + 2].copy_from_slice(&gid.to_be_bytes());
                }
                descendant.insert(
                    "CIDToGIDMap",
                    Object::Reference(doc.add(Stream::new(Dict::new(), map))),
                );
            }
        }
        if let Some(descriptor) = new_descriptor(
            doc,
            parts,
            &name,
            program_stream,
            &widths_kept,
            &by_new,
            None,
        )? {
            descendant.insert("FontDescriptor", descriptor);
        }
        let descendant = doc.add(descendant);
        font_dict.insert(
            "DescendantFonts",
            Object::Array(vec![Object::Reference(descendant)]),
        );
    } else {
        let first = by_new.first().map_or(0, |&(new, _)| new);
        let last = by_new.last().map_or(0, |&(new, _)| new);
        let mut widths = vec![Object::Integer(0); (last - first + 1) as usize];
        for &(new, old) in &by_new {
            let width = simple_width(doc, parts, old, shown.codes[&old].width)?;
            widths_kept.push(width);
            widths[(new - first) as usize] = number(width);
        }
        font_dict.insert("FirstChar", Object::Integer(i64::from(first)));
        font_dict.insert("LastChar", Object::Integer(i64::from(last)));
        font_dict.insert("Widths", Object::Array(widths));
        let truetype = old
            .as_ref()
            .is_some_and(|(_, _, parsed)| matches!(parsed.kind(), FontKind::TrueType));
        let mut names: Vec<(u32, String)> = Vec::new();
        if type3 {
            // Procedures under new names, one per procedure kept.
            let old_procs = doc.resolve_key(&parts.font, b"CharProcs")?;
            let old_procs = old_procs.as_dict().cloned().unwrap_or_default();
            let mut procs = Dict::new();
            let mut renamed: HashMap<String, String> = HashMap::new();
            for &(new, old) in &by_new {
                let Some(old_name) = name_of(old) else {
                    continue;
                };
                let next = renamed.len() + 1;
                let new_name = renamed
                    .entry(old_name.clone())
                    .or_insert_with(|| format!("g{next}"))
                    .clone();
                if let Some(proc_ref) = old_procs.get(old_name.as_bytes()) {
                    procs.insert(new_name.as_str(), proc_ref.clone());
                }
                names.push((new, new_name));
            }
            font_dict.insert("CharProcs", Object::Dict(procs));
            keep_used_resources(doc, &mut font_dict)?;
            if let Some(bbox) = type3_bbox(doc, &font_dict)? {
                font_dict.insert("FontBBox", bbox);
            }
        } else if !truetype {
            for &(new, old) in &by_new {
                if let Some(name) = name_of(old) {
                    names.push((new, name));
                }
            }
        }
        if truetype {
            font_dict.remove(b"Encoding");
        } else {
            let mut encoding = Dict::new();
            encoding.insert("Type", Object::name("Encoding"));
            let names: BTreeMap<u32, Vec<u8>> = names
                .into_iter()
                .map(|(code, name)| (code, name.into_bytes()))
                .collect();
            encoding.insert("Differences", write_differences(&names));
            font_dict.insert("Encoding", Object::Dict(encoding));
        }
        if let Some(descriptor) = new_descriptor(
            doc,
            parts,
            &name,
            program_stream,
            &widths_kept,
            &by_new,
            Some(truetype),
        )? {
            font_dict.insert("FontDescriptor", descriptor);
        }
    }
    doc.set(font, font_dict);
    Ok(Renumbering::Done(Plan {
        codes,
        two_bytes: composite,
    }))
}

/// Whether a Type 0 font's CMap (named or embedded) gives code 32 one byte.
fn reading_one_byte_space(doc: &Document, font: &Dict) -> Result<bool, EditError> {
    let encoding = doc.resolve(font.get(b"Encoding").unwrap_or(&Object::Null))?;
    let cmap = match &encoding {
        Object::Name(name) => {
            pdf_font::CMap::predefined(&String::from_utf8_lossy(name.as_bytes())).ok()
        }
        Object::Stream(stream) => pdf_font::CMap::parse(&doc.decode_stream(stream)?.data).ok(),
        _ => None,
    };
    Ok(cmap.is_some_and(|cmap| {
        cmap.codespaces()
            .iter()
            .any(|range| range.len == 1 && range.low[0] <= 32 && 32 <= range.high[0])
    }))
}

/// Whether a Type 0 font's embedded CMap writes vertically.
fn cmap_vertical(doc: &Document, font: &Dict) -> Result<bool, EditError> {
    let encoding = doc.resolve(font.get(b"Encoding").unwrap_or(&Object::Null))?;
    Ok(match &encoding {
        Object::Name(name) => name.as_bytes().ends_with(b"-V"),
        Object::Stream(stream) => doc.resolve_key(&stream.dict, b"WMode")?.as_i64() == Some(1),
        _ => false,
    })
}

/// A width as a PDF number: an integer when it is one.
fn number(value: f64) -> Object {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        Object::Integer(value as i64)
    } else {
        Object::Real(value)
    }
}

/// The width a simple font gave `code`: its `/Widths` entry or the descriptor's
/// `/MissingWidth`; without `/Widths`, `shown`, the width it was shown with.
fn simple_width(doc: &Document, parts: &Parts, code: u32, shown: f64) -> Result<f64, EditError> {
    let first = doc
        .resolve_key(&parts.font, b"FirstChar")?
        .as_i64()
        .unwrap_or(0);
    let widths = doc.resolve_key(&parts.font, b"Widths")?;
    let Some(widths) = widths.as_array() else {
        return Ok(shown);
    };
    if let Some(index) = usize::try_from(i64::from(code) - first).ok()
        && let Some(width) = widths.get(index)
        && let Some(width) = doc.resolve(width)?.as_f64()
    {
        return Ok(width);
    }
    Ok(match &parts.descriptor {
        Some((_, descriptor)) => doc
            .resolve_key(descriptor, b"MissingWidth")?
            .as_f64()
            .unwrap_or(0.0),
        None => 0.0,
    })
}

/// A CIDFont's `/W` (stride 1) or `/W2` (stride 3) values by CID.
fn cid_values(
    doc: &Document,
    descendant: &Dict,
    key: &[u8],
    stride: usize,
) -> Result<HashMap<u32, Vec<Object>>, EditError> {
    let mut out = HashMap::new();
    let Some(array) = doc
        .resolve_key(descendant, key)?
        .as_array()
        .map(<[Object]>::to_vec)
    else {
        return Ok(out);
    };
    for run in cid_runs(doc, &array, stride)? {
        match run {
            CidRun::List(first, values) => {
                for (offset, value) in values.into_iter().enumerate() {
                    out.insert(first + offset as u32, value);
                }
            }
            CidRun::Range(first, last, values) => {
                for cid in first..=last {
                    out.insert(cid, values.clone());
                }
            }
        }
    }
    Ok(out)
}

/// `/W` or `/W2` from values by CID, in runs of consecutive CIDs.
fn write_cid_values(values: Vec<(u32, Vec<Object>)>) -> Object {
    let mut runs: Vec<CidRun> = Vec::new();
    for (cid, value) in values {
        match runs.last_mut() {
            Some(CidRun::List(first, list)) if *first + list.len() as u32 == cid => {
                list.push(value)
            }
            _ => runs.push(CidRun::List(cid, vec![value])),
        }
    }
    Object::Array(write_cid_runs(runs))
}

/// The bounding box of a font program's glyphs in glyph space (1000 units to the em).
fn program_bbox(data: &[u8]) -> Option<[f64; 4]> {
    let font = Font::parse(data.to_vec()).ok()?;
    let matrix = font.font_matrix();
    let mut bbox: Option<[f64; 4]> = None;
    for gid in 0..font.num_glyphs() {
        let Some(b) = font.glyph_bounds(gid).ok().flatten() else {
            continue;
        };
        let corners = [
            (b.x_min, b.y_min),
            (b.x_max, b.y_min),
            (b.x_min, b.y_max),
            (b.x_max, b.y_max),
        ];
        for (x, y) in corners {
            let (x, y) = (f64::from(x), f64::from(y));
            let gx = (matrix[0] * x + matrix[2] * y + matrix[4]) * 1000.0;
            let gy = (matrix[1] * x + matrix[3] * y + matrix[5]) * 1000.0;
            bbox = Some(bbox.map_or([gx, gy, gx, gy], |a| {
                [a[0].min(gx), a[1].min(gy), a[2].max(gx), a[3].max(gy)]
            }));
        }
    }
    bbox
}

/// The box a Type 3 font's procedures give their glyphs with `d1`, over the procedures it
/// has; `None` when one of them does not say.
fn type3_bbox(doc: &Document, font: &Dict) -> Result<Option<Object>, EditError> {
    let procs = doc.resolve_key(font, b"CharProcs")?;
    let mut bbox: Option<[f64; 4]> = None;
    for (_, value) in procs.as_dict().into_iter().flat_map(Dict::iter) {
        let Some(stream) = doc.resolve_stream(value)? else {
            return Ok(None);
        };
        let data = doc.decode_stream(&stream)?.data;
        let Ok(ops) = parse_content(&data) else {
            return Ok(None);
        };
        let Some(d1) = ops.iter().find(|op| op.operator == b"d1") else {
            return Ok(None);
        };
        let n: Vec<f64> = d1.operands.iter().filter_map(Object::as_f64).collect();
        let [_, _, x0, y0, x1, y1] = n[..] else {
            return Ok(None);
        };
        let b = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
        bbox = Some(bbox.map_or(b, |a| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        }));
    }
    Ok(bbox.map(|b| Object::Array(b.iter().map(|&v| number(v)).collect())))
}

/// A rebuilt font program: its stream, its glyphs' bounding box and their names.
struct NewProgram {
    stream: ObjRef,
    bbox: Option<[f64; 4]>,
    names: Vec<String>,
}

/// The renumbered font's descriptor, a new object: its name, program, bounding box, widths
/// summary, CharSet and CIDSet for what it now holds. `truetype` is `Some` for a simple font:
/// whether its program is TrueType, which is now selected as a symbolic font's.
fn new_descriptor(
    doc: &mut Document,
    parts: &Parts,
    name: &str,
    program: Option<NewProgram>,
    widths: &[f64],
    by_new: &[(u32, u32)],
    truetype: Option<bool>,
) -> Result<Option<Object>, EditError> {
    let Some((_, descriptor)) = &parts.descriptor else {
        return Ok(None);
    };
    let mut descriptor = descriptor.clone();
    descriptor.insert("FontName", Object::name(name));
    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(program) = program {
        let key = parts.program().map_or("FontFile2", |(key, _)| key);
        descriptor.insert(key, Object::Reference(program.stream));
        let [x0, y0, x1, y1] = program.bbox.unwrap_or_default();
        descriptor.insert(
            "FontBBox",
            Object::Array(vec![
                number(x0.floor()),
                number(y0.floor()),
                number(x1.ceil()),
                number(y1.ceil()),
            ]),
        );
        names.extend(program.names);
    }
    if truetype == Some(true) {
        let flags = doc
            .resolve_key(&descriptor, b"Flags")?
            .as_i64()
            .unwrap_or(0);
        descriptor.insert("Flags", Object::Integer((flags | 4) & !32));
    }
    let inked: Vec<f64> = widths.iter().copied().filter(|&w| w > 0.0).collect();
    if descriptor.get(b"AvgWidth").is_some() {
        let average = if inked.is_empty() {
            0.0
        } else {
            inked.iter().sum::<f64>() / inked.len() as f64
        };
        descriptor.insert("AvgWidth", number(average.round()));
    }
    if descriptor.get(b"MaxWidth").is_some() {
        descriptor.insert(
            "MaxWidth",
            number(widths.iter().copied().fold(0.0, f64::max)),
        );
    }
    if descriptor.get(b"CharSet").is_some() {
        let mut text = Vec::new();
        for name in names {
            text.push(b'/');
            text.extend_from_slice(name.as_bytes());
        }
        descriptor.insert("CharSet", Object::string(text));
    }
    if descriptor.get(b"CIDSet").is_some() {
        let top = by_new.last().map_or(0, |&(new, _)| new as usize);
        let mut bits = vec![0u8; top / 8 + 1];
        bits[0] |= 0x80;
        for &(new, _) in by_new {
            bits[new as usize / 8] |= 0x80 >> (new % 8);
        }
        descriptor.insert(
            "CIDSet",
            Object::Reference(doc.add(Stream::new(Dict::new(), bits))),
        );
    }
    Ok(Some(Object::Reference(doc.add(descriptor))))
}

/// Rewrites every show operation of a renumbered font to its new codes.
fn rewrite_shows(
    doc: &mut Document,
    shows: &HashMap<ShowAt, Show>,
    plans: &HashMap<ObjRef, Plan>,
) -> Result<(), EditError> {
    let mut by_stream: BTreeMap<ObjRef, Vec<(usize, &Show)>> = BTreeMap::new();
    for (&(stream, op), show) in shows {
        if plans.contains_key(&show.font) {
            by_stream.entry(stream).or_default().push((op, show));
        }
    }
    for (stream, ops) in by_stream {
        let Some((dict, data)) = decoded(doc, stream)? else {
            continue;
        };
        let mut operations = parse_content(&data)?;
        for (op, show) in ops {
            let plan = &plans[&show.font];
            let operation = operations.get_mut(op).ok_or_else(|| {
                EditError::Message("a show operation moved while its font was renumbered".into())
            })?;
            rewrite_operation(operation, show, plan)?;
        }
        doc.set(stream, Stream::new(plain(dict), write_content(&operations)));
    }
    Ok(())
}

/// One show operation's strings with each code replaced by its new one.
fn rewrite_operation(operation: &mut Operation, show: &Show, plan: &Plan) -> Result<(), EditError> {
    let mut by_element: BTreeMap<u32, Vec<(GlyphPos, u32)>> = BTreeMap::new();
    for &(pos, code) in show.codes.values() {
        by_element.entry(pos.element).or_default().push((pos, code));
    }
    let tj = operation.operator == b"TJ";
    for (element, mut codes) in by_element {
        codes.sort_by_key(|(pos, _)| pos.byte_offset);
        let target = if tj {
            operation
                .operands
                .first_mut()
                .and_then(|array| match array {
                    Object::Array(items) => items.get_mut(element as usize),
                    _ => None,
                })
        } else {
            operation.operands.last_mut()
        };
        let Some(old) = target
            .as_deref()
            .and_then(Object::as_string)
            .map(|s| s.as_bytes().to_vec())
        else {
            return Err(EditError::Message(
                "a show operation's string moved while its font was renumbered".into(),
            ));
        };
        let mut bytes = Vec::with_capacity(old.len());
        let mut at = 0usize;
        for (pos, code) in codes {
            let start = pos.byte_offset as usize;
            let end = start + usize::from(pos.byte_len);
            if start < at || end > old.len() {
                return Err(EditError::Message(
                    "a show operation's codes overlap; its font cannot be renumbered".into(),
                ));
            }
            bytes.extend_from_slice(&old[at..start]);
            let new = plan.codes.get(&code).copied().unwrap_or(0);
            if plan.two_bytes {
                bytes.extend_from_slice(&(new as u16).to_be_bytes());
            } else {
                bytes.push(new as u8);
            }
            at = end;
        }
        bytes.extend_from_slice(&old[at..]);
        if let Some(target) = target {
            *target = Object::string(bytes);
        }
    }
    Ok(())
}

/// Applies `change` to the dictionary at `place`: an object of its own, or the value of
/// `key` written directly in the font's dictionary (the first `/DescendantFonts` entry for a
/// descendant). `change` says whether it changed anything.
fn edit_dict(
    doc: &mut Document,
    place: Place,
    key: &'static str,
    change: impl FnOnce(&Document, &mut Dict) -> Result<bool, EditError>,
) -> Result<(), EditError> {
    match place {
        Place::Object(id) => {
            if let Some(mut dict) = doc.resolve_dict(&Object::Reference(id))?
                && change(doc, &mut dict)?
            {
                doc.set(id, dict);
            }
        }
        Place::Font(font) => {
            let Some(mut font_dict) = doc.resolve_dict(&Object::Reference(font))? else {
                return Ok(());
            };
            let descendant = key == "DescendantFonts";
            let value = font_dict.get(key.as_bytes());
            let value = if descendant {
                value
                    .and_then(Object::as_array)
                    .and_then(|items| items.first())
            } else {
                value
            };
            let Some(mut dict) = value.and_then(Object::as_dict).cloned() else {
                return Ok(());
            };
            if change(doc, &mut dict)? {
                let value = if descendant {
                    Object::Array(vec![Object::Dict(dict)])
                } else {
                    Object::Dict(dict)
                };
                font_dict.insert(key, value);
                doc.set(font, font_dict);
            }
        }
    }
    Ok(())
}

/// `/W` and `/W2`: a CIDFont's widths and vertical metrics by CID.
fn forget_metrics(
    doc: &mut Document,
    place: Place,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    edit_dict(doc, place, "DescendantFonts", |doc, descendant| {
        let mut changed = false;
        for (key, stride) in [("W", 1), ("W2", 3)] {
            let Some(array) = doc
                .resolve_key(descendant, key.as_bytes())?
                .as_array()
                .map(<[Object]>::to_vec)
            else {
                continue;
            };
            let runs = cid_runs(doc, &array, stride)?;
            if subset
                || runs
                    .iter()
                    .all(|run| run.cids().all(|cid| before.cids.contains(&cid)))
            {
                descendant.insert(key, write_cid_runs(prune_cid_runs(runs, &unused.cids)));
                changed = true;
            }
        }
        Ok(changed)
    })
}

/// `/Widths`: a simple font's widths from `/FirstChar`. Producers fill it for codes they never
/// use, so it is pruned only when it gives no such code a width, subset or not; then it runs
/// from the first to the last code still shown.
fn forget_widths(
    doc: &mut Document,
    place: Place,
    fonts: &[ObjRef],
    parts: &HashMap<ObjRef, Parts>,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    // The fonts sharing the array must agree on the code its first entry stands for.
    let mut firsts = BTreeSet::new();
    for font in fonts {
        firsts.insert(
            doc.resolve_key(&parts[font].font, b"FirstChar")?
                .as_i64()
                .unwrap_or(0),
        );
    }
    let [first] = firsts.into_iter().collect::<Vec<_>>()[..] else {
        return Ok(());
    };
    let still: BTreeSet<u32> = before.codes.difference(&unused.codes).copied().collect();
    // The widths pruned, and the codes the trimmed array runs from and to.
    let pruned = |widths: &[Object]| -> Result<Option<(Vec<Object>, i64, i64)>, EditError> {
        let widths = widths
            .iter()
            .map(|width| doc.resolve(width))
            .collect::<Result<Vec<_>, _>>()?;
        let code_at = |index: usize| u32::try_from(first + index as i64).ok();
        let pure = widths.iter().enumerate().all(|(index, width)| {
            width.as_f64().is_none_or(|width| width == 0.0)
                || code_at(index).is_some_and(|code| before.codes.contains(&code))
        });
        // A subset's widths are a record of the glyphs it was cut for, shown or not here.
        if !pure && !subset {
            return Ok(None);
        }
        let shown = |index: usize| code_at(index).is_some_and(|code| still.contains(&code));
        let Some(from) = (0..widths.len()).find(|&index| shown(index)) else {
            return Ok(Some((vec![Object::Integer(0)], first, first)));
        };
        let to = (0..widths.len())
            .rev()
            .find(|&index| shown(index))
            .unwrap_or(from);
        let kept = (from..=to)
            .map(|index| {
                if shown(index) {
                    widths[index].clone()
                } else {
                    Object::Integer(0)
                }
            })
            .collect();
        Ok(Some((kept, first + from as i64, first + to as i64)))
    };
    let set_range = |doc: &mut Document, from: i64, to: i64| -> Result<(), EditError> {
        for font in fonts {
            if let Some(mut dict) = doc.resolve_dict(&Object::Reference(*font))? {
                dict.insert("FirstChar", Object::Integer(from));
                dict.insert("LastChar", Object::Integer(to));
                doc.set(*font, dict);
            }
        }
        Ok(())
    };
    match place {
        Place::Object(id) => {
            let array = doc.resolve(&Object::Reference(id))?;
            if let Some(widths) = array.as_array()
                && let Some((widths, from, to)) = pruned(widths)?
            {
                doc.set(id, widths);
                set_range(doc, from, to)?;
            }
        }
        Place::Font(font) => {
            let Some(dict) = doc.resolve_dict(&Object::Reference(font))? else {
                return Ok(());
            };
            if let Some(widths) = dict.get_array(b"Widths")
                && let Some((widths, from, to)) = pruned(widths)?
            {
                let mut dict = dict.clone();
                dict.insert("Widths", widths);
                doc.set(font, dict);
                set_range(doc, from, to)?;
            }
        }
    }
    Ok(())
}

/// `/Differences`: the glyph names of a simple font's codes.
fn forget_differences(
    doc: &mut Document,
    place: Place,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    edit_dict(doc, place, "Encoding", |doc, encoding| {
        let names = differences(doc, encoding)?;
        if !(subset || names.keys().all(|code| before.codes.contains(code)))
            || !names.keys().any(|code| unused.codes.contains(code))
        {
            return Ok(false);
        }
        let kept: BTreeMap<u32, Vec<u8>> = names
            .into_iter()
            .filter(|(code, _)| !unused.codes.contains(code))
            .collect();
        encoding.insert("Differences", write_differences(&kept));
        Ok(true)
    })
}

/// `/CharProcs`: a Type 3 font's glyph procedures by name, when it holds only glyphs the
/// document showed.
fn forget_char_procs(
    doc: &mut Document,
    place: Place,
    fonts: &[ObjRef],
    parts: &HashMap<ObjRef, Parts>,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    // Names through each font's encoding as it was: `/Differences` changes after this.
    let names_of = |codes: &BTreeSet<u32>| -> Result<BTreeSet<Vec<u8>>, EditError> {
        let mut out = BTreeSet::new();
        for font in fonts {
            let encoding = simple_encoding(doc, &parts[font].font, None)?;
            out.extend(codes.iter().filter_map(|&code| {
                u8::try_from(code)
                    .ok()
                    .and_then(|code| encoding.glyph_name(code))
                    .map(|name| name.as_bytes().to_vec())
            }));
        }
        Ok(out)
    };
    let still: BTreeSet<u32> = before.codes.difference(&unused.codes).copied().collect();
    let used = names_of(&before.codes)?;
    let gone: BTreeSet<Vec<u8>> = names_of(&unused.codes)?
        .difference(&names_of(&still)?)
        .cloned()
        .collect();
    if gone.is_empty() {
        return Ok(());
    }
    edit_dict(doc, place, "CharProcs", |_, procs| {
        if !procs.keys().all(|name| used.contains(name.as_bytes())) {
            return Ok(false);
        }
        for name in &gone {
            procs.remove(name);
        }
        Ok(true)
    })
}

/// A Type 3 font's `/Resources` with only what its glyph procedures still name, put in the
/// font itself: an image, font, pattern, shading or graphics state that only removed glyphs
/// drew goes with them. `true` when something went.
fn keep_used_resources(doc: &Document, font_dict: &mut Dict) -> Result<bool, EditError> {
    const NAMED_BY: [(&[u8], &[&[u8]]); 5] = [
        (b"XObject", &[b"Do"]),
        (b"Font", &[b"Tf"]),
        (b"ExtGState", &[b"gs"]),
        (b"Shading", &[b"sh"]),
        (b"Pattern", &[b"scn", b"SCN"]),
    ];
    let Some(mut resources) = doc.resolve_key(font_dict, b"Resources")?.as_dict().cloned() else {
        return Ok(false);
    };
    let procs = doc.resolve_key(font_dict, b"CharProcs")?;
    let mut used: HashSet<(&[u8], Vec<u8>)> = HashSet::new();
    for (_, procedure) in procs.as_dict().map(Dict::iter).into_iter().flatten() {
        let Some(stream) = doc.resolve_stream(procedure)? else {
            continue;
        };
        for op in parse_content(&doc.decode_stream(&stream)?.data)? {
            for (kind, operators) in NAMED_BY {
                if operators.contains(&op.operator.as_slice()) {
                    used.extend(
                        op.operands
                            .iter()
                            .filter_map(Object::as_name)
                            .map(|name| (kind, name.to_vec())),
                    );
                }
            }
        }
    }
    let mut changed = false;
    for (kind, _) in NAMED_BY {
        let Some(mut entries) = doc.resolve_key(&resources, kind)?.as_dict().cloned() else {
            continue;
        };
        let unused: Vec<Name> = entries
            .keys()
            .filter(|name| !used.contains(&(kind, name.as_bytes().to_vec())))
            .cloned()
            .collect();
        for name in &unused {
            entries.remove(name.as_bytes());
        }
        if !unused.is_empty() {
            resources.insert(kind, Object::Dict(entries));
            changed = true;
        }
    }
    if changed {
        font_dict.insert("Resources", Object::Dict(resources));
    }
    Ok(changed)
}

/// A simple font's `/Differences`, code to glyph name.
fn differences(doc: &Document, encoding: &Dict) -> Result<BTreeMap<u32, Vec<u8>>, EditError> {
    let mut out = BTreeMap::new();
    let mut code = 0u32;
    for item in doc
        .resolve_key(encoding, b"Differences")?
        .as_array()
        .unwrap_or(&[])
    {
        let item = doc.resolve(item)?;
        if let Some(next) = item.as_i64() {
            code = u32::try_from(next).unwrap_or(u32::MAX);
        } else if let Some(name) = item.as_name() {
            out.insert(code, name.to_vec());
            code = code.saturating_add(1);
        }
    }
    Ok(out)
}

fn write_differences(names: &BTreeMap<u32, Vec<u8>>) -> Vec<Object> {
    let mut out = Vec::new();
    let mut next = None;
    for (&code, name) in names {
        if next != Some(code) {
            out.push(Object::Integer(i64::from(code)));
        }
        out.push(Object::Name(Name::new(name.clone())));
        next = code.checked_add(1);
    }
    out
}

/// One `/W` or `/W2` entry: values per CID from `first`, or one set of values for a range.
#[derive(Debug)]
enum CidRun {
    List(u32, Vec<Vec<Object>>),
    Range(u32, u32, Vec<Object>),
}

impl CidRun {
    fn cids(&self) -> std::ops::RangeInclusive<u32> {
        match self {
            CidRun::List(first, values) => *first..=first + values.len().saturating_sub(1) as u32,
            CidRun::Range(first, last, _) => *first..=*last,
        }
    }
}

fn cid_runs(doc: &Document, array: &[Object], stride: usize) -> Result<Vec<CidRun>, EditError> {
    let mut runs = Vec::new();
    let mut i = 0;
    let number = |object: &Object| -> Result<Option<u32>, EditError> {
        Ok(doc
            .resolve(object)?
            .as_i64()
            .and_then(|value| u32::try_from(value).ok()))
    };
    while i < array.len() {
        let Some(first) = number(&array[i])? else {
            break;
        };
        match array.get(i + 1).map(|item| doc.resolve(item)).transpose()? {
            Some(Object::Array(values)) => {
                let values = values
                    .iter()
                    .map(|value| doc.resolve(value))
                    .collect::<Result<Vec<_>, _>>()?;
                runs.push(CidRun::List(
                    first,
                    values.chunks(stride).map(<[Object]>::to_vec).collect(),
                ));
                i += 2;
            }
            Some(last) => {
                let Some(last) = last.as_i64().and_then(|value| u32::try_from(value).ok()) else {
                    break;
                };
                let Some(values) = array.get(i + 2..i + 2 + stride) else {
                    break;
                };
                let values = values
                    .iter()
                    .map(|value| doc.resolve(value))
                    .collect::<Result<Vec<_>, _>>()?;
                runs.push(CidRun::Range(first, last, values));
                i += 2 + stride;
            }
            None => break,
        }
    }
    Ok(runs)
}

/// The runs without the CIDs in `drop`, split around them.
fn prune_cid_runs(runs: Vec<CidRun>, drop: &BTreeSet<u32>) -> Vec<CidRun> {
    let mut out = Vec::new();
    for run in runs {
        match run {
            CidRun::List(first, values) => {
                let mut current: Option<CidRun> = None;
                for (offset, value) in values.into_iter().enumerate() {
                    let cid = first + offset as u32;
                    if drop.contains(&cid) {
                        out.extend(current.take());
                        continue;
                    }
                    match &mut current {
                        Some(CidRun::List(_, list)) => list.push(value),
                        _ => current = Some(CidRun::List(cid, vec![value])),
                    }
                }
                out.extend(current);
            }
            CidRun::Range(first, last, values) => {
                let mut start = u64::from(first);
                for &cid in drop.range(first..=last) {
                    if u64::from(cid) > start {
                        out.push(CidRun::Range(start as u32, cid - 1, values.clone()));
                    }
                    start = u64::from(cid) + 1;
                }
                if start <= u64::from(last) {
                    out.push(CidRun::Range(start as u32, last, values));
                }
            }
        }
    }
    out
}

fn write_cid_runs(runs: Vec<CidRun>) -> Vec<Object> {
    let mut out = Vec::new();
    for run in runs {
        match run {
            CidRun::List(first, values) => {
                out.push(Object::Integer(i64::from(first)));
                out.push(Object::Array(values.into_iter().flatten().collect()));
            }
            CidRun::Range(first, last, values) => {
                out.push(Object::Integer(i64::from(first)));
                out.push(Object::Integer(i64::from(last)));
                out.extend(values);
            }
        }
    }
    out
}

fn decoded(doc: &Document, id: ObjRef) -> Result<Option<(Dict, Vec<u8>)>, EditError> {
    let object = doc.get(id)?;
    let Some(stream) = object.as_stream() else {
        return Ok(None);
    };
    Ok(Some((stream.dict.clone(), doc.decode_stream(stream)?.data)))
}

/// A stream's dictionary for new, unencoded data.
fn plain(mut dict: Dict) -> Dict {
    for key in [b"Filter".as_slice(), b"DecodeParms", b"Length", b"DL"] {
        dict.remove(key);
    }
    dict
}

fn forget_to_unicode(
    doc: &mut Document,
    id: ObjRef,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    let Some((dict, data)) = decoded(doc, id)? else {
        return Ok(());
    };
    let map = ToUnicodeMap::parse(&data).map_err(|error| EditError::Message(error.to_string()))?;
    let pure = map
        .ranges()
        .iter()
        .all(|&(lo, hi)| before.codes.range(lo..=hi).count() as u64 == u64::from(hi - lo) + 1);
    if subset || pure {
        doc.set(
            id,
            Stream::new(plain(dict), map.write_without(&unused.codes)),
        );
    }
    Ok(())
}

/// Empties the glyphs of a font program that nothing still shown draws or is built from:
/// `still` holds the glyphs still shown, by program id. A full program, with glyphs the
/// document never showed, says nothing of the removed ones and stays.
fn forget_program(
    doc: &mut Document,
    id: ObjRef,
    subset: bool,
    before: &Glyphs,
    still: &Glyphs,
) -> Result<(), EditError> {
    let Some((dict, data)) = decoded(doc, id)? else {
        return Ok(());
    };
    let font_error = |error: pdf_font::FontError| {
        EditError::Message(format!("cannot rewrite a font that lost glyphs: {error}"))
    };
    let font = Font::parse(data.clone()).map_err(font_error)?;
    let ids = |glyphs: &Glyphs| -> BTreeSet<u16> {
        glyphs
            .gids
            .iter()
            .filter_map(|&gid| u16::try_from(gid).ok())
            .collect()
    };
    if !subset {
        let closure = pdf_font::glyph_closure(data.clone(), &ids(before)).map_err(font_error)?;
        for gid in 1..font.num_glyphs() {
            if !closure.contains(&gid) && font.glyph_bounds(gid).map_err(font_error)?.is_some() {
                return Ok(());
            }
        }
    }
    let mut keep = ids(still);
    keep.insert(0);
    let program = pdf_font::forget_glyphs(data, &keep).map_err(font_error)?;
    let mut dict = plain(dict);
    for key in [b"Length1".as_slice(), b"Length2", b"Length3"] {
        dict.remove(key);
    }
    match program.lengths {
        Some([clear, binary, trailer]) => {
            dict.insert("Length1", clear as i64);
            dict.insert("Length2", binary as i64);
            dict.insert("Length3", trailer as i64);
        }
        None if dict.get(b"Subtype").is_none() => {
            dict.insert("Length1", program.data.len() as i64);
        }
        None => {}
    }
    doc.set(id, Stream::new(dict, program.data));
    Ok(())
}

fn forget_cid_set(
    doc: &mut Document,
    id: ObjRef,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    let Some((dict, mut bits)) = decoded(doc, id)? else {
        return Ok(());
    };
    let set = |bits: &[u8], cid: usize| {
        bits.get(cid / 8)
            .is_some_and(|byte| byte & (0x80 >> (cid % 8)) != 0)
    };
    let pure = (1..bits.len() * 8)
        .filter(|&cid| set(&bits, cid))
        .all(|cid| u32::try_from(cid).is_ok_and(|cid| before.cids.contains(&cid)));
    if !(subset || pure) {
        return Ok(());
    }
    for &cid in &unused.cids {
        if let Some(byte) = bits.get_mut(cid as usize / 8) {
            *byte &= !(0x80 >> (cid % 8));
        }
    }
    doc.set(id, Stream::new(plain(dict), bits));
    Ok(())
}

/// `/CharSet`: the glyph names a Type 1 subset holds.
fn forget_char_set(
    doc: &mut Document,
    place: Place,
    fonts: &[ObjRef],
    parts: &HashMap<ObjRef, Parts>,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    edit_dict(doc, place, "FontDescriptor", |doc, descriptor| {
        let Some(char_set) = doc
            .resolve_key(descriptor, b"CharSet")?
            .as_string()
            .map(|s| s.as_bytes().to_vec())
        else {
            return Ok(false);
        };
        let names: Vec<&[u8]> = char_set
            .split(|&byte| byte == b'/' || byte.is_ascii_whitespace())
            .filter(|name| !name.is_empty())
            .collect();
        // The names codes show through each font's encoding, and the program's own names.
        let program = [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
            .iter()
            .find_map(|key| descriptor.get(key).and_then(Object::as_reference));
        let font = match program {
            Some(program) => decoded(doc, program)?.and_then(|(_, data)| Font::parse(data).ok()),
            None => None,
        };
        let names_of =
            |codes: &BTreeSet<u32>, gids: &BTreeSet<u32>| -> Result<BTreeSet<Vec<u8>>, EditError> {
                let mut out = BTreeSet::new();
                for font_id in fonts {
                    let encoding = simple_encoding(doc, &parts[font_id].font, font.as_ref())?;
                    out.extend(codes.iter().filter_map(|&code| {
                        u8::try_from(code)
                            .ok()
                            .and_then(|code| encoding.glyph_name(code))
                            .map(|name| name.as_bytes().to_vec())
                    }));
                }
                if let Some(font) = &font {
                    out.extend(gids.iter().filter_map(|&gid| {
                        u16::try_from(gid)
                            .ok()
                            .and_then(|gid| font.glyph_name(gid))
                            .map(String::into_bytes)
                    }));
                }
                Ok(out)
            };
        let used = names_of(&before.codes, &before.gids)?;
        let still: BTreeSet<u32> = before.codes.difference(&unused.codes).copied().collect();
        let still_gids: BTreeSet<u32> = before.gids.difference(&unused.gids).copied().collect();
        let gone: BTreeSet<Vec<u8>> = names_of(&unused.codes, &unused.gids)?
            .difference(&names_of(&still, &still_gids)?)
            .cloned()
            .collect();
        let pure = names
            .iter()
            .all(|name| *name == b".notdef" || used.contains(*name));
        if gone.is_empty() || !(subset || pure) {
            return Ok(false);
        }
        let mut kept = Vec::new();
        for name in names.iter().filter(|name| !gone.contains(**name)) {
            kept.push(b'/');
            kept.extend_from_slice(name);
        }
        descriptor.insert("CharSet", Object::string(kept));
        Ok(true)
    })
}

/// A simple font's encoding: its `/Encoding` base or the program's own, with `/Differences`.
fn simple_encoding(
    doc: &Document,
    font: &Dict,
    program: Option<&Font>,
) -> Result<Encoding, EditError> {
    let value = doc.resolve_key(font, b"Encoding")?;
    let named = |name: Option<&[u8]>| {
        name.and_then(|name| std::str::from_utf8(name).ok())
            .and_then(BaseEncoding::from_pdf_name)
    };
    let base = named(value.as_name()).or_else(|| {
        value
            .as_dict()
            .and_then(|dict| named(dict.get_name(b"BaseEncoding")))
    });
    let mut encoding = match (base, program.and_then(Font::builtin_encoding)) {
        (Some(base), _) => Encoding::new(Some(base)),
        (None, Some(builtin)) => builtin,
        (None, None) => Encoding::new(Some(BaseEncoding::Standard)),
    };
    if let Some(dict) = value.as_dict() {
        for (code, name) in differences(doc, dict)? {
            if let (Ok(code), Ok(name)) = (u8::try_from(code), std::str::from_utf8(&name)) {
                encoding.set(code, name);
            }
        }
    }
    Ok(encoding)
}
