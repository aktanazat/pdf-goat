//! Charts drawn from the data their parts cache, or from the workbook's cells for a
//! series that caches none: bar and column, line, area, pie and doughnut, scatter, and
//! radar charts with their titles, axes, gridlines, legends, and value labels.

use std::rc::Rc;

use pdf_compose::print::{
    Block, Cap, Color, Display, Group, Inline, Item, Join, Kind, Paint, Path, Shape, Stroke, Style,
    WhiteSpace, measure,
};

use crate::drawing::{self, Ctx, Fill};
use crate::xml::{NodeId, Ns, Xml};

/// One series: its name, categories, values, and colours.
struct Series {
    name: String,
    categories: Vec<String>,
    values: Vec<Option<f64>>,
    /// Scatter x values.
    x_values: Vec<Option<f64>>,
    fill: Option<Fill>,
    line: Option<Stroke>,
    /// Per-point fills (pie slices, varied bars).
    points: Vec<(usize, Fill)>,
    marker: bool,
    labels: bool,
    format: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChartKind {
    Bar { horizontal: bool },
    Line,
    Area,
    Pie { hole: bool },
    Scatter,
    Radar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grouping {
    Clustered,
    Stacked,
    Percent,
}

struct Plot {
    kind: ChartKind,
    grouping: Grouping,
    series: Vec<Series>,
    vary: bool,
    gap: f32,
    overlap: f32,
}

/// The default series colours: the theme's six accents, then darker and lighter turns.
fn accent(ctx: &Ctx<'_>, index: usize) -> Color {
    let names = [
        "accent1", "accent2", "accent3", "accent4", "accent5", "accent6",
    ];
    let base = ctx
        .theme
        .colors
        .get(names[index % 6])
        .copied()
        .unwrap_or(Color::BLACK);
    let round = index / 6;
    if round == 0 {
        return base;
    }
    let (h, s, l) = crate::theme::to_hsl(base);
    let factor = if round % 2 == 1 { 0.6 } else { 1.4 };
    crate::theme::from_hsl(h, s, (l * factor).clamp(0.0, 1.0))
}

fn strings(xml: &Xml, node: Option<NodeId>) -> Vec<String> {
    let Some(node) = node else {
        return Vec::new();
    };
    let cache = xml
        .descendants(node)
        .find(|&n| matches!(xml.local(n), "strCache" | "numCache" | "strLit" | "numLit"));
    let Some(cache) = cache else {
        // A multi-level category axis keeps its levels under `multiLvlStrCache`.
        return xml
            .descendants(node)
            .find(|&n| xml.local(n) == "lvl")
            .map(|lvl| {
                xml.children_named(lvl, Ns::C, "pt")
                    .map(|pt| {
                        xml.child(pt, Ns::C, "v")
                            .map_or_else(String::new, |v| xml.text(v).into_owned())
                    })
                    .collect()
            })
            .unwrap_or_default();
    };
    let format = xml
        .child(cache, Ns::C, "formatCode")
        .map(|f| xml.text(f).into_owned());
    let points: Vec<(usize, String)> = xml
        .children_named(cache, Ns::C, "pt")
        .map(|pt| {
            let text = xml
                .child(pt, Ns::C, "v")
                .map_or_else(String::new, |v| xml.text(v).into_owned());
            let text = match (&format, text.parse::<f64>()) {
                (Some(code), Ok(value)) if xml.local(cache) == "numCache" => {
                    crate::numfmt::format(value, code, false).text
                }
                _ => text,
            };
            (point_index(xml, pt), text)
        })
        .collect();
    let Some(count) = point_count(xml, cache, &points) else {
        return Vec::new();
    };
    let mut out = vec![String::new(); count];
    for (index, text) in points {
        if let Some(slot) = out.get_mut(index) {
            *slot = text;
        }
    }
    out
}

fn point_index(xml: &Xml, pt: NodeId) -> usize {
    xml.attr(pt, Ns::None, "idx")
        .and_then(|i| i.parse::<usize>().ok())
        .unwrap_or(usize::MAX)
}

/// How many points a cache holds: its count, or one past its last point's index when
/// it gives none; `None` when that many would not fit in memory, as a damaged count can
/// claim.
fn point_count<T>(xml: &Xml, cache: NodeId, points: &[(usize, T)]) -> Option<usize> {
    let count = xml
        .child(cache, Ns::C, "ptCount")
        .and_then(|c| xml.attr(c, Ns::None, "val"))
        .and_then(|v| v.parse::<usize>().ok())
        .or_else(|| {
            points
                .iter()
                .map(|(i, _)| *i)
                .filter(|i| *i != usize::MAX)
                .max()
                .map(|i| i + 1)
        })
        .unwrap_or(0);
    pdf_host::memory::check_items(count as u64, 32)
        .ok()
        .map(|()| count)
}

fn numbers(xml: &Xml, node: Option<NodeId>) -> (Vec<Option<f64>>, String) {
    let Some(node) = node else {
        return (Vec::new(), "General".into());
    };
    let Some(cache) = xml
        .descendants(node)
        .find(|&n| matches!(xml.local(n), "numCache" | "numLit"))
    else {
        return (Vec::new(), "General".into());
    };
    let format = xml
        .child(cache, Ns::C, "formatCode")
        .map_or_else(|| "General".to_owned(), |f| xml.text(f).into_owned());
    let points: Vec<(usize, Option<f64>)> = xml
        .children_named(cache, Ns::C, "pt")
        .map(|pt| {
            let value = xml
                .child(pt, Ns::C, "v")
                .and_then(|v| xml.text(v).trim().parse::<f64>().ok())
                .filter(|v| v.is_finite());
            (point_index(xml, pt), value)
        })
        .collect();
    let Some(count) = point_count(xml, cache, &points) else {
        return (Vec::new(), format);
    };
    let mut out = vec![None; count];
    for (index, value) in points {
        if let Some(slot) = out.get_mut(index) {
            *slot = value;
        }
    }
    (out, format)
}

fn flag(xml: &Xml, node: NodeId, name: &str) -> bool {
    xml.child(node, Ns::C, name)
        .and_then(|child| xml.attr(child, Ns::None, "val"))
        .is_some_and(|v| v == "1" || v == "true")
}

fn value_attr(xml: &Xml, node: NodeId, name: &str) -> Option<String> {
    xml.child(node, Ns::C, name)
        .and_then(|child| xml.attr(child, Ns::None, "val"))
        .map(|v| v.into_owned())
}

/// The formula of a series reference that caches no values, whose values must come from
/// the cells it names.
fn uncached(xml: &Xml, node: Option<NodeId>) -> Option<String> {
    let reference = xml
        .descendants(node?)
        .find(|&n| matches!(xml.local(n), "numRef" | "strRef"))?;
    if xml
        .children(reference)
        .any(|c| matches!(xml.local(c), "numCache" | "strCache"))
    {
        return None;
    }
    let formula = xml.children(reference).find(|&c| xml.local(c) == "f")?;
    Some(xml.text(formula).into_owned())
}

/// The workbook a chart sits in, read once a series caches no values.
#[derive(Default)]
struct Cells<'p> {
    book: Option<Option<crate::sheet::Workbook<'p>>>,
    sheets: std::collections::HashMap<usize, Option<crate::sheet::cells::Sheet>>,
}

impl<'p> Cells<'p> {
    /// Each cell a series formula names, in order, as its shown text and its number;
    /// `None` when the chart is not in a workbook or the formula names cells some other
    /// way than by sheet and range.
    fn read(
        &mut self,
        package: &'p crate::package::Package,
        formula: &str,
    ) -> Option<Vec<(String, Option<f64>)>> {
        use crate::formula::Token;
        use crate::sheet::cells::Value;
        let book = self
            .book
            .get_or_insert_with(|| {
                let main = package.main_part("officeDocument").ok().flatten()?;
                let kind = package.content_type(&main)?;
                (kind.contains("spreadsheetml") || kind.contains("ms-excel."))
                    .then(|| crate::sheet::Workbook::load(package, &main).ok())
                    .flatten()
            })
            .as_ref()?;
        let mut out = Vec::new();
        for token in crate::formula::tokenize(formula) {
            let reference = match token {
                Token::Reference(reference) => reference,
                Token::Open | Token::Close | Token::Comma | Token::Space => continue,
                _ => return None,
            };
            let (prefix, rest) = reference.rsplit_once('!')?;
            let name = match prefix.strip_prefix('\'').and_then(|p| p.strip_suffix('\'')) {
                Some(inner) => inner.replace("''", "'"),
                None => prefix.to_owned(),
            };
            let index = book
                .sheets
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(&name))?;
            let sheet = self
                .sheets
                .entry(index)
                .or_insert_with(|| book.sheet(index).ok())
                .as_ref()?;
            let range = crate::sheet::cells::parse_range(rest)?;
            let last_row = sheet.rows.last().map_or(0, |r| r.index);
            let last_col = sheet
                .rows
                .iter()
                .filter_map(|r| r.cells.last().map(|c| c.col))
                .max()
                .unwrap_or(0);
            let r2 = range.r2.min(last_row.max(range.r1));
            let c2 = range.c2.min(last_col.max(range.c1));
            let found: std::collections::HashMap<(u32, u32), &crate::sheet::cells::Cell> = sheet
                .rows
                .iter()
                .filter(|r| (range.r1..=r2).contains(&r.index))
                .flat_map(|r| r.cells.iter().map(move |c| ((c.col, r.index), c)))
                .filter(|((col, _), _)| (range.c1..=c2).contains(col))
                .collect();
            for row in range.r1..=r2 {
                for col in range.c1..=c2 {
                    out.push(match found.get(&(col, row)) {
                        Some(cell) => match &cell.value {
                            Value::Number(n) => {
                                let code = book
                                    .styles
                                    .xf(cell.style)
                                    .map_or("General", |xf| book.styles.format_code(xf.num_fmt));
                                (
                                    crate::numfmt::format(*n, code, book.date1904).text,
                                    Some(*n),
                                )
                            }
                            Value::Text(t) => (t.to_string(), None),
                            Value::Rich(rich) => (rich.text.clone(), None),
                            Value::Bool(b) => (if *b { "TRUE" } else { "FALSE" }.into(), None),
                            Value::Error(e) => (e.to_string(), None),
                            Value::Empty => (String::new(), None),
                        },
                        None => (String::new(), None),
                    });
                }
            }
        }
        Some(out)
    }
}

fn series<'p>(
    ctx: &mut Ctx<'p>,
    cells: &mut Cells<'p>,
    xml: &Xml,
    node: NodeId,
    index: usize,
    chart_labels: bool,
) -> Series {
    let package = ctx.package;
    let mut from_cells = |node: Option<NodeId>| {
        uncached(xml, node).and_then(|formula| cells.read(package, &formula))
    };
    let tx = xml.child(node, Ns::C, "tx");
    let name = tx
        .map(|tx| {
            xml.child(tx, Ns::C, "v")
                .map(|v| xml.text(v).into_owned())
                .or_else(|| {
                    from_cells(Some(tx)).map(|list| {
                        list.into_iter()
                            .map(|(t, _)| t)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })
                .unwrap_or_else(|| strings(xml, Some(tx)).join(" "))
        })
        .unwrap_or_else(|| format!("Series {}", index + 1));
    let category_node = xml
        .child(node, Ns::C, "cat")
        .or_else(|| xml.child(node, Ns::C, "xVal"));
    let categories = match from_cells(category_node) {
        Some(list) => list.into_iter().map(|(t, _)| t).collect(),
        None => strings(xml, category_node),
    };
    let value_node = xml
        .child(node, Ns::C, "val")
        .or_else(|| xml.child(node, Ns::C, "yVal"));
    let (values, format) = match from_cells(value_node) {
        Some(list) => (
            list.into_iter().map(|(_, n)| n).collect(),
            "General".to_owned(),
        ),
        None => numbers(xml, value_node),
    };
    let x_node = xml.child(node, Ns::C, "xVal");
    let x_values = match from_cells(x_node) {
        Some(list) => list.into_iter().map(|(_, n)| n).collect(),
        None => numbers(xml, x_node).0,
    };
    let sp_pr = xml.child(node, Ns::C, "spPr");
    let fill = sp_pr.and_then(|pr| drawing::fill_of(ctx, xml, pr, None));
    let line = sp_pr
        .and_then(|pr| xml.child(pr, Ns::A, "ln"))
        .and_then(|ln| drawing::outline(ctx, xml, ln, None))
        .map(|outline| outline.stroke);
    let mut points = Vec::new();
    for point in xml.children_named(node, Ns::C, "dPt") {
        let index = value_attr(xml, point, "idx")
            .and_then(|i| i.parse::<usize>().ok())
            .unwrap_or(0);
        if let Some(fill) = xml
            .child(point, Ns::C, "spPr")
            .and_then(|pr| drawing::fill_of(ctx, xml, pr, None))
        {
            points.push((index, fill));
        }
    }
    let marker = xml
        .child(node, Ns::C, "marker")
        .is_none_or(|marker| value_attr(xml, marker, "symbol").as_deref() != Some("none"));
    let labels = xml
        .child(node, Ns::C, "dLbls")
        .map_or(chart_labels, |labels| {
            flag(xml, labels, "showVal") && !flag(xml, labels, "delete")
        });
    Series {
        name,
        categories,
        values,
        x_values,
        fill,
        line,
        points,
        marker,
        labels,
        format,
    }
}

/// Text in the chart's font, laid out on one line: its width, height, and items.
fn label(
    ctx: &mut Ctx<'_>,
    text: &str,
    size: f32,
    bold: bool,
    color: Color,
) -> (f32, f32, Vec<Item>) {
    let names = vec![
        ctx.theme.font("+mn-lt").unwrap_or("Calibri").to_lowercase(),
        "helvetica neue".into(),
    ];
    let mut style = Style::new(ctx.fonts.intern(names));
    style.display = Display::Block;
    style.white_space = WhiteSpace::Pre;
    style.font_size = size;
    style.weight = if bold { 700 } else { 400 };
    style.color = color;
    let style = Rc::new(style);
    let block = Block::new(
        Rc::clone(&style),
        Kind::Inline(vec![Inline::Text(text.to_owned(), style)]),
    );
    let laid = measure(ctx.fonts, ctx.images, &block, 1.0e5);
    let width = laid
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Text { x, width, .. } => Some(x + width),
            _ => None,
        })
        .fold(0.0, f32::max);
    (width, laid.height, laid.items)
}

fn place(items: Vec<Item>, x: f32, y: f32) -> Item {
    Item::Group(Box::new(Group::at(x, y, items)))
}

fn rect(x: f32, y: f32, w: f32, h: f32, fill: Option<Paint>, stroke: Option<Stroke>) -> Item {
    Item::Path {
        x,
        y,
        shape: Rc::new(Shape {
            path: Path::rect(0.0, 0.0, w.max(0.0), h.max(0.0)),
            fill,
            even_odd: false,
            stroke,
        }),
    }
}

fn line(points: &[(f32, f32)], stroke: Stroke) -> Item {
    let mut path = Path::new();
    for (index, &(x, y)) in points.iter().enumerate() {
        if index == 0 {
            path.move_to(x, y);
        } else {
            path.line_to(x, y);
        }
    }
    Item::Path {
        x: 0.0,
        y: 0.0,
        shape: Rc::new(Shape {
            path,
            fill: None,
            even_odd: false,
            stroke: Some(stroke),
        }),
    }
}

fn stroke(color: Color, width: f32) -> Stroke {
    Stroke {
        color,
        width,
        dash: Vec::new(),
        cap: Cap::Round,
        join: Join::Round,
    }
}

const GRID: Color = Color {
    r: 0.85,
    g: 0.85,
    b: 0.85,
    a: 1.0,
};
const TEXT: Color = Color {
    r: 0.35,
    g: 0.35,
    b: 0.35,
    a: 1.0,
};

/// A round axis scale covering `low` to `high`: its minimum, maximum, and step.
fn scale(
    low: f64,
    high: f64,
    fixed_min: Option<f64>,
    fixed_max: Option<f64>,
    unit: Option<f64>,
) -> (f64, f64, f64) {
    let mut low = fixed_min.unwrap_or(low.min(0.0));
    let mut high = fixed_max.unwrap_or(high.max(0.0));
    if (high - low).abs() < f64::EPSILON {
        high = low + 1.0;
    }
    let span = high - low;
    let step = unit.filter(|u| *u > 0.0).unwrap_or_else(|| {
        let rough = span / 6.0;
        let magnitude = 10f64.powf(rough.log10().floor());
        let normalized = rough / magnitude;
        let nice = if normalized <= 1.0 {
            1.0
        } else if normalized <= 2.0 {
            2.0
        } else if normalized <= 5.0 {
            5.0
        } else {
            10.0
        };
        nice * magnitude
    });
    if fixed_min.is_none() {
        low = (low / step).floor() * step;
    }
    if fixed_max.is_none() {
        high = (high / step).ceil() * step;
    }
    (low, high, step)
}

/// Draws the chart in part `target` in a `w` by `h` box.
pub fn render(ctx: &mut Ctx<'_>, target: &str, w: f32, h: f32) -> Vec<Item> {
    let Ok(xml) = ctx.package.xml(target) else {
        ctx.warnings
            .note("a chart whose part is missing is not drawn");
        return Vec::new();
    };
    let rels = ctx.package.rels(target).unwrap_or_default();
    let mut inner = Ctx {
        theme: ctx.theme,
        color_map: ctx.color_map,
        package: ctx.package,
        part: target,
        rels: &rels,
        fonts: &mut *ctx.fonts,
        images: &mut *ctx.images,
        cache: &mut *ctx.cache,
        warnings: &mut *ctx.warnings,
    };
    draw(&mut inner, &xml, w, h)
}

fn draw<'p>(ctx: &mut Ctx<'p>, xml: &Xml, w: f32, h: f32) -> Vec<Item> {
    let mut cells = Cells::default();
    let root = xml.root();
    let Some(chart) = xml.child(root, Ns::C, "chart") else {
        return Vec::new();
    };
    let mut items = Vec::new();
    // The chart area.
    let space_pr = xml.child(root, Ns::C, "spPr");
    let area_fill = space_pr
        .and_then(|pr| drawing::fill_of(ctx, xml, pr, None))
        .unwrap_or(Fill::Solid(Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        }));
    let area_line = space_pr
        .and_then(|pr| xml.child(pr, Ns::A, "ln"))
        .and_then(|ln| drawing::outline(ctx, xml, ln, None))
        .map(|outline| outline.stroke);
    items.push(rect(0.0, 0.0, w, h, area_fill.paint(w, h, 0.0), area_line));
    let font_size = 10.0 * 4.0 / 3.0 * (w.min(h) / 300.0).clamp(0.7, 1.3);
    let mut top = 8.0;
    // The title.
    if let Some(title) = xml.child(chart, Ns::C, "title") {
        let text: String = xml
            .descendants(title)
            .filter(|&n| xml.local(n) == "t")
            .map(|n| xml.text(n).into_owned())
            .collect::<Vec<_>>()
            .join("");
        let plot_series_name = || {
            xml.descendants(chart)
                .find(|&n| xml.local(n) == "ser")
                .and_then(|ser| xml.child(ser, Ns::C, "tx"))
                .map(|tx| strings(xml, Some(tx)).join(" "))
                .unwrap_or_default()
        };
        let text = if text.is_empty() {
            plot_series_name()
        } else {
            text
        };
        if !text.is_empty() {
            let (tw, th, label_items) = label(ctx, &text, font_size * 1.4, false, TEXT);
            items.push(place(label_items, (w - tw) / 2.0, top));
            top += th + 6.0;
        }
    }
    let Some(plot_area) = xml.child(chart, Ns::C, "plotArea") else {
        return items;
    };
    let mut plots = Vec::new();
    for node in xml.children(plot_area) {
        let local = xml.local(node);
        let kind = match local {
            "barChart" | "bar3DChart" => ChartKind::Bar {
                horizontal: value_attr(xml, node, "barDir").as_deref() == Some("bar"),
            },
            "lineChart" | "line3DChart" | "stockChart" => ChartKind::Line,
            "areaChart" | "area3DChart" => ChartKind::Area,
            "pieChart" | "pie3DChart" | "ofPieChart" => ChartKind::Pie { hole: false },
            "doughnutChart" => ChartKind::Pie { hole: true },
            "scatterChart" | "bubbleChart" => ChartKind::Scatter,
            "radarChart" => ChartKind::Radar,
            "surfaceChart" | "surface3DChart" => {
                ctx.warnings.note("surface charts are not drawn");
                continue;
            }
            _ => continue,
        };
        if local.contains("3D") {
            ctx.warnings.note("3-D charts are drawn flat");
        }
        let grouping = match value_attr(xml, node, "grouping").as_deref() {
            Some("stacked") => Grouping::Stacked,
            Some("percentStacked") => Grouping::Percent,
            _ => Grouping::Clustered,
        };
        let chart_labels = xml
            .child(node, Ns::C, "dLbls")
            .is_some_and(|labels| flag(xml, labels, "showVal"));
        let series: Vec<Series> = xml
            .children_named(node, Ns::C, "ser")
            .collect::<Vec<_>>()
            .into_iter()
            .enumerate()
            .map(|(index, ser)| series(ctx, &mut cells, xml, ser, index, chart_labels))
            .collect();
        plots.push(Plot {
            kind,
            grouping,
            series,
            vary: flag(xml, node, "varyColors"),
            gap: value_attr(xml, node, "gapWidth")
                .and_then(|g| g.parse::<f32>().ok())
                .unwrap_or(150.0)
                / 100.0,
            overlap: value_attr(xml, node, "overlap")
                .and_then(|o| o.parse::<f32>().ok())
                .unwrap_or(0.0)
                / 100.0,
        });
    }
    if plots.is_empty() {
        ctx.warnings
            .note("a chart of a kind this reader does not draw is left empty");
        return items;
    }
    // The legend.
    let mut plot_rect = [8.0, top, w - 16.0, h - top - 8.0];
    if let Some(legend) = xml.child(chart, Ns::C, "legend") {
        let position = value_attr(xml, legend, "legendPos").unwrap_or_else(|| "r".into());
        let mut entries: Vec<(String, Color)> = Vec::new();
        let pie = matches!(plots[0].kind, ChartKind::Pie { .. });
        if pie || (plots[0].vary && plots[0].series.len() == 1) {
            let series = &plots[0].series[0];
            for (index, category) in series.categories.iter().enumerate() {
                entries.push((category.clone(), point_color(ctx, series, index, true)));
            }
        } else {
            let mut index = 0;
            for plot in &plots {
                for series in &plot.series {
                    let color = series_color(ctx, series, index, plot.kind);
                    entries.push((series.name.clone(), color));
                    index += 1;
                }
            }
        }
        let laid: Vec<(f32, f32, Vec<Item>, Color)> = entries
            .iter()
            .map(|(text, color)| {
                let (lw, lh, li) = label(ctx, text, font_size, false, TEXT);
                (lw, lh, li, *color)
            })
            .collect();
        let swatch = font_size * 0.7;
        let row_height = laid.iter().map(|l| l.1).fold(font_size, f32::max);
        if position == "r" || position == "l" || position == "tr" {
            let width = laid.iter().map(|l| l.0).fold(0.0, f32::max) + swatch + 12.0;
            let total = laid.len() as f32 * row_height;
            let x = if position == "l" {
                8.0
            } else {
                w - width - 4.0
            };
            let mut y = top + (plot_rect[3] - total).max(0.0) / 2.0;
            for (_, _, li, color) in laid {
                items.push(rect(
                    x,
                    y + (row_height - swatch) / 2.0,
                    swatch,
                    swatch,
                    Some(Paint::Solid(color)),
                    None,
                ));
                items.push(place(li, x + swatch + 4.0, y));
                y += row_height;
            }
            if position == "l" {
                plot_rect[0] += width;
            }
            plot_rect[2] -= width + 4.0;
        } else {
            let total: f32 = laid.iter().map(|l| l.0 + swatch + 16.0).sum();
            let y = if position == "t" {
                top
            } else {
                h - row_height - 6.0
            };
            let mut x = (w - total).max(0.0) / 2.0;
            for (lw, _, li, color) in laid {
                items.push(rect(
                    x,
                    y + (row_height - swatch) / 2.0,
                    swatch,
                    swatch,
                    Some(Paint::Solid(color)),
                    None,
                ));
                items.push(place(li, x + swatch + 4.0, y));
                x += lw + swatch + 16.0;
            }
            if position == "t" {
                plot_rect[1] += row_height + 4.0;
            }
            plot_rect[3] -= row_height + 8.0;
        }
    }
    // A manual layout of the plot area overrides the computed one.
    if let Some(manual) = xml
        .child(plot_area, Ns::C, "layout")
        .and_then(|layout| xml.child(layout, Ns::C, "manualLayout"))
    {
        let share = |name: &str| value_attr(xml, manual, name).and_then(|v| v.parse::<f32>().ok());
        if let (Some(x), Some(y), Some(lw), Some(lh)) =
            (share("x"), share("y"), share("w"), share("h"))
        {
            plot_rect = [x * w, y * h, lw * w, lh * h];
        }
    }
    let axes: Vec<NodeId> = xml
        .children(plot_area)
        .filter(|&n| matches!(xml.local(n), "valAx" | "catAx" | "dateAx"))
        .collect();
    for plot in &plots {
        match plot.kind {
            ChartKind::Pie { hole } => items.extend(pie(ctx, plot, plot_rect, hole, font_size)),
            ChartKind::Radar => items.extend(radar(ctx, plot, plot_rect)),
            _ => items.extend(cartesian(ctx, xml, plot, &axes, plot_rect, font_size)),
        }
    }
    items
}

fn series_color(ctx: &Ctx<'_>, series: &Series, index: usize, kind: ChartKind) -> Color {
    let own = match kind {
        ChartKind::Line | ChartKind::Scatter | ChartKind::Radar => {
            series.line.as_ref().map(|line| line.color)
        }
        _ => series.fill.as_ref().and_then(Fill::color),
    };
    own.or_else(|| series.fill.as_ref().and_then(Fill::color))
        .unwrap_or_else(|| accent(ctx, index))
}

fn point_color(ctx: &Ctx<'_>, series: &Series, index: usize, vary: bool) -> Color {
    if let Some((_, fill)) = series.points.iter().find(|(at, _)| *at == index)
        && let Some(color) = fill.color()
    {
        return color;
    }
    if vary {
        accent(ctx, index)
    } else {
        series
            .fill
            .as_ref()
            .and_then(Fill::color)
            .unwrap_or_else(|| accent(ctx, 0))
    }
}

fn pie(ctx: &mut Ctx<'_>, plot: &Plot, rect: [f32; 4], hole: bool, font_size: f32) -> Vec<Item> {
    let Some(series) = plot.series.first() else {
        return Vec::new();
    };
    let total: f64 = series.values.iter().flatten().filter(|v| **v > 0.0).sum();
    if total <= 0.0 {
        return Vec::new();
    }
    let radius = rect[2].min(rect[3]) / 2.0 * 0.9;
    let (cx, cy) = (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
    let mut items = Vec::new();
    let mut angle = -90.0f32;
    for (index, value) in series.values.iter().enumerate() {
        let Some(value) = value.filter(|v| *v > 0.0) else {
            continue;
        };
        let sweep = (value / total * 360.0) as f32;
        let mut path = Path::new();
        path.move_to(cx, cy);
        let start = angle.to_radians();
        path.line_to(cx + radius * start.cos(), cy + radius * start.sin());
        path.arc_to(radius, radius, angle, sweep);
        path.close();
        let color = point_color(ctx, series, index, true);
        items.push(Item::Path {
            x: 0.0,
            y: 0.0,
            shape: Rc::new(Shape {
                path,
                fill: Some(Paint::Solid(color)),
                even_odd: false,
                stroke: Some(stroke(
                    Color {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    1.0,
                )),
            }),
        });
        if series.labels {
            let middle = (angle + sweep / 2.0).to_radians();
            let text = crate::numfmt::format(value, &series.format, false).text;
            let (lw, lh, li) = label(ctx, &text, font_size, false, Color::BLACK);
            let r = radius * if hole { 0.75 } else { 0.65 };
            items.push(place(
                li,
                cx + r * middle.cos() - lw / 2.0,
                cy + r * middle.sin() - lh / 2.0,
            ));
        }
        angle += sweep;
    }
    if hole {
        let inner = radius * 0.5;
        items.push(Item::Path {
            x: 0.0,
            y: 0.0,
            shape: Rc::new(Shape {
                path: Path::ellipse(cx - inner, cy - inner, inner * 2.0, inner * 2.0),
                fill: Some(Paint::Solid(Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                })),
                even_odd: false,
                stroke: None,
            }),
        });
    }
    items
}

fn radar(ctx: &mut Ctx<'_>, plot: &Plot, rect: [f32; 4]) -> Vec<Item> {
    let count = plot
        .series
        .iter()
        .map(|s| s.values.len())
        .max()
        .unwrap_or(0);
    if count < 3 {
        return Vec::new();
    }
    let high = plot
        .series
        .iter()
        .flat_map(|s| s.values.iter().flatten())
        .fold(0.0f64, |a, b| a.max(*b));
    let (_, high, step) = scale(0.0, high, Some(0.0), None, None);
    let radius = rect[2].min(rect[3]) / 2.0 * 0.85;
    let (cx, cy) = (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
    let point = |index: usize, value: f64| {
        let angle = (index as f32 / count as f32 * 360.0 - 90.0).to_radians();
        let r = (value / high) as f32 * radius;
        (cx + r * angle.cos(), cy + r * angle.sin())
    };
    let mut items = Vec::new();
    let mut level = step;
    while level <= high + 1e-9 {
        let mut ring: Vec<(f32, f32)> = (0..count).map(|i| point(i, level)).collect();
        ring.push(ring[0]);
        items.push(line(&ring, stroke(GRID, 0.75)));
        level += step;
    }
    for (index, series) in plot.series.iter().enumerate() {
        let color = series_color(ctx, series, index, ChartKind::Radar);
        let mut points: Vec<(f32, f32)> = series
            .values
            .iter()
            .enumerate()
            .map(|(i, v)| point(i, v.unwrap_or(0.0)))
            .collect();
        if let Some(&first) = points.first() {
            points.push(first);
        }
        items.push(line(&points, stroke(color, 2.0)));
    }
    items
}

fn cartesian(
    ctx: &mut Ctx<'_>,
    xml: &Xml,
    plot: &Plot,
    axes: &[NodeId],
    area: [f32; 4],
    font_size: f32,
) -> Vec<Item> {
    let horizontal = matches!(plot.kind, ChartKind::Bar { horizontal: true });
    let value_axis = axes.iter().copied().find(|&a| xml.local(a) == "valAx");
    let category_axis = axes.iter().copied().find(|&a| xml.local(a) != "valAx");
    let deleted = |axis: Option<NodeId>| axis.is_some_and(|a| flag(xml, a, "delete"));
    let count = plot
        .series
        .iter()
        .map(|s| s.values.len().max(s.categories.len()))
        .max()
        .unwrap_or(0);
    if count == 0 {
        return Vec::new();
    }
    // The value range: stacked series add up.
    let (mut low, mut high) = (0.0f64, 0.0f64);
    match plot.grouping {
        Grouping::Percent => high = 100.0,
        Grouping::Stacked if !matches!(plot.kind, ChartKind::Scatter) => {
            for index in 0..count {
                let (mut up, mut down) = (0.0, 0.0);
                for series in &plot.series {
                    match series.values.get(index).copied().flatten() {
                        Some(v) if v >= 0.0 => up += v,
                        Some(v) => down += v,
                        None => {}
                    }
                }
                high = high.max(up);
                low = low.min(down);
            }
        }
        _ => {
            for value in plot.series.iter().flat_map(|s| s.values.iter().flatten()) {
                high = high.max(*value);
                low = low.min(*value);
            }
        }
    }
    let axis_number = |name: &str| {
        value_axis.and_then(|axis| {
            xml.child(axis, Ns::C, "scaling")
                .and_then(|s| value_attr(xml, s, name))
                .or_else(|| value_attr(xml, axis, name))
                .and_then(|v| v.parse::<f64>().ok())
        })
    };
    let (low, high, step) = scale(
        low,
        high,
        axis_number("min"),
        axis_number("max"),
        axis_number("majorUnit"),
    );
    let format = value_axis
        .and_then(|axis| xml.child(axis, Ns::C, "numFmt"))
        .and_then(|f| xml.attr(f, Ns::None, "formatCode"))
        .map(|f| f.into_owned())
        .or_else(|| plot.series.first().map(|s| s.format.clone()))
        .unwrap_or_else(|| "General".into());
    let format = if plot.grouping == Grouping::Percent {
        "0%".to_owned()
    } else {
        format
    };
    // Tick labels decide the margins of the plot.
    let mut ticks = Vec::new();
    let mut value = low;
    while value <= high + step * 1e-6 {
        let shown = if plot.grouping == Grouping::Percent {
            value / 100.0
        } else {
            value
        };
        let text = crate::numfmt::format(shown, &format, false).text;
        ticks.push((value, label(ctx, &text, font_size, false, TEXT)));
        value += step;
    }
    let categories: Vec<String> = plot
        .series
        .iter()
        .find(|s| !s.categories.is_empty())
        .map(|s| s.categories.clone())
        .unwrap_or_else(|| (1..=count).map(|i| i.to_string()).collect());
    let category_labels: Vec<(f32, f32, Vec<Item>)> = if deleted(category_axis) {
        Vec::new()
    } else {
        categories
            .iter()
            .map(|c| label(ctx, c, font_size, false, TEXT))
            .collect()
    };
    let value_width = if deleted(value_axis) {
        0.0
    } else {
        ticks.iter().map(|t| t.1.0).fold(0.0, f32::max)
    };
    let label_height = ticks.first().map_or(font_size, |t| t.1.1);
    let category_size = if horizontal {
        category_labels.iter().map(|l| l.0).fold(0.0, f32::max)
    } else if category_labels.is_empty() {
        0.0
    } else {
        label_height
    };
    let [rx, ry, rw, rh] = area;
    let (px, py, pw, ph) = if horizontal {
        (
            rx + category_size + 6.0,
            ry + 4.0,
            (rw - category_size - 10.0).max(1.0),
            (rh - label_height - 10.0).max(1.0),
        )
    } else {
        (
            rx + value_width + 6.0,
            ry + 4.0,
            (rw - value_width - 10.0).max(1.0),
            (rh - category_size - 10.0).max(1.0),
        )
    };
    let to_axis = |value: f64| ((value - low) / (high - low)) as f32;
    let mut items = Vec::new();
    // Gridlines and value labels.
    let gridlines =
        value_axis.is_none_or(|axis| xml.child(axis, Ns::C, "majorGridlines").is_some());
    for (value, (lw, lh, li)) in ticks {
        let t = to_axis(value);
        if horizontal {
            let x = px + t * pw;
            if gridlines {
                items.push(line(&[(x, py), (x, py + ph)], stroke(GRID, 0.75)));
            }
            if !deleted(value_axis) {
                items.push(place(li, x - lw / 2.0, py + ph + 4.0));
            }
        } else {
            let y = py + ph - t * ph;
            if gridlines {
                items.push(line(&[(px, y), (px + pw, y)], stroke(GRID, 0.75)));
            }
            if !deleted(value_axis) {
                items.push(place(li, px - lw - 4.0, y - lh / 2.0));
            }
        }
    }
    // The category axis line and labels.
    let band = if horizontal { ph } else { pw } / count as f32;
    let axis_color = Color {
        r: 0.75,
        g: 0.75,
        b: 0.75,
        a: 1.0,
    };
    let zero = to_axis(0.0f64.clamp(low, high));
    if horizontal {
        let x = px + zero * pw;
        items.push(line(&[(x, py), (x, py + ph)], stroke(axis_color, 0.75)));
    } else {
        let y = py + ph - zero * ph;
        items.push(line(&[(px, y), (px + pw, y)], stroke(axis_color, 0.75)));
    }
    let category_step = if horizontal {
        1
    } else {
        let widest = category_labels.iter().map(|l| l.0).fold(0.0, f32::max);
        ((widest + 4.0) / band).ceil().max(1.0) as usize
    };
    for (index, (lw, lh, li)) in category_labels.into_iter().enumerate() {
        if index % category_step != 0 {
            continue;
        }
        let middle = band * (index as f32 + 0.5);
        if horizontal {
            items.push(place(li, px - lw - 6.0, py + ph - middle - lh / 2.0));
        } else {
            items.push(place(li, px + middle - lw / 2.0, py + ph + 4.0));
        }
    }
    // The series.
    let series_count = plot.series.len().max(1);
    let mut stack_up = vec![0.0f64; count];
    let mut stack_down = vec![0.0f64; count];
    let totals: Vec<f64> = (0..count)
        .map(|index| {
            plot.series
                .iter()
                .filter_map(|s| s.values.get(index).copied().flatten())
                .map(f64::abs)
                .sum()
        })
        .collect();
    for (series_index, series) in plot.series.iter().enumerate() {
        let color = series_color(ctx, series, series_index, plot.kind);
        let mut points: Vec<Option<(f32, f32)>> = Vec::with_capacity(count);
        for index in 0..count {
            let Some(mut value) = series.values.get(index).copied().flatten() else {
                points.push(None);
                continue;
            };
            if plot.grouping == Grouping::Percent && totals[index] > 0.0 {
                value = value / totals[index] * 100.0;
            }
            let (from, to) = match plot.grouping {
                Grouping::Clustered => (0.0f64.clamp(low, high), value),
                _ => {
                    let stack = if value >= 0.0 {
                        &mut stack_up[index]
                    } else {
                        &mut stack_down[index]
                    };
                    let from = *stack;
                    *stack += value;
                    (from, *stack)
                }
            };
            match plot.kind {
                ChartKind::Bar { .. } => {
                    let gap = band * plot.gap / (1.0 + plot.gap);
                    let groups = if plot.grouping == Grouping::Clustered {
                        series_count as f32 - plot.overlap * (series_count as f32 - 1.0)
                    } else {
                        1.0
                    };
                    let thickness = (band - gap) / groups.max(1.0);
                    let offset = if plot.grouping == Grouping::Clustered {
                        gap / 2.0 + series_index as f32 * thickness * (1.0 - plot.overlap)
                    } else {
                        gap / 2.0
                    };
                    let (a, b) = (to_axis(from.clamp(low, high)), to_axis(to.clamp(low, high)));
                    let fill_color =
                        point_color(ctx, series, index, plot.vary && series_count == 1);
                    let fill_color =
                        if series.points.iter().any(|(at, _)| *at == index) || plot.vary {
                            fill_color
                        } else {
                            color
                        };
                    let item = if horizontal {
                        let y = py + ph - band * (index as f32 + 1.0) + offset;
                        rect(
                            px + a.min(b) * pw,
                            y,
                            (b - a).abs() * pw,
                            thickness,
                            Some(Paint::Solid(fill_color)),
                            None,
                        )
                    } else {
                        let x = px + band * index as f32 + offset;
                        rect(
                            x,
                            py + ph - a.max(b) * ph,
                            thickness,
                            (b - a).abs() * ph,
                            Some(Paint::Solid(fill_color)),
                            None,
                        )
                    };
                    items.push(item);
                    if series.labels {
                        let text = crate::numfmt::format(value, &series.format, false).text;
                        let (lw, lh, li) = label(ctx, &text, font_size * 0.9, false, Color::BLACK);
                        if horizontal {
                            let y = py + ph - band * (index as f32 + 1.0) + offset;
                            items.push(place(li, px + b * pw + 3.0, y + (thickness - lh) / 2.0));
                        } else {
                            let x = px + band * index as f32 + offset;
                            items.push(place(
                                li,
                                x + (thickness - lw) / 2.0,
                                py + ph - b * ph - lh - 2.0,
                            ));
                        }
                    }
                }
                _ => {
                    let x = if plot.kind == ChartKind::Scatter && !series.x_values.is_empty() {
                        let xs: Vec<f64> = series.x_values.iter().flatten().copied().collect();
                        let (xmin, xmax) = xs
                            .iter()
                            .fold((f64::MAX, f64::MIN), |(a, b), v| (a.min(*v), b.max(*v)));
                        let xv = series
                            .x_values
                            .get(index)
                            .copied()
                            .flatten()
                            .unwrap_or(xmin);
                        let span = (xmax - xmin).max(f64::EPSILON);
                        px + ((xv - xmin) / span) as f32 * pw
                    } else {
                        px + band * (index as f32 + 0.5)
                    };
                    let y = py + ph - to_axis(to.clamp(low, high)) * ph;
                    points.push(Some((x, y)));
                }
            }
        }
        if matches!(
            plot.kind,
            ChartKind::Line | ChartKind::Scatter | ChartKind::Area
        ) {
            let visible: Vec<(f32, f32)> = points.iter().flatten().copied().collect();
            if plot.kind == ChartKind::Area && visible.len() > 1 {
                let base_y = py + ph - zero * ph;
                let mut path = Path::new();
                path.move_to(visible[0].0, base_y);
                for &(x, y) in &visible {
                    path.line_to(x, y);
                }
                path.line_to(visible[visible.len() - 1].0, base_y);
                path.close();
                let fill_color = series.fill.as_ref().and_then(Fill::color).unwrap_or(color);
                items.push(Item::Path {
                    x: 0.0,
                    y: 0.0,
                    shape: Rc::new(Shape {
                        path,
                        fill: Some(Paint::Solid(fill_color)),
                        even_odd: false,
                        stroke: None,
                    }),
                });
            } else {
                let width = series
                    .line
                    .as_ref()
                    .map_or(2.25, |line| line.width.max(0.75));
                let scatter_only = plot.kind == ChartKind::Scatter && series.line.is_none();
                if !scatter_only {
                    // Gaps in the data break the line.
                    let mut run = Vec::new();
                    for point in &points {
                        match point {
                            Some(p) => run.push(*p),
                            None => {
                                if run.len() > 1 {
                                    items.push(line(&run, stroke(color, width)));
                                }
                                run.clear();
                            }
                        }
                    }
                    if run.len() > 1 {
                        items.push(line(&run, stroke(color, width)));
                    }
                }
                if series.marker && (plot.kind == ChartKind::Scatter || visible.len() < 40) {
                    let size = 5.0;
                    for &(x, y) in &visible {
                        items.push(Item::Path {
                            x: 0.0,
                            y: 0.0,
                            shape: Rc::new(Shape {
                                path: Path::ellipse(x - size / 2.0, y - size / 2.0, size, size),
                                fill: Some(Paint::Solid(color)),
                                even_odd: false,
                                stroke: None,
                            }),
                        });
                    }
                }
            }
            if series.labels {
                for (index, point) in points.iter().enumerate() {
                    let (Some((x, y)), Some(value)) =
                        (point, series.values.get(index).copied().flatten())
                    else {
                        continue;
                    };
                    let text = crate::numfmt::format(value, &series.format, false).text;
                    let (lw, lh, li) = label(ctx, &text, font_size * 0.9, false, Color::BLACK);
                    items.push(place(li, x - lw / 2.0, y - lh - 3.0));
                }
            }
        }
    }
    items
}
