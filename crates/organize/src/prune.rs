//! Leaving out of a page's resources what the page does not use. Many producers give every
//! page one `/Resources` naming every font and image of the document, so a page taken out on
//! its own would carry them all.

use std::collections::{HashMap, HashSet};

use pdf_core::{Dict, Document, Name, ObjRef, Object, parse_content};

/// The resource categories content names, and so the ones that can be left out.
const CATEGORIES: [&[u8]; 7] = [
    b"Font",
    b"XObject",
    b"ExtGState",
    b"ColorSpace",
    b"Pattern",
    b"Shading",
    b"Properties",
];

/// A resource as content names it: its category and its name there.
type Use = (&'static [u8], Name);

/// Leaves out of each page's resources what neither its content, nor what that content draws,
/// nor its annotations name. A page with anything that cannot be read keeps all of them.
pub(crate) fn resources(doc: &mut Document) -> pdf_core::Result<()> {
    let mut reader = Reader::default();
    for index in 0..doc.page_count()? {
        let mut page = doc.page(index)?;
        let Some(used) = reader.page(doc, &page) else {
            continue;
        };
        let mut left_out = false;
        for category in CATEGORIES {
            let Some(value) = page.resources.get(category) else {
                continue;
            };
            let Some(entries) = doc.resolve_dict(value)? else {
                continue;
            };
            let mut kept = Dict::new();
            for (name, value) in entries.iter() {
                // The page's default colour spaces apply without being named.
                if used.contains(&(category, name.clone()))
                    || (category == b"ColorSpace" && name.as_bytes().starts_with(b"Default"))
                {
                    kept.insert(name.clone(), value.clone());
                }
            }
            if kept.len() < entries.len() {
                left_out = true;
                page.resources.insert(category, kept);
            }
        }
        if left_out {
            let Some(mut dict) = doc.get(page.id)?.as_dict().cloned() else {
                continue;
            };
            dict.insert("Resources", page.resources);
            doc.set(page.id, dict);
        }
    }
    Ok(())
}

/// Reads what content names. Everything returns `None` for content that cannot be read whole.
#[derive(Default)]
struct Reader {
    /// What each object drawn so far names that its own resources do not hold, and so looks for
    /// where it is drawn; `None` while it is being read.
    open: HashMap<ObjRef, Option<HashSet<Use>>>,
}

impl Reader {
    /// What page `page` uses of its resources.
    fn page(&mut self, doc: &Document, page: &pdf_core::Page) -> Option<HashSet<Use>> {
        let mut named = names(doc, &doc.page_content(page).ok()?)?;
        let group = doc.resolve_key(&page.dict, b"Group").ok()?;
        spaces(
            doc,
            group.as_dict().and_then(|group| group.get(b"CS")),
            &mut named,
        )?;
        let annotations = doc.resolve_key(&page.dict, b"Annots").ok()?;
        for annotation in annotations.as_array().unwrap_or(&[]) {
            let Some(annotation) = doc.resolve_dict(annotation).ok()? else {
                continue;
            };
            let looks = doc.resolve_key(&annotation, b"AP").ok()?;
            for (_, look) in looks.as_dict().into_iter().flat_map(Dict::iter) {
                match doc.resolve(look).ok()? {
                    Object::Stream(_) => named.extend(self.drawn(doc, look)?),
                    Object::Dict(states) => {
                        for (_, state) in states.iter() {
                            named.extend(self.drawn(doc, state)?);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(self.follow(doc, named, Some(&page.resources))?.0)
    }

    /// Follows `named` through `resources`: the ones it holds that are used, and the ones it
    /// does not hold.
    fn follow(
        &mut self,
        doc: &Document,
        named: HashSet<Use>,
        resources: Option<&Dict>,
    ) -> Option<(HashSet<Use>, HashSet<Use>)> {
        let mut categories: HashMap<&[u8], Option<Dict>> = HashMap::new();
        let (mut held, mut open) = (HashSet::new(), HashSet::new());
        let mut queue: Vec<Use> = named.into_iter().collect();
        while let Some(used) = queue.pop() {
            if held.contains(&used) || open.contains(&used) {
                continue;
            }
            let (category, name) = &used;
            if !categories.contains_key(category) {
                let entries = match resources.and_then(|resources| resources.get(category)) {
                    Some(value) => doc.resolve_dict(value).ok()?,
                    None => None,
                };
                categories.insert(category, entries);
            }
            let value = categories[category]
                .as_ref()
                .and_then(|entries| entries.get(name.as_bytes()));
            match value {
                Some(value) => {
                    queue.extend(self.drawn(doc, value)?);
                    held.insert(used);
                }
                None => {
                    open.insert(used);
                }
            }
        }
        Some((held, open))
    }

    /// What drawing with the resource `object` looks for outside its own resources.
    fn drawn(&mut self, doc: &Document, object: &Object) -> Option<HashSet<Use>> {
        pdf_host::stack::check().ok()?;
        let id = object.as_reference();
        if let Some(open) = id.and_then(|id| self.open.get(&id)) {
            // One that draws itself never reads to an end.
            return open.clone();
        }
        if let Some(id) = id {
            self.open.insert(id, None);
        }
        let open = self.read(doc, &doc.resolve(object).ok()?)?;
        if let Some(id) = id {
            self.open.insert(id, Some(open.clone()));
        }
        Some(open)
    }

    fn read(&mut self, doc: &Document, object: &Object) -> Option<HashSet<Use>> {
        let (dict, contents) = match object {
            Object::Stream(stream)
                if stream.dict.get_name(b"Subtype") == Some(b"Image")
                    || stream.dict.contains_key(b"ShadingType") =>
            {
                let mut open = HashSet::new();
                spaces(doc, stream.dict.get(b"ColorSpace"), &mut open)?;
                return Some(open);
            }
            // A colour space.
            Object::Array(_) | Object::Name(_) => {
                let mut open = HashSet::new();
                spaces(doc, Some(object), &mut open)?;
                return Some(open);
            }
            // A form or a tiling pattern.
            Object::Stream(stream) => (&stream.dict, vec![doc.decode_stream(stream).ok()?.data]),
            Object::Dict(font) if font.get_name(b"Subtype") == Some(b"Type3") => {
                let mut contents = Vec::new();
                let procedures = doc.resolve_key(font, b"CharProcs").ok()?;
                for (_, glyph) in procedures.as_dict().into_iter().flat_map(Dict::iter) {
                    if let Some(glyph) = doc.resolve_stream(glyph).ok()? {
                        contents.push(doc.decode_stream(&glyph).ok()?.data);
                    }
                }
                (font, contents)
            }
            // A graphics state, whose soft mask draws a form; a shading; a pattern of one.
            Object::Dict(other) => {
                let mut open = HashSet::new();
                spaces(doc, other.get(b"ColorSpace"), &mut open)?;
                let mask = doc.resolve_key(other, b"SMask").ok()?;
                let group = mask.as_dict().and_then(|mask| mask.get(b"G"));
                let parts = [group, other.get(b"Shading"), other.get(b"ExtGState")];
                for part in parts.into_iter().flatten() {
                    open.extend(self.drawn(doc, part)?);
                }
                return Some(open);
            }
            _ => return Some(HashSet::new()),
        };
        let mut named = HashSet::new();
        for content in contents {
            named.extend(names(doc, &content)?);
        }
        let group = doc.resolve_key(dict, b"Group").ok()?;
        spaces(
            doc,
            group.as_dict().and_then(|group| group.get(b"CS")),
            &mut named,
        )?;
        let resources = match dict.get(b"Resources") {
            Some(value) => doc.resolve_dict(value).ok()?,
            None => None,
        };
        Some(self.follow(doc, named, resources.as_ref())?.1)
    }
}

/// Adds to `named` every name the colour space `value` holds, at any depth: the space under an
/// Indexed one, a Separation's alternate. The names of families and colorants among them are
/// in no resources, and so keep nothing.
fn spaces(doc: &Document, value: Option<&Object>, named: &mut HashSet<Use>) -> Option<()> {
    let mut left: Vec<Object> = value.cloned().into_iter().collect();
    let mut seen = HashSet::new();
    while let Some(value) = left.pop() {
        if value.as_reference().is_some_and(|id| !seen.insert(id)) {
            continue;
        }
        match doc.resolve(&value).ok()? {
            Object::Name(name) => {
                named.insert((b"ColorSpace", name));
            }
            Object::Array(parts) => left.extend(parts),
            // A DeviceN space's colorants.
            Object::Dict(parts) => left.extend(parts.iter().map(|(_, part)| part.clone())),
            _ => {}
        }
    }
    Some(())
}

/// The resources the operations of `content` name.
fn names(doc: &Document, content: &[u8]) -> Option<HashSet<Use>> {
    let mut named = HashSet::new();
    for operation in parse_content(content).ok()? {
        let operands = operation.operands.as_slice();
        let (category, operand): (&'static [u8], _) = match operation.operator.as_slice() {
            b"Tf" => (b"Font", operands.first()),
            b"Do" => (b"XObject", operands.first()),
            b"gs" => (b"ExtGState", operands.first()),
            b"cs" | b"CS" => (b"ColorSpace", operands.first()),
            b"sh" => (b"Shading", operands.first()),
            b"scn" | b"SCN" => (b"Pattern", operands.last()),
            b"BDC" | b"DP" => (b"Properties", operands.get(1)),
            b"BI" => {
                let image = operation.inline_image().map(|image| &image.dict);
                let space = image.and_then(|dict| dict.get(b"CS").or(dict.get(b"ColorSpace")));
                spaces(doc, space, &mut named)?;
                continue;
            }
            _ => continue,
        };
        if let Some(Object::Name(name)) = operand {
            named.insert((category, name.clone()));
        }
    }
    Some(named)
}
