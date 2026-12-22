//! Run and paragraph properties as WordprocessingML states them, merged level by level:
//! document defaults, styles, numbering, and direct formatting.

use pdf_compose::print::Color;

use crate::theme::{Theme, hex_color, highlight, word_tint_shade};
use crate::xml::{NodeId, Ns, Xml};

/// Twips to px.
pub fn twips(value: f32) -> f32 {
    value / 15.0
}

/// A WordprocessingML on/off property: present means on unless its value says off.
pub fn on_off(xml: &Xml, node: NodeId) -> bool {
    !matches!(
        xml.attr_any(node, "val").as_deref(),
        Some("0" | "false" | "off" | "none")
    )
}

pub fn number(xml: &Xml, node: NodeId, name: &str) -> Option<f32> {
    let text = xml.attr_any(node, name)?;
    let text = text.trim();
    // Some writers give units: "12pt", "1in".
    if let Some(points) = text.strip_suffix("pt") {
        return points.parse::<f32>().ok().map(|v| v * 20.0);
    }
    if let Some(inches) = text.strip_suffix("in") {
        return inches.parse::<f32>().ok().map(|v| v * 1440.0);
    }
    if let Some(mm) = text.strip_suffix("mm") {
        return mm.parse::<f32>().ok().map(|v| v * 1440.0 / 25.4);
    }
    if let Some(cm) = text.strip_suffix("cm") {
        return cm.parse::<f32>().ok().map(|v| v * 1440.0 / 2.54);
    }
    text.parse::<f32>().ok()
}

/// A colour given as hex or `auto` with optional theme colour and tint or shade.
pub fn word_color(
    xml: &Xml,
    node: NodeId,
    value: &str,
    theme_attr: &str,
    tint: &str,
    shade: &str,
    theme: &Theme,
) -> Option<WordColor> {
    if let Some(name) = xml.attr_any(node, theme_attr) {
        let scheme = match name.as_ref() {
            "text1" | "dark1" => "dk1",
            "background1" | "light1" => "lt1",
            "text2" | "dark2" => "dk2",
            "background2" | "light2" => "lt2",
            "hyperlink" => "hlink",
            "followedHyperlink" => "folHlink",
            other => other,
        };
        if let Some(color) = theme.colors.get(scheme) {
            return Some(WordColor::Rgb(word_tint_shade(
                *color,
                xml.attr_any(node, tint).as_deref(),
                xml.attr_any(node, shade).as_deref(),
            )));
        }
    }
    let text = xml.attr_any(node, value)?;
    if text == "auto" {
        return Some(WordColor::Auto);
    }
    hex_color(&text).map(WordColor::Rgb)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WordColor {
    Auto,
    Rgb(Color),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertAlign {
    Baseline,
    Super,
    Sub,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Underline {
    None,
    Single,
    Double,
    Other,
}

/// Fonts by script slot, each a name or a theme reference.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFonts {
    pub ascii: Option<String>,
    pub high_ansi: Option<String>,
    pub east_asia: Option<String>,
    pub complex: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunProps {
    pub style: Option<String>,
    pub fonts: RunFonts,
    /// Half-points.
    pub size: Option<f32>,
    pub complex_size: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub complex_bold: Option<bool>,
    pub complex_italic: Option<bool>,
    pub underline: Option<Underline>,
    pub underline_color: Option<WordColor>,
    pub strike: Option<bool>,
    pub double_strike: Option<bool>,
    pub color: Option<WordColor>,
    pub highlight: Option<Color>,
    /// Run shading fill.
    pub shading: Option<WordColor>,
    pub caps: Option<bool>,
    pub small_caps: Option<bool>,
    pub hidden: Option<bool>,
    pub vert_align: Option<VertAlign>,
    /// Raise in half-points.
    pub position: Option<f32>,
    /// Letter spacing in twips.
    pub spacing: Option<f32>,
    pub rtl: Option<bool>,
    /// Horizontal scale, percent.
    pub scale: Option<f32>,
}

macro_rules! merge_fields {
    ($target:ident, $other:ident, $($field:ident),* $(,)?) => {
        $(if $other.$field.is_some() { $target.$field = $other.$field.clone(); })*
    };
}

impl RunProps {
    pub fn merge(&mut self, other: &RunProps) {
        merge_fields!(
            self,
            other,
            style,
            size,
            complex_size,
            bold,
            italic,
            complex_bold,
            complex_italic,
            underline,
            underline_color,
            strike,
            double_strike,
            color,
            highlight,
            shading,
            caps,
            small_caps,
            hidden,
            vert_align,
            position,
            spacing,
            rtl,
            scale
        );
        let fonts = &other.fonts;
        if fonts.ascii.is_some() {
            self.fonts.ascii = fonts.ascii.clone();
        }
        if fonts.high_ansi.is_some() {
            self.fonts.high_ansi = fonts.high_ansi.clone();
        }
        if fonts.east_asia.is_some() {
            self.fonts.east_asia = fonts.east_asia.clone();
        }
        if fonts.complex.is_some() {
            self.fonts.complex = fonts.complex.clone();
        }
    }

    /// Reads a `w:rPr` element.
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> RunProps {
        let mut props = RunProps::default();
        for child in xml.children(node) {
            if xml.ns(child) != Ns::W {
                continue;
            }
            match xml.local(child) {
                "rStyle" => props.style = xml.attr_any(child, "val").map(|v| v.into_owned()),
                "rFonts" => {
                    let font = |name: &str, theme_name: &str| {
                        xml.attr_any(child, theme_name)
                            .map(|t| format!("@{t}"))
                            .or_else(|| xml.attr_any(child, name).map(|v| v.into_owned()))
                    };
                    props.fonts = RunFonts {
                        ascii: font("ascii", "asciiTheme"),
                        high_ansi: font("hAnsi", "hAnsiTheme"),
                        east_asia: font("eastAsia", "eastAsiaTheme"),
                        complex: font("cs", "cstheme"),
                    };
                }
                "sz" => props.size = number(xml, child, "val"),
                "szCs" => props.complex_size = number(xml, child, "val"),
                "b" => props.bold = Some(on_off(xml, child)),
                "i" => props.italic = Some(on_off(xml, child)),
                "bCs" => props.complex_bold = Some(on_off(xml, child)),
                "iCs" => props.complex_italic = Some(on_off(xml, child)),
                "u" => {
                    props.underline = Some(match xml.attr_any(child, "val").as_deref() {
                        Some("none") | Some("0") => Underline::None,
                        Some("single") | Some("words") | None => Underline::Single,
                        Some("double") => Underline::Double,
                        Some(_) => Underline::Other,
                    });
                    props.underline_color = word_color(
                        xml,
                        child,
                        "color",
                        "themeColor",
                        "themeTint",
                        "themeShade",
                        theme,
                    );
                }
                "strike" => props.strike = Some(on_off(xml, child)),
                "dstrike" => props.double_strike = Some(on_off(xml, child)),
                "color" => {
                    props.color = word_color(
                        xml,
                        child,
                        "val",
                        "themeColor",
                        "themeTint",
                        "themeShade",
                        theme,
                    );
                }
                "highlight" => {
                    props.highlight = xml.attr_any(child, "val").and_then(|v| highlight(&v));
                }
                "shd" => {
                    props.shading = shading(xml, child, theme);
                }
                "caps" => props.caps = Some(on_off(xml, child)),
                "smallCaps" => props.small_caps = Some(on_off(xml, child)),
                "vanish" | "specVanish" => props.hidden = Some(on_off(xml, child)),
                "webHidden" => {}
                "vertAlign" => {
                    props.vert_align = Some(match xml.attr_any(child, "val").as_deref() {
                        Some("superscript") => VertAlign::Super,
                        Some("subscript") => VertAlign::Sub,
                        _ => VertAlign::Baseline,
                    });
                }
                "position" => props.position = number(xml, child, "val"),
                "spacing" => props.spacing = number(xml, child, "val"),
                "rtl" => props.rtl = Some(on_off(xml, child)),
                "w" => props.scale = number(xml, child, "val"),
                _ => {}
            }
        }
        props
    }
}

/// The fill of a `w:shd`: its fill colour, or the pattern colour for a solid pattern.
pub fn shading(xml: &Xml, node: NodeId, theme: &Theme) -> Option<WordColor> {
    let pattern = xml.attr_any(node, "val");
    if matches!(pattern.as_deref(), Some("solid")) {
        return word_color(
            xml,
            node,
            "color",
            "themeColor",
            "themeTint",
            "themeShade",
            theme,
        );
    }
    let fill = word_color(
        xml,
        node,
        "fill",
        "themeFill",
        "themeFillTint",
        "themeFillShade",
        theme,
    )?;
    let percent = pattern.as_deref().and_then(|p| p.strip_prefix("pct"));
    match (fill, percent.and_then(|p| p.parse::<f32>().ok())) {
        // A percentage pattern over the fill reads as a mix of the two.
        (WordColor::Rgb(base), Some(share)) => {
            let fore = match word_color(
                xml,
                node,
                "color",
                "themeColor",
                "themeTint",
                "themeShade",
                theme,
            ) {
                Some(WordColor::Rgb(color)) => color,
                _ => Color::BLACK,
            };
            let t = share / 100.0;
            Some(WordColor::Rgb(Color {
                r: base.r * (1.0 - t) + fore.r * t,
                g: base.g * (1.0 - t) + fore.g * t,
                b: base.b * (1.0 - t) + fore.b * t,
                a: 1.0,
            }))
        }
        (WordColor::Auto, Some(share)) => {
            let t = share / 100.0;
            let level = 1.0 - t;
            Some(WordColor::Rgb(Color {
                r: level,
                g: level,
                b: level,
                a: 1.0,
            }))
        }
        (fill, _) => Some(fill),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Justify {
    Left,
    Center,
    Right,
    Both,
    Distribute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineRule {
    Auto,
    Exact,
    AtLeast,
}

/// One edge of a border: its style, width in eighths of a point, spacing in points, and
/// colour.
#[derive(Clone, Debug, PartialEq)]
pub struct Border {
    pub style: String,
    pub width: f32,
    pub space: f32,
    pub color: WordColor,
}

impl Border {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> Border {
        Border {
            style: xml
                .attr_any(node, "val")
                .map_or_else(|| "single".to_owned(), |v| v.into_owned()),
            width: number(xml, node, "sz").unwrap_or(4.0),
            space: number(xml, node, "space").unwrap_or(0.0),
            color: word_color(
                xml,
                node,
                "color",
                "themeColor",
                "themeTint",
                "themeShade",
                theme,
            )
            .unwrap_or(WordColor::Auto),
        }
    }

    pub fn visible(&self) -> bool {
        !matches!(self.style.as_str(), "nil" | "none") && self.width > 0.0
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Borders {
    pub top: Option<Border>,
    pub bottom: Option<Border>,
    pub left: Option<Border>,
    pub right: Option<Border>,
    pub between: Option<Border>,
    pub inside_h: Option<Border>,
    pub inside_v: Option<Border>,
}

impl Borders {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> Borders {
        let mut borders = Borders::default();
        for child in xml.children(node) {
            let border = Some(Border::parse(xml, child, theme));
            match xml.local(child) {
                "top" => borders.top = border,
                "bottom" => borders.bottom = border,
                "left" | "start" => borders.left = border,
                "right" | "end" => borders.right = border,
                "between" => borders.between = border,
                "insideH" => borders.inside_h = border,
                "insideV" => borders.inside_v = border,
                _ => {}
            }
        }
        borders
    }

    pub fn merge(&mut self, other: &Borders) {
        merge_fields!(
            self, other, top, bottom, left, right, between, inside_h, inside_v
        );
    }

    pub fn any(&self) -> bool {
        [&self.top, &self.bottom, &self.left, &self.right]
            .iter()
            .any(|edge| edge.as_ref().is_some_and(Border::visible))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabKind {
    Left,
    Center,
    Right,
    Decimal,
    Bar,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tab {
    pub kind: TabKind,
    /// Twips from the margin.
    pub position: f32,
    pub leader: pdf_compose::print::Leader,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParaProps {
    pub style: Option<String>,
    pub justify: Option<Justify>,
    /// Twips.
    pub left: Option<f32>,
    pub right: Option<f32>,
    pub first_line: Option<f32>,
    pub hanging: Option<f32>,
    pub before: Option<f32>,
    pub after: Option<f32>,
    pub before_auto: Option<bool>,
    pub after_auto: Option<bool>,
    pub line: Option<f32>,
    pub line_rule: Option<LineRule>,
    pub contextual: Option<bool>,
    pub keep_next: Option<bool>,
    pub keep_lines: Option<bool>,
    pub page_break_before: Option<bool>,
    pub widow_control: Option<bool>,
    /// Numbering instance and level.
    pub num_id: Option<String>,
    pub level: Option<usize>,
    /// Tab stops as each level sets them, clears included, in order of the levels.
    pub tabs: Vec<Tab>,
    pub borders: Option<Borders>,
    pub shading: Option<WordColor>,
    pub outline: Option<u8>,
    pub bidi: Option<bool>,
    /// The paragraph mark's run properties.
    pub mark: Option<RunProps>,
    pub section: bool,
}

impl ParaProps {
    pub fn merge(&mut self, other: &ParaProps) {
        merge_fields!(
            self,
            other,
            style,
            justify,
            left,
            right,
            first_line,
            hanging,
            before,
            after,
            before_auto,
            after_auto,
            line,
            line_rule,
            contextual,
            keep_next,
            keep_lines,
            page_break_before,
            widow_control,
            num_id,
            level,
            shading,
            outline,
            bidi,
            mark
        );
        // A first-line indent and a hanging one replace each other.
        if other.first_line.is_some() && other.hanging.is_none() {
            self.hanging = None;
        }
        if other.hanging.is_some() && other.first_line.is_none() {
            self.first_line = None;
        }
        match (&mut self.borders, &other.borders) {
            (Some(mine), Some(theirs)) => mine.merge(theirs),
            (mine @ None, Some(theirs)) => *mine = Some(theirs.clone()),
            _ => {}
        }
        self.tabs.extend(other.tabs.iter().copied());
    }

    /// The tab stops in effect: each level's stops, with `clear` removing earlier ones at
    /// the same position.
    pub fn effective_tabs(&self) -> Vec<Tab> {
        let mut tabs: Vec<Tab> = Vec::new();
        for tab in &self.tabs {
            tabs.retain(|kept| (kept.position - tab.position).abs() > 0.5);
            if tab.kind != TabKind::Clear {
                tabs.push(*tab);
            }
        }
        tabs.sort_by(|a, b| a.position.total_cmp(&b.position));
        tabs
    }

    /// Reads a `w:pPr` element.
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> ParaProps {
        let mut props = ParaProps::default();
        for child in xml.children(node) {
            if xml.ns(child) != Ns::W {
                continue;
            }
            match xml.local(child) {
                "pStyle" => props.style = xml.attr_any(child, "val").map(|v| v.into_owned()),
                "jc" => {
                    props.justify = match xml.attr_any(child, "val").as_deref() {
                        Some("center") => Some(Justify::Center),
                        Some("right" | "end") => Some(Justify::Right),
                        Some("both" | "lowKashida" | "mediumKashida" | "highKashida") => {
                            Some(Justify::Both)
                        }
                        Some("distribute" | "thaiDistribute") => Some(Justify::Distribute),
                        Some(_) => Some(Justify::Left),
                        None => None,
                    };
                }
                "ind" => {
                    props.left = number(xml, child, "left").or_else(|| number(xml, child, "start"));
                    props.right = number(xml, child, "right").or_else(|| number(xml, child, "end"));
                    props.first_line = number(xml, child, "firstLine");
                    props.hanging = number(xml, child, "hanging");
                    // Character-unit indents, in hundredths of a character, at a nominal
                    // 10.5 pt character.
                    if props.left.is_none() {
                        props.left = number(xml, child, "leftChars").map(|v| v * 2.1);
                    }
                    if props.hanging.is_none() {
                        props.hanging = number(xml, child, "hangingChars").map(|v| v * 2.1);
                    }
                    if props.first_line.is_none() {
                        props.first_line = number(xml, child, "firstLineChars").map(|v| v * 2.1);
                    }
                }
                "spacing" => {
                    props.before = number(xml, child, "before");
                    props.after = number(xml, child, "after");
                    props.before_auto = xml
                        .attr_any(child, "beforeAutospacing")
                        .map(|v| !matches!(v.as_ref(), "0" | "false" | "off"));
                    props.after_auto = xml
                        .attr_any(child, "afterAutospacing")
                        .map(|v| !matches!(v.as_ref(), "0" | "false" | "off"));
                    props.line = number(xml, child, "line");
                    props.line_rule =
                        xml.attr_any(child, "lineRule")
                            .map(|rule| match rule.as_ref() {
                                "exact" => LineRule::Exact,
                                "atLeast" => LineRule::AtLeast,
                                _ => LineRule::Auto,
                            });
                    if props.line.is_some() && props.line_rule.is_none() {
                        props.line_rule = Some(LineRule::Auto);
                    }
                }
                "contextualSpacing" => props.contextual = Some(on_off(xml, child)),
                "keepNext" => props.keep_next = Some(on_off(xml, child)),
                "keepLines" => props.keep_lines = Some(on_off(xml, child)),
                "pageBreakBefore" => props.page_break_before = Some(on_off(xml, child)),
                "widowControl" => props.widow_control = Some(on_off(xml, child)),
                "numPr" => {
                    for part in xml.children(child) {
                        match xml.local(part) {
                            "numId" => {
                                props.num_id = xml.attr_any(part, "val").map(|v| v.into_owned());
                            }
                            "ilvl" => {
                                props.level = number(xml, part, "val").map(|v| v.max(0.0) as usize);
                            }
                            _ => {}
                        }
                    }
                }
                "tabs" => {
                    for tab in xml.children(child) {
                        let kind = match xml.attr_any(tab, "val").as_deref() {
                            Some("center") => TabKind::Center,
                            Some("right" | "end") => TabKind::Right,
                            Some("decimal") => TabKind::Decimal,
                            Some("bar") => TabKind::Bar,
                            Some("clear") => TabKind::Clear,
                            _ => TabKind::Left,
                        };
                        let leader = match xml.attr_any(tab, "leader").as_deref() {
                            Some("dot") => pdf_compose::print::Leader::Dot,
                            Some("hyphen") => pdf_compose::print::Leader::Hyphen,
                            Some("underscore" | "heavy") => pdf_compose::print::Leader::Underscore,
                            Some("middleDot") => pdf_compose::print::Leader::Middle,
                            _ => pdf_compose::print::Leader::None,
                        };
                        if let Some(position) = number(xml, tab, "pos") {
                            props.tabs.push(Tab {
                                kind,
                                position,
                                leader,
                            });
                        }
                    }
                }
                "pBdr" => props.borders = Some(Borders::parse(xml, child, theme)),
                "shd" => props.shading = shading(xml, child, theme),
                "outlineLvl" => {
                    props.outline = number(xml, child, "val").map(|v| v.clamp(0.0, 9.0) as u8);
                }
                "bidi" => props.bidi = Some(on_off(xml, child)),
                "rPr" => props.mark = Some(RunProps::parse(xml, child, theme)),
                "sectPr" => props.section = true,
                _ => {}
            }
        }
        props
    }
}
