//! OpenDocument drawing objects in DrawingML: shape geometry, fills, lines, and text
//! bodies, shared by the text and presentation readers.

use crate::edit::{escape, escape_attr};
use crate::report::Warnings;
use crate::xml::{NodeId, Ns, Xml};

use super::{Props, Styles, color, length};

pub const EMU_PER_PT: f32 = 12700.0;

pub fn emu(points: f32) -> i64 {
    (points * EMU_PER_PT).round() as i64
}

/// A frame or shape's box in points: x, y, width, height.
pub fn frame_box(xml: &Xml, node: NodeId) -> [f32; 4] {
    let get = |name: &str| {
        xml.attr(node, Ns::Svg, name)
            .and_then(|v| length(&v))
            .unwrap_or(0.0)
    };
    [get("x"), get("y"), get("width"), get("height")]
}

/// The rotation `draw:transform` gives, in degrees clockwise, and the offset it moves the
/// shape by.
pub fn transform(xml: &Xml, node: NodeId) -> Option<(f32, f32, f32)> {
    let text = xml.attr(node, Ns::Draw, "transform")?;
    let mut rotation = 0.0;
    let (mut tx, mut ty) = (0.0, 0.0);
    for part in text.split(')') {
        let Some((name, args)) = part.split_once('(') else {
            continue;
        };
        let values: Vec<&str> = args.split([' ', ',']).filter(|s| !s.is_empty()).collect();
        match name.trim() {
            // OpenDocument turns counter-clockwise, in radians.
            "rotate" => rotation = -values.first()?.parse::<f32>().ok()?.to_degrees(),
            "translate" => {
                tx = values.first().and_then(|v| length(v)).unwrap_or(0.0);
                ty = values.get(1).and_then(|v| length(v)).unwrap_or(0.0);
            }
            _ => {}
        }
    }
    Some((rotation, tx, ty))
}

/// The DrawingML preset for an OpenDocument shape.
pub fn preset(xml: &Xml, node: NodeId, warnings: &mut Warnings) -> String {
    match xml.local(node) {
        "rect" => {
            if xml.attr(node, Ns::Draw, "corner-radius").is_some() {
                "roundRect".into()
            } else {
                "rect".into()
            }
        }
        "ellipse" | "circle" => "ellipse".into(),
        "line" => "line".into(),
        "custom-shape" => {
            let kind = xml
                .child(node, Ns::Draw, "enhanced-geometry")
                .and_then(|g| xml.attr(g, Ns::Draw, "type"))
                .map_or_else(|| "rectangle".to_owned(), |t| t.into_owned());
            if let Some(name) = kind.strip_prefix("ooxml-") {
                return name.to_owned();
            }
            let known = match kind.as_str() {
                "rectangle" | "frame" | "flowchart-process" => "rect",
                "round-rectangle" => "roundRect",
                "ellipse" | "circle" | "flowchart-connector" => "ellipse",
                "isosceles-triangle" => "triangle",
                "right-triangle" => "rtTriangle",
                "trapezoid" => "trapezoid",
                "diamond" | "flowchart-decision" => "diamond",
                "hexagon" => "hexagon",
                "octagon" => "octagon",
                "parallelogram" | "flowchart-data" => "parallelogram",
                "pentagon" => "pentagon",
                "cross" => "plus",
                "can" | "flowchart-magnetic-disk" => "can",
                "cube" => "cube",
                "paper" => "foldedCorner",
                "smiley" => "smileyFace",
                "sun" => "sun",
                "moon" => "moon",
                "heart" => "heart",
                "lightning" => "lightningBolt",
                "right-arrow" => "rightArrow",
                "left-arrow" => "leftArrow",
                "up-arrow" => "upArrow",
                "down-arrow" => "downArrow",
                "left-right-arrow" => "leftRightArrow",
                "up-down-arrow" => "upDownArrow",
                "chevron" => "chevron",
                "pentagon-right" => "homePlate",
                "star4" => "star4",
                "star5" => "star5",
                "star6" => "star6",
                "star8" => "star8",
                "star12" => "star12",
                "star24" => "star24",
                "ring" => "donut",
                "block-arc" => "blockArc",
                "flowchart-terminator" => "flowChartTerminator",
                "flowchart-document" => "flowChartDocument",
                "flowchart-predefined-process" => "flowChartPredefinedProcess",
                "flowchart-alternate-process" => "flowChartAlternateProcess",
                "cloud" => "cloud",
                "rectangular-callout" => "wedgeRectCallout",
                "round-rectangular-callout" => "wedgeRoundRectCallout",
                "round-callout" => "wedgeEllipseCallout",
                "left-bracket" => "leftBracket",
                "right-bracket" => "rightBracket",
                "left-brace" => "leftBrace",
                "right-brace" => "rightBrace",
                "quad-bevel" => "bevel",
                "horizontal-scroll" => "horizontalScroll",
                "vertical-scroll" => "verticalScroll",
                "forbidden" => "noSmoking",
                "bracket-pair" => "bracketPair",
                "brace-pair" => "bracePair",
                "cloud-callout" => "cloudCallout",
                "circular-arrow" => "circularArrow",
                "octagon-bevel" => "plaque",
                "flowchart-manual-input" => "flowChartManualInput",
                "flowchart-manual-operation" => "flowChartManualOperation",
                "flowchart-preparation" => "flowChartPreparation",
                "flowchart-card" => "flowChartPunchedCard",
                "flowchart-punched-tape" => "flowChartPunchedTape",
                "flowchart-summing-junction" => "flowChartSummingJunction",
                "flowchart-or" => "flowChartOr",
                "flowchart-collate" => "flowChartCollate",
                "flowchart-sort" => "flowChartSort",
                "flowchart-extract" => "flowChartExtract",
                "flowchart-merge" => "flowChartMerge",
                "flowchart-stored-data" => "flowChartOnlineStorage",
                "flowchart-delay" => "flowChartDelay",
                "flowchart-sequential-access" => "flowChartMagneticTape",
                "flowchart-direct-access-storage" => "flowChartMagneticDrum",
                "flowchart-display" => "flowChartDisplay",
                "flowchart-internal-storage" => "flowChartInternalStorage",
                "flowchart-multidocument" => "flowChartMultidocument",
                "flowchart-off-page-connector" => "flowChartOffpageConnector",
                "mso-spt21" => "plaque",
                "left-right-arrow-callout" => "leftRightArrowCallout",
                "right-arrow-callout" => "rightArrowCallout",
                "left-arrow-callout" => "leftArrowCallout",
                "up-arrow-callout" => "upArrowCallout",
                "down-arrow-callout" => "downArrowCallout",
                "up-down-arrow-callout" => "upDownArrowCallout",
                "quad-arrow" => "quadArrow",
                "quad-arrow-callout" => "quadArrowCallout",
                "striped-right-arrow" => "stripedRightArrow",
                "notched-right-arrow" => "notchedRightArrow",
                "circular-arrow-left" => "leftCircularArrow",
                "split-arrow" => "leftRightArrow",
                "mso-spt89" => "leftUpArrow",
                "mso-spt100" | "non-primitive" => "rect",
                other => {
                    warnings.note(&format!("shape type {other} is drawn as a rectangle"));
                    "rect"
                }
            };
            known.to_owned()
        }
        _ => "rect".into(),
    }
}

/// Custom geometry for a polygon, polyline, or path, in a box `w` by `h` points.
pub fn custom_geometry(xml: &Xml, node: NodeId, w: f32, h: f32) -> Option<String> {
    let view: Vec<f32> = xml
        .attr(node, Ns::Svg, "viewBox")
        .map(|v| {
            v.split_whitespace()
                .filter_map(|n| n.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let (vx, vy, vw, vh) = match view.as_slice() {
        [x, y, w, h] if *w > 0.0 && *h > 0.0 => (*x, *y, *w, *h),
        _ => (0.0, 0.0, w.max(1.0), h.max(1.0)),
    };
    let (pw, ph) = (emu(w).max(1), emu(h).max(1));
    let map = |x: f32, y: f32| {
        (
            (((x - vx) / vw) * pw as f32).round() as i64,
            (((y - vy) / vh) * ph as f32).round() as i64,
        )
    };
    let mut path = String::new();
    match xml.local(node) {
        "polygon" | "polyline" => {
            let points = xml.attr(node, Ns::Draw, "points")?;
            let numbers: Vec<f32> = points
                .split([' ', ','])
                .filter_map(|n| n.parse().ok())
                .collect();
            for (index, pair) in numbers.as_chunks::<2>().0.iter().enumerate() {
                let (x, y) = map(pair[0], pair[1]);
                let verb = if index == 0 { "moveTo" } else { "lnTo" };
                path.push_str(&format!("<a:{verb}><a:pt x=\"{x}\" y=\"{y}\"/></a:{verb}>"));
            }
            if xml.local(node) == "polygon" {
                path.push_str("<a:close/>");
            }
        }
        "path" => {
            let d = xml.attr(node, Ns::Svg, "d")?;
            path = svg_path(&d, &map)?;
        }
        _ => return None,
    }
    let fill = if xml.local(node) == "polyline" {
        " fill=\"none\""
    } else {
        ""
    };
    Some(format!(
        "<a:custGeom><a:avLst/><a:gdLst/><a:ahLst/><a:cxnLst/><a:rect l=\"0\" t=\"0\" r=\"r\" b=\"b\"/><a:pathLst><a:path w=\"{pw}\" h=\"{ph}\"{fill}>{path}</a:path></a:pathLst></a:custGeom>"
    ))
}

/// An SVG path's absolute and relative moves, lines, curves, and closes as DrawingML.
fn svg_path(d: &str, map: &dyn Fn(f32, f32) -> (i64, i64)) -> Option<String> {
    let mut tokens = Vec::new();
    let mut number = String::new();
    for ch in d.chars() {
        if ch.is_ascii_alphabetic() && ch != 'e' && ch != 'E' {
            if !number.is_empty() {
                tokens.push(std::mem::take(&mut number));
            }
            tokens.push(ch.to_string());
        } else if ch == ','
            || ch.is_whitespace()
            || (ch == '-' && !number.is_empty() && !number.ends_with(['e', 'E']))
        {
            if !number.is_empty() {
                tokens.push(std::mem::take(&mut number));
            }
            if ch == '-' {
                number.push(ch);
            }
        } else {
            number.push(ch);
        }
    }
    if !number.is_empty() {
        tokens.push(number);
    }
    let mut out = String::new();
    let (mut x, mut y) = (0.0f32, 0.0f32);
    let mut command = 'M';
    let mut index = 0;
    let take = |index: &mut usize| -> Option<f32> {
        let value = tokens.get(*index)?.parse().ok();
        *index += 1;
        value
    };
    while index < tokens.len() {
        if let Some(c) = tokens[index]
            .chars()
            .next()
            .filter(|c| c.is_ascii_alphabetic())
        {
            command = c;
            index += 1;
            if matches!(command, 'Z' | 'z') {
                out.push_str("<a:close/>");
                continue;
            }
        }
        let relative = command.is_ascii_lowercase();
        let (bx, by) = if relative { (x, y) } else { (0.0, 0.0) };
        let point = |x: f32, y: f32| {
            let (px, py) = map(x, y);
            format!("<a:pt x=\"{px}\" y=\"{py}\"/>")
        };
        match command.to_ascii_uppercase() {
            'M' | 'L' => {
                let (nx, ny) = (take(&mut index)? + bx, take(&mut index)? + by);
                let verb = if command.eq_ignore_ascii_case(&'M') {
                    "moveTo"
                } else {
                    "lnTo"
                };
                out.push_str(&format!("<a:{verb}>{}</a:{verb}>", point(nx, ny)));
                (x, y) = (nx, ny);
                // Pairs after a move are lines.
                if command.eq_ignore_ascii_case(&'M') {
                    command = if relative { 'l' } else { 'L' };
                }
            }
            'H' => {
                let nx = take(&mut index)? + bx;
                out.push_str(&format!("<a:lnTo>{}</a:lnTo>", point(nx, y)));
                x = nx;
            }
            'V' => {
                let ny = take(&mut index)? + by;
                out.push_str(&format!("<a:lnTo>{}</a:lnTo>", point(x, ny)));
                y = ny;
            }
            'C' => {
                let mut points = String::new();
                let mut last = (x, y);
                for _ in 0..3 {
                    let (px, py) = (take(&mut index)? + bx, take(&mut index)? + by);
                    points.push_str(&point(px, py));
                    last = (px, py);
                }
                out.push_str(&format!("<a:cubicBezTo>{points}</a:cubicBezTo>"));
                (x, y) = last;
            }
            'Q' => {
                let (cx, cy) = (take(&mut index)? + bx, take(&mut index)? + by);
                let (px, py) = (take(&mut index)? + bx, take(&mut index)? + by);
                out.push_str(&format!(
                    "<a:quadBezTo>{}{}</a:quadBezTo>",
                    point(cx, cy),
                    point(px, py)
                ));
                (x, y) = (px, py);
            }
            _ => {
                // Arcs and the rest: a straight line to their end point.
                let count = match command.to_ascii_uppercase() {
                    'A' => 7,
                    'S' | 'T' => 4,
                    _ => return None,
                };
                let mut values = Vec::new();
                for _ in 0..count {
                    values.push(take(&mut index)?);
                }
                let (nx, ny) = (values[count - 2] + bx, values[count - 1] + by);
                out.push_str(&format!("<a:lnTo>{}</a:lnTo>", point(nx, ny)));
                (x, y) = (nx, ny);
            }
        }
    }
    Some(out)
}

/// A colour with the opacity a percentage gives, as DrawingML.
fn solid(hex: &str, opacity: Option<f32>) -> String {
    match opacity {
        Some(o) if o < 100.0 => format!(
            "<a:srgbClr val=\"{hex}\"><a:alpha val=\"{}\"/></a:srgbClr>",
            (o * 1000.0).round() as i64
        ),
        _ => format!("<a:srgbClr val=\"{hex}\"/>"),
    }
}

fn percent(text: &str) -> Option<f32> {
    text.trim().strip_suffix('%')?.trim().parse().ok()
}

/// The fill of graphic properties as DrawingML; `picture` turns a package picture into a
/// relationship id.
pub fn fill(
    styles: &Styles,
    props: &Props,
    picture: &mut dyn FnMut(&str) -> Option<String>,
) -> String {
    let get = |ns: Ns, name: &str| props.get(&(ns, name.to_owned())).map(String::as_str);
    let opacity = get(Ns::Draw, "opacity").and_then(percent);
    match get(Ns::Draw, "fill").unwrap_or("none") {
        "solid" => {
            let hex = get(Ns::Draw, "fill-color")
                .and_then(color)
                .unwrap_or_else(|| "729FCF".into());
            format!("<a:solidFill>{}</a:solidFill>", solid(&hex, opacity))
        }
        "gradient" => {
            let Some(gradient) =
                get(Ns::Draw, "fill-gradient-name").and_then(|n| styles.gradients.get(n))
            else {
                return "<a:noFill/>".into();
            };
            let g = |name: &str| {
                gradient
                    .get(&(Ns::Draw, name.to_owned()))
                    .map(String::as_str)
            };
            let start = g("start-color")
                .and_then(color)
                .unwrap_or_else(|| "000000".into());
            let end = g("end-color")
                .and_then(color)
                .unwrap_or_else(|| "FFFFFF".into());
            let angle = g("angle")
                .map(|a| match a.strip_suffix("deg") {
                    Some(deg) => deg.trim().parse::<f32>().unwrap_or(0.0),
                    None => a.trim().parse::<f32>().map(|t| t / 10.0).unwrap_or(0.0),
                })
                .unwrap_or(0.0);
            // OpenDocument's angle turns counter-clockwise from top to bottom; DrawingML's
            // clockwise from left to right.
            let ang = ((90.0 - angle).rem_euclid(360.0) * 60000.0).round() as i64;
            let stop =
                |pos: u32, hex: &str| format!("<a:gs pos=\"{pos}\">{}</a:gs>", solid(hex, opacity));
            match g("style").unwrap_or("linear") {
                "axial" => format!(
                    "<a:gradFill rotWithShape=\"1\"><a:gsLst>{}{}{}</a:gsLst><a:lin ang=\"{ang}\" scaled=\"0\"/></a:gradFill>",
                    stop(0, &end),
                    stop(50000, &start),
                    stop(100000, &end)
                ),
                "radial" | "ellipsoid" | "square" | "rectangular" => format!(
                    "<a:gradFill rotWithShape=\"1\"><a:gsLst>{}{}</a:gsLst><a:path path=\"circle\"><a:fillToRect l=\"50000\" t=\"50000\" r=\"50000\" b=\"50000\"/></a:path></a:gradFill>",
                    stop(0, &end),
                    stop(100000, &start)
                ),
                _ => format!(
                    "<a:gradFill rotWithShape=\"1\"><a:gsLst>{}{}</a:gsLst><a:lin ang=\"{ang}\" scaled=\"0\"/></a:gradFill>",
                    stop(0, &start),
                    stop(100000, &end)
                ),
            }
        }
        "bitmap" => {
            let rid = get(Ns::Draw, "fill-image-name")
                .and_then(|n| styles.fill_images.get(n))
                .and_then(|href| picture(href));
            match rid {
                Some(rid) => format!(
                    "<a:blipFill><a:blip r:embed=\"{rid}\"/><a:stretch><a:fillRect/></a:stretch></a:blipFill>"
                ),
                None => "<a:noFill/>".into(),
            }
        }
        "hatch" => {
            let hex = get(Ns::Draw, "fill-color")
                .and_then(color)
                .unwrap_or_else(|| "FFFFFF".into());
            format!("<a:solidFill>{}</a:solidFill>", solid(&hex, opacity))
        }
        _ => "<a:noFill/>".into(),
    }
}

/// The outline of graphic properties as DrawingML.
pub fn line(props: &Props) -> String {
    let get = |ns: Ns, name: &str| props.get(&(ns, name.to_owned())).map(String::as_str);
    let stroke = get(Ns::Draw, "stroke").unwrap_or("none");
    if stroke == "none" {
        return "<a:ln><a:noFill/></a:ln>".into();
    }
    let width = get(Ns::Svg, "stroke-width").and_then(length).unwrap_or(0.0);
    let w = if width > 0.0 { emu(width) } else { 9525 };
    let hex = get(Ns::Svg, "stroke-color")
        .and_then(color)
        .unwrap_or_else(|| "3465A4".into());
    let opacity = get(Ns::Svg, "stroke-opacity").and_then(percent);
    let dash = if stroke == "dash" {
        "<a:prstDash val=\"dash\"/>"
    } else {
        ""
    };
    let head = if get(Ns::Draw, "marker-start").is_some_and(|m| !m.is_empty()) {
        "<a:headEnd type=\"triangle\"/>"
    } else {
        ""
    };
    let tail = if get(Ns::Draw, "marker-end").is_some_and(|m| !m.is_empty()) {
        "<a:tailEnd type=\"triangle\"/>"
    } else {
        ""
    };
    format!(
        "<a:ln w=\"{w}\"><a:solidFill>{}</a:solidFill>{dash}{head}{tail}</a:ln>",
        solid(&hex, opacity)
    )
}

/// A shape's box, in EMU from its container's origin, and its rotation in degrees.
pub struct Placement {
    pub at: [f32; 4],
    pub rotation: f32,
}

/// Shape properties: the box, its geometry, fill, and outline.
pub fn shape_properties(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    graphic: &Props,
    placement: Placement,
    warnings: &mut Warnings,
    picture: &mut dyn FnMut(&str) -> Option<String>,
) -> String {
    let Placement {
        at: [x, y, w, h],
        rotation,
    } = placement;
    let rot = if rotation != 0.0 {
        format!(
            " rot=\"{}\"",
            (rotation.rem_euclid(360.0) * 60000.0).round() as i64
        )
    } else {
        String::new()
    };
    let geometry = custom_geometry(xml, node, w, h).unwrap_or_else(|| {
        format!(
            "<a:prstGeom prst=\"{}\"><a:avLst/></a:prstGeom>",
            preset(xml, node, warnings)
        )
    });
    let fill = if xml.local(node) == "line" || xml.local(node) == "polyline" {
        "<a:noFill/>".to_owned()
    } else {
        fill(styles, graphic, picture)
    };
    format!(
        "<a:xfrm{rot}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>{geometry}{fill}{}",
        emu(x),
        emu(y),
        emu(w).max(0),
        emu(h).max(0),
        line(graphic)
    )
}

/// DrawingML run properties for OpenDocument text properties.
pub fn run_properties(styles: &Styles, text: &Props) -> String {
    text_properties(styles, text, "rPr")
}

/// DrawingML text properties as the element `element` (`rPr`, `endParaRPr`).
pub fn text_properties(styles: &Styles, text: &Props, element: &str) -> String {
    let get = |ns: Ns, name: &str| text.get(&(ns, name.to_owned())).map(String::as_str);
    let mut attrs = String::from(" lang=\"en-US\"");
    if let Some(size) = get(Ns::Fo, "font-size").and_then(length) {
        attrs.push_str(&format!(" sz=\"{}\"", (size * 100.0).round() as i64));
    }
    if get(Ns::Fo, "font-weight").is_some_and(bold) {
        attrs.push_str(" b=\"1\"");
    }
    if get(Ns::Fo, "font-style").is_some_and(|s| s == "italic" || s == "oblique") {
        attrs.push_str(" i=\"1\"");
    }
    if get(Ns::Style, "text-underline-style").is_some_and(|s| s != "none") {
        attrs.push_str(" u=\"sng\"");
    }
    if get(Ns::Style, "text-line-through-style").is_some_and(|s| s != "none") {
        attrs.push_str(" strike=\"sngStrike\"");
    }
    if let Some(position) = get(Ns::Style, "text-position") {
        let first = position.split_whitespace().next().unwrap_or("");
        let shift = match first {
            "super" => 30.0,
            "sub" => -25.0,
            other => percent(other).unwrap_or(0.0),
        };
        if shift != 0.0 {
            attrs.push_str(&format!(
                " baseline=\"{}\"",
                (shift * 1000.0).round() as i64
            ));
        }
    }
    let mut children = String::new();
    if let Some(hex) = get(Ns::Fo, "color").and_then(color) {
        children.push_str(&format!(
            "<a:solidFill><a:srgbClr val=\"{hex}\"/></a:solidFill>"
        ));
    }
    if let Some(hex) = get(Ns::Fo, "background-color").and_then(color) {
        children.push_str(&format!(
            "<a:highlight><a:srgbClr val=\"{hex}\"/></a:highlight>"
        ));
    }
    let font = get(Ns::Style, "font-name")
        .map(|n| styles.font(n))
        .or_else(|| get(Ns::Fo, "font-family").map(|f| f.trim_matches(['\'', '"']).to_owned()));
    if let Some(font) = font {
        children.push_str(&format!("<a:latin typeface=\"{}\"/>", escape_attr(&font)));
    }
    format!("<a:{element}{attrs}>{children}</a:{element}>")
}

pub fn bold(weight: &str) -> bool {
    weight == "bold" || weight.parse::<u32>().is_ok_and(|w| w >= 600)
}

/// DrawingML paragraph properties for OpenDocument paragraph properties.
pub fn paragraph_properties(paragraph: &Props, level: usize, bullet: Option<&str>) -> String {
    let get = |ns: Ns, name: &str| paragraph.get(&(ns, name.to_owned())).map(String::as_str);
    let mut attrs = String::new();
    if level > 0 {
        attrs.push_str(&format!(" lvl=\"{}\"", level.min(8)));
    }
    if let Some(align) = get(Ns::Fo, "text-align") {
        let algn = match align {
            "center" => "ctr",
            "end" | "right" => "r",
            "justify" => "just",
            _ => "l",
        };
        attrs.push_str(&format!(" algn=\"{algn}\""));
    }
    if let Some(left) = get(Ns::Fo, "margin-left").and_then(length) {
        attrs.push_str(&format!(" marL=\"{}\"", emu(left)));
    }
    if let Some(indent) = get(Ns::Fo, "text-indent").and_then(length) {
        attrs.push_str(&format!(" indent=\"{}\"", emu(indent)));
    }
    let mut children = String::new();
    match get(Ns::Fo, "line-height") {
        Some(value) if value.ends_with('%') => {
            if let Some(p) = percent(value) {
                children.push_str(&format!(
                    "<a:lnSpc><a:spcPct val=\"{}\"/></a:lnSpc>",
                    (p * 1000.0).round() as i64
                ));
            }
        }
        Some(value) => {
            if let Some(pt) = length(value) {
                children.push_str(&format!(
                    "<a:lnSpc><a:spcPts val=\"{}\"/></a:lnSpc>",
                    (pt * 100.0).round() as i64
                ));
            }
        }
        None => {}
    }
    for (name, element) in [("margin-top", "spcBef"), ("margin-bottom", "spcAft")] {
        if let Some(pt) = get(Ns::Fo, name).and_then(length) {
            children.push_str(&format!(
                "<a:{element}><a:spcPts val=\"{}\"/></a:{element}>",
                (pt * 100.0).round() as i64
            ));
        }
    }
    match bullet {
        Some("") => children.push_str("<a:buNone/>"),
        Some(text) => children.push_str(&format!("<a:buChar char=\"{}\"/>", escape_attr(text))),
        None => {}
    }
    format!("<a:pPr{attrs}>{children}</a:pPr>")
}

/// The text of an OpenDocument paragraph's runs as DrawingML runs: spans, spaces, tabs,
/// line breaks, links, and fields.
pub fn runs(
    styles: &Styles,
    xml: &Xml,
    node: NodeId,
    base: &Props,
    out: &mut String,
    space: &mut bool,
) {
    for child in xml.nodes(node) {
        if !xml.is_element(child) {
            if let Some(text) = xml.node_text(child) {
                let collapsed = collapse(&text, space);
                if !collapsed.is_empty() {
                    out.push_str(&format!(
                        "<a:r>{}<a:t>{}</a:t></a:r>",
                        run_properties(styles, base),
                        escape(&collapsed)
                    ));
                }
            }
            continue;
        }
        match (xml.ns(child), xml.local(child)) {
            (Ns::Text, "span") | (Ns::Text, "a") => {
                let mut props = base.clone();
                if let Some(name) = xml.attr(child, Ns::Text, "style-name") {
                    super::merge(&mut props, &styles.resolved("text", &name).text);
                }
                runs(styles, xml, child, &props, out, space);
            }
            (Ns::Text, "s") => {
                let count = xml
                    .attr(child, Ns::Text, "c")
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(1);
                out.push_str(&format!(
                    "<a:r>{}<a:t>{}</a:t></a:r>",
                    run_properties(styles, base),
                    " ".repeat(count)
                ));
                *space = true;
            }
            (Ns::Text, "tab") => {
                out.push_str(&format!(
                    "<a:r>{}<a:t>\t</a:t></a:r>",
                    run_properties(styles, base)
                ));
                *space = false;
            }
            (Ns::Text, "line-break") => {
                out.push_str(&format!("<a:br>{}</a:br>", run_properties(styles, base)));
                *space = true;
            }
            (Ns::Text, "page-number") => {
                out.push_str(&format!(
                    "<a:fld id=\"{{B6F15528-21DE-4FAA-801E-634DDDAF4B2B}}\" type=\"slidenum\">{}<a:t>{}</a:t></a:fld>",
                    run_properties(styles, base),
                    escape(&xml.text(child))
                ));
            }
            (Ns::Office, "annotation") | (Ns::Office, "annotation-end") => {}
            _ => runs(styles, xml, child, base, out, space),
        }
    }
}

/// OpenDocument white space: runs of spaces, tabs, and line breaks read as one space;
/// `space` says whether the text before ended in one.
pub fn collapse(text: &str, space: &mut bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, ' ' | '\t' | '\n' | '\r') {
            if !*space {
                out.push(' ');
                *space = true;
            }
        } else {
            out.push(ch);
            *space = false;
        }
    }
    out
}
