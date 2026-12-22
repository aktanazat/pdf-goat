//! WordprocessingML content as compose boxes: paragraphs with their runs, lists, tabs,
//! fields, links, bookmarks, and notes.

use std::rc::Rc;

use pdf_compose::print::{
    Block, BorderStyle, Break, Color, Decoration, Display, Fonts, Images, Inline, Kind, Len,
    LineHeight, Link, Marks, PageBox, Style, TabAlign, TabStop, TextAlign, Transform, VAlign,
    WhiteSpace,
};

use crate::fonts::symbol_char;
use crate::package::Rels;
use crate::xml::{NodeId, Ns, Xml};

use super::Doc;
use super::numbering::format_number;
use super::props::{
    Border, Borders, Justify, LineRule, ParaProps, RunFonts, RunProps, TabKind, Underline,
    VertAlign, WordColor, twips,
};

/// Page numbers for the header or footer being built.
#[derive(Clone, Debug)]
pub struct HeaderCtx {
    pub page: String,
    pub total: String,
}

/// The table style formatting a cell's content takes.
#[derive(Clone, Debug, Default)]
pub struct CellCtx {
    pub para: ParaProps,
    pub run: RunProps,
}

/// What spacing and borders between neighbouring paragraphs need to know.
#[derive(Clone, Debug, Default)]
pub struct ParaInfo {
    pub paragraph: bool,
    pub style: Option<String>,
    pub contextual: bool,
    /// The paragraph's border, as a key that equal borders share.
    pub border: Option<String>,
}

/// The blocks of one container: a section body, a cell, a note, or a text box.
#[derive(Default)]
pub struct Container {
    blocks: Vec<Block>,
    info: Vec<ParaInfo>,
}

impl Container {
    pub fn push(&mut self, block: Block, info: ParaInfo) {
        self.blocks.push(block);
        self.info.push(info);
    }

    /// The blocks, with contextual spacing removed between paragraphs of one style and
    /// paragraphs with the same border drawn in one box.
    pub fn finish(self) -> Vec<Block> {
        let Container { mut blocks, info } = self;
        for index in 1..blocks.len() {
            let (previous, next) = (&info[index - 1], &info[index]);
            if previous.paragraph
                && next.paragraph
                && previous.style == next.style
                && previous.style.is_some()
            {
                if previous.contextual {
                    spacing(&mut blocks[index - 1], None, Some(0.0));
                }
                if next.contextual {
                    spacing(&mut blocks[index], Some(0.0), None);
                }
            }
        }
        // Runs of paragraphs sharing a border become one bordered box.
        let mut out = Vec::with_capacity(blocks.len());
        let mut index = 0;
        let mut blocks: Vec<Option<Block>> = blocks.into_iter().map(Some).collect();
        while index < blocks.len() {
            let key = info[index].border.clone();
            let mut end = index + 1;
            if key.is_some() {
                while end < blocks.len() && info[end].border == key {
                    end += 1;
                }
            }
            if key.is_some() && end - index > 1 {
                let group: Vec<Block> = (index..end).filter_map(|i| blocks[i].take()).collect();
                out.push(join_bordered(group));
            } else if let Some(block) = blocks[index].take() {
                out.push(block);
            }
            index = end;
        }
        out
    }
}

/// Sets a paragraph block's spacing before or after: the padding of its outer box.
fn spacing(block: &mut Block, before: Option<f32>, after: Option<f32>) {
    let style = Rc::make_mut(&mut block.style);
    if let Some(before) = before {
        style.padding[0] = Len::Px(before);
    }
    if let Some(after) = after {
        style.padding[2] = Len::Px(after);
    }
}

/// Bordered paragraphs, each an outer box (spacing) around a bordered inner box, joined
/// into one outer box around one bordered box.
fn join_bordered(group: Vec<Block>) -> Block {
    let first_style = Rc::clone(&group[0].style);
    let mut inner_children = Vec::new();
    let mut border_style: Option<Rc<Style>> = None;
    for mut block in group {
        if let Kind::Flow(children) = &mut block.kind
            && children.len() == 1
            && let Some(mut inner) = children.pop()
        {
            if border_style.is_none() {
                border_style = Some(Rc::clone(&inner.style));
            }
            let style = Rc::make_mut(&mut inner.style);
            style.border_width = [0.0; 4];
            style.padding = [Len::Px(0.0); 4];
            style.background = Color::TRANSPARENT;
            inner_children.push(inner);
        } else {
            inner_children.push(block);
        }
    }
    let Some(border_style) = border_style else {
        return Block::new(first_style, Kind::Flow(inner_children));
    };
    let bordered = Block::new(border_style, Kind::Flow(inner_children));
    let mut outer = (*first_style).clone();
    outer.padding[2] = Len::Px(0.0);
    Block::new(Rc::new(outer), Kind::Flow(vec![bordered]))
}

/// One complex field being read.
struct Field {
    instruction: String,
    /// Past `separate`: the runs that follow are the field's result.
    result: bool,
    /// The result is replaced (page numbers) and the cached runs are skipped.
    replaced: bool,
    /// The field opened a link span that its end closes.
    link: bool,
}

/// A paragraph being read.
pub(super) struct Para {
    pub(super) inlines: Vec<Inline>,
    /// Pieces already split off at page or column breaks, with the break after each.
    pieces: Vec<(Vec<Inline>, Break)>,
    fields: Vec<Field>,
    /// Bookmarks to attach to the next text.
    anchors: Vec<String>,
    /// Bookmarks at the very start, attached to the block.
    block_anchors: Vec<String>,
    pub(super) text: String,
    /// Blocks that go before the paragraph: floating and wrapped drawings.
    pub(super) before: Vec<Block>,
    pub(super) base: Rc<Style>,
    pub(super) run_base: RunProps,
    /// Tab stops added by absolute position tabs.
    extra_tabs: Vec<TabStop>,
}

impl Para {
    fn has_content(&self) -> bool {
        self.inlines
            .iter()
            .any(|inline| !matches!(inline, Inline::Open(..) | Inline::Close | Inline::Strut(_)))
    }
}

/// Builds compose boxes from one part of a Word document.
pub struct Builder<'b, 'p> {
    pub doc: &'b Doc<'p>,
    pub xml: &'b Xml,
    pub part: &'b str,
    pub rels: &'b Rels,
    pub fonts: &'b mut Fonts,
    pub images: &'b mut Images,
    /// The page of the section being read, for drawings placed on it.
    pub page: PageBox,
    pub header: Option<HeaderCtx>,
    pub cell: Option<CellCtx>,
    /// Inside a note: the note's own number, for its `footnoteRef`.
    pub note: Option<String>,
}

impl<'b, 'p> Builder<'b, 'p> {
    pub fn new(
        doc: &'b Doc<'p>,
        xml: &'b Xml,
        part: &'b str,
        rels: &'b Rels,
        fonts: &'b mut Fonts,
        images: &'b mut Images,
        page: PageBox,
    ) -> Self {
        Self {
            doc,
            xml,
            part,
            rels,
            fonts,
            images,
            page,
            header: None,
            cell: None,
            note: None,
        }
    }

    /// A builder over another part of the same document, sharing fonts and images.
    pub fn sub<'s>(&'s mut self, xml: &'s Xml, part: &'s str, rels: &'s Rels) -> Builder<'s, 'p> {
        Builder {
            doc: self.doc,
            xml,
            part,
            rels,
            fonts: &mut *self.fonts,
            images: &mut *self.images,
            page: self.page,
            header: self.header.clone(),
            cell: None,
            note: None,
        }
    }

    /// Reads one block-level element into `out`.
    pub fn block(&mut self, node: NodeId, out: &mut Container) {
        if pdf_host::stack::check().is_err() {
            self.doc
                .warn("content nested deeper than the stack holds is not drawn");
            return;
        }
        let xml = self.xml;
        match (xml.ns(node), xml.local(node)) {
            (Ns::W, "p") => self.paragraph(node, out),
            (Ns::W, "tbl") => {
                if let Some(table) = self.table(node) {
                    out.push(table, ParaInfo::default());
                }
            }
            (Ns::W, "sdt") => {
                if let Some(content) = xml.child(node, Ns::W, "sdtContent") {
                    for child in xml.children(content) {
                        self.block(child, out);
                    }
                }
            }
            (Ns::W, "customXml" | "ins" | "moveTo" | "smartTag") => {
                for child in xml.children(node) {
                    self.block(child, out);
                }
            }
            (Ns::W, "altChunk") => self.doc.warn("imported content (altChunk) is not drawn"),
            (Ns::Mc, "AlternateContent") => {
                if let Some(choice) = self.alternate(node) {
                    for child in xml.children(choice) {
                        self.block(child, out);
                    }
                }
            }
            _ => {}
        }
    }

    /// The branch of an `mc:AlternateContent` this reader understands.
    pub fn alternate(&self, node: NodeId) -> Option<NodeId> {
        let xml = self.xml;
        for child in xml.children(node) {
            if xml.local(child) == "Choice" {
                let requires = xml.attr(child, Ns::None, "Requires").unwrap_or_default();
                let known = requires.split_whitespace().all(|prefix| {
                    matches!(
                        prefix,
                        "wps"
                            | "wpg"
                            | "wpc"
                            | "w14"
                            | "w15"
                            | "a14"
                            | "v"
                            | "m"
                            | "c14"
                            | "cx"
                            | "cx1"
                            | "cx2"
                            | "aink"
                            | "am3d"
                            | "w16se"
                            | "wpi"
                            | "a16"
                    )
                });
                if known {
                    return Some(child);
                }
            }
        }
        xml.children(node)
            .find(|&child| xml.local(child) == "Fallback")
    }

    /// Paragraph and mark run properties, as the style cascade gives them.
    fn resolve(
        &mut self,
        ppr: Option<NodeId>,
    ) -> (
        ParaProps,
        RunProps,
        Option<(String, super::numbering::Level)>,
    ) {
        let doc = self.doc;
        let direct = ppr.map_or_else(ParaProps::default, |node| {
            ParaProps::parse(self.xml, node, &doc.theme)
        });
        let style_id = direct
            .style
            .clone()
            .or_else(|| doc.styles.default_paragraph().map(str::to_owned));
        let (style_para, style_run) = style_id
            .as_deref()
            .map_or_else(Default::default, |id| doc.styles.paragraph(id));
        let mut para = doc.styles.para_defaults.clone();
        let mut run = doc.styles.run_defaults.clone();
        if let Some(cell) = &self.cell {
            para.merge(&cell.para);
            run.merge(&cell.run);
        }
        para.merge(&style_para);
        run.merge(&style_run);
        let num_id = direct.num_id.clone().or_else(|| style_para.num_id.clone());
        let level = direct.level.or(style_para.level).unwrap_or(0);
        let mut marker = None;
        if let Some(num) = num_id.filter(|num| num != "0") {
            let next = doc.numbering.borrow_mut().next(&num, level, &doc.styles);
            if let Some((label, level)) = next {
                // A list level's indents and tabs apply under the paragraph's own.
                let mut list = ParaProps {
                    left: level.para.left,
                    right: level.para.right,
                    first_line: level.para.first_line,
                    hanging: level.para.hanging,
                    tabs: level.para.tabs.clone(),
                    ..ParaProps::default()
                };
                if style_para.left.is_some() && direct.left.is_none() && style_id.is_some() {
                    // A style that indents keeps its indent over the list's.
                    list.left = None;
                    list.hanging = None;
                    list.first_line = None;
                }
                para.merge(&list);
                marker = Some((label, level));
            }
        }
        para.merge(&direct);
        para.style = style_id;
        (para, run, marker)
    }

    /// The run properties of a run, from its paragraph's and its own.
    fn run_props(&self, base: &RunProps, rpr: Option<NodeId>) -> RunProps {
        let mut props = base.clone();
        let Some(rpr) = rpr else {
            return props;
        };
        let direct = RunProps::parse(self.xml, rpr, &self.doc.theme);
        if let Some(style) = &direct.style {
            props.merge(&self.doc.styles.character(style));
        }
        props.merge(&direct);
        props
    }

    fn font_name(&self, name: &Option<String>) -> Option<String> {
        let name = name.as_deref()?;
        match name.strip_prefix('@') {
            Some(reference) => self.doc.theme.font(reference).map(str::to_owned),
            None => Some(name.to_owned()),
        }
    }

    /// The font families of a run, best first, ending with a like generic face.
    pub fn family(&mut self, fonts: &RunFonts, complex: bool) -> pdf_compose::print::FamilyId {
        let (primary, scripts) = if complex {
            (
                vec![&fonts.complex],
                vec![&fonts.ascii, &fonts.high_ansi, &fonts.east_asia],
            )
        } else {
            (
                vec![&fonts.ascii, &fonts.high_ansi],
                vec![&fonts.east_asia, &fonts.complex],
            )
        };
        let mut primary: Vec<String> = primary
            .into_iter()
            .filter_map(|n| self.font_name(n))
            .collect();
        if primary.is_empty() {
            primary.push(
                self.doc
                    .theme
                    .font("minorHAnsi")
                    .unwrap_or("Times New Roman")
                    .to_owned(),
            );
        }
        let scripts: Vec<String> = scripts
            .into_iter()
            .filter_map(|n| self.font_name(n))
            .collect();
        self.fonts.intern(crate::fonts::chain(&primary, &scripts))
    }

    /// The weight a run's font name carries (`Helvetica Light`), when it carries one.
    fn named_weight(&self, fonts: &RunFonts, complex: bool) -> Option<u16> {
        let name = if complex {
            &fonts.complex
        } else {
            &fonts.ascii
        };
        self.font_name(name)
            .and_then(|n| crate::fonts::weighted(&n))
            .map(|(_, w)| w)
    }

    /// The compose style of a run with `props` in a paragraph styled `base`.
    pub fn run_style(&mut self, props: &RunProps, base: &Style) -> Style {
        let mut style = base.inherit();
        style.display = Display::Inline;
        let complex = props.rtl == Some(true);
        style.family = self.family(&props.fonts, complex);
        let half_points = if complex {
            props.complex_size.or(props.size)
        } else {
            props.size
        }
        .unwrap_or(20.0);
        let mut size = half_points * 2.0 / 3.0;
        let bold = if complex {
            props.complex_bold.or(props.bold)
        } else {
            props.bold
        };
        let italic = if complex {
            props.complex_italic.or(props.italic)
        } else {
            props.italic
        };
        style.weight = match (bold, self.named_weight(&props.fonts, complex)) {
            (Some(true), named) => named.map_or(700, |w| w.max(700)),
            (_, Some(named)) => named,
            _ => 400,
        };
        style.italic = italic == Some(true);
        match props.vert_align {
            Some(VertAlign::Super) => {
                style.vertical_align = VAlign::Super;
                size *= 0.65;
            }
            Some(VertAlign::Sub) => {
                style.vertical_align = VAlign::Sub;
                size *= 0.65;
            }
            _ => {
                if let Some(raise) = props.position.filter(|raise| *raise != 0.0) {
                    style.vertical_align = VAlign::Px(raise * 2.0 / 3.0);
                }
            }
        }
        style.font_size = size.max(0.5);
        style.color = match props.color {
            Some(WordColor::Rgb(color)) => color,
            _ => Color::BLACK,
        };
        style.decoration = Decoration {
            underline: matches!(props.underline, Some(underline) if underline != Underline::None),
            overline: false,
            line_through: props.strike == Some(true) || props.double_strike == Some(true),
        };
        style.decoration_color = match props.underline_color {
            Some(WordColor::Rgb(color)) => Some(color),
            _ => None,
        };
        style.background = props
            .highlight
            .or(match props.shading {
                Some(WordColor::Rgb(color)) => Some(color),
                _ => None,
            })
            .unwrap_or(Color::TRANSPARENT);
        style.transform = if props.caps == Some(true) {
            Transform::Upper
        } else {
            Transform::None
        };
        style.letter_spacing = props.spacing.map_or(0.0, twips);
        style.border_width = [0.0; 4];
        style.padding = [Len::Px(0.0); 4];
        style.margin = [Len::Px(0.0); 4];
        style
    }

    /// The block style of a paragraph.
    fn paragraph_style(&mut self, para: &ParaProps, mark: &RunProps) -> Style {
        let base = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        let mut style = self.run_style(mark, &base);
        style.display = Display::Block;
        style.white_space = WhiteSpace::Office;
        style.strut = false;
        style.vertical_align = VAlign::Baseline;
        style.decoration = Decoration::default();
        style.decoration_color = None;
        style.transform = Transform::None;
        style.letter_spacing = 0.0;
        style.background = match para.shading {
            Some(WordColor::Rgb(color)) => color,
            _ => Color::TRANSPARENT,
        };
        let bidi = para.bidi == Some(true);
        style.rtl = bidi;
        style.text_align = match para.justify {
            Some(Justify::Center) => TextAlign::Center,
            Some(Justify::Right) if bidi => TextAlign::Start,
            Some(Justify::Right) => TextAlign::Right,
            Some(Justify::Both | Justify::Distribute) => TextAlign::Justify,
            Some(Justify::Left) if bidi => TextAlign::End,
            _ if bidi => TextAlign::Start,
            _ => TextAlign::Left,
        };
        let left = para.left.map_or(0.0, twips);
        let right = para.right.map_or(0.0, twips);
        let (left, right) = if bidi { (right, left) } else { (left, right) };
        let first = para.first_line.map_or(0.0, twips) - para.hanging.map_or(0.0, twips);
        style.margin = [Len::Px(0.0), Len::Px(right), Len::Px(0.0), Len::Px(left)];
        style.text_indent = Len::Px(first);
        let auto = |flag: Option<bool>| flag == Some(true);
        let before = if auto(para.before_auto) {
            twips(280.0)
        } else {
            para.before.map_or(0.0, twips)
        };
        let after = if auto(para.after_auto) {
            twips(280.0)
        } else {
            para.after.map_or(0.0, twips)
        };
        style.padding = [Len::Px(before), Len::Px(0.0), Len::Px(after), Len::Px(0.0)];
        style.line_height = match (para.line_rule, para.line) {
            (Some(LineRule::Exact), Some(line)) => LineHeight::Exact(twips(line.abs())),
            (Some(LineRule::AtLeast), Some(line)) => LineHeight::AtLeast(twips(line)),
            (_, Some(line)) => LineHeight::Font((line / 240.0).max(0.06)),
            _ => LineHeight::Font(1.0),
        };
        // Tab stops are measured from the margin; the content box starts at the indent.
        let mut tabs: Vec<TabStop> = para
            .effective_tabs()
            .into_iter()
            .filter(|tab| tab.kind != TabKind::Bar)
            .map(|tab| TabStop {
                position: twips(tab.position) - left,
                align: match tab.kind {
                    TabKind::Center => TabAlign::Center,
                    TabKind::Right => TabAlign::Right,
                    TabKind::Decimal => TabAlign::Decimal,
                    _ => TabAlign::Left,
                },
                leader: tab.leader,
            })
            .collect();
        if first < 0.0
            && !tabs
                .iter()
                .any(|tab| tab.position > first && tab.position < 0.0)
        {
            // A hanging indent is a tab stop for the first line.
            tabs.push(TabStop {
                position: 0.0,
                align: TabAlign::Left,
                leader: pdf_compose::print::Leader::None,
            });
        }
        tabs.sort_by(|a, b| a.position.total_cmp(&b.position));
        style.tabs = Rc::from(tabs);
        style.tab_interval = twips(self.doc.settings.default_tab);
        style.tab_origin = -left;
        if para.page_break_before == Some(true) {
            style.break_before = Break::Page;
        }
        if para.keep_next == Some(true) {
            style.break_after = Break::Avoid;
        }
        style.avoid_break_inside = para.keep_lines == Some(true);
        let widows = if para.widow_control == Some(false) {
            1
        } else {
            2
        };
        style.orphans = widows;
        style.widows = widows;
        style
    }

    fn paragraph(&mut self, p: NodeId, out: &mut Container) {
        let xml = self.xml;
        let ppr = xml.child(p, Ns::W, "pPr");
        let (para, run_base, marker) = self.resolve(ppr);
        let mut mark = run_base.clone();
        if let Some(mark_direct) = &para.mark {
            if let Some(style) = &mark_direct.style {
                mark.merge(&self.doc.styles.character(style));
            }
            mark.merge(mark_direct);
        }
        let block_style = Rc::new(self.paragraph_style(&para, &mark));
        let mut state = Para {
            inlines: Vec::new(),
            pieces: Vec::new(),
            fields: Vec::new(),
            anchors: Vec::new(),
            block_anchors: Vec::new(),
            text: String::new(),
            before: Vec::new(),
            base: Rc::clone(&block_style),
            run_base: run_base.clone(),
            extra_tabs: Vec::new(),
        };
        if let Some((label, level)) = marker {
            let mut props = mark.clone();
            props.merge(&level.run);
            // A marker is never underlined or highlighted with the text unless its level
            // says so.
            if level.run.underline.is_none() {
                props.underline = None;
            }
            let text = self.symbol_text(&label, &props.fonts);
            if !text.is_empty() {
                let style = Rc::new(self.run_style(&props, &block_style));
                state
                    .inlines
                    .push(Inline::Open(Rc::clone(&style), Marks::default()));
                state.inlines.push(Inline::Text(text, Rc::clone(&style)));
                state.inlines.push(Inline::Close);
                let suffix = match level.suffix.as_str() {
                    "space" => " ",
                    "nothing" => "",
                    _ => "\t",
                };
                if !suffix.is_empty() {
                    state
                        .inlines
                        .push(Inline::Text(suffix.to_owned(), Rc::clone(&style)));
                }
            }
        }
        for child in xml.children(p) {
            self.inline(child, &mut state);
        }
        let mark_style = Rc::new(self.run_style(&mark, &block_style));
        let hidden_mark = mark.hidden == Some(true) && state.has_content();
        if !hidden_mark {
            state.inlines.push(Inline::Strut(mark_style));
        }
        let block_style = if state.extra_tabs.is_empty() {
            block_style
        } else {
            let mut style = (*block_style).clone();
            let mut tabs: Vec<TabStop> = style.tabs.iter().copied().collect();
            tabs.extend(state.extra_tabs.iter().copied());
            tabs.sort_by(|a, b| a.position.total_cmp(&b.position));
            style.tabs = Rc::from(tabs);
            Rc::new(style)
        };
        let Para {
            inlines,
            mut pieces,
            mut block_anchors,
            text,
            before,
            ..
        } = state;
        for block in before {
            out.push(block, ParaInfo::default());
        }
        pieces.push((inlines, Break::Auto));
        let border = para
            .borders
            .as_ref()
            .filter(|borders| borders.any())
            .cloned();
        let info = ParaInfo {
            paragraph: true,
            style: para.style.clone(),
            contextual: para.contextual == Some(true),
            border: border.as_ref().map(|b| format!("{b:?}")),
        };
        let mut previous_break = Break::Auto;
        let count = pieces.len();
        for (index, (inlines, break_after)) in pieces.into_iter().enumerate() {
            let mut style = (*block_style).clone();
            if index > 0 {
                style.break_before = previous_break;
                style.padding[0] = Len::Px(0.0);
                style.text_indent = Len::Px(0.0);
            }
            if index + 1 < count {
                style.padding[2] = Len::Px(0.0);
                style.break_after = Break::Auto;
            }
            previous_break = break_after;
            let mut block = Block::new(Rc::new(style), Kind::Inline(inlines));
            if index == 0 {
                if let Some(level) = para.outline.filter(|level| *level < 9) {
                    let title = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !title.is_empty() {
                        block.marks.bookmark = Some((level + 1, title));
                    }
                }
                block.marks.anchor = block_anchors.pop();
                for name in block_anchors.drain(..) {
                    let mut wrapper = Block::new(Rc::clone(&block.style), Kind::Flow(Vec::new()));
                    let inner_style = Rc::make_mut(&mut block.style);
                    let mut outer = inner_style.clone();
                    outer.margin = [Len::Px(0.0); 4];
                    outer.padding = [Len::Px(0.0); 4];
                    outer.border_width = [0.0; 4];
                    outer.background = Color::TRANSPARENT;
                    outer.text_indent = Len::Px(0.0);
                    wrapper.style = Rc::new(outer);
                    wrapper.marks.anchor = Some(name);
                    let inner = std::mem::replace(&mut block, wrapper);
                    block.kind = Kind::Flow(vec![inner]);
                }
            }
            let block = match &border {
                Some(borders) => self.bordered(block, borders),
                None => block,
            };
            out.push(block, info.clone());
        }
    }

    /// A paragraph drawn inside its borders: an outer box keeps the spacing, the inner
    /// box carries the border, the shading, and the space between border and text.
    fn bordered(&self, mut block: Block, borders: &Borders) -> Block {
        let mut outer = (*block.style).clone();
        let inner = Rc::make_mut(&mut block.style);
        let edges = [&borders.top, &borders.right, &borders.bottom, &borders.left];
        for (side, edge) in edges.into_iter().enumerate() {
            let Some(edge) = edge.as_ref().filter(|edge| edge.visible()) else {
                continue;
            };
            let (width, style, color) = border_edge(edge);
            inner.border_width[side] = width;
            inner.border_style[side] = style;
            inner.border_color[side] = color;
            let space = edge.space * 4.0 / 3.0;
            if side % 2 == 0 {
                inner.padding[side] = Len::Px(space);
            } else {
                inner.padding[side] = Len::Px(space);
                // The border sits outside the text, in the indent.
                let margin = inner.margin[side].or_zero(0.0) - space - width;
                inner.margin[side] = Len::Px(margin);
            }
        }
        outer.margin = [Len::Px(0.0); 4];
        outer.border_width = [0.0; 4];
        outer.background = Color::TRANSPARENT;
        outer.text_indent = Len::Px(0.0);
        inner.padding[0] = Len::Px(inner.padding[0].or_zero(0.0));
        let marks = std::mem::take(&mut block.marks);
        let mut wrapper = Block::new(Rc::new(outer), Kind::Flow(vec![block]));
        wrapper.marks = marks;
        if let Kind::Flow(children) = &mut wrapper.kind
            && let Some(inner) = children.first_mut()
        {
            // The spacing lives on the outer box only.
            let style = Rc::make_mut(&mut inner.style);
            let top = borders
                .top
                .as_ref()
                .filter(|edge| edge.visible())
                .map_or(0.0, |edge| edge.space * 4.0 / 3.0);
            let bottom = borders
                .bottom
                .as_ref()
                .filter(|edge| edge.visible())
                .map_or(0.0, |edge| edge.space * 4.0 / 3.0);
            style.padding[0] = Len::Px(top);
            style.padding[2] = Len::Px(bottom);
        }
        wrapper
    }

    /// Text in a symbol font as the Unicode characters it draws.
    fn symbol_text(&self, text: &str, fonts: &RunFonts) -> String {
        let font = self.font_name(&fonts.ascii).unwrap_or_default();
        let lower = font.to_lowercase();
        if !(lower == "symbol" || lower.starts_with("wingdings")) {
            return text
                .chars()
                .map(|ch| {
                    let code = ch as u32;
                    if (0xF000..=0xF0FF).contains(&code) {
                        symbol_char("Symbol", code).unwrap_or('•')
                    } else {
                        ch
                    }
                })
                .collect();
        }
        text.chars()
            .map(|ch| symbol_char(&font, ch as u32).unwrap_or(ch))
            .collect()
    }

    /// Whether the runs being read are a field's instruction or a replaced result.
    fn in_field_code(state: &Para) -> bool {
        state
            .fields
            .iter()
            .any(|field| !field.result || field.replaced)
    }

    fn inline(&mut self, node: NodeId, state: &mut Para) {
        if pdf_host::stack::check().is_err() {
            self.doc
                .warn("content nested deeper than the stack holds is not drawn");
            return;
        }
        let xml = self.xml;
        if xml.ns(node) == Ns::M {
            if matches!(xml.local(node), "oMath" | "oMathPara") {
                self.math(node, state);
            }
            return;
        }
        if xml.ns(node) == Ns::Mc && xml.local(node) == "AlternateContent" {
            if let Some(choice) = self.alternate(node) {
                for child in xml.children(choice) {
                    self.inline(child, state);
                }
            }
            return;
        }
        if xml.ns(node) != Ns::W {
            return;
        }
        match xml.local(node) {
            "r" => self.run(node, state),
            "hyperlink" => {
                let mut target = xml
                    .attr(node, Ns::R, "id")
                    .and_then(|id| self.rels.get(&id))
                    .map(|rel| Link::Uri(rel.target.clone()));
                if let Some(anchor) = xml.attr_any(node, "anchor") {
                    target = Some(match target {
                        Some(Link::Uri(uri)) => Link::Uri(format!("{uri}#{anchor}")),
                        _ => Link::Anchor(anchor.into_owned()),
                    });
                }
                let open = target.is_some();
                if let Some(target) = target {
                    state.inlines.push(Inline::Open(
                        Rc::new(link_style(&state.base)),
                        Marks {
                            link: Some(target),
                            ..Marks::default()
                        },
                    ));
                }
                for child in xml.children(node) {
                    self.inline(child, state);
                }
                if open {
                    state.inlines.push(Inline::Close);
                }
            }
            "fldSimple" => {
                let instruction = xml.attr_any(node, "instr").unwrap_or_default().into_owned();
                state.fields.push(Field {
                    instruction,
                    result: false,
                    replaced: false,
                    link: false,
                });
                self.separate(node, state, None);
                for child in xml.children(node) {
                    self.inline(child, state);
                }
                self.end_field(state);
            }
            "ins" | "moveTo" | "smartTag" | "customXml" | "dir" | "bdo" => {
                for child in xml.children(node) {
                    self.inline(child, state);
                }
            }
            "sdt" => {
                if let Some(content) = xml.child(node, Ns::W, "sdtContent") {
                    for child in xml.children(content) {
                        self.inline(child, state);
                    }
                }
            }
            "bookmarkStart" => {
                if let Some(name) = xml.attr_any(node, "name") {
                    if state.has_content() || !state.pieces.is_empty() {
                        state.anchors.push(name.into_owned());
                    } else {
                        state.block_anchors.push(name.into_owned());
                    }
                }
            }
            _ => {}
        }
    }

    /// Enters a field's result: links open here, page numbers are replaced.
    fn separate(&mut self, _node: NodeId, state: &mut Para, style: Option<&Rc<Style>>) {
        let Some(field) = state.fields.last() else {
            return;
        };
        let instruction = field.instruction.trim().to_owned();
        let mut words = instruction.split_whitespace();
        let kind = words.next().unwrap_or("").to_ascii_uppercase();
        let mut replaced = false;
        let mut link = false;
        let style = style
            .cloned()
            .unwrap_or_else(|| Rc::new(state.base.inherit()));
        match kind.as_str() {
            "PAGE" | "NUMPAGES" | "SECTIONPAGES" if self.header.is_some() => {
                let header = self.header.clone().unwrap_or(HeaderCtx {
                    page: "1".into(),
                    total: "1".into(),
                });
                let format = instruction
                    .split("\\*")
                    .nth(1)
                    .map(|rest| rest.split_whitespace().next().unwrap_or("").to_owned());
                let value = if kind == "PAGE" {
                    header.page
                } else {
                    header.total
                };
                let value = match format.as_deref() {
                    Some("roman") => value
                        .parse::<i64>()
                        .map_or(value.clone(), |n| format_number(n, "lowerRoman")),
                    Some("ROMAN") => value
                        .parse::<i64>()
                        .map_or(value.clone(), |n| format_number(n, "upperRoman")),
                    Some("alphabetic") => value
                        .parse::<i64>()
                        .map_or(value.clone(), |n| format_number(n, "lowerLetter")),
                    Some("ALPHABETIC") => value
                        .parse::<i64>()
                        .map_or(value.clone(), |n| format_number(n, "upperLetter")),
                    _ => value,
                };
                state.inlines.push(Inline::Text(value, style));
                replaced = true;
            }
            "HYPERLINK" => {
                let quoted: Vec<&str> = instruction.split('"').skip(1).step_by(2).collect();
                let local = instruction.contains("\\l");
                let target = if local {
                    quoted
                        .first()
                        .map(|anchor| Link::Anchor((*anchor).to_owned()))
                } else {
                    quoted.first().map(|uri| {
                        let anchor = instruction
                            .split("\\l")
                            .nth(1)
                            .and_then(|rest| rest.split('"').nth(1));
                        match anchor {
                            Some(anchor) => Link::Uri(format!("{uri}#{anchor}")),
                            None => Link::Uri((*uri).to_owned()),
                        }
                    })
                };
                if let Some(target) = target {
                    state.inlines.push(Inline::Open(
                        Rc::new(link_style(&state.base)),
                        Marks {
                            link: Some(target),
                            ..Marks::default()
                        },
                    ));
                    link = true;
                }
            }
            "PAGEREF" if instruction.contains("\\h") => {
                if let Some(anchor) = words.next() {
                    state.inlines.push(Inline::Open(
                        Rc::new(link_style(&state.base)),
                        Marks {
                            link: Some(Link::Anchor(anchor.to_owned())),
                            ..Marks::default()
                        },
                    ));
                    link = true;
                }
            }
            _ => {}
        }
        if let Some(field) = state.fields.last_mut() {
            field.result = true;
            field.replaced = replaced;
            field.link = link;
        }
    }

    fn end_field(&mut self, state: &mut Para) {
        if let Some(field) = state.fields.pop()
            && field.link
        {
            state.inlines.push(Inline::Close);
        }
    }

    fn run(&mut self, r: NodeId, state: &mut Para) {
        let xml = self.xml;
        let props = self.run_props(&state.run_base, xml.child(r, Ns::W, "rPr"));
        let hidden = props.hidden == Some(true);
        let style = Rc::new(self.run_style(&props, &state.base));
        let mut opened = false;
        let open = |state: &mut Para, opened: &mut bool| {
            if !*opened {
                let marks = Marks {
                    anchor: state.anchors.pop(),
                    ..Marks::default()
                };
                state.inlines.push(Inline::Open(Rc::clone(&style), marks));
                *opened = true;
            }
        };
        for child in xml.children(r) {
            if xml.ns(child) == Ns::Mc && xml.local(child) == "AlternateContent" {
                if let Some(choice) = self.alternate(child) {
                    for inner in xml.children(choice) {
                        if xml.local(inner) == "drawing" && !Self::in_field_code(state) {
                            open(state, &mut opened);
                            self.drawing(inner, state, &style);
                        } else if xml.local(inner) == "pict" && !Self::in_field_code(state) {
                            open(state, &mut opened);
                            self.vml(inner, state, &style);
                        }
                    }
                }
                continue;
            }
            if xml.ns(child) != Ns::W {
                continue;
            }
            match xml.local(child) {
                "fldChar" => match xml.attr_any(child, "fldCharType").as_deref() {
                    Some("begin") => state.fields.push(Field {
                        instruction: String::new(),
                        result: false,
                        replaced: false,
                        link: false,
                    }),
                    Some("separate") => self.separate(child, state, Some(&style)),
                    Some("end") => {
                        let needs_value = state.fields.last().is_some_and(|field| !field.result);
                        if needs_value {
                            // A field with no result: page numbers still show.
                            self.separate(child, state, Some(&style));
                        }
                        self.end_field(state);
                    }
                    _ => {}
                },
                "instrText" => {
                    if let Some(field) = state.fields.last_mut()
                        && !field.result
                    {
                        field.instruction.push_str(&xml.text(child));
                    }
                }
                _ if Self::in_field_code(state) || hidden => {}
                "t" => {
                    let text = xml.text(child);
                    if text.is_empty() {
                        continue;
                    }
                    open(state, &mut opened);
                    let text = self.symbol_text(&text, &props.fonts);
                    state.text.push_str(&text);
                    self.push_text(state, &text, &props, &style);
                }
                "tab" => {
                    open(state, &mut opened);
                    state
                        .inlines
                        .push(Inline::Text("\t".into(), Rc::clone(&style)));
                }
                "ptab" => {
                    open(state, &mut opened);
                    let width = self.page.width - self.page.margin[1] - self.page.margin[3];
                    let left = state.base.margin[3].or_zero(0.0);
                    let align = xml.attr_any(child, "alignment");
                    let (position, align) = match align.as_deref() {
                        Some("center") => (width / 2.0 - left, TabAlign::Center),
                        Some("right") => (width - left, TabAlign::Right),
                        _ => (-left, TabAlign::Left),
                    };
                    state.extra_tabs.push(TabStop {
                        position,
                        align,
                        leader: match xml.attr_any(child, "leader").as_deref() {
                            Some("dot") => pdf_compose::print::Leader::Dot,
                            Some("hyphen") => pdf_compose::print::Leader::Hyphen,
                            Some("underscore") => pdf_compose::print::Leader::Underscore,
                            Some("middleDot") => pdf_compose::print::Leader::Middle,
                            _ => pdf_compose::print::Leader::None,
                        },
                    });
                    state
                        .inlines
                        .push(Inline::Text("\t".into(), Rc::clone(&style)));
                }
                "br" | "cr" => {
                    let kind = xml.attr_any(child, "type");
                    match kind.as_deref() {
                        Some("page") | Some("column") => {
                            if opened {
                                state.inlines.push(Inline::Close);
                                opened = false;
                            }
                            let brk = if kind.as_deref() == Some("page") {
                                Break::Page
                            } else {
                                Break::Column
                            };
                            let inlines = std::mem::take(&mut state.inlines);
                            let has_content = inlines
                                .iter()
                                .any(|inline| !matches!(inline, Inline::Open(..) | Inline::Close));
                            if has_content || !state.pieces.is_empty() {
                                state.pieces.push((inlines, brk));
                            } else {
                                // Nothing before the break on this line: the paragraph
                                // simply starts on the next page.
                                state.pieces.push((Vec::new(), brk));
                            }
                        }
                        _ => {
                            open(state, &mut opened);
                            state.inlines.push(Inline::Break(Rc::clone(&style)));
                        }
                    }
                }
                "noBreakHyphen" => {
                    open(state, &mut opened);
                    state
                        .inlines
                        .push(Inline::Text("\u{2011}".into(), Rc::clone(&style)));
                }
                "sym" => {
                    let font = xml.attr_any(child, "font").unwrap_or_default();
                    let code = xml
                        .attr_any(child, "char")
                        .and_then(|c| u32::from_str_radix(&c, 16).ok());
                    if let Some(ch) = code
                        .and_then(|code| symbol_char(&font, code).or_else(|| char::from_u32(code)))
                    {
                        open(state, &mut opened);
                        state
                            .inlines
                            .push(Inline::Text(ch.to_string(), Rc::clone(&style)));
                    }
                }
                "drawing" => {
                    open(state, &mut opened);
                    self.drawing(child, state, &style);
                }
                "pict" | "object" => {
                    open(state, &mut opened);
                    self.vml(child, state, &style);
                }
                "footnoteReference" | "endnoteReference" => {
                    open(state, &mut opened);
                    let footnote = xml.local(child) == "footnoteReference";
                    let custom = xml
                        .attr_any(child, "customMarkFollows")
                        .is_some_and(|v| matches!(v.as_ref(), "1" | "true" | "on"));
                    if let Some(id) = xml.attr_any(child, "id") {
                        let label = self.note(&id, footnote, custom);
                        if !custom {
                            state
                                .inlines
                                .push(Inline::Text(label.0.clone(), Rc::clone(&style)));
                        }
                        if let Some(index) = label.1 {
                            state.inlines.push(Inline::Note(index, Rc::clone(&style)));
                        }
                    }
                }
                "footnoteRef" | "endnoteRef" => {
                    // Outside a note the mark shows the number the next note would take.
                    let label = self.note.clone().unwrap_or_else(|| {
                        if xml.local(child) == "footnoteRef" {
                            (self.doc.notes.borrow().len() + 1).to_string()
                        } else {
                            format_number(
                                self.doc.endnote_blocks.borrow().len() as i64 + 1,
                                "lowerRoman",
                            )
                        }
                    });
                    open(state, &mut opened);
                    state.inlines.push(Inline::Text(label, Rc::clone(&style)));
                }
                _ => {}
            }
        }
        if opened {
            state.inlines.push(Inline::Close);
        }
    }

    /// Text in a run, small capitals drawn as smaller capitals.
    fn push_text(&mut self, state: &mut Para, text: &str, props: &RunProps, style: &Rc<Style>) {
        if props.small_caps != Some(true) || props.caps == Some(true) {
            state
                .inlines
                .push(Inline::Text(text.to_owned(), Rc::clone(style)));
            return;
        }
        let mut small = (**style).clone();
        small.font_size *= 0.8;
        small.transform = Transform::Upper;
        let small = Rc::new(small);
        let mut current = String::new();
        let mut lower = false;
        for ch in text.chars() {
            let is_lower = ch.is_lowercase();
            if is_lower != lower && !current.is_empty() {
                let piece_style = if lower { &small } else { style };
                state.inlines.push(Inline::Text(
                    std::mem::take(&mut current),
                    Rc::clone(piece_style),
                ));
            }
            lower = is_lower;
            current.push(ch);
        }
        if !current.is_empty() {
            let piece_style = if lower { &small } else { style };
            state
                .inlines
                .push(Inline::Text(current, Rc::clone(piece_style)));
        }
    }

    /// Reads note `id`: its label, and the index of its body among the page notes for a
    /// footnote. Endnote bodies wait for the end of the document.
    fn note(&mut self, id: &str, footnote: bool, custom: bool) -> (String, Option<usize>) {
        let doc = self.doc;
        let source = if footnote {
            doc.footnotes.as_ref()
        } else {
            doc.endnotes.as_ref()
        };
        let number = if footnote {
            doc.notes.borrow().len() + 1
        } else {
            doc.endnote_blocks.borrow().len() + 1
        };
        let label = if footnote {
            number.to_string()
        } else {
            format_number(number as i64, "lowerRoman")
        };
        let Some((part, xml, rels)) = source else {
            return (label, None);
        };
        let kind = if footnote { "footnote" } else { "endnote" };
        let Some(node) = xml
            .children_named(xml.root(), Ns::W, kind)
            .find(|&node| xml.attr_any(node, "id").as_deref() == Some(id))
        else {
            return (label, None);
        };
        let blocks = {
            let mut sub = self.sub(xml, part, rels);
            sub.note = Some(if custom { String::new() } else { label.clone() });
            let mut container = Container::default();
            for child in xml.children(node) {
                sub.block(child, &mut container);
            }
            container.finish()
        };
        let mut style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        style.display = Display::Block;
        let block = Block::new(Rc::new(style), Kind::Flow(blocks));
        if footnote {
            let mut notes = doc.notes.borrow_mut();
            notes.push(block);
            (label, Some(notes.len() - 1))
        } else {
            doc.endnote_blocks.borrow_mut().push(block);
            (label, None)
        }
    }

    /// The short rule above endnotes.
    pub fn endnote_separator(&mut self) -> Block {
        let mut style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        style.display = Display::Block;
        style.width = Len::Px(192.0);
        style.height = Len::Px(0.75);
        style.margin = [Len::Px(16.0), Len::Px(0.0), Len::Px(8.0), Len::Px(0.0)];
        style.background = Color::BLACK;
        Block::new(Rc::new(style), Kind::Inline(Vec::new()))
    }
}

/// A span style that only carries a link: nothing about the text changes.
fn link_style(base: &Style) -> Style {
    let mut style = base.inherit();
    style.display = Display::Inline;
    style.background = Color::TRANSPARENT;
    style.decoration = Decoration::default();
    style
}

/// A Word border edge as a CSS edge: width in px, style, and colour.
pub fn border_edge(border: &Border) -> (f32, BorderStyle, Color) {
    // Eighths of a point.
    let width = (border.width / 8.0 * 4.0 / 3.0).max(0.5);
    let style = match border.style.as_str() {
        "double" | "thinThickSmallGap" | "thickThinSmallGap" | "thinThickMediumGap"
        | "thickThinMediumGap" | "thinThickLargeGap" | "thickThinLargeGap" | "triple" => {
            BorderStyle::Double
        }
        "dashed" | "dashSmallGap" | "dashDotStroked" | "dotDash" | "dotDotDash" => {
            BorderStyle::Dashed
        }
        "dotted" => BorderStyle::Dotted,
        _ => BorderStyle::Solid,
    };
    let width = if style == BorderStyle::Double {
        width.max(2.25)
    } else {
        width
    };
    let color = match border.color {
        WordColor::Rgb(color) => color,
        WordColor::Auto => Color::BLACK,
    };
    (width, style, color)
}
