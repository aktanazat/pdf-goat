//! Table, row, and cell properties of WordprocessingML tables.

use crate::theme::Theme;
use crate::xml::{NodeId, Ns, Xml};

use super::props::{Borders, WordColor, number, on_off, shading};

/// A measurement with its unit: twips (`dxa`), fiftieths of a percent (`pct`), or auto.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Width {
    Auto,
    Twips(f32),
    /// A fraction of the available width.
    Percent(f32),
}

pub fn width(xml: &Xml, node: NodeId) -> Option<Width> {
    let kind = xml.attr_any(node, "type");
    let raw = xml.attr_any(node, "w")?;
    let raw = raw.trim();
    match kind.as_deref() {
        Some("pct") => {
            if let Some(value) = raw.strip_suffix('%') {
                value.parse::<f32>().ok().map(|v| Width::Percent(v / 100.0))
            } else {
                raw.parse::<f32>().ok().map(|v| Width::Percent(v / 5000.0))
            }
        }
        Some("auto") | Some("nil") => Some(Width::Auto),
        _ => number(xml, node, "w").map(Width::Twips),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableProps {
    pub style: Option<String>,
    pub width: Option<Width>,
    pub justify: Option<String>,
    pub indent: Option<f32>,
    pub borders: Option<Borders>,
    /// Default cell margins in twips: top, left, bottom, right.
    pub margins: [Option<f32>; 4],
    pub fixed: Option<bool>,
    pub shading: Option<WordColor>,
    pub look: Option<Look>,
    pub row_band: Option<usize>,
    pub column_band: Option<usize>,
    pub bidi: Option<bool>,
}

/// Which conditional regions of a table style apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
    pub first_row: bool,
    pub last_row: bool,
    pub first_column: bool,
    pub last_column: bool,
    pub row_bands: bool,
    pub column_bands: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            first_row: true,
            last_row: false,
            first_column: true,
            last_column: false,
            row_bands: true,
            column_bands: false,
        }
    }
}

fn margins(xml: &Xml, node: NodeId) -> [Option<f32>; 4] {
    let mut out = [None; 4];
    for side in xml.children(node) {
        let index = match xml.local(side) {
            "top" => 0,
            "left" | "start" => 1,
            "bottom" => 2,
            "right" | "end" => 3,
            _ => continue,
        };
        out[index] = match width(xml, side) {
            Some(Width::Twips(value)) => Some(value),
            _ => number(xml, side, "w"),
        };
    }
    out
}

impl TableProps {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> TableProps {
        let mut props = TableProps::default();
        for child in xml.children(node) {
            if xml.ns(child) != Ns::W {
                continue;
            }
            match xml.local(child) {
                "tblStyle" => props.style = xml.attr_any(child, "val").map(|v| v.into_owned()),
                "tblW" => props.width = width(xml, child),
                "jc" => props.justify = xml.attr_any(child, "val").map(|v| v.into_owned()),
                "tblInd" => {
                    props.indent = match width(xml, child) {
                        Some(Width::Twips(value)) => Some(value),
                        _ => None,
                    };
                }
                "tblBorders" => props.borders = Some(Borders::parse(xml, child, theme)),
                "tblCellMar" => props.margins = margins(xml, child),
                "tblLayout" => {
                    props.fixed = Some(xml.attr_any(child, "type").as_deref() == Some("fixed"));
                }
                "shd" => props.shading = shading(xml, child, theme),
                "tblLook" => {
                    let flag = |name: &str| {
                        xml.attr_any(child, name)
                            .map(|v| matches!(v.as_ref(), "1" | "true" | "on"))
                    };
                    let bits = xml
                        .attr_any(child, "val")
                        .and_then(|v| u32::from_str_radix(&v, 16).ok());
                    let from_bits = |mask: u32| bits.map(|bits| bits & mask != 0);
                    props.look = Some(Look {
                        first_row: flag("firstRow").or(from_bits(0x20)).unwrap_or(true),
                        last_row: flag("lastRow").or(from_bits(0x40)).unwrap_or(false),
                        first_column: flag("firstColumn").or(from_bits(0x80)).unwrap_or(true),
                        last_column: flag("lastColumn").or(from_bits(0x100)).unwrap_or(false),
                        row_bands: !flag("noHBand").or(from_bits(0x200)).unwrap_or(false),
                        column_bands: !flag("noVBand").or(from_bits(0x400)).unwrap_or(true),
                    });
                }
                "tblStyleRowBandSize" => {
                    props.row_band = number(xml, child, "val").map(|v| v.max(1.0) as usize);
                }
                "tblStyleColBandSize" => {
                    props.column_band = number(xml, child, "val").map(|v| v.max(1.0) as usize);
                }
                "bidiVisual" => props.bidi = Some(on_off(xml, child)),
                _ => {}
            }
        }
        props
    }

    pub fn merge(&mut self, other: &TableProps) {
        if other.style.is_some() {
            self.style.clone_from(&other.style);
        }
        if other.width.is_some() {
            self.width = other.width;
        }
        if other.justify.is_some() {
            self.justify.clone_from(&other.justify);
        }
        if other.indent.is_some() {
            self.indent = other.indent;
        }
        match (&mut self.borders, &other.borders) {
            (Some(mine), Some(theirs)) => mine.merge(theirs),
            (mine @ None, Some(theirs)) => *mine = Some(theirs.clone()),
            _ => {}
        }
        for side in 0..4 {
            if other.margins[side].is_some() {
                self.margins[side] = other.margins[side];
            }
        }
        if other.fixed.is_some() {
            self.fixed = other.fixed;
        }
        if other.shading.is_some() {
            self.shading = other.shading;
        }
        if other.look.is_some() {
            self.look = other.look;
        }
        if other.row_band.is_some() {
            self.row_band = other.row_band;
        }
        if other.column_band.is_some() {
            self.column_band = other.column_band;
        }
        if other.bidi.is_some() {
            self.bidi = other.bidi;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VMerge {
    Restart,
    Continue,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CellProps {
    pub width: Option<Width>,
    pub span: Option<usize>,
    pub vmerge: Option<VMerge>,
    pub hmerge: Option<VMerge>,
    pub borders: Option<Borders>,
    pub shading: Option<WordColor>,
    pub valign: Option<String>,
    pub margins: [Option<f32>; 4],
    pub no_wrap: Option<bool>,
    pub direction: Option<String>,
}

impl CellProps {
    pub fn parse(xml: &Xml, node: NodeId, theme: &Theme) -> CellProps {
        let mut props = CellProps::default();
        for child in xml.children(node) {
            if xml.ns(child) != Ns::W {
                continue;
            }
            match xml.local(child) {
                "tcW" => props.width = width(xml, child),
                "gridSpan" => props.span = number(xml, child, "val").map(|v| v.max(1.0) as usize),
                "vMerge" => {
                    props.vmerge = Some(match xml.attr_any(child, "val").as_deref() {
                        Some("restart") => VMerge::Restart,
                        _ => VMerge::Continue,
                    });
                }
                "hMerge" => {
                    props.hmerge = Some(match xml.attr_any(child, "val").as_deref() {
                        Some("restart") => VMerge::Restart,
                        _ => VMerge::Continue,
                    });
                }
                "tcBorders" => props.borders = Some(Borders::parse(xml, child, theme)),
                "shd" => props.shading = shading(xml, child, theme),
                "vAlign" => props.valign = xml.attr_any(child, "val").map(|v| v.into_owned()),
                "tcMar" => props.margins = margins(xml, child),
                "noWrap" => props.no_wrap = Some(on_off(xml, child)),
                "textDirection" => {
                    props.direction = xml.attr_any(child, "val").map(|v| v.into_owned());
                }
                _ => {}
            }
        }
        props
    }

    pub fn merge(&mut self, other: &CellProps) {
        if other.width.is_some() {
            self.width = other.width;
        }
        if other.span.is_some() {
            self.span = other.span;
        }
        if other.vmerge.is_some() {
            self.vmerge = other.vmerge;
        }
        if other.hmerge.is_some() {
            self.hmerge = other.hmerge;
        }
        match (&mut self.borders, &other.borders) {
            (Some(mine), Some(theirs)) => mine.merge(theirs),
            (mine @ None, Some(theirs)) => *mine = Some(theirs.clone()),
            _ => {}
        }
        if other.shading.is_some() {
            self.shading = other.shading;
        }
        if other.valign.is_some() {
            self.valign.clone_from(&other.valign);
        }
        for side in 0..4 {
            if other.margins[side].is_some() {
                self.margins[side] = other.margins[side];
            }
        }
        if other.no_wrap.is_some() {
            self.no_wrap = other.no_wrap;
        }
        if other.direction.is_some() {
            self.direction.clone_from(&other.direction);
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RowProps {
    /// Twips, and whether exactly that.
    pub height: Option<(f32, bool)>,
    pub header: bool,
    pub cant_split: bool,
    pub grid_before: usize,
    pub grid_after: usize,
    pub hidden: bool,
}

impl RowProps {
    pub fn parse(xml: &Xml, node: NodeId) -> RowProps {
        let mut props = RowProps::default();
        for child in xml.children(node) {
            match xml.local(child) {
                "trHeight" => {
                    let exact = xml.attr_any(child, "hRule").as_deref() == Some("exact");
                    props.height = number(xml, child, "val").map(|v| (v, exact));
                }
                "tblHeader" => props.header = on_off(xml, child),
                "cantSplit" => props.cant_split = on_off(xml, child),
                "gridBefore" => {
                    props.grid_before =
                        number(xml, child, "val").map_or(0, |v| v.max(0.0) as usize);
                }
                "gridAfter" => {
                    props.grid_after = number(xml, child, "val").map_or(0, |v| v.max(0.0) as usize);
                }
                "hidden" => props.hidden = on_off(xml, child),
                _ => {}
            }
        }
        props
    }
}
