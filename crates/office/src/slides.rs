//! PresentationML decks drawn as PDF, one page per shown slide: backgrounds and shapes
//! inherited from slide masters and layouts, placeholders taking their position, text
//! styles, and body settings from the placeholders they fill, and every slide shape.

use std::collections::HashMap;
use std::rc::Rc;

use goat_common::GoatError;
use pdf_compose::print::{Color, Composer, Item, PageOut};

use crate::drawing::{self, Ctx, Fill, emu};
use crate::package::{Package, Rels};
use crate::report::Warnings;
use crate::shapes::Parent;
use crate::text::{BodyProps, Inherited, Levels};
use crate::theme::Theme;
use crate::xml::{NodeId, Ns, Xml};

/// A part read once: its XML and relationships.
struct Part {
    name: String,
    xml: Xml,
    rels: Rels,
}

fn read_part(package: &Package, name: &str) -> Result<Part, GoatError> {
    Ok(Part {
        name: name.to_owned(),
        xml: package.xml(name)?,
        rels: package.rels(name)?,
    })
}

/// A master or layout: its part, and its theme for a master.
struct Master {
    part: Part,
    theme: Rc<Theme>,
}

/// A placeholder's kind and index.
#[derive(Clone, Debug)]
struct Placeholder {
    kind: String,
    index: Option<String>,
}

fn placeholder(xml: &Xml, node: NodeId) -> Option<Placeholder> {
    let nv = crate::shapes::non_visual(xml, node)?;
    let nv_pr = xml.children(nv).find(|&c| xml.local(c) == "nvPr")?;
    let ph = xml.child(nv_pr, Ns::P, "ph")?;
    Some(Placeholder {
        kind: xml
            .attr(ph, Ns::None, "type")
            .map_or_else(|| "obj".to_owned(), |t| t.into_owned()),
        index: xml.attr(ph, Ns::None, "idx").map(|i| i.into_owned()),
    })
}

/// The kind a master placeholder of this kind has.
fn master_kind(kind: &str) -> &str {
    match kind {
        "ctrTitle" | "title" => "title",
        "dt" | "ftr" | "sldNum" | "hdr" => kind,
        _ => "body",
    }
}

fn shape_tree(xml: &Xml) -> Option<NodeId> {
    let root = xml.root();
    xml.child(root, Ns::P, "cSld")
        .and_then(|c| xml.child(c, Ns::P, "spTree"))
}

/// The shape on `xml`'s tree filling a placeholder like `wanted`: by index, else by kind.
fn find_placeholder(xml: &Xml, wanted: &Placeholder, by_kind_only: bool) -> Option<NodeId> {
    let tree = shape_tree(xml)?;
    let shapes: Vec<(NodeId, Placeholder)> = xml
        .children(tree)
        .filter_map(|node| placeholder(xml, node).map(|ph| (node, ph)))
        .collect();
    if !by_kind_only
        && let Some(index) = &wanted.index
        && let Some((node, _)) = shapes
            .iter()
            .find(|(_, ph)| ph.index.as_ref() == Some(index))
    {
        return Some(*node);
    }
    let kind = master_kind(&wanted.kind);
    shapes
        .iter()
        .find(|(_, ph)| ph.kind == wanted.kind)
        .or_else(|| shapes.iter().find(|(_, ph)| master_kind(&ph.kind) == kind))
        .map(|(node, _)| *node)
}

/// The colour map of a master, with overrides from a layout and a slide.
fn color_map(master: &Xml, others: &[&Xml]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let read = |xml: &Xml, node: NodeId, map: &mut HashMap<String, String>| {
        for name in [
            "bg1", "tx1", "bg2", "tx2", "accent1", "accent2", "accent3", "accent4", "accent5",
            "accent6", "hlink", "folHlink",
        ] {
            if let Some(value) = xml.attr(node, Ns::None, name) {
                map.insert(name.to_owned(), value.into_owned());
            }
        }
    };
    if let Some(node) = xml_child(master, Ns::P, "clrMap") {
        read(master, node, &mut map);
    }
    for xml in others {
        let root = xml.root();
        if let Some(node) = xml
            .child(root, Ns::P, "clrMapOvr")
            .and_then(|o| xml.child(o, Ns::A, "overrideClrMapping"))
        {
            read(xml, node, &mut map);
        }
    }
    map
}

fn xml_child(xml: &Xml, ns: Ns, name: &str) -> Option<NodeId> {
    xml.child(xml.root(), ns, name)
}

/// The slide parts in show order.
fn slide_parts(presentation: &Part) -> Vec<String> {
    let xml = &presentation.xml;
    xml.child(xml.root(), Ns::P, "sldIdLst")
        .map(|list| {
            xml.children(list)
                .filter_map(|id| xml.attr(id, Ns::R, "id"))
                .filter_map(|id| presentation.rels.get(&id).map(|r| r.target.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The slide size in px.
fn slide_size(presentation: &Part) -> (f32, f32) {
    let xml = &presentation.xml;
    let size = xml.child(xml.root(), Ns::P, "sldSz");
    let dimension = |name: &str, default: f32| {
        size.and_then(|s| xml.attr(s, Ns::None, name))
            .map_or(default, |v| emu(&v))
            .max(1.0)
    };
    (dimension("cx", 960.0), dimension("cy", 720.0))
}

/// Draws every shown slide of the presentation whose main part is `main`.
pub fn render(
    package: &Package,
    main: &str,
    composer: &mut Composer,
) -> Result<Warnings, GoatError> {
    crate::fonts::register_substitutes(&mut composer.fonts);
    let presentation = read_part(package, main)?;
    let root = presentation.xml.root();
    let (width, height) = slide_size(&presentation);
    let first_number: usize = presentation
        .xml
        .attr(root, Ns::None, "firstSlideNum")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let slides = slide_parts(&presentation);
    let mut warnings = Warnings::default();
    let mut images = HashMap::new();
    let mut masters: HashMap<String, Rc<Master>> = HashMap::new();
    let mut layouts: HashMap<String, Rc<Part>> = HashMap::new();
    let mut hidden = 0usize;
    for (position, slide_name) in slides.iter().enumerate() {
        let slide = read_part(package, slide_name)?;
        let slide_root = slide.xml.root();
        if slide
            .xml
            .attr(slide_root, Ns::None, "show")
            .is_some_and(|v| v == "0" || v == "false")
        {
            hidden += 1;
            continue;
        }
        let Some(layout_name) = slide.rels.by_kind("slideLayout").map(|r| r.target.clone()) else {
            return crate::package::fail(format!("slide {slide_name} names no layout"));
        };
        let layout = match layouts.get(&layout_name) {
            Some(found) => Rc::clone(found),
            None => {
                let part = Rc::new(read_part(package, &layout_name)?);
                layouts.insert(layout_name.clone(), Rc::clone(&part));
                part
            }
        };
        let Some(master_name) = layout.rels.by_kind("slideMaster").map(|r| r.target.clone()) else {
            return crate::package::fail(format!("layout {layout_name} names no master"));
        };
        let master = match masters.get(&master_name) {
            Some(found) => Rc::clone(found),
            None => {
                let part = read_part(package, &master_name)?;
                let theme = Theme::load(
                    package,
                    part.rels.by_kind("theme").map(|rel| rel.target.as_str()),
                );
                let master = Rc::new(Master {
                    part,
                    theme: Rc::new(theme),
                });
                masters.insert(master_name.clone(), Rc::clone(&master));
                master
            }
        };
        let map = color_map(&master.part.xml, &[&layout.xml, &slide.xml]);
        let mut items = Vec::new();
        let number = first_number + position;
        // A drawing context over one of the slide's parts.
        macro_rules! ctx {
            ($part:expr) => {
                Ctx {
                    theme: &master.theme,
                    color_map: &map,
                    package,
                    part: &$part.name,
                    rels: &$part.rels,
                    fonts: &mut composer.fonts,
                    images: &mut composer.images,
                    cache: &mut images,
                    warnings: &mut warnings,
                }
            };
        }
        // The background: the slide's, else its layout's, else its master's.
        if let Some(part) = [&slide, layout.as_ref(), &master.part]
            .into_iter()
            .find(|part| background_node(&part.xml).is_some())
        {
            items.extend(background(&mut ctx!(part), &part.xml, width, height));
        }
        let shows_master = |xml: &Xml| {
            !xml.attr(xml.root(), Ns::None, "showMasterSp")
                .is_some_and(|v| v == "0" || v == "false")
        };
        let styles = slide_styles(
            &mut ctx!(master.part),
            &master.part.xml,
            &presentation.xml,
            number,
        );
        if shows_master(&slide.xml) && shows_master(&layout.xml) {
            items.extend(decoration(
                &mut ctx!(master.part),
                &master.part.xml,
                &styles,
            ));
        }
        if shows_master(&slide.xml) {
            items.extend(decoration(&mut ctx!(layout), &layout.xml, &styles));
        }
        if let Some(tree) = shape_tree(&slide.xml) {
            let mut ctx = ctx!(slide);
            for node in slide.xml.children(tree) {
                items.extend(slide_shape(
                    &mut ctx,
                    &slide.xml,
                    node,
                    &layout,
                    &master.part,
                    &styles,
                ));
            }
        }
        composer.page(PageOut {
            width,
            height,
            background: Color {
                r: 1.0,
                g: 1.0,
                b: 1.0,
                a: 1.0,
            },
            items,
        });
    }
    if hidden > 0 {
        warnings.note(&format!(
            "{hidden} hidden slide{} not drawn, as PowerPoint leaves them out",
            if hidden == 1 { " is" } else { "s are" }
        ));
    }
    let notes = slides.iter().any(|name| {
        package
            .rels(name)
            .is_ok_and(|rels| rels.by_kind("notesSlide").is_some())
    });
    if notes {
        warnings.note("speaker notes are not drawn; the slides print without them");
    }
    Ok(warnings)
}

/// The text of every paragraph of a text body, one string per paragraph with its level.
fn paragraphs(xml: &Xml, body: NodeId) -> Vec<(usize, String)> {
    xml.children_named(body, Ns::A, "p")
        .map(|p| {
            let level = xml
                .child(p, Ns::A, "pPr")
                .and_then(|ppr| xml.attr(ppr, Ns::None, "lvl"))
                .and_then(|l| l.parse().ok())
                .unwrap_or(0);
            let mut text = String::new();
            for child in xml.children(p) {
                match xml.local(child) {
                    "r" | "fld" => {
                        for t in xml.children_named(child, Ns::A, "t") {
                            text.push_str(&xml.text(t));
                        }
                    }
                    "br" => text.push('\n'),
                    _ => {}
                }
            }
            (level, text)
        })
        .collect()
}

fn pt(px: f32) -> serde_json::Value {
    serde_json::json!((px * 0.75 * 100.0).round() / 100.0)
}

/// A shape as JSON: what it is, where it is, and its text, table, picture, or chart.
fn shape_json(
    xml: &Xml,
    node: NodeId,
    rels: &Rels,
    inherited: Option<drawing::Xfrm>,
    at: &str,
) -> Result<Option<serde_json::Value>, GoatError> {
    use serde_json::{Map, Value, json};
    if pdf_host::stack::check().is_err() {
        return crate::package::fail("the slide groups shapes deeper than the stack holds");
    }
    let local = xml.local(node);
    let kind = match local {
        "sp" => "shape",
        "pic" => "picture",
        "grpSp" => "group",
        "cxnSp" => "connector",
        "graphicFrame" => "frame",
        "AlternateContent" => {
            let choice = xml
                .children(node)
                .find(|&c| xml.local(c) == "Fallback")
                .or_else(|| xml.children(node).find(|&c| xml.local(c) == "Choice"));
            return match choice.and_then(|choice| xml.children(choice).next()) {
                Some(inner) => shape_json(xml, inner, rels, inherited, at),
                None => Ok(None),
            };
        }
        _ => return Ok(None),
    };
    let Some(c_nv) = crate::shapes::non_visual(xml, node)
        .and_then(|nv| xml.children(nv).find(|&c| xml.local(c) == "cNvPr"))
    else {
        return Ok(None);
    };
    let id = xml
        .attr(c_nv, Ns::None, "id")
        .map_or_else(String::new, |i| i.into_owned());
    let mut out = Map::new();
    out.insert("at".into(), format!("{at}/{id}").into());
    out.insert("id".into(), id.clone().into());
    out.insert(
        "name".into(),
        xml.attr(c_nv, Ns::None, "name")
            .map_or_else(String::new, |n| n.into_owned())
            .into(),
    );
    out.insert("kind".into(), kind.into());
    if crate::shapes::hidden(xml, node) {
        out.insert("hidden".into(), true.into());
    }
    if let Some(ph) = placeholder(xml, node) {
        out.insert(
            "placeholder".into(),
            json!({ "type": ph.kind, "idx": ph.index }),
        );
    }
    let own = xml
        .children(node)
        .find(|&c| matches!(xml.local(c), "spPr" | "grpSpPr"))
        .and_then(|pr| xml.child(pr, Ns::A, "xfrm"))
        .or_else(|| xml.children(node).find(|&c| xml.local(c) == "xfrm"))
        .map(|x| drawing::xfrm(xml, x))
        .or(inherited);
    if let Some(place) = own {
        out.insert("x_pt".into(), pt(place.x));
        out.insert("y_pt".into(), pt(place.y));
        out.insert("width_pt".into(), pt(place.w));
        out.insert("height_pt".into(), pt(place.h));
        if place.rotation != 0.0 {
            out.insert("rotation".into(), json!(place.rotation));
        }
    }
    if let Some(body) = xml.children(node).find(|&c| xml.local(c) == "txBody") {
        let paragraphs = paragraphs(xml, body);
        out.insert(
            "text".into(),
            paragraphs
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
        );
        out.insert(
            "paragraphs".into(),
            paragraphs
                .into_iter()
                .map(|(level, text)| json!({ "level": level, "text": text }))
                .collect(),
        );
    }
    // What a group holds belongs to its children, read below: searching its whole
    // subtree at every level would take time growing with the square of the nesting.
    if local == "grpSp" {
        let mut children = Vec::new();
        for child in xml.children(node) {
            children.extend(shape_json(xml, child, rels, None, at)?);
        }
        out.insert("children".into(), Value::Array(children));
        return Ok(Some(Value::Object(out)));
    }
    if let Some(embed) = xml
        .descendants(node)
        .find(|&n| xml.local(n) == "blip")
        .and_then(|b| xml.attr(b, Ns::R, "embed"))
        .and_then(|id| rels.get(&id).map(|r| r.target.clone()))
    {
        out.insert("image".into(), embed.into());
    }
    if let Some(table) = xml
        .descendants(node)
        .find(|&n| xml.ns(n) == Ns::A && xml.local(n) == "tbl")
    {
        let rows: Vec<Value> = xml
            .children_named(table, Ns::A, "tr")
            .map(|tr| {
                xml.children_named(tr, Ns::A, "tc")
                    .map(|tc| {
                        let text = xml
                            .child(tc, Ns::A, "txBody")
                            .map(|b| {
                                paragraphs(xml, b)
                                    .into_iter()
                                    .map(|(_, t)| t)
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        Value::from(text)
                    })
                    .collect()
            })
            .collect();
        out.insert("kind".into(), "table".into());
        out.insert("table".into(), Value::Array(rows));
    }
    if let Some(chart) = xml
        .descendants(node)
        .find(|&n| xml.ns(n) == Ns::C && xml.local(n) == "chart")
        .and_then(|c| xml.attr(c, Ns::R, "id"))
        .and_then(|id| rels.get(&id).map(|r| r.target.clone()))
    {
        out.insert("kind".into(), "chart".into());
        out.insert("chart".into(), chart.into());
    }
    if xml.descendants(node).any(|n| xml.ns(n) == Ns::Dgm) {
        out.insert("kind".into(), "diagram".into());
    }
    Ok(Some(Value::Object(out)))
}

/// The deck as JSON, or the slides a selector names: `slide3` or `slide2..5`.
pub fn read(
    package: &Package,
    main: &str,
    select: Option<&str>,
) -> Result<serde_json::Value, GoatError> {
    use serde_json::{Value, json};
    let presentation = read_part(package, main)?;
    let (width, height) = slide_size(&presentation);
    let parts = slide_parts(&presentation);
    let range = match select {
        None => 1..=parts.len(),
        Some(select) => {
            let rest = select.strip_prefix("slide").unwrap_or(select);
            let parse = |s: &str| {
                s.trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|n| (1..=parts.len()).contains(n))
            };
            let picked = match rest.split_once("..") {
                Some((a, b)) => parse(a).zip(parse(b)).map(|(a, b)| a..=b),
                None => parse(rest).map(|n| n..=n),
            };
            match picked {
                Some(range) => range,
                None => {
                    return crate::package::fail(format!(
                        "the deck has slides 1 to {}; give slideN or slideN..M, not {select:?}",
                        parts.len()
                    ));
                }
            }
        }
    };
    let mut slides = Vec::new();
    for number in range {
        let name = &parts[number - 1];
        let slide = read_part(package, name)?;
        let root = slide.xml.root();
        let layout_part = slide
            .rels
            .by_kind("slideLayout")
            .and_then(|r| read_part(package, &r.target).ok());
        let master_part = layout_part
            .as_ref()
            .and_then(|l| l.rels.by_kind("slideMaster"))
            .and_then(|r| read_part(package, &r.target).ok());
        let layout_name = layout_part.as_ref().and_then(|l| {
            l.xml
                .child(l.xml.root(), Ns::P, "cSld")
                .and_then(|c| l.xml.attr(c, Ns::None, "name"))
                .map(|n| n.into_owned())
        });
        let at = format!("slide{number}");
        let shapes: Vec<Value> = shape_tree(&slide.xml)
            .map(|tree| {
                slide
                    .xml
                    .children(tree)
                    .map(|node| {
                        // A placeholder without its own position takes its layout's.
                        let inherited = placeholder(&slide.xml, node).and_then(|ph| {
                            let from = |part: &Part, by_kind: bool| {
                                find_placeholder(&part.xml, &ph, by_kind).and_then(|found| {
                                    part.xml
                                        .children(found)
                                        .find(|&c| part.xml.local(c) == "spPr")
                                        .and_then(|pr| part.xml.child(pr, Ns::A, "xfrm"))
                                        .map(|x| drawing::xfrm(&part.xml, x))
                                })
                            };
                            layout_part
                                .as_ref()
                                .and_then(|l| from(l, false))
                                .or_else(|| master_part.as_ref().and_then(|m| from(m, true)))
                        });
                        shape_json(&slide.xml, node, &slide.rels, inherited, &at)
                    })
                    .filter_map(Result::transpose)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?
            .unwrap_or_default();
        let notes = slide
            .rels
            .by_kind("notesSlide")
            .and_then(|r| package.xml(&r.target).ok())
            .map(|notes| {
                let mut text = Vec::new();
                if let Some(tree) = shape_tree(&notes) {
                    for node in notes.children(tree) {
                        if placeholder(&notes, node).is_some_and(|ph| ph.kind == "body")
                            && let Some(body) =
                                notes.children(node).find(|&c| notes.local(c) == "txBody")
                        {
                            text.extend(paragraphs(&notes, body).into_iter().map(|(_, t)| t));
                        }
                    }
                }
                text.join("\n")
            });
        slides.push(json!({
            "at": at,
            "number": number,
            "part": name,
            "layout": layout_name,
            "hidden": slide.xml.attr(root, Ns::None, "show").is_some_and(|v| v == "0" || v == "false"),
            "shapes": shapes,
            "notes": notes,
        }));
    }
    Ok(json!({
        "slide_size": { "width_pt": pt(width), "height_pt": pt(height) },
        "slides": Value::Array(slides),
    }))
}

/// The master's text styles and the slide's number.
struct SlideStyles {
    title: Levels,
    body: Levels,
    other: Levels,
    number: usize,
}

/// The master's title, body, and other text styles, read with the slide's colours; other
/// text starts from the presentation's default text style.
fn slide_styles(ctx: &mut Ctx<'_>, master: &Xml, presentation: &Xml, number: usize) -> SlideStyles {
    let styles = xml_child(master, Ns::P, "txStyles");
    let mut read = |name: &str| {
        styles
            .and_then(|t| master.child(t, Ns::P, name))
            .map(|node| Levels::parse(ctx, master, node))
            .unwrap_or_default()
    };
    let title = read("titleStyle");
    let body = read("bodyStyle");
    let master_other = read("otherStyle");
    let mut other = xml_child(presentation, Ns::P, "defaultTextStyle")
        .map(|node| Levels::parse(ctx, presentation, node))
        .unwrap_or_default();
    other.merge(&master_other);
    SlideStyles {
        title,
        body,
        other,
        number,
    }
}

fn background_node(xml: &Xml) -> Option<NodeId> {
    let root = xml.root();
    xml.child(root, Ns::P, "cSld")
        .and_then(|c| xml.child(c, Ns::P, "bg"))
}

/// A slide background: its fill drawn over the whole slide.
fn background(ctx: &mut Ctx<'_>, xml: &Xml, width: f32, height: f32) -> Vec<Item> {
    let Some(bg) = background_node(xml) else {
        return Vec::new();
    };
    let fill = if let Some(props) = xml.child(bg, Ns::P, "bgPr") {
        drawing::fill_of(ctx, xml, props, None)
    } else if let Some(reference) = xml.child(bg, Ns::P, "bgRef") {
        let color = ctx.child_color(xml, reference, None);
        let index = xml
            .attr(reference, Ns::None, "idx")
            .and_then(|i| i.parse::<usize>().ok())
            .unwrap_or(0);
        drawing::theme_fill(ctx, index, color)
    } else {
        None
    };
    match fill {
        Some(Fill::Picture(image)) => drawing::picture_items(image, width, height, [0.0; 4]),
        Some(fill) => fill
            .paint(width, height, 0.0)
            .map(|paint| {
                vec![Item::Path {
                    x: 0.0,
                    y: 0.0,
                    shape: Rc::new(pdf_compose::print::Shape {
                        path: pdf_compose::print::Path::rect(0.0, 0.0, width, height),
                        fill: Some(paint),
                        even_odd: false,
                        stroke: None,
                    }),
                }]
            })
            .unwrap_or_default(),
        None => Vec::new(),
    }
}

/// The shapes of a master or layout that show on slides: every one but placeholders.
fn decoration(ctx: &mut Ctx<'_>, xml: &Xml, styles: &SlideStyles) -> Vec<Item> {
    let Some(tree) = shape_tree(xml) else {
        return Vec::new();
    };
    let inherited = Inherited {
        levels: styles.other.clone(),
        slide_number: Some(styles.number),
        ..Inherited::default()
    };
    let mut items = Vec::new();
    for node in xml.children(tree) {
        if placeholder(xml, node).is_some() {
            continue;
        }
        items.extend(crate::shapes::shape(ctx, xml, node, &inherited, &[]));
    }
    items
}

fn list_style(xml: &Xml, node: NodeId) -> Option<NodeId> {
    xml.children(node)
        .find(|&c| xml.local(c) == "txBody")
        .and_then(|body| xml.child(body, Ns::A, "lstStyle"))
}

fn body_props(xml: &Xml, node: NodeId) -> Option<BodyProps> {
    xml.children(node)
        .find(|&c| xml.local(c) == "txBody")
        .and_then(|body| xml.child(body, Ns::A, "bodyPr"))
        .map(|pr| BodyProps::parse(xml, pr))
}

/// A slide shape, a placeholder taking what its layout and master placeholders give it.
fn slide_shape(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    layout_part: &Part,
    master_part: &Part,
    styles: &SlideStyles,
) -> Vec<Item> {
    let (layout, master) = (&layout_part.xml, &master_part.xml);
    let Some(ph) = placeholder(xml, node) else {
        let inherited = Inherited {
            levels: styles.other.clone(),
            slide_number: Some(styles.number),
            ..Inherited::default()
        };
        return crate::shapes::shape(ctx, xml, node, &inherited, &[]);
    };
    let layout_node = find_placeholder(layout, &ph, false);
    let layout_ph = layout_node.and_then(|n| placeholder(layout, n));
    let master_node = find_placeholder(master, layout_ph.as_ref().unwrap_or(&ph), true);
    let kind = layout_ph
        .as_ref()
        .map_or(ph.kind.as_str(), |p| p.kind.as_str());
    let mut levels = match master_kind(kind) {
        "title" => styles.title.clone(),
        "body" => styles.body.clone(),
        _ => styles.other.clone(),
    };
    let mut body = BodyProps::default();
    for (part, found) in [(master, master_node), (layout, layout_node)] {
        let Some(found) = found else { continue };
        if let Some(list) = list_style(part, found) {
            levels.merge(&Levels::parse(ctx, part, list));
        }
        if let Some(props) = body_props(part, found) {
            body.merge(&props);
        }
    }
    let inherited = Inherited {
        levels,
        body,
        slide_number: Some(styles.number),
        ..Inherited::default()
    };
    let mut parents = Vec::new();
    for (part, found) in [(layout_part, layout_node), (master_part, master_node)] {
        if let Some(found) = found {
            parents.push(Parent {
                xml: &part.xml,
                node: found,
                rels: &part.rels,
            });
        }
    }
    crate::shapes::shape(ctx, xml, node, &inherited, &parents)
}
