//! Word operations: text found and replaced across runs, paragraphs and tables inserted,
//! replaced, formatted, and deleted, table cells set, pictures inserted, and headers and
//! footers written.

use std::path::Path;

use goat_common::GoatError;
use serde_json::Value;

use crate::word::read::{blocks, cells, container_name, resolve, rows};
use crate::xml::{NodeId, Ns, Xml};

use super::{Edits, Op, escape, escape_attr, fragment};

pub const OPERATIONS: &[&str] = &[
    "replace_text",
    "set_text",
    "insert_paragraph",
    "insert_page_break",
    "insert_table",
    "insert_image",
    "set_cell",
    "format",
    "delete",
    "set_header",
    "set_footer",
];

/// The schema order of run properties: Word refuses documents whose properties are out
/// of order.
const RUN_ORDER: &[&str] = &[
    "rStyle",
    "rFonts",
    "b",
    "bCs",
    "i",
    "iCs",
    "caps",
    "smallCaps",
    "strike",
    "dstrike",
    "outline",
    "shadow",
    "emboss",
    "imprint",
    "noProof",
    "snapToGrid",
    "vanish",
    "webHidden",
    "color",
    "spacing",
    "w",
    "kern",
    "position",
    "sz",
    "szCs",
    "highlight",
    "u",
    "effect",
    "bdr",
    "shd",
    "fitText",
    "vertAlign",
    "rtl",
    "cs",
    "em",
    "lang",
    "eastAsianLayout",
    "specVanish",
    "oMath",
];

const PARAGRAPH_ORDER: &[&str] = &[
    "pStyle",
    "keepNext",
    "keepLines",
    "pageBreakBefore",
    "framePr",
    "widowControl",
    "numPr",
    "suppressLineNumbers",
    "pBdr",
    "shd",
    "tabs",
    "suppressAutoHyphens",
    "kinsoku",
    "wordWrap",
    "overflowPunct",
    "topLinePunct",
    "autoSpaceDE",
    "autoSpaceDN",
    "bidi",
    "adjustRightInd",
    "snapToGrid",
    "spacing",
    "ind",
    "contextualSpacing",
    "mirrorIndents",
    "suppressOverlap",
    "jc",
    "textDirection",
    "textAlignment",
    "textboxTightWrap",
    "outlineLvl",
    "divId",
    "cnfStyle",
    "rPr",
    "sectPr",
    "pPrChange",
];

/// Replaces (or adds) the child `local` of `parent` with `node`, keeping `order`.
fn put_ordered(xml: &mut Xml, parent: NodeId, node: NodeId, order: &[&str]) {
    let local = xml.local(node).to_owned();
    if let Some(existing) = xml.children(parent).find(|&c| xml.local(c) == local) {
        xml.insert_before(existing, node);
        xml.detach(existing);
        return;
    }
    let rank = |name: &str| order.iter().position(|o| *o == name).unwrap_or(order.len());
    let mine = rank(&local);
    match xml.children(parent).find(|&c| rank(xml.local(c)) > mine) {
        Some(later) => xml.insert_before(later, node),
        None => xml.append_child(parent, node),
    }
}

/// Where an address points: the part holding it and the node.
struct Target {
    part: String,
    node: NodeId,
}

/// The container element of a named part or note: the body, a header or footer, a
/// footnote, endnote, or comment.
fn container(edits: &mut Edits<'_>, main: &str, name: &str) -> Result<(String, NodeId), GoatError> {
    if name == "body" {
        let xml = edits.read(main)?;
        let body = xml
            .child(xml.root(), Ns::W, "body")
            .ok_or_else(|| GoatError::message("the document has no body"))?;
        return Ok((main.to_owned(), body));
    }
    let rels = edits.rels(main)?;
    for (prefix, kind, element) in [
        ("footnote", "footnotes", "footnote"),
        ("endnote", "endnotes", "endnote"),
        ("comment", "comments", "comment"),
    ] {
        if let Some(id) = name
            .strip_prefix(prefix)
            .filter(|id| id.parse::<i64>().is_ok())
        {
            let Some(part) = rels.by_kind(kind).map(|r| r.target.clone()) else {
                return crate::package::fail(format!("the document has no {kind}"));
            };
            let xml = edits.read(&part)?;
            let node = xml
                .children_named(xml.root(), Ns::W, element)
                .find(|&n| xml.attr_any(n, "id").as_deref() == Some(id))
                .ok_or_else(|| GoatError::message(format!("the document has no {element} {id}")))?;
            return Ok((part, node));
        }
    }
    let part = rels
        .list
        .iter()
        .find(|rel| !rel.external && container_name(&rel.target) == name)
        .map(|rel| rel.target.clone())
        .ok_or_else(|| GoatError::message(format!("the document has no part named {name}")))?;
    let xml = edits.read(&part)?;
    Ok((part.clone(), xml.root()))
}

fn target(edits: &mut Edits<'_>, main: &str, op: &Op<'_>, at: &str) -> Result<Target, GoatError> {
    let mut segments = at.split('/');
    let name = segments.next().unwrap_or("");
    let path: Vec<&str> = segments.collect();
    let (part, root) = container(edits, main, name).map_err(|error| op.error(error))?;
    if path.is_empty() {
        return Ok(Target { part, node: root });
    }
    let xml = edits.read(&part)?;
    match resolve(xml, root, &path) {
        Some(node) => Ok(Target { part, node }),
        None => op.fail(format!(
            "the document has no block {at}; `office read` lists addresses"
        )),
    }
}

/// Run properties from an operation's formatting fields.
fn run_properties(op: &Op<'_>) -> Result<String, GoatError> {
    let mut out = String::new();
    if let Some(font) = op.opt_str("font")? {
        let font = escape_attr(font);
        out.push_str(&format!(
            "<w:rFonts w:ascii=\"{font}\" w:hAnsi=\"{font}\" w:eastAsia=\"{font}\" w:cs=\"{font}\"/>"
        ));
    }
    for (key, element) in [("bold", "b"), ("italic", "i")] {
        if let Some(on) = op.opt_bool(key)? {
            out.push_str(&format!("<w:{element} w:val=\"{}\"/>", u8::from(on)));
        }
    }
    if let Some(on) = op.opt_bool("strike")? {
        out.push_str(&format!("<w:strike w:val=\"{}\"/>", u8::from(on)));
    }
    if let Some(color) = op.color("color")? {
        out.push_str(&format!("<w:color w:val=\"{color}\"/>"));
    }
    if let Some(size) = op.opt_f64("size")? {
        if !(1.0..=1638.0).contains(&size) {
            return op.fail("size must be from 1 to 1638 points");
        }
        let half = (size * 2.0).round() as i64;
        out.push_str(&format!(
            "<w:sz w:val=\"{half}\"/><w:szCs w:val=\"{half}\"/>"
        ));
    }
    if let Some(name) = op.opt_str("highlight")? {
        if crate::theme::highlight(name).is_none() && name != "none" {
            return op.fail(
                "highlight must be a Word highlight colour such as yellow, green, cyan, or none",
            );
        }
        out.push_str(&format!("<w:highlight w:val=\"{}\"/>", escape_attr(name)));
    }
    if let Some(on) = op.opt_bool("underline")? {
        out.push_str(&format!(
            "<w:u w:val=\"{}\"/>",
            if on { "single" } else { "none" }
        ));
    }
    Ok(out)
}

/// Runs for `text`: tabs and line breaks as their elements.
fn runs(text: &str, properties: &str) -> String {
    let rpr = if properties.is_empty() {
        String::new()
    } else {
        format!("<w:rPr>{properties}</w:rPr>")
    };
    let mut out = format!("<w:r>{rpr}");
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push_str("<w:br/>");
        }
        for (piece_index, piece) in line.split('\t').enumerate() {
            if piece_index > 0 {
                out.push_str("<w:tab/>");
            }
            if !piece.is_empty() {
                out.push_str(&format!(
                    "<w:t xml:space=\"preserve\">{}</w:t>",
                    escape(piece)
                ));
            }
        }
    }
    out.push_str("</w:r>");
    out
}

/// The style id a style name or id stands for, checked against the document's styles.
fn style_id(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    style: &str,
) -> Result<String, GoatError> {
    let rels = edits.rels(main)?;
    let Some(part) = rels.by_kind("styles").map(|r| r.target.clone()) else {
        return op.fail(format!(
            "the document has no styles, so it has no style {style:?}"
        ));
    };
    let xml = edits.read(&part)?;
    let mut names = Vec::new();
    for node in xml.children_named(xml.root(), Ns::W, "style") {
        let id = xml
            .attr_any(node, "styleId")
            .map(|v| v.into_owned())
            .unwrap_or_default();
        let name = xml
            .child(node, Ns::W, "name")
            .and_then(|n| xml.attr_any(n, "val"))
            .map(|v| v.into_owned())
            .unwrap_or_default();
        if id == style || name.eq_ignore_ascii_case(style) {
            return Ok(id);
        }
        names.push(name);
    }
    op.fail(format!(
        "the document has no style {style:?}; its styles include {:?}",
        &names[..names.len().min(20)]
    ))
}

fn paragraph_xml(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    text: &str,
) -> Result<String, GoatError> {
    let mut ppr = String::new();
    if let Some(style) = op.opt_str("style")? {
        let id = style_id(edits, main, op, style)?;
        ppr.push_str(&format!("<w:pStyle w:val=\"{}\"/>", escape_attr(&id)));
    }
    if let Some(align) = op.opt_str("align")? {
        ppr.push_str(&format!("<w:jc w:val=\"{}\"/>", justify(op, align)?));
    }
    let ppr = if ppr.is_empty() {
        String::new()
    } else {
        format!("<w:pPr>{ppr}</w:pPr>")
    };
    let runs = if text.is_empty() {
        String::new()
    } else {
        runs(text, &run_properties(op)?)
    };
    Ok(format!("<w:p>{ppr}{runs}</w:p>"))
}

fn justify(op: &Op<'_>, align: &str) -> Result<&'static str, GoatError> {
    Ok(match align {
        "left" | "start" => "left",
        "center" => "center",
        "right" | "end" => "right",
        "justify" | "both" => "both",
        _ => return op.fail("align must be left, center, right, or justify"),
    })
}

/// A table cell must end with a paragraph, or Word reports the file damaged: one is
/// added to `container` when it is a cell whose last block is a table, or that has none.
fn end_cell(xml: &mut Xml, container: NodeId) -> Result<(), GoatError> {
    if xml.local(container) != "tc" {
        return Ok(());
    }
    let last = xml
        .children(container)
        .filter(|&c| xml.is_element(c) && xml.local(c) != "tcPr")
        .last();
    if last.is_none_or(|n| xml.local(n) == "tbl") {
        let created = fragment(xml, "<w:p/>")?;
        xml.append_child(container, created[0]);
    }
    Ok(())
}

/// Inserts new block-level XML before or after the block `at`, or at the end of the
/// body when there is no `at`.
fn insert_blocks(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    xml_text: &str,
) -> Result<String, GoatError> {
    let position = op.opt_str("position")?.unwrap_or("after");
    if !matches!(position, "before" | "after") {
        return op.fail("position must be before or after");
    }
    let (part, anchor, append_to) = match op.opt_str("at")? {
        Some(at) => {
            let found = target(edits, main, op, at)?;
            let xml = edits.read(&found.part)?;
            match xml.local(found.node) {
                "p" | "tbl" => (found.part, Some(found.node), None),
                _ => (found.part, None, Some(found.node)),
            }
        }
        None => {
            let (part, body) = container(edits, main, "body")?;
            (part, None, Some(body))
        }
    };
    let xml = edits.write(&part)?;
    let nodes = fragment(xml, xml_text)?;
    match (anchor, append_to) {
        (Some(anchor), _) => {
            let mut cursor = anchor;
            for node in nodes {
                if position == "before" {
                    xml.insert_before(anchor, node);
                } else {
                    xml.insert_after(cursor, node);
                    cursor = node;
                }
            }
        }
        (None, Some(parent)) => {
            // At the end of a container, before a body's section properties.
            let section = xml
                .children(parent)
                .filter(|&c| xml.local(c) == "sectPr")
                .last();
            for node in nodes {
                match section {
                    Some(section) => xml.insert_before(section, node),
                    None => xml.append_child(parent, node),
                }
            }
        }
        (None, None) => {}
    }
    if let Some(container) = anchor.and_then(|a| xml.parent(a)).or(append_to) {
        end_cell(xml, container)?;
    }
    Ok(part)
}

/// Every `w:t` of a paragraph in order, deleted text left out.
fn text_nodes(xml: &Xml, p: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = xml.children(p).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if xml.ns(node) != Ns::W {
            continue;
        }
        match xml.local(node) {
            "t" => out.push(node),
            "del" | "moveFrom" | "pPr" | "rPr" | "instrText" => {}
            _ => {
                let mut children: Vec<NodeId> = xml.children(node).collect();
                children.reverse();
                stack.extend(children);
            }
        }
    }
    out
}

/// Replaces `find` in one paragraph's text, whichever runs the text is split across:
/// each match's replacement goes into the run where the match starts. Returns the count.
fn replace_in_paragraph(
    xml: &mut Xml,
    p: NodeId,
    find: &str,
    replace: &str,
    case: bool,
    all: bool,
) -> usize {
    let nodes = text_nodes(xml, p);
    if nodes.is_empty() {
        return 0;
    }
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
            if !all {
                break;
            }
            index += needle.len();
        } else {
            index += 1;
        }
    }
    if matches.is_empty() {
        return 0;
    }
    // Node starts in the joined text, from the original segmentation.
    let mut starts = Vec::with_capacity(texts.len());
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
        let last = locate(end.saturating_sub(1).max(start));
        let replacement: Vec<char> = replace.chars().collect();
        if first == last {
            let local = start - starts[first];
            texts[first].splice(local..local + needle.len(), replacement);
        } else {
            let local = start - starts[first];
            texts[first].truncate(local);
            texts[first].extend(replacement);
            for middle in first + 1..last {
                texts[middle].clear();
                changed[middle] = true;
            }
            let cut = end - starts[last];
            texts[last].drain(..cut);
            changed[last] = true;
        }
        changed[first] = true;
    }
    for (index, node) in nodes.iter().enumerate() {
        if changed[index] {
            let text: String = texts[index].iter().collect();
            xml.set_text(*node, &text);
            xml.set_attr(*node, "xml:space", "preserve");
        }
    }
    matches.len()
}

fn paragraphs_in(xml: &Xml, node: NodeId) -> Vec<NodeId> {
    if xml.local(node) == "p" {
        return vec![node];
    }
    xml.descendants(node)
        .filter(|&n| xml.ns(n) == Ns::W && xml.local(n) == "p")
        .collect()
}

pub fn apply(
    edits: &mut Edits<'_>,
    main: &str,
    op: &Op<'_>,
    base_dir: &Path,
) -> Result<(), GoatError> {
    match op.name {
        "replace_text" => {
            op.only(&["find", "replace", "all", "match_case", "at"])?;
            let find = op.str("find")?;
            if find.is_empty() {
                return op.fail("find must not be empty");
            }
            let replace = op.str("replace")?;
            let all = op.opt_bool("all")?.unwrap_or(true);
            let case = op.opt_bool("match_case")?.unwrap_or(true);
            let scopes: Vec<(String, NodeId)> = match op.opt_str("at")? {
                Some(at) => {
                    let found = target(edits, main, op, at)?;
                    vec![(found.part, found.node)]
                }
                None => {
                    let mut scopes = vec![container(edits, main, "body")?];
                    let rels = edits.rels(main)?;
                    for rel in rels.list.iter().filter(|r| {
                        !r.external
                            && ["header", "footer", "footnotes", "endnotes"]
                                .iter()
                                .any(|k| crate::package::rel_kind_is(&r.kind, k))
                    }) {
                        let xml = edits.read(&rel.target)?;
                        scopes.push((rel.target.clone(), xml.root()));
                    }
                    scopes
                }
            };
            let mut count = 0;
            for (part, node) in scopes {
                let paragraphs = paragraphs_in(edits.read(&part)?, node);
                let mut found = 0;
                for p in &paragraphs {
                    let probe = edits.read(&part)?;
                    let text: String = text_nodes(probe, *p)
                        .iter()
                        .map(|&t| probe.text(t).into_owned())
                        .collect();
                    let hit = if case {
                        text.contains(find)
                    } else {
                        text.to_lowercase().contains(&find.to_lowercase())
                    };
                    if hit {
                        found +=
                            replace_in_paragraph(edits.write(&part)?, *p, find, replace, case, all);
                        if !all && found > 0 {
                            break;
                        }
                    }
                }
                count += found;
                if !all && count > 0 {
                    break;
                }
            }
            if count == 0 {
                return op.fail(format!("{find:?} is not in the document"));
            }
            Ok(())
        }
        "set_text" => {
            op.only(&["at", "text"])?;
            let at = op.str("at")?;
            let text = op.str("text")?;
            let found = target(edits, main, op, at)?;
            let xml = edits.write(&found.part)?;
            let p = match xml.local(found.node) {
                "p" => found.node,
                "tc" => {
                    let paragraphs: Vec<NodeId> =
                        xml.children_named(found.node, Ns::W, "p").collect();
                    for extra in paragraphs.iter().skip(1) {
                        xml.detach(*extra);
                    }
                    end_cell(xml, found.node)?;
                    match paragraphs.first() {
                        Some(p) => *p,
                        None => xml
                            .children_named(found.node, Ns::W, "p")
                            .next()
                            .ok_or_else(|| op.error("the cell has no paragraph"))?,
                    }
                }
                _ => {
                    return op.fail(format!(
                        "{at} is a table; set_text takes a paragraph or a cell"
                    ));
                }
            };
            set_paragraph_text(xml, p, text)
        }
        "insert_paragraph" => {
            op.only(&[
                "at",
                "position",
                "text",
                "style",
                "align",
                "bold",
                "italic",
                "underline",
                "strike",
                "size",
                "color",
                "font",
                "highlight",
            ])?;
            let text = op.opt_str("text")?.unwrap_or("");
            let mut xml_text = String::new();
            for line in text.split("\n\n") {
                xml_text.push_str(&paragraph_xml(edits, main, op, line)?);
            }
            insert_blocks(edits, main, op, &xml_text).map(|_| ())
        }
        "insert_page_break" => {
            op.only(&["at", "position"])?;
            insert_blocks(
                edits,
                main,
                op,
                "<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>",
            )
            .map(|_| ())
        }
        "insert_table" => {
            op.only(&["at", "position", "rows", "style", "header", "widths"])?;
            let rows = op.rows("rows")?;
            let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
            if rows.is_empty() || columns == 0 {
                return op.fail("rows must hold at least one row with one cell");
            }
            let text_width = text_width_twips(edits, main)?;
            let widths: Vec<i64> = match op.value("widths") {
                Some(Value::Array(list)) => {
                    if list.len() != columns {
                        return op.fail(format!(
                            "widths must give one width in points for each of the {columns} columns"
                        ));
                    }
                    list.iter()
                        .map(|w| w.as_f64().map(|pt| (pt * 20.0).round() as i64))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| op.error("widths must be numbers of points"))?
                }
                Some(_) => return op.fail("widths must be a list of points"),
                None => vec![text_width / columns as i64; columns],
            };
            let style = match op.opt_str("style")? {
                Some(style) => Some(style_id(edits, main, op, style)?),
                None => style_id(edits, main, op, "TableGrid").ok(),
            };
            let header = op.opt_bool("header")?.unwrap_or(false);
            let mut xml_text = String::from("<w:tbl><w:tblPr>");
            if let Some(style) = &style {
                xml_text.push_str(&format!("<w:tblStyle w:val=\"{}\"/>", escape_attr(style)));
            }
            xml_text.push_str("<w:tblW w:w=\"0\" w:type=\"auto\"/>");
            if style.is_none() {
                xml_text.push_str("<w:tblBorders>");
                for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
                    xml_text.push_str(&format!(
                        "<w:{side} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>"
                    ));
                }
                xml_text.push_str("</w:tblBorders>");
            }
            xml_text.push_str("<w:tblLook w:val=\"04A0\" w:firstRow=\"1\" w:lastRow=\"0\" w:firstColumn=\"1\" w:lastColumn=\"0\" w:noHBand=\"0\" w:noVBand=\"1\"/></w:tblPr><w:tblGrid>");
            for width in &widths {
                xml_text.push_str(&format!("<w:gridCol w:w=\"{width}\"/>"));
            }
            xml_text.push_str("</w:tblGrid>");
            for (r, row) in rows.iter().enumerate() {
                xml_text.push_str("<w:tr>");
                if r == 0 && header {
                    xml_text.push_str("<w:trPr><w:tblHeader/></w:trPr>");
                }
                for (c, width) in widths.iter().enumerate() {
                    let text = row.get(c).map(|v| cell_text(v)).unwrap_or_default();
                    let props = if r == 0 && header { "<w:b/>" } else { "" };
                    xml_text.push_str(&format!(
                        "<w:tc><w:tcPr><w:tcW w:w=\"{width}\" w:type=\"dxa\"/></w:tcPr><w:p>{}</w:p></w:tc>",
                        if text.is_empty() { String::new() } else { runs(&text, props) }
                    ));
                }
                xml_text.push_str("</w:tr>");
            }
            xml_text.push_str("</w:tbl>");
            // A table needs a paragraph after it where it would end a cell or the body.
            if op.opt_str("at")?.is_none() {
                xml_text.push_str("<w:p/>");
            }
            insert_blocks(edits, main, op, &xml_text).map(|_| ())
        }
        "set_cell" => {
            op.only(&["at", "row", "column", "text"])?;
            let at = op.str("at")?;
            let text = op.str("text")?;
            let found = target(edits, main, op, at)?;
            let xml = edits.write(&found.part)?;
            let cell = match xml.local(found.node) {
                "tc" => found.node,
                "tbl" => {
                    let row = op.usize("row")?;
                    let column = op.usize("column")?;
                    let tr = *rows(xml, found.node)
                        .get(row)
                        .ok_or_else(|| op.error(format!("the table {at} has no row {row}")))?;
                    *cells(xml, tr).get(column).ok_or_else(|| {
                        op.error(format!("row {row} of {at} has no column {column}"))
                    })?
                }
                _ => return op.fail(format!("{at} is not a table or a cell")),
            };
            let paragraphs: Vec<NodeId> = xml.children_named(cell, Ns::W, "p").collect();
            for extra in paragraphs.iter().skip(1) {
                xml.detach(*extra);
            }
            end_cell(xml, cell)?;
            let p = match paragraphs.first() {
                Some(p) => *p,
                None => xml
                    .children_named(cell, Ns::W, "p")
                    .next()
                    .ok_or_else(|| op.error("the cell has no paragraph"))?,
            };
            set_paragraph_text(xml, p, text)
        }
        "format" => {
            op.only(&[
                "at",
                "style",
                "align",
                "bold",
                "italic",
                "underline",
                "strike",
                "size",
                "color",
                "font",
                "highlight",
            ])?;
            let at = op.str("at")?;
            let found = target(edits, main, op, at)?;
            let properties = run_properties(op)?;
            let style = match op.opt_str("style")? {
                Some(style) => Some(style_id(edits, main, op, style)?),
                None => None,
            };
            let align = match op.opt_str("align")? {
                Some(align) => Some(justify(op, align)?),
                None => None,
            };
            if properties.is_empty() && style.is_none() && align.is_none() {
                return op.fail("format needs at least one of style, align, bold, italic, underline, strike, size, color, font, highlight");
            }
            let xml = edits.write(&found.part)?;
            for p in paragraphs_in(xml, found.node) {
                if style.is_some() || align.is_some() {
                    let ppr = match xml.child(p, Ns::W, "pPr") {
                        Some(ppr) => ppr,
                        None => {
                            let created = fragment(xml, "<w:pPr/>")?;
                            match xml.children(p).next() {
                                Some(first) => xml.insert_before(first, created[0]),
                                None => xml.append_child(p, created[0]),
                            }
                            created[0]
                        }
                    };
                    if let Some(style) = &style {
                        let node = fragment(
                            xml,
                            &format!("<w:pStyle w:val=\"{}\"/>", escape_attr(style)),
                        )?[0];
                        put_ordered(xml, ppr, node, PARAGRAPH_ORDER);
                    }
                    if let Some(align) = align {
                        let node = fragment(xml, &format!("<w:jc w:val=\"{align}\"/>"))?[0];
                        put_ordered(xml, ppr, node, PARAGRAPH_ORDER);
                    }
                }
                if properties.is_empty() {
                    continue;
                }
                let runs: Vec<NodeId> = xml
                    .descendants(p)
                    .filter(|&n| xml.ns(n) == Ns::W && xml.local(n) == "r")
                    .collect();
                for run in runs {
                    let rpr = match xml.child(run, Ns::W, "rPr") {
                        Some(rpr) => rpr,
                        None => {
                            let created = fragment(xml, "<w:rPr/>")?;
                            match xml.children(run).next() {
                                Some(first) => xml.insert_before(first, created[0]),
                                None => xml.append_child(run, created[0]),
                            }
                            created[0]
                        }
                    };
                    for node in fragment(xml, &properties)? {
                        put_ordered(xml, rpr, node, RUN_ORDER);
                    }
                }
            }
            Ok(())
        }
        "delete" => {
            op.only(&["at"])?;
            let at = op.str("at")?;
            let found = target(edits, main, op, at)?;
            let xml = edits.write(&found.part)?;
            match xml.local(found.node) {
                "p" | "tbl" => {}
                _ => return op.fail(format!("{at} is not a paragraph or a table")),
            }
            if xml
                .child(found.node, Ns::W, "pPr")
                .and_then(|ppr| xml.child(ppr, Ns::W, "sectPr"))
                .is_some()
            {
                return op.fail(format!("{at} ends a section; deleting it would join two sections with different page setups"));
            }
            let parent = xml.parent(found.node);
            xml.detach(found.node);
            match parent {
                Some(parent) => end_cell(xml, parent),
                None => Ok(()),
            }
        }
        "insert_image" => {
            op.only(&["at", "position", "path", "width", "height", "description"])?;
            let super::Picture {
                bytes,
                extension,
                content_type,
                pixels: (px_w, px_h),
            } = super::picture(op, base_dir)?;
            let text_width_pt = text_width_twips(edits, main)? as f64 / 20.0;
            let natural = (f64::from(px_w) * 0.75, f64::from(px_h) * 0.75);
            let (w, h) = match (op.opt_f64("width")?, op.opt_f64("height")?) {
                (Some(w), Some(h)) => (w, h),
                (Some(w), None) => (w, w * natural.1 / natural.0.max(1.0)),
                (None, Some(h)) => (h * natural.0 / natural.1.max(1.0), h),
                (None, None) => {
                    let scale = (text_width_pt / natural.0.max(1.0)).min(1.0);
                    (natural.0 * scale, natural.1 * scale)
                }
            };
            if w <= 0.0 || h <= 0.0 {
                return op.fail("width and height must be more than 0 points");
            }
            // The picture's relationship belongs to the part that shows it.
            let part = match op.opt_str("at")? {
                Some(at) => target(edits, main, op, at)?.part,
                None => main.to_owned(),
            };
            let media = edits.unique_name(&format!("word/media/image{{}}.{extension}"));
            edits.add_binary(&media, bytes, content_type)?;
            let rid = edits.add_rel(&part, "image", &media, false)?;
            let id = next_drawing_id(edits.read(&part)?);
            let (cx, cy) = ((w * 12700.0).round() as i64, (h * 12700.0).round() as i64);
            let description = escape_attr(op.opt_str("description")?.unwrap_or(""));
            let drawing = format!(
                "<w:p><w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:docPr id=\"{id}\" name=\"Picture {id}\" descr=\"{description}\"/><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{id}\" name=\"Picture {id}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r></w:p>"
            );
            insert_blocks(edits, main, op, &drawing).map(|_| ())
        }
        "set_header" | "set_footer" => {
            op.only(&["text", "kind", "style"])?;
            let text = op.str("text")?;
            let kind = op.opt_str("kind")?.unwrap_or("default");
            if !matches!(kind, "default" | "first" | "even") {
                return op.fail("kind must be default, first, or even");
            }
            let header = op.name == "set_header";
            let (element, reference, relation) = if header {
                ("hdr", "headerReference", "header")
            } else {
                ("ftr", "footerReference", "footer")
            };
            let style = op.opt_str("style")?.map(str::to_owned).or_else(|| {
                style_id(edits, main, op, if header { "Header" } else { "Footer" }).ok()
            });
            let mut content = String::new();
            for line in text.split('\n') {
                let ppr = style
                    .as_ref()
                    .map(|s| format!("<w:pPr><w:pStyle w:val=\"{}\"/></w:pPr>", escape_attr(s)))
                    .unwrap_or_default();
                content.push_str(&format!("<w:p>{ppr}{}</w:p>", field_runs(line)));
            }
            // Every part of this kind the sections name gets the new content.
            let sections: Vec<NodeId> = {
                let xml = edits.read(main)?;
                let body = xml
                    .child(xml.root(), Ns::W, "body")
                    .ok_or_else(|| op.error("the document has no body"))?;
                let mut list: Vec<NodeId> = blocks(xml, body)
                    .into_iter()
                    .filter_map(|p| {
                        xml.child(p, Ns::W, "pPr")
                            .and_then(|ppr| xml.child(ppr, Ns::W, "sectPr"))
                    })
                    .collect();
                if let Some(last) = xml.child(body, Ns::W, "sectPr") {
                    list.push(last);
                }
                list
            };
            let rels = edits.rels(main)?;
            let mut parts = Vec::new();
            {
                let xml = edits.read(main)?;
                for &section in &sections {
                    for node in xml.children_named(section, Ns::W, reference) {
                        if xml.attr_any(node, "type").as_deref().unwrap_or("default") == kind
                            && let Some(rel) =
                                xml.attr(node, Ns::R, "id").and_then(|id| rels.get(&id))
                        {
                            parts.push(rel.target.clone());
                        }
                    }
                }
            }
            parts.sort();
            parts.dedup();
            if parts.is_empty() {
                // A new part, named by the first section and inherited by the rest.
                let name = edits.unique_name(&format!("word/{relation}{{}}.xml"));
                let xml = Xml::parse_str(format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<w:{element} xmlns:w=\"{}\" xmlns:r=\"{}\">{content}</w:{element}>",
                    super::NAMESPACES[0].1,
                    super::RELATIONSHIPS
                ))
                .map_err(|error| op.error(format!("the {relation} could not be built: {error}")))?;
                edits.add_xml(
                    &name,
                    xml,
                    &format!("application/vnd.openxmlformats-officedocument.wordprocessingml.{relation}+xml"),
                )?;
                let rid = edits.add_rel(main, relation, &name, false)?;
                let Some(&first) = sections.first() else {
                    return op.fail("the document has no section to give a header or footer");
                };
                let xml = edits.write(main)?;
                let node = fragment(
                    xml,
                    &format!("<w:{reference} w:type=\"{kind}\" r:id=\"{rid}\"/>"),
                )?[0];
                // References come first in a section's properties.
                match xml
                    .children(first)
                    .find(|&c| !matches!(xml.local(c), "headerReference" | "footerReference"))
                {
                    Some(after) => xml.insert_before(after, node),
                    None => xml.append_child(first, node),
                }
                if kind == "first" {
                    let title = fragment(xml, "<w:titlePg/>")?[0];
                    put_ordered(xml, first, title, SECTION_ORDER);
                }
            } else {
                for part in parts {
                    let xml = edits.write(&part)?;
                    let root = xml.root();
                    let children: Vec<NodeId> = xml.children(root).collect();
                    for child in children {
                        xml.detach(child);
                    }
                    for node in fragment(xml, &content)? {
                        xml.append_child(root, node);
                    }
                }
            }
            if kind == "even" {
                let rels = edits.rels(main)?;
                if let Some(settings) = rels.by_kind("settings").map(|r| r.target.clone()) {
                    let xml = edits.write(&settings)?;
                    let root = xml.root();
                    if xml.child(root, Ns::W, "evenAndOddHeaders").is_none() {
                        let node = fragment(xml, "<w:evenAndOddHeaders/>")?[0];
                        put_ordered(xml, root, node, SETTINGS_ORDER);
                    }
                }
            }
            Ok(())
        }
        other => op.fail(format!(
            "Word documents take {}, not {other:?}",
            OPERATIONS.join(", ")
        )),
    }
}

const SECTION_ORDER: &[&str] = &[
    "headerReference",
    "footerReference",
    "footnotePr",
    "endnotePr",
    "type",
    "pgSz",
    "pgMar",
    "paperSrc",
    "pgBorders",
    "lnNumType",
    "pgNumType",
    "cols",
    "formProt",
    "vAlign",
    "noEndnote",
    "titlePg",
    "textDirection",
    "bidi",
    "rtlGutter",
    "docGrid",
    "printerSettings",
    "sectPrChange",
];

const SETTINGS_ORDER: &[&str] = &[
    "writeProtection",
    "view",
    "zoom",
    "removePersonalInformation",
    "removeDateAndTime",
    "doNotDisplayPageBoundaries",
    "displayBackgroundShape",
    "printPostScriptOverText",
    "printFractionalCharacterWidth",
    "printFormsData",
    "embedTrueTypeFonts",
    "embedSystemFonts",
    "saveSubsetFonts",
    "saveFormsData",
    "mirrorMargins",
    "alignBordersAndEdges",
    "bordersDoNotSurroundHeader",
    "bordersDoNotSurroundFooter",
    "gutterAtTop",
    "hideSpellingErrors",
    "hideGrammaticalErrors",
    "activeWritingStyle",
    "proofState",
    "formsDesign",
    "attachedTemplate",
    "linkStyles",
    "stylePaneFormatFilter",
    "stylePaneSortMethod",
    "documentType",
    "mailMerge",
    "revisionView",
    "trackRevisions",
    "doNotTrackMoves",
    "doNotTrackFormatting",
    "documentProtection",
    "autoFormatOverride",
    "styleLockTheme",
    "styleLockQFSet",
    "defaultTabStop",
    "autoHyphenation",
    "consecutiveHyphenLimit",
    "hyphenationZone",
    "doNotHyphenateCaps",
    "showEnvelope",
    "summaryLength",
    "clickAndTypeStyle",
    "defaultTableStyle",
    "evenAndOddHeaders",
];

/// Runs for header or footer text, `{PAGE}` and `{NUMPAGES}` as page number fields.
fn field_runs(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        let name = &rest[start + 1..start + end];
        if !matches!(name, "PAGE" | "NUMPAGES") {
            out.push_str(&runs(&rest[..start + end + 1], ""));
            rest = &rest[start + end + 1..];
            continue;
        }
        if start > 0 {
            out.push_str(&runs(&rest[..start], ""));
        }
        out.push_str(&format!(
            "<w:fldSimple w:instr=\" {name} \"><w:r><w:t>1</w:t></w:r></w:fldSimple>"
        ));
        rest = &rest[start + end + 1..];
    }
    if !rest.is_empty() {
        out.push_str(&runs(rest, ""));
    }
    out
}

fn cell_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Replaces a paragraph's content with `text`, in its first run's formatting.
fn set_paragraph_text(xml: &mut Xml, p: NodeId, text: &str) -> Result<(), GoatError> {
    let first_rpr = xml
        .descendants(p)
        .find(|&n| xml.ns(n) == Ns::W && xml.local(n) == "r")
        .and_then(|r| xml.child(r, Ns::W, "rPr"))
        .map(|rpr| xml.deep_copy(rpr));
    let children: Vec<NodeId> = xml.children(p).filter(|&c| xml.local(c) != "pPr").collect();
    for child in children {
        xml.detach(child);
    }
    if text.is_empty() {
        return Ok(());
    }
    for run in fragment(xml, &runs(text, ""))? {
        if let Some(rpr) = first_rpr {
            let copy = xml.deep_copy(rpr);
            match xml.children(run).next() {
                Some(first) => xml.insert_before(first, copy),
                None => xml.append_child(run, copy),
            }
        }
        xml.append_child(p, run);
    }
    Ok(())
}

/// The width of the text column of the last section, in twips.
fn text_width_twips(edits: &mut Edits<'_>, main: &str) -> Result<i64, GoatError> {
    let xml = edits.read(main)?;
    let section = xml
        .child(xml.root(), Ns::W, "body")
        .and_then(|b| xml.child(b, Ns::W, "sectPr"));
    let number = |parent: Option<NodeId>, element: &str, attr: &str, default: f32| {
        parent
            .and_then(|s| xml.child(s, Ns::W, element))
            .and_then(|n| crate::word::props::number(xml, n, attr))
            .unwrap_or(default)
    };
    let width = number(section, "pgSz", "w", 12240.0);
    let left = number(section, "pgMar", "left", 1440.0);
    let right = number(section, "pgMar", "right", 1440.0);
    Ok(((width - left - right).max(1440.0)) as i64)
}

/// A drawing id no other drawing in the part uses.
fn next_drawing_id(xml: &Xml) -> u64 {
    xml.descendants(xml.root())
        .filter(|&n| matches!(xml.local(n), "docPr" | "cNvPr"))
        .filter_map(|n| {
            xml.attr(n, Ns::None, "id")
                .and_then(|i| i.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0)
        + 1
}
