//! DrawingML themes and colours: the scheme colours, theme fonts, and style matrix every
//! Office format shares, and the colour transforms (tints, shades, luminance) applied to
//! them.

use std::collections::HashMap;

use pdf_compose::print::Color;

use crate::package::{Package, Rels};
use crate::xml::{NodeId, Ns, Xml};

/// The theme of a document: its colour scheme, fonts, and fill and line styles.
pub struct Theme {
    pub colors: HashMap<String, Color>,
    pub major: Fonts,
    pub minor: Fonts,
    /// The theme part itself, for its fill, background, and line style lists.
    pub xml: Option<Xml>,
    /// The theme part's relationships, for pictures its styles fill with.
    pub rels: Rels,
}

/// The typefaces of one theme font slot.
#[derive(Clone, Debug, Default)]
pub struct Fonts {
    pub latin: String,
    pub east_asian: String,
    pub complex: String,
}

impl Default for Theme {
    fn default() -> Self {
        let colors = [
            ("dk1", "000000"),
            ("lt1", "FFFFFF"),
            ("dk2", "44546A"),
            ("lt2", "E7E6E6"),
            ("accent1", "4472C4"),
            ("accent2", "ED7D31"),
            ("accent3", "A5A5A5"),
            ("accent4", "FFC000"),
            ("accent5", "5B9BD5"),
            ("accent6", "70AD47"),
            ("hlink", "0563C1"),
            ("folHlink", "954F72"),
        ]
        .into_iter()
        .filter_map(|(name, hex)| Some((name.to_owned(), hex_color(hex)?)))
        .collect();
        Self {
            colors,
            major: Fonts {
                latin: "Calibri Light".into(),
                ..Fonts::default()
            },
            minor: Fonts {
                latin: "Calibri".into(),
                ..Fonts::default()
            },
            xml: None,
            rels: Rels::default(),
        }
    }
}

impl Theme {
    /// The theme in part `name`; the default theme when the part cannot be read.
    pub fn load(package: &Package, name: Option<&str>) -> Theme {
        let Some(name) = name else {
            return Theme::default();
        };
        let Ok(xml) = package.xml(name) else {
            return Theme::default();
        };
        let mut theme = Theme::parse(xml);
        theme.rels = package.rels(name).unwrap_or_default();
        theme
    }

    /// Reads a theme part; a theme that is not valid XML leaves the defaults.
    pub fn parse(xml: Xml) -> Theme {
        let mut theme = Theme::default();
        let root = xml.root();
        if let Some(elements) = xml.child(root, Ns::A, "themeElements") {
            if let Some(scheme) = xml.child(elements, Ns::A, "clrScheme") {
                for slot in xml.children(scheme) {
                    let name = xml.local(slot).to_owned();
                    if let Some(color) = xml
                        .children(slot)
                        .next()
                        .and_then(|value| base_color(&xml, value, &HashMap::new(), None))
                    {
                        theme.colors.insert(name, color);
                    }
                }
            }
            if let Some(fonts) = xml.child(elements, Ns::A, "fontScheme") {
                for (slot, target) in [
                    ("majorFont", &mut theme.major),
                    ("minorFont", &mut theme.minor),
                ] {
                    let Some(node) = xml.child(fonts, Ns::A, slot) else {
                        continue;
                    };
                    let face = |name: &str| {
                        xml.child(node, Ns::A, name)
                            .and_then(|child| xml.attr(child, Ns::None, "typeface"))
                            .map(|face| face.into_owned())
                            .unwrap_or_default()
                    };
                    *target = Fonts {
                        latin: face("latin"),
                        east_asian: face("ea"),
                        complex: face("cs"),
                    };
                }
            }
        }
        theme.xml = Some(xml);
        theme
    }

    /// The theme font a `+mj-lt`-style reference or a Word theme font name stands for.
    pub fn font(&self, reference: &str) -> Option<&str> {
        let (slot, script) = match reference {
            "+mj-lt" | "majorHAnsi" | "majorAscii" => (&self.major, 0),
            "+mj-ea" | "majorEastAsia" => (&self.major, 1),
            "+mj-cs" | "majorBidi" => (&self.major, 2),
            "+mn-lt" | "minorHAnsi" | "minorAscii" => (&self.minor, 0),
            "+mn-ea" | "minorEastAsia" => (&self.minor, 1),
            "+mn-cs" | "minorBidi" => (&self.minor, 2),
            _ => return None,
        };
        let face = match script {
            0 => &slot.latin,
            1 => &slot.east_asian,
            _ => &slot.complex,
        };
        (!face.is_empty()).then_some(face.as_str())
    }

    /// A scheme colour by name, through a colour map (`bg1` to `lt1` and so on).
    pub fn scheme(&self, name: &str, map: &HashMap<String, String>) -> Option<Color> {
        let mapped = map.get(name).map_or_else(
            || match name {
                "bg1" => "lt1",
                "tx1" => "dk1",
                "bg2" => "lt2",
                "tx2" => "dk2",
                "dark1" => "dk1",
                "light1" => "lt1",
                "dark2" => "dk2",
                "light2" => "lt2",
                "hyperlink" => "hlink",
                "followedHyperlink" => "folHlink",
                other => other,
            },
            String::as_str,
        );
        self.colors.get(mapped).copied()
    }

    /// The element `index` (from 1) of a style matrix list: `fillStyleLst`,
    /// `bgFillStyleLst`, or `lnStyleLst`.
    pub fn style(&self, list: &str, index: usize) -> Option<(&Xml, NodeId)> {
        let xml = self.xml.as_ref()?;
        let matrix = xml.path(xml.root(), Ns::A, &["themeElements", "fmtScheme"])?;
        let list = xml.child(matrix, Ns::A, list)?;
        let node = xml.children(list).nth(index.checked_sub(1)?)?;
        Some((xml, node))
    }
}

pub fn hex_color(hex: &str) -> Option<Color> {
    let hex = hex.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some(rgb8(channel(0)?, channel(2)?, channel(4)?))
}

pub fn rgb8(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    }
}

/// The colour a DrawingML colour element (`srgbClr`, `schemeClr`, ...) names, with its
/// transforms applied. `placeholder` stands for `phClr`.
pub fn color(
    xml: &Xml,
    node: NodeId,
    theme: &Theme,
    map: &HashMap<String, String>,
    placeholder: Option<Color>,
) -> Option<Color> {
    let base = match xml.local(node) {
        "schemeClr" => {
            let name = xml.attr(node, Ns::None, "val")?;
            if name == "phClr" {
                placeholder.unwrap_or(Color::BLACK)
            } else {
                theme.scheme(&name, map)?
            }
        }
        _ => base_color(xml, node, &theme.colors, placeholder)?,
    };
    Some(transform(xml, node, base))
}

/// The untransformed colour of a colour element other than `schemeClr`.
fn base_color(
    xml: &Xml,
    node: NodeId,
    scheme: &HashMap<String, Color>,
    placeholder: Option<Color>,
) -> Option<Color> {
    let attr = |name: &str| xml.attr(node, Ns::None, name);
    match xml.local(node) {
        "srgbClr" => hex_color(&attr("val")?),
        "sysClr" => attr("lastClr")
            .and_then(|last| hex_color(&last))
            .or_else(|| match attr("val").as_deref() {
                Some("window") => hex_color("FFFFFF"),
                _ => hex_color("000000"),
            }),
        "scrgbClr" => {
            let channel = |name: &str| {
                attr(name)
                    .and_then(|value| percent(&value))
                    .map(|linear| to_srgb(linear.clamp(0.0, 1.0)))
            };
            Some(Color {
                r: channel("r")?,
                g: channel("g")?,
                b: channel("b")?,
                a: 1.0,
            })
        }
        "hslClr" => {
            let hue = attr("hue")?.parse::<f32>().ok()? / 60000.0;
            let sat = percent(&attr("sat")?)?;
            let lum = percent(&attr("lum")?)?;
            Some(from_hsl(hue, sat, lum))
        }
        "prstClr" => preset_color(&attr("val")?),
        "schemeClr" => {
            let name = attr("val")?;
            if name == "phClr" {
                placeholder
            } else {
                scheme.get(name.as_ref()).copied()
            }
        }
        _ => None,
    }
}

/// A DrawingML percentage: thousandths of a percent, or a `%` suffix.
pub fn percent(value: &str) -> Option<f32> {
    if let Some(text) = value.strip_suffix('%') {
        return text.parse::<f32>().ok().map(|v| v / 100.0);
    }
    value.parse::<f32>().ok().map(|v| v / 100_000.0)
}

fn to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Hue in sixths of a turn, saturation and luminance from 0 to 1.
pub fn to_hsl(color: Color) -> (f32, f32, f32) {
    let (r, g, b) = (color.r, color.g, color.b);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let lum = (max + min) / 2.0;
    if (max - min).abs() < 1e-6 {
        return (0.0, 0.0, lum);
    }
    let delta = max - min;
    let sat = if lum > 0.5 {
        delta / (2.0 - max - min)
    } else {
        delta / (max + min)
    };
    let hue = if max == r {
        ((g - b) / delta).rem_euclid(6.0)
    } else if max == g {
        (b - r) / delta + 2.0
    } else {
        (r - g) / delta + 4.0
    };
    (hue, sat, lum)
}

pub fn from_hsl(hue: f32, sat: f32, lum: f32) -> Color {
    let chroma = (1.0 - (2.0 * lum - 1.0).abs()) * sat;
    let h = hue.rem_euclid(6.0);
    let x = chroma * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let m = lum - chroma / 2.0;
    Color {
        r: (r + m).clamp(0.0, 1.0),
        g: (g + m).clamp(0.0, 1.0),
        b: (b + m).clamp(0.0, 1.0),
        a: 1.0,
    }
}

/// The colour with the transform children of `node` applied in order.
fn transform(xml: &Xml, node: NodeId, mut color: Color) -> Color {
    for child in xml.children(node) {
        let Some(value) = xml.attr(child, Ns::None, "val").and_then(|v| percent(&v)) else {
            match xml.local(child) {
                "comp" => {
                    let (h, s, l) = to_hsl(color);
                    let alpha = color.a;
                    color = from_hsl(h + 3.0, s, l);
                    color.a = alpha;
                }
                "inv" => {
                    color.r = 1.0 - color.r;
                    color.g = 1.0 - color.g;
                    color.b = 1.0 - color.b;
                }
                "gray" => {
                    let gray = 0.3 * color.r + 0.59 * color.g + 0.11 * color.b;
                    color = Color {
                        r: gray,
                        g: gray,
                        b: gray,
                        a: color.a,
                    };
                }
                _ => {}
            }
            continue;
        };
        let alpha = color.a;
        match xml.local(child) {
            "alpha" => color.a = value.clamp(0.0, 1.0),
            "alphaMod" => color.a = (color.a * value).clamp(0.0, 1.0),
            "alphaOff" => color.a = (color.a + value).clamp(0.0, 1.0),
            "tint" => {
                // Toward white in linear light.
                let tint = |c: f32| to_srgb(1.0 - (1.0 - to_linear(c)) * value);
                color = Color {
                    r: tint(color.r),
                    g: tint(color.g),
                    b: tint(color.b),
                    a: alpha,
                };
            }
            "shade" => {
                let shade = |c: f32| to_srgb(to_linear(c) * value);
                color = Color {
                    r: shade(color.r),
                    g: shade(color.g),
                    b: shade(color.b),
                    a: alpha,
                };
            }
            "lumMod" | "lumOff" | "satMod" | "satOff" | "hueMod" | "hueOff" | "lum" | "sat"
            | "hue" => {
                let (mut h, mut s, mut l) = to_hsl(color);
                match xml.local(child) {
                    "lumMod" => l *= value,
                    "lumOff" => l += value,
                    "lum" => l = value,
                    "satMod" => s *= value,
                    "satOff" => s += value,
                    "sat" => s = value,
                    // Hue values are in 60000ths of a degree, read here as percentages.
                    "hueMod" => h *= value,
                    "hueOff" => h += value * 100_000.0 / 60000.0 / 60.0,
                    _ => h = value * 100_000.0 / 60000.0 / 60.0,
                }
                color = from_hsl(h, s.clamp(0.0, 1.0), l.clamp(0.0, 1.0));
                color.a = alpha;
            }
            "redMod" => color.r = (color.r * value).clamp(0.0, 1.0),
            "greenMod" => color.g = (color.g * value).clamp(0.0, 1.0),
            "blueMod" => color.b = (color.b * value).clamp(0.0, 1.0),
            _ => {}
        }
    }
    color
}

/// Word's `themeTint` and `themeShade`: hex bytes applied to luminance.
pub fn word_tint_shade(color: Color, tint: Option<&str>, shade: Option<&str>) -> Color {
    let byte = |text: Option<&str>| {
        text.and_then(|t| u8::from_str_radix(t, 16).ok())
            .map(|v| f32::from(v) / 255.0)
    };
    let (h, s, mut l) = to_hsl(color);
    if let Some(tint) = byte(tint) {
        l = l * tint + (1.0 - tint);
    }
    if let Some(shade) = byte(shade) {
        l *= shade;
    }
    from_hsl(h, s, l.clamp(0.0, 1.0))
}

/// The colour of a DrawingML or VML preset colour name.
pub fn preset_color(name: &str) -> Option<Color> {
    let hex = match name.to_ascii_lowercase().as_str() {
        "black" => "000000",
        "white" => "FFFFFF",
        "red" => "FF0000",
        "green" => "008000",
        "lime" => "00FF00",
        "blue" => "0000FF",
        "yellow" => "FFFF00",
        "cyan" | "aqua" => "00FFFF",
        "magenta" | "fuchsia" => "FF00FF",
        "gray" | "grey" => "808080",
        "silver" => "C0C0C0",
        "maroon" => "800000",
        "olive" => "808000",
        "navy" => "000080",
        "purple" => "800080",
        "teal" => "008080",
        "orange" => "FFA500",
        "darkblue" | "dkblue" => "00008B",
        "darkred" | "dkred" => "8B0000",
        "darkgreen" | "dkgreen" => "006400",
        "darkgray" | "darkgrey" | "dkgray" | "dkgrey" => "A9A9A9",
        "lightgray" | "lightgrey" | "ltgray" | "ltgrey" => "D3D3D3",
        "brown" => "A52A2A",
        "pink" => "FFC0CB",
        "gold" => "FFD700",
        "darkcyan" | "dkcyan" => "008B8B",
        "darkmagenta" | "dkmagenta" => "8B008B",
        "darkyellow" | "dkyellow" => "808000",
        "lightblue" | "ltblue" => "ADD8E6",
        "lightgreen" | "ltgreen" => "90EE90",
        "lightyellow" | "ltyellow" => "FFFFE0",
        "skyblue" => "87CEEB",
        "steelblue" => "4682B4",
        "tan" => "D2B48C",
        "violet" => "EE82EE",
        "indigo" => "4B0082",
        "coral" => "FF7F50",
        "salmon" => "FA8072",
        "khaki" => "F0E68C",
        "beige" => "F5F5DC",
        "ivory" => "FFFFF0",
        "lavender" => "E6E6FA",
        "crimson" => "DC143C",
        "chocolate" => "D2691E",
        "orchid" => "DA70D6",
        "plum" => "DDA0DD",
        "turquoise" => "40E0D0",
        "wheat" => "F5DEB3",
        _ => return None,
    };
    hex_color(hex)
}

/// The legacy indexed palette spreadsheets name colours by; 64 and 65 are the system
/// text and background colours.
pub fn indexed_color(index: usize) -> Option<Color> {
    const PALETTE: [&str; 64] = [
        "000000", "FFFFFF", "FF0000", "00FF00", "0000FF", "FFFF00", "FF00FF", "00FFFF", "000000",
        "FFFFFF", "FF0000", "00FF00", "0000FF", "FFFF00", "FF00FF", "00FFFF", "800000", "008000",
        "000080", "808000", "800080", "008080", "C0C0C0", "808080", "9999FF", "993366", "FFFFCC",
        "CCFFFF", "660066", "FF8080", "0066CC", "CCCCFF", "000080", "FF00FF", "FFFF00", "00FFFF",
        "800080", "800000", "008080", "0000FF", "00CCFF", "CCFFFF", "CCFFCC", "FFFF99", "99CCFF",
        "FF99CC", "CC99FF", "FFCC99", "3366FF", "33CCCC", "99CC00", "FFCC00", "FF9900", "FF6600",
        "666699", "969696", "003366", "339966", "003300", "333300", "993300", "993366", "333399",
        "333333",
    ];
    match index {
        64 => hex_color("000000"),
        65 => hex_color("FFFFFF"),
        _ => PALETTE.get(index).and_then(|hex| hex_color(hex)),
    }
}

/// Word's highlight colour names.
pub fn highlight(name: &str) -> Option<Color> {
    let hex = match name {
        "yellow" => "FFFF00",
        "green" => "00FF00",
        "cyan" => "00FFFF",
        "magenta" => "FF00FF",
        "blue" => "0000FF",
        "red" => "FF0000",
        "darkBlue" => "000080",
        "darkCyan" => "008080",
        "darkGreen" => "008000",
        "darkMagenta" => "800080",
        "darkRed" => "800000",
        "darkYellow" => "808000",
        "darkGray" => "808080",
        "lightGray" => "C0C0C0",
        "black" => "000000",
        "white" => "FFFFFF",
        _ => return None,
    };
    hex_color(hex)
}
