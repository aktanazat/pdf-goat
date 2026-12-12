//! Cutting path geometry at redaction regions, against their union, so the order of the
//! regions does not matter.
//!
//! A fill or clip keeps exactly the area outside the regions: every subpath that crosses
//! one is clipped to each cell of a tiling of its bounds minus the regions, and the pieces
//! are painted by one operator, so the edges they share cancel instead of showing seams.
//! A stroke keeps its centreline only where the pen cannot reach a region: half the line
//! width, times the cap's and the miter joins' reach, through the CTM's largest scale. No
//! coordinate inside a region stays in the path. The same geometry answers whether a
//! painted path shows inside a region, for the check of the written file and for Type 3
//! glyph procedures.

use pdf_core::{Matrix, Object, Operation, Point, Rect};
use pdf_interp::{FillRule, LineCap, LineJoin, Path, PathEl};

use crate::redact::{num, numbers, op};

/// One path segment in the space the path was built in.
#[derive(Clone, Copy, Debug)]
enum Seg {
    Line(Point, Point),
    Cubic(Point, Point, Point, Point),
}

fn lerp(a: Point, b: Point, t: f64) -> Point {
    Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

impl Seg {
    fn start(&self) -> Point {
        match *self {
            Seg::Line(a, _) | Seg::Cubic(a, ..) => a,
        }
    }

    fn end(&self) -> Point {
        match *self {
            Seg::Line(_, b) | Seg::Cubic(.., b) => b,
        }
    }

    fn at(&self, t: f64) -> Point {
        match *self {
            Seg::Line(a, b) => lerp(a, b, t),
            Seg::Cubic(..) => self.split(t).0.end(),
        }
    }

    /// de Casteljau's split at `t`.
    fn split(&self, t: f64) -> (Seg, Seg) {
        match *self {
            Seg::Line(a, b) => {
                let m = lerp(a, b, t);
                (Seg::Line(a, m), Seg::Line(m, b))
            }
            Seg::Cubic(a, b, c, d) => {
                let (ab, bc, cd) = (lerp(a, b, t), lerp(b, c, t), lerp(c, d, t));
                let (abc, bcd) = (lerp(ab, bc, t), lerp(bc, cd, t));
                let m = lerp(abc, bcd, t);
                (Seg::Cubic(a, ab, abc, m), Seg::Cubic(m, bcd, cd, d))
            }
        }
    }

    /// The part between parameters `t0 < t1`.
    fn part(&self, t0: f64, t1: f64) -> Seg {
        let head = if t1 < 1.0 { self.split(t1).0 } else { *self };
        if t0 > 0.0 {
            head.split(t0 / t1).1
        } else {
            head
        }
    }

    /// `a x + b y + c` along the segment, as polynomial coefficients in `t`, constant
    /// first: the plane's value is affine, so it follows the Bernstein form.
    fn along(&self, plane: &Plane) -> [f64; 4] {
        match *self {
            Seg::Line(p0, p1) => {
                let (h0, h1) = (plane.value(p0), plane.value(p1));
                [h0, h1 - h0, 0.0, 0.0]
            }
            Seg::Cubic(p0, p1, p2, p3) => {
                let [h0, h1, h2, h3] = [p0, p1, p2, p3].map(|p| plane.value(p));
                [
                    h0,
                    3.0 * (h1 - h0),
                    3.0 * (h0 - 2.0 * h1 + h2),
                    h3 - h0 + 3.0 * (h1 - h2),
                ]
            }
        }
    }

    fn points(&self) -> Vec<Point> {
        match *self {
            Seg::Line(a, b) => vec![a, b],
            Seg::Cubic(a, b, c, d) => vec![a, b, c, d],
        }
    }

    /// The directions the segment leaves its start and reaches its end with.
    fn tangents(&self) -> (Point, Point) {
        let direction = |from: Point, to: Point| Point::new(to.x - from.x, to.y - from.y);
        let first = |points: &[Point]| {
            let start = points[0];
            points[1..]
                .iter()
                .map(|&p| direction(start, p))
                .find(|d| d.x != 0.0 || d.y != 0.0)
                .unwrap_or_default()
        };
        let mut points = self.points();
        let leaving = first(&points);
        points.reverse();
        let reaching = first(&points);
        (leaving, Point::new(-reaching.x, -reaching.y))
    }

    /// The length in the space the path was built in, where dashes are measured.
    fn length(&self) -> f64 {
        match *self {
            Seg::Line(a, b) => distance(a, b),
            Seg::Cubic(..) => {
                let mut points = Vec::new();
                flatten(self, &Matrix::IDENTITY, flat_tolerance(self), &mut points);
                points
                    .windows(2)
                    .map(|pair| distance(pair[0], pair[1]))
                    .sum()
            }
        }
    }

    fn write(&self, out: &mut Vec<Operation>) {
        match *self {
            Seg::Line(_, b) => out.push(op("l", numbers(&[b.x, b.y]))),
            Seg::Cubic(_, b, c, d) => out.push(op("c", numbers(&[b.x, b.y, c.x, c.y, d.x, d.y]))),
        }
    }
}

fn distance(a: Point, b: Point) -> f64 {
    (b.x - a.x).hypot(b.y - a.y)
}

/// Device-space points along `seg`, each chord within `tolerance` of the curve; the
/// segment's start is pushed only when `out` is empty.
fn flatten(seg: &Seg, ctm: &Matrix, tolerance: f64, out: &mut Vec<Point>) {
    if out.is_empty() {
        out.push(seg.start().transform(ctm));
    }
    let Seg::Cubic(a, b, c, d) = *seg else {
        out.push(seg.end().transform(ctm));
        return;
    };
    let [a, b, c, d] = [a, b, c, d].map(|p| p.transform(ctm));
    if ![a, b, c, d]
        .iter()
        .all(|p| p.x.is_finite() && p.y.is_finite())
    {
        out.push(d);
        return;
    }
    // The control points' distance from the chord bounds the curve's.
    let off = |p: Point| {
        let (dx, dy) = (d.x - a.x, d.y - a.y);
        let length = dx.hypot(dy);
        if length == 0.0 {
            distance(a, p)
        } else {
            ((p.x - a.x) * dy - (p.y - a.y) * dx).abs() / length
        }
    };
    if off(b).max(off(c)) <= tolerance {
        out.push(d);
        return;
    }
    let (head, tail) = Seg::Cubic(a, b, c, d).split(0.5);
    flatten(&head, &Matrix::IDENTITY, tolerance, out);
    flatten(&tail, &Matrix::IDENTITY, tolerance, out);
}

/// The half-plane `a x + b y + c >= 0`, in path space.
#[derive(Clone, Copy, Debug)]
struct Plane {
    a: f64,
    b: f64,
    c: f64,
}

impl Plane {
    fn value(&self, p: Point) -> f64 {
        self.a * p.x + self.b * p.y + self.c
    }
}

/// The four half-planes, in path space, whose intersection `ctm` maps onto `rect`.
fn planes(rect: Rect, ctm: &Matrix) -> [Plane; 4] {
    [
        Plane {
            a: ctm.a,
            b: ctm.c,
            c: ctm.e - rect.x0,
        },
        Plane {
            a: -ctm.a,
            b: -ctm.c,
            c: rect.x1 - ctm.e,
        },
        Plane {
            a: ctm.b,
            b: ctm.d,
            c: ctm.f - rect.y0,
        },
        Plane {
            a: -ctm.b,
            b: -ctm.d,
            c: rect.y1 - ctm.f,
        },
    ]
}

fn inside(planes: &[Plane; 4], p: Point) -> bool {
    planes.iter().all(|plane| plane.value(p) > 0.0)
}

/// The parameters in (0, 1) where the polynomial (constant first) can change sign:
/// its roots there, and the turning points between which it is monotonic.
fn breaks(k: [f64; 4]) -> Vec<f64> {
    let f = |t: f64| ((k[3] * t + k[2]) * t + k[1]) * t + k[0];
    let mut stops = vec![0.0, 1.0];
    stops.extend(
        quadratic_roots(3.0 * k[3], 2.0 * k[2], k[1])
            .into_iter()
            .filter(|t| *t > 0.0 && *t < 1.0),
    );
    stops.sort_by(f64::total_cmp);
    let mut out: Vec<f64> = stops[1..stops.len() - 1].to_vec();
    for pair in stops.windows(2) {
        let (mut lo, mut hi) = (pair[0], pair[1]);
        let (f_lo, f_hi) = (f(lo), f(hi));
        if f_lo == 0.0 || f_hi == 0.0 || (f_lo < 0.0) == (f_hi < 0.0) {
            continue;
        }
        // Monotonic between the stops: exactly one root, found by bisection to the
        // precision of the parameter.
        loop {
            let mid = (lo + hi) / 2.0;
            if mid <= lo || mid >= hi {
                break;
            }
            if (f(mid) < 0.0) == (f_lo < 0.0) {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        out.push((lo + hi) / 2.0);
    }
    out
}

fn quadratic_roots(a: f64, b: f64, c: f64) -> Vec<f64> {
    if a == 0.0 {
        return if b == 0.0 { Vec::new() } else { vec![-c / b] };
    }
    let discriminant = b * b - 4.0 * a * c;
    if discriminant < 0.0 {
        return Vec::new();
    }
    let root = discriminant.sqrt();
    vec![(-b - root) / (2.0 * a), (-b + root) / (2.0 * a)]
}

/// The parameter intervals of `seg` strictly inside any of `regions`.
fn intervals_inside(seg: &Seg, regions: &[[Plane; 4]]) -> Vec<(f64, f64)> {
    let mut stops = vec![0.0, 1.0];
    for planes in regions {
        for plane in planes {
            stops.extend(breaks(seg.along(plane)));
        }
    }
    stops.sort_by(f64::total_cmp);
    stops.dedup();
    let mut out: Vec<(f64, f64)> = Vec::new();
    for pair in stops.windows(2) {
        let (t0, t1) = (pair[0], pair[1]);
        let mid = seg.at((t0 + t1) / 2.0);
        if !regions.iter().any(|planes| inside(planes, mid)) {
            continue;
        }
        match out.last_mut() {
            Some(last) if last.1 == t0 => last.1 = t1,
            _ => out.push((t0, t1)),
        }
    }
    out
}

/// A subpath as segments; `start` alone for one that never drew.
#[derive(Clone, Debug)]
struct Subpath {
    start: Point,
    segs: Vec<Seg>,
    closed: bool,
}

impl Subpath {
    /// Its segments as a fill reads them: closed back to the start.
    fn ring(&self) -> Vec<Seg> {
        let mut segs = self.segs.clone();
        if let Some(last) = segs.last()
            && last.end() != self.start
        {
            segs.push(Seg::Line(last.end(), self.start));
        }
        segs
    }

    /// Its segments as a stroke draws them: the closing line too when it is closed.
    fn drawn(&self) -> Vec<Seg> {
        if self.closed {
            self.ring()
        } else {
            self.segs.clone()
        }
    }

    fn write(&self, out: &mut Vec<Operation>) {
        out.push(op("m", numbers(&[self.start.x, self.start.y])));
        for seg in &self.segs {
            seg.write(out);
        }
        if self.closed {
            out.push(op("h", vec![]));
        }
    }
}

fn subpaths(path: &Path) -> Vec<Subpath> {
    let mut out = Vec::new();
    let mut current: Option<Subpath> = None;
    let mut point = Point::default();
    let open = |at: Point| Subpath {
        start: at,
        segs: Vec::new(),
        closed: false,
    };
    for element in path.elements() {
        match *element {
            PathEl::MoveTo(p) => {
                out.extend(current.replace(open(p)));
                point = p;
            }
            PathEl::LineTo(p) => {
                current
                    .get_or_insert_with(|| open(point))
                    .segs
                    .push(Seg::Line(point, p));
                point = p;
            }
            PathEl::CurveTo(a, b, p) => {
                current
                    .get_or_insert_with(|| open(point))
                    .segs
                    .push(Seg::Cubic(point, a, b, p));
                point = p;
            }
            PathEl::Close => {
                if let Some(mut subpath) = current.take() {
                    subpath.closed = true;
                    point = subpath.start;
                    out.push(subpath);
                }
            }
        }
    }
    out.extend(current);
    out
}

/// The path the construction operators build, as the interpreter builds it.
fn build(ops: &[Operation]) -> Path {
    let mut path = Path::new();
    for operation in ops {
        let n = |index: usize| {
            operation
                .operands
                .get(index)
                .and_then(Object::as_f64)
                .unwrap_or(0.0)
        };
        let point = |index: usize| Point::new(n(index), n(index + 1));
        match operation.operator.as_slice() {
            b"m" => path.move_to(point(0)),
            b"l" => path.line_to(point(0)),
            b"c" => path.curve_to(point(0), point(2), point(4)),
            b"v" => path.curve_to(path.current_point().unwrap_or(point(0)), point(0), point(2)),
            b"y" => path.curve_to(point(0), point(2), point(2)),
            b"h" => path.close(),
            b"re" => path.rect(n(0), n(1), n(2), n(3)),
            _ => {}
        }
    }
    path
}

/// Stroke parameters in user space, as the content stream set them.
#[derive(Clone, Debug)]
pub(crate) struct Pen {
    pub width: f64,
    pub cap: LineCap,
    pub join: LineJoin,
    pub miter_limit: f64,
    pub dash: Vec<f64>,
    pub dash_phase: f64,
}

/// How far from its centreline a stroke of `subpaths` paints, in device space, along x and
/// along y: half the width, times √2 for square caps and the longest miter a join draws,
/// through how far the CTM stretches a user-space length along each device axis; half a
/// unit at least, for hairlines.
fn reach(subpaths: &[Subpath], ctm: &Matrix, pen: &Pen) -> (f64, f64) {
    let mut factor: f64 = if pen.cap == LineCap::Square {
        std::f64::consts::SQRT_2
    } else {
        1.0
    };
    if pen.join == LineJoin::Miter {
        let mut miter = |into: Point, out: Point| {
            let (a, b) = (into.x.hypot(into.y), out.x.hypot(out.y));
            if a == 0.0 || b == 0.0 {
                return;
            }
            // The miter's length over the line width is 1 / sin(φ / 2) for the angle φ
            // between the segments, which is 1 / cos(θ / 2) for the turn θ.
            let cos_turn = ((into.x * out.x + into.y * out.y) / (a * b)).clamp(-1.0, 1.0);
            let half_cos = ((1.0 + cos_turn) / 2.0).sqrt();
            if half_cos > 0.0 && 1.0 / half_cos <= pen.miter_limit {
                factor = factor.max(1.0 / half_cos);
            }
        };
        for subpath in subpaths {
            let segs = subpath.drawn();
            for pair in segs.windows(2) {
                miter(pair[0].tangents().1, pair[1].tangents().0);
            }
            if subpath.closed
                && let (Some(last), Some(first)) = (segs.last(), segs.first())
            {
                miter(last.tangents().1, first.tangents().0);
            }
            // A curve is stroked as chords joined the same way.
            for seg in segs.iter().filter(|seg| matches!(seg, Seg::Cubic(..))) {
                let mut points = Vec::new();
                flatten(seg, &Matrix::IDENTITY, flat_tolerance(seg), &mut points);
                for corner in points.windows(3) {
                    miter(
                        Point::new(corner[1].x - corner[0].x, corner[1].y - corner[0].y),
                        Point::new(corner[2].x - corner[1].x, corner[2].y - corner[1].y),
                    );
                }
            }
        }
    }
    let half = pen.width.max(0.0) / 2.0 * factor;
    // A user-space vector of length 1 moves device x by at most |(a, c)|, y by |(b, d)|.
    (
        (half * ctm.a.hypot(ctm.c)).max(0.5),
        (half * ctm.b.hypot(ctm.d)).max(0.5),
    )
}

/// A flattening tolerance of a thousandth of the curve's control-polygon size.
fn flat_tolerance(seg: &Seg) -> f64 {
    let points = seg.points();
    let size = points
        .windows(2)
        .map(|pair| distance(pair[0], pair[1]))
        .sum::<f64>();
    (size / 1000.0).max(f64::MIN_POSITIVE)
}

fn grow(rect: Rect, by: f64) -> Rect {
    grow_xy(rect, (by, by))
}

fn grow_xy(rect: Rect, (x, y): (f64, f64)) -> Rect {
    Rect::new(rect.x0 - x, rect.y0 - y, rect.x1 + x, rect.y1 + y)
}

/// Device bounds of the control points.
fn device_bounds(subpaths: &[Subpath], ctm: &Matrix) -> Option<Rect> {
    let mut out: Option<Rect> = None;
    for subpath in subpaths {
        let points =
            std::iter::once(subpath.start).chain(subpath.segs.iter().flat_map(Seg::points));
        for p in points {
            let q = p.transform(ctm);
            let r = Rect::new(q.x, q.y, q.x, q.y);
            out = Some(out.map_or(r, |o| o.union(&r)));
        }
    }
    out
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
}

/// Rectangles that tile `bounds` minus the union of `rects`. No edge of them lies strictly
/// inside one of `rects`: they are bands between the rectangles' edges along one axis, cut
/// at the rectangles' edges along the other. The bands run along the axis on which the
/// rectangles have fewer distinct edges (rows of text share theirs), so the tiles number
/// about as many as the rectangles.
pub(crate) fn cells(bounds: Rect, rects: &[Rect]) -> Vec<Rect> {
    let distinct = |edges: &mut Vec<f64>| {
        edges.sort_by(f64::total_cmp);
        edges.dedup();
        edges.len()
    };
    let mut xs: Vec<f64> = rects.iter().flat_map(|rect| [rect.x0, rect.x1]).collect();
    let mut ys: Vec<f64> = rects.iter().flat_map(|rect| [rect.y0, rect.y1]).collect();
    if distinct(&mut ys) < distinct(&mut xs) {
        let turn = |rect: &Rect| Rect::new(rect.y0, rect.x0, rect.y1, rect.x1);
        let turned: Vec<Rect> = rects.iter().map(turn).collect();
        return slabs(turn(&bounds), &turned).iter().map(turn).collect();
    }
    slabs(bounds, rects)
}

/// [`cells`] in vertical slabs.
fn slabs(bounds: Rect, rects: &[Rect]) -> Vec<Rect> {
    let mut xs = vec![bounds.x0, bounds.x1];
    for rect in rects {
        xs.extend(
            [rect.x0, rect.x1]
                .into_iter()
                .filter(|x| *x > bounds.x0 && *x < bounds.x1),
        );
    }
    xs.sort_by(f64::total_cmp);
    xs.dedup();
    let mut out = Vec::new();
    for pair in xs.windows(2) {
        let (x0, x1) = (pair[0], pair[1]);
        let mut spans: Vec<(f64, f64)> = rects
            .iter()
            .filter(|rect| rect.x0 <= x0 && rect.x1 >= x1)
            .map(|rect| (rect.y0.max(bounds.y0), rect.y1.min(bounds.y1)))
            .filter(|(y0, y1)| y0 < y1)
            .collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut y = bounds.y0;
        for (y0, y1) in spans {
            if y0 > y {
                out.push(Rect::new(x0, y, x1, y0));
            }
            y = y.max(y1);
        }
        if y < bounds.y1 {
            out.push(Rect::new(x0, y, x1, bounds.y1));
        }
    }
    out
}

/// Sutherland–Hodgman for a closed ring of lines and curves: the part where the plane is
/// not negative, the stretches outside replaced by chords along its line. Winding numbers
/// inside the half-plane do not change.
fn clip_ring(ring: &[Seg], plane: &Plane) -> Vec<Seg> {
    let mut pieces: Vec<(Seg, bool)> = Vec::new();
    for seg in ring {
        let mut stops = breaks(seg.along(plane));
        stops.push(1.0);
        let mut t0 = 0.0;
        for t1 in stops {
            if t1 <= t0 {
                continue;
            }
            let kept = plane.value(seg.at((t0 + t1) / 2.0)) >= 0.0;
            pieces.push((seg.part(t0, t1), kept));
            t0 = t1;
        }
    }
    if pieces.iter().all(|(_, kept)| *kept) {
        return ring.to_vec();
    }
    let count = pieces.len();
    let Some(entry) = (0..count).find(|&i| pieces[i].1 && !pieces[(i + count - 1) % count].1)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut exit: Option<Point> = None;
    for k in 0..count {
        let (seg, kept) = pieces[(entry + k) % count];
        if kept {
            if let Some(from) = exit.take() {
                out.push(Seg::Line(from, seg.start()));
            }
            out.push(seg);
        } else if exit.is_none() {
            exit = Some(seg.start());
        }
    }
    if let (Some(from), Some(first)) = (exit, out.first()) {
        out.push(Seg::Line(from, first.start()));
    }
    out
}

/// Regions that overlap one another, cut around as one.
struct Cluster {
    members: Vec<Rect>,
    bounds: Rect,
}

/// `rects` grouped by overlap.
fn clusters(rects: &[Rect]) -> Vec<Cluster> {
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent: Vec<usize> = (0..rects.len()).collect();
    for i in 0..rects.len() {
        for j in i + 1..rects.len() {
            if overlaps(rects[i], rects[j]) {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[a] = b;
            }
        }
    }
    let mut groups: std::collections::BTreeMap<usize, Vec<Rect>> = Default::default();
    for (i, rect) in rects.iter().enumerate() {
        let r = root(&mut parent, i);
        groups.entry(r).or_default().push(*rect);
    }
    groups
        .into_values()
        .map(|members| {
            let bounds = members[1..]
                .iter()
                .fold(members[0], |bounds, rect| bounds.union(rect));
            Cluster { members, bounds }
        })
        .collect()
}

/// Whether the boundary of `ring` passes strictly inside `rect` (device space).
fn enters(ring: &[Seg], ctm: &Matrix, rect: Rect) -> bool {
    if rect.x0 >= rect.x1 || rect.y0 >= rect.y1 {
        return false;
    }
    let region = [planes(rect, ctm)];
    ring.iter()
        .any(|seg| !intervals_inside(seg, &region).is_empty())
}

/// The winding number of `ring` around `point` (device space), and how often a ray from it
/// crosses the ring; `point` lies at least `clearance` from the ring.
fn winding(ring: &[Seg], ctm: &Matrix, point: Point, clearance: f64) -> (i64, u64) {
    let mut points = Vec::new();
    for seg in ring {
        flatten(
            seg,
            ctm,
            (clearance / 2.0).max(f64::MIN_POSITIVE),
            &mut points,
        );
    }
    let (mut winding, mut crossings) = (0_i64, 0_u64);
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if (a.y <= point.y) != (b.y <= point.y) {
            let x = a.x + (point.y - a.y) * (b.x - a.x) / (b.y - a.y);
            if x > point.x {
                crossings += 1;
                winding += if b.y > a.y { 1 } else { -1 };
            }
        }
    }
    (winding, crossings)
}

/// `rect` (device space) as a ring in user space that winds around its inside once, the
/// other way from a positive `against`.
fn hole(rect: Rect, ctm: &Matrix, against: i64) -> Option<Vec<Seg>> {
    let inverse = ctm.invert()?;
    let corners = if against > 0 {
        [
            (rect.x0, rect.y0),
            (rect.x0, rect.y1),
            (rect.x1, rect.y1),
            (rect.x1, rect.y0),
        ]
    } else {
        [
            (rect.x0, rect.y0),
            (rect.x1, rect.y0),
            (rect.x1, rect.y1),
            (rect.x0, rect.y1),
        ]
    };
    let points: Vec<Point> = corners
        .iter()
        .map(|&(x, y)| Point::new(x, y).transform(&inverse))
        .collect();
    Some(
        (0..4)
            .map(|i| Seg::Line(points[i], points[(i + 1) % 4]))
            .collect(),
    )
}

/// `ring` clipped to device rectangle `rect`.
fn clip_to(ring: &[Seg], ctm: &Matrix, rect: Rect) -> Vec<Seg> {
    let mut piece = ring.to_vec();
    for plane in planes(rect, ctm) {
        piece = clip_ring(&piece, &plane);
        if piece.is_empty() {
            break;
        }
    }
    piece
}

/// Holes in `ring` (filled by `rule`) over the regions of `groups`, single regions its
/// boundary does not enter: as many as cancel the ring's winding there, which is the same
/// all over such a region.
fn holes(ring: &[Seg], ctm: &Matrix, rule: FillRule, groups: &[&Cluster], out: &mut Vec<Vec<Seg>>) {
    for group in groups {
        let region = group.members[0];
        let centre = Point::new((region.x0 + region.x1) / 2.0, (region.y0 + region.y1) / 2.0);
        let clearance = region.width().min(region.height()) / 2.0;
        let (wound, crossings) = winding(ring, ctm, centre, clearance);
        let count = match rule {
            FillRule::NonZero => wound.unsigned_abs(),
            FillRule::EvenOdd => crossings % 2,
        };
        for _ in 0..count {
            out.extend(hole(region, ctm, wound));
        }
    }
}

/// The rings that fill or clip exactly what `subpaths` do outside `rects` (device space),
/// with no edge strictly inside a region.
///
/// A ring no region's boundary enters, near regions that do not overlap, keeps its outline:
/// with a fill `rule` each region it covers becomes a hole, one rectangle each, and a clip
/// (`rule` `None`) keeps covering them. Any other ring is cut into [`cells`] around every
/// region near it.
fn cut_area(
    subpaths: &[Subpath],
    ctm: &Matrix,
    rects: &[Rect],
    rule: Option<FillRule>,
) -> Vec<Vec<Seg>> {
    let groups = clusters(rects);
    let mut rings = Vec::new();
    for subpath in subpaths {
        let ring = subpath.ring();
        if ring.is_empty() {
            continue;
        }
        let Some(bounds) = device_bounds(std::slice::from_ref(subpath), ctm) else {
            continue;
        };
        let near: Vec<&Cluster> = groups
            .iter()
            .filter(|group| overlaps(bounds, group.bounds))
            .collect();
        let whole = near
            .iter()
            .all(|group| group.members.len() == 1 && !enters(&ring, ctm, group.members[0]));
        if whole {
            rings.push(ring.clone());
            if let Some(rule) = rule {
                holes(&ring, ctm, rule, &near, &mut rings);
            }
            continue;
        }
        let excluded: Vec<Rect> = near
            .iter()
            .flat_map(|group| group.members.iter().copied())
            .collect();
        for cell in cells(grow(bounds, 1.0), &excluded) {
            let piece = clip_to(&ring, ctm, cell);
            if !piece.is_empty() {
                rings.push(piece);
            }
        }
    }
    rings
}

/// One open piece of a cut stroke, and how far along its subpath it starts, in path
/// space, for the dash phase.
struct Piece {
    segs: Vec<Seg>,
    offset: f64,
}

/// The parts of a stroke's centreline outside `regions` (grown by the stroke's reach):
/// `None` when nothing is cut. A closed subpath kept on both sides of its start stays
/// joined there when `join_wrap`; a dashed stroke restarts its pattern at the start, so
/// it does not.
fn cut_line(subpath: &Subpath, regions: &[[Plane; 4]], join_wrap: bool) -> Option<Vec<Piece>> {
    let segs = subpath.drawn();
    if segs.is_empty() {
        let dot = subpath.start;
        return regions
            .iter()
            .any(|planes| inside(planes, dot))
            .then(Vec::new);
    }
    let mut pieces: Vec<Piece> = Vec::new();
    let mut current: Option<Piece> = None;
    let mut travelled = 0.0;
    let mut cut = false;
    for seg in &segs {
        let removed = intervals_inside(seg, regions);
        cut |= !removed.is_empty();
        if removed.first().is_some_and(|&(t0, _)| t0 == 0.0) {
            pieces.extend(current.take());
        }
        let mut kept = Vec::new();
        let mut t = 0.0;
        for &(t0, t1) in &removed {
            if t0 > t {
                kept.push((t, t0));
            }
            t = t1;
        }
        if t < 1.0 {
            kept.push((t, 1.0));
        }
        for (t0, t1) in kept {
            let part = seg.part(t0, t1);
            match current.as_mut() {
                // Kept from where the previous segment's kept end left off.
                Some(piece) if t0 == 0.0 => piece.segs.push(part),
                _ => {
                    pieces.extend(current.take());
                    let before = if t0 > 0.0 {
                        seg.part(0.0, t0).length()
                    } else {
                        0.0
                    };
                    current = Some(Piece {
                        segs: vec![part],
                        offset: travelled + before,
                    });
                }
            }
            if t1 < 1.0 {
                pieces.extend(current.take());
            }
        }
        travelled += seg.length();
    }
    if !cut {
        return None;
    }
    let wraps = subpath.closed
        && current.is_some()
        && pieces.first().is_some_and(|first| first.offset == 0.0);
    match current {
        Some(mut last) if join_wrap && wraps => {
            let first = pieces.remove(0);
            last.segs.extend(first.segs);
            pieces.push(last);
        }
        current => pieces.extend(current),
    }
    Some(pieces)
}

/// What a painting operator does with the path before it.
#[derive(Clone, Copy)]
struct Paint {
    fill: Option<FillRule>,
    stroke: bool,
    /// `s`, `b` and `b*` close the last subpath first.
    close: bool,
}

fn paint(operator: &[u8]) -> Paint {
    let (fill, stroke, close) = match operator {
        b"S" => (None, true, false),
        b"s" => (None, true, true),
        b"f" | b"F" => (Some(FillRule::NonZero), false, false),
        b"f*" => (Some(FillRule::EvenOdd), false, false),
        b"B" => (Some(FillRule::NonZero), true, false),
        b"B*" => (Some(FillRule::EvenOdd), true, false),
        b"b" => (Some(FillRule::NonZero), true, true),
        b"b*" => (Some(FillRule::EvenOdd), true, true),
        _ => (None, false, false),
    };
    Paint {
        fill,
        stroke,
        close,
    }
}

/// A path with its painting operator, cut where it meets the regions.
pub(crate) struct Cut {
    /// The operations to write instead of the path, its clip operator and its painting
    /// operator; empty when nothing of it is left to paint or clip.
    pub ops: Vec<Operation>,
    /// The regions whose inside the path painted or clipped.
    pub regions: Vec<usize>,
    /// Whether the written operations fill and stroke, for the patterns they use.
    pub fills: bool,
    pub strokes: bool,
}

/// Cuts the path that `ops` build, painted by `operator` and clipped by `clip` (`W` or
/// `W*`), at `rects` (device space); `None` when it meets none of them.
pub(crate) fn cut(
    ops: &[Operation],
    operator: &[u8],
    clip: Option<FillRule>,
    ctm: Matrix,
    pen: &Pen,
    rects: &[Rect],
) -> Option<Cut> {
    let paint = paint(operator);
    let mut path = build(ops);
    if paint.close {
        path.close();
    }
    let subpaths = subpaths(&path);
    let reach = paint.stroke.then(|| reach(&subpaths, &ctm, pen));
    // What a clip, or a path that neither paints nor clips (`n`), holds inside a region is
    // its boundary there: one that only surrounds regions is left as it is.
    let rings: Vec<Vec<Seg>> = subpaths.iter().map(Subpath::ring).collect();
    let boundary_enters = |rect: Rect| rings.iter().any(|ring| enters(ring, &ctm, rect));
    let outline = clip.is_some() || (paint.fill.is_none() && !paint.stroke);
    let regions: Vec<usize> = (0..rects.len())
        .filter(|&index| {
            paint
                .fill
                .is_some_and(|rule| fills_inside(&subpaths, &ctm, rule, rects[index]))
                || reach.is_some_and(|reach| {
                    strokes_inside(&subpaths, &ctm, grow_xy(rects[index], reach))
                })
                || (outline && boundary_enters(rects[index]))
        })
        .collect();
    if regions.is_empty() {
        return None;
    }
    let touched: Vec<Rect> = regions.iter().map(|&index| rects[index]).collect();
    let mut out = Vec::new();
    let mut fills = false;
    let mut strokes = false;
    if let Some(rule) = paint.fill {
        let rings = cut_area(&subpaths, &ctm, rects, Some(rule));
        if !rings.is_empty() {
            write_rings(&rings, &mut out);
            out.push(op(
                if rule == FillRule::EvenOdd { "f*" } else { "f" },
                vec![],
            ));
            fills = true;
        }
    }
    if let Some(reach) = reach {
        let grown: Vec<[Plane; 4]> = touched
            .iter()
            .map(|rect| planes(grow_xy(*rect, reach), &ctm))
            .collect();
        let mut solid = Vec::new();
        for subpath in &subpaths {
            match cut_line(subpath, &grown, pen.dash.is_empty()) {
                None => subpath.write(&mut solid),
                Some(pieces) if pen.dash.is_empty() => {
                    for piece in pieces {
                        write_open(&piece.segs, &mut solid);
                    }
                }
                Some(pieces) => {
                    // Each piece is its own subpath, which restarts the dash pattern: its
                    // phase carries the length of centreline before it.
                    for piece in pieces {
                        out.push(op("q", vec![]));
                        out.push(op(
                            "d",
                            vec![
                                Object::Array(numbers(&pen.dash)),
                                num(pen.dash_phase + piece.offset),
                            ],
                        ));
                        write_open(&piece.segs, &mut out);
                        out.push(op("S", vec![]));
                        out.push(op("Q", vec![]));
                        strokes = true;
                    }
                }
            }
        }
        if !solid.is_empty() {
            out.extend(solid);
            out.push(op("S", vec![]));
            strokes = true;
        }
    }
    if let Some(rule) = clip {
        // A clip only cut where its outline enters a region; the regions it surrounds are
        // cut around too then, so no new edge runs through them.
        let rings = if touched.iter().any(|rect| boundary_enters(*rect)) {
            cut_area(&subpaths, &ctm, rects, None)
        } else {
            subpaths
                .iter()
                .map(Subpath::ring)
                .filter(|ring| !ring.is_empty())
                .collect()
        };
        if rings.is_empty() {
            // Nothing of the clip is left outside the regions: clip to nothing.
            out.push(op("re", numbers(&[0.0; 4])));
        } else {
            write_rings(&rings, &mut out);
        }
        out.push(op(
            if rule == FillRule::EvenOdd { "W*" } else { "W" },
            vec![],
        ));
        out.push(op("n", vec![]));
    }
    Some(Cut {
        ops: out,
        regions,
        fills,
        strokes,
    })
}

fn write_rings(rings: &[Vec<Seg>], out: &mut Vec<Operation>) {
    for ring in rings {
        let start = ring[0].start();
        out.push(op("m", numbers(&[start.x, start.y])));
        for seg in ring {
            seg.write(out);
        }
        out.push(op("h", vec![]));
    }
}

fn write_open(segs: &[Seg], out: &mut Vec<Operation>) {
    let Some(first) = segs.first() else {
        return;
    };
    let start = first.start();
    out.push(op("m", numbers(&[start.x, start.y])));
    for seg in segs {
        seg.write(out);
    }
}

/// Whether filling `subpaths` paints strictly inside `rect`: a boundary crosses its inside,
/// or its centre is filled.
fn fills_inside(subpaths: &[Subpath], ctm: &Matrix, rule: FillRule, rect: Rect) -> bool {
    if rect.x0 >= rect.x1 || rect.y0 >= rect.y1 {
        return false;
    }
    let Some(bounds) = device_bounds(subpaths, ctm) else {
        return false;
    };
    if !overlaps(bounds, rect) {
        return false;
    }
    if subpaths
        .iter()
        .any(|subpath| enters(&subpath.ring(), ctm, rect))
    {
        return true;
    }
    // No edge inside: the region is wholly filled or wholly empty.
    let centre = Point::new((rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0);
    let mut winding = 0_i64;
    let mut crossings = 0_u64;
    for subpath in subpaths {
        let mut points = Vec::new();
        for seg in subpath.ring() {
            let tolerance = (rect.width().min(rect.height()) / 4.0).max(f64::MIN_POSITIVE);
            flatten(&seg, ctm, tolerance, &mut points);
        }
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if (a.y <= centre.y) != (b.y <= centre.y) {
                let x = a.x + (centre.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if x > centre.x {
                    crossings += 1;
                    winding += if b.y > a.y { 1 } else { -1 };
                }
            }
        }
    }
    match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => crossings % 2 == 1,
    }
}

/// Whether some point of the centrelines of `subpaths` lies strictly inside `grown`, a
/// region grown by the stroke's reach.
fn strokes_inside(subpaths: &[Subpath], ctm: &Matrix, grown: Rect) -> bool {
    if grown.x0 >= grown.x1 || grown.y0 >= grown.y1 {
        return false;
    }
    let Some(bounds) = device_bounds(subpaths, ctm) else {
        return false;
    };
    if !overlaps(bounds, grown) {
        return false;
    }
    let region = [planes(grown, ctm)];
    subpaths.iter().any(|subpath| {
        let segs = subpath.drawn();
        if segs.is_empty() {
            return inside(&region[0], subpath.start);
        }
        segs.iter()
            .any(|seg| !intervals_inside(seg, &region).is_empty())
    })
}

/// Whether filling `path` (mapped to the page by `ctm`) paints inside `rect` shrunk by
/// `margin`.
pub(crate) fn fill_meets(
    path: &Path,
    ctm: &Matrix,
    rule: FillRule,
    rect: Rect,
    margin: f64,
) -> bool {
    fills_inside(&subpaths(path), ctm, rule, grow(rect, -margin))
}

/// Whether the outline of clip `path` passes inside `rect` shrunk by `margin`: a clip that
/// only surrounds a region holds nothing of it.
pub(crate) fn clip_meets(path: &Path, ctm: &Matrix, rect: Rect, margin: f64) -> bool {
    let inner = grow(rect, -margin);
    subpaths(path)
        .iter()
        .any(|subpath| enters(&subpath.ring(), ctm, inner))
}

/// Whether stroking `path` with `pen` paints inside `rect` shrunk by `margin`.
pub(crate) fn stroke_meets(path: &Path, ctm: &Matrix, pen: &Pen, rect: Rect, margin: f64) -> bool {
    let subpaths = subpaths(path);
    let (x, y) = reach(&subpaths, ctm, pen);
    strokes_inside(&subpaths, ctm, grow_xy(rect, (x - margin, y - margin)))
}
