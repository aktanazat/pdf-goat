//! Formulas parsed and evaluated: Excel's operators and precedence, references and
//! ranges across sheets, defined names, arrays, and the worksheet functions the
//! evaluator's dispatch names.
//! A formula using anything else, or a volatile function, is reported as unevaluable so
//! the caller can leave its value to the spreadsheet application.

use std::rc::Rc;

use super::{Token, tokenize};
use crate::numfmt::{Rounding, fifteen};
use crate::sheet::cells::parse_range;

/// A value a formula computes.
#[derive(Clone, Debug, PartialEq)]
pub enum V {
    Blank,
    Num(f64),
    Text(Rc<str>),
    Bool(bool),
    Err(&'static str),
    Array(Rc<Table>),
}

impl V {
    fn text(s: impl Into<Rc<str>>) -> V {
        V::Text(s.into())
    }

    fn array(rows: Vec<Vec<V>>) -> V {
        V::Array(Rc::new(Table::full(rows)))
    }
}

/// The values of a rectangle `rows` by `cols`: those stored at its top left, and blank
/// cells past them, which take no memory (a range keeps its declared size past the
/// sheet's data).
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub rows: usize,
    pub cols: usize,
    data: Vec<Vec<V>>,
}

impl Table {
    fn full(data: Vec<Vec<V>>) -> Table {
        Table {
            rows: data.len(),
            cols: data.iter().map(Vec::len).max().unwrap_or(0),
            data,
        }
    }

    /// The value at row `r`, column `c` (from 0).
    pub fn get(&self, r: usize, c: usize) -> V {
        self.data
            .get(r)
            .and_then(|row| row.get(c))
            .cloned()
            .unwrap_or(V::Blank)
    }

    /// The stored values, row by row, with their positions.
    fn stored(&self) -> impl Iterator<Item = (usize, usize, &V)> {
        self.data
            .iter()
            .enumerate()
            .flat_map(|(r, row)| row.iter().enumerate().map(move |(c, v)| (r, c, v)))
    }

    /// The rows and columns that hold stored values.
    fn stored_size(&self) -> (usize, usize) {
        (
            self.data.len(),
            self.data.iter().map(Vec::len).max().unwrap_or(0),
        )
    }

    /// How many cells are blank because nothing is stored for them.
    fn unstored(&self) -> u64 {
        let stored: usize = self.data.iter().map(Vec::len).sum();
        (self.rows as u64 * self.cols as u64).saturating_sub(stored as u64)
    }

    /// Every value in reading order, blanks past the stored ones included.
    fn all(&self) -> impl Iterator<Item = V> + '_ {
        (0..self.rows).flat_map(move |r| (0..self.cols).map(move |c| self.get(r, c)))
    }
}

/// A rectangle of cells on a sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    pub sheet: Option<Rc<str>>,
    pub c1: u32,
    pub r1: u32,
    pub c2: u32,
    pub r2: u32,
}

/// Why a formula is left unevaluated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported(pub String);

/// Where cell values and defined names come from.
pub trait Source {
    /// The value of a cell; `sheet` is `None` for the formula's own sheet.
    fn value(&self, sheet: Option<&str>, col: u32, row: u32) -> Result<V, Unsupported>;
    /// The formula text of a defined name visible from the formula's sheet.
    fn name(&self, name: &str) -> Option<String>;
    /// The last row and column with data on a sheet, to bound whole-column references.
    fn extent(&self, sheet: Option<&str>) -> (u32, u32);
    fn date1904(&self) -> bool;
}

#[derive(Clone, Debug)]
enum Expr {
    Num(f64),
    Text(Rc<str>),
    Bool(bool),
    Err(&'static str),
    Ref(Area),
    Name(String),
    Func(String, Vec<Expr>),
    Unary(char, Box<Expr>),
    Percent(Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    Array(Vec<Vec<Expr>>),
    /// A spilled range, `A1#`, which needs the other cells' spills.
    Spill,
    Missing,
}

fn error_code(text: &str) -> &'static str {
    match text.to_ascii_uppercase().as_str() {
        "#NULL!" => "#NULL!",
        "#DIV/0!" => "#DIV/0!",
        "#VALUE!" => "#VALUE!",
        "#NAME?" => "#NAME?",
        "#NUM!" => "#NUM!",
        "#N/A" => "#N/A",
        "#SPILL!" => "#SPILL!",
        "#CALC!" => "#CALC!",
        "#GETTING_DATA" => "#GETTING_DATA",
        _ => "#REF!",
    }
}

fn area(reference: &str) -> Option<Area> {
    let (sheet, rest) = match reference.rsplit_once('!') {
        Some((sheet, rest)) => {
            let sheet = sheet.trim_matches('\'').replace("''", "'");
            (Some(Rc::from(sheet.as_str())), rest)
        }
        None => (None, reference),
    };
    let range = parse_range(rest)?;
    Some(Area {
        sheet,
        c1: range.c1,
        r1: range.r1,
        c2: range.c2,
        r2: range.r2,
    })
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(Token::Space)) {
            self.at += 1;
        }
    }

    fn next(&mut self) -> Option<Token> {
        self.skip_space();
        let token = self.tokens.get(self.at).cloned();
        self.at += 1;
        token
    }

    fn operator(&mut self) -> Option<String> {
        self.skip_space();
        match self.peek() {
            Some(Token::Operator(op)) => Some(op.clone()),
            _ => None,
        }
    }

    fn expression(&mut self, min: u8) -> Result<Expr, Unsupported> {
        if pdf_host::stack::check().is_err() {
            return Err(Unsupported(
                "a formula nested deeper than the stack holds".into(),
            ));
        }
        let mut left = self.unary()?;
        while let Some(op) = self.operator() {
            let precedence = match op.as_str() {
                "=" | "<>" | "<" | ">" | "<=" | ">=" => 1,
                "&" => 2,
                "+" | "-" => 3,
                "*" | "/" => 4,
                "^" => 5,
                _ => break,
            };
            if precedence < min {
                break;
            }
            self.at += 1;
            self.operand_follows(&op)?;
            let right = self.expression(precedence + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    /// Fails when nothing follows operator `op` before the formula, an argument, or a
    /// parenthesis ends.
    fn operand_follows(&mut self, op: &str) -> Result<(), Unsupported> {
        self.skip_space();
        match self.peek() {
            None | Some(Token::Close | Token::Comma | Token::Semicolon | Token::ArrayClose) => {
                Err(Unsupported(format!("nothing after the operator {op}")))
            }
            _ => Ok(()),
        }
    }

    fn unary(&mut self) -> Result<Expr, Unsupported> {
        if let Some(op) = self.operator()
            && (op == "-" || op == "+")
        {
            self.at += 1;
            self.operand_follows(&op)?;
            let inner = self.unary()?;
            return Ok(Expr::Unary(
                op.chars().next().unwrap_or('+'),
                Box::new(inner),
            ));
        }
        let mut value = self.primary()?;
        while self.operator().as_deref() == Some("%") {
            self.at += 1;
            value = Expr::Percent(Box::new(value));
        }
        Ok(value)
    }

    fn primary(&mut self) -> Result<Expr, Unsupported> {
        let Some(token) = self.next() else {
            return Ok(Expr::Missing);
        };
        Ok(match token {
            Token::Number(text) => Expr::Num(text.parse().unwrap_or(0.0)),
            Token::Text(text) => Expr::Text(Rc::from(text)),
            Token::Bool(value) => Expr::Bool(value),
            Token::Error(text) => Expr::Err(error_code(&text)),
            Token::Reference(text) => {
                if matches!(self.peek(), Some(Token::Operator(op)) if op == "#") {
                    self.at += 1;
                    return Ok(Expr::Spill);
                }
                match area(&text) {
                    Some(area) => Expr::Ref(area),
                    None => Expr::Err("#REF!"),
                }
            }
            Token::Name(name) => Expr::Name(name),
            Token::Open => {
                let inner = self.expression(0)?;
                self.skip_space();
                if !matches!(self.peek(), Some(Token::Close)) {
                    return Err(Unsupported("a parenthesis that is never closed".into()));
                }
                self.at += 1;
                inner
            }
            Token::Function(name) => {
                // The opening parenthesis follows.
                self.next();
                let mut args = Vec::new();
                loop {
                    self.skip_space();
                    match self.peek() {
                        Some(Token::Close) => {
                            self.at += 1;
                            break;
                        }
                        None => {
                            return Err(Unsupported(format!(
                                "{name}( with no closing parenthesis"
                            )));
                        }
                        Some(Token::Comma) => {
                            self.at += 1;
                            args.push(Expr::Missing);
                            continue;
                        }
                        _ => {}
                    }
                    args.push(self.expression(0)?);
                    self.skip_space();
                    match self.peek() {
                        Some(Token::Comma) => {
                            self.at += 1;
                            self.skip_space();
                            if matches!(self.peek(), Some(Token::Close)) {
                                args.push(Expr::Missing);
                            }
                        }
                        Some(Token::Close) => {
                            self.at += 1;
                            break;
                        }
                        _ => return Err(Unsupported("a formula this reader cannot parse".into())),
                    }
                }
                let upper = name.to_ascii_uppercase();
                let upper = upper
                    .trim_start_matches("_XLFN.")
                    .trim_start_matches("_XLWS.")
                    .to_owned();
                Expr::Func(upper, args)
            }
            Token::ArrayOpen => {
                let mut rows = vec![Vec::new()];
                loop {
                    match self.next() {
                        Some(Token::ArrayClose) => break,
                        None => {
                            return Err(Unsupported("an array { with no closing }".into()));
                        }
                        Some(Token::Comma) => {}
                        Some(Token::Semicolon) => rows.push(Vec::new()),
                        Some(_) => {
                            self.at -= 1;
                            let item = self.unary()?;
                            if let Some(row) = rows.last_mut() {
                                row.push(item);
                            }
                        }
                    }
                }
                Expr::Array(rows)
            }
            Token::Operator(op) => {
                return Err(Unsupported(format!(
                    "the operator {op} where a value belongs"
                )));
            }
            _ => Expr::Missing,
        })
    }
}

fn parse(formula: &str) -> Result<Expr, Unsupported> {
    let tokens = tokenize(formula);
    if tokens
        .iter()
        .any(|t| matches!(t, Token::Reference(r) | Token::Name(r) if r.contains('[')))
    {
        return Err(Unsupported(
            "references to other workbooks or tables".into(),
        ));
    }
    parse_tokens(tokens)
}

fn parse_tokens(tokens: Vec<Token>) -> Result<Expr, Unsupported> {
    let mut parser = Parser { tokens, at: 0 };
    let expr = parser.expression(0)?;
    parser.skip_space();
    if parser.at < parser.tokens.len() {
        return Err(Unsupported("a formula this reader cannot parse".into()));
    }
    Ok(expr)
}

/// Why `formula` (without its `=`) is not a formula a spreadsheet takes: unbalanced
/// parentheses or quotes, an operator where a value belongs, or nothing at all.
/// Functions and names this evaluator does not know are fine.
pub fn syntax(formula: &str) -> Result<(), String> {
    let (mut in_text, mut in_sheet, mut brackets) = (false, false, 0usize);
    let mut chars = formula.chars();
    while let Some(ch) = chars.next() {
        // A doubled quote closes and reopens, which leaves the state as it was.
        if in_text {
            in_text = ch != '"';
            continue;
        }
        if in_sheet {
            in_sheet = ch != '\'';
            continue;
        }
        match ch {
            '"' if brackets == 0 => in_text = true,
            '\'' if brackets == 0 => in_sheet = true,
            // Inside a table reference `'` escapes the next character.
            '\'' => {
                chars.next();
            }
            '[' => brackets += 1,
            ']' => brackets = brackets.saturating_sub(1),
            _ => {}
        }
    }
    if in_text {
        return Err("a text value with no closing quote".into());
    }
    if in_sheet {
        return Err("a sheet name with no closing quote".into());
    }
    let tokens = tokenize(formula);
    if tokens.iter().all(|t| *t == Token::Space) {
        return Err("nothing after the =".into());
    }
    parse_tokens(tokens)
        .map(|_| ())
        .map_err(|Unsupported(why)| why)
}

/// What a formula reads.
#[derive(Debug, Default)]
pub struct Reads {
    /// The areas it names, directly or through defined names, sheet-qualified when they
    /// name a sheet.
    pub areas: Vec<Area>,
    /// Whether it also reads cells no area here names: a table, another workbook, a
    /// spilled range, or a reference INDIRECT or OFFSET computes.
    pub unknown: bool,
}

/// The cells `formula` reads; `names` gives the formula text of a defined name.
pub fn references(formula: &str, names: &dyn Fn(&str) -> Option<String>) -> Reads {
    let mut reads = Reads::default();
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![formula.to_owned()];
    while let Some(text) = pending.pop() {
        for token in tokenize(&text) {
            match token {
                Token::Reference(text) | Token::Name(text) if text.contains('[') => {
                    reads.unknown = true;
                }
                Token::Reference(text) => reads.areas.extend(area(&text)),
                Token::Name(name) => {
                    if seen.insert(name.to_ascii_uppercase()) {
                        pending.extend(names(&name));
                    }
                }
                Token::Function(name) => {
                    let upper = name.to_ascii_uppercase();
                    if matches!(upper.trim_start_matches("_XLFN."), "INDIRECT" | "OFFSET") {
                        reads.unknown = true;
                    }
                }
                Token::Operator(op) if op == "#" => reads.unknown = true,
                _ => {}
            }
        }
    }
    reads
}

/// Evaluates `formula` for the cell at `at` (column, row) on the source's current sheet.
pub fn evaluate(formula: &str, source: &dyn Source, at: (u32, u32)) -> Result<V, Unsupported> {
    let value = evaluate_array(formula, source, at)?;
    Ok(match value {
        V::Array(table) => table.get(0, 0),
        other => other,
    })
}

/// Evaluates `formula` as an array formula: ranges and arrays are kept whole.
pub fn evaluate_array(
    formula: &str,
    source: &dyn Source,
    at: (u32, u32),
) -> Result<V, Unsupported> {
    let expr = parse(formula)?;
    let mut context = Context {
        source,
        at,
        depth: 0,
    };
    context.eval(&expr)
}

struct Context<'s> {
    source: &'s dyn Source,
    at: (u32, u32),
    depth: usize,
}

/// A number written as text the way Excel reads one: `1,000`, `$1,000`, `(100)`, `-5`,
/// `25%`, `1E3`. Words such as `inf` are not numbers.
fn parse_number(text: &str) -> Option<f64> {
    let mut t = text.trim();
    let mut negative = false;
    if let Some(inner) = t.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        negative = true;
        t = inner.trim();
    }
    if let Some(rest) = t.strip_prefix('-') {
        negative = !negative;
        t = rest.trim_start();
    } else if let Some(rest) = t.strip_prefix('+') {
        t = rest.trim_start();
    }
    let percent = t.ends_with('%');
    t = t.trim_end_matches('%').trim_end();
    if let Some(rest) = t.strip_prefix('$') {
        t = rest.trim_start();
        if let Some(rest) = t.strip_prefix('-') {
            negative = !negative;
            t = rest;
        }
    }
    if !t.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        || !t
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | 'e' | 'E' | '+' | '-'))
    {
        return None;
    }
    let value: f64 = t.replace(',', "").parse().ok()?;
    let value = if percent { value / 100.0 } else { value };
    value
        .is_finite()
        .then_some(if negative { -value } else { value })
}

/// The number a value stands for in arithmetic.
fn number(value: &V) -> Result<f64, &'static str> {
    match value {
        V::Num(n) => Ok(*n),
        V::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        V::Blank => Ok(0.0),
        V::Text(t) => parse_number(t).ok_or("#VALUE!"),
        V::Err(e) => Err(e),
        V::Array(table) => number(&table.get(0, 0)),
    }
}

fn text_of(value: &V) -> Result<String, &'static str> {
    match value {
        V::Text(t) => Ok(t.to_string()),
        V::Num(n) => Ok(crate::numfmt::text15(*n)),
        V::Bool(b) => Ok(if *b { "TRUE" } else { "FALSE" }.into()),
        V::Blank => Ok(String::new()),
        V::Err(e) => Err(e),
        V::Array(table) => text_of(&table.get(0, 0)),
    }
}

fn truth(value: &V) -> Result<bool, &'static str> {
    match value {
        V::Bool(b) => Ok(*b),
        V::Num(n) => Ok(*n != 0.0),
        V::Blank => Ok(false),
        V::Text(t) => match t.to_ascii_uppercase().as_str() {
            "TRUE" => Ok(true),
            "FALSE" => Ok(false),
            _ => Err("#VALUE!"),
        },
        V::Err(e) => Err(e),
        V::Array(table) => truth(&table.get(0, 0)),
    }
}

/// Excel's ordering across types: numbers < text < booleans; text compares without case,
/// numbers on the 15 digits Excel keeps (`0.1+0.2=0.3`), and an empty cell is 0, empty
/// text, or FALSE beside what it is compared with. Conditional formats compare so too.
pub fn compare(a: &V, b: &V) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let rank = |v: &V| match v {
        V::Num(_) | V::Blank => 0,
        V::Text(_) => 1,
        V::Bool(_) => 2,
        _ => 3,
    };
    match (a, b) {
        (V::Blank, V::Text(t)) => "".cmp(t.to_lowercase().as_str()),
        (V::Text(t), V::Blank) => t.to_lowercase().as_str().cmp(""),
        (V::Blank, V::Bool(y)) => false.cmp(y),
        (V::Bool(x), V::Blank) => x.cmp(&false),
        (V::Text(x), V::Text(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (V::Bool(x), V::Bool(y)) => x.cmp(y),
        _ if rank(a) == 0 && rank(b) == 0 => {
            let x = fifteen(number(a).unwrap_or(0.0));
            let y = fifteen(number(b).unwrap_or(0.0));
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        }
        _ => rank(a).cmp(&rank(b)),
    }
}

/// A criterion as COUNTIF and its kin read one: an operator and an operand, with `*`
/// and `?` wildcards in text.
struct Criterion {
    op: &'static str,
    operand: V,
}

impl Criterion {
    fn parse(value: &V, date1904: bool) -> Criterion {
        let V::Text(text) = value else {
            return Criterion {
                op: "=",
                operand: value.clone(),
            };
        };
        let (op, rest) = ["<=", ">=", "<>", "<", ">", "="]
            .iter()
            .find_map(|op| text.strip_prefix(op).map(|rest| (*op, rest)))
            .unwrap_or(("=", text));
        let operand = if rest.is_empty() {
            V::Blank
        } else if let Some(n) = parse_number(rest).or_else(|| parse_date(rest, date1904)) {
            V::Num(n)
        } else if rest.eq_ignore_ascii_case("TRUE") || rest.eq_ignore_ascii_case("FALSE") {
            V::Bool(rest.eq_ignore_ascii_case("TRUE"))
        } else {
            V::text(rest)
        };
        Criterion { op, operand }
    }

    fn matches(&self, value: &V) -> bool {
        use std::cmp::Ordering::*;
        match (&self.operand, self.op) {
            (V::Blank, "=") => {
                matches!(value, V::Blank) || matches!(value, V::Text(t) if t.is_empty())
            }
            (V::Blank, "<>") => {
                !(matches!(value, V::Blank) || matches!(value, V::Text(t) if t.is_empty()))
            }
            (V::Text(pattern), "=" | "<>") => {
                let hit = match value {
                    V::Text(t) => wildcard(pattern, t),
                    V::Blank => pattern.is_empty(),
                    _ => false,
                };
                (self.op == "=") == hit
            }
            (V::Num(_), "=") => {
                matches!(value, V::Num(_)) && compare(value, &self.operand) == Equal
                    || matches!(value, V::Text(t) if parse_number(t).ok_or("#VALUE!") == number(&self.operand))
            }
            (V::Num(_), "<>") => {
                !(matches!(value, V::Num(_)) && compare(value, &self.operand) == Equal)
            }
            (_, op) => {
                let same_kind = matches!(
                    (value, &self.operand),
                    (V::Num(_), V::Num(_)) | (V::Text(_), V::Text(_)) | (V::Bool(_), V::Bool(_))
                );
                if !same_kind {
                    return op == "<>";
                }
                let order = compare(value, &self.operand);
                match op {
                    "<" => order == Less,
                    "<=" => order != Greater,
                    ">" => order == Greater,
                    ">=" => order != Less,
                    "=" => order == Equal,
                    _ => order != Equal,
                }
            }
        }
    }
}

/// One element of a wildcard pattern.
#[derive(Clone, Copy, PartialEq)]
enum Wild {
    Any,
    One,
    Char(char),
}

/// A pattern with `*`, `?`, and `~` escapes, lowercased.
fn pattern(text: &str) -> Vec<Wild> {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    let mut index = 0;
    while index < chars.len() {
        out.push(match chars[index] {
            '~' if index + 1 < chars.len() => {
                index += 1;
                Wild::Char(chars[index])
            }
            '*' => Wild::Any,
            '?' => Wild::One,
            c => Wild::Char(c),
        });
        index += 1;
    }
    out
}

/// Whether all of `text` matches `pattern`, in time proportional to their lengths'
/// product at worst: each `*` restarts from the last one instead of branching.
fn matches_pattern(pattern: &[Wild], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match pattern.get(p) {
            Some(Wild::Any) => {
                star = Some((p, t));
                p += 1;
            }
            Some(Wild::One) => {
                p += 1;
                t += 1;
            }
            Some(Wild::Char(c)) if *c == text[t] => {
                p += 1;
                t += 1;
            }
            _ => match star {
                Some((sp, st)) => {
                    p = sp + 1;
                    t = st + 1;
                    star = Some((sp, st + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p.min(pattern.len())..]
        .iter()
        .all(|w| *w == Wild::Any)
}

/// Whether `text` matches `pattern` with `*`, `?`, and `~` escapes, ignoring case.
fn wildcard(pattern: &str, text: &str) -> bool {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    matches_pattern(&self::pattern(pattern), &text)
}

/// The last date Excel holds, 9999-12-31.
const LAST_DATE: f64 = 2_958_465.0;

/// The serial number of a date, counted in the workbook's calendar: months past 12 or
/// before 1 roll into other years and days past the month's end into later months, the
/// 1900 calendar holding the 29 February 1900 Excel counts. Infinite for years no
/// calendar here reaches.
pub(crate) fn serial(year: i64, month: i64, day: i64, date1904: bool) -> f64 {
    let total = year
        .saturating_mul(12)
        .saturating_add(month.saturating_sub(1));
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    if !(-1..=10_000).contains(&y) {
        return f64::INFINITY;
    }
    let (y2, m2) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m2 - 3) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    // The month's first day, from 1970-01-01, then in the workbook's calendar.
    let first = era * 146_097 + doe - 719_468 + 25_569;
    let first = if date1904 {
        first - 1462
    } else if first < 61 {
        // Before March 1900 the 1900 calendar is one day behind.
        first - 1
    } else {
        first
    };
    first as f64 + day as f64 - 1.0
}

/// The day of the week of a serial, Sunday 0, as the workbook's calendar counts it.
fn weekday(value: f64, date1904: bool) -> i64 {
    let days = value.floor() as i64;
    if date1904 {
        // 1 January 1904 was a Friday.
        (days + 5).rem_euclid(7)
    } else {
        // Serial 1 is Sunday 1 January 1900 in the 1900 calendar.
        (days - 1).rem_euclid(7)
    }
}

impl Context<'_> {
    fn scalar(&self, value: V) -> V {
        match value {
            V::Array(table) => table.get(0, 0),
            other => other,
        }
    }

    /// The value of `expr`; numbers that are not finite become `#NUM!`, as Excel never
    /// holds one.
    fn eval(&mut self, expr: &Expr) -> Result<V, Unsupported> {
        let value = self.compute(expr)?;
        Ok(match value {
            V::Num(n) if !n.is_finite() => V::Err("#NUM!"),
            V::Array(table)
                if table
                    .stored()
                    .any(|(_, _, v)| matches!(v, V::Num(n) if !n.is_finite())) =>
            {
                let mut table = table.as_ref().clone();
                for row in &mut table.data {
                    for v in row {
                        if matches!(v, V::Num(n) if !n.is_finite()) {
                            *v = V::Err("#NUM!");
                        }
                    }
                }
                V::Array(Rc::new(table))
            }
            other => other,
        })
    }

    fn compute(&mut self, expr: &Expr) -> Result<V, Unsupported> {
        if pdf_host::stack::check().is_err() {
            return Err(Unsupported(
                "a formula nested deeper than the stack holds".into(),
            ));
        }
        Ok(match expr {
            Expr::Num(n) => V::Num(*n),
            Expr::Text(t) => V::Text(Rc::clone(t)),
            Expr::Bool(b) => V::Bool(*b),
            Expr::Err(e) => V::Err(e),
            Expr::Missing => V::Blank,
            Expr::Spill => return Err(Unsupported("a spilled range (#)".into())),
            Expr::Ref(area) => self.range(area)?,
            Expr::Name(name) => {
                let Some(formula) = self.source.name(name) else {
                    return Ok(V::Err("#NAME?"));
                };
                self.depth += 1;
                if self.depth > 64 {
                    return Err(Unsupported("defined names that refer to themselves".into()));
                }
                let inner = parse(&formula)?;
                let value = self.eval(&inner)?;
                self.depth -= 1;
                value
            }
            Expr::Array(rows) => {
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    let mut values = Vec::with_capacity(row.len());
                    for item in row {
                        let v = self.eval(item)?;
                        values.push(self.scalar(v));
                    }
                    out.push(values);
                }
                V::array(out)
            }
            Expr::Unary(op, inner) => {
                let v = self.eval(inner)?;
                self.map1(v, |v| match number(&v) {
                    Ok(n) => V::Num(if *op == '-' { -n } else { n }),
                    Err(e) => V::Err(e),
                })?
            }
            Expr::Percent(inner) => {
                let v = self.eval(inner)?;
                self.map1(v, |v| match number(&v) {
                    Ok(n) => V::Num(n / 100.0),
                    Err(e) => V::Err(e),
                })?
            }
            Expr::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                self.map2(a, b, |a, b| binary(op, &a, &b))?
            }
            Expr::Func(name, args) => self.call(name, args)?,
        })
    }

    /// An array of `rows` by `cols` values from `f`, after checking it fits in memory.
    fn build(rows: usize, cols: usize, f: impl Fn(usize, usize) -> V) -> Result<V, Unsupported> {
        pdf_host::memory::check_items(rows as u64 * cols as u64, 32)
            .map_err(|shortfall| Unsupported(format!("an array whose values {shortfall}")))?;
        Ok(V::array(
            (0..rows)
                .map(|r| (0..cols).map(|c| f(r, c)).collect())
                .collect(),
        ))
    }

    fn map1(&self, value: V, f: impl Fn(V) -> V) -> Result<V, Unsupported> {
        match value {
            V::Array(table) => Self::build(table.rows, table.cols, |r, c| f(table.get(r, c))),
            other => Ok(f(other)),
        }
    }

    fn map2(&self, a: V, b: V, f: impl Fn(V, V) -> V) -> Result<V, Unsupported> {
        // A single row or column stretches across the other operand, as Excel's arrays do.
        let pick = |t: &Table, r: usize, c: usize| {
            let r = if t.rows == 1 { 0 } else { r };
            let c = if t.cols == 1 { 0 } else { c };
            if r < t.rows && c < t.cols {
                t.get(r, c)
            } else {
                V::Err("#N/A")
            }
        };
        match (a, b) {
            (V::Array(x), V::Array(y)) => {
                Self::build(x.rows.max(y.rows), x.cols.max(y.cols), |r, c| {
                    f(pick(&x, r, c), pick(&y, r, c))
                })
            }
            (V::Array(x), b) => Self::build(x.rows, x.cols, |r, c| f(x.get(r, c), b.clone())),
            (a, V::Array(y)) => Self::build(y.rows, y.cols, |r, c| f(a.clone(), y.get(r, c))),
            (a, b) => Ok(f(a, b)),
        }
    }

    /// The values of a range at its declared size; whole rows and columns end at the
    /// sheet's data. Cells past the data are blank without being read or stored.
    fn range(&self, area: &Area) -> Result<V, Unsupported> {
        let sheet = area.sheet.as_deref();
        if area.c1 == area.c2 && area.r1 == area.r2 {
            return self.source.value(sheet, area.c1, area.r1);
        }
        let (max_col, max_row) = self.source.extent(sheet);
        let whole_columns = area.r1 == 0 && area.r2 >= 1_048_575;
        let whole_rows = area.c1 == 0 && area.c2 >= 16_383;
        let r2 = if whole_columns {
            area.r2.min(max_row.max(area.r1))
        } else {
            area.r2
        };
        let c2 = if whole_rows {
            area.c2.min(max_col.max(area.c1))
        } else {
            area.c2
        };
        let rows = (r2 - area.r1 + 1) as usize;
        let cols = (c2 - area.c1 + 1) as usize;
        let mut data = Vec::new();
        if area.r1 <= max_row && area.c1 <= max_col {
            let (last_row, last_col) = (r2.min(max_row), c2.min(max_col));
            let cells = u64::from(last_col - area.c1 + 1) * u64::from(last_row - area.r1 + 1);
            pdf_host::memory::check_items(cells, 32)
                .map_err(|shortfall| Unsupported(format!("a range whose values {shortfall}")))?;
            data.reserve((last_row - area.r1 + 1) as usize);
            for row in area.r1..=last_row {
                let mut values = Vec::with_capacity((last_col - area.c1 + 1) as usize);
                for col in area.c1..=last_col {
                    values.push(self.source.value(sheet, col, row)?);
                }
                data.push(values);
            }
        }
        Ok(V::Array(Rc::new(Table { rows, cols, data })))
    }

    /// Every value of the arguments, ranges flattened, in order, each marked whether it
    /// came from a range. Cells past a range's data are left out unless `blanks`.
    fn flat(&mut self, args: &[Expr], blanks: bool) -> Result<Vec<(V, bool)>, Unsupported> {
        let mut out = Vec::new();
        for arg in args {
            let from_range = matches!(arg, Expr::Ref(_) | Expr::Name(_));
            match self.eval(arg)? {
                V::Array(table) if blanks => out.extend(table.all().map(|v| (v, true))),
                V::Array(table) => {
                    out.extend(table.stored().map(|(_, _, v)| (v.clone(), true)));
                }
                other => out.push((other, from_range)),
            }
        }
        Ok(out)
    }

    /// The numbers of the arguments as SUM reads them: numbers in ranges, and direct
    /// arguments that read as numbers. The first error found is returned instead.
    fn numbers(&mut self, args: &[Expr]) -> Result<Result<Vec<f64>, &'static str>, Unsupported> {
        let mut out = Vec::new();
        for (value, from_range) in self.flat(args, false)? {
            match value {
                V::Num(n) => out.push(n),
                V::Err(e) => return Ok(Err(e)),
                V::Bool(b) if !from_range => out.push(if b { 1.0 } else { 0.0 }),
                V::Text(t) if !from_range => match parse_number(&t) {
                    Some(n) => out.push(n),
                    None => return Ok(Err("#VALUE!")),
                },
                _ => {}
            }
        }
        Ok(Ok(out))
    }

    fn arg(&mut self, args: &[Expr], index: usize) -> Result<V, Unsupported> {
        match args.get(index) {
            Some(expr) => {
                let v = self.eval(expr)?;
                Ok(self.scalar(v))
            }
            None => Ok(V::Blank),
        }
    }

    fn num_arg(
        &mut self,
        args: &[Expr],
        index: usize,
        default: f64,
    ) -> Result<Result<f64, &'static str>, Unsupported> {
        match args.get(index) {
            None | Some(Expr::Missing) => Ok(Ok(default)),
            Some(_) => {
                let v = self.arg(args, index)?;
                Ok(number(&v))
            }
        }
    }

    fn text_arg(
        &mut self,
        args: &[Expr],
        index: usize,
    ) -> Result<Result<String, &'static str>, Unsupported> {
        let v = self.arg(args, index)?;
        Ok(text_of(&v))
    }

    /// The area an argument refers to, for functions that read references.
    fn area_arg(&self, args: &[Expr], index: usize) -> Option<Area> {
        match args.get(index) {
            Some(Expr::Ref(area)) => Some(area.clone()),
            _ => None,
        }
    }

    /// A range argument as a table of values.
    fn grid(&mut self, args: &[Expr], index: usize) -> Result<Rc<Table>, Unsupported> {
        let Some(expr) = args.get(index) else {
            return Ok(Rc::new(Table::full(Vec::new())));
        };
        Ok(match self.eval(expr)? {
            V::Array(table) => table,
            other => Rc::new(Table::full(vec![vec![other]])),
        })
    }

    /// The range argument `index` resized to `rows` by `cols` from its top left cell, as
    /// SUMIF and AVERAGEIF read their sum range; other arguments as they are.
    fn grid_sized(
        &mut self,
        args: &[Expr],
        index: usize,
        rows: usize,
        cols: usize,
    ) -> Result<Rc<Table>, Unsupported> {
        let Some(area) = self.area_arg(args, index) else {
            return self.grid(args, index);
        };
        let resized = Area {
            r2: (u64::from(area.r1) + rows.max(1) as u64 - 1).min(1_048_575) as u32,
            c2: (u64::from(area.c1) + cols.max(1) as u64 - 1).min(16_383) as u32,
            ..area
        };
        Ok(match self.range(&resized)? {
            V::Array(table) => table,
            other => Rc::new(Table::full(vec![vec![other]])),
        })
    }

    fn call(&mut self, name: &str, args: &[Expr]) -> Result<V, Unsupported> {
        macro_rules! num {
            ($i:expr) => {
                match self.num_arg(args, $i, 0.0)? {
                    Ok(n) => n,
                    Err(e) => return Ok(V::Err(e)),
                }
            };
            ($i:expr, $d:expr) => {
                match self.num_arg(args, $i, $d)? {
                    Ok(n) => n,
                    Err(e) => return Ok(V::Err(e)),
                }
            };
        }
        macro_rules! text {
            ($i:expr) => {
                match self.text_arg(args, $i)? {
                    Ok(t) => t,
                    Err(e) => return Ok(V::Err(e)),
                }
            };
        }
        macro_rules! nums {
            () => {
                match self.numbers(args)? {
                    Ok(list) => list,
                    Err(e) => return Ok(V::Err(e)),
                }
            };
        }
        let date1904 = self.source.date1904();
        Ok(match name {
            "SUM" => V::Num(nums!().iter().sum()),
            "SUMSQ" => V::Num(nums!().iter().map(|n| n * n).sum()),
            "PRODUCT" => V::Num(nums!().iter().product()),
            "AVERAGE" => {
                let list = nums!();
                if list.is_empty() {
                    V::Err("#DIV/0!")
                } else {
                    V::Num(list.iter().sum::<f64>() / list.len() as f64)
                }
            }
            "AVERAGEA" | "MAXA" | "MINA" => {
                let mut list = Vec::new();
                for (v, _) in self.flat(args, false)? {
                    match v {
                        V::Num(n) => list.push(n),
                        V::Bool(b) => list.push(if b { 1.0 } else { 0.0 }),
                        V::Text(_) => list.push(0.0),
                        V::Err(e) => return Ok(V::Err(e)),
                        _ => {}
                    }
                }
                match name {
                    "AVERAGEA" if list.is_empty() => V::Err("#DIV/0!"),
                    "AVERAGEA" => V::Num(list.iter().sum::<f64>() / list.len() as f64),
                    _ if list.is_empty() => V::Num(0.0),
                    "MAXA" => V::Num(list.iter().copied().fold(f64::MIN, f64::max)),
                    _ => V::Num(list.iter().copied().fold(f64::MAX, f64::min)),
                }
            }
            "AVEDEV" => {
                let list = nums!();
                if list.is_empty() {
                    V::Err("#NUM!")
                } else {
                    let mean = list.iter().sum::<f64>() / list.len() as f64;
                    V::Num(list.iter().map(|n| (n - mean).abs()).sum::<f64>() / list.len() as f64)
                }
            }
            "GEOMEAN" => {
                let list = nums!();
                if list.is_empty() || list.iter().any(|n| *n <= 0.0) {
                    V::Err("#NUM!")
                } else {
                    V::Num((list.iter().map(|n| n.ln()).sum::<f64>() / list.len() as f64).exp())
                }
            }
            "COUNT" => {
                let count = self
                    .flat(args, false)?
                    .iter()
                    .filter(|(v, from_range)| {
                        matches!(v, V::Num(_))
                            || (!from_range && matches!(v, V::Bool(_)))
                            || (!from_range && matches!(v, V::Text(t) if parse_number(t).is_some()))
                    })
                    .count();
                V::Num(count as f64)
            }
            "COUNTA" => V::Num(
                self.flat(args, false)?
                    .iter()
                    .filter(|(v, _)| !matches!(v, V::Blank))
                    .count() as f64,
            ),
            "COUNTBLANK" => {
                let empty =
                    |v: &V| matches!(v, V::Blank) || matches!(v, V::Text(t) if t.is_empty());
                let mut count = 0u64;
                for index in 0..args.len() {
                    let table = self.grid(args, index)?;
                    count += table.unstored()
                        + table.stored().filter(|(_, _, v)| empty(v)).count() as u64;
                }
                V::Num(count as f64)
            }
            "COUNTUNIQUE" => {
                let mut seen: Vec<V> = Vec::new();
                for (v, _) in self.flat(args, false)? {
                    if !matches!(v, V::Blank) && !seen.iter().any(|s| compare(s, &v).is_eq()) {
                        seen.push(v);
                    }
                }
                V::Num(seen.len() as f64)
            }
            "MAX" | "MIN" => {
                let list = nums!();
                if list.is_empty() {
                    V::Num(0.0)
                } else if name == "MAX" {
                    V::Num(list.iter().copied().fold(f64::MIN, f64::max))
                } else {
                    V::Num(list.iter().copied().fold(f64::MAX, f64::min))
                }
            }
            "MEDIAN" => {
                let mut list = nums!();
                if list.is_empty() {
                    return Ok(V::Err("#NUM!"));
                }
                list.sort_by(f64::total_cmp);
                let mid = list.len() / 2;
                V::Num(if list.len() % 2 == 0 {
                    (list[mid - 1] + list[mid]) / 2.0
                } else {
                    list[mid]
                })
            }
            "MODE" | "MODE.SNGL" => {
                let list = nums!();
                let mut best: Option<(f64, usize)> = None;
                for &n in &list {
                    let count = list.iter().filter(|m| **m == n).count();
                    if count > 1 && best.is_none_or(|(_, c)| count > c) {
                        best = Some((n, count));
                    }
                }
                best.map_or(V::Err("#N/A"), |(n, _)| V::Num(n))
            }
            "STDEV" | "STDEV.S" | "STDEVP" | "STDEV.P" | "VAR" | "VAR.S" | "VARP" | "VAR.P" => {
                let list = nums!();
                let population = name.ends_with('P');
                let n = list.len() as f64;
                if (population && list.is_empty()) || (!population && list.len() < 2) {
                    return Ok(V::Err("#DIV/0!"));
                }
                let mean = list.iter().sum::<f64>() / n;
                let squares = list.iter().map(|x| (x - mean).powi(2)).sum::<f64>();
                let variance = squares / if population { n } else { n - 1.0 };
                V::Num(if name.starts_with("STDEV") {
                    variance.sqrt()
                } else {
                    variance
                })
            }
            "LARGE" | "SMALL" => {
                let mut list = match self.numbers(&args[..1.min(args.len())])? {
                    Ok(list) => list,
                    Err(e) => return Ok(V::Err(e)),
                };
                let k = num!(1) as usize;
                if k == 0 || k > list.len() {
                    return Ok(V::Err("#NUM!"));
                }
                list.sort_by(f64::total_cmp);
                V::Num(if name == "LARGE" {
                    list[list.len() - k]
                } else {
                    list[k - 1]
                })
            }
            "RANK" | "RANK.EQ" => {
                let value = num!(0);
                let list = match self.numbers(&args[1..2.min(args.len())])? {
                    Ok(list) => list,
                    Err(e) => return Ok(V::Err(e)),
                };
                let ascending = num!(2, 0.0) != 0.0;
                if !list.contains(&value) {
                    return Ok(V::Err("#N/A"));
                }
                let better = list
                    .iter()
                    .filter(|n| if ascending { **n < value } else { **n > value })
                    .count();
                V::Num(better as f64 + 1.0)
            }
            "PERCENTILE" | "PERCENTILE.INC" | "QUARTILE" | "QUARTILE.INC" => {
                let mut list = match self.numbers(&args[..1.min(args.len())])? {
                    Ok(list) => list,
                    Err(e) => return Ok(V::Err(e)),
                };
                let mut k = num!(1);
                if name.starts_with("QUARTILE") {
                    k /= 4.0;
                }
                if list.is_empty() || !(0.0..=1.0).contains(&k) {
                    return Ok(V::Err("#NUM!"));
                }
                list.sort_by(f64::total_cmp);
                let position = k * (list.len() - 1) as f64;
                let low = position.floor() as usize;
                let high = position.ceil() as usize;
                V::Num(list[low] + (list[high] - list[low]) * (position - low as f64))
            }
            "SUMIF" | "AVERAGEIF" | "COUNTIF" => {
                let range = self.grid(args, 0)?;
                let criterion = Criterion::parse(&self.arg(args, 1)?, date1904);
                let target = if args.len() > 2 {
                    self.grid_sized(args, 2, range.rows, range.cols)?
                } else {
                    Rc::clone(&range)
                };
                let mut total = 0.0;
                let mut count = 0u64;
                let mut numeric = 0u64;
                let blank_rest = positions(range.rows, range.cols, &[&range, &target], |r, c| {
                    if criterion.matches(&range.get(r, c)) {
                        count += 1;
                        if let V::Num(n) = target.get(r, c) {
                            total += n;
                            numeric += 1;
                        }
                    }
                });
                if criterion.matches(&V::Blank) {
                    count += blank_rest;
                }
                match name {
                    "COUNTIF" => V::Num(count as f64),
                    "SUMIF" => V::Num(total),
                    _ if numeric == 0 => V::Err("#DIV/0!"),
                    _ => V::Num(total / numeric as f64),
                }
            }
            "SUMIFS" | "AVERAGEIFS" | "COUNTIFS" | "MAXIFS" | "MINIFS" => {
                let (target, pairs_from) = if name == "COUNTIFS" {
                    (None, 0)
                } else {
                    (Some(self.grid(args, 0)?), 1)
                };
                let mut conditions = Vec::new();
                let mut index = pairs_from;
                while index + 1 < args.len() {
                    let range = self.grid(args, index)?;
                    let criterion = Criterion::parse(&self.arg(args, index + 1)?, date1904);
                    conditions.push((range, criterion));
                    index += 2;
                }
                let shape = target.as_ref().or(conditions.first().map(|c| &c.0));
                let Some(shape) = shape else {
                    return Ok(V::Err("#VALUE!"));
                };
                let (rows, cols) = (shape.rows, shape.cols);
                if conditions
                    .iter()
                    .any(|(range, _)| (range.rows, range.cols) != (rows, cols))
                {
                    return Ok(V::Err("#VALUE!"));
                }
                let mut tables: Vec<&Table> = conditions.iter().map(|(t, _)| t.as_ref()).collect();
                tables.extend(target.as_deref());
                let mut picked = Vec::new();
                let mut count = 0u64;
                let blank_rest = positions(rows, cols, &tables, |r, c| {
                    let all = conditions
                        .iter()
                        .all(|(range, criterion)| criterion.matches(&range.get(r, c)));
                    if all {
                        count += 1;
                        if let Some(V::Num(n)) = target.as_ref().map(|t| t.get(r, c)) {
                            picked.push(n);
                        }
                    }
                });
                if conditions
                    .iter()
                    .all(|(_, criterion)| criterion.matches(&V::Blank))
                {
                    count += blank_rest;
                }
                match name {
                    "COUNTIFS" => V::Num(count as f64),
                    "SUMIFS" => V::Num(picked.iter().sum()),
                    "MAXIFS" | "MINIFS" if picked.is_empty() => V::Num(0.0),
                    "MAXIFS" => V::Num(picked.iter().copied().fold(f64::MIN, f64::max)),
                    "MINIFS" => V::Num(picked.iter().copied().fold(f64::MAX, f64::min)),
                    _ if picked.is_empty() => V::Err("#DIV/0!"),
                    _ => V::Num(picked.iter().sum::<f64>() / picked.len() as f64),
                }
            }
            "SUMPRODUCT" => {
                let mut grids = Vec::new();
                for index in 0..args.len() {
                    grids.push(self.grid(args, index)?);
                }
                let Some(first) = grids.first() else {
                    return Ok(V::Num(0.0));
                };
                let (rows, cols) = (first.rows, first.cols);
                if grids.iter().any(|g| (g.rows, g.cols) != (rows, cols)) {
                    return Ok(V::Err("#VALUE!"));
                }
                let tables: Vec<&Table> = grids.iter().map(Rc::as_ref).collect();
                let mut total = 0.0;
                let mut error = None;
                // Past every table's data a product has a blank factor: 0.
                positions(rows, cols, &tables, |r, c| {
                    let mut product = 1.0;
                    for grid in &grids {
                        match grid.get(r, c) {
                            V::Num(n) => product *= n,
                            V::Bool(b) => product *= if b { 1.0 } else { 0.0 },
                            V::Err(e) => {
                                error.get_or_insert(e);
                            }
                            _ => product = 0.0,
                        }
                    }
                    total += product;
                });
                match error {
                    Some(e) => V::Err(e),
                    None => V::Num(total),
                }
            }
            "SUBTOTAL" => {
                let function = num!(0) as i64 % 100;
                let rest = &args[1.min(args.len())..];
                let inner = match function {
                    1 => "AVERAGE",
                    2 => "COUNT",
                    3 => "COUNTA",
                    4 => "MAX",
                    5 => "MIN",
                    6 => "PRODUCT",
                    7 => "STDEV",
                    8 => "STDEVP",
                    9 => "SUM",
                    10 => "VAR",
                    11 => "VARP",
                    _ => return Ok(V::Err("#VALUE!")),
                };
                return self.call(inner, rest);
            }
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" | "TRUNC" => {
                let value = num!(0);
                // Excel rounds the decimal it shows, not the binary fraction. Past 400
                // places either way no double changes further.
                let places = num!(1).trunc().clamp(-400.0, 400.0) as i32;
                let mode = match name {
                    "ROUND" => Rounding::HalfAway,
                    "ROUNDUP" => Rounding::Up,
                    _ => Rounding::Down,
                };
                V::Num(crate::numfmt::round(value, places, mode))
            }
            "MROUND" => {
                let (value, multiple) = (num!(0), num!(1));
                if multiple == 0.0 {
                    V::Num(0.0)
                } else if value * multiple < 0.0 {
                    V::Err("#NUM!")
                } else {
                    V::Num(fifteen(
                        crate::numfmt::round(value / multiple, 0, Rounding::HalfAway) * multiple,
                    ))
                }
            }
            "INT" => V::Num(fifteen(num!(0)).floor()),
            "CEILING" | "CEILING.MATH" | "FLOOR" | "FLOOR.MATH" => {
                let value = num!(0);
                let significance = num!(
                    1,
                    if value < 0.0 && name.contains("MATH") {
                        -1.0
                    } else {
                        1.0
                    }
                )
                .abs();
                if significance == 0.0 {
                    return Ok(V::Num(0.0));
                }
                // The quotient and the result on 15 digits: FLOOR(0.7,0.1) is 0.7.
                let q = fifteen(value / significance);
                V::Num(fifteen(
                    if name.starts_with("CEILING") {
                        q.ceil()
                    } else {
                        q.floor()
                    } * significance,
                ))
            }
            "EVEN" | "ODD" => {
                let value = num!(0);
                let up = value.abs().ceil();
                let target = if name == "EVEN" {
                    if up % 2.0 == 0.0 { up } else { up + 1.0 }
                } else if up % 2.0 == 1.0 {
                    up
                } else {
                    up + 1.0
                };
                V::Num(target * if value < 0.0 { -1.0 } else { 1.0 })
            }
            "MOD" => {
                let (a, b) = (num!(0), num!(1));
                if b == 0.0 {
                    V::Err("#DIV/0!")
                } else {
                    V::Num(a - b * (a / b).floor())
                }
            }
            "QUOTIENT" => {
                let (a, b) = (num!(0), num!(1));
                if b == 0.0 {
                    V::Err("#DIV/0!")
                } else {
                    V::Num((a / b).trunc())
                }
            }
            "ABS" => V::Num(num!(0).abs()),
            "SIGN" => {
                let v = num!(0);
                V::Num(if v > 0.0 {
                    1.0
                } else if v < 0.0 {
                    -1.0
                } else {
                    0.0
                })
            }
            "SQRT" => {
                let v = num!(0);
                if v < 0.0 {
                    V::Err("#NUM!")
                } else {
                    V::Num(v.sqrt())
                }
            }
            "POWER" => V::Num(num!(0).powf(num!(1))),
            "EXP" => V::Num(num!(0).exp()),
            "LN" | "LOG10" | "LOG" => {
                let v = num!(0);
                if v <= 0.0 {
                    return Ok(V::Err("#NUM!"));
                }
                V::Num(match name {
                    "LN" => v.ln(),
                    "LOG10" => v.log10(),
                    _ => v.log(num!(1, 10.0)),
                })
            }
            "PI" => V::Num(std::f64::consts::PI),
            "FACT" => {
                let n = num!(0).trunc();
                // 171! is past the largest number a cell holds.
                if !(0.0..=170.0).contains(&n) {
                    V::Err("#NUM!")
                } else {
                    V::Num((1..=n as u64).map(|i| i as f64).product())
                }
            }
            "DEGREES" => V::Num(num!(0).to_degrees()),
            "RADIANS" => V::Num(num!(0).to_radians()),
            "SIN" => V::Num(num!(0).sin()),
            "COS" => V::Num(num!(0).cos()),
            "TAN" => V::Num(num!(0).tan()),
            "ASIN" => V::Num(num!(0).asin()),
            "ACOS" => V::Num(num!(0).acos()),
            "ATAN" => V::Num(num!(0).atan()),
            "ATAN2" => V::Num(num!(1).atan2(num!(0))),
            "TRUE" => V::Bool(true),
            "FALSE" => V::Bool(false),
            "IF" => {
                let condition = self.arg(args, 0)?;
                match truth(&condition) {
                    Ok(true) => {
                        if args.len() > 1 {
                            self.arg(args, 1)?
                        } else {
                            V::Bool(true)
                        }
                    }
                    Ok(false) => {
                        if args.len() > 2 {
                            self.arg(args, 2)?
                        } else {
                            V::Bool(false)
                        }
                    }
                    Err(e) => V::Err(e),
                }
            }
            "IFS" => {
                let mut index = 0;
                while index + 1 < args.len() {
                    match truth(&self.arg(args, index)?) {
                        Ok(true) => return self.arg(args, index + 1),
                        Ok(false) => {}
                        Err(e) => return Ok(V::Err(e)),
                    }
                    index += 2;
                }
                V::Err("#N/A")
            }
            "SWITCH" => {
                let value = self.arg(args, 0)?;
                let mut index = 1;
                while index + 1 < args.len() {
                    if compare(&value, &self.arg(args, index)?).is_eq() {
                        return self.arg(args, index + 1);
                    }
                    index += 2;
                }
                if index < args.len() {
                    self.arg(args, index)?
                } else {
                    V::Err("#N/A")
                }
            }
            "IFERROR" | "IFNA" => {
                let value = self.arg(args, 0)?;
                match value {
                    V::Err(e) if name == "IFERROR" || e == "#N/A" => self.arg(args, 1)?,
                    other => other,
                }
            }
            "AND" | "OR" | "XOR" => {
                let mut values = Vec::new();
                for (v, from_range) in self.flat(args, false)? {
                    match v {
                        V::Err(e) => return Ok(V::Err(e)),
                        V::Text(_) | V::Blank if from_range => {}
                        other => match truth(&other) {
                            Ok(b) => values.push(b),
                            Err(e) => return Ok(V::Err(e)),
                        },
                    }
                }
                if values.is_empty() {
                    return Ok(V::Err("#VALUE!"));
                }
                V::Bool(match name {
                    "AND" => values.iter().all(|b| *b),
                    "OR" => values.iter().any(|b| *b),
                    _ => values.iter().filter(|b| **b).count() % 2 == 1,
                })
            }
            "NOT" => match truth(&self.arg(args, 0)?) {
                Ok(b) => V::Bool(!b),
                Err(e) => V::Err(e),
            },
            "CHOOSE" => {
                let index = num!(0) as usize;
                if index == 0 || index >= args.len() {
                    V::Err("#VALUE!")
                } else {
                    self.arg(args, index)?
                }
            }
            "ISBLANK" => V::Bool(matches!(self.arg(args, 0)?, V::Blank)),
            "ISNUMBER" => V::Bool(matches!(self.arg(args, 0)?, V::Num(_))),
            "ISTEXT" => V::Bool(matches!(self.arg(args, 0)?, V::Text(_))),
            "ISNONTEXT" => V::Bool(!matches!(self.arg(args, 0)?, V::Text(_))),
            "ISLOGICAL" => V::Bool(matches!(self.arg(args, 0)?, V::Bool(_))),
            "ISERROR" => V::Bool(matches!(self.arg(args, 0)?, V::Err(_))),
            "ISERR" => V::Bool(matches!(self.arg(args, 0)?, V::Err(e) if e != "#N/A")),
            "ISNA" => V::Bool(matches!(self.arg(args, 0)?, V::Err("#N/A"))),
            "ISEVEN" => V::Bool(num!(0).trunc().rem_euclid(2.0) == 0.0),
            "ISODD" => V::Bool(num!(0).trunc().rem_euclid(2.0) == 1.0),
            "ISFORMULA" => return Err(Unsupported("ISFORMULA".into())),
            "N" => match self.arg(args, 0)? {
                V::Num(n) => V::Num(n),
                V::Bool(b) => V::Num(if b { 1.0 } else { 0.0 }),
                V::Err(e) => V::Err(e),
                _ => V::Num(0.0),
            },
            "T" => match self.arg(args, 0)? {
                V::Text(t) => V::Text(t),
                V::Err(e) => V::Err(e),
                _ => V::text(""),
            },
            "NA" => V::Err("#N/A"),
            "ROW" | "COLUMN" => match self.area_arg(args, 0) {
                Some(area) => {
                    V::Num(f64::from(if name == "ROW" { area.r1 } else { area.c1 }) + 1.0)
                }
                None if args.is_empty() => {
                    V::Num(f64::from(if name == "ROW" { self.at.1 } else { self.at.0 }) + 1.0)
                }
                None => V::Err("#VALUE!"),
            },
            "ROWS" | "COLUMNS" => {
                if let Some(area) = self.area_arg(args, 0) {
                    V::Num(
                        f64::from(if name == "ROWS" {
                            area.r2 - area.r1
                        } else {
                            area.c2 - area.c1
                        }) + 1.0,
                    )
                } else {
                    let grid = self.grid(args, 0)?;
                    V::Num(if name == "ROWS" { grid.rows } else { grid.cols } as f64)
                }
            }
            "INDEX" => {
                let grid = self.grid(args, 0)?;
                let (row, col) = (num!(1, 0.0).trunc(), num!(2, 0.0).trunc());
                if row < 0.0 || col < 0.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let (row, col) = (row as usize, col as usize);
                let single_row = grid.rows == 1;
                let (r, c) = match (row, col) {
                    (0, 0) => (0, 0),
                    (n, 0) if single_row => (0, n - 1),
                    (n, 0) => (n - 1, 0),
                    (0, m) => (0, m - 1),
                    (n, m) => (n - 1, m - 1),
                };
                if r < grid.rows && c < grid.cols {
                    grid.get(r, c)
                } else {
                    V::Err("#REF!")
                }
            }
            "MATCH" => {
                let value = self.arg(args, 0)?;
                let keys = vector(self.grid(args, 1)?.as_ref());
                let kind = num!(2, 1.0);
                V::Num(match lookup_position(&value, &keys, kind) {
                    Some(index) => index as f64 + 1.0,
                    None => return Ok(V::Err("#N/A")),
                })
            }
            "VLOOKUP" | "HLOOKUP" => {
                let value = self.arg(args, 0)?;
                let grid = self.grid(args, 1)?;
                let index = num!(2).trunc();
                let approximate = match args.get(3) {
                    None | Some(Expr::Missing) => true,
                    Some(_) => truth(&self.arg(args, 3)?).unwrap_or(true),
                };
                if index < 1.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let index = index as usize;
                let (stored_rows, stored_cols) = grid.stored_size();
                let keys: Vec<V> = if name == "VLOOKUP" {
                    (0..stored_rows).map(|r| grid.get(r, 0)).collect()
                } else {
                    (0..stored_cols).map(|c| grid.get(0, c)).collect()
                };
                let Some(position) =
                    lookup_position(&value, &keys, if approximate { 1.0 } else { 0.0 })
                else {
                    return Ok(V::Err("#N/A"));
                };
                if name == "VLOOKUP" && index <= grid.cols {
                    grid.get(position, index - 1)
                } else if name == "HLOOKUP" && index <= grid.rows {
                    grid.get(index - 1, position)
                } else {
                    V::Err("#REF!")
                }
            }
            "XLOOKUP" => {
                let value = self.arg(args, 0)?;
                let lookup = self.grid(args, 1)?;
                let keys = vector(&lookup);
                let results = self.grid(args, 2)?;
                let mode = num!(4, 0.0) as i64;
                let position = match mode {
                    0 => keys.iter().position(|k| match (&value, k) {
                        (V::Text(p), V::Text(t)) => p.to_lowercase() == t.to_lowercase(),
                        _ => compare(&value, k).is_eq() && !matches!(k, V::Blank),
                    }),
                    2 => keys.iter().position(|k| match (&value, k) {
                        (V::Text(p), V::Text(t)) => wildcard(p, t),
                        _ => compare(&value, k).is_eq(),
                    }),
                    -1 | 1 => {
                        let mut best: Option<usize> = None;
                        for (index, key) in keys.iter().enumerate() {
                            let order = compare(key, &value);
                            if order.is_eq() {
                                best = Some(index);
                                break;
                            }
                            let candidate = if mode == -1 {
                                order.is_lt()
                            } else {
                                order.is_gt()
                            };
                            if candidate
                                && best.is_none_or(|b| {
                                    let o = compare(key, &keys[b]);
                                    if mode == -1 { o.is_gt() } else { o.is_lt() }
                                })
                            {
                                best = Some(index);
                            }
                        }
                        best
                    }
                    _ => None,
                };
                // The match's row of a return range beside a column of keys, or its
                // column beside a row of keys.
                let down = lookup.rows > 1 || lookup.cols == 1;
                let length = if down { results.rows } else { results.cols };
                match position.filter(|p| *p < length) {
                    Some(p) if down && results.cols == 1 => results.get(p, 0),
                    Some(p) if !down && results.rows == 1 => results.get(0, p),
                    Some(p) if down => {
                        V::array(vec![(0..results.cols).map(|c| results.get(p, c)).collect()])
                    }
                    Some(p) => {
                        V::array((0..results.rows).map(|r| vec![results.get(r, p)]).collect())
                    }
                    None if position.is_some() => V::Err("#VALUE!"),
                    None if args.len() > 3 && !matches!(args[3], Expr::Missing) => {
                        self.arg(args, 3)?
                    }
                    None => V::Err("#N/A"),
                }
            }
            "LOOKUP" => {
                let value = self.arg(args, 0)?;
                let keys = vector(self.grid(args, 1)?.as_ref());
                let results = if args.len() > 2 {
                    vector(self.grid(args, 2)?.as_ref())
                } else {
                    keys.clone()
                };
                match lookup_position(&value, &keys, 1.0).and_then(|p| results.get(p)) {
                    Some(v) => v.clone(),
                    None => V::Err("#N/A"),
                }
            }
            "CONCATENATE" | "CONCAT" => {
                let mut out = String::new();
                for (v, _) in self.flat(args, false)? {
                    match text_of(&v) {
                        Ok(t) => out.push_str(&t),
                        Err(e) => return Ok(V::Err(e)),
                    }
                }
                V::text(out)
            }
            "TEXTJOIN" => {
                let delimiter = text!(0);
                let skip_empty = truth(&self.arg(args, 1)?).unwrap_or(true);
                let mut parts = Vec::new();
                for (v, _) in self.flat(&args[2.min(args.len())..], !skip_empty)? {
                    match text_of(&v) {
                        Ok(t) if t.is_empty() && skip_empty => {}
                        Ok(t) => parts.push(t),
                        Err(e) => return Ok(V::Err(e)),
                    }
                }
                V::text(parts.join(&delimiter))
            }
            "LEFT" | "RIGHT" => {
                let text = text!(0);
                let count = num!(1, 1.0);
                if count < 0.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let chars: Vec<char> = text.chars().collect();
                // A float cast saturates: a huge count takes the whole text.
                let n = (count as usize).min(chars.len());
                V::text(if name == "LEFT" {
                    chars[..n].iter().collect::<String>()
                } else {
                    chars[chars.len() - n..].iter().collect::<String>()
                })
            }
            "MID" => {
                let text: Vec<char> = text!(0).chars().collect();
                let start = num!(1);
                let count = num!(2);
                if start < 1.0 || count < 0.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let from = (start as usize - 1).min(text.len());
                let to = from.saturating_add(count as usize).min(text.len());
                V::text(text[from..to].iter().collect::<String>())
            }
            "LEN" => V::Num(text!(0).chars().count() as f64),
            "LOWER" => V::text(text!(0).to_lowercase()),
            "UPPER" => V::text(text!(0).to_uppercase()),
            "PROPER" => {
                let mut out = String::new();
                let mut previous_letter = false;
                for ch in text!(0).chars() {
                    if ch.is_alphabetic() {
                        if previous_letter {
                            out.extend(ch.to_lowercase());
                        } else {
                            out.extend(ch.to_uppercase());
                        }
                        previous_letter = true;
                    } else {
                        out.push(ch);
                        previous_letter = false;
                    }
                }
                V::text(out)
            }
            "TRIM" => V::text(
                text!(0)
                    .split(' ')
                    .filter(|w| !w.is_empty())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            "CLEAN" => V::text(
                text!(0)
                    .chars()
                    .filter(|c| (*c as u32) >= 32)
                    .collect::<String>(),
            ),
            "SUBSTITUTE" => {
                let text = text!(0);
                let old = text!(1);
                let new = text!(2);
                if old.is_empty() {
                    return Ok(V::text(text));
                }
                match args.get(3) {
                    Some(_) => {
                        let nth = num!(3) as usize;
                        let mut out = String::new();
                        let mut rest = text.as_str();
                        let mut seen = 0;
                        while let Some(at) = rest.find(&old) {
                            seen += 1;
                            out.push_str(&rest[..at]);
                            out.push_str(if seen == nth { &new } else { &old });
                            rest = &rest[at + old.len()..];
                        }
                        out.push_str(rest);
                        V::text(out)
                    }
                    None => V::text(text.replace(&old, &new)),
                }
            }
            "REPLACE" => {
                let text: Vec<char> = text!(0).chars().collect();
                let (start, count) = (num!(1), num!(2));
                if start < 1.0 || count < 0.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let start = (start as usize - 1).min(text.len());
                let count = (count as usize).min(text.len() - start);
                let new = text!(3);
                let mut out: String = text[..start].iter().collect();
                out.push_str(&new);
                out.extend(&text[start + count..]);
                V::text(out)
            }
            "FIND" | "SEARCH" => {
                let needle = text!(0);
                let haystack = text!(1);
                let start = num!(2, 1.0);
                let chars: Vec<char> = haystack.chars().collect();
                if start < 1.0 || start > chars.len() as f64 + 1.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let start = start as usize;
                let tail: String = chars[start - 1..].iter().collect();
                let found = if name == "FIND" {
                    tail.find(&needle).map(|byte| tail[..byte].chars().count())
                } else {
                    // The first place the pattern matches the start of the rest.
                    let mut wanted = pattern(&needle);
                    wanted.push(Wild::Any);
                    let lower: Vec<char> = tail.to_lowercase().chars().collect();
                    (0..=lower.len()).find(|&i| matches_pattern(&wanted, &lower[i..]))
                };
                match found {
                    Some(offset) => V::Num((start + offset) as f64),
                    None => V::Err("#VALUE!"),
                }
            }
            "REPT" => {
                let count = num!(1);
                if count < 0.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let text = text!(0);
                // A cell holds at most 32,767 characters.
                if text.chars().count() as f64 * count.trunc() > 32_767.0 {
                    return Ok(V::Err("#VALUE!"));
                }
                V::text(text.repeat(count as usize))
            }
            "EXACT" => V::Bool(text!(0) == text!(1)),
            "CHAR" | "UNICHAR" => {
                let code = num!(0) as u32;
                match char::from_u32(code).filter(|_| code > 0) {
                    Some(ch) => V::text(ch.to_string()),
                    None => V::Err("#VALUE!"),
                }
            }
            "CODE" | "UNICODE" => match text!(0).chars().next() {
                Some(ch) => V::Num(f64::from(ch as u32)),
                None => V::Err("#VALUE!"),
            },
            "TEXT" => {
                let value = self.arg(args, 0)?;
                let format = text!(1);
                if let V::Err(e) = value {
                    return Ok(V::Err(e));
                }
                match number(&value) {
                    Ok(n) if !matches!(value, V::Text(_)) || value != V::text("") => {
                        V::text(crate::numfmt::format(n, &format, date1904).text)
                    }
                    _ => V::text(crate::numfmt::format_text(
                        &text_of(&value).unwrap_or_default(),
                        &format,
                    )),
                }
            }
            "VALUE" | "NUMBERVALUE" => {
                let text = text!(0);
                match parse_number(&text)
                    .or_else(|| parse_date(&text, date1904))
                    .or_else(|| parse_time(&text))
                {
                    Some(n) => V::Num(n),
                    None => V::Err("#VALUE!"),
                }
            }
            "DATE" => {
                let (y, m, d) = (num!(0).trunc(), num!(1).trunc(), num!(2).trunc());
                if !(0.0..10_000.0).contains(&y) {
                    return Ok(V::Err("#NUM!"));
                }
                let y = if y < 1900.0 { y + 1900.0 } else { y };
                let value = serial(y as i64, m as i64, d as i64, date1904);
                if !(0.0..=LAST_DATE).contains(&value) {
                    V::Err("#NUM!")
                } else {
                    V::Num(value)
                }
            }
            "TIME" => {
                let seconds = num!(0) * 3600.0 + num!(1) * 60.0 + num!(2);
                V::Num((seconds / 86_400.0).rem_euclid(1.0))
            }
            "DATEVALUE" => {
                let text = text!(0);
                match parse_date(&text, date1904) {
                    Some(v) if (0.0..=LAST_DATE).contains(&v) => V::Num(v),
                    _ => V::Err("#VALUE!"),
                }
            }
            "YEAR" | "MONTH" | "DAY" | "WEEKDAY" => {
                let value = num!(0);
                if !(0.0..LAST_DATE + 1.0).contains(&value) {
                    return Ok(V::Err("#NUM!"));
                }
                let (y, m, d, _) = crate::numfmt::civil(value, date1904);
                V::Num(match name {
                    "YEAR" => y as f64,
                    "MONTH" => f64::from(m),
                    "DAY" => f64::from(d),
                    _ => {
                        let w = weekday(value, date1904);
                        // Each return type counts from a different first day.
                        let day = match num!(1, 1.0).trunc() as i64 {
                            1 | 17 => w + 1,
                            2 | 11 => (w + 6) % 7 + 1,
                            3 => (w + 6) % 7,
                            kind @ 12..=16 => (w - (kind - 10)).rem_euclid(7) + 1,
                            _ => return Ok(V::Err("#NUM!")),
                        };
                        day as f64
                    }
                })
            }
            "HOUR" | "MINUTE" | "SECOND" => {
                let value = num!(0);
                if !(0.0..LAST_DATE + 1.0).contains(&value) {
                    return Ok(V::Err("#NUM!"));
                }
                let seconds = (value.fract() * 86_400.0).round() as i64;
                V::Num(match name {
                    "HOUR" => seconds / 3600,
                    "MINUTE" => seconds % 3600 / 60,
                    _ => seconds % 60,
                } as f64)
            }
            "EDATE" | "EOMONTH" => {
                let start = num!(0);
                if !(0.0..LAST_DATE + 1.0).contains(&start) {
                    return Ok(V::Err("#NUM!"));
                }
                let (y, m, d, _) = crate::numfmt::civil(start, date1904);
                let month = i64::from(m).saturating_add(num!(1).trunc() as i64);
                let value = if name == "EDATE" {
                    let last = days_in_month(y, month);
                    serial(y, month, i64::from(d).min(last), date1904)
                } else {
                    serial(y, month.saturating_add(1), 1, date1904) - 1.0
                };
                if (0.0..=LAST_DATE).contains(&value) {
                    V::Num(value)
                } else {
                    V::Err("#NUM!")
                }
            }
            "DAYS" => V::Num((num!(0).floor() - num!(1).floor()).trunc()),
            "DATEDIF" => {
                let (start, end) = (num!(0).floor(), num!(1).floor());
                if start > end || start < 0.0 || end > LAST_DATE {
                    return Ok(V::Err("#NUM!"));
                }
                let unit = text!(2).to_ascii_uppercase();
                let (y1, m1, d1, _) = crate::numfmt::civil(start, date1904);
                let (y2, m2, d2, _) = crate::numfmt::civil(end, date1904);
                let months = (y2 - y1) * 12 + i64::from(m2) - i64::from(m1) - i64::from(d2 < d1);
                V::Num(match unit.as_str() {
                    "D" => end - start,
                    "M" => months as f64,
                    "Y" => (months / 12) as f64,
                    "YM" => (months % 12) as f64,
                    "MD" => {
                        if d2 >= d1 {
                            f64::from(d2 - d1)
                        } else {
                            (days_in_month(y2, i64::from(m2) - 1) - i64::from(d1) + i64::from(d2))
                                as f64
                        }
                    }
                    "YD" => {
                        let anniversary = serial(y2, i64::from(m1), i64::from(d1), date1904);
                        let anniversary = if anniversary > end {
                            serial(y2 - 1, i64::from(m1), i64::from(d1), date1904)
                        } else {
                            anniversary
                        };
                        end - anniversary
                    }
                    _ => return Ok(V::Err("#NUM!")),
                })
            }
            "NETWORKDAYS" => {
                let (start, end) = (num!(0).floor(), num!(1).floor());
                if !(0.0..=LAST_DATE).contains(&start) || !(0.0..=LAST_DATE).contains(&end) {
                    return Ok(V::Err("#NUM!"));
                }
                let mut holidays: Vec<f64> = match self.numbers(&args[2.min(args.len())..])? {
                    Ok(list) => list.into_iter().map(f64::floor).collect(),
                    Err(e) => return Ok(V::Err(e)),
                };
                let (from, to, sign) = if start <= end {
                    (start, end, 1.0)
                } else {
                    (end, start, -1.0)
                };
                let workday = |day: f64| (1..=5).contains(&weekday(day, date1904));
                // Whole weeks hold five working days each; the days left are counted.
                let days = (to - from) as i64 + 1;
                let mut count = days / 7 * 5;
                let mut day = from + (days / 7 * 7) as f64;
                while day <= to {
                    count += i64::from(workday(day));
                    day += 1.0;
                }
                holidays.sort_by(f64::total_cmp);
                holidays.dedup();
                count -= holidays
                    .iter()
                    .filter(|&&h| (from..=to).contains(&h) && workday(h))
                    .count() as i64;
                V::Num(count as f64 * sign)
            }
            "PMT" | "FV" | "PV" | "NPER" => {
                let rate = num!(0);
                let (a, b) = (num!(1), num!(2));
                let (fv_or_pv, kind) = (num!(3, 0.0), num!(4, 0.0));
                let due = if kind != 0.0 { 1.0 } else { 0.0 };
                V::Num(match name {
                    "PMT" => {
                        let (nper, pv, fv) = (a, b, fv_or_pv);
                        if rate == 0.0 {
                            -(pv + fv) / nper
                        } else {
                            let growth = (1.0 + rate).powf(nper);
                            -(rate * (pv * growth + fv)) / ((1.0 + rate * due) * (growth - 1.0))
                        }
                    }
                    "FV" => {
                        let (nper, pmt, pv) = (a, b, fv_or_pv);
                        if rate == 0.0 {
                            -(pv + pmt * nper)
                        } else {
                            let growth = (1.0 + rate).powf(nper);
                            -(pv * growth + pmt * (1.0 + rate * due) * (growth - 1.0) / rate)
                        }
                    }
                    "PV" => {
                        let (nper, pmt, fv) = (a, b, fv_or_pv);
                        if rate == 0.0 {
                            -(fv + pmt * nper)
                        } else {
                            let growth = (1.0 + rate).powf(nper);
                            -(fv + pmt * (1.0 + rate * due) * (growth - 1.0) / rate) / growth
                        }
                    }
                    _ => {
                        let (pmt, pv, fv) = (a, b, fv_or_pv);
                        if rate == 0.0 {
                            if pmt == 0.0 {
                                return Ok(V::Err("#NUM!"));
                            }
                            -(pv + fv) / pmt
                        } else {
                            let adjusted = pmt * (1.0 + rate * due) / rate;
                            let ratio = (adjusted - fv) / (adjusted + pv);
                            if ratio <= 0.0 {
                                return Ok(V::Err("#NUM!"));
                            }
                            ratio.ln() / (1.0 + rate).ln()
                        }
                    }
                })
            }
            "NPV" => {
                let rate = num!(0);
                let values = match self.numbers(&args[1.min(args.len())..])? {
                    Ok(list) => list,
                    Err(e) => return Ok(V::Err(e)),
                };
                V::Num(
                    values
                        .iter()
                        .enumerate()
                        .map(|(i, v)| v / (1.0 + rate).powi(i as i32 + 1))
                        .sum(),
                )
            }
            other => return Err(Unsupported(format!("the function {other}"))),
        })
    }
}

/// Visits each position of a `rows` by `cols` shape where any of `tables` stores a value,
/// by `visit(row, column)`; returns how many positions it left, where every table is
/// blank.
fn positions(
    rows: usize,
    cols: usize,
    tables: &[&Table],
    mut visit: impl FnMut(usize, usize),
) -> u64 {
    let (stored_rows, stored_cols) = tables.iter().fold((0, 0), |(r, c), t| {
        let (tr, tc) = t.stored_size();
        (r.max(tr), c.max(tc))
    });
    let (stored_rows, stored_cols) = (stored_rows.min(rows), stored_cols.min(cols));
    for r in 0..stored_rows {
        for c in 0..stored_cols {
            visit(r, c);
        }
    }
    (rows as u64 * cols as u64) - (stored_rows as u64 * stored_cols as u64)
}

/// The stored values of a row or column of cells, in order, as lookups search them;
/// cells past them are blank, which no lookup finds.
fn vector(table: &Table) -> Vec<V> {
    let (rows, cols) = table.stored_size();
    if table.rows == 1 {
        (0..cols).map(|c| table.get(0, c)).collect()
    } else {
        (0..rows).map(|r| table.get(r, 0)).collect()
    }
}

/// A time of day written `h:mm`, `h:mm:ss`, or either with AM or PM, as a fraction of
/// a day.
fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim().to_ascii_uppercase();
    let (clock, half) = match text.strip_suffix("AM").or_else(|| text.strip_suffix("PM")) {
        Some(clock) => (clock.trim_end(), Some(text.ends_with("PM"))),
        None => (text.as_str(), None),
    };
    let parts: Vec<f64> = clock
        .split(':')
        .map(|p| p.trim().parse::<f64>().ok().filter(|v| *v >= 0.0))
        .collect::<Option<Vec<_>>>()?;
    let (hours, minutes, seconds) = match parts.as_slice() {
        [h, m] => (*h, *m, 0.0),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    if minutes >= 60.0 || seconds >= 60.0 {
        return None;
    }
    let hours = match half {
        Some(_) if !(1.0..=12.0).contains(&hours) => return None,
        Some(pm) => hours % 12.0 + if pm { 12.0 } else { 0.0 },
        None => hours,
    };
    Some((hours * 3600.0 + minutes * 60.0 + seconds) / 86_400.0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let total = year
        .saturating_mul(12)
        .saturating_add(month.saturating_sub(1));
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// A date written `yyyy-mm-dd` or `m/d/yyyy` (two-digit years 00 to 29 in the 2000s, 30
/// to 99 in the 1900s), when the day is on the calendar.
fn parse_date(text: &str, date1904: bool) -> Option<f64> {
    let text = text.trim();
    let parts: Vec<i64> = text
        .split(['-', '/'])
        .map(|p| p.trim().parse().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.len() != 3 {
        return None;
    }
    let (y, m, d) = if text.contains('-') {
        (parts[0], parts[1], parts[2])
    } else {
        (parts[2], parts[0], parts[1])
    };
    let y = match y {
        0..=29 => y + 2000,
        30..=99 => y + 1900,
        _ => y,
    };
    let leap_1900 = !date1904 && (y, m, d) == (1900, 2, 29);
    if !(1900..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || !(1..=days_in_month(y, m)).contains(&d) && !leap_1900
    {
        return None;
    }
    Some(serial(y, m, d, date1904))
}

/// MATCH's search: exact (0), the largest at most `value` in ascending data (1), or the
/// smallest at least it in descending data (-1).
fn lookup_position(value: &V, list: &[V], kind: f64) -> Option<usize> {
    if kind == 0.0 {
        return list.iter().position(|item| match (value, item) {
            (V::Text(p), V::Text(t)) => wildcard(p, t),
            (V::Blank, _) => false,
            _ => {
                compare(value, item).is_eq()
                    && std::mem::discriminant(value) == std::mem::discriminant(item)
            }
        });
    }
    let mut best = None;
    for (index, item) in list.iter().enumerate() {
        if matches!(item, V::Blank) {
            continue;
        }
        let same_kind = matches!(
            (value, item),
            (V::Num(_), V::Num(_)) | (V::Text(_), V::Text(_)) | (V::Bool(_), V::Bool(_))
        );
        if !same_kind {
            continue;
        }
        let order = compare(item, value);
        if kind > 0.0 {
            if order.is_gt() {
                break;
            }
            best = Some(index);
        } else {
            if order.is_lt() {
                break;
            }
            best = Some(index);
        }
    }
    best
}

fn binary(op: &str, a: &V, b: &V) -> V {
    if let V::Err(e) = a {
        return V::Err(e);
    }
    if let V::Err(e) = b {
        return V::Err(e);
    }
    match op {
        "&" => match (text_of(a), text_of(b)) {
            (Ok(x), Ok(y)) => V::text(x + &y),
            (Err(e), _) | (_, Err(e)) => V::Err(e),
        },
        "=" | "<>" | "<" | ">" | "<=" | ">=" => {
            let order = compare(a, b);
            V::Bool(match op {
                "=" => order.is_eq(),
                "<>" => !order.is_eq(),
                "<" => order.is_lt(),
                ">" => order.is_gt(),
                "<=" => !order.is_gt(),
                _ => !order.is_lt(),
            })
        }
        _ => {
            let (x, y) = match (number(a), number(b)) {
                (Ok(x), Ok(y)) => (x, y),
                (Err(e), _) | (_, Err(e)) => return V::Err(e),
            };
            match op {
                "+" => V::Num(x + y),
                "-" => V::Num(x - y),
                "*" => V::Num(x * y),
                "/" if y == 0.0 => V::Err("#DIV/0!"),
                "/" => V::Num(x / y),
                "^" => {
                    let result = x.powf(y);
                    if result.is_finite() {
                        V::Num(result)
                    } else {
                        V::Err("#NUM!")
                    }
                }
                _ => V::Err("#VALUE!"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct Cells(HashMap<(u32, u32), V>);

    impl Source for Cells {
        fn value(&self, _sheet: Option<&str>, col: u32, row: u32) -> Result<V, Unsupported> {
            Ok(self.0.get(&(col, row)).cloned().unwrap_or(V::Blank))
        }
        fn name(&self, name: &str) -> Option<String> {
            (name == "Rate").then(|| "0.5".to_owned())
        }
        fn extent(&self, _sheet: Option<&str>) -> (u32, u32) {
            (10, 10)
        }
        fn date1904(&self) -> bool {
            false
        }
    }

    fn cells() -> Cells {
        let mut map = HashMap::new();
        for (row, value) in [1.0, 2.0, 3.0, 4.0].iter().enumerate() {
            map.insert((0, row as u32), V::Num(*value));
        }
        map.insert((1, 0), V::text("apple"));
        map.insert((1, 1), V::text("banana"));
        map.insert((1, 2), V::text("apple"));
        Cells(map)
    }

    fn eval(formula: &str) -> V {
        evaluate(formula, &cells(), (5, 5)).expect("evaluates")
    }

    #[test]
    fn arithmetic_follows_excel_precedence() {
        assert_eq!(eval("=1+2*3"), V::Num(7.0));
        assert_eq!(eval("=-2^2"), V::Num(4.0));
        assert_eq!(eval("=2^3^2"), V::Num(64.0));
        assert_eq!(eval("=50%*A2"), V::Num(1.0));
        assert_eq!(eval("=\"a\"&1&TRUE"), V::text("a1TRUE"));
        assert_eq!(eval("=1/0"), V::Err("#DIV/0!"));
        assert_eq!(eval("=Rate*A4"), V::Num(2.0));
    }

    #[test]
    fn aggregates_read_ranges() {
        assert_eq!(eval("=SUM(A1:A4)"), V::Num(10.0));
        assert_eq!(eval("=AVERAGE(A1:A4,10)"), V::Num(4.0));
        assert_eq!(eval("=COUNTIF(B1:B3,\"app*\")"), V::Num(2.0));
        assert_eq!(eval("=SUMIF(B1:B3,\"apple\",A1:A3)"), V::Num(4.0));
        assert_eq!(eval("=SUMPRODUCT(A1:A2,A3:A4)"), V::Num(11.0));
        assert_eq!(eval("=COUNTIFS(A1:A4,\">1\",A1:A4,\"<4\")"), V::Num(2.0));
        assert_eq!(eval("=MEDIAN(A1:A4)"), V::Num(2.5));
    }

    #[test]
    fn lookups_find_their_rows() {
        assert_eq!(eval("=VLOOKUP(3,A1:B4,2,FALSE)"), V::text("apple"));
        assert_eq!(eval("=MATCH(\"banana\",B1:B3,0)"), V::Num(2.0));
        assert_eq!(eval("=INDEX(A1:B4,2,2)"), V::text("banana"));
        assert_eq!(eval("=XLOOKUP(\"banana\",B1:B3,A1:A3)"), V::Num(2.0));
        assert_eq!(eval("=VLOOKUP(2.5,A1:A4,1)"), V::Num(2.0));
    }

    #[test]
    fn text_and_dates_compute() {
        assert_eq!(eval("=LEFT(\"spreadsheet\",6)"), V::text("spread"));
        assert_eq!(eval("=TEXT(0.25,\"0%\")"), V::text("25%"));
        assert_eq!(eval("=DATE(2023,3,15)"), V::Num(45000.0));
        assert_eq!(eval("=YEAR(45000)"), V::Num(2023.0));
        assert_eq!(eval("=EOMONTH(45000,1)"), V::Num(45046.0));
        assert_eq!(eval("=ROUND(2.345,2)"), V::Num(2.35));
        assert_eq!(eval("=IF(A1>0,\"yes\",\"no\")"), V::text("yes"));
    }

    #[test]
    fn unknown_and_volatile_functions_are_unevaluable() {
        assert!(evaluate("=NOW()", &cells(), (0, 0)).is_err());
        assert!(evaluate("=WEBSERVICE(\"x\")", &cells(), (0, 0)).is_err());
        assert!(evaluate("=SUM(1)+RAND()", &cells(), (0, 0)).is_err());
    }
}
