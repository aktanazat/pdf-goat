//! Drawings in Word documents: inline and anchored DrawingML pictures, shapes with text
//! boxes, groups, charts, and diagrams, and the older VML shapes.

use std::collections::HashMap;
use std::rc::Rc;

use pdf_compose::print::{
    Anchor, Anchored, Block, Color, Display, Fixed, Group, Inline, Item, Kind, Len, Matrix, Path,
    Style, measure,
};

use crate::drawing::{self, Ctx, Fill, Outline, Xfrm, emu};
use crate::theme;
use crate::xml::{NodeId, Ns};

use super::build::{Builder, Container, Para};

/// Where a drawing goes on one axis, before the page is known.
#[derive(Clone, Copy, Debug)]
struct Position {
    anchor: Anchor,
    /// The offset from the column's left edge, for deciding which side a float takes.
    column: f32,
}

impl Builder<'_, '_> {
    /// A drawing context over this part, for fills, outlines, and pictures.
    fn with_ctx<T>(&mut self, f: impl FnOnce(&mut Ctx<'_>) -> T) -> T {
        let doc = self.doc;
        let mut cache = doc.images.borrow_mut();
        let mut warnings = doc.warnings.borrow_mut();
        let mut ctx = Ctx {
            theme: &doc.theme,
            color_map: &doc.color_map,
            package: doc.package,
            part: self.part,
            rels: self.rels,
            fonts: &mut *self.fonts,
            images: &mut *self.images,
            cache: &mut cache,
            warnings: &mut warnings,
        };
        f(&mut ctx)
    }

    pub(super) fn drawing(&mut self, node: NodeId, state: &mut Para, style: &Rc<Style>) {
        let xml = self.xml;
        for child in xml.children(node) {
            match xml.local(child) {
                "inline" => {
                    let (w, h) = extent(self, child);
                    let Some(data) = graphic_data(self, child) else {
                        continue;
                    };
                    let items = self.graphic(data, w, h);
                    state.inlines.push(Inline::Fixed(
                        Rc::new(Fixed {
                            width: w,
                            height: h,
                            baseline: h,
                            items,
                        }),
                        Rc::clone(style),
                    ));
                }
                "anchor" => self.anchor(child, state, style),
                _ => {}
            }
        }
    }

    fn position(&self, node: Option<NodeId>, horizontal: bool, size: f32) -> Position {
        let xml = self.xml;
        let page = self.page;
        let text_width = page.width - page.margin[1] - page.margin[3];
        let text_height = page.height - page.margin[0] - page.margin[2];
        let Some(node) = node else {
            return Position {
                anchor: Anchor::Flow(0.0),
                column: 0.0,
            };
        };
        let relative = xml
            .attr(node, Ns::None, "relativeFrom")
            .unwrap_or_default()
            .into_owned();
        let offset = xml
            .child(node, Ns::Wp, "posOffset")
            .map(|off| emu(&xml.text(off)));
        let align = xml
            .child(node, Ns::Wp, "align")
            .map(|align| xml.text(align).into_owned());
        // The frame the position is measured in: its start and extent.
        let (start, extent, page_frame) = if horizontal {
            match relative.as_str() {
                "page" => (0.0, page.width, true),
                "leftMargin" | "insideMargin" => (0.0, page.margin[3], true),
                "rightMargin" | "outsideMargin" => {
                    (page.width - page.margin[1], page.margin[1], true)
                }
                "margin" => (page.margin[3], text_width, true),
                "character" => (0.0, 0.0, false),
                _ => (0.0, text_width, false),
            }
        } else {
            match relative.as_str() {
                "page" => (0.0, page.height, true),
                "topMargin" | "insideMargin" => (0.0, page.margin[0], true),
                "bottomMargin" | "outsideMargin" => {
                    (page.height - page.margin[2], page.margin[2], true)
                }
                "margin" => (page.margin[0], text_height, true),
                _ => (0.0, 0.0, false),
            }
        };
        let within = match (offset, align.as_deref()) {
            (Some(offset), _) => offset,
            (None, Some("center")) => (extent - size) / 2.0,
            (None, Some("right" | "bottom" | "outside")) => extent - size,
            _ => 0.0,
        };
        let value = start + within;
        let anchor = if page_frame {
            Anchor::Page(value)
        } else if matches!(relative.as_str(), "character" | "line") {
            Anchor::Line(value)
        } else {
            Anchor::Flow(value)
        };
        let column = if horizontal {
            if page_frame {
                value - page.margin[3]
            } else {
                value
            }
        } else {
            0.0
        };
        Position { anchor, column }
    }

    fn anchor(&mut self, node: NodeId, state: &mut Para, style: &Rc<Style>) {
        let xml = self.xml;
        let (w, h) = extent(self, node);
        let Some(data) = graphic_data(self, node) else {
            return;
        };
        let items = self.graphic(data, w, h);
        let behind = xml
            .attr(node, Ns::None, "behindDoc")
            .is_some_and(|v| v == "1" || v == "true");
        let wrap = xml
            .children(node)
            .map(|child| xml.local(child))
            .find(|name| name.starts_with("wrap"))
            .unwrap_or("wrapNone")
            .to_owned();
        let x = self.position(xml.child(node, Ns::Wp, "positionH"), true, w);
        let y = self.position(xml.child(node, Ns::Wp, "positionV"), false, h);
        let dist = |name: &str| xml.attr(node, Ns::None, name).map_or(0.0, |v| emu(&v));
        let column_width = self.page.width - self.page.margin[1] - self.page.margin[3];
        self.place(
            Placement {
                items,
                w,
                h,
                x,
                y,
                behind,
                wrap: &wrap,
                gaps: [dist("distT"), dist("distR"), dist("distB"), dist("distL")],
                column_width,
            },
            state,
            style,
        );
    }

    /// Puts a drawing in the flow as its wrapping says: on its own lines, floating beside
    /// the text, or at its position without moving the text.
    fn place(&mut self, placement: Placement<'_>, state: &mut Para, style: &Rc<Style>) {
        let Placement {
            items,
            w,
            h,
            x,
            y,
            behind,
            wrap,
            gaps,
            column_width,
        } = placement;
        let fixed = || {
            Rc::new(Fixed {
                width: w,
                height: h,
                baseline: h,
                items: items.clone(),
            })
        };
        let vertical = match y.anchor {
            Anchor::Flow(offset) | Anchor::Line(offset) => offset,
            Anchor::Page(_) => 0.0,
        };
        match wrap {
            "wrapTopAndBottom" if !matches!(y.anchor, Anchor::Page(_)) => {
                let mut block_style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
                block_style.display = Display::Block;
                block_style.margin = [
                    Len::Px(vertical.max(0.0) + gaps[0]),
                    Len::Px(0.0),
                    Len::Px(gaps[2]),
                    Len::Px(x.column.max(0.0)),
                ];
                state
                    .before
                    .push(Block::new(Rc::new(block_style), Kind::Fixed(fixed())));
            }
            "wrapSquare" | "wrapTight" | "wrapThrough" | "wrapTopAndBottom"
                if !matches!(y.anchor, Anchor::Page(_)) =>
            {
                let right = x.column + w / 2.0 > column_width / 2.0;
                let mut float = Style::new(self.fonts.intern(vec!["times new roman".into()]));
                float.display = Display::Block;
                float.float = Some(right);
                float.margin = if right {
                    [
                        Len::Px(vertical.max(0.0)),
                        Len::Px((column_width - x.column - w).max(0.0)),
                        Len::Px(gaps[2]),
                        Len::Px(gaps[3]),
                    ]
                } else {
                    [
                        Len::Px(vertical.max(0.0)),
                        Len::Px(gaps[1]),
                        Len::Px(gaps[2]),
                        Len::Px(x.column.max(0.0)),
                    ]
                };
                state
                    .before
                    .push(Block::new(Rc::new(float), Kind::Fixed(fixed())));
            }
            _ => {
                state.inlines.push(Inline::Anchored(
                    Rc::new(Anchored {
                        x: x.anchor,
                        y: y.anchor,
                        behind,
                        items,
                    }),
                    Rc::clone(style),
                ));
            }
        }
    }

    /// The items a `graphicData` draws in a `w` by `h` box.
    pub(super) fn graphic(&mut self, data: NodeId, w: f32, h: f32) -> Vec<Item> {
        let xml = self.xml;
        let uri = xml.attr(data, Ns::None, "uri").unwrap_or_default();
        let mut items = Vec::new();
        for child in xml.children(data) {
            match (xml.ns(child), xml.local(child)) {
                (Ns::Pic, "pic") | (Ns::Wps, "wsp") | (Ns::Wpg, "wgp") | (Ns::Wpc, "wpc") => {
                    items.extend(self.shape(child, Some((w, h)), (1.0, 1.0)));
                }
                (Ns::C, "chart") => {
                    let Some(id) = xml.attr(child, Ns::R, "id") else {
                        continue;
                    };
                    let Some(target) = self.rels.get(&id).map(|rel| rel.target.clone()) else {
                        continue;
                    };
                    items.extend(self.with_ctx(|ctx| crate::chart::render(ctx, &target, w, h)));
                }
                (Ns::Dgm, "relIds") => {
                    items.extend(self.with_ctx(|ctx| crate::text::diagram(ctx, xml, child)));
                }
                _ => {}
            }
        }
        if items.is_empty() && !uri.ends_with("/picture") && !uri.contains("wordprocessing") {
            if uri.contains("chartex") {
                self.doc
                    .warn("charts of the newer kinds (chartex) are not drawn");
            } else if !uri.contains("chart") && !uri.contains("diagram") {
                self.doc.warn("an embedded object is not drawn");
            }
        }
        items
    }

    /// One shape, picture, or group, placed in its parent's coordinates, or filling
    /// `frame` when it is the drawing's top element. `scale` is the page size of one unit
    /// of the parent's coordinates, which groups set with their child extents.
    fn shape(&mut self, node: NodeId, frame: Option<(f32, f32)>, scale: (f32, f32)) -> Vec<Item> {
        if pdf_host::stack::check().is_err() {
            return Vec::new();
        }
        let xml = self.xml;
        let local = xml.local(node);
        let sp_pr = xml
            .children(node)
            .find(|&child| matches!(xml.local(child), "spPr" | "grpSpPr"));
        let mut place = sp_pr
            .and_then(|pr| xml.child(pr, Ns::A, "xfrm"))
            .map(|x| drawing::xfrm(xml, x))
            .unwrap_or_default();
        if let Some((w, h)) = frame {
            // The drawing's extent decides the top element's box.
            place.x = 0.0;
            place.y = 0.0;
            place.w = w;
            place.h = h;
        }
        let (w, h) = (place.w, place.h);
        let mut items = Vec::new();
        match local {
            "wgp" | "grpSp" | "wpc" => {
                let (child_x, child_y, child_w, child_h) =
                    place.child.map_or((0.0, 0.0, w, h), |[x, y, cw, ch]| {
                        (x, y, cw.max(1e-3), ch.max(1e-3))
                    });
                let transform = Matrix::translate(-child_x, -child_y)
                    .then(&Matrix::scale(w / child_w, h / child_h));
                let inner = (scale.0 * w / child_w, scale.1 * h / child_h);
                let mut children = Vec::new();
                for child in xml.children(node) {
                    if matches!(
                        xml.local(child),
                        "wsp" | "pic" | "grpSp" | "wgp" | "graphicFrame"
                    ) {
                        children.extend(self.shape(child, None, inner));
                    }
                }
                let mut group = Group::at(0.0, 0.0, children);
                group.transform = transform;
                items.push(Item::Group(Box::new(group)));
            }
            "pic" => {
                let blip_fill = xml.child(node, Ns::Pic, "blipFill");
                let image = blip_fill
                    .and_then(|fill| xml.child(fill, Ns::A, "blip"))
                    .and_then(|blip| xml.attr(blip, Ns::R, "embed"));
                let crop = blip_fill.map_or([0.0; 4], |fill| drawing::crop(xml, fill));
                if let Some(image) = image.and_then(|id| self.with_ctx(|ctx| ctx.image(&id))) {
                    items.extend(drawing::picture_items(image, w, h, crop));
                }
                if let Some(pr) = sp_pr
                    && let Some(ln) = xml.child(pr, Ns::A, "ln")
                    && let Some(outline) = self.with_ctx(|ctx| drawing::outline(ctx, xml, ln, None))
                {
                    let geometry = self.with_ctx(|ctx| drawing::geometry(ctx, xml, pr, w, h));
                    items.extend(drawing::shape_items(
                        &geometry,
                        &Fill::None,
                        Some(&outline),
                        w,
                        h,
                        0.0,
                    ));
                }
            }
            "wsp" => items.extend(self.word_shape(node, sp_pr, w, h, scale)),
            "graphicFrame" => {
                if let Some(data) = xml
                    .child(node, Ns::A, "graphic")
                    .and_then(|graphic| xml.child(graphic, Ns::A, "graphicData"))
                {
                    items.extend(self.graphic(data, w, h));
                }
            }
            _ => {}
        }
        vec![drawing::place(items, &place)]
    }

    /// A Word shape: its geometry filled and outlined, and its text box laid out inside.
    /// In a group whose child units are not page units (`scale`), the shape is drawn at
    /// its page size and then undoes the group's scaling, so its outline and text keep
    /// their sizes and its geometry its proportions.
    fn word_shape(
        &mut self,
        node: NodeId,
        sp_pr: Option<NodeId>,
        w: f32,
        h: f32,
        scale: (f32, f32),
    ) -> Vec<Item> {
        let (sx, sy) = (scale.0.max(1e-6), scale.1.max(1e-6));
        let items = self.word_shape_at(node, sp_pr, w * sx, h * sy);
        if (sx, sy) == (1.0, 1.0) {
            return items;
        }
        let mut group = Group::at(0.0, 0.0, items);
        group.transform = Matrix::scale(1.0 / sx, 1.0 / sy);
        vec![Item::Group(Box::new(group))]
    }

    fn word_shape_at(&mut self, node: NodeId, sp_pr: Option<NodeId>, w: f32, h: f32) -> Vec<Item> {
        let xml = self.xml;
        let style = xml.child(node, Ns::Wps, "style");
        let reference = |name: &str| style.and_then(|s| xml.child(s, Ns::A, name));
        let (fill, outline, geometry) = self.with_ctx(|ctx| {
            let fill_color = reference("fillRef").and_then(|r| drawing::style_color(ctx, xml, r));
            let line_color = reference("lnRef").and_then(|r| drawing::style_color(ctx, xml, r));
            let index = |r: Option<NodeId>| {
                r.and_then(|r| xml.attr(r, Ns::None, "idx"))
                    .and_then(|i| i.parse::<usize>().ok())
                    .unwrap_or(0)
            };
            let own_fill = sp_pr.and_then(|pr| drawing::fill_of(ctx, xml, pr, fill_color));
            let fill = own_fill
                .or_else(|| {
                    let idx = index(reference("fillRef"));
                    (idx > 0)
                        .then(|| drawing::theme_fill(ctx, idx, fill_color))
                        .flatten()
                })
                .unwrap_or(Fill::None);
            let outline = match sp_pr.and_then(|pr| xml.child(pr, Ns::A, "ln")) {
                Some(ln) => drawing::outline(ctx, xml, ln, line_color),
                None => {
                    let idx = index(reference("lnRef"));
                    (idx > 0)
                        .then(|| drawing::theme_line(ctx, idx, line_color))
                        .flatten()
                }
            };
            let geometry = match sp_pr {
                Some(pr) => drawing::geometry(ctx, xml, pr, w, h),
                None => crate::geometry::preset("rect", w, h, &[]).unwrap_or(
                    crate::geometry::Geometry {
                        paths: Vec::new(),
                        text: [0.0, 0.0, w, h],
                    },
                ),
            };
            (fill, outline, geometry)
        });
        let rotation = sp_pr
            .and_then(|pr| xml.child(pr, Ns::A, "xfrm"))
            .map_or(0.0, |x| drawing::xfrm(xml, x).rotation);
        let mut items = drawing::shape_items(&geometry, &fill, outline.as_ref(), w, h, rotation);
        let body = xml.child(node, Ns::Wps, "bodyPr");
        let content = xml
            .child(node, Ns::Wps, "txbx")
            .and_then(|txbx| xml.child(txbx, Ns::W, "txbxContent"));
        if let Some(content) = content {
            let font_color = reference("fontRef")
                .and_then(|r| self.with_ctx(|ctx| drawing::style_color(ctx, xml, r)));
            items.extend(self.text_box(content, body, &geometry.text, font_color));
        }
        items
    }

    /// A text box's paragraphs laid out in `rect` with the body's insets and anchoring.
    fn text_box(
        &mut self,
        content: NodeId,
        body: Option<NodeId>,
        rect: &[f32; 4],
        _font_color: Option<Color>,
    ) -> Vec<Item> {
        let xml = self.xml;
        let inset = |name: &str, default: f32| {
            body.and_then(|b| xml.attr(b, Ns::None, name))
                .map_or(default, |v| emu(&v))
        };
        let (left, top, right, bottom) = (
            inset("lIns", 9.6),
            inset("tIns", 4.8),
            inset("rIns", 9.6),
            inset("bIns", 4.8),
        );
        let width = (rect[2] - left - right).max(1.0);
        let mut container = Container::default();
        let saved = self.cell.take();
        for child in xml.children(content) {
            self.block(child, &mut container);
        }
        self.cell = saved;
        let mut style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        style.display = Display::Block;
        let block = Block::new(Rc::new(style), Kind::Flow(container.finish()));
        let laid = measure(self.fonts, self.images, &block, width);
        let free = (rect[3] - top - bottom - laid.height).max(0.0);
        let shift = match body
            .and_then(|b| xml.attr(b, Ns::None, "anchor"))
            .as_deref()
        {
            Some("ctr") => free / 2.0,
            Some("b") => free,
            _ => 0.0,
        };
        let mut group = Group::at(rect[0] + left, rect[1] + top + shift, laid.items);
        if body
            .and_then(|b| xml.attr(b, Ns::None, "vert"))
            .is_some_and(|v| v == "vert" || v == "eaVert")
        {
            group.transform =
                Matrix::rotate(90.0).then(&Matrix::translate(rect[2] - left - right, 0.0));
        }
        vec![Item::Group(Box::new(group))]
    }

    /// A VML drawing (`w:pict` or `w:object`).
    pub(super) fn vml(&mut self, node: NodeId, state: &mut Para, style: &Rc<Style>) {
        let xml = self.xml;
        for child in xml.children(node) {
            if xml.ns(child) != Ns::V {
                if xml.local(child) == "control" {
                    self.doc.warn("ActiveX controls are not drawn");
                }
                continue;
            }
            if matches!(xml.local(child), "shapetype" | "formulas" | "handles") {
                continue;
            }
            let css = vml_style(&xml.attr(child, Ns::None, "style").unwrap_or_default());
            let length = |name: &str| css.get(name).map_or(0.0, |v| vml_length(v));
            let (w, h) = (length("width"), length("height"));
            if w <= 0.0 && h <= 0.0 {
                continue;
            }
            let items = self.vml_shape(child, w, h);
            if items.is_empty() {
                continue;
            }
            let absolute = css.get("position").is_some_and(|p| p == "absolute");
            if !absolute {
                state.inlines.push(Inline::Fixed(
                    Rc::new(Fixed {
                        width: w,
                        height: h,
                        baseline: h,
                        items,
                    }),
                    Rc::clone(style),
                ));
                continue;
            }
            let page = self.page;
            let horizontal = css
                .get("mso-position-horizontal-relative")
                .map_or("text", String::as_str);
            let vertical = css
                .get("mso-position-vertical-relative")
                .map_or("text", String::as_str);
            let left = length("margin-left") + length("left");
            let top = length("margin-top") + length("top");
            let text_width = page.width - page.margin[1] - page.margin[3];
            let x_offset = match css.get("mso-position-horizontal").map(String::as_str) {
                Some("center") => match horizontal {
                    "page" => (page.width - w) / 2.0,
                    _ => (text_width - w) / 2.0,
                },
                Some("right") => match horizontal {
                    "page" => page.width - w,
                    _ => text_width - w,
                },
                _ => left,
            };
            let x = match horizontal {
                "page" => Anchor::Page(x_offset),
                "margin" => Anchor::Page(page.margin[3] + x_offset),
                "char" => Anchor::Line(x_offset),
                _ => Anchor::Flow(x_offset),
            };
            let y = match vertical {
                "page" => Anchor::Page(top),
                "margin" => Anchor::Page(page.margin[0] + top),
                "line" => Anchor::Line(top),
                _ => Anchor::Flow(top),
            };
            let behind = css
                .get("z-index")
                .and_then(|z| z.parse::<i64>().ok())
                .is_some_and(|z| z < 0);
            let wrap = xml
                .children(child)
                .find(|&c| xml.local(c) == "wrap")
                .and_then(|w| xml.attr(w, Ns::None, "type"))
                .map_or("wrapNone", |t| match t.as_ref() {
                    "square" | "tight" | "through" => "wrapSquare",
                    "topAndBottom" => "wrapTopAndBottom",
                    _ => "wrapNone",
                });
            let column = match x {
                Anchor::Page(value) => value - page.margin[3],
                Anchor::Flow(value) | Anchor::Line(value) => value,
            };
            self.place(
                Placement {
                    items,
                    w,
                    h,
                    x: Position { anchor: x, column },
                    y: Position {
                        anchor: y,
                        column: 0.0,
                    },
                    behind,
                    wrap,
                    gaps: [0.0; 4],
                    column_width: text_width,
                },
                state,
                style,
            );
        }
    }

    /// The items of one VML shape in a `w` by `h` box.
    fn vml_shape(&mut self, node: NodeId, w: f32, h: f32) -> Vec<Item> {
        let xml = self.xml;
        let attr = |name: &str| xml.attr(node, Ns::None, name);
        let mut items = Vec::new();
        let filled = !attr("filled").is_some_and(|v| v == "f" || v == "false");
        let stroked = !attr("stroked").is_some_and(|v| v == "f" || v == "false");
        let local = xml.local(node);
        let path = match local {
            "oval" => Path::ellipse(0.0, 0.0, w, h),
            "line" => {
                let mut path = Path::new();
                path.move_to(0.0, 0.0);
                path.line_to(w, h);
                path
            }
            _ => Path::rect(0.0, 0.0, w, h),
        };
        let image = xml
            .children(node)
            .find(|&child| xml.local(child) == "imagedata")
            .and_then(|data| {
                xml.attr(data, Ns::R, "id")
                    .or_else(|| xml.attr(data, Ns::O, "relid"))
            });
        if let Some(id) = &image {
            if let Some(image) = self.with_ctx(|ctx| ctx.image(id)) {
                items.extend(drawing::picture_items(image, w, h, [0.0; 4]));
            }
        } else if filled && local != "line" {
            // A text box or shape with no colour given is white.
            let fill_color = attr("fillcolor")
                .and_then(|c| vml_color(&c))
                .or(Some(Color::WHITE));
            let opacity = xml
                .children(node)
                .find(|&child| xml.local(child) == "fill")
                .and_then(|fill| xml.attr(fill, Ns::None, "opacity"))
                .and_then(|o| vml_fraction(&o));
            if let Some(mut color) = fill_color {
                if let Some(opacity) = opacity {
                    color.a = opacity;
                }
                let has_fill_node = attr("fillcolor").is_some()
                    || xml.children(node).any(|child| xml.local(child) == "fill");
                if has_fill_node {
                    items.push(Item::Path {
                        x: 0.0,
                        y: 0.0,
                        shape: Rc::new(pdf_compose::print::Shape {
                            path: path.clone(),
                            fill: Some(pdf_compose::print::Paint::Solid(color)),
                            even_odd: false,
                            stroke: None,
                        }),
                    });
                }
            }
        }
        if let Some(text) = xml
            .children(node)
            .find(|&child| xml.local(child) == "textpath")
        {
            items.extend(self.vml_textpath(node, text, w, h));
        }
        if let Some(textbox) = xml
            .children(node)
            .find(|&child| xml.local(child) == "textbox")
            && let Some(content) = xml.child(textbox, Ns::W, "txbxContent")
        {
            items.extend(self.text_box(content, None, &[0.0, 0.0, w, h], None));
        }
        if stroked && image.is_none() {
            let color = attr("strokecolor")
                .and_then(|c| vml_color(&c))
                .unwrap_or(Color::BLACK);
            let width = attr("strokeweight").map_or(1.0, |v| vml_length(&v));
            let outline = Outline {
                stroke: pdf_compose::print::Stroke {
                    color,
                    width,
                    dash: Vec::new(),
                    cap: pdf_compose::print::Cap::Butt,
                    join: pdf_compose::print::Join::Miter,
                },
                head: None,
                tail: None,
            };
            let explicit = attr("strokecolor").is_some()
                || attr("stroked").is_some()
                || matches!(local, "line" | "rect" | "oval" | "roundrect");
            if explicit {
                items.push(Item::Path {
                    x: 0.0,
                    y: 0.0,
                    shape: Rc::new(pdf_compose::print::Shape {
                        path,
                        fill: None,
                        even_odd: false,
                        stroke: Some(outline.stroke),
                    }),
                });
            }
        }
        let rotation = vml_style(&attr("style").unwrap_or_default())
            .get("rotation")
            .and_then(|r| r.trim_end_matches("fd").parse::<f32>().ok())
            .unwrap_or(0.0);
        if rotation != 0.0 {
            return vec![drawing::place(
                items,
                &Xfrm {
                    w,
                    h,
                    rotation,
                    ..Xfrm::default()
                },
            )];
        }
        items
    }

    /// WordArt text along a VML text path: the string drawn to fill the box, as
    /// watermarks use it.
    fn vml_textpath(&mut self, shape: NodeId, path: NodeId, w: f32, h: f32) -> Vec<Item> {
        let xml = self.xml;
        let text = xml
            .attr(path, Ns::None, "string")
            .unwrap_or_default()
            .into_owned();
        if text.is_empty() {
            return Vec::new();
        }
        let css = vml_style(&xml.attr(path, Ns::None, "style").unwrap_or_default());
        let family = css
            .get("font-family")
            .map_or("Calibri".to_owned(), |f| f.trim_matches('"').to_owned());
        let color = xml
            .attr(shape, Ns::None, "fillcolor")
            .and_then(|c| vml_color(&c))
            .unwrap_or(Color {
                r: 0.75,
                g: 0.75,
                b: 0.75,
                a: 1.0,
            });
        let opacity = xml
            .children(shape)
            .find(|&child| xml.local(child) == "fill")
            .and_then(|fill| xml.attr(fill, Ns::None, "opacity"))
            .and_then(|o| vml_fraction(&o))
            .unwrap_or(1.0);
        let mut style = Style::new(self.fonts.intern(crate::fonts::chain(&[family], &[])));
        style.display = Display::Block;
        style.white_space = pdf_compose::print::WhiteSpace::Pre;
        style.font_size = 100.0;
        style.color = Color {
            a: color.a * opacity,
            ..color
        };
        let style = Rc::new(style);
        let block = Block::new(
            Rc::clone(&style),
            Kind::Inline(vec![Inline::Text(text, Rc::clone(&style))]),
        );
        // Laid out at 100 px, then scaled to fill the box.
        let laid = measure(self.fonts, self.images, &block, 1.0e5);
        let natural: f32 = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        if natural <= 0.0 || laid.height <= 0.0 {
            return Vec::new();
        }
        let mut group = Group::at(0.0, 0.0, laid.items);
        group.transform = Matrix::scale(w / natural, h / laid.height);
        vec![Item::Group(Box::new(group))]
    }
}

struct Placement<'w> {
    items: Vec<Item>,
    w: f32,
    h: f32,
    x: Position,
    y: Position,
    behind: bool,
    wrap: &'w str,
    /// Space around a wrapped drawing: top, right, bottom, left.
    gaps: [f32; 4],
    column_width: f32,
}

fn extent(builder: &Builder<'_, '_>, node: NodeId) -> (f32, f32) {
    let xml = builder.xml;
    xml.child(node, Ns::Wp, "extent").map_or((0.0, 0.0), |ext| {
        (
            xml.attr(ext, Ns::None, "cx").map_or(0.0, |v| emu(&v)),
            xml.attr(ext, Ns::None, "cy").map_or(0.0, |v| emu(&v)),
        )
    })
}

fn graphic_data(builder: &Builder<'_, '_>, node: NodeId) -> Option<NodeId> {
    let xml = builder.xml;
    xml.child(node, Ns::A, "graphic")
        .and_then(|graphic| xml.child(graphic, Ns::A, "graphicData"))
}

/// A VML `style` attribute as property name to value.
fn vml_style(text: &str) -> HashMap<String, String> {
    text.split(';')
        .filter_map(|part| {
            let (name, value) = part.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect()
}

/// A VML length in px: pt, in, cm, mm, px, or bare numbers taken as px.
fn vml_length(text: &str) -> f32 {
    let text = text.trim();
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f32 = number.trim().parse().unwrap_or(0.0);
    match unit {
        "pt" => value * 4.0 / 3.0,
        "in" => value * 96.0,
        "cm" => value * 96.0 / 2.54,
        "mm" => value * 96.0 / 25.4,
        "emu" => value / 9525.0,
        _ => value,
    }
}

/// A VML colour: `#RRGGBB`, `#RGB`, or a name, with an optional `[index]` after it.
fn vml_color(text: &str) -> Option<Color> {
    let text = text.split_whitespace().next()?;
    if let Some(hex) = text.strip_prefix('#') {
        if hex.len() == 3 {
            let expanded: String = hex.chars().flat_map(|c| [c, c]).collect();
            return theme::hex_color(&expanded);
        }
        return theme::hex_color(hex);
    }
    theme::preset_color(text)
}

/// A VML fraction: `0.5`, `50%`, or `32768f` (sixty-five-thousand-five-hundred-thirty-sixths).
fn vml_fraction(text: &str) -> Option<f32> {
    let text = text.trim();
    if let Some(fixed) = text.strip_suffix('f') {
        return fixed.parse::<f32>().ok().map(|v| v / 65536.0);
    }
    if let Some(percent) = text.strip_suffix('%') {
        return percent.parse::<f32>().ok().map(|v| v / 100.0);
    }
    text.parse().ok()
}
