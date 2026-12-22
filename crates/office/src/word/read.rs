//! A Word document read as JSON: sections, every block with a stable address, runs with
//! their effective formatting, tables, headers and footers, notes, comments, and styles.
//!
//! Addresses name a block by its container and its index there: `body/3` is the body's
//! fourth block, `body/5/r1/c2/0` the first block of the cell in row 1, column 2 of the
//! table `body/5`, `header1/0` the first block of the part `header1.xml`, `footnote2/0`
//! and `comment4/0` the first block of footnote 2 and comment 4.

use std::rc::Rc;

use goat_common::GoatError;
use serde_json::{Map, Value, json};

use crate::package::{Package, fail};
use crate::xml::{NodeId, Ns, Xml};

use super::Doc;
use super::props::{RunProps, Underline, WordColor};

/// The blocks of a container (`w:body`, `w:tc`, `w:hdr`, `w:footnote`, ...), with content
/// controls, custom XML, and tracked insertions opened, and section properties left out.
pub fn blocks(xml: &Xml, container: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = xml.children(container).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if xml.ns(node) != Ns::W {
            continue;
        }
        match xml.local(node) {
            "p" | "tbl" => out.push(node),
            "sdt" | "customXml" | "ins" | "moveTo" => {
                let inner = xml.child(node, Ns::W, "sdtContent").unwrap_or(node);
                let mut nested: Vec<NodeId> = xml.children(inner).collect();
                nested.reverse();
                stack.extend(nested);
            }
            _ => {}
        }
    }
    out
}

/// The rows of a table and the cells of a row, content controls opened.
pub fn rows(xml: &Xml, table: NodeId) -> Vec<NodeId> {
    flat(xml, table, "tr")
}

pub fn cells(xml: &Xml, row: NodeId) -> Vec<NodeId> {
    flat(xml, row, "tc")
}

fn flat(xml: &Xml, parent: NodeId, name: &str) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack: Vec<NodeId> = xml.children(parent).collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        let local = xml.local(node);
        if local == name {
            out.push(node);
        } else if matches!(local, "sdt" | "customXml") {
            let inner = xml.child(node, Ns::W, "sdtContent").unwrap_or(node);
            let mut nested: Vec<NodeId> = xml.children(inner).collect();
            nested.reverse();
            stack.extend(nested);
        }
    }
    out
}

/// The node an address names below `container`; the address is the part after the
/// container's own name.
pub fn resolve(xml: &Xml, container: NodeId, path: &[&str]) -> Option<NodeId> {
    let (first, rest) = path.split_first()?;
    let index: usize = first.parse().ok()?;
    let block = *blocks(xml, container).get(index)?;
    match rest {
        [] => Some(block),
        [row, col, tail @ ..] => {
            let row: usize = row.strip_prefix('r')?.parse().ok()?;
            let col: usize = col.strip_prefix('c')?.parse().ok()?;
            let tr = *rows(xml, block).get(row)?;
            let tc = *cells(xml, tr).get(col)?;
            if tail.is_empty() {
                Some(tc)
            } else {
                resolve(xml, tc, tail)
            }
        }
        _ => None,
    }
}

/// The visible text of a paragraph: tabs, breaks, and symbols included, deleted text and
/// field instructions left out, field results kept.
pub fn paragraph_text(xml: &Xml, p: NodeId) -> String {
    let mut out = String::new();
    let mut in_code = 0usize;
    collect_text(xml, p, &mut out, &mut in_code);
    out
}

fn collect_text(xml: &Xml, node: NodeId, out: &mut String, in_code: &mut usize) {
    // Depth first without recursion: elements nest without limit in a file.
    let mut pending: Vec<NodeId> = xml.children(node).collect();
    pending.reverse();
    let descend = |pending: &mut Vec<NodeId>, node: NodeId| {
        let start = pending.len();
        pending.extend(xml.children(node));
        pending[start..].reverse();
    };
    while let Some(child) = pending.pop() {
        if xml.ns(child) == Ns::Mc && xml.local(child) == "AlternateContent" {
            if let Some(fallback) = xml.children(child).find(|&c| xml.local(c) == "Fallback") {
                descend(&mut pending, fallback);
            }
            continue;
        }
        if xml.ns(child) == Ns::M {
            // Equations read as their text.
            for t in xml
                .descendants(child)
                .filter(|&n| xml.ns(n) == Ns::M && xml.local(n) == "t")
            {
                out.push_str(&xml.text(t));
            }
            continue;
        }
        if xml.ns(child) != Ns::W {
            continue;
        }
        match xml.local(child) {
            "del" | "moveFrom" | "pPr" | "rPr" | "drawing" | "pict" => {}
            "fldChar" => match xml.attr_any(child, "fldCharType").as_deref() {
                Some("begin") => *in_code += 1,
                Some("separate") | Some("end") => *in_code = in_code.saturating_sub(1),
                _ => {}
            },
            "t" if *in_code == 0 => out.push_str(&xml.text(child)),
            "tab" | "ptab" if *in_code == 0 => out.push('\t'),
            "br" | "cr" if *in_code == 0 => out.push('\n'),
            "noBreakHyphen" if *in_code == 0 => out.push('\u{2011}'),
            "sym" if *in_code == 0 => {
                let font = xml.attr_any(child, "font").unwrap_or_default();
                if let Some(ch) = xml
                    .attr_any(child, "char")
                    .and_then(|c| u32::from_str_radix(&c, 16).ok())
                    .and_then(|code| {
                        crate::fonts::symbol_char(&font, code).or_else(|| char::from_u32(code))
                    })
                {
                    out.push(ch);
                }
            }
            "instrText" | "delText" => {}
            _ => descend(&mut pending, child),
        }
    }
}

/// The text boxes a paragraph anchors, each its content element: those of a drawing's
/// current form, not the older copy kept for other programs.
fn text_boxes(xml: &Xml, p: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut pending: Vec<NodeId> = xml.children(p).collect();
    pending.reverse();
    while let Some(node) = pending.pop() {
        if xml.local(node) == "txbxContent" {
            out.push(node);
            continue;
        }
        let children: Vec<NodeId> =
            if xml.ns(node) == Ns::Mc && xml.local(node) == "AlternateContent" {
                xml.children(node)
                    .find(|&c| xml.local(c) == "Choice")
                    .or_else(|| xml.children(node).find(|&c| xml.local(c) == "Fallback"))
                    .into_iter()
                    .collect()
            } else {
                xml.children(node).collect()
            };
        pending.extend(children.into_iter().rev());
    }
    out
}

fn color_hex(color: &Option<WordColor>) -> Option<String> {
    match color {
        Some(WordColor::Rgb(c)) => Some(format!(
            "{:02X}{:02X}{:02X}",
            (c.r * 255.0).round() as u8,
            (c.g * 255.0).round() as u8,
            (c.b * 255.0).round() as u8
        )),
        _ => None,
    }
}

/// A run's formatting as JSON: only what differs from plain text, and its font and size.
fn run_json(doc: &Doc<'_>, props: &RunProps) -> Map<String, Value> {
    let mut out = Map::new();
    let font = props
        .fonts
        .ascii
        .clone()
        .or_else(|| props.fonts.high_ansi.clone())
        .map(|name| match name.strip_prefix('@') {
            Some(reference) => doc.theme.font(reference).unwrap_or(&name).to_owned(),
            None => name,
        });
    if let Some(font) = font {
        out.insert("font".into(), font.into());
    }
    if let Some(size) = props.size {
        out.insert("size".into(), json!(size / 2.0));
    }
    for (name, value) in [
        ("bold", props.bold),
        ("italic", props.italic),
        ("strike", props.strike),
        ("caps", props.caps),
        ("small_caps", props.small_caps),
        ("hidden", props.hidden),
    ] {
        if value == Some(true) {
            out.insert(name.into(), true.into());
        }
    }
    if props.underline.is_some_and(|u| u != Underline::None) {
        out.insert("underline".into(), true.into());
    }
    if let Some(color) = color_hex(&props.color) {
        out.insert("color".into(), color.into());
    }
    if let Some(highlight) = props.highlight {
        out.insert(
            "highlight".into(),
            format!(
                "{:02X}{:02X}{:02X}",
                (highlight.r * 255.0).round() as u8,
                (highlight.g * 255.0).round() as u8,
                (highlight.b * 255.0).round() as u8
            )
            .into(),
        );
    }
    out
}

/// Reads one container's blocks.
struct Reader<'d, 'p> {
    doc: &'d Doc<'p>,
    xml: &'d Xml,
    rels: &'d crate::package::Rels,
}

impl Reader<'_, '_> {
    /// The blocks of a container; tables in tables and text boxes nest as deep as the
    /// stack holds.
    fn blocks(&self, container: NodeId, prefix: &str) -> Result<Vec<Value>, GoatError> {
        if pdf_host::stack::check().is_err() {
            return fail("the document nests tables or text boxes deeper than the stack holds");
        }
        blocks(self.xml, container)
            .into_iter()
            .enumerate()
            .map(|(index, node)| {
                let at = format!("{prefix}/{index}");
                if self.xml.local(node) == "tbl" {
                    self.table(node, &at)
                } else {
                    self.paragraph(node, &at)
                }
            })
            .collect()
    }

    fn paragraph(&self, p: NodeId, at: &str) -> Result<Value, GoatError> {
        let xml = self.xml;
        let doc = self.doc;
        let ppr = xml.child(p, Ns::W, "pPr");
        let direct = ppr.map(|n| super::props::ParaProps::parse(xml, n, &doc.theme));
        let style = direct
            .as_ref()
            .and_then(|d| d.style.clone())
            .or_else(|| doc.styles.default_paragraph().map(str::to_owned));
        let (style_para, style_run) = style
            .as_deref()
            .map_or_else(Default::default, |id| doc.styles.paragraph(id));
        let mut base = doc.styles.run_defaults.clone();
        base.merge(&style_run);
        let mut out = Map::new();
        out.insert("at".into(), at.into());
        out.insert("type".into(), "paragraph".into());
        if let Some(style) = &style {
            out.insert("style".into(), style.clone().into());
            if let Some(name) = doc.styles.name(style) {
                out.insert("style_name".into(), name.into());
            }
        }
        out.insert("text".into(), paragraph_text(xml, p).into());
        let justify = direct
            .as_ref()
            .and_then(|d| d.justify)
            .or(style_para.justify);
        if let Some(justify) = justify {
            out.insert("align".into(), format!("{justify:?}").to_lowercase().into());
        }
        let num = direct
            .as_ref()
            .and_then(|d| d.num_id.clone())
            .or(style_para.num_id.clone())
            .filter(|n| n != "0");
        if let Some(num) = num {
            let level = direct
                .as_ref()
                .and_then(|d| d.level)
                .or(style_para.level)
                .unwrap_or(0);
            let label = doc
                .numbering
                .borrow_mut()
                .next(&num, level, &doc.styles)
                .map(|(label, _)| label);
            out.insert(
                "list".into(),
                json!({ "id": num, "level": level, "label": label }),
            );
        }
        if let Some(level) = direct
            .as_ref()
            .and_then(|d| d.outline)
            .or(style_para.outline)
        {
            out.insert("outline_level".into(), level.into());
        }
        let mut runs = Vec::new();
        self.runs(p, &base, &mut runs);
        out.insert("runs".into(), Value::Array(runs));
        // Words in text boxes the paragraph anchors.
        let mut boxes = Vec::new();
        for (index, content) in text_boxes(xml, p).into_iter().enumerate() {
            let blocks = self.blocks(content, &format!("{at}/box{index}"))?;
            boxes.push(Value::from(joined_text(&blocks)));
        }
        if !boxes.is_empty() {
            out.insert("text_boxes".into(), Value::Array(boxes));
        }
        Ok(Value::Object(out))
    }

    /// The runs of a paragraph, each with its formatting and the link it is in; walked
    /// without recursion, as links and other wrappers nest without limit in a file.
    fn runs(&self, node: NodeId, base: &RunProps, out: &mut Vec<Value>) {
        let xml = self.xml;
        let mut pending: Vec<(NodeId, Option<Rc<str>>)> =
            xml.children(node).map(|c| (c, None)).collect();
        pending.reverse();
        while let Some((child, link)) = pending.pop() {
            let link = link.as_deref();
            if xml.ns(child) != Ns::W {
                continue;
            }
            let inside = |pending: &mut Vec<(NodeId, Option<Rc<str>>)>, link: Option<Rc<str>>| {
                let start = pending.len();
                pending.extend(xml.children(child).map(|c| (c, link.clone())));
                pending[start..].reverse();
            };
            match xml.local(child) {
                "r" => {
                    let mut props = base.clone();
                    if let Some(rpr) = xml.child(child, Ns::W, "rPr") {
                        let direct = RunProps::parse(xml, rpr, &self.doc.theme);
                        if let Some(style) = &direct.style {
                            props.merge(&self.doc.styles.character(style));
                        }
                        props.merge(&direct);
                    }
                    let mut text = String::new();
                    let mut ignored = 0;
                    collect_text(xml, child, &mut text, &mut ignored);
                    let mut run = run_json(self.doc, &props);
                    let note = xml.children(child).find(|&c| {
                        matches!(xml.local(c), "footnoteReference" | "endnoteReference")
                    });
                    if let Some(note) = note {
                        run.insert(
                            if xml.local(note) == "footnoteReference" {
                                "footnote"
                            } else {
                                "endnote"
                            }
                            .into(),
                            xml.attr_any(note, "id")
                                .map_or(Value::Null, |id| Value::from(id.into_owned())),
                        );
                    }
                    if xml
                        .children(child)
                        .any(|c| matches!(xml.local(c), "drawing" | "pict"))
                    {
                        run.insert("drawing".into(), true.into());
                    }
                    if text.is_empty()
                        && run.get("footnote").is_none()
                        && run.get("endnote").is_none()
                        && run.get("drawing").is_none()
                    {
                        continue;
                    }
                    let mut entry = Map::new();
                    entry.insert("text".into(), text.into());
                    entry.extend(run);
                    if let Some(link) = link {
                        entry.insert("link".into(), link.into());
                    }
                    out.push(Value::Object(entry));
                }
                "hyperlink" => {
                    let target: Option<Rc<str>> = xml
                        .attr(child, Ns::R, "id")
                        .and_then(|id| self.rels.get(&id).map(|r| Rc::from(r.target.as_str())))
                        .or_else(|| {
                            xml.attr_any(child, "anchor")
                                .map(|a| Rc::from(format!("#{a}")))
                        })
                        .or_else(|| link.map(Rc::from));
                    inside(&mut pending, target);
                }
                "del" | "moveFrom" | "pPr" => {}
                _ => inside(&mut pending, link.map(Rc::from)),
            }
        }
    }

    fn table(&self, tbl: NodeId, at: &str) -> Result<Value, GoatError> {
        let xml = self.xml;
        let style = xml
            .child(tbl, Ns::W, "tblPr")
            .and_then(|pr| xml.child(pr, Ns::W, "tblStyle"))
            .and_then(|s| xml.attr_any(s, "val"))
            .map(|s| s.into_owned());
        let rows: Vec<Value> = rows(xml, tbl)
            .into_iter()
            .enumerate()
            .map(|(r, tr)| {
                let cells: Vec<Value> = cells(xml, tr)
                    .into_iter()
                    .enumerate()
                    .map(|(c, tc)| -> Result<Value, GoatError> {
                        let cell_at = format!("{at}/r{r}/c{c}");
                        let pr = xml.child(tc, Ns::W, "tcPr");
                        let span = pr
                            .and_then(|pr| xml.child(pr, Ns::W, "gridSpan"))
                            .and_then(|s| xml.attr_any(s, "val"))
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or(1);
                        let merge = pr.and_then(|pr| xml.child(pr, Ns::W, "vMerge")).map(|m| {
                            xml.attr_any(m, "val")
                                .map_or_else(|| "continue".to_owned(), |v| v.into_owned())
                        });
                        let blocks = self.blocks(tc, &cell_at)?;
                        let text = joined_text(&blocks);
                        let mut cell = Map::new();
                        cell.insert("at".into(), cell_at.into());
                        cell.insert("text".into(), text.into());
                        if span > 1 {
                            cell.insert("span".into(), span.into());
                        }
                        if let Some(merge) = merge {
                            cell.insert("vertical_merge".into(), merge.into());
                        }
                        cell.insert("blocks".into(), Value::Array(blocks));
                        Ok(Value::Object(cell))
                    })
                    .collect::<Result<_, _>>()?;
                Ok(Value::Array(cells))
            })
            .collect::<Result<_, GoatError>>()?;
        let mut out = Map::new();
        out.insert("at".into(), at.into());
        out.insert("type".into(), "table".into());
        if let Some(style) = style {
            out.insert("style".into(), style.into());
        }
        out.insert("rows".into(), Value::Array(rows));
        Ok(Value::Object(out))
    }
}

/// The text of a container's paragraphs, one per line. Tables inside it are left to
/// their own `text`: joining theirs too would repeat each nested table's words once per
/// level around it.
fn joined_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("paragraph"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn pt(px: f32) -> Value {
    json!((px * 0.75 * 100.0).round() / 100.0)
}

/// The document as JSON, or the part a selector names: `body/3`, `body/3..7`, a
/// container name such as `header1` or `footnote2`, or one of `sections`, `headers`,
/// `footers`, `footnotes`, `endnotes`, `comments`, `styles`.
pub fn read(package: &Package, main: &str, select: Option<&str>) -> Result<Value, GoatError> {
    let doc = super::load(package, main)?;
    let xml = package.xml(main)?;
    let rels = package.rels(main)?;
    let body = xml
        .child(xml.root(), Ns::W, "body")
        .ok_or_else(|| GoatError::message("the document has no body"))?;
    let reader = Reader {
        doc: &doc,
        xml: &xml,
        rels: &rels,
    };
    if let Some(select) = select
        && let Some(rest) = select.strip_prefix("body/")
    {
        if let Some((from, to)) = rest.split_once("..") {
            let (from, to): (usize, usize) = match (from.parse(), to.parse()) {
                (Ok(from), Ok(to)) => (from, to),
                _ => return fail(format!("no blocks {select}: give body/FIRST..LAST")),
            };
            let all = reader.blocks(body, "body")?;
            let picked: Vec<Value> = all
                .into_iter()
                .skip(from)
                .take(to.saturating_sub(from) + 1)
                .collect();
            return Ok(json!({ "body": picked }));
        }
        let path: Vec<&str> = rest.split('/').collect();
        let Some(node) = resolve(&xml, body, &path) else {
            return fail(format!("the document has no block {select}"));
        };
        let value = match xml.local(node) {
            "tbl" => reader.table(node, select)?,
            "tc" => Value::Array(reader.blocks(node, select)?),
            _ => reader.paragraph(node, select)?,
        };
        return Ok(json!({ "body": [value] }));
    }
    let mut out = Map::new();
    let wanted = |key: &str| select.is_none_or(|s| s == key);
    // Sections.
    if wanted("sections") {
        let mut sections = Vec::new();
        let ends: Vec<NodeId> = blocks(&xml, body)
            .into_iter()
            .filter_map(|p| {
                xml.child(p, Ns::W, "pPr")
                    .and_then(|ppr| xml.child(ppr, Ns::W, "sectPr"))
            })
            .chain(xml.child(body, Ns::W, "sectPr"))
            .collect();
        for sect in ends {
            let props = super::sect_props(&xml, Some(sect), &rels);
            let parts = |list: &[Option<String>; 3]| {
                let mut map = Map::new();
                for (kind, part) in ["default", "first", "even"].iter().zip(list) {
                    if let Some(part) = part {
                        map.insert((*kind).into(), container_name(part).into());
                    }
                }
                Value::Object(map)
            };
            sections.push(json!({
                "width_pt": pt(props.page.width),
                "height_pt": pt(props.page.height),
                "margins_pt": [pt(props.page.margin[0]), pt(props.page.margin[1]), pt(props.page.margin[2]), pt(props.page.margin[3])],
                "columns": props.columns.len().max(1),
                "headers": parts(&props.headers),
                "footers": parts(&props.footers),
            }));
        }
        out.insert("sections".into(), Value::Array(sections));
    }
    if select.is_none() {
        out.insert("body".into(), Value::Array(reader.blocks(body, "body")?));
    }
    // Headers and footers.
    for (key, kind) in [("headers", "header"), ("footers", "footer")] {
        let parts: Vec<&crate::package::Rel> = rels.all_of(kind).collect();
        for rel in parts {
            let name = container_name(&rel.target);
            if !(wanted(key) || select == Some(name.as_str())) {
                continue;
            }
            let Ok(part_xml) = package.xml(&rel.target) else {
                continue;
            };
            let part_rels = package.rels(&rel.target).unwrap_or_default();
            let part_reader = Reader {
                doc: &doc,
                xml: &part_xml,
                rels: &part_rels,
            };
            let entry = json!({ "name": name, "part": rel.target, "blocks": part_reader.blocks(part_xml.root(), &name)? });
            if let Some(list) = out
                .entry(key)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
            {
                list.push(entry);
            }
        }
    }
    // Notes.
    for (key, notes, kind) in [
        ("footnotes", doc.footnotes.as_ref(), "footnote"),
        ("endnotes", doc.endnotes.as_ref(), "endnote"),
    ] {
        let Some((_, notes_xml, notes_rels)) = notes else {
            continue;
        };
        let note_reader = Reader {
            doc: &doc,
            xml: notes_xml,
            rels: notes_rels,
        };
        let mut list = Vec::new();
        for note in notes_xml.children_named(notes_xml.root(), Ns::W, kind) {
            let id = notes_xml
                .attr_any(note, "id")
                .map(|i| i.into_owned())
                .unwrap_or_default();
            // Separators are numbered below 1.
            if id.parse::<i64>().is_ok_and(|n| n < 1) || notes_xml.attr_any(note, "type").is_some()
            {
                continue;
            }
            let name = format!("{kind}{id}");
            if !(wanted(key) || select == Some(name.as_str())) {
                continue;
            }
            list.push(
                json!({ "id": id, "name": name, "blocks": note_reader.blocks(note, &name)? }),
            );
        }
        if !list.is_empty() {
            out.insert(key.into(), Value::Array(list));
        }
    }
    // Comments.
    if let Some(rel) = rels.by_kind("comments")
        && let Ok(comments_xml) = package.xml(&rel.target)
    {
        let comments_rels = package.rels(&rel.target).unwrap_or_default();
        let comment_reader = Reader {
            doc: &doc,
            xml: &comments_xml,
            rels: &comments_rels,
        };
        // Where each comment starts in the body.
        let mut anchors = std::collections::HashMap::new();
        for (index, block) in blocks(&xml, body).into_iter().enumerate() {
            for start in xml
                .descendants(block)
                .filter(|&n| xml.local(n) == "commentRangeStart")
            {
                if let Some(id) = xml.attr_any(start, "id") {
                    anchors
                        .entry(id.into_owned())
                        .or_insert(format!("body/{index}"));
                }
            }
        }
        let mut list = Vec::new();
        for comment in comments_xml.children_named(comments_xml.root(), Ns::W, "comment") {
            let id = comments_xml
                .attr_any(comment, "id")
                .map(|i| i.into_owned())
                .unwrap_or_default();
            let name = format!("comment{id}");
            if !(wanted("comments") || select == Some(name.as_str())) {
                continue;
            }
            let blocks = comment_reader.blocks(comment, &name)?;
            let text = joined_text(&blocks);
            list.push(json!({
                "id": id,
                "author": comments_xml.attr_any(comment, "author").map(|a| a.into_owned()),
                "date": comments_xml.attr_any(comment, "date").map(|a| a.into_owned()),
                "anchor": anchors.get(&id),
                "text": text,
                "blocks": blocks,
            }));
        }
        if !list.is_empty() {
            out.insert("comments".into(), Value::Array(list));
        }
    }
    if wanted("styles") {
        out.insert("styles".into(), doc.styles.to_json());
    }
    if out.is_empty() {
        return fail(format!(
            "nothing in the document matches {}; give body/N, body/N..M, a header, footer, note, or comment name, or sections, headers, footers, footnotes, endnotes, comments, styles",
            select.unwrap_or("")
        ));
    }
    Ok(Value::Object(out))
}

/// The name a header, footer, or other part goes by in addresses: its file stem.
pub fn container_name(part: &str) -> String {
    let file = part.rsplit('/').next().unwrap_or(part);
    file.strip_suffix(".xml").unwrap_or(file).to_owned()
}
