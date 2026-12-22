//! Emits page content, TrueType subsets, image XObjects, gradients, annotations, and outline
//! trees for finished pages.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use goat_common::GoatError;
use pdf_codec::PdfColorSpace;
use pdf_core::{Dict, Document, ObjRef, Object, PdfDate, PdfString, SaveOptions, Stream};
use pdf_font::{GlyphMapping, embed_truetype};

use super::boxes::Link;
use super::draw::{Cap, Gradient, GradientKind, Join, Matrix, Paint, PathOp, Stroke};
use super::fonts::Fonts;
use super::image::{Images, Pixels};
use super::layout::{Group, Item, Shape};
use super::paged::PageOut;
use super::shaping::Unicode;
use super::style::Color;
use super::svg;
use crate::pdf_error;

struct EmbeddedFont {
    reference: ObjRef,
    codes: HashMap<(u16, Unicode), (u16, f32)>,
}

fn array(values: impl IntoIterator<Item = f32>) -> Object {
    Object::Array(values.into_iter().map(Object::from).collect())
}

fn embed_font(
    doc: &mut Document,
    fonts: &Fonts,
    face: usize,
    chars: &BTreeMap<(u16, Unicode), ()>,
) -> Result<EmbeddedFont, GoatError> {
    let face = &fonts.faces[face];
    let unicode: Vec<String> = chars.keys().map(|(_, source)| source.text()).collect();
    let mut mappings = Vec::with_capacity(chars.len());
    let mut codes = HashMap::with_capacity(chars.len());
    for (index, ((gid, source), text)) in chars.keys().zip(&unicode).enumerate() {
        let code = u16::try_from(index)
            .map_err(|_| GoatError::message("too many distinct characters in one font"))?;
        mappings.push(GlyphMapping {
            code,
            glyph_id: *gid,
            unicode: text,
        });
        codes.insert(
            (*gid, source.clone()),
            (code, face.advance_em(*gid) * 1000.0),
        );
    }
    let reference = embed_truetype(doc, &face.font, &mappings)
        .map_err(|error| GoatError::message(error.to_string()))?;
    Ok(EmbeddedFont { reference, codes })
}

fn embed_images(doc: &mut Document, images: Images, used: &[bool]) -> Vec<Option<ObjRef>> {
    let mut references = Vec::with_capacity(images.list.len());
    for (index, image) in images.list.into_iter().enumerate() {
        if !used.get(index).copied().unwrap_or(false) {
            references.push(None);
            continue;
        }
        let mut dict = Dict::new();
        dict.insert("Type", Object::name("XObject"));
        dict.insert("Subtype", Object::name("Image"));
        dict.insert("Width", image.width);
        dict.insert("Height", image.height);
        dict.insert("BitsPerComponent", 8);
        let data = match image.pixels {
            Pixels::Jpeg {
                data,
                color_space,
                inverted,
            } => {
                dict.insert("Filter", Object::name("DCTDecode"));
                dict.insert(
                    "ColorSpace",
                    Object::name(match color_space {
                        PdfColorSpace::DeviceGray => "DeviceGray",
                        PdfColorSpace::DeviceRGB => "DeviceRGB",
                        PdfColorSpace::DeviceCMYK => "DeviceCMYK",
                    }),
                );
                if inverted {
                    dict.insert("Decode", array([1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 0.0]));
                }
                data
            }
            Pixels::Raw {
                samples,
                gray,
                alpha,
            } => {
                dict.insert(
                    "ColorSpace",
                    Object::name(if gray { "DeviceGray" } else { "DeviceRGB" }),
                );
                if let Some(alpha) = alpha {
                    let mut mask = Dict::new();
                    mask.insert("Type", Object::name("XObject"));
                    mask.insert("Subtype", Object::name("Image"));
                    mask.insert("Width", image.width);
                    mask.insert("Height", image.height);
                    mask.insert("BitsPerComponent", 8);
                    mask.insert("ColorSpace", Object::name("DeviceGray"));
                    dict.insert("SMask", doc.add(Stream::new(mask, alpha)));
                }
                samples
            }
        };
        references.push(Some(doc.add(Stream::new(dict, data))));
    }
    references
}

#[derive(Clone, Copy)]
struct Destination {
    page: usize,
    x: f32,
    y: f32,
}

fn dest_object(dest: Destination, pages: &[ObjRef]) -> Object {
    Object::Array(vec![
        Object::Reference(pages[dest.page]),
        Object::name("XYZ"),
        Object::from(dest.x),
        Object::from(dest.y),
        Object::Integer(0),
    ])
}

struct Bookmark {
    level: u8,
    title: String,
    dest: Destination,
}

/// Document information.
#[derive(Clone, Debug, Default)]
pub struct Info {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
}

/// What the pages need from the document's resources.
#[derive(Default)]
struct Usage {
    glyphs: BTreeMap<usize, BTreeMap<(u16, Unicode), ()>>,
    alphas: BTreeMap<u32, usize>,
    images: Vec<bool>,
    /// Gradients by the address of their shared definition, numbered in order of use.
    gradients: Vec<std::rc::Rc<Gradient>>,
}

impl Usage {
    fn alpha(&mut self, alpha: f32) {
        if alpha < 1.0 {
            let next = self.alphas.len();
            self.alphas.entry(alpha.to_bits()).or_insert(next);
        }
    }

    /// Notes what `items`, and the items of every group among them however deeply
    /// nested, use; walked without recursion, as groups nest without limit in a file.
    fn visit(&mut self, items: &[Item], image_text: &[Vec<svg::Glyph>]) {
        let mut pending: Vec<&Item> = items.iter().rev().collect();
        while let Some(item) = pending.pop() {
            if let Item::Group(group) = item {
                self.alpha(group.alpha);
                pending.extend(group.items.iter().rev());
            } else {
                self.visit_one(item, image_text);
            }
        }
    }

    fn visit_one(&mut self, item: &Item, image_text: &[Vec<svg::Glyph>]) {
        match item {
            Item::Text {
                face,
                glyphs,
                color,
                ..
            } => {
                let chars = self.glyphs.entry(*face).or_default();
                for glyph in glyphs {
                    chars.entry((glyph.gid, glyph.unicode.clone())).or_default();
                }
                self.alpha(color.a);
            }
            Item::Image { id, .. } => {
                if *id >= self.images.len() {
                    self.images.resize(*id + 1, false);
                }
                self.images[*id] = true;
                for glyph in image_text.get(*id).into_iter().flatten() {
                    self.glyphs
                        .entry(glyph.face)
                        .or_default()
                        .entry((glyph.gid, glyph.unicode.clone()))
                        .or_default();
                }
            }
            Item::Rect { color, .. } | Item::Dashes { color, .. } => self.alpha(color.a),
            Item::Path { shape, .. } => {
                match &shape.fill {
                    Some(Paint::Solid(color)) => self.alpha(color.a),
                    Some(Paint::Gradient(gradient)) => {
                        if !self
                            .gradients
                            .iter()
                            .any(|known| std::rc::Rc::ptr_eq(known, gradient))
                        {
                            self.gradients.push(std::rc::Rc::clone(gradient));
                        }
                        if let Opacity::Uniform(alpha) = opacity(gradient) {
                            self.alpha(alpha);
                        }
                    }
                    None => {}
                }
                if let Some(stroke) = &shape.stroke {
                    self.alpha(stroke.color.a);
                }
            }
            _ => {}
        }
    }
}

/// Where the anchors, bookmarks, and links of a page are, in page coordinates: those of a
/// group moved by its position when the group is not turned or scaled.
fn marks<'i>(items: &'i [Item], out: &mut Vec<(f32, f32, &'i Item)>) {
    let mut pending: Vec<(f32, f32, &Item)> = items.iter().rev().map(|i| (0.0, 0.0, i)).collect();
    while let Some((dx, dy, item)) = pending.pop() {
        match item {
            Item::Anchor { .. } | Item::Bookmark { .. } | Item::Link { .. } => {
                out.push((dx, dy, item));
            }
            Item::Group(group) if group.transform.is_identity() => {
                let (x, y) = (dx + group.x, dy + group.y);
                pending.extend(group.items.iter().rev().map(|i| (x, y, i)));
            }
            _ => {}
        }
    }
}

pub fn write(
    pages: Vec<PageOut>,
    fonts: &Fonts,
    mut images: Images,
    info: &Info,
) -> Result<Vec<u8>, GoatError> {
    let image_text: Vec<_> = images
        .list
        .iter_mut()
        .map(|image| std::mem::take(&mut image.text))
        .collect();
    let mut usage = Usage::default();
    for page in &pages {
        if page.background.visible() {
            usage.alpha(page.background.a);
        }
        usage.visit(&page.items, &image_text);
    }
    let mut doc = Document::new();
    let page_refs: Vec<ObjRef> = pages.iter().map(|_| doc.reserve()).collect();
    let mut anchors = HashMap::new();
    let mut bookmarks = Vec::new();
    let mut page_marks = Vec::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        let mut found = Vec::new();
        marks(&page.items, &mut found);
        let destination = |x: f32, y: f32| Destination {
            page: index,
            x: x * 0.75,
            y: (page.height - y) * 0.75,
        };
        for &(dx, dy, item) in &found {
            match item {
                Item::Anchor { x, y, name } => {
                    anchors
                        .entry(name.clone())
                        .or_insert_with(|| destination(dx + x, dy + y));
                }
                Item::Bookmark { x, y, level, title } => bookmarks.push(Bookmark {
                    level: *level,
                    title: title.clone(),
                    dest: destination(dx + x, dy + y),
                }),
                _ => {}
            }
        }
        page_marks.push(
            found
                .into_iter()
                .filter_map(|(dx, dy, item)| match item {
                    Item::Link { x, y, w, h, target } => {
                        Some((dx + x, dy + y, *w, *h, target.clone()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
        );
    }
    let mut embedded = HashMap::new();
    let mut resources = Dict::new();
    let mut font_resources = Dict::new();
    for (id, chars) in &usage.glyphs {
        let font = embed_font(&mut doc, fonts, *id, chars)?;
        font_resources.insert(format!("F{id}"), font.reference);
        embedded.insert(*id, font);
    }
    resources.insert("Font", font_resources);
    let image_refs = embed_images(&mut doc, images, &usage.images);
    let mut xobjects = Dict::new();
    for (id, reference) in image_refs.into_iter().enumerate() {
        if let Some(reference) = reference {
            xobjects.insert(format!("Im{id}"), reference);
        }
    }
    resources.insert("XObject", xobjects);
    let mut states = Dict::new();
    for (&bits, &id) in &usage.alphas {
        let mut state = Dict::new();
        state.insert("Type", Object::name("ExtGState"));
        state.insert("ca", f32::from_bits(bits));
        state.insert("CA", f32::from_bits(bits));
        states.insert(format!("A{id}"), doc.add(state));
    }
    for (index, gradient) in usage.gradients.iter().enumerate() {
        if opacity(gradient) == Opacity::Varying {
            states.insert(format!("M{index}"), opacity_mask(&mut doc, gradient));
        }
    }
    resources.insert("ExtGState", states);
    let mut shadings = Dict::new();
    for (index, gradient) in usage.gradients.iter().enumerate() {
        let shading = shading(gradient);
        shadings.insert(format!("Sh{index}"), doc.add(shading));
    }
    resources.insert("Shading", shadings);
    let resources = doc.add(resources);
    let painter = Painter {
        fonts: &embedded,
        alphas: &usage.alphas,
        image_text: &image_text,
        gradients: &usage.gradients,
    };
    for (index, page) in pages.iter().enumerate() {
        let mut stream = String::new();
        if page.background.visible() {
            let c = page.background;
            let _ = writeln!(
                stream,
                "q {} {} {} rg 0 0 {} {} re f Q",
                c.r,
                c.g,
                c.b,
                page.width * 0.75,
                page.height * 0.75
            );
        }
        let _ = writeln!(stream, "q 0.75 0 0 -0.75 0 {} cm", page.height * 0.75);
        // Drawings behind the text first, then everything else in order.
        let behind = |item: &&Item| matches!(item, Item::Group(group) if group.behind);
        painter.paint(&mut stream, page.items.iter().filter(behind));
        painter.paint(&mut stream, page.items.iter().filter(|item| !behind(item)));
        stream.push_str("Q\n");
        let mut annotations = Vec::new();
        for (x, y, w, h, target) in &page_marks[index] {
            let top = (page.height - y) * 0.75;
            let left = x * 0.75;
            let mut annotation = Dict::new();
            annotation.insert("Type", Object::name("Annot"));
            annotation.insert("Subtype", Object::name("Link"));
            annotation.insert("Rect", array([left, top - h * 0.75, left + w * 0.75, top]));
            annotation.insert("Border", array([0.0, 0.0, 0.0]));
            annotation.insert("P", page_refs[index]);
            match target {
                Link::Anchor(name) => {
                    let Some(dest) = anchors.get(name) else {
                        continue;
                    };
                    annotation.insert("Dest", dest_object(*dest, &page_refs));
                }
                Link::Uri(uri) => {
                    let mut action = Dict::new();
                    action.insert("S", Object::name("URI"));
                    action.insert("URI", Object::string(uri.as_bytes()));
                    annotation.insert("A", action);
                }
            }
            annotations.push(Object::Reference(doc.add(annotation)));
        }
        let content = doc.add(Stream::new(Dict::new(), stream.into_bytes()));
        let mut dict = Dict::new();
        dict.insert("Type", Object::name("Page"));
        dict.insert(
            "MediaBox",
            array([0.0, 0.0, page.width * 0.75, page.height * 0.75]),
        );
        dict.insert("Contents", content);
        dict.insert("Resources", resources);
        if !annotations.is_empty() {
            dict.insert("Annots", Object::Array(annotations));
        }
        doc.set(page_refs[index], dict);
        doc.insert_page(index, page_refs[index])
            .map_err(pdf_error)?;
    }
    outlines(&mut doc, &bookmarks, &page_refs)?;
    let mut dict = Dict::new();
    for (key, value) in [
        ("Title", &info.title),
        ("Author", &info.author),
        ("Subject", &info.subject),
        ("Keywords", &info.keywords),
    ] {
        if !value.is_empty() {
            dict.insert(key, Object::text(value));
        }
    }
    dict.insert("Producer", Object::text("pdf-goat"));
    dict.insert("CreationDate", PdfString::literal(PdfDate::now().format()));
    doc.set_info(dict);
    doc.save_to_bytes(&SaveOptions {
        compress_streams: true,
        new_id: true,
        version: Some((1, 7)),
        ..SaveOptions::default()
    })
    .map_err(pdf_error)
}

/// How opaque a gradient's stops are.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Opacity {
    Opaque,
    /// Every stop as transparent as the others: one constant alpha.
    Uniform(f32),
    /// Stops of different opacity: painted through a soft mask.
    Varying,
}

fn opacity(gradient: &Gradient) -> Opacity {
    let mut alphas = gradient.stops.iter().map(|stop| stop.1.a);
    let Some(first) = alphas.next() else {
        return Opacity::Opaque;
    };
    if alphas.any(|alpha| (alpha - first).abs() > 1e-4) {
        Opacity::Varying
    } else if first < 1.0 {
        Opacity::Uniform(first)
    } else {
        Opacity::Opaque
    }
}

/// The soft mask of a gradient whose stops differ in opacity: a luminosity group that
/// paints the gradient's geometry in gray, each stop as light as it is opaque.
fn opacity_mask(doc: &mut Document, gradient: &Gradient) -> ObjRef {
    let gray = Gradient {
        kind: gradient.kind,
        stops: gradient
            .stops
            .iter()
            .map(|&(at, color)| {
                (
                    at,
                    Color {
                        r: color.a,
                        g: color.a,
                        b: color.a,
                        a: 1.0,
                    },
                )
            })
            .collect(),
    };
    let shading = doc.add(shading(&gray));
    let mut shadings = Dict::new();
    shadings.insert("S0", shading);
    let mut resources = Dict::new();
    resources.insert("Shading", shadings);
    let mut group = Dict::new();
    group.insert("Type", Object::name("Group"));
    group.insert("S", Object::name("Transparency"));
    group.insert("CS", Object::name("DeviceRGB"));
    let mut form = Dict::new();
    form.insert("Type", Object::name("XObject"));
    form.insert("Subtype", Object::name("Form"));
    // The mask covers everything the shading can reach; the path's clip bounds it.
    form.insert("BBox", array([-1.0e5, -1.0e5, 1.0e5, 1.0e5]));
    form.insert("Group", group);
    form.insert("Resources", resources);
    let form = doc.add(Stream::new(form, b"/S0 sh".to_vec()));
    let mut mask = Dict::new();
    mask.insert("Type", Object::name("Mask"));
    mask.insert("S", Object::name("Luminosity"));
    mask.insert("G", form);
    let mut state = Dict::new();
    state.insert("Type", Object::name("ExtGState"));
    state.insert("SMask", mask);
    doc.add(state)
}

/// An axial or radial shading over the gradient's stops in DeviceRGB.
fn shading(gradient: &Gradient) -> Dict {
    let mut stops: Vec<(f32, Color)> = gradient.stops.clone();
    stops.sort_by(|a, b| a.0.total_cmp(&b.0));
    if stops.is_empty() {
        stops.push((0.0, Color::BLACK));
    }
    let rgb = |c: Color| array([c.r, c.g, c.b]);
    let exponential = |from: Color, to: Color| {
        let mut function = Dict::new();
        function.insert("FunctionType", 2);
        function.insert("Domain", array([0.0, 1.0]));
        function.insert("C0", rgb(from));
        function.insert("C1", rgb(to));
        function.insert("N", 1);
        Object::Dict(function)
    };
    let first = stops[0];
    let last = stops[stops.len() - 1];
    let function = if stops.len() == 1 {
        exponential(first.1, first.1)
    } else {
        // A stitching function: one exponential piece between each pair of stops, over the
        // stops' own range, held flat before the first and after the last.
        let mut pieces = Vec::new();
        let mut bounds = Vec::new();
        let mut encode = Vec::new();
        let mut points = vec![(0.0f32, first.1)];
        points.extend(
            stops
                .iter()
                .map(|&(offset, color)| (offset.clamp(0.0, 1.0), color)),
        );
        points.push((1.0, last.1));
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if b.0 - a.0 <= 1e-6 {
                continue;
            }
            if !pieces.is_empty() {
                bounds.push(a.0);
            }
            pieces.push(exponential(a.1, b.1));
            encode.extend([0.0, 1.0]);
        }
        if pieces.is_empty() {
            exponential(first.1, first.1)
        } else {
            let mut function = Dict::new();
            function.insert("FunctionType", 3);
            function.insert("Domain", array([0.0, 1.0]));
            function.insert("Functions", Object::Array(pieces));
            function.insert("Bounds", array(bounds));
            function.insert("Encode", array(encode));
            Object::Dict(function)
        }
    };
    let mut dict = Dict::new();
    dict.insert("ColorSpace", Object::name("DeviceRGB"));
    match gradient.kind {
        GradientKind::Linear { from, to } => {
            dict.insert("ShadingType", 2);
            dict.insert("Coords", array([from.0, from.1, to.0, to.1]));
        }
        GradientKind::Radial { center, radius } => {
            dict.insert("ShadingType", 3);
            dict.insert(
                "Coords",
                array([
                    center.0,
                    center.1,
                    0.0,
                    center.0,
                    center.1,
                    radius.max(0.01),
                ]),
            );
        }
    }
    dict.insert("Function", function);
    dict.insert(
        "Extend",
        Object::Array(vec![Object::Bool(true), Object::Bool(true)]),
    );
    dict
}

struct Painter<'p> {
    fonts: &'p HashMap<usize, EmbeddedFont>,
    alphas: &'p BTreeMap<u32, usize>,
    image_text: &'p [Vec<svg::Glyph>],
    gradients: &'p [std::rc::Rc<Gradient>],
}

fn set_color(out: &mut String, color: Color, alphas: &BTreeMap<u32, usize>) {
    let _ = writeln!(out, "{} {} {} rg", color.r, color.g, color.b);
    if let Some(id) = alphas.get(&color.a.to_bits()) {
        let _ = writeln!(out, "/A{id} gs");
    }
}

fn path_ops(out: &mut String, ops: &[PathOp]) {
    for op in ops {
        let _ = match *op {
            PathOp::Move(x, y) => write!(out, "{x} {y} m "),
            PathOp::Line(x, y) => write!(out, "{x} {y} l "),
            PathOp::Cubic(a, b, c, d, e, f) => write!(out, "{a} {b} {c} {d} {e} {f} c "),
            PathOp::Close => write!(out, "h "),
        };
    }
}

fn stroke_state(out: &mut String, stroke: &Stroke, alphas: &BTreeMap<u32, usize>) {
    let c = stroke.color;
    let _ = write!(out, "{} {} {} RG {} w ", c.r, c.g, c.b, stroke.width);
    let _ = write!(
        out,
        "{} J {} j ",
        match stroke.cap {
            Cap::Butt => 0,
            Cap::Round => 1,
            Cap::Square => 2,
        },
        match stroke.join {
            Join::Miter => 0,
            Join::Round => 1,
            Join::Bevel => 2,
        }
    );
    if !stroke.dash.is_empty() && stroke.dash.iter().any(|&length| length > 0.0) {
        out.push('[');
        for length in &stroke.dash {
            let _ = write!(out, "{length} ");
        }
        out.push_str("] 0 d ");
    }
    if let Some(id) = alphas.get(&c.a.to_bits()) {
        let _ = write!(out, "/A{id} gs ");
    }
}

impl Painter<'_> {
    /// Paints `items` in order, each group's items inside its saved state; walked without
    /// recursion, as groups nest without limit in a file.
    fn paint<'i>(&self, out: &mut String, items: impl DoubleEndedIterator<Item = &'i Item>) {
        // `None` closes the group opened before its items.
        let mut pending: Vec<Option<&Item>> = items.rev().map(Some).collect();
        while let Some(step) = pending.pop() {
            match step {
                None => out.push_str("Q\n"),
                Some(Item::Group(group)) => {
                    if group.alpha <= 0.0 {
                        continue;
                    }
                    self.open_group(out, group);
                    pending.push(None);
                    pending.extend(group.items.iter().rev().map(Some));
                }
                Some(Item::Path { x, y, shape }) => self.path(out, *x, *y, shape),
                Some(item) => paint(out, item, self.fonts, self.alphas, self.image_text),
            }
        }
    }

    fn open_group(&self, out: &mut String, group: &Group) {
        out.push_str("q\n");
        let _ = writeln!(out, "1 0 0 1 {} {} cm", group.x, group.y);
        if !group.transform.is_identity() {
            let Matrix([a, b, c, d, e, f]) = group.transform;
            let _ = writeln!(out, "{a} {b} {c} {d} {e} {f} cm");
        }
        if let Some(clip) = &group.clip {
            path_ops(out, &clip.ops);
            out.push_str("W n\n");
        }
        if let Some(id) = self.alphas.get(&group.alpha.to_bits()) {
            let _ = writeln!(out, "/A{id} gs");
        }
    }

    fn path(&self, out: &mut String, x: f32, y: f32, shape: &Shape) {
        if shape.path.ops.is_empty() {
            return;
        }
        let rule = if shape.even_odd { "*" } else { "" };
        out.push_str("q\n");
        let _ = writeln!(out, "1 0 0 1 {x} {y} cm");
        match &shape.fill {
            Some(Paint::Solid(color)) if color.visible() => {
                set_color(out, *color, self.alphas);
                path_ops(out, &shape.path.ops);
                let _ = writeln!(out, "f{rule}");
            }
            Some(Paint::Gradient(gradient)) => {
                if let Some(index) = self
                    .gradients
                    .iter()
                    .position(|known| std::rc::Rc::ptr_eq(known, gradient))
                {
                    out.push_str("q ");
                    path_ops(out, &shape.path.ops);
                    let _ = write!(out, "W{rule} n ");
                    match opacity(gradient) {
                        Opacity::Varying => {
                            let _ = write!(out, "/M{index} gs ");
                        }
                        Opacity::Uniform(alpha) => {
                            if let Some(id) = self.alphas.get(&alpha.to_bits()) {
                                let _ = write!(out, "/A{id} gs ");
                            }
                        }
                        Opacity::Opaque => {}
                    }
                    let _ = writeln!(out, "/Sh{index} sh Q");
                }
            }
            _ => {}
        }
        if let Some(stroke) = &shape.stroke
            && stroke.width > 0.0
            && stroke.color.visible()
        {
            stroke_state(out, stroke, self.alphas);
            path_ops(out, &shape.path.ops);
            out.push_str("S\n");
        }
        out.push_str("Q\n");
    }
}

fn paint(
    out: &mut String,
    item: &Item,
    fonts: &HashMap<usize, EmbeddedFont>,
    alphas: &BTreeMap<u32, usize>,
    image_text: &[Vec<svg::Glyph>],
) {
    match item {
        Item::Dashes {
            x,
            y,
            w,
            h,
            dash,
            horizontal,
            color,
        } if *w > 0.0 && *h > 0.0 && *dash > 0.0 && color.visible() => {
            // One stroke along the band's middle, as thick as the band, in dashes as long
            // as the gaps between them.
            out.push_str("q\n");
            set_color(out, *color, alphas);
            let _ = writeln!(out, "{} {} {} RG", color.r, color.g, color.b);
            let (width, from, to) = if *horizontal {
                (h, (*x, y + h / 2.0), (x + w, y + h / 2.0))
            } else {
                (w, (x + w / 2.0, *y), (x + w / 2.0, y + h))
            };
            let _ = writeln!(
                out,
                "{width} w [{dash} {dash}] 0 d {} {} m {} {} l S\nQ",
                from.0, from.1, to.0, to.1
            );
        }
        Item::Rect {
            x,
            y,
            w,
            h,
            color,
            radius,
        } if *w > 0.0 && *h > 0.0 && color.visible() => {
            out.push_str("q\n");
            set_color(out, *color, alphas);
            let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
            if r == 0.0 {
                let _ = writeln!(out, "{x} {y} {w} {h} re f");
            } else {
                let k = r * 0.552_284_8;
                let (right, bottom) = (x + w, y + h);
                let _ = writeln!(
                    out,
                    "{} {} m {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c {} {} l {} {} {} {} {} {} c f",
                    x + r,
                    y,
                    right - r,
                    y,
                    right - r + k,
                    y,
                    right,
                    y + r - k,
                    right,
                    y + r,
                    right,
                    bottom - r,
                    right,
                    bottom - r + k,
                    right - r + k,
                    bottom,
                    right - r,
                    bottom,
                    x + r,
                    bottom,
                    x + r - k,
                    bottom,
                    x,
                    bottom - r + k,
                    x,
                    bottom - r,
                    x,
                    y + r,
                    x,
                    y + r - k,
                    x + r - k,
                    y,
                    x + r,
                    y
                );
            }
            out.push_str("Q\n");
        }
        Item::Image { x, y, w, h, id } => {
            let _ = writeln!(out, "q {w} 0 0 {} {x} {} cm /Im{id} Do Q", -h, y + h);
            if !image_text[*id].is_empty() {
                let _ = write!(out, "q {w} 0 0 {h} {x} {y} cm BT 3 Tr ");
                let mut current = None;
                for glyph in &image_text[*id] {
                    let font = &fonts[&glyph.face];
                    let (code, _) = font.codes[&(glyph.gid, glyph.unicode.clone())];
                    if current != Some(glyph.face) {
                        let _ = write!(out, "/F{} 1 Tf ", glyph.face);
                        current = Some(glyph.face);
                    }
                    if glyph.unicode == Unicode::Empty {
                        out.push_str("/Span << /ActualText <FEFF> >> BDC ");
                    }
                    let t = glyph.transform;
                    let _ = write!(
                        out,
                        "{} {} {} {} {} {} Tm <{code:04X}> Tj ",
                        t.sx, t.ky, t.kx, t.sy, t.tx, t.ty
                    );
                    if glyph.unicode == Unicode::Empty {
                        out.push_str("EMC ");
                    }
                }
                out.push_str("ET Q\n");
            }
        }
        Item::Text {
            x,
            y,
            face,
            size,
            color,
            glyphs,
            ..
        } if *size > 0.0 => {
            let Some(font) = fonts.get(face) else { return };
            out.push_str("q\n");
            set_color(out, *color, alphas);
            let _ = write!(out, "BT /F{face} {size} Tf ");
            if glyphs
                .iter()
                .all(|glyph| glyph.y_offset == 0.0 && glyph.unicode != Unicode::Empty)
            {
                let start = x + glyphs.first().map_or(0.0, |glyph| glyph.x_offset);
                let _ = write!(out, "1 0 0 -1 {start} {y} Tm [");
                for (index, glyph) in glyphs.iter().enumerate() {
                    let (code, nominal) = font.codes[&(glyph.gid, glyph.unicode.clone())];
                    let _ = write!(out, "<{code:04X}>");
                    let next_offset = glyphs.get(index + 1).map_or(0.0, |next| next.x_offset);
                    let adjust =
                        nominal - (glyph.advance + next_offset - glyph.x_offset) / size * 1000.0;
                    if adjust.abs() > 0.001 {
                        let _ = write!(out, " {adjust:.4} ");
                    }
                }
                out.push_str("] TJ ");
            } else {
                let mut advance = 0.0;
                for glyph in glyphs {
                    let (code, _) = font.codes[&(glyph.gid, glyph.unicode.clone())];
                    if glyph.unicode == Unicode::Empty {
                        out.push_str("/Span << /ActualText <FEFF> >> BDC ");
                    }
                    let _ = write!(
                        out,
                        "1 0 0 -1 {} {} Tm <{code:04X}> Tj ",
                        x + advance + glyph.x_offset,
                        y - glyph.y_offset
                    );
                    if glyph.unicode == Unicode::Empty {
                        out.push_str("EMC ");
                    }
                    advance += glyph.advance;
                }
            }
            out.push_str("ET Q\n");
        }
        _ => {}
    }
}

fn outlines(doc: &mut Document, bookmarks: &[Bookmark], pages: &[ObjRef]) -> Result<(), GoatError> {
    if bookmarks.is_empty() {
        return Ok(());
    }
    let root = doc.reserve();
    let references: Vec<ObjRef> = bookmarks.iter().map(|_| doc.reserve()).collect();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); bookmarks.len() + 1];
    let mut parents = Vec::with_capacity(bookmarks.len());
    let mut stack: Vec<usize> = Vec::new();
    for (index, bookmark) in bookmarks.iter().enumerate() {
        while stack
            .last()
            .is_some_and(|&parent| bookmarks[parent].level >= bookmark.level)
        {
            stack.pop();
        }
        let parent = stack.last().map_or(bookmarks.len(), |&parent| parent);
        parents.push(parent);
        children[parent].push(index);
        stack.push(index);
    }
    let mut counts = vec![0usize; bookmarks.len() + 1];
    for index in (0..bookmarks.len()).rev() {
        counts[parents[index]] += counts[index] + 1;
    }
    for (parent, siblings) in children.iter().enumerate() {
        for (position, &index) in siblings.iter().enumerate() {
            let bookmark = &bookmarks[index];
            let mut dict = Dict::new();
            dict.insert("Title", Object::text(&bookmark.title));
            dict.insert(
                "Parent",
                if parent == bookmarks.len() {
                    root
                } else {
                    references[parent]
                },
            );
            dict.insert("Dest", dest_object(bookmark.dest, pages));
            if position > 0 {
                dict.insert("Prev", references[siblings[position - 1]]);
            }
            if let Some(&next) = siblings.get(position + 1) {
                dict.insert("Next", references[next]);
            }
            if let (Some(&first), Some(&last)) = (children[index].first(), children[index].last()) {
                dict.insert("First", references[first]);
                dict.insert("Last", references[last]);
                dict.insert("Count", counts[index]);
            }
            doc.set(references[index], dict);
        }
    }
    let mut dict = Dict::new();
    dict.insert("Type", Object::name("Outlines"));
    dict.insert("Count", bookmarks.len());
    if let (Some(&first), Some(&last)) = (
        children[bookmarks.len()].first(),
        children[bookmarks.len()].last(),
    ) {
        dict.insert("First", references[first]);
        dict.insert("Last", references[last]);
    }
    doc.set(root, dict);
    let reference = doc.catalog_ref().map_err(pdf_error)?;
    let mut catalog = doc.catalog().map_err(pdf_error)?;
    catalog.insert("Outlines", root);
    doc.set(reference, catalog);
    Ok(())
}
