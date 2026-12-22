//! DrawingML shape geometry: preset shapes, from the ECMA-376 definitions in
//! `data/presetShapeDefinitions.xml`, and custom geometry, both evaluated with the
//! guide formulas DrawingML defines.

use std::collections::HashMap;
use std::sync::LazyLock;

use pdf_compose::print::Path;

use crate::xml::{NodeId, Ns, Xml};

const PRESETS: &str = include_str!("../data/presetShapeDefinitions.xml");

/// How a geometry path is filled, relative to the shape's fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillMode {
    None,
    Normal,
    Darken,
    DarkenLess,
    Lighten,
    LightenLess,
}

/// One path of a shape, in px relative to the shape's top-left corner.
#[derive(Clone, Debug)]
pub struct GeoPath {
    pub path: Path,
    pub fill: FillMode,
    pub stroke: bool,
}

/// A shape's paths and the rectangle its text goes in (x, y, w, h).
#[derive(Clone, Debug)]
pub struct Geometry {
    pub paths: Vec<GeoPath>,
    pub text: [f32; 4],
}

/// The preset definitions by name; the bundled data always parses (a test reads it).
static PRESET_SHAPES: LazyLock<Option<(Xml, HashMap<String, NodeId>)>> = LazyLock::new(|| {
    let xml = Xml::parse(PRESETS.as_bytes().to_vec()).ok()?;
    let names = xml
        .children(xml.root())
        .map(|node| (xml.local(node).to_owned(), node))
        .collect();
    Some((xml, names))
});

/// The geometry of preset `name` for a `w` by `h` px shape with `adjust` values
/// overriding its defaults.
pub fn preset(name: &str, w: f32, h: f32, adjust: &[(String, f64)]) -> Option<Geometry> {
    let (xml, names) = PRESET_SHAPES.as_ref()?;
    let node = *names.get(name)?;
    Some(evaluate(xml, node, w, h, adjust))
}

/// The geometry of a `custGeom` element.
pub fn custom(xml: &Xml, node: NodeId, w: f32, h: f32) -> Geometry {
    evaluate(xml, node, w, h, &[])
}

/// The adjust values of an `avLst` in a shape's `prstGeom`.
pub fn adjustments(xml: &Xml, prst_geom: NodeId) -> Vec<(String, f64)> {
    let Some(list) = xml.child(prst_geom, Ns::A, "avLst") else {
        return Vec::new();
    };
    xml.children(list)
        .filter_map(|gd| {
            let name = xml.attr(gd, Ns::None, "name")?.into_owned();
            let formula = xml.attr(gd, Ns::None, "fmla")?;
            let value = formula.strip_prefix("val ")?.trim().parse::<f64>().ok()?;
            Some((name, value))
        })
        .collect()
}

struct Guides {
    values: HashMap<String, f64>,
}

impl Guides {
    fn new(w: f64, h: f64) -> Guides {
        let mut values = HashMap::new();
        let ss = w.min(h);
        let ls = w.max(h);
        let pairs: [(&str, f64); 6] = [
            ("w", w),
            ("h", h),
            ("ss", ss),
            ("ls", ls),
            ("l", 0.0),
            ("t", 0.0),
        ];
        for (name, value) in pairs {
            values.insert(name.to_owned(), value);
        }
        values.insert("r".into(), w);
        values.insert("b".into(), h);
        values.insert("hc".into(), w / 2.0);
        values.insert("vc".into(), h / 2.0);
        for divisor in [2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 12.0, 16.0, 32.0] {
            values.insert(format!("wd{divisor}"), w / divisor);
            values.insert(format!("hd{divisor}"), h / divisor);
            values.insert(format!("ssd{divisor}"), ss / divisor);
            values.insert(format!("lsd{divisor}"), ls / divisor);
        }
        // Angles in 60000ths of a degree.
        for (name, value) in [
            ("cd2", 10_800_000.0),
            ("cd4", 5_400_000.0),
            ("cd8", 2_700_000.0),
            ("3cd4", 16_200_000.0),
            ("3cd8", 8_100_000.0),
            ("5cd8", 13_500_000.0),
            ("7cd8", 18_900_000.0),
        ] {
            values.insert(name.to_owned(), value);
        }
        Guides { values }
    }

    fn get(&self, token: &str) -> f64 {
        self.values
            .get(token)
            .copied()
            .or_else(|| token.parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    fn eval(&self, formula: &str) -> f64 {
        let mut parts = formula.split_whitespace();
        let op = parts.next().unwrap_or("val");
        let args: Vec<f64> = parts.map(|token| self.get(token)).collect();
        let arg = |index: usize| args.get(index).copied().unwrap_or(0.0);
        let angle = |value: f64| (value / 60000.0).to_radians();
        let from_angle = |radians: f64| radians.to_degrees() * 60000.0;
        match op {
            "val" => arg(0),
            "*/" => {
                if arg(2) == 0.0 {
                    0.0
                } else {
                    arg(0) * arg(1) / arg(2)
                }
            }
            "+-" => arg(0) + arg(1) - arg(2),
            "+/" => {
                if arg(2) == 0.0 {
                    0.0
                } else {
                    (arg(0) + arg(1)) / arg(2)
                }
            }
            "?:" => {
                if arg(0) > 0.0 {
                    arg(1)
                } else {
                    arg(2)
                }
            }
            "abs" => arg(0).abs(),
            "at2" => from_angle(arg(1).atan2(arg(0))),
            "cat2" => arg(0) * arg(2).atan2(arg(1)).cos(),
            "sat2" => arg(0) * arg(2).atan2(arg(1)).sin(),
            "cos" => arg(0) * angle(arg(1)).cos(),
            "sin" => arg(0) * angle(arg(1)).sin(),
            "tan" => arg(0) * angle(arg(1)).tan(),
            "max" => arg(0).max(arg(1)),
            "min" => arg(0).min(arg(1)),
            "mod" => (arg(0) * arg(0) + arg(1) * arg(1) + arg(2) * arg(2)).sqrt(),
            "pin" => {
                if arg(1) < arg(0) {
                    arg(0)
                } else if arg(1) > arg(2) {
                    arg(2)
                } else {
                    arg(1)
                }
            }
            "sqrt" => arg(0).max(0.0).sqrt(),
            _ => 0.0,
        }
    }

    fn define(&mut self, xml: &Xml, list: Option<NodeId>) {
        let Some(list) = list else { return };
        for gd in xml.children(list) {
            let (Some(name), Some(formula)) = (
                xml.attr(gd, Ns::None, "name"),
                xml.attr(gd, Ns::None, "fmla"),
            ) else {
                continue;
            };
            let value = self.eval(&formula);
            self.values.insert(name.into_owned(), value);
        }
    }
}

fn child_a(xml: &Xml, node: NodeId, local: &str) -> Option<NodeId> {
    xml.children(node).find(|&child| xml.local(child) == local)
}

fn evaluate(xml: &Xml, node: NodeId, w: f32, h: f32, adjust: &[(String, f64)]) -> Geometry {
    let (w, h) = (f64::from(w.max(0.0)), f64::from(h.max(0.0)));
    let mut guides = Guides::new(w, h);
    guides.define(xml, child_a(xml, node, "avLst"));
    for (name, value) in adjust {
        guides.values.insert(name.clone(), *value);
    }
    guides.define(xml, child_a(xml, node, "gdLst"));
    let text = child_a(xml, node, "rect").map_or([0.0, 0.0, w as f32, h as f32], |rect| {
        let side = |name: &str, default: f64| {
            xml.attr(rect, Ns::None, name)
                .map_or(default, |token| guides.get(&token))
        };
        let (l, t, r, b) = (side("l", 0.0), side("t", 0.0), side("r", w), side("b", h));
        [
            l as f32,
            t as f32,
            (r - l).max(0.0) as f32,
            (b - t).max(0.0) as f32,
        ]
    });
    let mut paths = Vec::new();
    if let Some(list) = child_a(xml, node, "pathLst") {
        for path_node in xml.children(list) {
            if xml.local(path_node) != "path" {
                continue;
            }
            paths.push(path(xml, path_node, &guides, w, h));
        }
    }
    Geometry { paths, text }
}

fn path(xml: &Xml, node: NodeId, guides: &Guides, w: f64, h: f64) -> GeoPath {
    let number = |name: &str| {
        xml.attr(node, Ns::None, name)
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| *value > 0.0)
    };
    // Path coordinates span the path's own width and height when it gives them.
    let sx = number("w").map_or(1.0, |pw| w / pw);
    let sy = number("h").map_or(1.0, |ph| h / ph);
    let fill = match xml.attr(node, Ns::None, "fill").as_deref() {
        Some("none") => FillMode::None,
        Some("darken") => FillMode::Darken,
        Some("darkenLess") => FillMode::DarkenLess,
        Some("lighten") => FillMode::Lighten,
        Some("lightenLess") => FillMode::LightenLess,
        _ => FillMode::Normal,
    };
    let stroke = !matches!(
        xml.attr(node, Ns::None, "stroke").as_deref(),
        Some("0" | "false")
    );
    let point = |pt: NodeId| -> (f32, f32) {
        let x = xml
            .attr(pt, Ns::None, "x")
            .map_or(0.0, |token| guides.get(&token));
        let y = xml
            .attr(pt, Ns::None, "y")
            .map_or(0.0, |token| guides.get(&token));
        ((x * sx) as f32, (y * sy) as f32)
    };
    let mut out = Path::new();
    for command in xml.children(node) {
        let points: Vec<(f32, f32)> = xml
            .children(command)
            .filter(|&pt| xml.local(pt) == "pt")
            .map(point)
            .collect();
        match xml.local(command) {
            "moveTo" => {
                if let Some(&(x, y)) = points.first() {
                    out.move_to(x, y);
                }
            }
            "lnTo" => {
                if let Some(&(x, y)) = points.first() {
                    out.line_to(x, y);
                }
            }
            "quadBezTo" => {
                if let [(qx, qy), (x, y), ..] = points[..] {
                    out.quad_to(qx, qy, x, y);
                }
            }
            "cubicBezTo" => {
                if let [(x1, y1), (x2, y2), (x, y), ..] = points[..] {
                    out.cubic_to(x1, y1, x2, y2, x, y);
                }
            }
            "arcTo" => {
                let value = |name: &str| {
                    xml.attr(command, Ns::None, name)
                        .map_or(0.0, |token| guides.get(&token))
                };
                let rx = value("wR") * sx;
                let ry = value("hR") * sy;
                let start = value("stAng") / 60000.0;
                let sweep = value("swAng") / 60000.0;
                if out.current().is_none() {
                    out.move_to(0.0, 0.0);
                }
                out.arc_to(rx as f32, ry as f32, start as f32, sweep as f32);
            }
            "close" => out.close(),
            _ => {}
        }
    }
    GeoPath {
        path: out,
        fill,
        stroke,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_preset_evaluates_to_paths() {
        let (xml, names) = PRESET_SHAPES.as_ref().expect("bundled presets parse");
        assert!(names.len() > 180, "{} presets", names.len());
        for (name, &node) in names {
            let geometry = evaluate(xml, node, 100.0, 50.0, &[]);
            for path in &geometry.paths {
                for op in &path.path.ops {
                    let finite = match *op {
                        pdf_compose::print::PathOp::Move(x, y)
                        | pdf_compose::print::PathOp::Line(x, y) => x.is_finite() && y.is_finite(),
                        pdf_compose::print::PathOp::Cubic(a, b, c, d, e, f) => {
                            [a, b, c, d, e, f].iter().all(|v| v.is_finite())
                        }
                        pdf_compose::print::PathOp::Close => true,
                    };
                    assert!(finite, "{name}: {op:?}");
                }
            }
        }
    }

    #[test]
    fn a_rounded_rectangle_stays_inside_its_box() {
        let geometry = preset("roundRect", 200.0, 100.0, &[]).expect("roundRect");
        let bounds = geometry.paths[0].path.bounds().expect("bounds");
        assert!(bounds[0] >= -0.01 && bounds[1] >= -0.01, "{bounds:?}");
        assert!(
            (bounds[2] - 200.0).abs() < 0.5 && (bounds[3] - 100.0).abs() < 0.5,
            "{bounds:?}"
        );
    }
}
