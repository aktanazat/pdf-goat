//! Conditional formats evaluated once for printing: cell value comparisons, text tests,
//! top and bottom ranks, averages, duplicates, blanks and errors, date periods, formulas,
//! colour scales, data bars, and icon sets.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pdf_compose::print::Color;

use crate::formula::eval::{self, Source, Unsupported, V};
use crate::report::Warnings;

use super::Workbook;
use super::cells::{Cell, Range, Rule, Sheet, Value};
use super::styles::{Borders, Font};

/// What the rules that apply give one cell.
#[derive(Clone, Debug, Default)]
pub struct Applied {
    pub font: Font,
    pub fill: Option<Color>,
    pub borders: Borders,
    pub num_fmt: Option<String>,
    /// A data bar: its length as a share of the cell and its colour.
    pub bar: Option<(f32, Color)>,
    /// An icon: its bucket from the lowest and the set's bucket count.
    pub icon: Option<(usize, usize, String)>,
}

/// A cell's value as formulas read it.
pub fn value_of(value: &Value) -> V {
    match value {
        Value::Empty => V::Blank,
        Value::Number(n) => V::Num(*n),
        Value::Text(t) => V::Text(Rc::clone(t)),
        Value::Rich(r) => V::Text(Rc::from(r.text.as_str())),
        Value::Bool(b) => V::Bool(*b),
        Value::Error(e) => V::Err(match e.as_ref() {
            "#DIV/0!" => "#DIV/0!",
            "#VALUE!" => "#VALUE!",
            "#NAME?" => "#NAME?",
            "#NUM!" => "#NUM!",
            "#N/A" => "#N/A",
            "#NULL!" => "#NULL!",
            _ => "#REF!",
        }),
    }
}

/// Cell values of a workbook for formulas evaluated on one of its sheets.
pub struct SheetSource<'a, 'p> {
    pub book: &'a Workbook<'p>,
    pub index: usize,
    pub sheet: &'a Sheet,
    others: RefCell<HashMap<String, Option<Rc<Sheet>>>>,
}

impl<'a, 'p> SheetSource<'a, 'p> {
    pub fn new(book: &'a Workbook<'p>, index: usize, sheet: &'a Sheet) -> Self {
        Self {
            book,
            index,
            sheet,
            others: RefCell::default(),
        }
    }

    fn other(&self, name: &str) -> Result<Option<Rc<Sheet>>, Unsupported> {
        if let Some(found) = self.others.borrow().get(name) {
            return Ok(found.clone());
        }
        let position = self
            .book
            .sheets
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(name));
        let loaded = match position {
            Some(position) if !self.book.sheets[position].chart => Some(Rc::new(
                self.book
                    .sheet(position)
                    .map_err(|error| Unsupported(error.to_string()))?,
            )),
            _ => None,
        };
        self.others
            .borrow_mut()
            .insert(name.to_owned(), loaded.clone());
        Ok(loaded)
    }

    fn is_own(&self, sheet: Option<&str>) -> bool {
        sheet.is_none_or(|name| {
            self.book
                .sheets
                .get(self.index)
                .is_some_and(|s| s.name.eq_ignore_ascii_case(name))
        })
    }
}

impl Source for SheetSource<'_, '_> {
    fn value(&self, sheet: Option<&str>, col: u32, row: u32) -> Result<V, Unsupported> {
        if self.is_own(sheet) {
            return Ok(self
                .sheet
                .cell(col, row)
                .map_or(V::Blank, |c| value_of(&c.value)));
        }
        let Some(name) = sheet else {
            return Ok(V::Blank);
        };
        match self.other(name)? {
            Some(other) => Ok(other
                .cell(col, row)
                .map_or(V::Blank, |c| value_of(&c.value))),
            None => Ok(V::Err("#REF!")),
        }
    }

    fn name(&self, name: &str) -> Option<String> {
        let local = self
            .book
            .defined
            .iter()
            .find(|d| d.local == Some(self.index) && d.name.eq_ignore_ascii_case(name));
        local
            .or_else(|| {
                self.book
                    .defined
                    .iter()
                    .find(|d| d.local.is_none() && d.name.eq_ignore_ascii_case(name))
            })
            .map(|d| d.value.clone())
    }

    fn extent(&self, sheet: Option<&str>) -> (u32, u32) {
        let extent_of = |s: &Sheet| {
            let row = s.rows.last().map_or(0, |r| r.index);
            let col = s
                .rows
                .iter()
                .filter_map(|r| r.cells.last().map(|c| c.col))
                .max()
                .unwrap_or(0);
            (col, row)
        };
        if self.is_own(sheet) {
            return extent_of(self.sheet);
        }
        sheet
            .and_then(|name| self.other(name).ok().flatten())
            .map_or((0, 0), |s| extent_of(&s))
    }

    fn date1904(&self) -> bool {
        self.book.date1904
    }
}

/// Statistics a rule needs from all the cells it covers.
#[derive(Default)]
struct Stats {
    numbers: Vec<f64>,
    /// How often each value (text folded to lower case) occurs.
    counts: HashMap<String, usize>,
    /// Colour scale, data bar, and icon thresholds, low to high.
    points: Vec<f64>,
    min: f64,
    max: f64,
}

fn key(value: &Value) -> Option<String> {
    match value {
        Value::Empty => None,
        Value::Number(n) => Some(format!("n{n}")),
        Value::Bool(b) => Some(format!("b{b}")),
        other => other.text().map(|t| format!("t{}", t.to_lowercase())),
    }
}

/// The conditional formats of one sheet, ready to apply.
pub struct Formats<'a, 'p> {
    source: SheetSource<'a, 'p>,
    rules: Vec<(Rule, Stats)>,
    unsupported: RefCell<Vec<String>>,
}

impl<'a, 'p> Formats<'a, 'p> {
    pub fn new(book: &'a Workbook<'p>, index: usize, sheet: &'a Sheet) -> Self {
        let source = SheetSource::new(book, index, sheet);
        let mut rules: Vec<Rule> = sheet.rules.clone();
        rules.sort_by_key(|rule| rule.priority);
        let (max_col, max_row) = source.extent(None);
        let rules = rules
            .into_iter()
            .map(|rule| {
                let stats = stats(&source, sheet, &rule, max_col, max_row);
                (rule, stats)
            })
            .collect();
        Self {
            source,
            rules,
            unsupported: RefCell::default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Notes the rules that could not be evaluated.
    pub fn report(&self, warnings: &mut Warnings) {
        for reason in self.unsupported.borrow().iter() {
            warnings.note(&format!(
                "a conditional format using {reason} is not applied"
            ));
        }
    }

    fn unsupported(&self, reason: String) {
        let mut list = self.unsupported.borrow_mut();
        if !list.contains(&reason) {
            list.push(reason);
        }
    }

    /// The formats the rules give the cell at (col, row).
    pub fn at(
        &self,
        col: u32,
        row: u32,
        cell: Option<&Cell>,
        dxfs: &[super::styles::Dxf],
    ) -> Option<Applied> {
        let mut applied: Option<Applied> = None;
        let value = cell.map_or(Value::Empty, |c| c.value.clone());
        for (rule, stats) in &self.rules {
            let Some(anchor) = rule.ranges.iter().find(|r| r.contains(col, row)) else {
                continue;
            };
            let first = rule.ranges.first().copied().unwrap_or(*anchor);
            let hit = match self.matches(rule, stats, &value, col, row, first) {
                Ok(hit) => hit,
                Err(Unsupported(reason)) => {
                    self.unsupported(reason);
                    false
                }
            };
            if !hit {
                continue;
            }
            let out = applied.get_or_insert_with(Applied::default);
            match rule.kind.as_str() {
                "colorScale" => {
                    if out.fill.is_none()
                        && let Value::Number(n) = value
                    {
                        out.fill = scale_color(&stats.points, &rule.colors, n);
                    }
                }
                "dataBar" => {
                    if out.bar.is_none()
                        && let Value::Number(n) = value
                    {
                        let span = (stats.max - stats.min).max(f64::EPSILON);
                        let share = ((n - stats.min) / span).clamp(0.0, 1.0) as f32;
                        let color = rule.colors.first().copied().unwrap_or(Color {
                            r: 0.39,
                            g: 0.56,
                            b: 0.78,
                            a: 1.0,
                        });
                        out.bar = Some((0.1 + 0.8 * share, color));
                    }
                }
                "iconSet" => {
                    if out.icon.is_none()
                        && let Value::Number(n) = value
                    {
                        let bucket = stats
                            .points
                            .iter()
                            .filter(|p| n >= **p)
                            .count()
                            .saturating_sub(1);
                        out.icon = Some((
                            bucket,
                            stats.points.len().max(1),
                            rule.icon_set.clone().unwrap_or_default(),
                        ));
                    }
                }
                _ => {
                    if let Some(dxf) = rule.dxf.and_then(|i| dxfs.get(i)) {
                        let mut font = dxf.font.clone();
                        font.merge(&out.font);
                        out.font = font;
                        if out.fill.is_none() {
                            out.fill = dxf.fill;
                        }
                        let mut borders = dxf.borders.clone();
                        borders.merge(&out.borders);
                        out.borders = borders;
                        if out.num_fmt.is_none() {
                            out.num_fmt = dxf.num_fmt.clone();
                        }
                    }
                }
            }
            if rule.stop {
                break;
            }
        }
        applied
    }

    fn formula(&self, text: &str, first: Range, col: u32, row: u32) -> Result<V, Unsupported> {
        let shifted = crate::formula::shift(
            text,
            i64::from(col) - i64::from(first.c1),
            i64::from(row) - i64::from(first.r1),
        );
        eval::evaluate(&shifted, &self.source, (col, row))
    }

    fn matches(
        &self,
        rule: &Rule,
        stats: &Stats,
        value: &Value,
        col: u32,
        row: u32,
        first: Range,
    ) -> Result<bool, Unsupported> {
        let v = value_of(value);
        let text = || value.text().unwrap_or("").to_lowercase();
        Ok(match rule.kind.as_str() {
            "cellIs" => {
                if matches!(value, Value::Empty) {
                    return Ok(false);
                }
                let operand = |index: usize| -> Result<V, Unsupported> {
                    match rule.formulas.get(index) {
                        Some(f) => self.formula(f, first, col, row),
                        None => Ok(V::Blank),
                    }
                };
                let a = operand(0)?;
                let order = |x: &V| compare(&v, x);
                use std::cmp::Ordering::*;
                match rule.operator.as_deref().unwrap_or("equal") {
                    "between" => {
                        let b = operand(1)?;
                        let (low, high) = if compare(&a, &b) == Greater {
                            (b, a)
                        } else {
                            (a, b)
                        };
                        order(&low) != Less && order(&high) != Greater
                    }
                    "notBetween" => {
                        let b = operand(1)?;
                        let (low, high) = if compare(&a, &b) == Greater {
                            (b, a)
                        } else {
                            (a, b)
                        };
                        order(&low) == Less || order(&high) == Greater
                    }
                    "equal" => order(&a) == Equal,
                    "notEqual" => order(&a) != Equal,
                    "greaterThan" => order(&a) == Greater,
                    "lessThan" => order(&a) == Less,
                    "greaterThanOrEqual" => order(&a) != Less,
                    "lessThanOrEqual" => order(&a) != Greater,
                    _ => false,
                }
            }
            "expression" => match rule.formulas.first() {
                Some(f) => match self.formula(f, first, col, row)? {
                    V::Bool(b) => b,
                    V::Num(n) => n != 0.0,
                    _ => false,
                },
                None => false,
            },
            "containsText" => rule
                .text
                .as_ref()
                .is_some_and(|t| text().contains(&t.to_lowercase())),
            "notContainsText" => rule
                .text
                .as_ref()
                .is_some_and(|t| !text().contains(&t.to_lowercase())),
            "beginsWith" => rule
                .text
                .as_ref()
                .is_some_and(|t| text().starts_with(&t.to_lowercase())),
            "endsWith" => rule
                .text
                .as_ref()
                .is_some_and(|t| text().ends_with(&t.to_lowercase())),
            "containsBlanks" => {
                value.is_empty() || value.text().is_some_and(|t| t.trim().is_empty())
            }
            "notContainsBlanks" => {
                !(value.is_empty() || value.text().is_some_and(|t| t.trim().is_empty()))
            }
            "containsErrors" => matches!(value, Value::Error(_)),
            "notContainsErrors" => !matches!(value, Value::Error(_)),
            "duplicateValues" | "uniqueValues" => key(value).is_some_and(|k| {
                let count = stats.counts.get(&k).copied().unwrap_or(0);
                (rule.kind == "duplicateValues") == (count > 1)
            }),
            "top10" => match value {
                Value::Number(n) => {
                    let mut sorted = stats.numbers.clone();
                    sorted.sort_by(f64::total_cmp);
                    let rank = rule.rank.unwrap_or(10.0);
                    let count = if rule.percent {
                        ((sorted.len() as f64 * rank / 100.0).floor() as usize).max(1)
                    } else {
                        rank as usize
                    };
                    if sorted.is_empty() || count == 0 {
                        false
                    } else if rule.bottom {
                        *n <= sorted[(count - 1).min(sorted.len() - 1)]
                    } else {
                        *n >= sorted[sorted.len() - count.min(sorted.len())]
                    }
                }
                _ => false,
            },
            "aboveAverage" => match value {
                Value::Number(n) if !stats.numbers.is_empty() => {
                    let count = stats.numbers.len() as f64;
                    let mean = stats.numbers.iter().sum::<f64>() / count;
                    let offset = rule.std_dev.map_or(0.0, |k| {
                        let variance = stats
                            .numbers
                            .iter()
                            .map(|x| (x - mean).powi(2))
                            .sum::<f64>()
                            / count;
                        k * variance.sqrt()
                    });
                    match (rule.above, rule.equal_average) {
                        (true, false) => *n > mean + offset,
                        (true, true) => *n >= mean + offset,
                        (false, false) => *n < mean - offset,
                        (false, true) => *n <= mean - offset,
                    }
                }
                _ => false,
            },
            "timePeriod" => match value {
                Value::Number(n) => time_period(
                    rule.time_period.as_deref().unwrap_or(""),
                    *n,
                    self.source.book.date1904,
                ),
                _ => false,
            },
            "colorScale" | "dataBar" | "iconSet" => matches!(value, Value::Number(_)),
            other => return Err(Unsupported(format!("the rule type {other}"))),
        })
    }
}

fn compare(a: &V, b: &V) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (V::Num(x), V::Num(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (V::Text(x), V::Text(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (V::Num(_), V::Text(_)) => Ordering::Less,
        (V::Text(_), V::Num(_)) => Ordering::Greater,
        (V::Bool(x), V::Bool(y)) => x.cmp(y),
        (V::Blank, V::Num(y)) => 0.0f64.partial_cmp(y).unwrap_or(Ordering::Equal),
        (V::Num(x), V::Blank) => x.partial_cmp(&0.0).unwrap_or(Ordering::Equal),
        _ => Ordering::Equal,
    }
}

/// Whether the date serial `n` falls in a period relative to today.
fn time_period(period: &str, n: f64, date1904: bool) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let today = (now / 86_400.0).floor() + if date1904 { 24_107.0 } else { 25_569.0 };
    let day = n.floor();
    let (_, _, _, weekday) = crate::numfmt::civil(today, date1904);
    let week_start = today - f64::from(weekday);
    let (ty, tm, _, _) = crate::numfmt::civil(today, date1904);
    let (y, m, _, _) = crate::numfmt::civil(day, date1904);
    let month_index = |y: i64, m: u32| y * 12 + i64::from(m);
    match period {
        "today" => day == today,
        "yesterday" => day == today - 1.0,
        "tomorrow" => day == today + 1.0,
        "last7Days" => day > today - 7.0 && day <= today,
        "thisWeek" => day >= week_start && day < week_start + 7.0,
        "lastWeek" => day >= week_start - 7.0 && day < week_start,
        "nextWeek" => day >= week_start + 7.0 && day < week_start + 14.0,
        "thisMonth" => month_index(y, m) == month_index(ty, tm),
        "lastMonth" => month_index(y, m) == month_index(ty, tm) - 1,
        "nextMonth" => month_index(y, m) == month_index(ty, tm) + 1,
        _ => false,
    }
}

fn scale_color(points: &[f64], colors: &[Color], n: f64) -> Option<Color> {
    if points.len() < 2 || colors.len() < points.len() {
        return None;
    }
    let index = points
        .windows(2)
        .position(|w| n <= w[1])
        .unwrap_or(points.len() - 2);
    let (low, high) = (points[index], points[index + 1]);
    let t = if high > low {
        ((n - low) / (high - low)).clamp(0.0, 1.0) as f32
    } else {
        1.0
    };
    let (a, b) = (colors[index], colors[index + 1]);
    Some(Color {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.0,
    })
}

fn stats(
    source: &SheetSource<'_, '_>,
    sheet: &Sheet,
    rule: &Rule,
    max_col: u32,
    max_row: u32,
) -> Stats {
    let mut stats = Stats::default();
    let needs = matches!(
        rule.kind.as_str(),
        "top10"
            | "aboveAverage"
            | "duplicateValues"
            | "uniqueValues"
            | "colorScale"
            | "dataBar"
            | "iconSet"
    );
    if !needs {
        return stats;
    }
    for range in &rule.ranges {
        let r2 = range.r2.min(max_row);
        let c2 = range.c2.min(max_col);
        let start = sheet.rows.partition_point(|r| r.index < range.r1);
        for row in sheet.rows[start..].iter().take_while(|r| r.index <= r2) {
            for cell in row
                .cells
                .iter()
                .filter(|c| (range.c1..=c2).contains(&c.col))
            {
                if let Value::Number(n) = cell.value {
                    stats.numbers.push(n);
                }
                if let Some(k) = key(&cell.value) {
                    *stats.counts.entry(k).or_insert(0) += 1;
                }
            }
        }
    }
    let mut sorted = stats.numbers.clone();
    sorted.sort_by(f64::total_cmp);
    stats.min = sorted.first().copied().unwrap_or(0.0);
    stats.max = sorted.last().copied().unwrap_or(0.0);
    let percentile = |p: f64| {
        if sorted.is_empty() {
            return 0.0;
        }
        let position = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
        let low = position.floor() as usize;
        let high = position.ceil() as usize;
        sorted[low] + (sorted[high] - sorted[low]) * (position - low as f64)
    };
    let first = rule.ranges.first().copied().unwrap_or(Range::cell(0, 0));
    for (kind, value) in &rule.points {
        let number = value.as_deref().and_then(|v| v.trim().parse::<f64>().ok());
        let point = match kind.as_str() {
            "min" => stats.min,
            "max" => stats.max,
            "num" => number
                .or_else(|| {
                    value.as_deref().and_then(|f| {
                        match eval::evaluate(f, source, (first.c1, first.r1)) {
                            Ok(V::Num(n)) => Some(n),
                            _ => None,
                        }
                    })
                })
                .unwrap_or(0.0),
            "percent" => stats.min + (stats.max - stats.min) * number.unwrap_or(0.0) / 100.0,
            "percentile" => percentile(number.unwrap_or(50.0) / 100.0),
            "formula" => value
                .as_deref()
                .and_then(|f| match eval::evaluate(f, source, (first.c1, first.r1)) {
                    Ok(V::Num(n)) => Some(n),
                    _ => None,
                })
                .unwrap_or(0.0),
            _ => stats.min,
        };
        stats.points.push(point);
    }
    if rule.kind == "dataBar" && stats.points.len() >= 2 {
        stats.min = stats.points[0];
        stats.max = stats.points[1];
    }
    stats
}
