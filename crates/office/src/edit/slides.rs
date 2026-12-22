//! PowerPoint operations: slides added from layouts, duplicated, deleted, and moved;
//! placeholder and shape text set; text boxes, pictures, and tables added; shapes
//! deleted; text replaced; and speaker notes written.

use std::path::Path;

use goat_common::GoatError;
use serde_json::Value;

use crate::xml::{NodeId, Ns, Xml};

use super::{Edits, Op, escape, escape_attr, fragment};

pub const OPERATIONS: &[&str] = &[
    "add_slide",
    "duplicate_slide",
    "delete_slide",
    "move_slide",
    "set_text",
    "replace_text",
    "add_text_box",
    "add_image",
    "add_table",
    "delete_shape",
    "set_notes",
];

const SLIDE_TYPE: &str = "application/vnd.openxmlformats-officedocument.presentationml.slide+xml";
const NOTES_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml";
const NOTES_MASTER_TYPE: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml";
const THEME_TYPE: &str = "application/vnd.openxmlformats-officedocument.theme+xml";
const EMU_PER_PT: f64 = 12700.0;

/// The slides in show order: their `sldId` element and part.
struct SlideRef {
    node: NodeId,
    part: String,
}

fn slides(edits: &mut Edits<'_>, main: &str) -> Result<Vec<SlideRef>, GoatError> {
    let rels = edits.rels(main)?;
    let xml = edits.read(main)?;
    let Some(list) = xml.child(xml.root(), Ns::P, "sldIdLst") else {
        return Ok(Vec::new());
    };
    Ok(xml
        .children(list)
        .filter_map(|node| {
            let rid = xml.attr(node, Ns::R, "id")?;
            let part = rels.get(&rid)?.target.clone();
            Some(SlideRef { node, part })
        })
        .collect())
}

fn slide_at(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    key: &str,
) -> Result<(usize, SlideRef), GoatError> {
    let number = op.usize(key)?;
    let mut list = slides(edits, main)?;
    if number == 0 || number > list.len() {
        return op.fail(format!(
            "{key} must be a slide number from 1 to {}",
            list.len()
        ));
    }
    Ok((number - 1, list.swap_remove(number - 1)))
}

fn tree(xml: &Xml) -> Option<NodeId> {
    xml.child(xml.root(), Ns::P, "cSld")
        .and_then(|c| xml.child(c, Ns::P, "spTree"))
}

/// The placeholder type and index of a shape.
fn placeholder(xml: &Xml, node: NodeId) -> Option<(String, Option<String>)> {
    let nv = crate::shapes::non_visual(xml, node)?;
    let nv_pr = xml.children(nv).find(|&c| xml.local(c) == "nvPr")?;
    let ph = xml.child(nv_pr, Ns::P, "ph")?;
    Some((
        xml.attr(ph, Ns::None, "type")
            .map_or_else(|| "obj".to_owned(), |t| t.into_owned()),
        xml.attr(ph, Ns::None, "idx").map(|i| i.into_owned()),
    ))
}

fn shape_id(xml: &Xml, node: NodeId) -> Option<(u64, String)> {
    let nv = crate::shapes::non_visual(xml, node)?;
    let c = xml.children(nv).find(|&c| xml.local(c) == "cNvPr")?;
    Some((
        xml.attr(c, Ns::None, "id")?.parse().ok()?,
        xml.attr(c, Ns::None, "name")
            .map_or_else(String::new, |n| n.into_owned()),
    ))
}

/// A shape on a slide by placeholder type (`title`, `body`, `subTitle`), shape id, or
/// shape name.
fn find_shape(xml: &Xml, op: &Op<'_>) -> Result<NodeId, GoatError> {
    let Some(tree) = tree(xml) else {
        return op.fail("the slide has no shapes");
    };
    let shapes: Vec<NodeId> = xml
        .descendants(tree)
        .filter(|&n| {
            matches!(
                xml.local(n),
                "sp" | "pic" | "graphicFrame" | "grpSp" | "cxnSp"
            )
        })
        .collect();
    let found = match op.value("shape") {
        Some(Value::Number(n)) => {
            let id = n.as_u64().unwrap_or(0);
            shapes
                .iter()
                .copied()
                .find(|&s| shape_id(xml, s).is_some_and(|(i, _)| i == id))
        }
        Some(Value::String(spec)) => {
            let wanted = |kind: &str| match spec.as_str() {
                "title" => matches!(kind, "title" | "ctrTitle"),
                "body" => matches!(kind, "body" | "obj"),
                other => kind == other,
            };
            shapes
                .iter()
                .copied()
                .find(|&s| placeholder(xml, s).is_some_and(|(kind, _)| wanted(&kind)))
                .or_else(|| {
                    shapes.iter().copied().find(|&s| {
                        shape_id(xml, s).is_some_and(|(_, name)| name.eq_ignore_ascii_case(spec))
                    })
                })
        }
        _ => return op.fail(
            "shape must be a placeholder type (title, body, subTitle), a shape id, or a shape name",
        ),
    };
    match found {
        Some(node) => Ok(node),
        None => {
            let names: Vec<String> = shapes
                .iter()
                .filter_map(|&s| {
                    let (id, name) = shape_id(xml, s)?;
                    Some(match placeholder(xml, s) {
                        Some((kind, _)) => format!("{id} {name:?} ({kind})"),
                        None => format!("{id} {name:?}"),
                    })
                })
                .collect();
            op.fail(format!(
                "the slide has no shape {}; its shapes are {}",
                op.value("shape")
                    .map_or_else(String::new, ToString::to_string),
                names.join(", ")
            ))
        }
    }
}

/// Paragraphs from an operation: `text` split at line breaks, or `paragraphs`, each text
/// or `{text, level}`.
fn paragraphs(op: &Op<'_>) -> Result<Vec<(String, usize)>, GoatError> {
    if let Some(Value::Array(list)) = op.value("paragraphs") {
        return list
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok((text.clone(), 0)),
                Value::Object(map) => {
                    let text = map
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let level =
                        map.get("level").and_then(Value::as_u64).unwrap_or(0).min(8) as usize;
                    Ok((text, level))
                }
                _ => op.fail("paragraphs must be texts or {\"text\", \"level\"} objects"),
            })
            .collect();
    }
    Ok(op
        .opt_str("text")?
        .unwrap_or("")
        .split('\n')
        .map(|line| (line.to_owned(), 0))
        .collect())
}

/// Run properties from an operation's formatting fields.
fn run_properties(op: &Op<'_>) -> Result<String, GoatError> {
    let mut attrs = String::new();
    if let Some(size) = op.opt_f64("size")? {
        if !(1.0..=4000.0).contains(&size) {
            return op.fail("size must be from 1 to 4000 points");
        }
        attrs.push_str(&format!(" sz=\"{}\"", (size * 100.0).round() as i64));
    }
    if let Some(bold) = op.opt_bool("bold")? {
        attrs.push_str(&format!(" b=\"{}\"", u8::from(bold)));
    }
    if let Some(italic) = op.opt_bool("italic")? {
        attrs.push_str(&format!(" i=\"{}\"", u8::from(italic)));
    }
    let mut children = String::new();
    if let Some(color) = op.color("color")? {
        children.push_str(&format!(
            "<a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill>"
        ));
    }
    if let Some(font) = op.opt_str("font")? {
        children.push_str(&format!("<a:latin typeface=\"{}\"/>", escape_attr(font)));
    }
    Ok(if attrs.is_empty() && children.is_empty() {
        String::new()
    } else {
        format!("<a:rPr lang=\"en-US\"{attrs} dirty=\"0\">{children}</a:rPr>")
    })
}

fn paragraph_xml(text: &str, level: usize, ppr_extra: &str, rpr: &str) -> String {
    let ppr = if level > 0 || !ppr_extra.is_empty() {
        let level = if level > 0 {
            format!(" lvl=\"{level}\"")
        } else {
            String::new()
        };
        format!("<a:pPr{level}{ppr_extra}/>")
    } else {
        String::new()
    };
    if text.is_empty() {
        return format!("<a:p>{ppr}<a:endParaRPr lang=\"en-US\" dirty=\"0\"/></a:p>");
    }
    let rpr = if rpr.is_empty() {
        "<a:rPr lang=\"en-US\" dirty=\"0\"/>".to_owned()
    } else {
        rpr.to_owned()
    };
    format!(
        "<a:p>{ppr}<a:r>{rpr}<a:t>{}</a:t></a:r></a:p>",
        escape(text)
    )
}

fn align(op: &Op<'_>) -> Result<String, GoatError> {
    Ok(match op.opt_str("align")? {
        None => String::new(),
        Some("left") => " algn=\"l\"".into(),
        Some("center") => " algn=\"ctr\"".into(),
        Some("right") => " algn=\"r\"".into(),
        Some("justify") => " algn=\"just\"".into(),
        Some(_) => return op.fail("align must be left, center, right, or justify"),
    })
}

/// Replaces a text body's paragraphs, keeping its body and list properties and the first
/// run's formatting.
fn set_body_text(
    xml: &mut Xml,
    body: NodeId,
    paragraphs: &[(String, usize)],
    rpr_override: &str,
) -> Result<(), GoatError> {
    let first_rpr = xml
        .descendants(body)
        .find(|&n| xml.local(n) == "rPr" || xml.local(n) == "endParaRPr")
        .filter(|_| rpr_override.is_empty());
    let template = first_rpr.map(|node| {
        let mut copy = xml.deep_copy(node);
        if xml.local(copy) == "endParaRPr" {
            let replacement = fragment(xml, "<a:rPr/>")
                .ok()
                .and_then(|v| v.first().copied());
            if let Some(replacement) = replacement {
                for (name, _, value) in xml
                    .attrs(copy)
                    .into_iter()
                    .map(|(n, ns, v)| (n.to_owned(), ns, v.into_owned()))
                    .collect::<Vec<_>>()
                {
                    xml.set_attr(replacement, &name, &value);
                }
                let children: Vec<NodeId> = xml.children(copy).collect();
                for child in children {
                    xml.append_child(replacement, child);
                }
                copy = replacement;
            }
        }
        copy
    });
    let old: Vec<NodeId> = xml.children_named(body, Ns::A, "p").collect();
    for p in old {
        xml.detach(p);
    }
    for (text, level) in paragraphs {
        let built = fragment(xml, &paragraph_xml(text, *level, "", rpr_override))?;
        for p in built {
            if let Some(template) = template
                && let Some(run) = xml.child(p, Ns::A, "r")
                && let Some(existing) = xml.child(run, Ns::A, "rPr")
            {
                let copy = xml.deep_copy(template);
                xml.insert_before(existing, copy);
                xml.detach(existing);
            }
            xml.append_child(body, p);
        }
    }
    Ok(())
}

fn next_shape_id(xml: &Xml) -> u64 {
    xml.descendants(xml.root())
        .filter(|&n| xml.local(n) == "cNvPr")
        .filter_map(|n| {
            xml.attr(n, Ns::None, "id")
                .and_then(|i| i.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(1)
        + 1
}

fn slide_size(edits: &mut Edits<'_>, main: &str) -> Result<(f64, f64), GoatError> {
    let xml = edits.read(main)?;
    let size = xml.child(xml.root(), Ns::P, "sldSz");
    let dimension = |name: &str, default: f64| {
        size.and_then(|s| xml.attr(s, Ns::None, name))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(default)
    };
    Ok((dimension("cx", 9_144_000.0), dimension("cy", 6_858_000.0)))
}

/// A shape's position from the operation's points, defaulting to `default` (EMU).
fn position(op: &Op<'_>, default: [f64; 4]) -> Result<[i64; 4], GoatError> {
    let mut out = [0i64; 4];
    for (index, key) in ["x", "y", "width", "height"].iter().enumerate() {
        let value = op
            .opt_f64(key)?
            .map_or(default[index], |pt| pt * EMU_PER_PT);
        if index >= 2 && value <= 0.0 {
            return op.fail(format!("{key} must be more than 0 points"));
        }
        out[index] = value.round() as i64;
    }
    Ok(out)
}

fn add_to_tree(edits: &mut Edits<'_>, part: &str, text: &str) -> Result<(), GoatError> {
    let xml = edits.write(part)?;
    let tree = tree(xml).ok_or_else(|| GoatError::message("the slide has no shape tree"))?;
    for node in fragment(xml, text)? {
        // Shapes go before any extension list of the tree.
        match xml.children(tree).find(|&c| xml.local(c) == "extLst") {
            Some(ext) => xml.insert_before(ext, node),
            None => xml.append_child(tree, node),
        }
    }
    Ok(())
}

/// Inserts `sldId` for a new slide at position `at` (from 1), or last.
fn list_slide(
    edits: &mut Edits<'_>,
    main: &str,
    rid: &str,
    at: Option<usize>,
) -> Result<(), GoatError> {
    let xml = edits.write(main)?;
    let root = xml.root();
    let list = match xml.child(root, Ns::P, "sldIdLst") {
        Some(list) => list,
        None => {
            let node = fragment(xml, "<p:sldIdLst/>")?[0];
            match xml.child(root, Ns::P, "sldSz") {
                Some(size) => xml.insert_before(size, node),
                None => xml.append_child(root, node),
            }
            node
        }
    };
    let ids: Vec<NodeId> = xml.children(list).collect();
    let id = ids
        .iter()
        .filter_map(|&n| {
            xml.attr(n, Ns::None, "id")
                .and_then(|i| i.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(255)
        .max(255)
        + 1;
    let node = fragment(xml, &format!("<p:sldId id=\"{id}\" r:id=\"{rid}\"/>"))?[0];
    match at {
        Some(at) if at >= 1 && at <= ids.len() => xml.insert_before(ids[at - 1], node),
        _ => xml.append_child(list, node),
    }
    Ok(())
}

fn new_slide_part(
    edits: &mut Edits<'_>,
    main: &str,
    xml: Xml,
    layout: &str,
    at: Option<usize>,
) -> Result<String, GoatError> {
    let part = edits.unique_name("ppt/slides/slide{}.xml");
    edits.add_xml(&part, xml, SLIDE_TYPE)?;
    edits.add_rel(&part, "slideLayout", layout, false)?;
    let rid = edits.add_rel(main, "slide", &part, false)?;
    list_slide(edits, main, &rid, at)?;
    Ok(part)
}

/// The deck's layouts by name, in master order.
fn layouts(edits: &mut Edits<'_>, main: &str) -> Result<Vec<(String, String)>, GoatError> {
    let rels = edits.rels(main)?;
    let mut out = Vec::new();
    for master in rels.all_of("slideMaster") {
        let master_rels = edits.rels(&master.target)?;
        let master_xml = edits.read(&master.target)?;
        let ids: Vec<String> = master_xml
            .child(master_xml.root(), Ns::P, "sldLayoutIdLst")
            .map(|list| {
                master_xml
                    .children(list)
                    .filter_map(|n| master_xml.attr(n, Ns::R, "id").map(|i| i.into_owned()))
                    .collect()
            })
            .unwrap_or_default();
        for id in ids {
            let Some(target) = master_rels.get(&id).map(|r| r.target.clone()) else {
                continue;
            };
            let layout = edits.read(&target)?;
            let name = layout
                .child(layout.root(), Ns::P, "cSld")
                .and_then(|c| layout.attr(c, Ns::None, "name"))
                .map_or_else(String::new, |n| n.into_owned());
            out.push((name, target));
        }
    }
    Ok(out)
}

pub fn apply(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    base_dir: &Path,
) -> Result<(), GoatError> {
    match op.name {
        "add_slide" => {
            op.only(&["layout", "at", "title", "body", "subtitle"])?;
            let available = layouts(edits, main)?;
            if available.is_empty() {
                return op.fail("the deck has no slide layouts");
            }
            let layout = match op.value("layout") {
                Some(Value::Number(n)) => {
                    let index = n.as_u64().unwrap_or(0) as usize;
                    available
                        .get(index.wrapping_sub(1))
                        .map(|(_, part)| part.clone())
                        .ok_or_else(|| {
                            op.error(format!("layout must be from 1 to {}", available.len()))
                        })?
                }
                Some(Value::String(name)) => available
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(name))
                    .map(|(_, part)| part.clone())
                    .ok_or_else(|| {
                        op.error(format!(
                            "the deck has no layout {name:?}; its layouts are {:?}",
                            available
                                .iter()
                                .map(|(n, _)| n.as_str())
                                .collect::<Vec<_>>()
                        ))
                    })?,
                Some(_) => return op.fail("layout must be a layout name or number"),
                None => available
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("Title and Content"))
                    .or(available.get(1))
                    .or(available.first())
                    .map(|(_, part)| part.clone())
                    .unwrap_or_default(),
            };
            let title = op.opt_str("title")?;
            let body = op.lines("body")?;
            let subtitle = op.opt_str("subtitle")?;
            let layout_xml = edits.read(&layout)?;
            let mut shapes = String::new();
            let mut id = 2;
            let mut used_title = false;
            let mut used_body = false;
            if let Some(layout_tree) = tree(layout_xml) {
                for node in layout_xml.children(layout_tree) {
                    let Some((kind, index)) = placeholder(layout_xml, node) else {
                        continue;
                    };
                    if matches!(kind.as_str(), "dt" | "ftr" | "sldNum" | "hdr") {
                        continue;
                    }
                    let name = shape_id(layout_xml, node)
                        .map(|(_, n)| n)
                        .unwrap_or_else(|| format!("{kind} {id}"));
                    let text: Vec<String> = match kind.as_str() {
                        "title" | "ctrTitle" if !used_title => {
                            used_title = true;
                            title.map(|t| vec![t.to_owned()]).unwrap_or_default()
                        }
                        "subTitle" if subtitle.is_some() => vec![subtitle.unwrap_or("").to_owned()],
                        "body" | "obj" | "subTitle" if !used_body => {
                            used_body = true;
                            body.clone().unwrap_or_default()
                        }
                        _ => Vec::new(),
                    };
                    let ph_kind = if kind == "obj" {
                        String::new()
                    } else {
                        format!(" type=\"{kind}\"")
                    };
                    let ph_index = index.map(|i| format!(" idx=\"{i}\"")).unwrap_or_default();
                    let paragraphs: String = if text.is_empty() {
                        "<a:p><a:endParaRPr lang=\"en-US\" dirty=\"0\"/></a:p>".into()
                    } else {
                        text.iter()
                            .map(|line| paragraph_xml(line, 0, "", ""))
                            .collect()
                    };
                    shapes.push_str(&format!(
                        "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{}\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph{ph_kind}{ph_index}/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{paragraphs}</p:txBody></p:sp>",
                        escape_attr(&name)
                    ));
                    id += 1;
                }
            }
            if title.is_some() && !used_title {
                return op.fail("the layout has no title placeholder; choose a layout with one");
            }
            if body.is_some() && !used_body {
                return op.fail("the layout has no body placeholder; choose a layout with one");
            }
            let xml = Xml::parse_str(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:sld xmlns:a=\"{}\" xmlns:r=\"{}\" xmlns:p=\"{}\"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/><a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>{shapes}</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>",
                super::NAMESPACES[2].1,
                super::RELATIONSHIPS,
                super::NAMESPACES[3].1
            ))
            .map_err(|error| op.error(error))?;
            new_slide_part(edits, main, xml, &layout, op.opt_usize("at")?)?;
            Ok(())
        }
        "duplicate_slide" => {
            op.only(&["slide", "at"])?;
            let (index, source) = slide_at(edits, main, op, "slide")?;
            let bytes = edits.bytes(&source.part)?;
            let xml = Xml::parse(bytes).map_err(|e| op.error(e))?;
            let rels = edits.rels(&source.part)?;
            let layout = rels
                .by_kind("slideLayout")
                .map(|r| r.target.clone())
                .ok_or_else(|| op.error("the slide names no layout"))?;
            let at = op.opt_usize("at")?.or(Some(index + 2));
            let part = new_slide_part(edits, main, xml, &layout, at)?;
            // The copy keeps the source's pictures and links under the same ids, gets
            // charts of its own to edit apart from the source's, and leaves the source's
            // notes and comments behind.
            let rels = edits.rels(&source.part)?;
            let mut targets = std::collections::HashMap::new();
            let mut copied = std::collections::HashMap::new();
            for rel in rels.list.iter().filter(|r| !r.external) {
                if crate::package::rel_kind_is(&rel.kind, "chart")
                    || crate::package::rel_kind_is(&rel.kind, "chartEx")
                {
                    let copy = copy_part(edits, &rel.target, &mut copied)?;
                    targets.insert(rel.id.clone(), Some(copy));
                } else if crate::package::rel_kind_is(&rel.kind, "notesSlide")
                    || crate::package::rel_kind_is(&rel.kind, "comments")
                {
                    targets.insert(rel.id.clone(), None);
                }
            }
            copy_rels(edits, &source.part, &part, &targets)?;
            Ok(())
        }
        "delete_slide" => {
            op.only(&["slide"])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            if slides(edits, main)?.len() == 1 {
                return op.fail("a deck must keep at least one slide");
            }
            let rels = edits.rels(&slide.part)?;
            let slide_id = edits
                .read(main)?
                .attr(slide.node, Ns::None, "id")
                .map(|id| id.into_owned());
            edits.write(main)?.detach(slide.node);
            if let Some(notes) = rels.by_kind("notesSlide").map(|r| r.target.clone()) {
                edits.remove(&notes)?;
            }
            edits.remove(&slide.part)?;
            // Links to the slide from other slides, custom shows, and sections go with it.
            let mut holders: Vec<String> =
                slides(edits, main)?.into_iter().map(|s| s.part).collect();
            holders.push(main.to_owned());
            for holder in holders {
                let gone: Vec<String> = edits
                    .rels(&holder)?
                    .list
                    .iter()
                    .filter(|r| !r.external && r.target == slide.part)
                    .map(|r| r.id.clone())
                    .collect();
                if gone.is_empty() {
                    continue;
                }
                let xml = edits.write(&holder)?;
                let using: Vec<NodeId> = xml
                    .descendants(xml.root())
                    .filter(|&n| {
                        xml.attrs(n)
                            .iter()
                            .any(|(_, ns, value)| *ns == Ns::R && gone.iter().any(|g| g == value))
                    })
                    .collect();
                for node in using {
                    xml.detach(node);
                }
                for id in gone {
                    edits.remove_rel(&holder, &id)?;
                }
            }
            if let Some(slide_id) = slide_id {
                let xml = edits.read(main)?;
                let listed: Vec<NodeId> = xml
                    .descendants(xml.root())
                    .filter(|&n| {
                        xml.local(n) == "sldId"
                            && xml.ns(n) != Ns::P
                            && xml.attr(n, Ns::None, "id").as_deref() == Some(slide_id.as_str())
                    })
                    .collect();
                if !listed.is_empty() {
                    let xml = edits.write(main)?;
                    for node in listed {
                        xml.detach(node);
                    }
                }
            }
            Ok(())
        }
        "move_slide" => {
            op.only(&["slide", "to"])?;
            let (index, slide) = slide_at(edits, main, op, "slide")?;
            let count = slides(edits, main)?.len();
            let to = op.usize("to")?;
            if to == 0 || to > count {
                return op.fail(format!("to must be from 1 to {count}"));
            }
            if to == index + 1 {
                return Ok(());
            }
            let list = slides(edits, main)?;
            let xml = edits.write(main)?;
            let others: Vec<NodeId> = list
                .iter()
                .map(|s| s.node)
                .filter(|&n| n != slide.node)
                .collect();
            let parent = xml
                .parent(slide.node)
                .ok_or_else(|| op.error("the slide list is damaged"))?;
            xml.detach(slide.node);
            match others.get(to - 1) {
                Some(&before) => xml.insert_before(before, slide.node),
                None => xml.append_child(parent, slide.node),
            }
            Ok(())
        }
        "set_text" => {
            op.only(&[
                "slide",
                "shape",
                "text",
                "paragraphs",
                "size",
                "bold",
                "italic",
                "color",
                "font",
            ])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let paragraphs = paragraphs(op)?;
            let rpr = run_properties(op)?;
            let xml = edits.write(&slide.part)?;
            let shape = find_shape(xml, op)?;
            let body = match xml.children(shape).find(|&c| xml.local(c) == "txBody") {
                Some(body) => body,
                None => {
                    if xml.local(shape) != "sp" {
                        return op.fail("that shape holds no text");
                    }
                    let body = fragment(xml, "<p:txBody><a:bodyPr/><a:lstStyle/></p:txBody>")?[0];
                    xml.append_child(shape, body);
                    body
                }
            };
            set_body_text(xml, body, &paragraphs, &rpr)
        }
        "replace_text" => {
            op.only(&["find", "replace", "slide", "match_case"])?;
            let find = op.str("find")?;
            if find.is_empty() {
                return op.fail("find must not be empty");
            }
            let replace = op.str("replace")?;
            let case = op.opt_bool("match_case")?.unwrap_or(true);
            let parts: Vec<String> = match op.opt_usize("slide")? {
                Some(_) => vec![slide_at(edits, main, op, "slide")?.1.part],
                None => slides(edits, main)?.into_iter().map(|s| s.part).collect(),
            };
            let mut count = 0;
            for part in parts {
                let paragraphs: Vec<NodeId> = {
                    let xml = edits.read(&part)?;
                    xml.descendants(xml.root())
                        .filter(|&n| xml.ns(n) == Ns::A && xml.local(n) == "p")
                        .collect()
                };
                for p in paragraphs {
                    let hit = {
                        let xml = edits.read(&part)?;
                        let text: String = xml
                            .descendants(p)
                            .filter(|&n| xml.ns(n) == Ns::A && xml.local(n) == "t")
                            .map(|n| xml.text(n).into_owned())
                            .collect();
                        if case {
                            text.contains(find)
                        } else {
                            text.to_lowercase().contains(&find.to_lowercase())
                        }
                    };
                    if hit {
                        count += replace_in_paragraph(edits.write(&part)?, p, find, replace, case);
                    }
                }
            }
            if count == 0 {
                return op.fail(format!("{find:?} is not on any slide"));
            }
            Ok(())
        }
        "add_text_box" => {
            op.only(&[
                "slide",
                "x",
                "y",
                "width",
                "height",
                "text",
                "paragraphs",
                "size",
                "bold",
                "italic",
                "color",
                "font",
                "align",
                "name",
            ])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let (w, h) = slide_size(edits, main)?;
            let [x, y, cx, cy] = position(op, [w * 0.1, h * 0.4, w * 0.8, h * 0.2])?;
            let rpr = run_properties(op)?;
            let align = align(op)?;
            let body: String = paragraphs(op)?
                .iter()
                .map(|(text, level)| paragraph_xml(text, *level, &align, &rpr))
                .collect();
            let id = next_shape_id(edits.read(&slide.part)?);
            let name = escape_attr(op.opt_str("name")?.unwrap_or(&format!("TextBox {id}")));
            add_to_tree(
                edits,
                &slide.part,
                &format!(
                    "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"{name}\"/><p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/></p:spPr><p:txBody><a:bodyPr wrap=\"square\" rtlCol=\"0\"><a:spAutoFit/></a:bodyPr><a:lstStyle/>{body}</p:txBody></p:sp>"
                ),
            )
        }
        "add_image" => {
            op.only(&["slide", "path", "x", "y", "width", "height", "description"])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let super::Picture {
                bytes,
                extension,
                content_type,
                pixels: (px_w, px_h),
            } = super::picture(op, base_dir)?;
            let (slide_w, slide_h) = slide_size(edits, main)?;
            // Natural size at 96 px per inch, shrunk to fit the slide, centred.
            let natural_w = f64::from(px_w) * 9525.0;
            let natural_h = f64::from(px_h) * 9525.0;
            let (w, h) = match (op.opt_f64("width")?, op.opt_f64("height")?) {
                (Some(w), Some(h)) => (w * EMU_PER_PT, h * EMU_PER_PT),
                (Some(w), None) => (
                    w * EMU_PER_PT,
                    w * EMU_PER_PT * natural_h / natural_w.max(1.0),
                ),
                (None, Some(h)) => (
                    h * EMU_PER_PT * natural_w / natural_h.max(1.0),
                    h * EMU_PER_PT,
                ),
                (None, None) => {
                    let scale = (slide_w * 0.9 / natural_w.max(1.0))
                        .min(slide_h * 0.9 / natural_h.max(1.0))
                        .min(1.0);
                    (natural_w * scale, natural_h * scale)
                }
            };
            let [x, y, cx, cy] = position(op, [(slide_w - w) / 2.0, (slide_h - h) / 2.0, w, h])?;
            let media = edits.unique_name(&format!("ppt/media/image{{}}.{extension}"));
            edits.add_binary(&media, bytes, content_type)?;
            let rid = edits.add_rel(&slide.part, "image", &media, false)?;
            let id = next_shape_id(edits.read(&slide.part)?);
            let description = escape_attr(op.opt_str("description")?.unwrap_or(""));
            add_to_tree(
                edits,
                &slide.part,
                &format!(
                    "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"Picture {id}\" descr=\"{description}\"/><p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr><p:nvPr/></p:nvPicPr><p:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr><a:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:pic>"
                ),
            )
        }
        "add_table" => {
            op.only(&[
                "slide", "rows", "x", "y", "width", "height", "header", "size",
            ])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let rows = op.rows("rows")?;
            let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
            if rows.is_empty() || columns == 0 {
                return op.fail("rows must hold at least one row with one cell");
            }
            let (w, h) = slide_size(edits, main)?;
            let [x, y, cx, cy] = position(
                op,
                [
                    w * 0.05,
                    h * 0.25,
                    w * 0.9,
                    (rows.len() as f64 * 370_840.0).min(h * 0.7),
                ],
            )?;
            let header = op.opt_bool("header")?.unwrap_or(true);
            let size = op
                .opt_f64("size")?
                .map_or(1400, |s| (s * 100.0).round() as i64);
            let column_width = cx / columns as i64;
            let row_height = cy / rows.len() as i64;
            let border = |side: &str| {
                format!(
                    "<a:{side} w=\"12700\"><a:solidFill><a:srgbClr val=\"000000\"/></a:solidFill></a:{side}>"
                )
            };
            let borders: String = ["lnL", "lnR", "lnT", "lnB"]
                .iter()
                .map(|s| border(s))
                .collect();
            let mut grid = String::new();
            for _ in 0..columns {
                grid.push_str(&format!("<a:gridCol w=\"{column_width}\"/>"));
            }
            let mut body = String::new();
            for (r, row) in rows.iter().enumerate() {
                body.push_str(&format!("<a:tr h=\"{row_height}\">"));
                for c in 0..columns {
                    let text = match row.get(c) {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Null) | None => String::new(),
                        Some(other) => other.to_string(),
                    };
                    let bold = if r == 0 && header { " b=\"1\"" } else { "" };
                    let fill = if r == 0 && header {
                        "<a:solidFill><a:srgbClr val=\"D9D9D9\"/></a:solidFill>"
                    } else {
                        ""
                    };
                    body.push_str(&format!(
                        "<a:tc><a:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang=\"en-US\" sz=\"{size}\"{bold} dirty=\"0\"/><a:t>{}</a:t></a:r></a:p></a:txBody><a:tcPr>{borders}{fill}</a:tcPr></a:tc>",
                        escape(&text)
                    ));
                }
                body.push_str("</a:tr>");
            }
            let id = next_shape_id(edits.read(&slide.part)?);
            add_to_tree(
                edits,
                &slide.part,
                &format!(
                    "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{id}\" name=\"Table {id}\"/><p:cNvGraphicFramePr><a:graphicFrameLocks noGrp=\"1\"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x=\"{x}\" y=\"{y}\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></p:xfrm><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\"><a:tbl><a:tblPr firstRow=\"{}\"/><a:tblGrid>{grid}</a:tblGrid>{body}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>",
                    u8::from(header)
                ),
            )
        }
        "delete_shape" => {
            op.only(&["slide", "shape"])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let xml = edits.write(&slide.part)?;
            let shape = find_shape(xml, op)?;
            xml.detach(shape);
            Ok(())
        }
        "set_notes" => {
            op.only(&["slide", "text"])?;
            let (_, slide) = slide_at(edits, main, op, "slide")?;
            let text = op.str("text")?;
            let paragraphs: Vec<(String, usize)> =
                text.split('\n').map(|l| (l.to_owned(), 0)).collect();
            let rels = edits.rels(&slide.part)?;
            let notes = match rels.by_kind("notesSlide").map(|r| r.target.clone()) {
                Some(notes) => notes,
                None => create_notes(edits, main, &slide.part)?,
            };
            let xml = edits.write(&notes)?;
            let tree = tree(xml).ok_or_else(|| op.error("the notes page has no shapes"))?;
            let body_shape = xml
                .children(tree)
                .find(|&n| placeholder(xml, n).is_some_and(|(kind, _)| kind == "body"))
                .ok_or_else(|| op.error("the notes page has no notes placeholder"))?;
            let body = match xml.children(body_shape).find(|&c| xml.local(c) == "txBody") {
                Some(body) => body,
                None => {
                    let body = fragment(xml, "<p:txBody><a:bodyPr/><a:lstStyle/></p:txBody>")?[0];
                    xml.append_child(body_shape, body);
                    body
                }
            };
            set_body_text(xml, body, &paragraphs, "")
        }
        other => op.fail(format!(
            "PowerPoint decks take {}, not {other:?}",
            OPERATIONS.join(", ")
        )),
    }
}

/// A new name for a copy of `part`: its name with the first free number in place of the
/// one it ends with.
fn copy_name(edits: &Edits<'_>, part: &str) -> String {
    let (stem, extension) = part.rsplit_once('.').unwrap_or((part, ""));
    let base = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    let dot = if extension.is_empty() { "" } else { "." };
    edits.unique_name(&format!("{base}{{}}{dot}{extension}"))
}

/// Copies `part`, and every part its relationships hold, under new names, so that the
/// copy can change apart from the original; returns the copy's name. `copied` maps the
/// parts already copied to their copies, so that a part held twice is copied once.
fn copy_part(
    edits: &mut Edits<'_>,
    part: &str,
    copied: &mut std::collections::HashMap<String, String>,
) -> Result<String, GoatError> {
    if let Some(copy) = copied.get(part) {
        return Ok(copy.clone());
    }
    let name = copy_name(edits, part);
    copied.insert(part.to_owned(), name.clone());
    let content_type = edits.content_type(part)?.unwrap_or_default();
    let bytes = edits.bytes(part)?;
    if content_type.ends_with("xml") {
        let xml = Xml::parse(bytes).map_err(|e| GoatError::message(e.to_string()))?;
        edits.add_xml(&name, xml, &content_type)?;
    } else {
        edits.add_binary(&name, bytes, &content_type)?;
    }
    let mut targets = std::collections::HashMap::new();
    for rel in edits.rels(part)?.list.iter().filter(|r| !r.external) {
        if edits.exists(&rel.target) {
            targets.insert(rel.id.clone(), Some(copy_part(edits, &rel.target, copied)?));
        }
    }
    copy_rels(edits, part, &name, &targets)?;
    Ok(name)
}

/// Gives `copy` the relationships of `source` under the same ids, those in `targets`
/// pointing at the parts named there instead, or dropped when named with `None`.
fn copy_rels(
    edits: &mut Edits<'_>,
    source: &str,
    copy: &str,
    targets: &std::collections::HashMap<String, Option<String>>,
) -> Result<(), GoatError> {
    let source_rels = super::rels_name(source);
    if !edits.exists(&source_rels) {
        return Ok(());
    }
    let original = edits.read(&source_rels)?.serialize();
    let mut rels = Xml::parse(original).map_err(|e| GoatError::message(e.to_string()))?;
    let root = rels.root();
    let dir = crate::package::part_dir(copy).to_owned();
    let entries: Vec<NodeId> = rels
        .children(root)
        .filter(|&n| rels.is_element(n))
        .collect();
    for node in entries {
        let Some(id) = rels.attr(node, Ns::None, "Id").map(|i| i.into_owned()) else {
            continue;
        };
        match targets.get(&id) {
            Some(Some(target)) => {
                let relative = super::relative_target(&dir, target);
                rels.set_attr(node, "Target", &relative);
            }
            Some(None) => rels.detach(node),
            None => {}
        }
    }
    let name = super::rels_name(copy);
    edits.add_xml(
        &name,
        rels,
        "application/vnd.openxmlformats-package.relationships+xml",
    )?;
    // Relationship parts take the rels default, not an override.
    let types = edits.write("[Content_Types].xml")?;
    let target = format!("/{name}");
    let overrides: Vec<NodeId> = types
        .children(types.root())
        .filter(|&n| types.attr(n, Ns::None, "PartName").as_deref() == Some(target.as_str()))
        .collect();
    for node in overrides {
        types.detach(node);
    }
    Ok(())
}

/// A notes page for `slide`, with a notes master made from the deck's theme when the deck
/// has none.
fn create_notes(edits: &mut Edits<'_>, main: &str, slide: &str) -> Result<String, GoatError> {
    let presentation_rels = edits.rels(main)?;
    let master = match presentation_rels
        .by_kind("notesMaster")
        .map(|r| r.target.clone())
    {
        Some(master) => master,
        None => {
            let theme_source = presentation_rels
                .by_kind("theme")
                .map(|r| r.target.clone())
                .ok_or_else(|| {
                    GoatError::message("the deck has no theme to make a notes master from")
                })?;
            let theme_bytes = edits.bytes(&theme_source)?;
            let theme_part = edits.unique_name("ppt/theme/theme{}.xml");
            let theme = Xml::parse(theme_bytes).map_err(|e| GoatError::message(e.to_string()))?;
            edits.add_xml(&theme_part, theme, THEME_TYPE)?;
            let master_part = edits.unique_name("ppt/notesMasters/notesMaster{}.xml");
            let xml = Xml::parse_str(format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:notesMaster xmlns:a=\"{a}\" xmlns:r=\"{r}\" xmlns:p=\"{p}\"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/><p:sp><p:nvSpPr><p:cNvPr id=\"2\" name=\"Slide Image Placeholder 1\"/><p:cNvSpPr><a:spLocks noGrp=\"1\" noRot=\"1\" noChangeAspect=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"sldImg\" idx=\"2\"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"1143000\" y=\"685800\"/><a:ext cx=\"4572000\" cy=\"3429000\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr></p:sp><p:sp><p:nvSpPr><p:cNvPr id=\"3\" name=\"Notes Placeholder 2\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"body\" sz=\"quarter\" idx=\"3\"/></p:nvPr></p:nvSpPr><p:spPr><a:xfrm><a:off x=\"685800\" y=\"4343400\"/><a:ext cx=\"5486400\" cy=\"4114800\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></p:spPr><p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:endParaRPr lang=\"en-US\"/></a:p></p:txBody></p:sp></p:spTree></p:cSld><p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/><p:notesStyle><a:lvl1pPr><a:defRPr sz=\"1200\"/></a:lvl1pPr></p:notesStyle></p:notesMaster>",
                a = super::NAMESPACES[2].1,
                r = super::RELATIONSHIPS,
                p = super::NAMESPACES[3].1
            ))
            .map_err(|e| GoatError::message(e.to_string()))?;
            edits.add_xml(&master_part, xml, NOTES_MASTER_TYPE)?;
            edits.add_rel(&master_part, "theme", &theme_part, false)?;
            let rid = edits.add_rel(main, "notesMaster", &master_part, false)?;
            let presentation = edits.write(main)?;
            let root = presentation.root();
            let node = fragment(
                presentation,
                &format!(
                    "<p:notesMasterIdLst><p:notesMasterId r:id=\"{rid}\"/></p:notesMasterIdLst>"
                ),
            )?[0];
            match presentation.child(root, Ns::P, "sldMasterIdLst") {
                Some(masters) => presentation.insert_after(masters, node),
                None => presentation.append_child(root, node),
            }
            master_part
        }
    };
    let part = edits.unique_name("ppt/notesSlides/notesSlide{}.xml");
    let xml = Xml::parse_str(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<p:notes xmlns:a=\"{a}\" xmlns:r=\"{r}\" xmlns:p=\"{p}\"><p:cSld><p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr/><p:sp><p:nvSpPr><p:cNvPr id=\"2\" name=\"Slide Image Placeholder 1\"/><p:cNvSpPr><a:spLocks noGrp=\"1\" noRot=\"1\" noChangeAspect=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"sldImg\"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp><p:sp><p:nvSpPr><p:cNvPr id=\"3\" name=\"Notes Placeholder 2\"/><p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"body\" idx=\"1\"/></p:nvPr></p:nvSpPr><p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:endParaRPr lang=\"en-US\"/></a:p></p:txBody></p:sp></p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:notes>",
        a = super::NAMESPACES[2].1,
        r = super::RELATIONSHIPS,
        p = super::NAMESPACES[3].1
    ))
    .map_err(|e| GoatError::message(e.to_string()))?;
    edits.add_xml(&part, xml, NOTES_TYPE)?;
    edits.add_rel(&part, "notesMaster", &master, false)?;
    edits.add_rel(&part, "slide", slide, false)?;
    edits.add_rel(slide, "notesSlide", &part, false)?;
    Ok(part)
}

/// Replaces `find` in a DrawingML paragraph across its runs; the count.
fn replace_in_paragraph(xml: &mut Xml, p: NodeId, find: &str, replace: &str, case: bool) -> usize {
    let nodes: Vec<NodeId> = xml
        .descendants(p)
        .filter(|&n| xml.ns(n) == Ns::A && xml.local(n) == "t")
        .collect();
    let mut texts: Vec<Vec<char>> = nodes
        .iter()
        .map(|&n| xml.text(n).chars().collect())
        .collect();
    let fold = |c: char| {
        if case {
            c
        } else {
            c.to_lowercase().next().unwrap_or(c)
        }
    };
    let needle: Vec<char> = find.chars().map(fold).collect();
    let joined: Vec<char> = texts.iter().flatten().map(|&c| fold(c)).collect();
    let mut matches = Vec::new();
    let mut index = 0;
    while index + needle.len() <= joined.len() {
        if joined[index..index + needle.len()] == needle[..] {
            matches.push(index);
            index += needle.len();
        } else {
            index += 1;
        }
    }
    let mut starts = Vec::new();
    let mut offset = 0;
    for text in &texts {
        starts.push(offset);
        offset += text.len();
    }
    let locate = |position: usize| starts.iter().rposition(|&s| s <= position).unwrap_or(0);
    let mut changed = vec![false; texts.len()];
    for &start in matches.iter().rev() {
        let end = start + needle.len();
        let first = locate(start);
        let last = locate(end - 1);
        let replacement: Vec<char> = replace.chars().collect();
        if first == last {
            let local = start - starts[first];
            texts[first].splice(local..local + needle.len(), replacement);
        } else {
            texts[first].truncate(start - starts[first]);
            texts[first].extend(replacement);
            for middle in first + 1..last {
                texts[middle].clear();
                changed[middle] = true;
            }
            texts[last].drain(..end - starts[last]);
            changed[last] = true;
        }
        changed[first] = true;
    }
    for (index, node) in nodes.iter().enumerate() {
        if changed[index] {
            let text: String = texts[index].iter().collect();
            xml.set_text(*node, &text);
        }
    }
    matches.len()
}
