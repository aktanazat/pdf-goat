//! DrawingML shapes shared by every format: fills, outlines, geometry, pictures, and
//! groups, drawn as compose items.

use std::collections::HashMap;
use std::rc::Rc;

use pdf_compose::print::{
    Cap, Color, Fonts, Gradient, GradientKind, Group, ImageId, Images, Item, Join, Matrix, Paint,
    Path, Shape, Stroke,
};

use crate::geometry::{self, FillMode, Geometry};
use crate::package::{Package, Rels};
use crate::report::Warnings;
use crate::theme::{self, Theme};
use crate::xml::{NodeId, Ns, Xml};

/// EMU per px.
pub const EMU_PER_PX: f32 = 9525.0;

pub fn emu(value: &str) -> f32 {
    value
        .trim()
        .parse::<f64>()
        .map_or(0.0, |v| (v / 9525.0) as f32)
}

/// What a drawing needs from its document: the theme, the colour map, the part it comes
/// from (for pictures), and the shared fonts, images, and warnings.
pub struct Ctx<'a> {
    pub theme: &'a Theme,
    pub color_map: &'a HashMap<String, String>,
    pub package: &'a Package,
    pub part: &'a str,
    pub rels: &'a Rels,
    pub fonts: &'a mut Fonts,
    pub images: &'a mut Images,
    pub cache: &'a mut HashMap<String, Option<ImageId>>,
    pub warnings: &'a mut Warnings,
}

impl Ctx<'_> {
    /// This context reading pictures through `rels`, for formatting another part gives.
    pub fn with_rels<T>(&mut self, rels: &Rels, f: impl FnOnce(&mut Ctx<'_>) -> T) -> T {
        let mut inner = Ctx {
            theme: self.theme,
            color_map: self.color_map,
            package: self.package,
            part: self.part,
            rels,
            fonts: &mut *self.fonts,
            images: &mut *self.images,
            cache: &mut *self.cache,
            warnings: &mut *self.warnings,
        };
        f(&mut inner)
    }

    pub fn color(&self, xml: &Xml, node: NodeId, placeholder: Option<Color>) -> Option<Color> {
        theme::color(xml, node, self.theme, self.color_map, placeholder)
    }

    /// The colour of the first colour element under `node`.
    pub fn child_color(
        &self,
        xml: &Xml,
        node: NodeId,
        placeholder: Option<Color>,
    ) -> Option<Color> {
        xml.children(node)
            .find_map(|child| self.color(xml, child, placeholder))
    }

    /// The image a relationship names, decoded once per part.
    pub fn image(&mut self, id: &str) -> Option<ImageId> {
        let rel = self.rels.get(id)?;
        if rel.external {
            self.warnings
                .note("linked pictures outside the document are not drawn");
            return None;
        }
        let target = rel.target.clone();
        if let Some(found) = self.cache.get(&target) {
            return *found;
        }
        let image = self.package.read(&target).ok().and_then(|bytes| {
            let lower = target.to_lowercase();
            if lower.ends_with(".emf") || lower.ends_with(".wmf") || lower.ends_with(".emz") {
                self.warnings.note("EMF and WMF pictures are not drawn");
                return None;
            }
            let decoded = self.images.add(&bytes, self.fonts);
            if decoded.is_none() {
                self.warnings.note(&format!(
                    "a picture in an unsupported format ({target}) is not drawn"
                ));
            }
            decoded
        });
        self.cache.insert(target, image);
        image
    }
}

/// A shape's fill before it knows its size.
#[derive(Clone, Debug)]
pub enum Fill {
    None,
    Solid(Color),
    /// Stops and the gradient's shape: a linear angle in degrees, or a path gradient;
    /// whether the angle stretches with the box's aspect, and whether it turns with the
    /// shape.
    Gradient {
        stops: Vec<(f32, Color)>,
        angle: Option<f32>,
        scaled: bool,
        rotate: bool,
    },
    Picture(ImageId),
}

impl Fill {
    /// The paint for a `w` by `h` box of a shape turned `rotation` degrees.
    pub fn paint(&self, w: f32, h: f32, rotation: f32) -> Option<Paint> {
        match self {
            Fill::None | Fill::Picture(_) => None,
            Fill::Solid(color) => Some(Paint::Solid(*color)),
            Fill::Gradient {
                stops,
                angle,
                scaled,
                rotate,
            } => {
                if stops.is_empty() {
                    return None;
                }
                let kind = match angle {
                    Some(angle) => {
                        // A scaled angle is set in a square and stretched with the box;
                        // a gradient that does not turn with its shape is turned back.
                        let mut angle = *angle;
                        if *scaled {
                            let (sin, cos) = angle.to_radians().sin_cos();
                            angle = (sin * h).atan2(cos * w).to_degrees();
                        }
                        if !*rotate {
                            angle -= rotation;
                        }
                        // The gradient runs along `angle`, clockwise from left to right,
                        // across the whole box.
                        let (sin, cos) = angle.to_radians().sin_cos();
                        let (cx, cy) = (w / 2.0, h / 2.0);
                        let half = (w * cos.abs() + h * sin.abs()) / 2.0;
                        GradientKind::Linear {
                            from: (cx - cos * half, cy - sin * half),
                            to: (cx + cos * half, cy + sin * half),
                        }
                    }
                    None => GradientKind::Radial {
                        center: (w / 2.0, h / 2.0),
                        radius: (w * w + h * h).sqrt() / 2.0,
                    },
                };
                // Radial gradients in DrawingML run from the centre (position 0 at the
                // focus) outward; stops are given from the outside in for paths.
                let stops = if angle.is_none() {
                    stops
                        .iter()
                        .map(|&(at, color)| (1.0 - at, color))
                        .rev()
                        .collect()
                } else {
                    stops.clone()
                };
                Some(Paint::Gradient(Rc::new(Gradient { kind, stops })))
            }
        }
    }

    /// A colour that stands for the fill where only one colour can be used.
    pub fn color(&self) -> Option<Color> {
        match self {
            Fill::Solid(color) => Some(*color),
            Fill::Gradient { stops, .. } => stops.first().map(|stop| stop.1),
            _ => None,
        }
    }
}

/// The fill a fill element (`solidFill`, `gradFill`, `noFill`, `pattFill`, `blipFill`,
/// `grpFill`) describes; `None` when `node` is not one.
pub fn fill(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    node: NodeId,
    placeholder: Option<Color>,
) -> Option<Fill> {
    match xml.local(node) {
        "noFill" => Some(Fill::None),
        "solidFill" => Some(
            ctx.child_color(xml, node, placeholder)
                .map_or(Fill::None, Fill::Solid),
        ),
        "gradFill" => {
            let mut stops = Vec::new();
            if let Some(list) = xml.child(node, Ns::A, "gsLst") {
                for stop in xml.children(list) {
                    let at = xml
                        .attr(stop, Ns::None, "pos")
                        .and_then(|pos| theme::percent(&pos))
                        .unwrap_or(0.0);
                    if let Some(color) = ctx.child_color(xml, stop, placeholder) {
                        stops.push((at.clamp(0.0, 1.0), color));
                    }
                }
            }
            stops.sort_by(|a, b| a.0.total_cmp(&b.0));
            let linear = xml.child(node, Ns::A, "lin");
            let angle = match linear {
                Some(lin) => Some(
                    xml.attr(lin, Ns::None, "ang")
                        .and_then(|a| a.parse::<f32>().ok())
                        .map_or(0.0, |a| a / 60000.0),
                ),
                None if xml.child(node, Ns::A, "path").is_some() => None,
                None => Some(90.0),
            };
            Some(Fill::Gradient {
                stops,
                angle,
                scaled: linear
                    .and_then(|lin| xml.attr(lin, Ns::None, "scaled"))
                    .is_some_and(|v| v == "1"),
                rotate: xml.attr(node, Ns::None, "rotWithShape").as_deref() != Some("0"),
            })
        }
        "pattFill" => {
            // A pattern reads as the mix of its colours.
            let fore = xml
                .child(node, Ns::A, "fgClr")
                .and_then(|c| ctx.child_color(xml, c, placeholder))
                .unwrap_or(Color::BLACK);
            let back = xml
                .child(node, Ns::A, "bgClr")
                .and_then(|c| ctx.child_color(xml, c, placeholder))
                .unwrap_or(Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                });
            let share = pattern_share(xml.attr(node, Ns::None, "prst").as_deref().unwrap_or(""));
            Some(Fill::Solid(Color {
                r: back.r + (fore.r - back.r) * share,
                g: back.g + (fore.g - back.g) * share,
                b: back.b + (fore.b - back.b) * share,
                a: back.a + (fore.a - back.a) * share,
            }))
        }
        "blipFill" => {
            let image = xml
                .child(node, Ns::A, "blip")
                .and_then(|blip| xml.attr(blip, Ns::R, "embed"))
                .and_then(|id| ctx.image(&id));
            Some(image.map_or(Fill::None, Fill::Picture))
        }
        _ => None,
    }
}

/// How much of a pattern's area its foreground covers.
fn pattern_share(preset: &str) -> f32 {
    if let Some(percent) = preset.strip_prefix("pct") {
        return percent.parse::<f32>().map_or(0.5, |v| v / 100.0);
    }
    match preset {
        "solid" => 1.0,
        "ltHorz" | "ltVert" | "ltUpDiag" | "ltDnDiag" | "dotGrid" | "smGrid" => 0.15,
        "dkHorz" | "dkVert" | "dkUpDiag" | "dkDnDiag" | "lgGrid" => 0.5,
        _ => 0.3,
    }
}

/// The fill named among the children of `parent` (an `spPr`, `bgPr`, `tcPr`, ...).
pub fn fill_of(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    parent: NodeId,
    placeholder: Option<Color>,
) -> Option<Fill> {
    xml.children(parent)
        .find_map(|child| fill(ctx, xml, child, placeholder))
}

/// A line end decoration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
    Triangle,
    Stealth,
    /// An open arrowhead, DrawingML's `arrow`.
    Open,
    Diamond,
    Oval,
}

#[derive(Clone, Debug)]
pub struct Outline {
    pub stroke: Stroke,
    pub head: Option<(Arrow, f32, f32)>,
    pub tail: Option<(Arrow, f32, f32)>,
}

/// The outline an `a:ln` describes, or `None` for no line.
pub fn outline(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    ln: NodeId,
    placeholder: Option<Color>,
) -> Option<Outline> {
    let width = xml
        .attr(ln, Ns::None, "w")
        .map_or(9525.0 / EMU_PER_PX, |w| emu(&w))
        .max(0.0);
    let fill = fill_of(ctx, xml, ln, placeholder);
    let color = match fill {
        Some(Fill::None) => return None,
        Some(fill) => fill.color()?,
        None => placeholder?,
    };
    let cap = match xml.attr(ln, Ns::None, "cap").as_deref() {
        Some("rnd") => Cap::Round,
        Some("sq") => Cap::Square,
        _ => Cap::Butt,
    };
    let join = if xml.child(ln, Ns::A, "round").is_some() {
        Join::Round
    } else if xml.child(ln, Ns::A, "bevel").is_some() {
        Join::Bevel
    } else {
        Join::Miter
    };
    let line = width.max(0.75);
    let dash = xml
        .child(ln, Ns::A, "prstDash")
        .and_then(|d| xml.attr(d, Ns::None, "val"))
        .map_or_else(Vec::new, |preset| {
            let pattern: &[f32] = match preset.as_ref() {
                "dot" | "sysDot" => &[1.0, 1.0],
                "dash" | "sysDash" => &[3.0, 1.0],
                "lgDash" => &[8.0, 3.0],
                "dashDot" | "sysDashDot" => &[3.0, 1.0, 1.0, 1.0],
                "lgDashDot" => &[8.0, 3.0, 1.0, 3.0],
                "lgDashDotDot" | "sysDashDotDot" => &[8.0, 3.0, 1.0, 3.0, 1.0, 3.0],
                _ => &[],
            };
            pattern.iter().map(|unit| unit * line).collect()
        });
    let end = |name: &str| {
        let node = xml.child(ln, Ns::A, name)?;
        let kind = match xml.attr(node, Ns::None, "type").as_deref() {
            Some("triangle") => Arrow::Triangle,
            Some("stealth") => Arrow::Stealth,
            Some("arrow") => Arrow::Open,
            Some("diamond") => Arrow::Diamond,
            Some("oval") => Arrow::Oval,
            _ => return None,
        };
        let size = |attr: &str| match xml.attr(node, Ns::None, attr).as_deref() {
            Some("sm") => 2.0,
            Some("lg") => 5.0,
            _ => 3.0,
        };
        Some((kind, size("w"), size("len")))
    };
    Some(Outline {
        stroke: Stroke {
            color,
            width,
            dash,
            cap,
            join,
        },
        head: end("headEnd"),
        tail: end("tailEnd"),
    })
}

/// Position, size, rotation, and flips of an `a:xfrm`, in px and degrees.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Xfrm {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub rotation: f32,
    pub flip_h: bool,
    pub flip_v: bool,
    /// A group's child coordinate space: offset and extent.
    pub child: Option<[f32; 4]>,
}

pub fn xfrm(xml: &Xml, node: NodeId) -> Xfrm {
    let pair = |name: &str, a: &str, b: &str| {
        xml.child(node, Ns::A, name).map(|child| {
            (
                xml.attr(child, Ns::None, a).map_or(0.0, |v| emu(&v)),
                xml.attr(child, Ns::None, b).map_or(0.0, |v| emu(&v)),
            )
        })
    };
    let (x, y) = pair("off", "x", "y").unwrap_or_default();
    let (w, h) = pair("ext", "cx", "cy").unwrap_or_default();
    let child = match (pair("chOff", "x", "y"), pair("chExt", "cx", "cy")) {
        (Some((cx, cy)), Some((cw, ch))) => Some([cx, cy, cw, ch]),
        _ => None,
    };
    let flag = |name: &str| {
        xml.attr(node, Ns::None, name)
            .is_some_and(|v| v == "1" || v == "true")
    };
    Xfrm {
        x,
        y,
        w,
        h,
        rotation: xml
            .attr(node, Ns::None, "rot")
            .and_then(|r| r.parse::<f32>().ok())
            .map_or(0.0, |r| r / 60000.0),
        flip_h: flag("flipH"),
        flip_v: flag("flipV"),
        child,
    }
}

/// The map from a shape's own box (0, 0, w, h) to its place: rotation about its centre and
/// flips.
pub fn placement(xfrm: &Xfrm) -> Matrix {
    let (cx, cy) = (xfrm.w / 2.0, xfrm.h / 2.0);
    let mut m = Matrix::translate(-cx, -cy);
    if xfrm.flip_h || xfrm.flip_v {
        m = m.then(&Matrix::scale(
            if xfrm.flip_h { -1.0 } else { 1.0 },
            if xfrm.flip_v { -1.0 } else { 1.0 },
        ));
    }
    if xfrm.rotation != 0.0 {
        m = m.then(&Matrix::rotate(xfrm.rotation));
    }
    m.then(&Matrix::translate(cx, cy))
}

/// The geometry of a shape's `spPr`: its preset or custom geometry, a rectangle when it
/// has neither.
pub fn geometry(ctx: &mut Ctx<'_>, xml: &Xml, sp_pr: NodeId, w: f32, h: f32) -> Geometry {
    if let Some(prst) = xml.child(sp_pr, Ns::A, "prstGeom") {
        let name = xml.attr(prst, Ns::None, "prst").unwrap_or_default();
        let adjust = geometry::adjustments(xml, prst);
        if let Some(found) = geometry::preset(&name, w, h, &adjust) {
            return found;
        }
        ctx.warnings
            .note(&format!("shape geometry {name} is drawn as a rectangle"));
    } else if let Some(custom) = xml.child(sp_pr, Ns::A, "custGeom") {
        return geometry::custom(xml, custom, w, h);
    }
    Geometry {
        paths: vec![geometry::GeoPath {
            path: Path::rect(0.0, 0.0, w, h),
            fill: FillMode::Normal,
            stroke: true,
        }],
        text: [0.0, 0.0, w, h],
    }
}

fn shade(color: Color, mode: FillMode) -> Color {
    let factor = match mode {
        FillMode::Darken => 0.6,
        FillMode::DarkenLess => 0.8,
        FillMode::Lighten => 1.4,
        FillMode::LightenLess => 1.2,
        _ => return color,
    };
    if factor < 1.0 {
        Color {
            r: color.r * factor,
            g: color.g * factor,
            b: color.b * factor,
            a: color.a,
        }
    } else {
        let mix = factor - 1.0;
        Color {
            r: color.r + (1.0 - color.r) * mix,
            g: color.g + (1.0 - color.g) * mix,
            b: color.b + (1.0 - color.b) * mix,
            a: color.a,
        }
    }
}

/// Items that draw `geometry` filled and outlined in a `w` by `h` box at (0, 0).
pub fn shape_items(
    geometry: &Geometry,
    fill: &Fill,
    outline: Option<&Outline>,
    w: f32,
    h: f32,
    rotation: f32,
) -> Vec<Item> {
    let mut items = Vec::new();
    if let Fill::Picture(image) = fill {
        // A picture fills the shape's box, clipped to its first path.
        let clip = geometry
            .paths
            .first()
            .map(|path| Rc::new(path.path.clone()));
        let mut group = Group::at(
            0.0,
            0.0,
            vec![Item::Image {
                x: 0.0,
                y: 0.0,
                w,
                h,
                id: *image,
            }],
        );
        group.clip = clip;
        items.push(Item::Group(Box::new(group)));
    }
    for path in &geometry.paths {
        let paint = match (path.fill, fill) {
            (FillMode::None, _) | (_, Fill::Picture(_)) => None,
            (mode, Fill::Solid(color)) => Some(Paint::Solid(shade(*color, mode))),
            (_, fill) => fill.paint(w, h, rotation),
        };
        let stroke = outline
            .filter(|_| path.stroke)
            .map(|outline| outline.stroke.clone());
        if paint.is_none() && stroke.is_none() {
            continue;
        }
        items.push(Item::Path {
            x: 0.0,
            y: 0.0,
            shape: Rc::new(Shape {
                path: path.path.clone(),
                fill: paint,
                even_odd: false,
                stroke,
            }),
        });
    }
    if let Some(outline) = outline {
        for path in &geometry.paths {
            if !path.stroke {
                continue;
            }
            arrows(&mut items, &path.path, outline);
        }
    }
    items
}

/// Arrowheads at the ends of an open path.
fn arrows(items: &mut Vec<Item>, path: &Path, outline: &Outline) {
    use pdf_compose::print::PathOp;
    let points: Vec<(f32, f32)> = path
        .ops
        .iter()
        .filter_map(|op| match *op {
            PathOp::Move(x, y) | PathOp::Line(x, y) => Some((x, y)),
            PathOp::Cubic(_, _, _, _, x, y) => Some((x, y)),
            PathOp::Close => None,
        })
        .collect();
    if points.len() < 2 || path.ops.contains(&PathOp::Close) {
        return;
    }
    let width = outline.stroke.width.max(1.0);
    let mut draw = |end: Option<(Arrow, f32, f32)>, tip: (f32, f32), from: (f32, f32)| {
        let Some((kind, w, len)) = end else { return };
        let (dx, dy) = (tip.0 - from.0, tip.1 - from.1);
        let norm = (dx * dx + dy * dy).sqrt();
        if norm <= 0.0 {
            return;
        }
        let (ux, uy) = (dx / norm, dy / norm);
        let (half, length) = (w * width / 2.0, len * width);
        let base = (tip.0 - ux * length, tip.1 - uy * length);
        let left = (base.0 - uy * half, base.1 + ux * half);
        let right = (base.0 + uy * half, base.1 - ux * half);
        let mut head = Path::new();
        match kind {
            Arrow::Oval => head = Path::ellipse(tip.0 - half, tip.1 - half, half * 2.0, half * 2.0),
            Arrow::Diamond => {
                head.move_to(tip.0 + ux * length / 2.0, tip.1 + uy * length / 2.0);
                head.line_to(tip.0 - uy * half, tip.1 + ux * half);
                head.line_to(tip.0 - ux * length / 2.0, tip.1 - uy * length / 2.0);
                head.line_to(tip.0 + uy * half, tip.1 - ux * half);
                head.close();
            }
            Arrow::Open => {
                // An open arrowhead is stroked, not filled.
                head.move_to(left.0, left.1);
                head.line_to(tip.0, tip.1);
                head.line_to(right.0, right.1);
                items.push(Item::Path {
                    x: 0.0,
                    y: 0.0,
                    shape: Rc::new(Shape {
                        path: head,
                        fill: None,
                        even_odd: false,
                        stroke: Some(outline.stroke.clone()),
                    }),
                });
                return;
            }
            Arrow::Stealth => {
                let notch = (tip.0 - ux * length * 0.6, tip.1 - uy * length * 0.6);
                head.move_to(tip.0, tip.1);
                head.line_to(left.0, left.1);
                head.line_to(notch.0, notch.1);
                head.line_to(right.0, right.1);
                head.close();
            }
            Arrow::Triangle => {
                head.move_to(tip.0, tip.1);
                head.line_to(left.0, left.1);
                head.line_to(right.0, right.1);
                head.close();
            }
        }
        items.push(Item::Path {
            x: 0.0,
            y: 0.0,
            shape: Rc::new(Shape {
                path: head,
                fill: Some(Paint::Solid(outline.stroke.color)),
                even_odd: false,
                stroke: None,
            }),
        });
    };
    draw(outline.head, points[0], points[1]);
    let last = points.len() - 1;
    draw(outline.tail, points[last], points[last - 1]);
}

/// A picture of `image` in a `w` by `h` box, cropped by an `a:srcRect` given as fractions
/// of the picture to cut from its left, top, right, and bottom.
pub fn picture_items(image: ImageId, w: f32, h: f32, crop: [f32; 4]) -> Vec<Item> {
    let [l, t, r, b] = crop;
    if l == 0.0 && t == 0.0 && r == 0.0 && b == 0.0 {
        return vec![Item::Image {
            x: 0.0,
            y: 0.0,
            w,
            h,
            id: image,
        }];
    }
    let visible_w = (1.0 - l - r).max(1e-3);
    let visible_h = (1.0 - t - b).max(1e-3);
    let full_w = w / visible_w;
    let full_h = h / visible_h;
    let mut group = Group::at(
        0.0,
        0.0,
        vec![Item::Image {
            x: -l * full_w,
            y: -t * full_h,
            w: full_w,
            h: full_h,
            id: image,
        }],
    );
    group.clip = Some(Rc::new(Path::rect(0.0, 0.0, w, h)));
    vec![Item::Group(Box::new(group))]
}

/// The crop of a `blipFill`'s `srcRect`, as fractions.
pub fn crop(xml: &Xml, blip_fill: NodeId) -> [f32; 4] {
    let Some(rect) = xml.child(blip_fill, Ns::A, "srcRect") else {
        return [0.0; 4];
    };
    ["l", "t", "r", "b"].map(|side| {
        xml.attr(rect, Ns::None, side)
            .and_then(|v| theme::percent(&v))
            .unwrap_or(0.0)
    })
}

/// Items placed at `xfrm`: moved to its offset, turned, and flipped.
pub fn place(items: Vec<Item>, xfrm: &Xfrm) -> Item {
    let mut group = Group::at(xfrm.x, xfrm.y, items);
    group.transform = placement(xfrm);
    Item::Group(Box::new(group))
}

/// The colour a style reference (`lnRef`, `fillRef`, `fontRef`) gives.
pub fn style_color(ctx: &Ctx<'_>, xml: &Xml, reference: NodeId) -> Option<Color> {
    ctx.child_color(xml, reference, None)
}

/// The theme fill a `fillRef` index names, with its colour standing for `phClr`.
pub fn theme_fill(ctx: &mut Ctx<'_>, index: usize, placeholder: Option<Color>) -> Option<Fill> {
    let theme = ctx.theme;
    let (list, index) = if index >= 1001 {
        ("bgFillStyleLst", index - 1000)
    } else {
        ("fillStyleLst", index)
    };
    let (xml, node) = theme.style(list, index)?;
    ctx.with_rels(&theme.rels, |ctx| fill(ctx, xml, node, placeholder))
}

/// The theme line an `lnRef` index names.
pub fn theme_line(ctx: &mut Ctx<'_>, index: usize, placeholder: Option<Color>) -> Option<Outline> {
    let theme = ctx.theme;
    let (xml, node) = theme.style("lnStyleLst", index)?;
    outline(ctx, xml, node, placeholder)
}
