//! DrawingML shape trees, as slides, SmartArt drawings, and sheet drawings hold them:
//! shapes with text, pictures, connectors, groups, and graphic frames with tables,
//! charts, and diagrams.

use std::rc::Rc;

use pdf_compose::print::{Color, Group, Item, Matrix, Path, Shape, Stroke};

use crate::drawing::{self, Ctx, Fill, Outline, Xfrm, emu};
use crate::package::Rels;
use crate::text::{self, Inherited};
use crate::xml::{NodeId, Ns, Xml};

/// An element a shape inherits geometry and formatting from, with the relationships of
/// the part it is in.
#[derive(Clone, Copy)]
pub struct Parent<'a> {
    pub xml: &'a Xml,
    pub node: NodeId,
    pub rels: &'a Rels,
}

/// What a shape inherits from, nearest first: a slide placeholder's layout and master
/// placeholders.
pub type Parents<'a> = [Parent<'a>];

/// The non-visual properties element of a shape (`nvSpPr`, `nvPicPr`, ...).
pub fn non_visual(xml: &Xml, node: NodeId) -> Option<NodeId> {
    xml.children(node)
        .find(|&child| xml.local(child).starts_with("nv"))
}

/// Whether a shape is hidden.
pub fn hidden(xml: &Xml, node: NodeId) -> bool {
    non_visual(xml, node)
        .and_then(|nv| xml.children(nv).find(|&c| xml.local(c) == "cNvPr"))
        .and_then(|c| xml.attr(c, Ns::None, "hidden"))
        .is_some_and(|v| v == "1" || v == "true")
}

fn properties(xml: &Xml, node: NodeId) -> Option<NodeId> {
    xml.children(node)
        .find(|&child| matches!(xml.local(child), "spPr" | "grpSpPr"))
}

/// How a group's child coordinates map to its own box: children are placed at their
/// size on the page, so a resized group moves and stretches its children's boxes while
/// their outlines and text keep their sizes, as Office draws them.
#[derive(Clone, Copy)]
struct Map {
    x: f32,
    y: f32,
    sx: f32,
    sy: f32,
}

impl Map {
    const IDENTITY: Map = Map {
        x: 0.0,
        y: 0.0,
        sx: 1.0,
        sy: 1.0,
    };

    fn apply(self, place: Xfrm) -> Xfrm {
        Xfrm {
            x: (place.x - self.x) * self.sx,
            y: (place.y - self.y) * self.sy,
            w: place.w * self.sx,
            h: place.h * self.sy,
            ..place
        }
    }
}

/// The placement of a shape: its own `xfrm`, else the first parent's.
fn placement(xml: &Xml, node: NodeId, parents: &Parents<'_>) -> Option<Xfrm> {
    let own = properties(xml, node)
        .and_then(|pr| xml.child(pr, Ns::A, "xfrm"))
        .or_else(|| {
            // Graphic frames keep their xfrm outside spPr.
            xml.children(node).find(|&child| xml.local(child) == "xfrm")
        })
        .map(|x| drawing::xfrm(xml, x));
    own.or_else(|| {
        parents.iter().find_map(
            |&Parent {
                 xml: px, node: pn, ..
             }| {
                properties(px, pn)
                    .and_then(|pr| px.child(pr, Ns::A, "xfrm"))
                    .map(|x| drawing::xfrm(px, x))
            },
        )
    })
}

/// Every shape of a tree (`spTree`, `grpSp`) in order.
pub fn tree(ctx: &mut Ctx<'_>, xml: &Xml, node: NodeId, inherited: &Inherited) -> Vec<Item> {
    let mut items = Vec::new();
    for child in xml.children(node) {
        items.extend(shape(ctx, xml, child, inherited, &[]));
    }
    items
}

/// One element of a shape tree drawn in its parent's coordinates.
pub fn shape(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    inherited: &Inherited,
    parents: &Parents<'_>,
) -> Vec<Item> {
    shape_in(ctx, xml, node, inherited, parents, Map::IDENTITY)
}

fn shape_in(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    inherited: &Inherited,
    parents: &Parents<'_>,
    map: Map,
) -> Vec<Item> {
    if pdf_host::stack::check().is_err() {
        ctx.warnings
            .note("shapes grouped deeper than the stack holds are not drawn");
        return Vec::new();
    }
    if hidden(xml, node) {
        return Vec::new();
    }
    match xml.local(node) {
        "AlternateContent" => {
            let choice = xml
                .children(node)
                .find(|&c| xml.local(c) == "Choice")
                .filter(|&c| {
                    let requires = xml.attr(c, Ns::None, "Requires").unwrap_or_default();
                    requires
                        .split_whitespace()
                        .all(|p| matches!(p, "a14" | "p14" | "v" | "mc" | "a16" | "p15"))
                })
                .or_else(|| xml.children(node).find(|&c| xml.local(c) == "Fallback"));
            choice.map_or_else(Vec::new, |choice| {
                xml.children(choice)
                    .flat_map(|child| shape_in(ctx, xml, child, inherited, parents, map))
                    .collect()
            })
        }
        "grpSp" => group(ctx, xml, node, inherited, map),
        "sp" | "cxnSp" => sp(ctx, xml, node, inherited, parents, map),
        "pic" => picture(ctx, xml, node, parents, map),
        "graphicFrame" => frame(ctx, xml, node, inherited, parents, map),
        "contentPart" => {
            ctx.warnings.note("ink drawings are not drawn");
            Vec::new()
        }
        _ => Vec::new(),
    }
}

fn group(ctx: &mut Ctx<'_>, xml: &Xml, node: NodeId, inherited: &Inherited, map: Map) -> Vec<Item> {
    let raw = placement(xml, node, &[]).unwrap_or_default();
    let place = map.apply(raw);
    let inner = match raw.child {
        Some([x, y, w, h]) => Map {
            x,
            y,
            sx: if w > 0.0 { place.w / w } else { 1.0 },
            sy: if h > 0.0 { place.h / h } else { 1.0 },
        },
        None => Map {
            x: 0.0,
            y: 0.0,
            sx: map.sx,
            sy: map.sy,
        },
    };
    let mut children = Vec::new();
    for child in xml.children(node) {
        children.extend(shape_in(ctx, xml, child, inherited, &[], inner));
    }
    vec![drawing::place(children, &place)]
}

/// The fill, outline, and font colour of a shape: its own properties, then its style's
/// theme references, then its parents'.
fn formatting(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    parents: &Parents<'_>,
) -> (Fill, Option<Outline>, Option<Color>) {
    let style = xml
        .children(node)
        .find(|&child| xml.local(child) == "style");
    let reference = |name: &str| style.and_then(|s| xml.child(s, Ns::A, name));
    let index = |r: Option<NodeId>| {
        r.and_then(|r| xml.attr(r, Ns::None, "idx"))
            .and_then(|i| i.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let fill_color = reference("fillRef").and_then(|r| drawing::style_color(ctx, xml, r));
    let line_color = reference("lnRef").and_then(|r| drawing::style_color(ctx, xml, r));
    let font_color = reference("fontRef").and_then(|r| drawing::style_color(ctx, xml, r));
    let own = properties(xml, node);
    let fill = own
        .and_then(|pr| drawing::fill_of(ctx, xml, pr, fill_color))
        .or_else(|| {
            parents.iter().find_map(|parent| {
                properties(parent.xml, parent.node).and_then(|pr| {
                    ctx.with_rels(parent.rels, |ctx| {
                        drawing::fill_of(ctx, parent.xml, pr, None)
                    })
                })
            })
        })
        .or_else(|| {
            let idx = index(reference("fillRef"));
            (idx > 0)
                .then(|| drawing::theme_fill(ctx, idx, fill_color))
                .flatten()
        })
        .unwrap_or(Fill::None);
    let line_node = own
        .and_then(|pr| xml.child(pr, Ns::A, "ln").map(|ln| (xml, ln)))
        .or_else(|| {
            parents.iter().find_map(
                |&Parent {
                     xml: px, node: pn, ..
                 }| {
                    properties(px, pn).and_then(|pr| px.child(pr, Ns::A, "ln").map(|ln| (px, ln)))
                },
            )
        });
    let outline = match line_node {
        Some((lx, ln)) => {
            // A line that names no colour takes the style's.
            let theme_line = {
                let idx = index(reference("lnRef"));
                (idx > 0)
                    .then(|| drawing::theme_line(ctx, idx, line_color))
                    .flatten()
            };
            drawing::outline(
                ctx,
                lx,
                ln,
                line_color.or(theme_line.map(|t| t.stroke.color)),
            )
        }
        None => {
            let idx = index(reference("lnRef"));
            (idx > 0)
                .then(|| drawing::theme_line(ctx, idx, line_color))
                .flatten()
        }
    };
    (fill, outline, font_color)
}

fn sp(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    inherited: &Inherited,
    parents: &Parents<'_>,
    map: Map,
) -> Vec<Item> {
    let Some(place) = placement(xml, node, parents).map(|p| map.apply(p)) else {
        return Vec::new();
    };
    let (w, h) = (place.w, place.h);
    let geometry_source = properties(xml, node)
        .filter(|&pr| {
            xml.child(pr, Ns::A, "prstGeom").is_some() || xml.child(pr, Ns::A, "custGeom").is_some()
        })
        .map(|pr| (xml, pr))
        .or_else(|| {
            parents.iter().find_map(
                |&Parent {
                     xml: px, node: pn, ..
                 }| {
                    properties(px, pn)
                        .filter(|&pr| {
                            px.child(pr, Ns::A, "prstGeom").is_some()
                                || px.child(pr, Ns::A, "custGeom").is_some()
                        })
                        .map(|pr| (px, pr))
                },
            )
        });
    let geometry = match geometry_source {
        Some((gx, pr)) => drawing::geometry(ctx, gx, pr, w, h),
        None => crate::geometry::Geometry {
            paths: vec![crate::geometry::GeoPath {
                path: Path::rect(0.0, 0.0, w, h),
                fill: crate::geometry::FillMode::Normal,
                stroke: true,
            }],
            text: [0.0, 0.0, w, h],
        },
    };
    let (fill, outline, font_color) = formatting(ctx, xml, node, parents);
    let mut items = drawing::shape_items(&geometry, &fill, outline.as_ref(), w, h, place.rotation);
    let body = xml
        .children(node)
        .find(|&child| xml.local(child) == "txBody");
    if let Some(body) = body {
        let mut text_inherited = inherited.clone();
        if text_inherited.color.is_none() {
            text_inherited.color = font_color;
        }
        // SmartArt keeps a separate box for its text.
        let rect = xml
            .children(node)
            .find(|&child| xml.local(child) == "txXfrm")
            .map_or(geometry.text, |txfrm| {
                let t = map.apply(drawing::xfrm(xml, txfrm));
                [t.x - place.x, t.y - place.y, t.w, t.h]
            });
        let laid = text::layout(ctx, xml, body, &text_inherited, rect);
        items.extend(laid);
    }
    vec![drawing::place(items, &place)]
}

fn picture(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    parents: &Parents<'_>,
    map: Map,
) -> Vec<Item> {
    let Some(place) = placement(xml, node, parents).map(|p| map.apply(p)) else {
        return Vec::new();
    };
    let (w, h) = (place.w, place.h);
    let blip_fill = xml
        .children(node)
        .find(|&child| xml.local(child) == "blipFill");
    let image = blip_fill
        .and_then(|fill| xml.child(fill, Ns::A, "blip"))
        .and_then(|blip| xml.attr(blip, Ns::R, "embed"))
        .and_then(|id| ctx.image(&id));
    let mut items = Vec::new();
    if let Some(image) = image {
        let crop = blip_fill.map_or([0.0; 4], |fill| drawing::crop(xml, fill));
        let picture = drawing::picture_items(image, w, h, crop);
        // A picture in a shape other than a rectangle is clipped to it.
        let shaped = properties(xml, node)
            .and_then(|pr| xml.child(pr, Ns::A, "prstGeom"))
            .and_then(|g| xml.attr(g, Ns::None, "prst"))
            .is_some_and(|name| name != "rect");
        if shaped && let Some(pr) = properties(xml, node) {
            let geometry = drawing::geometry(ctx, xml, pr, w, h);
            let mut group = Group::at(0.0, 0.0, picture);
            group.clip = geometry
                .paths
                .first()
                .map(|path| Rc::new(path.path.clone()));
            items.push(Item::Group(Box::new(group)));
        } else {
            items.extend(picture);
        }
    } else if blip_fill.is_some() {
        // A picture held only as an embedded video or object preview.
        let video = non_visual(xml, node).is_some_and(|nv| {
            xml.descendants(nv)
                .any(|n| matches!(xml.local(n), "videoFile" | "audioFile" | "media"))
        });
        if video {
            ctx.warnings
                .note("video and audio are drawn as their poster frame only");
        }
    }
    let (_, outline, _) = formatting(ctx, xml, node, parents);
    if let Some(outline) = outline
        && let Some(pr) = properties(xml, node)
    {
        let geometry = drawing::geometry(ctx, xml, pr, w, h);
        items.extend(drawing::shape_items(
            &geometry,
            &Fill::None,
            Some(&outline),
            w,
            h,
            0.0,
        ));
    }
    vec![drawing::place(items, &place)]
}

fn frame(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    inherited: &Inherited,
    parents: &Parents<'_>,
    map: Map,
) -> Vec<Item> {
    let Some(place) = placement(xml, node, parents).map(|p| map.apply(p)) else {
        return Vec::new();
    };
    let (w, h) = (place.w, place.h);
    let Some(data) = xml
        .child(node, Ns::A, "graphic")
        .and_then(|graphic| xml.child(graphic, Ns::A, "graphicData"))
    else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for child in xml.children(data) {
        match (xml.ns(child), xml.local(child)) {
            (Ns::A, "tbl") => items.extend(table(ctx, xml, child, inherited, w)),
            (Ns::C, "chart") => {
                if let Some(target) = xml
                    .attr(child, Ns::R, "id")
                    .and_then(|id| ctx.rels.get(&id).map(|rel| rel.target.clone()))
                {
                    items.extend(crate::chart::render(ctx, &target, w, h));
                }
            }
            (Ns::Dgm, "relIds") => items.extend(text::diagram(ctx, xml, child)),
            (_, "AlternateContent") | (_, "oleObj") => {
                // An embedded object shows its stored preview picture.
                let pic = xml.descendants(child).find(|&n| xml.local(n) == "pic");
                match pic {
                    Some(pic) => {
                        let inner = picture(ctx, xml, pic, &[], Map::IDENTITY);
                        let mut group = Group::at(0.0, 0.0, inner);
                        group.transform = Matrix::IDENTITY;
                        items.push(Item::Group(Box::new(group)));
                    }
                    None => ctx.warnings.note("an embedded object is not drawn"),
                }
            }
            (Ns::Cx, _) | (_, "chartex") => ctx
                .warnings
                .note("charts of the newer kinds (chartex) are not drawn"),
            _ => {}
        }
    }
    vec![drawing::place(items, &Xfrm { ..place })]
}

/// A DrawingML table (`a:tbl`) laid out from its grid: each cell's fill, text, and
/// borders, rows as tall as their text needs.
fn table(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    tbl: NodeId,
    inherited: &Inherited,
    width: f32,
) -> Vec<Item> {
    let columns: Vec<f32> = xml
        .child(tbl, Ns::A, "tblGrid")
        .map(|grid| {
            xml.children(grid)
                .map(|col| xml.attr(col, Ns::None, "w").map_or(0.0, |w| emu(&w)))
                .collect()
        })
        .unwrap_or_default();
    if columns.is_empty() {
        return Vec::new();
    }
    let _ = width;
    let style = table_style(ctx, xml, tbl);
    let props = xml.child(tbl, Ns::A, "tblPr");
    let flag = |name: &str| {
        props
            .and_then(|p| xml.attr(p, Ns::None, name))
            .is_some_and(|v| v == "1" || v == "true")
    };
    let (first_row, last_row, first_col, last_col, band_row, band_col) = (
        flag("firstRow"),
        flag("lastRow"),
        flag("firstCol"),
        flag("lastCol"),
        flag("bandRow"),
        flag("bandCol"),
    );
    let rows: Vec<NodeId> = xml.children_named(tbl, Ns::A, "tr").collect();
    let row_count = rows.len();
    // Lay out every cell's text to find each row's height.
    struct Laid {
        row: usize,
        column: usize,
        span: usize,
        rowspan: usize,
        items: Vec<Item>,
        height: f32,
        fill: Option<Fill>,
        borders: [Option<Outline>; 4],
        anchor: String,
        margins: [f32; 4],
    }
    let mut laid: Vec<Laid> = Vec::new();
    let mut heights: Vec<f32> = rows
        .iter()
        .map(|&tr| xml.attr(tr, Ns::None, "h").map_or(0.0, |h| emu(&h)))
        .collect();
    for (r, &tr) in rows.iter().enumerate() {
        let mut column = 0;
        for tc in xml.children_named(tr, Ns::A, "tc") {
            let attr = |name: &str| xml.attr(tc, Ns::None, name);
            let span = attr("gridSpan")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1usize)
                .max(1);
            let rowspan = attr("rowSpan")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1usize)
                .max(1);
            let merged = attr("hMerge").is_some_and(|v| v == "1")
                || attr("vMerge").is_some_and(|v| v == "1");
            if merged {
                column += 1;
                continue;
            }
            let cell_width: f32 = columns
                [column.min(columns.len() - 1)..(column + span).min(columns.len())]
                .iter()
                .sum();
            let tc_pr = xml.child(tc, Ns::A, "tcPr");
            let margin = |name: &str, default: f32| {
                tc_pr
                    .and_then(|p| xml.attr(p, Ns::None, name))
                    .map_or(default, |v| emu(&v))
            };
            let margins = [
                margin("marL", 9.6),
                margin("marT", 4.8),
                margin("marR", 9.6),
                margin("marB", 4.8),
            ];
            // Regions of the table style that apply, lowest precedence first.
            let mut regions = vec!["wholeTbl"];
            if band_row && !(first_row && r == 0) && !(last_row && r + 1 == row_count) {
                let index = r - usize::from(first_row);
                regions.push(if index % 2 == 0 { "band1H" } else { "band2H" });
            }
            if band_col {
                let index = column.saturating_sub(usize::from(first_col));
                regions.push(if index % 2 == 0 { "band1V" } else { "band2V" });
            }
            if first_col && column == 0 {
                regions.push("firstCol");
            }
            if last_col && column + span == columns.len() {
                regions.push("lastCol");
            }
            if first_row && r == 0 {
                regions.push("firstRow");
            }
            if last_row && r + 1 == row_count {
                regions.push("lastRow");
            }
            let mut cell_inherited = inherited.clone();
            let mut fill = None;
            let mut borders: [Option<Outline>; 4] = Default::default();
            if let Some((style_xml, style_node)) = &style {
                for region in &regions {
                    let Some(part) = style_xml.child(*style_node, Ns::A, region) else {
                        continue;
                    };
                    if let Some(text_style) = style_xml.child(part, Ns::A, "tcTxStyle") {
                        let bold = style_xml
                            .attr(text_style, Ns::None, "b")
                            .is_some_and(|b| b == "on");
                        let color = ctx.child_color(style_xml, text_style, None);
                        for level in &mut cell_inherited.levels.levels {
                            if bold {
                                level.run.bold = Some(true);
                            }
                            if let Some(color) = color {
                                level.run.color = Some(color);
                            }
                        }
                    }
                    if let Some(cell_style) = style_xml.child(part, Ns::A, "tcStyle") {
                        if let Some(fill_node) = style_xml.child(cell_style, Ns::A, "fill")
                            && let Some(found) = drawing::fill_of(ctx, style_xml, fill_node, None)
                        {
                            fill = Some(found);
                        }
                        if let Some(edges) = style_xml.child(cell_style, Ns::A, "tcBdr") {
                            for (side, name) in
                                ["left", "top", "right", "bottom"].iter().enumerate()
                            {
                                let inside = match *name {
                                    "left" | "right" => "insideV",
                                    _ => "insideH",
                                };
                                let outer = match *name {
                                    "left" => column == 0,
                                    "right" => column + span == columns.len(),
                                    "top" => r == 0,
                                    _ => r + 1 == row_count,
                                };
                                let edge = style_xml
                                    .child(edges, Ns::A, if outer { name } else { inside })
                                    .or_else(|| {
                                        style_xml.child(edges, Ns::A, name).filter(|_| outer)
                                    });
                                if let Some(ln) = edge.and_then(|e| style_xml.child(e, Ns::A, "ln"))
                                {
                                    borders[side] = drawing::outline(ctx, style_xml, ln, None);
                                }
                            }
                        }
                    }
                }
            }
            if let Some(tc_pr) = tc_pr {
                if let Some(found) = drawing::fill_of(ctx, xml, tc_pr, None) {
                    fill = Some(found);
                }
                for (side, name) in ["lnL", "lnT", "lnR", "lnB"].iter().enumerate() {
                    if let Some(ln) = xml.child(tc_pr, Ns::A, name) {
                        borders[side] = drawing::outline(ctx, xml, ln, None);
                    }
                }
            }
            let anchor = tc_pr
                .and_then(|p| xml.attr(p, Ns::None, "anchor"))
                .map_or_else(|| "t".to_owned(), |a| a.into_owned());
            let mut items = Vec::new();
            let mut height = margins[1] + margins[3];
            if let Some(body) = xml.child(tc, Ns::A, "txBody") {
                let (blocks, _) = text::blocks(ctx, xml, body, &cell_inherited);
                if !blocks.is_empty() {
                    let mut block_style = pdf_compose::print::Style::new(
                        ctx.fonts.intern(vec!["helvetica neue".into()]),
                    );
                    block_style.display = pdf_compose::print::Display::Block;
                    let block = pdf_compose::print::Block::new(
                        Rc::new(block_style),
                        pdf_compose::print::Kind::Flow(blocks),
                    );
                    let text = pdf_compose::print::measure(
                        ctx.fonts,
                        ctx.images,
                        &block,
                        (cell_width - margins[0] - margins[2]).max(1.0),
                    );
                    height += text.height;
                    items = text.items;
                }
            }
            if rowspan == 1 {
                heights[r] = heights[r].max(height);
            }
            laid.push(Laid {
                row: r,
                column,
                span,
                rowspan,
                items,
                height,
                fill,
                borders,
                anchor,
                margins,
            });
            column += span;
        }
    }
    let row_tops: Vec<f32> = heights
        .iter()
        .scan(0.0, |top, height| {
            let current = *top;
            *top += height;
            Some(current)
        })
        .collect();
    let column_lefts: Vec<f32> = columns
        .iter()
        .scan(0.0, |left, width| {
            let current = *left;
            *left += width;
            Some(current)
        })
        .collect();
    let mut fills = Vec::new();
    let mut texts = Vec::new();
    let mut lines = Vec::new();
    for cell in laid {
        let x = column_lefts[cell.column.min(columns.len() - 1)];
        let end = (cell.column + cell.span).min(columns.len());
        let w: f32 = columns[cell.column.min(columns.len() - 1)..end]
            .iter()
            .sum();
        let y = row_tops[cell.row];
        let last = (cell.row + cell.rowspan).min(heights.len());
        let h: f32 = heights[cell.row..last].iter().sum();
        if let Some(paint) = cell.fill.as_ref().and_then(|fill| fill.paint(w, h, 0.0)) {
            fills.push(Item::Path {
                x,
                y,
                shape: Rc::new(Shape {
                    path: Path::rect(0.0, 0.0, w, h),
                    fill: Some(paint),
                    even_odd: false,
                    stroke: None,
                }),
            });
        }
        let free = (h - cell.height).max(0.0);
        let shift = match cell.anchor.as_str() {
            "ctr" => free / 2.0,
            "b" => free,
            _ => 0.0,
        };
        texts.push(Item::Group(Box::new(Group::at(
            x + cell.margins[0],
            y + cell.margins[1] + shift,
            cell.items,
        ))));
        let segments = [
            ((0.0, 0.0), (0.0, h)),
            ((0.0, 0.0), (w, 0.0)),
            ((w, 0.0), (w, h)),
            ((0.0, h), (w, h)),
        ];
        for (side, border) in cell.borders.iter().enumerate() {
            let Some(border) = border else { continue };
            let (from, to) = segments[side];
            let mut path = Path::new();
            path.move_to(from.0, from.1);
            path.line_to(to.0, to.1);
            lines.push(Item::Path {
                x,
                y,
                shape: Rc::new(Shape {
                    path,
                    fill: None,
                    even_odd: false,
                    stroke: Some(Stroke {
                        ..border.stroke.clone()
                    }),
                }),
            });
        }
    }
    let mut items = fills;
    items.extend(texts);
    items.extend(lines);
    items
}

/// The table style a DrawingML table names, from the presentation's `tableStyles.xml`.
fn table_style(ctx: &mut Ctx<'_>, xml: &Xml, tbl: NodeId) -> Option<(Xml, NodeId)> {
    let id = xml
        .child(tbl, Ns::A, "tblPr")
        .and_then(|pr| xml.child(pr, Ns::A, "tableStyleId"))
        .map(|node| xml.text(node).trim().to_owned())?;
    let name = ctx
        .package
        .names()
        .find(|name| name.ends_with("tableStyles.xml"))?
        .to_owned();
    let styles = ctx.package.xml(&name).ok()?;
    let node = styles
        .children(styles.root())
        .find(|&style| styles.attr(style, Ns::None, "styleId").as_deref() == Some(id.as_str()))?;
    Some((styles, node))
}
