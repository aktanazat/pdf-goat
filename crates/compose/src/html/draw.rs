//! Vector drawing: paths with solid or gradient fills and dashed strokes, for shapes,
//! charts, and rules that are not CSS boxes. Coordinates are px with y down.

use std::rc::Rc;

use super::style::Color;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PathOp {
    Move(f32, f32),
    Line(f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    Close,
}

/// A path in its own coordinates.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Path {
    pub ops: Vec<PathOp>,
}

impl Path {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            ops: vec![
                PathOp::Move(x, y),
                PathOp::Line(x + w, y),
                PathOp::Line(x + w, y + h),
                PathOp::Line(x, y + h),
                PathOp::Close,
            ],
        }
    }

    /// An ellipse inscribed in the box, drawn with four cubic arcs.
    pub fn ellipse(x: f32, y: f32, w: f32, h: f32) -> Self {
        let mut path = Self::new();
        path.arc_to_ellipse(x + w / 2.0, y + h / 2.0, w / 2.0, h / 2.0);
        path
    }

    fn arc_to_ellipse(&mut self, cx: f32, cy: f32, rx: f32, ry: f32) {
        const K: f32 = 0.552_284_8;
        let (kx, ky) = (rx * K, ry * K);
        self.move_to(cx + rx, cy);
        self.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
        self.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
        self.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
        self.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
        self.close();
    }

    pub fn move_to(&mut self, x: f32, y: f32) {
        self.ops.push(PathOp::Move(x, y));
    }

    pub fn line_to(&mut self, x: f32, y: f32) {
        self.ops.push(PathOp::Line(x, y));
    }

    pub fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.ops.push(PathOp::Cubic(x1, y1, x2, y2, x, y));
    }

    pub fn quad_to(&mut self, qx: f32, qy: f32, x: f32, y: f32) {
        let (px, py) = self.current().unwrap_or((qx, qy));
        self.cubic_to(
            px + 2.0 / 3.0 * (qx - px),
            py + 2.0 / 3.0 * (qy - py),
            x + 2.0 / 3.0 * (qx - x),
            y + 2.0 / 3.0 * (qy - y),
            x,
            y,
        );
    }

    pub fn close(&mut self) {
        self.ops.push(PathOp::Close);
    }

    /// The current point: the end of the last segment, or the start of a closed subpath.
    pub fn current(&self) -> Option<(f32, f32)> {
        let mut start = None;
        let mut current = None;
        for op in &self.ops {
            match *op {
                PathOp::Move(x, y) => {
                    start = Some((x, y));
                    current = start;
                }
                PathOp::Line(x, y) | PathOp::Cubic(_, _, _, _, x, y) => current = Some((x, y)),
                PathOp::Close => current = start,
            }
        }
        current
    }

    /// An elliptical arc from the current point, as DrawingML's `arcTo` describes it:
    /// radii, start angle, and sweep in degrees, clockwise in y-down space.
    pub fn arc_to(&mut self, rx: f32, ry: f32, start: f32, sweep: f32) {
        let Some((px, py)) = self.current() else {
            return;
        };
        let to_rad = std::f32::consts::PI / 180.0;
        let a0 = start * to_rad;
        // The current point lies on the ellipse at angle a0.
        let cx = px - rx * a0.cos();
        let cy = py - ry * a0.sin();
        let segments = (sweep.abs() / 90.0).ceil().max(1.0) as usize;
        let step = sweep * to_rad / segments as f32;
        let k = 4.0 / 3.0 * (step / 4.0).tan();
        let mut angle = a0;
        for _ in 0..segments {
            let next = angle + step;
            let (s0, c0) = angle.sin_cos();
            let (s1, c1) = next.sin_cos();
            self.cubic_to(
                cx + rx * (c0 - k * s0),
                cy + ry * (s0 + k * c0),
                cx + rx * (c1 + k * s1),
                cy + ry * (s1 - k * c1),
                cx + rx * c1,
                cy + ry * s1,
            );
            angle = next;
        }
    }

    /// The bounding box of the path's points and control points: x, y, w, h.
    pub fn bounds(&self) -> Option<[f32; 4]> {
        let mut points = self.ops.iter().flat_map(|op| match *op {
            PathOp::Move(x, y) | PathOp::Line(x, y) => vec![(x, y)],
            PathOp::Cubic(a, b, c, d, e, f) => vec![(a, b), (c, d), (e, f)],
            PathOp::Close => Vec::new(),
        });
        let first = points.next()?;
        let (mut x0, mut y0, mut x1, mut y1) = (first.0, first.1, first.0, first.1);
        for (x, y) in points {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
        Some([x0, y0, x1 - x0, y1 - y0])
    }

    /// The path with every point mapped through `m`.
    pub fn transformed(&self, m: &Matrix) -> Path {
        Path {
            ops: self
                .ops
                .iter()
                .map(|op| match *op {
                    PathOp::Move(x, y) => {
                        let (x, y) = m.apply(x, y);
                        PathOp::Move(x, y)
                    }
                    PathOp::Line(x, y) => {
                        let (x, y) = m.apply(x, y);
                        PathOp::Line(x, y)
                    }
                    PathOp::Cubic(a, b, c, d, e, f) => {
                        let (a, b) = m.apply(a, b);
                        let (c, d) = m.apply(c, d);
                        let (e, f) = m.apply(e, f);
                        PathOp::Cubic(a, b, c, d, e, f)
                    }
                    PathOp::Close => PathOp::Close,
                })
                .collect(),
        }
    }
}

/// An affine map `[a b c d e f]`: x' = a x + c y + e, y' = b x + d y + f.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix(pub [f32; 6]);

impl Matrix {
    pub const IDENTITY: Matrix = Matrix([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    pub fn translate(x: f32, y: f32) -> Matrix {
        Matrix([1.0, 0.0, 0.0, 1.0, x, y])
    }

    pub fn scale(x: f32, y: f32) -> Matrix {
        Matrix([x, 0.0, 0.0, y, 0.0, 0.0])
    }

    /// A clockwise rotation, in y-down space, by `degrees`.
    pub fn rotate(degrees: f32) -> Matrix {
        let (s, c) = degrees.to_radians().sin_cos();
        Matrix([c, s, -s, c, 0.0, 0.0])
    }

    /// `self` then `next`.
    pub fn then(&self, next: &Matrix) -> Matrix {
        let [a, b, c, d, e, f] = self.0;
        let [a2, b2, c2, d2, e2, f2] = next.0;
        Matrix([
            a * a2 + b * c2,
            a * b2 + b * d2,
            c * a2 + d * c2,
            c * b2 + d * d2,
            e * a2 + f * c2 + e2,
            e * b2 + f * d2 + f2,
        ])
    }

    pub fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }
}

/// A gradient's geometry in the coordinates of the path it fills.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GradientKind {
    /// From (x0, y0) to (x1, y1).
    Linear { from: (f32, f32), to: (f32, f32) },
    /// Circles around (cx, cy) from radius 0 to `radius`.
    Radial { center: (f32, f32), radius: f32 },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Gradient {
    pub kind: GradientKind,
    /// Offsets from 0 to 1, in order, and their colours.
    pub stops: Vec<(f32, Color)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Paint {
    Solid(Color),
    Gradient(Rc<Gradient>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Stroke {
    pub color: Color,
    pub width: f32,
    /// Dash and gap lengths in px; empty for a solid line.
    pub dash: Vec<f32>,
    pub cap: Cap,
    pub join: Join,
}
