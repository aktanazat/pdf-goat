//! DrawingML text bodies (`a:txBody`): paragraphs, runs, bullets and numbering, list
//! level styles inherited from masters and layouts, insets, anchoring, and autofit.

use std::rc::Rc;

use pdf_compose::print::{
    Block, Color, Decoration, Display, Group, Inline, Item, Kind, Leader, Len, LineHeight, Link,
    Marks, Matrix, Style, TabAlign, TabStop, TextAlign, Transform, VAlign, WhiteSpace, measure,
};

use crate::drawing::{self, Ctx, emu};
use crate::xml::{NodeId, Ns, Xml};

/// Line or paragraph spacing: a share of the line, or points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spacing {
    Percent(f32),
    Points(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum BulletKind {
    None,
    Char(String),
    AutoNumber { scheme: String, start: i64 },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Bullet {
    pub kind: Option<BulletKind>,
    pub font: Option<String>,
    pub color: Option<Color>,
    /// A share of the text size.
    pub size: Option<f32>,
}

/// A run's character properties; `None` inherits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunProps {
    /// Points.
    pub size: Option<f32>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    /// Raise as a share of the size: positive superscript.
    pub baseline: Option<f32>,
    pub caps: Option<String>,
    /// Points.
    pub spacing: Option<f32>,
    pub latin: Option<String>,
    pub east_asian: Option<String>,
    pub complex: Option<String>,
    /// The symbol font private-use characters are drawn from (`a:sym`).
    pub symbol: Option<String>,
    pub color: Option<Color>,
    pub highlight: Option<Color>,
    pub link: Option<String>,
}

impl RunProps {
    pub fn merge(&mut self, other: &RunProps) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() { self.$field = other.$field.clone(); })*
            };
        }
        take!(
            size, bold, italic, underline, strike, baseline, caps, spacing, latin, east_asian,
            complex, symbol, color, highlight, link
        );
    }
}

/// A paragraph's properties; `None` inherits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParaProps {
    pub align: Option<String>,
    /// Px.
    pub left: Option<f32>,
    pub right: Option<f32>,
    pub indent: Option<f32>,
    pub line: Option<Spacing>,
    pub before: Option<Spacing>,
    pub after: Option<Spacing>,
    pub bullet: Bullet,
    pub rtl: Option<bool>,
    pub tab_size: Option<f32>,
    pub tabs: Option<Vec<TabStop>>,
    pub run: RunProps,
}

impl ParaProps {
    pub fn merge(&mut self, other: &ParaProps) {
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() { self.$field = other.$field.clone(); })*
            };
        }
        take!(
            align, left, right, indent, line, before, after, rtl, tab_size, tabs
        );
        if other.bullet.kind.is_some() {
            self.bullet.kind = other.bullet.kind.clone();
        }
        if other.bullet.font.is_some() {
            self.bullet.font = other.bullet.font.clone();
        }
        if other.bullet.color.is_some() {
            self.bullet.color = other.bullet.color;
        }
        if other.bullet.size.is_some() {
            self.bullet.size = other.bullet.size;
        }
        self.run.merge(&other.run);
    }
}

/// The paragraph properties of the nine list levels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Levels {
    pub levels: [ParaProps; 9],
}

impl Levels {
    pub fn merge(&mut self, other: &Levels) {
        for (mine, theirs) in self.levels.iter_mut().zip(&other.levels) {
            mine.merge(theirs);
        }
    }

    /// Reads a list style (`a:lstStyle`, `p:titleStyle`, `p:bodyStyle`, ...).
    pub fn parse(ctx: &mut Ctx<'_>, xml: &Xml, node: NodeId) -> Levels {
        let mut levels = Levels::default();
        let mut default = None;
        for child in xml.children(node) {
            let name = xml.local(child);
            if name == "defPPr" {
                default = Some(parse_para(ctx, xml, child));
                continue;
            }
            let Some(index) = name
                .strip_prefix("lvl")
                .and_then(|rest| rest.strip_suffix("pPr"))
                .and_then(|digit| digit.parse::<usize>().ok())
                .filter(|level| (1..=9).contains(level))
            else {
                continue;
            };
            levels.levels[index - 1] = parse_para(ctx, xml, child);
        }
        if let Some(default) = default {
            for level in &mut levels.levels {
                let mut merged = default.clone();
                merged.merge(level);
                *level = merged;
            }
        }
        levels
    }
}

fn spacing(xml: &Xml, node: NodeId) -> Option<Spacing> {
    if let Some(pct) = xml.child(node, Ns::A, "spcPct") {
        return xml
            .attr(pct, Ns::None, "val")
            .and_then(|v| crate::theme::percent(&v))
            .map(Spacing::Percent);
    }
    xml.child(node, Ns::A, "spcPts")
        .and_then(|pts| xml.attr(pts, Ns::None, "val"))
        .and_then(|v| v.parse::<f32>().ok())
        .map(|v| Spacing::Points(v / 100.0))
}

/// Reads an `a:rPr`, `a:defRPr`, or `a:endParaRPr`.
pub fn parse_run(ctx: &mut Ctx<'_>, xml: &Xml, node: NodeId) -> RunProps {
    let attr = |name: &str| xml.attr(node, Ns::None, name);
    let flag = |name: &str| attr(name).map(|v| v == "1" || v == "true");
    let mut props = RunProps {
        size: attr("sz")
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v / 100.0),
        bold: flag("b"),
        italic: flag("i"),
        underline: attr("u").map(|v| v != "none"),
        strike: attr("strike").map(|v| v != "noStrike"),
        baseline: attr("baseline").and_then(|v| crate::theme::percent(&v)),
        caps: attr("cap").map(|v| v.into_owned()),
        spacing: attr("spc")
            .and_then(|v| v.parse::<f32>().ok())
            .map(|v| v / 100.0),
        ..RunProps::default()
    };
    for child in xml.children(node) {
        match xml.local(child) {
            "latin" => {
                props.latin = xml
                    .attr(child, Ns::None, "typeface")
                    .map(|v| v.into_owned())
            }
            "ea" => {
                props.east_asian = xml
                    .attr(child, Ns::None, "typeface")
                    .map(|v| v.into_owned());
            }
            "cs" => {
                props.complex = xml
                    .attr(child, Ns::None, "typeface")
                    .map(|v| v.into_owned())
            }
            "sym" => {
                props.symbol = xml
                    .attr(child, Ns::None, "typeface")
                    .map(|v| v.into_owned())
            }
            "solidFill" | "gradFill" => {
                props.color = drawing::fill(ctx, xml, child, None).and_then(|fill| fill.color());
            }
            "noFill" => {
                props.color = Some(Color::TRANSPARENT);
            }
            "highlight" => props.highlight = ctx.child_color(xml, child, None),
            "hlinkClick" => {
                props.link = xml
                    .attr(child, Ns::R, "id")
                    .and_then(|id| ctx.rels.get(&id).map(|rel| rel.target.clone()));
            }
            _ => {}
        }
    }
    props
}

/// Reads an `a:pPr` or `a:lvlNpPr`.
pub fn parse_para(ctx: &mut Ctx<'_>, xml: &Xml, node: NodeId) -> ParaProps {
    let attr = |name: &str| xml.attr(node, Ns::None, name);
    let mut props = ParaProps {
        align: attr("algn").map(|v| v.into_owned()),
        left: attr("marL").map(|v| emu(&v)),
        right: attr("marR").map(|v| emu(&v)),
        indent: attr("indent").map(|v| emu(&v)),
        rtl: attr("rtl").map(|v| v == "1"),
        tab_size: attr("defTabSz").map(|v| emu(&v)),
        ..ParaProps::default()
    };
    for child in xml.children(node) {
        match xml.local(child) {
            "lnSpc" => props.line = spacing(xml, child),
            "spcBef" => props.before = spacing(xml, child),
            "spcAft" => props.after = spacing(xml, child),
            "buNone" => props.bullet.kind = Some(BulletKind::None),
            "buChar" => {
                props.bullet.kind = Some(BulletKind::Char(
                    xml.attr(child, Ns::None, "char")
                        .unwrap_or_default()
                        .into_owned(),
                ));
            }
            "buAutoNum" => {
                props.bullet.kind = Some(BulletKind::AutoNumber {
                    scheme: xml
                        .attr(child, Ns::None, "type")
                        .unwrap_or_default()
                        .into_owned(),
                    start: xml
                        .attr(child, Ns::None, "startAt")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(1),
                });
            }
            "buBlip" => props.bullet.kind = Some(BulletKind::Char("•".into())),
            "buFont" => {
                props.bullet.font = xml
                    .attr(child, Ns::None, "typeface")
                    .map(|v| v.into_owned());
            }
            "buFontTx" => props.bullet.font = None,
            "buClr" => props.bullet.color = ctx.child_color(xml, child, None),
            "buSzPct" => {
                props.bullet.size = xml
                    .attr(child, Ns::None, "val")
                    .and_then(|v| crate::theme::percent(&v));
            }
            "tabLst" => {
                let tabs = xml
                    .children(child)
                    .filter_map(|tab| {
                        let position = emu(&xml.attr(tab, Ns::None, "pos")?);
                        let align = match xml.attr(tab, Ns::None, "algn").as_deref() {
                            Some("r") => TabAlign::Right,
                            Some("ctr") => TabAlign::Center,
                            Some("dec") => TabAlign::Decimal,
                            _ => TabAlign::Left,
                        };
                        Some(TabStop {
                            position,
                            align,
                            leader: Leader::None,
                        })
                    })
                    .collect();
                props.tabs = Some(tabs);
            }
            "defRPr" => props.run = parse_run(ctx, xml, child),
            _ => {}
        }
    }
    props
}

/// How text fits its box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Autofit {
    #[default]
    None,
    /// Text shrunk to fit, by these shares of size and line spacing.
    Normal { scale: f32, line_reduction: f32 },
    /// The shape grows to fit the text.
    Shape,
}

/// A text body's own properties (`a:bodyPr`); `None` inherits.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BodyProps {
    /// Px: left, top, right, bottom.
    pub insets: [Option<f32>; 4],
    pub anchor: Option<String>,
    pub center: Option<bool>,
    pub wrap: Option<bool>,
    pub vertical: Option<String>,
    pub autofit: Option<Autofit>,
    pub rotation: Option<f32>,
    pub columns: Option<usize>,
}

impl BodyProps {
    pub fn parse(xml: &Xml, node: NodeId) -> BodyProps {
        let attr = |name: &str| xml.attr(node, Ns::None, name);
        let inset = |name: &str| attr(name).map(|v| emu(&v));
        let mut props = BodyProps {
            insets: [inset("lIns"), inset("tIns"), inset("rIns"), inset("bIns")],
            anchor: attr("anchor").map(|v| v.into_owned()),
            center: attr("anchorCtr").map(|v| v == "1"),
            wrap: attr("wrap").map(|v| v != "none"),
            vertical: attr("vert").map(|v| v.into_owned()),
            rotation: attr("rot")
                .and_then(|v| v.parse::<f32>().ok())
                .map(|v| v / 60000.0),
            columns: attr("numCol").and_then(|v| v.parse().ok()),
            autofit: None,
        };
        for child in xml.children(node) {
            match xml.local(child) {
                "normAutofit" => {
                    let share = |name: &str| {
                        xml.attr(child, Ns::None, name)
                            .and_then(|v| crate::theme::percent(&v))
                    };
                    props.autofit = Some(Autofit::Normal {
                        scale: share("fontScale").unwrap_or(1.0),
                        line_reduction: share("lnSpcReduction").unwrap_or(0.0),
                    });
                }
                "spAutoFit" => props.autofit = Some(Autofit::Shape),
                "noAutofit" => props.autofit = Some(Autofit::None),
                _ => {}
            }
        }
        props
    }

    pub fn merge(&mut self, other: &BodyProps) {
        for side in 0..4 {
            if other.insets[side].is_some() {
                self.insets[side] = other.insets[side];
            }
        }
        macro_rules! take {
            ($($field:ident),*) => {
                $(if other.$field.is_some() { self.$field = other.$field.clone(); })*
            };
        }
        take!(anchor, center, wrap, vertical, autofit, rotation, columns);
    }
}

/// What a text body inherits from outside itself.
#[derive(Clone, Debug, Default)]
pub struct Inherited {
    pub levels: Levels,
    pub body: BodyProps,
    /// The text colour a shape style's `fontRef` gives.
    pub color: Option<Color>,
    /// The font a shape style's `fontRef` names.
    pub font: Option<String>,
    /// The slide number, for `slidenum` fields.
    pub slide_number: Option<usize>,
}

/// An auto-number label in a DrawingML scheme.
fn auto_number(scheme: &str, n: i64) -> String {
    use crate::word::numbering::format_number;
    let (format, open, close) = match scheme {
        "arabicPeriod" => ("decimal", "", "."),
        "arabicParenR" => ("decimal", "", ")"),
        "arabicParenBoth" => ("decimal", "(", ")"),
        "arabicPlain" => ("decimal", "", ""),
        "romanUcPeriod" => ("upperRoman", "", "."),
        "romanLcPeriod" => ("lowerRoman", "", "."),
        "romanUcParenR" => ("upperRoman", "", ")"),
        "romanLcParenR" => ("lowerRoman", "", ")"),
        "romanLcParenBoth" => ("lowerRoman", "(", ")"),
        "alphaUcPeriod" => ("upperLetter", "", "."),
        "alphaLcPeriod" => ("lowerLetter", "", "."),
        "alphaUcParenR" => ("upperLetter", "", ")"),
        "alphaLcParenR" => ("lowerLetter", "", ")"),
        "alphaLcParenBoth" => ("lowerLetter", "(", ")"),
        "alphaUcParenBoth" => ("upperLetter", "(", ")"),
        _ => ("decimal", "", "."),
    };
    format!("{open}{}{close}", format_number(n, format))
}

/// The font families for a run, with theme references resolved.
fn families(ctx: &Ctx<'_>, props: &RunProps, fallback: Option<&str>) -> Vec<String> {
    let resolve = |name: &Option<String>| -> Option<String> {
        let name = name.as_deref()?;
        if name.starts_with('+') {
            ctx.theme.font(name).map(str::to_owned)
        } else {
            Some(name.to_owned())
        }
    };
    // The Latin font, else the inherited one, else the theme's body font.
    let primary: Vec<String> = [
        resolve(&props.latin),
        fallback.map(str::to_owned),
        ctx.theme.font("+mn-lt").map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .filter(|name| !name.is_empty())
    .take(1)
    .collect();
    let scripts: Vec<String> = [resolve(&props.east_asian), resolve(&props.complex)]
        .into_iter()
        .flatten()
        .collect();
    crate::fonts::chain(&primary, &scripts)
}

fn run_style(
    ctx: &mut Ctx<'_>,
    props: &RunProps,
    base: &Style,
    inherited: &Inherited,
    scale: f32,
) -> Style {
    let mut style = base.inherit();
    style.display = Display::Inline;
    let names = families(ctx, props, inherited.font.as_deref());
    style.family = ctx.fonts.intern(names);
    let mut size = props.size.unwrap_or(18.0) * scale * 4.0 / 3.0;
    style.weight = if props.bold == Some(true) { 700 } else { 400 };
    style.italic = props.italic == Some(true);
    if let Some(raise) = props.baseline.filter(|raise| *raise != 0.0) {
        // PowerPoint scales superscripts and subscripts to about two thirds.
        style.vertical_align = VAlign::Px(raise * size);
        size *= 0.67;
    }
    style.font_size = size.max(0.5);
    style.color = props.color.or(inherited.color).unwrap_or(Color::BLACK);
    style.decoration = Decoration {
        underline: props.underline == Some(true),
        overline: false,
        line_through: props.strike == Some(true),
    };
    style.background = props.highlight.unwrap_or(Color::TRANSPARENT);
    style.transform = match props.caps.as_deref() {
        Some("all") => Transform::Upper,
        _ => Transform::None,
    };
    style.letter_spacing = props.spacing.map_or(0.0, |pt| pt * 4.0 / 3.0);
    style
}

fn spacing_px(spacing: Option<Spacing>, size: f32) -> f32 {
    match spacing {
        Some(Spacing::Points(points)) => points * 4.0 / 3.0,
        Some(Spacing::Percent(share)) => share * size * 1.2,
        None => 0.0,
    }
}

/// The paragraphs of a text body as blocks, and the body's own properties.
pub fn blocks(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    tx_body: NodeId,
    inherited: &Inherited,
) -> (Vec<Block>, BodyProps) {
    let mut body = inherited.body.clone();
    if let Some(node) = xml.child(tx_body, Ns::A, "bodyPr") {
        body.merge(&BodyProps::parse(xml, node));
    }
    let mut levels = inherited.levels.clone();
    if let Some(list) = xml.child(tx_body, Ns::A, "lstStyle") {
        levels.merge(&Levels::parse(ctx, xml, list));
    }
    let (scale, reduction) = match body.autofit {
        Some(Autofit::Normal {
            scale,
            line_reduction,
        }) => (scale, line_reduction),
        _ => (1.0, 0.0),
    };
    let base = {
        let mut style =
            pdf_compose::print::Style::new(ctx.fonts.intern(vec!["helvetica neue".into()]));
        style.display = Display::Block;
        style.white_space = WhiteSpace::Office;
        style.strut = false;
        style
    };
    let mut out = Vec::new();
    // Auto-number counters per level.
    let mut counters: [Option<(String, i64)>; 9] = Default::default();
    for paragraph in xml.children_named(tx_body, Ns::A, "p") {
        let ppr = xml.child(paragraph, Ns::A, "pPr");
        let level = ppr
            .and_then(|p| xml.attr(p, Ns::None, "lvl"))
            .and_then(|l| l.parse::<usize>().ok())
            .unwrap_or(0)
            .min(8);
        let mut para = levels.levels[level].clone();
        if let Some(ppr) = ppr {
            para.merge(&parse_para(ctx, xml, ppr));
        }
        let end_props = xml
            .child(paragraph, Ns::A, "endParaRPr")
            .map(|node| parse_run(ctx, xml, node));
        let first_size = xml
            .children(paragraph)
            .find(|&child| xml.local(child) == "r")
            .and_then(|r| xml.child(r, Ns::A, "rPr"))
            .and_then(|rpr| xml.attr(rpr, Ns::None, "sz"))
            .and_then(|sz| sz.parse::<f32>().ok())
            .map(|sz| sz / 100.0)
            .or(end_props.as_ref().and_then(|p| p.size))
            .or(para.run.size)
            .unwrap_or(18.0);
        let size_px = first_size * scale * 4.0 / 3.0;
        let mut style = base.clone();
        let rtl = para.rtl == Some(true);
        style.rtl = rtl;
        style.text_align = match para.align.as_deref() {
            Some("ctr") => TextAlign::Center,
            Some("r") => TextAlign::Right,
            Some("just" | "dist" | "justLow" | "thaiDist") => TextAlign::Justify,
            _ if rtl => TextAlign::Start,
            _ => TextAlign::Left,
        };
        let left = para.left.unwrap_or(0.0);
        let indent = para.indent.unwrap_or(0.0);
        style.margin = [
            Len::Px(0.0),
            Len::Px(para.right.unwrap_or(0.0)),
            Len::Px(0.0),
            Len::Px(left),
        ];
        style.text_indent = Len::Px(indent);
        style.line_height = match para.line {
            Some(Spacing::Percent(share)) => LineHeight::Font((share - reduction).max(0.1)),
            Some(Spacing::Points(points)) => LineHeight::Exact(points * 4.0 / 3.0 * scale),
            None => LineHeight::Font((1.0 - reduction).max(0.1)),
        };
        let mut tabs = para.tabs.clone().unwrap_or_default();
        if indent < 0.0 {
            tabs.push(TabStop {
                position: 0.0,
                align: TabAlign::Left,
                leader: Leader::None,
            });
        }
        tabs.sort_by(|a, b| a.position.total_cmp(&b.position));
        style.tabs = Rc::from(tabs);
        style.tab_interval = para.tab_size.unwrap_or(96.0);
        style.tab_origin = -left;
        style.padding = [
            Len::Px(spacing_px(para.before, size_px)),
            Len::Px(0.0),
            Len::Px(spacing_px(para.after, size_px)),
            Len::Px(0.0),
        ];
        let block_style = Rc::new(style);
        let mut inlines = Vec::new();
        let has_text = xml
            .children(paragraph)
            .any(|child| matches!(xml.local(child), "r" | "fld"));
        // The bullet or number, when the paragraph has text.
        match (&para.bullet.kind, has_text) {
            (Some(BulletKind::Char(text)), true) if !text.is_empty() => {
                counters[level] = None;
                let mut props = para.run.clone();
                if let Some(font) = &para.bullet.font {
                    props.latin = Some(font.clone());
                }
                if let Some(color) = para.bullet.color {
                    props.color = Some(color);
                }
                let mut bullet_style = run_style(ctx, &props, &block_style, inherited, scale);
                bullet_style.font_size = size_px * para.bullet.size.unwrap_or(1.0);
                let font = para.bullet.font.clone().unwrap_or_default();
                let text: String = text
                    .chars()
                    .map(|ch| crate::fonts::symbol_char(&font, ch as u32).unwrap_or(ch))
                    .collect();
                let bullet_style = Rc::new(bullet_style);
                inlines.push(Inline::Text(text, Rc::clone(&bullet_style)));
                inlines.push(Inline::Text("\t".into(), bullet_style));
            }
            (Some(BulletKind::AutoNumber { scheme, start }), true) => {
                let next = match &counters[level] {
                    Some((known, n)) if known == scheme => n + 1,
                    _ => *start,
                };
                counters[level] = Some((scheme.clone(), next));
                for deeper in counters.iter_mut().skip(level + 1) {
                    *deeper = None;
                }
                let mut props = para.run.clone();
                if let Some(color) = para.bullet.color {
                    props.color = Some(color);
                }
                let mut number_style = run_style(ctx, &props, &block_style, inherited, scale);
                number_style.font_size = size_px * para.bullet.size.unwrap_or(1.0);
                let number_style = Rc::new(number_style);
                inlines.push(Inline::Text(
                    auto_number(scheme, next),
                    Rc::clone(&number_style),
                ));
                inlines.push(Inline::Text("\t".into(), number_style));
            }
            _ => {}
        }
        for child in xml.children(paragraph) {
            match xml.local(child) {
                "r" | "fld" => {
                    let mut props = para.run.clone();
                    if let Some(rpr) = xml.child(child, Ns::A, "rPr") {
                        props.merge(&parse_run(ctx, xml, rpr));
                    }
                    let mut text: String = xml
                        .children_named(child, Ns::A, "t")
                        .map(|t| xml.text(t).into_owned())
                        .collect();
                    if xml.local(child) == "fld"
                        && xml
                            .attr(child, Ns::None, "type")
                            .is_some_and(|kind| kind == "slidenum")
                        && let Some(number) = inherited.slide_number
                    {
                        text = number.to_string();
                    }
                    if text.is_empty() {
                        continue;
                    }
                    // Text in a symbol font, and private-use characters drawn from the
                    // run's symbol font, become the Unicode characters they show.
                    let is_symbol = |font: &str| {
                        let lower = font.to_lowercase();
                        lower == "symbol"
                            || lower.starts_with("wingdings")
                            || lower.starts_with("webdings")
                    };
                    if let Some(font) = props.latin.as_deref().filter(|font| is_symbol(font)) {
                        text = text
                            .chars()
                            .map(|ch| crate::fonts::symbol_char(font, ch as u32).unwrap_or(ch))
                            .collect();
                    } else if text
                        .chars()
                        .any(|ch| (0xF000..=0xF0FF).contains(&(ch as u32)))
                    {
                        let font = props.symbol.as_deref().unwrap_or("Symbol");
                        text = text
                            .chars()
                            .map(|ch| {
                                let code = ch as u32;
                                if (0xF000..=0xF0FF).contains(&code) {
                                    crate::fonts::symbol_char(font, code).unwrap_or(ch)
                                } else {
                                    ch
                                }
                            })
                            .collect();
                    }
                    let style = Rc::new(run_style(ctx, &props, &block_style, inherited, scale));
                    let marks = Marks {
                        link: props.link.clone().map(Link::Uri),
                        ..Marks::default()
                    };
                    inlines.push(Inline::Open(Rc::clone(&style), marks));
                    let small = props.caps.as_deref() == Some("small");
                    if small {
                        let mut small_style = (*style).clone();
                        small_style.transform = Transform::Upper;
                        small_style.font_size *= 0.8;
                        inlines.push(Inline::Text(text, Rc::new(small_style)));
                    } else {
                        inlines.push(Inline::Text(text, Rc::clone(&style)));
                    }
                    inlines.push(Inline::Close);
                }
                "br" => {
                    let mut props = para.run.clone();
                    if let Some(rpr) = xml.child(child, Ns::A, "rPr") {
                        props.merge(&parse_run(ctx, xml, rpr));
                    }
                    let style = Rc::new(run_style(ctx, &props, &block_style, inherited, scale));
                    inlines.push(Inline::Break(style));
                }
                _ => {}
            }
        }
        let mut mark = para.run.clone();
        if let Some(end) = &end_props {
            mark.merge(end);
        }
        let mark_style = Rc::new(run_style(ctx, &mark, &block_style, inherited, scale));
        inlines.push(Inline::Strut(mark_style));
        out.push(Block::new(block_style, Kind::Inline(inlines)));
    }
    (out, body)
}

/// A text body laid out in `rect` (x, y, w, h): its items, placed by the body's insets,
/// anchoring, and rotation.
pub fn layout(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    tx_body: NodeId,
    inherited: &Inherited,
    rect: [f32; 4],
) -> Vec<Item> {
    let (blocks, body) = blocks(ctx, xml, tx_body, inherited);
    if blocks.is_empty() {
        return Vec::new();
    }
    let [x, y, w, h] = rect;
    let inset = |side: usize, default: f32| body.insets[side].unwrap_or(default);
    let (left, top, right, bottom) = (inset(0, 9.6), inset(1, 4.8), inset(2, 9.6), inset(3, 4.8));
    let vertical = body
        .vertical
        .as_deref()
        .is_some_and(|v| matches!(v, "vert" | "eaVert" | "vert270" | "wordArtVert"));
    let (box_w, box_h) = if vertical { (h, w) } else { (w, h) };
    let wraps = body.wrap != Some(false);
    let width = if wraps {
        (box_w - left - right).max(1.0)
    } else {
        1.0e5
    };
    let mut style = Style::new(ctx.fonts.intern(vec!["helvetica neue".into()]));
    style.display = Display::Block;
    let block = Block::new(Rc::new(style), Kind::Flow(blocks));
    let laid = measure(ctx.fonts, ctx.images, &block, width);
    let free = box_h - top - bottom - laid.height;
    let shift = match body.anchor.as_deref() {
        Some("ctr") => free / 2.0,
        Some("b") => free,
        _ => 0.0,
    };
    // Unwrapped text centres on the box when its paragraphs are centred.
    let x_shift = if wraps {
        0.0
    } else {
        let used = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        let all_centered = xml.children_named(tx_body, Ns::A, "p").all(|p| {
            xml.child(p, Ns::A, "pPr")
                .and_then(|ppr| xml.attr(ppr, Ns::None, "algn"))
                .is_some_and(|a| a == "ctr")
        });
        if all_centered {
            // Centred unwrapped lines were laid out around the huge width's middle.
            (box_w - left - right) / 2.0 - width / 2.0
        } else {
            let _ = used;
            0.0
        }
    };
    let mut group = Group::at(left + x_shift, top + shift, laid.items);
    let mut outer = Group::at(x, y, Vec::new());
    if vertical {
        let rotate = if body.vertical.as_deref() == Some("vert270") {
            Matrix::rotate(-90.0).then(&Matrix::translate(0.0, h))
        } else {
            Matrix::rotate(90.0).then(&Matrix::translate(w, 0.0))
        };
        outer.transform = rotate;
    }
    if let Some(rotation) = body.rotation.filter(|r| *r != 0.0) {
        let center = Matrix::translate(-w / 2.0, -h / 2.0)
            .then(&Matrix::rotate(rotation))
            .then(&Matrix::translate(w / 2.0, h / 2.0));
        outer.transform = outer.transform.then(&center);
    }
    group.page_x = false;
    outer.items = vec![Item::Group(Box::new(group))];
    vec![Item::Group(Box::new(outer))]
}

/// A SmartArt diagram drawn from the drawing PowerPoint and Word store beside its data.
/// `rel_ids` is the `dgm:relIds` element of the graphic frame.
pub fn diagram(ctx: &mut Ctx<'_>, frame: &Xml, rel_ids: NodeId) -> Vec<Item> {
    let missing = |ctx: &mut Ctx<'_>| {
        ctx.warnings
            .note("a SmartArt diagram without its stored drawing is not drawn");
        Vec::new()
    };
    // The data part names its drawing by a relationship of the part holding the frame.
    let data = frame
        .attr(rel_ids, Ns::R, "dm")
        .and_then(|id| ctx.rels.get(&id).map(|rel| rel.target.clone()));
    let from_data = data.as_deref().and_then(|data| {
        let xml = ctx.package.xml(data).ok()?;
        let id = xml
            .descendants(xml.root())
            .find(|&node| xml.local(node) == "dataModelExt")
            .and_then(|node| xml.attr(node, Ns::None, "relId"))?;
        ctx.rels.get(&id).map(|rel| rel.target.clone())
    });
    let Some(drawing) = from_data else {
        return missing(ctx);
    };
    let Ok(xml) = ctx.package.xml(&drawing) else {
        return missing(ctx);
    };
    let drawing_rels = ctx.package.rels(&drawing).unwrap_or_default();
    let Some(tree) = xml
        .children(xml.root())
        .find(|&child| xml.local(child) == "spTree")
    else {
        return Vec::new();
    };
    let mut inner = Ctx {
        theme: ctx.theme,
        color_map: ctx.color_map,
        package: ctx.package,
        part: &drawing,
        rels: &drawing_rels,
        fonts: &mut *ctx.fonts,
        images: &mut *ctx.images,
        cache: &mut *ctx.cache,
        warnings: &mut *ctx.warnings,
    };
    crate::shapes::tree(&mut inner, &xml, tree, &Inherited::default())
}
