//! SpreadsheetML styles (`styles.xml`): number formats, fonts, fills, borders, the cell
//! formats that combine them, and the differential formats conditional formats apply.

use std::collections::HashMap;

use pdf_compose::print::Color;

use crate::theme::{self, Theme};
use crate::xml::{NodeId, Ns, Xml};

/// A colour as a cell format names it.
pub fn color(xml: &Xml, node: NodeId, theme: &Theme, palette: &[Color]) -> Option<Color> {
    let attr = |name: &str| xml.attr(node, Ns::None, name);
    if attr("auto").is_some_and(|v| v == "1" || v == "true") {
        return None;
    }
    let base = if let Some(rgb) = attr("rgb") {
        // ARGB: Excel writes the alpha byte but draws every colour opaque.
        let hex = rgb.trim();
        theme::hex_color(if hex.len() == 8 { &hex[2..] } else { hex })?
    } else if let Some(index) = attr("theme").and_then(|t| t.parse::<usize>().ok()) {
        // Spreadsheets number the first two pairs of the scheme light first.
        let name = match index {
            0 => "lt1",
            1 => "dk1",
            2 => "lt2",
            3 => "dk2",
            4 => "accent1",
            5 => "accent2",
            6 => "accent3",
            7 => "accent4",
            8 => "accent5",
            9 => "accent6",
            10 => "hlink",
            11 => "folHlink",
            _ => return None,
        };
        theme.colors.get(name).copied()?
    } else {
        let index = attr("indexed").and_then(|i| i.parse::<usize>().ok())?;
        if index == 64 {
            return None;
        }
        palette
            .get(index)
            .copied()
            .or_else(|| theme::indexed_color(index))?
    };
    let tint = attr("tint")
        .and_then(|t| t.parse::<f32>().ok())
        .unwrap_or(0.0);
    Some(apply_tint(base, tint))
}

/// A spreadsheet tint: luminance toward black (negative) or white (positive).
pub fn apply_tint(color: Color, tint: f32) -> Color {
    if tint == 0.0 {
        return color;
    }
    let (h, s, l) = theme::to_hsl(color);
    let l = if tint < 0.0 {
        l * (1.0 + tint)
    } else {
        l * (1.0 - tint) + tint
    };
    theme::from_hsl(h, s, l.clamp(0.0, 1.0))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Font {
    pub name: Option<String>,
    /// Points.
    pub size: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    pub color: Option<Color>,
    /// `superscript` or `subscript`.
    pub vertical: Option<String>,
}

impl Font {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme, palette: &[Color]) -> Font {
        let mut font = Font::default();
        for child in xml.children(node) {
            let val = || xml.attr(child, Ns::None, "val");
            let flag = || !val().is_some_and(|v| v == "0" || v == "false");
            match xml.local(child) {
                "name" | "rFont" => font.name = val().map(|v| v.into_owned()),
                "sz" => font.size = val().and_then(|v| v.parse().ok()),
                "b" => font.bold = Some(flag()),
                "i" => font.italic = Some(flag()),
                "u" => font.underline = Some(!val().is_some_and(|v| v == "none")),
                "strike" => font.strike = Some(flag()),
                "color" => font.color = color(xml, child, theme, palette),
                "vertAlign" => font.vertical = val().map(|v| v.into_owned()),
                _ => {}
            }
        }
        font
    }

    pub fn merge(&mut self, other: &Font) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() { self.$field = other.$field.clone(); })*
            };
        }
        take!(name, size, bold, italic, underline, strike, color, vertical);
    }
}

/// A cell fill drawn as one colour: solid patterns as their colour, other patterns and
/// gradients as a blend.
pub fn fill(
    xml: &Xml,
    node: NodeId,
    theme: &Theme,
    palette: &[Color],
    differential: bool,
) -> Option<Color> {
    if let Some(pattern) = xml.child(node, Ns::X, "patternFill") {
        let kind = xml
            .attr(pattern, Ns::None, "patternType")
            .map(|v| v.into_owned());
        let fg = xml
            .child(pattern, Ns::X, "fgColor")
            .and_then(|c| color(xml, c, theme, palette));
        let bg = xml
            .child(pattern, Ns::X, "bgColor")
            .and_then(|c| color(xml, c, theme, palette));
        return match kind.as_deref() {
            Some("none") => None,
            // A differential solid fill gives its colour as the background.
            Some("solid") | None if differential => bg.or(fg),
            Some("solid") => fg.or(bg),
            None => None,
            Some(other) => {
                let share = match other {
                    "darkGray" => 0.75,
                    "mediumGray" => 0.5,
                    "lightGray" => 0.25,
                    "gray125" => 0.125,
                    "gray0625" => 0.0625,
                    _ => 0.5,
                };
                let front = fg.unwrap_or(Color::BLACK);
                let back = bg.unwrap_or(Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                });
                Some(Color {
                    r: front.r * share + back.r * (1.0 - share),
                    g: front.g * share + back.g * (1.0 - share),
                    b: front.b * share + back.b * (1.0 - share),
                    a: 1.0,
                })
            }
        };
    }
    if let Some(gradient) = xml.child(node, Ns::X, "gradientFill") {
        let stops: Vec<Color> = xml
            .children(gradient)
            .filter_map(|stop| xml.child(stop, Ns::X, "color"))
            .filter_map(|c| color(xml, c, theme, palette))
            .collect();
        if stops.is_empty() {
            return None;
        }
        let n = stops.len() as f32;
        return Some(Color {
            r: stops.iter().map(|c| c.r).sum::<f32>() / n,
            g: stops.iter().map(|c| c.g).sum::<f32>() / n,
            b: stops.iter().map(|c| c.b).sum::<f32>() / n,
            a: 1.0,
        });
    }
    None
}

#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    pub style: String,
    pub color: Color,
}

impl Edge {
    /// Width in px.
    pub fn width(&self) -> f32 {
        match self.style.as_str() {
            "hair" => 0.5,
            "medium" | "mediumDashed" | "mediumDashDot" | "mediumDashDotDot" | "slantDashDot" => {
                2.0
            }
            "thick" => 3.0,
            "double" => 3.0,
            _ => 1.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Borders {
    pub left: Option<Edge>,
    pub right: Option<Edge>,
    pub top: Option<Edge>,
    pub bottom: Option<Edge>,
    pub diagonal_down: Option<Edge>,
    pub diagonal_up: Option<Edge>,
}

impl Borders {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme, palette: &[Color]) -> Borders {
        let edge = |name: &str| {
            let child = xml.child(node, Ns::X, name).or_else(|| match name {
                "left" => xml.child(node, Ns::X, "start"),
                "right" => xml.child(node, Ns::X, "end"),
                _ => None,
            })?;
            let style = xml.attr(child, Ns::None, "style")?;
            if style == "none" {
                return None;
            }
            let color = xml
                .child(child, Ns::X, "color")
                .and_then(|c| color(xml, c, theme, palette))
                .unwrap_or(Color::BLACK);
            Some(Edge {
                style: style.into_owned(),
                color,
            })
        };
        let flag = |name: &str| {
            xml.attr(node, Ns::None, name)
                .is_some_and(|v| v == "1" || v == "true")
        };
        let diagonal = edge("diagonal");
        Borders {
            left: edge("left"),
            right: edge("right"),
            top: edge("top"),
            bottom: edge("bottom"),
            diagonal_down: diagonal.clone().filter(|_| flag("diagonalDown")),
            diagonal_up: diagonal.filter(|_| flag("diagonalUp")),
        }
    }

    pub fn merge(&mut self, other: &Borders) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() { self.$field = other.$field.clone(); })*
            };
        }
        take!(left, right, top, bottom, diagonal_down, diagonal_up);
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Align {
    pub horizontal: Option<String>,
    pub vertical: Option<String>,
    pub wrap: bool,
    pub shrink: bool,
    pub indent: f32,
    /// Degrees counterclockwise; 255 stacks the letters.
    pub rotation: f32,
}

/// A cell format: its parts by index into the style lists.
#[derive(Clone, Debug, Default)]
pub struct Xf {
    pub num_fmt: u32,
    pub font: usize,
    pub fill: usize,
    pub border: usize,
    pub align: Align,
}

/// A differential format a conditional format applies.
#[derive(Clone, Debug, Default)]
pub struct Dxf {
    pub font: Font,
    pub fill: Option<Color>,
    pub borders: Borders,
    pub num_fmt: Option<String>,
}

/// The styles of a workbook.
#[derive(Clone, Debug, Default)]
pub struct Styles {
    pub num_fmts: HashMap<u32, String>,
    pub fonts: Vec<Font>,
    pub fills: Vec<Option<Color>>,
    pub borders: Vec<Borders>,
    pub xfs: Vec<Xf>,
    pub dxfs: Vec<Dxf>,
    pub palette: Vec<Color>,
    /// Cell style names by their format index, for `office read`.
    pub style_names: HashMap<u32, String>,
}

impl Styles {
    pub fn parse(xml: &Xml, theme: &Theme) -> Styles {
        let root = xml.root();
        let mut styles = Styles::default();
        if let Some(colors) = xml.child(root, Ns::X, "colors")
            && let Some(indexed) = xml.child(colors, Ns::X, "indexedColors")
        {
            styles.palette = xml
                .children(indexed)
                .filter_map(|c| {
                    let rgb = xml.attr(c, Ns::None, "rgb")?;
                    let hex = rgb.trim();
                    theme::hex_color(if hex.len() == 8 { &hex[2..] } else { hex })
                })
                .collect();
        }
        let palette = styles.palette.clone();
        if let Some(formats) = xml.child(root, Ns::X, "numFmts") {
            for format in xml.children(formats) {
                let id = xml
                    .attr(format, Ns::None, "numFmtId")
                    .and_then(|v| v.parse().ok());
                let code = xml.attr(format, Ns::None, "formatCode");
                if let (Some(id), Some(code)) = (id, code) {
                    styles.num_fmts.insert(id, code.into_owned());
                }
            }
        }
        if let Some(fonts) = xml.child(root, Ns::X, "fonts") {
            styles.fonts = xml
                .children(fonts)
                .map(|font| Font::parse(xml, font, theme, &palette))
                .collect();
        }
        if let Some(fills) = xml.child(root, Ns::X, "fills") {
            styles.fills = xml
                .children(fills)
                .map(|f| fill(xml, f, theme, &palette, false))
                .collect();
        }
        if let Some(borders) = xml.child(root, Ns::X, "borders") {
            styles.borders = xml
                .children(borders)
                .map(|b| Borders::parse(xml, b, theme, &palette))
                .collect();
        }
        if let Some(xfs) = xml.child(root, Ns::X, "cellXfs") {
            styles.xfs = xml.children(xfs).map(|xf| parse_xf(xml, xf)).collect();
        }
        if let Some(dxfs) = xml.child(root, Ns::X, "dxfs") {
            styles.dxfs = xml
                .children(dxfs)
                .map(|dxf| Dxf {
                    font: xml
                        .child(dxf, Ns::X, "font")
                        .map(|f| Font::parse(xml, f, theme, &palette))
                        .unwrap_or_default(),
                    fill: xml
                        .child(dxf, Ns::X, "fill")
                        .and_then(|f| fill(xml, f, theme, &palette, true)),
                    borders: xml
                        .child(dxf, Ns::X, "border")
                        .map(|b| Borders::parse(xml, b, theme, &palette))
                        .unwrap_or_default(),
                    num_fmt: xml
                        .child(dxf, Ns::X, "numFmt")
                        .and_then(|f| xml.attr(f, Ns::None, "formatCode"))
                        .map(|c| c.into_owned()),
                })
                .collect();
        }
        if let Some(names) = xml.child(root, Ns::X, "cellStyles") {
            for style in xml.children(names) {
                let id = xml
                    .attr(style, Ns::None, "xfId")
                    .and_then(|v| v.parse().ok());
                let name = xml.attr(style, Ns::None, "name");
                if let (Some(id), Some(name)) = (id, name) {
                    styles.style_names.insert(id, name.into_owned());
                }
            }
        }
        styles
    }

    pub fn xf(&self, index: u32) -> Option<&Xf> {
        self.xfs.get(index as usize)
    }

    /// The format code of number format `id`.
    pub fn format_code(&self, id: u32) -> &str {
        self.num_fmts
            .get(&id)
            .map(String::as_str)
            .or_else(|| crate::numfmt::builtin(id))
            .unwrap_or("General")
    }

    /// The default font: the first in the list.
    pub fn default_font(&self) -> Font {
        self.fonts.first().cloned().unwrap_or_default()
    }
}

fn parse_xf(xml: &Xml, node: NodeId) -> Xf {
    let number = |name: &str| {
        xml.attr(node, Ns::None, name)
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let align = xml
        .child(node, Ns::X, "alignment")
        .map_or_else(Align::default, |a| {
            let attr = |name: &str| xml.attr(a, Ns::None, name);
            Align {
                horizontal: attr("horizontal").map(|v| v.into_owned()),
                vertical: attr("vertical").map(|v| v.into_owned()),
                wrap: attr("wrapText").is_some_and(|v| v == "1" || v == "true"),
                shrink: attr("shrinkToFit").is_some_and(|v| v == "1" || v == "true"),
                indent: attr("indent").and_then(|v| v.parse().ok()).unwrap_or(0.0),
                rotation: attr("textRotation")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0.0),
            }
        });
    Xf {
        num_fmt: number("numFmtId") as u32,
        font: number("fontId"),
        fill: number("fillId"),
        border: number("borderId"),
        align,
    }
}
