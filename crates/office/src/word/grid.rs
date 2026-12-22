//! WordprocessingML tables as compose tables: the grid, merged cells, table styles and
//! their conditional regions, borders, shading, margins, and row heights.

use std::rc::Rc;

use pdf_compose::print::{
    Block, BorderStyle, Cell, Color, Display, Kind, Len, Row, Style, Table, VAlign, place_cells,
};

use crate::xml::{NodeId, Ns};

use super::build::{Builder, CellCtx, Container, border_edge};
use super::props::{Border, Borders, WordColor, twips};
use super::styles::TableStyle;
use super::table::{CellProps, Look, RowProps, TableProps, VMerge, Width};

/// One cell as the XML places it.
struct Slot {
    node: NodeId,
    column: usize,
    span: usize,
    props: CellProps,
    rowspan: usize,
    /// A continuation of a vertically merged cell above.
    merged: bool,
}

impl Builder<'_, '_> {
    /// The rows of a table, inside content controls and custom XML as well.
    fn table_rows(&self, tbl: NodeId) -> Vec<NodeId> {
        let xml = self.xml;
        let mut rows = Vec::new();
        let mut stack: Vec<NodeId> = xml.children(tbl).collect();
        stack.reverse();
        while let Some(node) = stack.pop() {
            match xml.local(node) {
                "tr" => rows.push(node),
                "sdt" | "customXml" => {
                    let inner = xml.child(node, Ns::W, "sdtContent").unwrap_or(node);
                    let mut nested: Vec<NodeId> = xml.children(inner).collect();
                    nested.reverse();
                    stack.extend(nested);
                }
                _ => {}
            }
        }
        rows
    }

    fn row_cells(&self, tr: NodeId) -> Vec<NodeId> {
        let xml = self.xml;
        let mut cells = Vec::new();
        let mut stack: Vec<NodeId> = xml.children(tr).collect();
        stack.reverse();
        while let Some(node) = stack.pop() {
            match xml.local(node) {
                "tc" => cells.push(node),
                "sdt" | "customXml" => {
                    let inner = xml.child(node, Ns::W, "sdtContent").unwrap_or(node);
                    let mut nested: Vec<NodeId> = xml.children(inner).collect();
                    nested.reverse();
                    stack.extend(nested);
                }
                _ => {}
            }
        }
        cells
    }

    pub fn table(&mut self, tbl: NodeId) -> Option<Block> {
        let xml = self.xml;
        let doc = self.doc;
        let direct = xml
            .child(tbl, Ns::W, "tblPr")
            .map(|node| TableProps::parse(xml, node, &doc.theme))
            .unwrap_or_default();
        let style_id = direct
            .style
            .clone()
            .or_else(|| doc.styles.default_table().map(str::to_owned));
        let style = style_id
            .as_deref()
            .map(|id| doc.styles.table(id))
            .unwrap_or_default();
        let mut props = style.table.clone();
        props.merge(&direct);
        let look = props.look.unwrap_or_default();
        let grid: Vec<f32> = xml
            .child(tbl, Ns::W, "tblGrid")
            .map(|grid| {
                xml.children_named(grid, Ns::W, "gridCol")
                    .map(|col| super::props::number(xml, col, "w").map_or(0.0, twips))
                    .collect()
            })
            .unwrap_or_default();
        let rows = self.table_rows(tbl);
        if rows.is_empty() {
            return None;
        }
        // Place every cell on the grid.
        let mut row_props = Vec::with_capacity(rows.len());
        let mut matrix: Vec<Vec<Slot>> = Vec::with_capacity(rows.len());
        let mut columns = grid.len();
        for &tr in &rows {
            let props_row = xml
                .child(tr, Ns::W, "trPr")
                .map(|node| RowProps::parse(xml, node))
                .unwrap_or_default();
            let mut column = props_row.grid_before;
            let mut slots = Vec::new();
            for tc in self.row_cells(tr) {
                let cell_props = xml
                    .child(tc, Ns::W, "tcPr")
                    .map(|node| CellProps::parse(xml, node, &doc.theme))
                    .unwrap_or_default();
                if cell_props.hmerge == Some(VMerge::Continue) {
                    // An old-style horizontal merge: this cell widens the one before.
                    if let Some(last) = slots.last_mut() {
                        let last: &mut Slot = last;
                        last.span += cell_props.span.unwrap_or(1);
                    }
                    column += cell_props.span.unwrap_or(1);
                    continue;
                }
                let span = cell_props.span.unwrap_or(1).max(1);
                slots.push(Slot {
                    node: tc,
                    column,
                    span,
                    merged: cell_props.vmerge == Some(VMerge::Continue),
                    props: cell_props,
                    rowspan: 1,
                });
                column += span;
            }
            columns = columns.max(column + props_row.grid_after);
            matrix.push(slots);
            row_props.push(props_row);
        }
        // Vertical merges: a cell spans down over the continuations below it.
        for r in 0..matrix.len() {
            for s in 0..matrix[r].len() {
                if matrix[r][s].merged {
                    continue;
                }
                if matrix[r][s].props.vmerge != Some(VMerge::Restart) {
                    continue;
                }
                let column = matrix[r][s].column;
                let mut span = 1;
                while let Some(below) = matrix.get(r + span) {
                    if below
                        .iter()
                        .any(|slot| slot.merged && slot.column == column)
                    {
                        span += 1;
                    } else {
                        break;
                    }
                }
                matrix[r][s].rowspan = span;
            }
        }
        let widths = self.column_widths(&grid, columns, &matrix, &props);
        let header_rows = row_props.iter().take_while(|row| row.header).count();
        let total_rows = rows.len();
        let mut compose_rows = Vec::with_capacity(total_rows);
        let saved = self.cell.take();
        for (r, slots) in matrix.into_iter().enumerate() {
            let row = &row_props[r];
            let mut cells = Vec::new();
            for slot in slots {
                if slot.merged {
                    continue;
                }
                let regions = regions(
                    &look,
                    r,
                    slot.column,
                    slot.span,
                    total_rows,
                    columns,
                    props.row_band.unwrap_or(1),
                    props.column_band.unwrap_or(1),
                );
                let cell = self.cell_block(&slot, &style, &props, &regions, r, total_rows, columns);
                cells.push(Cell {
                    block: cell,
                    column: slot.column,
                    colspan: slot.span,
                    rowspan: slot.rowspan.max(1),
                });
            }
            let mut row_style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
            row_style.display = Display::Row;
            if let Some((height, _)) = row.height {
                row_style.height = Len::Px(twips(height));
            }
            row_style.avoid_break_inside = row.cant_split;
            compose_rows.push(Row {
                style: Rc::new(row_style),
                cells,
                exact: row.height.is_some_and(|(_, exact)| exact),
            });
        }
        self.cell = saved;
        let columns = place_cells(&mut compose_rows).max(widths.len());
        let mut widths = widths;
        widths.resize(columns, widths.last().copied().unwrap_or(48.0));
        let mut table_style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        table_style.display = Display::Table;
        table_style.border_collapse = true;
        let indent = props.indent.map_or(0.0, twips);
        match props.justify.as_deref() {
            Some("center") => {
                table_style.margin[1] = Len::Auto;
                table_style.margin[3] = Len::Auto;
            }
            Some("right" | "end") => {
                table_style.margin[3] = Len::Auto;
            }
            _ => table_style.margin[3] = Len::Px(indent),
        }
        table_style.width = Len::Px(widths.iter().sum());
        Some(Block::new(
            Rc::new(table_style),
            Kind::Table(Table {
                captions: Vec::new(),
                rows: compose_rows,
                columns,
                headers: header_rows.min(total_rows.saturating_sub(1)),
                widths: Some(widths),
            }),
        ))
    }

    /// The grid's column widths in px: the document's grid, else the first row's cell
    /// widths, else the text width shared evenly.
    fn column_widths(
        &self,
        grid: &[f32],
        columns: usize,
        matrix: &[Vec<Slot>],
        props: &TableProps,
    ) -> Vec<f32> {
        if grid.len() >= columns && grid.iter().any(|width| *width > 0.0) {
            return grid.to_vec();
        }
        let text_width = (self.page.width - self.page.margin[1] - self.page.margin[3]).max(1.0);
        let table_width = match props.width {
            Some(Width::Twips(width)) if width > 0.0 => twips(width),
            Some(Width::Percent(share)) => text_width * share,
            _ => text_width,
        };
        let mut widths = vec![0.0f32; columns.max(1)];
        if let Some(first) = matrix.first() {
            for slot in first {
                if let Some(Width::Twips(width)) = slot.props.width {
                    let each = twips(width) / slot.span as f32;
                    for column in slot.column..(slot.column + slot.span).min(widths.len()) {
                        widths[column] = each;
                    }
                }
            }
        }
        let known: f32 = widths.iter().sum();
        let missing = widths.iter().filter(|width| **width <= 0.0).count();
        if missing > 0 {
            let share = ((table_width - known) / missing as f32).max(24.0);
            for width in &mut widths {
                if *width <= 0.0 {
                    *width = share;
                }
            }
        }
        widths
    }

    #[allow(clippy::too_many_arguments)]
    fn cell_block(
        &mut self,
        slot: &Slot,
        style: &TableStyle,
        table: &TableProps,
        regions: &[&str],
        row: usize,
        rows: usize,
        columns: usize,
    ) -> Block {
        let xml = self.xml;
        // The table style, its regions in order of precedence, then the cell's own.
        let mut cell = style.cell.clone();
        let mut para = style.para.clone();
        let mut run = style.run.clone();
        let mut region_borders = Borders::default();
        let mut region_shading = None;
        for region in regions {
            if let Some((_, condition)) = style.conditions.iter().find(|(kind, _)| kind == region) {
                cell.merge(&condition.cell);
                para.merge(&condition.para);
                run.merge(&condition.run);
                if let Some(borders) = &condition.table.borders {
                    region_borders.merge(borders);
                }
                if condition.table.shading.is_some() {
                    region_shading = condition.table.shading;
                }
            }
        }
        cell.merge(&slot.props);
        // Edges: the table's outer or inside borders, then the regions', then the cell's.
        let table_borders = table.borders.clone().unwrap_or_default();
        let last_row = row + slot.rowspan.max(1) >= rows;
        let last_column = slot.column + slot.span >= columns;
        let pick = |outer: &Option<Border>, inside: &Option<Border>, is_outer: bool| {
            if is_outer {
                outer.clone()
            } else {
                inside.clone()
            }
        };
        let mut edges = [
            pick(&table_borders.top, &table_borders.inside_h, row == 0),
            pick(&table_borders.right, &table_borders.inside_v, last_column),
            pick(&table_borders.bottom, &table_borders.inside_h, last_row),
            pick(
                &table_borders.left,
                &table_borders.inside_v,
                slot.column == 0,
            ),
        ];
        let overlay = |edges: &mut [Option<Border>; 4], borders: &Borders| {
            for (side, edge) in [&borders.top, &borders.right, &borders.bottom, &borders.left]
                .into_iter()
                .enumerate()
            {
                if edge.is_some() {
                    edges[side] = edge.clone();
                }
            }
        };
        overlay(&mut edges, &region_borders);
        if let Some(borders) = &cell.borders {
            overlay(&mut edges, borders);
        }
        let mut cell_style = Style::new(self.fonts.intern(vec!["times new roman".into()]));
        cell_style.display = Display::Cell;
        for (side, edge) in edges.iter().enumerate() {
            if let Some(edge) = edge.as_ref().filter(|edge| edge.visible()) {
                let (width, style, color) = border_edge(edge);
                cell_style.border_width[side] = width;
                cell_style.border_style[side] = style;
                cell_style.border_color[side] = color;
            } else {
                cell_style.border_style[side] = BorderStyle::None;
            }
        }
        let defaults = [Some(0.0), Some(108.0), Some(0.0), Some(108.0)];
        let margin = |side: usize| {
            cell.margins[side]
                .or(table.margins[side])
                .or(defaults[side])
                .map_or(0.0, twips)
        };
        // Margins are top, left, bottom, right; CSS padding is top, right, bottom, left.
        cell_style.padding = [
            Len::Px(margin(0)),
            Len::Px(margin(3)),
            Len::Px(margin(2)),
            Len::Px(margin(1)),
        ];
        cell_style.background = match cell.shading.or(region_shading).or(table.shading) {
            Some(WordColor::Rgb(color)) => color,
            _ => Color::TRANSPARENT,
        };
        cell_style.vertical_align = match cell.valign.as_deref() {
            Some("center") => VAlign::Middle,
            Some("bottom") => VAlign::Bottom,
            _ => VAlign::Top,
        };
        cell_style.break_words = true;
        if cell
            .direction
            .as_deref()
            .is_some_and(|d| d != "lrTb" && d != "tb")
        {
            self.doc
                .warn("vertical text in table cells is drawn horizontally");
        }
        self.cell = Some(CellCtx { para, run });
        let mut container = Container::default();
        for child in xml.children(slot.node) {
            self.block(child, &mut container);
        }
        self.cell = None;
        Block::new(Rc::new(cell_style), Kind::Flow(container.finish()))
    }
}

/// The conditional regions of a table style that apply to a cell, lowest precedence
/// first.
#[allow(clippy::too_many_arguments)]
fn regions(
    look: &Look,
    row: usize,
    column: usize,
    span: usize,
    rows: usize,
    columns: usize,
    row_band: usize,
    column_band: usize,
) -> Vec<&'static str> {
    let mut out = vec!["wholeTable"];
    let first_row = look.first_row && row == 0;
    let last_row = look.last_row && row + 1 == rows;
    let first_column = look.first_column && column == 0;
    let last_column = look.last_column && column + span == columns;
    if look.column_bands && !first_column && !last_column {
        let index = column - usize::from(look.first_column);
        out.push(if (index / column_band.max(1)).is_multiple_of(2) {
            "band1Vert"
        } else {
            "band2Vert"
        });
    }
    if look.row_bands && !first_row && !last_row {
        let index = row - usize::from(look.first_row);
        out.push(if (index / row_band.max(1)).is_multiple_of(2) {
            "band1Horz"
        } else {
            "band2Horz"
        });
    }
    if first_column {
        out.push("firstCol");
    }
    if last_column {
        out.push("lastCol");
    }
    if first_row {
        out.push("firstRow");
    }
    if last_row {
        out.push("lastRow");
    }
    match (first_row, last_row, first_column, last_column) {
        (true, _, true, _) => out.push("nwCell"),
        (true, _, _, true) => out.push("neCell"),
        (_, true, true, _) => out.push("swCell"),
        (_, true, _, true) => out.push("seCell"),
        _ => {}
    }
    out
}
