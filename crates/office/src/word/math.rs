//! Office Math (OMML) laid out as boxes: fractions, scripts, radicals, large operators,
//! delimiters, accents, bars, limits, matrices, and equation arrays.

use std::rc::Rc;

use pdf_compose::print::{
    Block, Color, Display, Fixed, Group, Inline, Item, Kind, Matrix, Paint, Path, Shape, Style,
    TextAlign, WhiteSpace, measure,
};

use crate::xml::{NodeId, Ns};

use super::build::{Builder, Para};

/// A laid-out piece of an equation: its width, its extent above and below the baseline,
/// and its items with the baseline at y = `ascent`.
struct MathBox {
    width: f32,
    ascent: f32,
    descent: f32,
    items: Vec<Item>,
}

impl MathBox {
    fn empty() -> Self {
        Self {
            width: 0.0,
            ascent: 0.0,
            descent: 0.0,
            items: Vec::new(),
        }
    }

    fn height(&self) -> f32 {
        self.ascent + self.descent
    }

    /// The box's items with its top-left corner at (x, y).
    fn at(&self, x: f32, y: f32) -> Item {
        Item::Group(Box::new(Group::at(x, y, self.items.clone())))
    }
}

/// Boxes side by side on one baseline.
fn row(boxes: Vec<MathBox>) -> MathBox {
    let ascent = boxes.iter().map(|b| b.ascent).fold(0.0, f32::max);
    let descent = boxes.iter().map(|b| b.descent).fold(0.0, f32::max);
    let mut items = Vec::new();
    let mut x = 0.0;
    for b in &boxes {
        items.push(b.at(x, ascent - b.ascent));
        x += b.width;
    }
    MathBox {
        width: x,
        ascent,
        descent,
        items,
    }
}

fn rule(x: f32, y: f32, w: f32, h: f32, color: Color) -> Item {
    Item::Path {
        x,
        y,
        shape: Rc::new(Shape {
            path: Path::rect(0.0, 0.0, w, h),
            fill: Some(Paint::Solid(color)),
            even_odd: false,
            stroke: None,
        }),
    }
}

impl Builder<'_, '_> {
    pub(super) fn math(&mut self, node: NodeId, state: &mut Para) {
        let xml = self.xml;
        let size = state.base.font_size;
        let color = Color::BLACK;
        let equations: Vec<NodeId> = if xml.local(node) == "oMathPara" {
            xml.children_named(node, Ns::M, "oMath").collect()
        } else {
            vec![node]
        };
        for equation in equations {
            let laid = self.math_children(equation, size, color, &state.base);
            state.inlines.push(Inline::Fixed(
                Rc::new(Fixed {
                    width: laid.width,
                    height: laid.height(),
                    baseline: laid.ascent,
                    items: laid.items,
                }),
                Rc::clone(&state.base),
            ));
        }
    }

    /// The math elements under `node` laid out in a row.
    fn math_children(&mut self, node: NodeId, size: f32, color: Color, base: &Style) -> MathBox {
        let xml = self.xml;
        let boxes: Vec<MathBox> = xml
            .children(node)
            .filter(|&child| xml.ns(child) == Ns::M && !xml.local(child).ends_with("Pr"))
            .map(|child| self.math_node(child, size, color, base))
            .collect();
        row(boxes)
    }

    /// The named argument (`m:e`, `m:num`, ...) of a math element, laid out.
    fn argument(
        &mut self,
        node: NodeId,
        name: &str,
        size: f32,
        color: Color,
        base: &Style,
    ) -> MathBox {
        let xml = self.xml;
        match xml.child(node, Ns::M, name) {
            Some(child) => self.math_children(child, size, color, base),
            None => MathBox::empty(),
        }
    }

    /// A property value (`m:chr`, `m:begChr`, ...) of an element's property block.
    fn math_prop(&self, node: NodeId, block: &str, name: &str) -> Option<String> {
        let xml = self.xml;
        xml.child(node, Ns::M, block)
            .and_then(|pr| xml.child(pr, Ns::M, name))
            .map(|prop| {
                xml.attr(prop, Ns::M, "val")
                    .or_else(|| xml.attr_any(prop, "val"))
                    .map_or_else(String::new, |v| v.into_owned())
            })
    }

    /// Text in the math font, upright or italic.
    fn math_text(
        &mut self,
        text: &str,
        size: f32,
        italic: bool,
        color: Color,
        base: &Style,
    ) -> MathBox {
        if text.is_empty() {
            return MathBox::empty();
        }
        let mut style = base.inherit();
        style.family = self.fonts.intern(vec![
            "cambria math".into(),
            "stix two text".into(),
            "times new roman".into(),
        ]);
        style.display = Display::Block;
        style.font_size = size;
        style.italic = italic;
        style.weight = 400;
        style.color = color;
        style.white_space = WhiteSpace::Pre;
        style.text_align = TextAlign::Left;
        style.margin = [pdf_compose::print::Len::Px(0.0); 4];
        style.padding = [pdf_compose::print::Len::Px(0.0); 4];
        style.text_indent = pdf_compose::print::Len::Px(0.0);
        style.line_height = pdf_compose::print::LineHeight::Normal;
        style.strut = true;
        style.background = Color::TRANSPARENT;
        style.decoration = pdf_compose::print::Decoration::default();
        style.vertical_align = pdf_compose::print::VAlign::Baseline;
        let style = Rc::new(style);
        let block = Block::new(
            Rc::clone(&style),
            Kind::Inline(vec![Inline::Text(text.to_owned(), style)]),
        );
        let laid = measure(self.fonts, self.images, &block, 1.0e5);
        let width = laid
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Text { x, width, .. } => Some(x + width),
                _ => None,
            })
            .fold(0.0, f32::max);
        MathBox {
            width,
            ascent: laid.baseline,
            descent: (laid.height - laid.baseline).max(0.0),
            items: laid.items,
        }
    }

    fn math_node(&mut self, node: NodeId, size: f32, color: Color, base: &Style) -> MathBox {
        if pdf_host::stack::check().is_err() {
            return MathBox::empty();
        }
        let xml = self.xml;
        let gap = size * 0.12;
        let axis = size * 0.25;
        let thin = (size * 0.06).max(0.5);
        match xml.local(node) {
            "r" => {
                let plain = xml.child(node, Ns::M, "rPr").is_some_and(|pr| {
                    xml.child(pr, Ns::M, "nor").is_some()
                        || xml
                            .child(pr, Ns::M, "sty")
                            .and_then(|s| xml.attr(s, Ns::M, "val"))
                            .is_some_and(|v| v == "p")
                });
                let text: String = xml
                    .children_named(node, Ns::M, "t")
                    .map(|t| xml.text(t).into_owned())
                    .collect();
                // Single Latin letters are variables, set in italics.
                let italic = !plain
                    && text.chars().count() == 1
                    && text.chars().all(|c| c.is_alphabetic() && c.is_ascii());
                self.math_text(&text, size, italic, color, base)
            }
            "f" => {
                let kind = self.math_prop(node, "fPr", "type");
                let num = self.argument(node, "num", size * 0.85, color, base);
                let den = self.argument(node, "den", size * 0.85, color, base);
                if matches!(kind.as_deref(), Some("lin" | "skw")) {
                    let slash = self.math_text("/", size, false, color, base);
                    return row(vec![num, slash, den]);
                }
                let width = num.width.max(den.width) + gap * 2.0;
                let ascent = axis + thin / 2.0 + gap + num.height();
                let descent = (den.height() + gap + thin / 2.0 - axis).max(0.0);
                let bar_y = ascent - axis - thin / 2.0;
                let mut items = vec![
                    num.at((width - num.width) / 2.0, 0.0),
                    den.at((width - den.width) / 2.0, bar_y + thin + gap),
                ];
                if kind.as_deref() != Some("noBar") {
                    items.push(rule(0.0, bar_y, width, thin, color));
                }
                MathBox {
                    width,
                    ascent,
                    descent,
                    items,
                }
            }
            "sSup" | "sSub" | "sSubSup" | "sPre" => {
                let body = self.argument(node, "e", size, color, base);
                let sup = self.argument(node, "sup", size * 0.7, color, base);
                let sub = self.argument(node, "sub", size * 0.7, color, base);
                let raise = size * 0.45;
                let lower = size * 0.2;
                let scripts_width = sup.width.max(sub.width);
                let ascent = body.ascent.max(raise + sup.ascent);
                let descent = body.descent.max(lower + sub.descent);
                let pre = xml.local(node) == "sPre";
                let (body_x, script_x) = if pre {
                    (scripts_width, 0.0)
                } else {
                    (0.0, body.width + size * 0.05)
                };
                let mut items = vec![body.at(body_x, ascent - body.ascent)];
                if sup.width > 0.0 {
                    items.push(sup.at(script_x, ascent - raise - sup.ascent));
                }
                if sub.width > 0.0 {
                    items.push(sub.at(script_x, ascent + lower - sub.ascent));
                }
                MathBox {
                    width: body.width + scripts_width + size * 0.05,
                    ascent,
                    descent,
                    items,
                }
            }
            "rad" => {
                let body = self.argument(node, "e", size, color, base);
                let degree = self.argument(node, "deg", size * 0.6, color, base);
                let hide_degree = self
                    .math_prop(node, "radPr", "degHide")
                    .is_some_and(|v| v != "0" && v != "off");
                let sign_width = size * 0.6;
                let top = body.ascent + gap;
                let height = top + body.descent;
                let left = if hide_degree || degree.width == 0.0 {
                    0.0
                } else {
                    (degree.width - sign_width * 0.4).max(0.0)
                };
                let mut path = Path::new();
                path.move_to(left, height * 0.55);
                path.line_to(left + sign_width * 0.3, height * 0.45);
                path.line_to(left + sign_width * 0.55, height);
                path.line_to(left + sign_width, 0.0);
                path.line_to(left + sign_width + body.width + gap, 0.0);
                let mut items = vec![Item::Path {
                    x: 0.0,
                    y: 0.0,
                    shape: Rc::new(Shape {
                        path,
                        fill: None,
                        even_odd: false,
                        stroke: Some(pdf_compose::print::Stroke {
                            color,
                            width: thin,
                            dash: Vec::new(),
                            cap: pdf_compose::print::Cap::Butt,
                            join: pdf_compose::print::Join::Miter,
                        }),
                    }),
                }];
                items.push(body.at(left + sign_width, top - body.ascent));
                if !hide_degree && degree.width > 0.0 {
                    items.push(degree.at(0.0, height * 0.45 - degree.height()));
                }
                MathBox {
                    width: left + sign_width + body.width + gap,
                    ascent: top,
                    descent: body.descent,
                    items,
                }
            }
            "nary" => {
                let symbol = self
                    .math_prop(node, "naryPr", "chr")
                    .filter(|chr| !chr.is_empty())
                    .unwrap_or_else(|| "∫".into());
                let under = self.math_prop(node, "naryPr", "limLoc").as_deref() == Some("undOvr")
                    || matches!(symbol.as_str(), "∑" | "∏" | "∐" | "⋃" | "⋂" | "⋁" | "⋀");
                let operator = self.math_text(&symbol, size * 1.4, false, color, base);
                let sub = self.argument(node, "sub", size * 0.7, color, base);
                let sup = self.argument(node, "sup", size * 0.7, color, base);
                let body = self.argument(node, "e", size, color, base);
                let op = if under {
                    let width = operator.width.max(sub.width).max(sup.width);
                    let ascent = operator.ascent + sup.height();
                    let mut items = vec![operator.at((width - operator.width) / 2.0, sup.height())];
                    items.push(sup.at((width - sup.width) / 2.0, 0.0));
                    items.push(sub.at((width - sub.width) / 2.0, sup.height() + operator.height()));
                    MathBox {
                        width,
                        ascent,
                        descent: operator.descent + sub.height(),
                        items,
                    }
                } else {
                    let width = operator.width + sub.width.max(sup.width);
                    let ascent = operator.ascent;
                    let items = vec![
                        operator.at(0.0, 0.0),
                        sup.at(operator.width, 0.0),
                        sub.at(operator.width, operator.height() - sub.height()),
                    ];
                    MathBox {
                        width,
                        ascent,
                        descent: operator.descent,
                        items,
                    }
                };
                let space = MathBox {
                    width: size * 0.15,
                    ..MathBox::empty()
                };
                row(vec![op, space, body])
            }
            "d" => {
                let begin = self
                    .math_prop(node, "dPr", "begChr")
                    .unwrap_or_else(|| "(".into());
                let end = self
                    .math_prop(node, "dPr", "endChr")
                    .unwrap_or_else(|| ")".into());
                let separator = self
                    .math_prop(node, "dPr", "sepChr")
                    .unwrap_or_else(|| "|".into());
                let mut parts = Vec::new();
                let elements: Vec<NodeId> = xml.children_named(node, Ns::M, "e").collect();
                for (index, element) in elements.iter().enumerate() {
                    if index > 0 {
                        parts.push(self.math_text(&separator, size, false, color, base));
                    }
                    parts.push(self.math_children(*element, size, color, base));
                }
                let content = row(parts);
                let open = self.delimiter(&begin, &content, size, color, base);
                let close = self.delimiter(&end, &content, size, color, base);
                row(vec![open, content, close])
            }
            "func" => {
                let name = self.argument(node, "fName", size, color, base);
                let space = MathBox {
                    width: size * 0.15,
                    ..MathBox::empty()
                };
                let body = self.argument(node, "e", size, color, base);
                row(vec![name, space, body])
            }
            "acc" => {
                let accent = self
                    .math_prop(node, "accPr", "chr")
                    .unwrap_or_else(|| "\u{302}".into());
                let accent = match accent.as_str() {
                    "\u{302}" => "^".to_owned(),
                    "\u{303}" => "~".to_owned(),
                    "\u{304}" | "\u{305}" => "¯".to_owned(),
                    "\u{307}" => "˙".to_owned(),
                    "\u{308}" => "¨".to_owned(),
                    "\u{20d7}" => "→".to_owned(),
                    other => other.to_owned(),
                };
                let body = self.argument(node, "e", size, color, base);
                let mark = self.math_text(&accent, size * 0.8, false, color, base);
                let lift = mark.height() * 0.45;
                let width = body.width.max(mark.width);
                MathBox {
                    width,
                    ascent: body.ascent + lift,
                    descent: body.descent,
                    items: vec![
                        body.at((width - body.width) / 2.0, lift),
                        mark.at((width - mark.width) / 2.0, lift - mark.ascent * 0.6),
                    ],
                }
            }
            "bar" => {
                let body = self.argument(node, "e", size, color, base);
                let top = self.math_prop(node, "barPr", "pos").as_deref() != Some("bot");
                let mut items = vec![body.at(0.0, if top { gap + thin } else { 0.0 })];
                let (ascent, descent) = if top {
                    items.push(rule(0.0, 0.0, body.width, thin, color));
                    (body.ascent + gap + thin, body.descent)
                } else {
                    items.push(rule(0.0, body.height() + gap, body.width, thin, color));
                    (body.ascent, body.descent + gap + thin)
                };
                MathBox {
                    width: body.width,
                    ascent,
                    descent,
                    items,
                }
            }
            "groupChr" | "limLow" | "limUpp" => {
                let body = self.argument(node, "e", size, color, base);
                let (other, above) = match xml.local(node) {
                    "limLow" => (self.argument(node, "lim", size * 0.7, color, base), false),
                    "limUpp" => (self.argument(node, "lim", size * 0.7, color, base), true),
                    _ => {
                        let chr = self
                            .math_prop(node, "groupChrPr", "chr")
                            .unwrap_or_else(|| "⏟".into());
                        let top =
                            self.math_prop(node, "groupChrPr", "pos").as_deref() == Some("top");
                        (self.math_text(&chr, size, false, color, base), top)
                    }
                };
                let width = body.width.max(other.width);
                if above {
                    MathBox {
                        width,
                        ascent: body.ascent + other.height(),
                        descent: body.descent,
                        items: vec![
                            other.at((width - other.width) / 2.0, 0.0),
                            body.at((width - body.width) / 2.0, other.height()),
                        ],
                    }
                } else {
                    MathBox {
                        width,
                        ascent: body.ascent,
                        descent: body.descent + other.height(),
                        items: vec![
                            body.at((width - body.width) / 2.0, 0.0),
                            other.at((width - other.width) / 2.0, body.height()),
                        ],
                    }
                }
            }
            "m" | "eqArr" => {
                let rows: Vec<Vec<MathBox>> = if xml.local(node) == "m" {
                    xml.children_named(node, Ns::M, "mr")
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|mr| {
                            xml.children_named(mr, Ns::M, "e")
                                .collect::<Vec<_>>()
                                .into_iter()
                                .map(|e| self.math_children(e, size, color, base))
                                .collect()
                        })
                        .collect()
                } else {
                    xml.children_named(node, Ns::M, "e")
                        .collect::<Vec<_>>()
                        .into_iter()
                        .map(|e| vec![self.math_children(e, size, color, base)])
                        .collect()
                };
                let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
                let mut widths = vec![0.0f32; columns];
                for row in &rows {
                    for (index, cell) in row.iter().enumerate() {
                        widths[index] = widths[index].max(cell.width);
                    }
                }
                let spacing = size * 0.6;
                let mut items = Vec::new();
                let mut y = 0.0;
                for row in &rows {
                    let ascent = row.iter().map(|c| c.ascent).fold(0.0, f32::max);
                    let descent = row.iter().map(|c| c.descent).fold(0.0, f32::max);
                    let mut x = 0.0;
                    for (index, cell) in row.iter().enumerate() {
                        let offset = if xml.local(node) == "m" {
                            (widths[index] - cell.width) / 2.0
                        } else {
                            0.0
                        };
                        items.push(cell.at(x + offset, y + ascent - cell.ascent));
                        x += widths[index] + spacing;
                    }
                    y += ascent + descent + gap;
                }
                let height = (y - gap).max(0.0);
                let width = widths.iter().sum::<f32>() + spacing * columns.saturating_sub(1) as f32;
                MathBox {
                    width,
                    ascent: height / 2.0 + axis,
                    descent: (height / 2.0 - axis).max(0.0),
                    items,
                }
            }
            "borderBox" => {
                let body = self.argument(node, "e", size, color, base);
                let width = body.width + gap * 2.0;
                let height = body.height() + gap * 2.0;
                let items = vec![
                    body.at(gap, gap),
                    Item::Path {
                        x: 0.0,
                        y: 0.0,
                        shape: Rc::new(Shape {
                            path: Path::rect(0.0, 0.0, width, height),
                            fill: None,
                            even_odd: false,
                            stroke: Some(pdf_compose::print::Stroke {
                                color,
                                width: thin,
                                dash: Vec::new(),
                                cap: pdf_compose::print::Cap::Butt,
                                join: pdf_compose::print::Join::Miter,
                            }),
                        }),
                    },
                ];
                MathBox {
                    width,
                    ascent: body.ascent + gap,
                    descent: body.descent + gap,
                    items,
                }
            }
            "phant" => {
                let body = self.argument(node, "e", size, color, base);
                MathBox {
                    items: Vec::new(),
                    ..body
                }
            }
            "box" => self.argument(node, "e", size, color, base),
            "e" | "oMath" => self.math_children(node, size, color, base),
            _ => {
                self.doc
                    .warn("an equation element is drawn as its text only");
                self.math_children(node, size, color, base)
            }
        }
    }

    /// A delimiter stretched to the height of `content`.
    fn delimiter(
        &mut self,
        text: &str,
        content: &MathBox,
        size: f32,
        color: Color,
        base: &Style,
    ) -> MathBox {
        if text.is_empty() {
            return MathBox::empty();
        }
        let glyph = self.math_text(text, size, false, color, base);
        let scale = (content.height() / glyph.height().max(1e-3)).max(1.0);
        if scale <= 1.05 {
            return glyph;
        }
        let mut group = Group::at(0.0, 0.0, glyph.items);
        group.transform = Matrix::scale(1.0, scale);
        MathBox {
            width: glyph.width,
            ascent: content.ascent,
            descent: content.descent,
            items: vec![Item::Group(Box::new(Group::at(
                0.0,
                content.ascent - glyph.ascent * scale,
                vec![Item::Group(Box::new(group))],
            )))],
        }
    }
}
