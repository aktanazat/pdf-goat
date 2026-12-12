//! Fonts after a redaction: what a font still says about glyphs only removed text used.
//!
//! After the rewrite the document is read once more the way a reader shows it (pages, forms,
//! annotation appearances, Type 3 glyph procedures, tiling patterns and soft masks) for the
//! codes, CIDs and glyphs each font still shows. A font that lost glyphs then loses what it
//! records about the codes, CIDs and glyphs only the removed text used: their ToUnicode
//! entries, `/W` and `/W2` or `/Widths` values, `/Differences` names, `/CIDSet` bits, `/CharSet`
//! names, Type 3 procedures, and their glyphs in the font program, emptied with every glyph id
//! kept. An object several fonts share counts every one's use.
//!
//! A table that also covers what the document never showed is a full table, not a record of
//! use: it says nothing about the removed text and stays as it is, so the removed entries leave
//! no gap to read. A subset font (its name tagged `ABCDEF+`) records use throughout, except in
//! `/Widths`, which producers often fill for codes they never use.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use pdf_core::{Dict, Document, Name, ObjRef, Object, Stream};
use pdf_font::{BaseEncoding, Encoding, Font, ToUnicodeMap};
use pdf_interp::{
    Brush, Device, FillEvent, GroupEvent, ImageEvent, ImageMaskEvent, InterpError, Paint, Path,
    RunOptions, ShadingEvent, SoftMask, StrokeEvent, TextRun,
};

use crate::EditError;

/// Codes, CIDs and glyph ids shown with a font.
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

/// What each font shows while the document runs the way a reader shows it. A soft mask or
/// tiling pattern shows the same glyphs wherever it is painted, so each runs once.
#[derive(Default)]
struct Usage {
    shown: HashMap<ObjRef, Glyphs>,
    replayed: HashSet<u64>,
    patterns: HashSet<ObjRef>,
    error: Option<InterpError>,
}

impl Usage {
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
}

impl Device for Usage {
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
        let glyphs = self.shown.entry(font).or_default();
        for glyph in run.glyphs {
            glyphs.codes.insert(glyph.code);
            glyphs.cids.insert(glyph.cid);
            glyphs.gids.insert(glyph.gid);
        }
    }

    fn fill_shading(&mut self, event: &ShadingEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn fill_image(&mut self, event: &ImageEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn fill_image_mask(&mut self, event: &ImageMaskEvent<'_>) {
        self.brush(&event.brush);
    }

    fn begin_group(&mut self, event: &GroupEvent<'_>) {
        self.mask(event.soft_mask);
    }

    fn wants_type3_procs(&self) -> bool {
        true
    }
}

/// What the document shows with each font, by font object. A page it cannot read could
/// show any glyph, so that fails the command rather than leaving the records in place.
fn shown(doc: &Document) -> Result<HashMap<ObjRef, Glyphs>, EditError> {
    let interpreter = pdf_interp::Interpreter::new();
    let options = RunOptions {
        annotations: true,
        include_hidden_content: true,
        ..RunOptions::default()
    };
    let mut shown = HashMap::new();
    for index in 0..doc.page_count()? {
        let page = doc.page(index)?;
        let mut usage = Usage {
            shown,
            ..Usage::default()
        };
        let result = interpreter.run_page(doc, &page, &mut usage, &options);
        if let Some(error) = result.err().or(usage.error) {
            return Err(EditError::Message(format!(
                "cannot read page {} to find which glyphs its fonts still show ({error}); nothing was written",
                index + 1
            )));
        }
        shown = usage.shown;
    }
    Ok(shown)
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
    let base = holder
        .get_name(b"BaseFont")
        .or_else(|| dict.get_name(b"BaseFont"))
        .unwrap_or_default();
    let subset = base.len() > 7 && base[6] == b'+' && base[..6].iter().all(u8::is_ascii_uppercase);
    Ok(Some(Parts {
        font: dict,
        descendant,
        descriptor,
        subset,
    }))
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
            if let Some(stream) = [b"FontFile".as_slice(), b"FontFile2", b"FontFile3"]
                .iter()
                .find_map(|key| descriptor.get(key).and_then(Object::as_reference))
            {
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

/// Drops from the fonts in `removed` (the glyphs a redaction removed, by font object) what
/// they record about the codes, CIDs and glyphs nothing in the document shows any more.
pub(crate) fn forget(
    doc: &mut Document,
    removed: &HashMap<ObjRef, Glyphs>,
) -> Result<(), EditError> {
    if removed.is_empty() {
        return Ok(());
    }
    let shown = shown(doc)?;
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
    let none = Glyphs::default();
    for (&(table, place), fonts) in &users {
        if !fonts.iter().any(|font| removed.contains_key(font)) {
            continue;
        }
        // What the fonts naming the record showed before, and what only removed text showed.
        let (mut before, mut still, mut gone) =
            (Glyphs::default(), Glyphs::default(), Glyphs::default());
        for font in fonts {
            let shown = shown.get(font).unwrap_or(&none);
            before.add(shown);
            still.add(shown);
            if let Some(removed) = removed.get(font) {
                before.add(removed);
                gone.add(removed);
            }
        }
        let unused = gone.without(&still);
        if unused.is_empty() {
            continue;
        }
        let subset = fonts.iter().all(|font| parts[font].subset);
        match (table, place) {
            (Table::ToUnicode, Place::Object(id)) => {
                forget_to_unicode(doc, id, subset, &before, &unused)?;
            }
            (Table::Program, Place::Object(id)) => {
                forget_program(doc, id, subset, &before, &unused)?;
            }
            (Table::CidSet, Place::Object(id)) => {
                forget_cid_set(doc, id, subset, &before, &unused)?;
            }
            (Table::ToUnicode | Table::Program | Table::CidSet, Place::Font(_)) => {}
            (Table::CharSet, _) => {
                forget_char_set(doc, place, fonts, &parts, subset, &before, &unused)?;
            }
            (Table::Metrics, _) => forget_metrics(doc, place, subset, &before, &unused)?,
            (Table::Widths, _) => forget_widths(doc, place, fonts, &parts, &before, &unused)?,
            (Table::CharProcs, _) => {
                forget_char_procs(doc, place, fonts, &parts, &before, &unused)?;
            }
            (Table::Differences, _) => forget_differences(doc, place, subset, &before, &unused)?,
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
/// use, so it is pruned only when it gives no such code a width, subset or not.
fn forget_widths(
    doc: &mut Document,
    place: Place,
    fonts: &[ObjRef],
    parts: &HashMap<ObjRef, Parts>,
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
    let pruned = |widths: &[Object]| -> Result<Option<Vec<Object>>, EditError> {
        let mut widths = widths
            .iter()
            .map(|width| doc.resolve(width))
            .collect::<Result<Vec<_>, _>>()?;
        let code_at = |index: usize| u32::try_from(first + index as i64).ok();
        let pure = widths.iter().enumerate().all(|(index, width)| {
            width.as_f64().is_none_or(|width| width == 0.0)
                || code_at(index).is_some_and(|code| before.codes.contains(&code))
        });
        if !pure {
            return Ok(None);
        }
        for (index, width) in widths.iter_mut().enumerate() {
            if code_at(index).is_some_and(|code| unused.codes.contains(&code)) {
                *width = Object::Integer(0);
            }
        }
        Ok(Some(widths))
    };
    match place {
        Place::Object(id) => {
            let array = doc.resolve(&Object::Reference(id))?;
            if let Some(widths) = array.as_array()
                && let Some(widths) = pruned(widths)?
            {
                doc.set(id, widths);
            }
        }
        Place::Font(font) => {
            let Some(mut dict) = doc.resolve_dict(&Object::Reference(font))? else {
                return Ok(());
            };
            if let Some(widths) = dict.get_array(b"Widths")
                && let Some(widths) = pruned(widths)?
            {
                dict.insert("Widths", widths);
                doc.set(font, dict);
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

fn forget_program(
    doc: &mut Document,
    id: ObjRef,
    subset: bool,
    before: &Glyphs,
    unused: &Glyphs,
) -> Result<(), EditError> {
    let Some((dict, data)) = decoded(doc, id)? else {
        return Ok(());
    };
    let font_error = |error: pdf_font::FontError| {
        EditError::Message(format!("cannot rewrite a font that lost glyphs: {error}"))
    };
    let font = Font::parse(data.clone()).map_err(font_error)?;
    let glyphs = font.num_glyphs();
    // A full program, with glyphs the document never showed, says nothing of the removed ones.
    if !subset {
        for gid in 1..glyphs {
            if !before.gids.contains(&u32::from(gid))
                && font.glyph_bounds(gid).map_err(font_error)?.is_some()
            {
                return Ok(());
            }
        }
    }
    let keep: BTreeSet<u16> = (0..glyphs)
        .filter(|gid| !unused.gids.contains(&u32::from(*gid)))
        .collect();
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
