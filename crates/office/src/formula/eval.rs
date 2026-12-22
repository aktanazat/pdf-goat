//! Formulas parsed and evaluated: Excel's operators and precedence, references and
//! ranges across sheets, defined names, arrays, and the worksheet functions the
//! evaluator's dispatch names.
//! A formula using anything else, or a volatile function, is reported as unevaluable so
//! the caller can leave its value to the spreadsheet application.

use std::rc::Rc;

use super::{Token, tokenize};
use crate::sheet::cells::parse_range;

/// A value a formula computes.
#[derive(Clone, Debug, PartialEq)]
pub enum V {
    Blank,
    Num(f64),
    Text(Rc<str>),
    Bool(bool),
    Err(&'static str),
    Array(Rc<Vec<Vec<V>>>),
}

impl V {
    fn text(s: impl Into<Rc<str>>) -> V {
        V::Text(s.into())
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
            let right = self.expression(precedence + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Expr, Unsupported> {
        if let Some(op) = self.operator()
            && (op == "-" || op == "+")
        {
            self.at += 1;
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
            Token::Reference(text) => match area(&text) {
                Some(area) => Expr::Ref(area),
                None => Expr::Err("#REF!"),
            },
            Token::Name(name) => Expr::Name(name),
            Token::Open => {
                let inner = self.expression(0)?;
                self.skip_space();
                if matches!(self.peek(), Some(Token::Close)) {
                    self.at += 1;
                }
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
                        None => break,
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
                        Some(Token::ArrayClose) | None => break,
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
        .any(|t| matches!(t, Token::Reference(r) if r.contains('[')))
        || tokens
            .iter()
            .any(|t| matches!(t, Token::Name(n) if n.contains('[')))
    {
        return Err(Unsupported(
            "references to other workbooks or tables".into(),
        ));
    }
    let mut parser = Parser { tokens, at: 0 };
    let expr = parser.expression(0)?;
    parser.skip_space();
    if parser.at < parser.tokens.len() {
        return Err(Unsupported("a formula this reader cannot parse".into()));
    }
    Ok(expr)
}

/// The cell references a formula reads, sheet-qualified when it names a sheet.
pub fn references(formula: &str) -> Vec<Area> {
    tokenize(formula)
        .into_iter()
        .filter_map(|token| match token {
            Token::Reference(text) => area(&text),
            _ => None,
        })
        .collect()
}

/// Evaluates `formula` for the cell at `at` (column, row) on the source's current sheet.
pub fn evaluate(formula: &str, source: &dyn Source, at: (u32, u32)) -> Result<V, Unsupported> {
    let expr = parse(formula)?;
    let mut context = Context {
        source,
        at,
        depth: 0,
    };
    let value = context.eval(&expr)?;
    Ok(context.scalar(value))
}

struct Context<'s> {
    source: &'s dyn Source,
    at: (u32, u32),
    depth: usize,
}

/// The number a value stands for in arithmetic.
fn number(value: &V) -> Result<f64, &'static str> {
    match value {
        V::Num(n) => Ok(*n),
        V::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        V::Blank => Ok(0.0),
        V::Text(t) => {
            let t = t.trim();
            if let Some(p) = t.strip_suffix('%') {
                return p
                    .trim()
                    .parse::<f64>()
                    .map(|v| v / 100.0)
                    .map_err(|_| "#VALUE!");
            }
            t.replace(',', "").parse::<f64>().map_err(|_| "#VALUE!")
        }
        V::Err(e) => Err(e),
        V::Array(rows) => rows.first().and_then(|r| r.first()).map_or(Ok(0.0), number),
    }
}

fn text_of(value: &V) -> Result<String, &'static str> {
    match value {
        V::Text(t) => Ok(t.to_string()),
        V::Num(n) => Ok(crate::numfmt::general(*n)),
        V::Bool(b) => Ok(if *b { "TRUE" } else { "FALSE" }.into()),
        V::Blank => Ok(String::new()),
        V::Err(e) => Err(e),
        V::Array(rows) => rows
            .first()
            .and_then(|r| r.first())
            .map_or(Ok(String::new()), text_of),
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
        V::Array(rows) => rows
            .first()
            .and_then(|r| r.first())
            .map_or(Ok(false), truth),
    }
}

/// Excel's ordering across types: numbers < text < booleans; text compares without case.
fn compare(a: &V, b: &V) -> std::cmp::Ordering {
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
        (V::Text(x), V::Text(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (V::Bool(x), V::Bool(y)) => x.cmp(y),
        _ if rank(a) == 0 && rank(b) == 0 => {
            let x = number(a).unwrap_or(0.0);
            let y = number(b).unwrap_or(0.0);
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
    fn parse(value: &V) -> Criterion {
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
        } else if let Ok(n) = rest.trim().parse::<f64>() {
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
                    || matches!(value, V::Text(t) if t.trim().parse::<f64>().ok() == number(&self.operand).ok())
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

/// Whether `text` matches `pattern` with `*`, `?`, and `~` escapes, ignoring case.
fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('~') if p.len() > 1 => t.first() == Some(&p[1]) && go(&p[2..], &t[1..]),
            Some('*') => (0..=t.len()).any(|skip| go(&p[1..], &t[skip..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// Days since 1899-12-30 for a civil date, as the 1900 calendar counts after February.
pub(crate) fn serial(year: i64, month: i64, day: i64, date1904: bool) -> f64 {
    // Months past 12 or before 1 roll into the next or previous years.
    let total = year * 12 + (month - 1);
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let (y2, m2) = if m <= 2 { (y - 1, m + 12) } else { (y, m) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m2 - 3) + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_from_epoch = era * 146_097 + doe - 719_468 + (day - 1);
    let serial = days_from_epoch + 25_569;
    let serial = if date1904 {
        serial - 1462
    } else if serial < 61 {
        // Before March 1900 the 1900 calendar is one day behind.
        serial - 1
    } else {
        serial
    };
    serial as f64
}

impl Context<'_> {
    fn scalar(&self, value: V) -> V {
        match value {
            V::Array(rows) => {
                // A range in a single cell takes the value in the cell's own row or column.
                rows.first()
                    .and_then(|r| r.first())
                    .cloned()
                    .unwrap_or(V::Blank)
            }
            other => other,
        }
    }

    fn eval(&mut self, expr: &Expr) -> Result<V, Unsupported> {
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
                V::Array(Rc::new(out))
            }
            Expr::Unary(op, inner) => {
                let v = self.eval(inner)?;
                self.map1(v, |v| match number(&v) {
                    Ok(n) => V::Num(if *op == '-' { -n } else { n }),
                    Err(e) => V::Err(e),
                })
            }
            Expr::Percent(inner) => {
                let v = self.eval(inner)?;
                self.map1(v, |v| match number(&v) {
                    Ok(n) => V::Num(n / 100.0),
                    Err(e) => V::Err(e),
                })
            }
            Expr::Binary(op, a, b) => {
                let a = self.eval(a)?;
                let b = self.eval(b)?;
                self.map2(a, b, |a, b| binary(op, &a, &b))
            }
            Expr::Func(name, args) => self.call(name, args)?,
        })
    }

    fn map1(&self, value: V, f: impl Fn(V) -> V) -> V {
        match value {
            V::Array(rows) => V::Array(Rc::new(
                rows.iter()
                    .map(|row| row.iter().cloned().map(&f).collect())
                    .collect(),
            )),
            other => f(other),
        }
    }

    fn map2(&self, a: V, b: V, f: impl Fn(V, V) -> V) -> V {
        match (a, b) {
            (V::Array(x), V::Array(y)) => {
                let rows = x.len().max(y.len());
                let cols = x.iter().chain(y.iter()).map(Vec::len).max().unwrap_or(0);
                let pick = |m: &Vec<Vec<V>>, r: usize, c: usize| {
                    let row = m.get(r).or_else(|| (m.len() == 1).then(|| &m[0]));
                    row.and_then(|row| row.get(c).or_else(|| (row.len() == 1).then(|| &row[0])))
                        .cloned()
                        .unwrap_or(V::Err("#N/A"))
                };
                V::Array(Rc::new(
                    (0..rows)
                        .map(|r| {
                            (0..cols)
                                .map(|c| f(pick(&x, r, c), pick(&y, r, c)))
                                .collect()
                        })
                        .collect(),
                ))
            }
            (V::Array(x), b) => V::Array(Rc::new(
                x.iter()
                    .map(|row| row.iter().map(|v| f(v.clone(), b.clone())).collect())
                    .collect(),
            )),
            (a, V::Array(y)) => V::Array(Rc::new(
                y.iter()
                    .map(|row| row.iter().map(|v| f(a.clone(), v.clone())).collect())
                    .collect(),
            )),
            (a, b) => f(a, b),
        }
    }

    /// The values of a range, bounded to the sheet's data for whole rows and columns.
    fn range(&self, area: &Area) -> Result<V, Unsupported> {
        let sheet = area.sheet.as_deref();
        let (max_col, max_row) = self.source.extent(sheet);
        let c2 = area.c2.min(max_col.max(area.c1));
        let r2 = area.r2.min(max_row.max(area.r1));
        if area.c1 == area.c2 && area.r1 == area.r2 {
            return self.source.value(sheet, area.c1, area.r1);
        }
        let cells = u64::from(c2 - area.c1 + 1) * u64::from(r2 - area.r1 + 1);
        pdf_host::memory::check_items(cells, 32)
            .map_err(|shortfall| Unsupported(format!("a range whose values {shortfall}")))?;
        let mut rows = Vec::with_capacity((r2 - area.r1 + 1) as usize);
        for row in area.r1..=r2 {
            let mut values = Vec::with_capacity((c2 - area.c1 + 1) as usize);
            for col in area.c1..=c2 {
                values.push(self.source.value(sheet, col, row)?);
            }
            rows.push(values);
        }
        Ok(V::Array(Rc::new(rows)))
    }

    /// Every value of the arguments, ranges flattened, in order.
    fn flat(&mut self, args: &[Expr]) -> Result<Vec<(V, bool)>, Unsupported> {
        let mut out = Vec::new();
        for arg in args {
            let from_range = matches!(arg, Expr::Ref(_) | Expr::Name(_));
            match self.eval(arg)? {
                V::Array(rows) => {
                    for row in rows.iter() {
                        for v in row {
                            out.push((v.clone(), true));
                        }
                    }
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
        for (value, from_range) in self.flat(args)? {
            match value {
                V::Num(n) => out.push(n),
                V::Err(e) => return Ok(Err(e)),
                V::Bool(b) if !from_range => out.push(if b { 1.0 } else { 0.0 }),
                V::Text(t) if !from_range => match t.trim().parse::<f64>() {
                    Ok(n) => out.push(n),
                    Err(_) => return Ok(Err("#VALUE!")),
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

    /// A range argument as rows of values.
    fn grid(&mut self, args: &[Expr], index: usize) -> Result<Vec<Vec<V>>, Unsupported> {
        let Some(expr) = args.get(index) else {
            return Ok(Vec::new());
        };
        Ok(match self.eval(expr)? {
            V::Array(rows) => rows.as_ref().clone(),
            other => vec![vec![other]],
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
                for (v, _) in self.flat(args)? {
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
                    .flat(args)?
                    .iter()
                    .filter(|(v, from_range)| {
                        matches!(v, V::Num(_))
                            || (!from_range && matches!(v, V::Bool(_)))
                            || (!from_range
                                && matches!(v, V::Text(t) if t.trim().parse::<f64>().is_ok()))
                    })
                    .count();
                V::Num(count as f64)
            }
            "COUNTA" => V::Num(
                self.flat(args)?
                    .iter()
                    .filter(|(v, _)| !matches!(v, V::Blank))
                    .count() as f64,
            ),
            "COUNTBLANK" => V::Num(
                self.flat(args)?
                    .iter()
                    .filter(|(v, _)| {
                        matches!(v, V::Blank) || matches!(v, V::Text(t) if t.is_empty())
                    })
                    .count() as f64,
            ),
            "COUNTUNIQUE" => {
                let mut seen: Vec<V> = Vec::new();
                for (v, _) in self.flat(args)? {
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
                let criterion = Criterion::parse(&self.arg(args, 1)?);
                let target = if args.len() > 2 {
                    self.grid(args, 2)?
                } else {
                    range.clone()
                };
                let mut total = 0.0;
                let mut count = 0usize;
                for (r, row) in range.iter().enumerate() {
                    for (c, v) in row.iter().enumerate() {
                        if criterion.matches(v) {
                            count += 1;
                            if let Some(V::Num(n)) = target.get(r).and_then(|row| row.get(c)) {
                                total += n;
                            }
                        }
                    }
                }
                match name {
                    "COUNTIF" => V::Num(count as f64),
                    "SUMIF" => V::Num(total),
                    _ if count == 0 => V::Err("#DIV/0!"),
                    _ => {
                        let numeric = range
                            .iter()
                            .enumerate()
                            .flat_map(|(r, row)| {
                                row.iter().enumerate().map(move |(c, v)| (r, c, v))
                            })
                            .filter(|(r, c, v)| {
                                criterion.matches(v)
                                    && matches!(
                                        target.get(*r).and_then(|row| row.get(*c)),
                                        Some(V::Num(_))
                                    )
                            })
                            .count();
                        if numeric == 0 {
                            V::Err("#DIV/0!")
                        } else {
                            V::Num(total / numeric as f64)
                        }
                    }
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
                    let criterion = Criterion::parse(&self.arg(args, index + 1)?);
                    conditions.push((range, criterion));
                    index += 2;
                }
                let shape = target.as_ref().or(conditions.first().map(|c| &c.0));
                let Some(shape) = shape else {
                    return Ok(V::Err("#VALUE!"));
                };
                let mut picked = Vec::new();
                let mut count = 0usize;
                for (r, row) in shape.iter().enumerate() {
                    for c in 0..row.len() {
                        let all = conditions.iter().all(|(range, criterion)| {
                            range
                                .get(r)
                                .and_then(|row| row.get(c))
                                .is_some_and(|v| criterion.matches(v))
                        });
                        if all {
                            count += 1;
                            if let Some(V::Num(n)) = target
                                .as_ref()
                                .and_then(|t| t.get(r))
                                .and_then(|row| row.get(c))
                            {
                                picked.push(*n);
                            }
                        }
                    }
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
                let (rows, cols) = (first.len(), first.first().map_or(0, Vec::len));
                if grids
                    .iter()
                    .any(|g| g.len() != rows || g.first().map_or(0, Vec::len) != cols)
                {
                    return Ok(V::Err("#VALUE!"));
                }
                let mut total = 0.0;
                for r in 0..rows {
                    for c in 0..cols {
                        let mut product = 1.0;
                        for grid in &grids {
                            match &grid[r][c] {
                                V::Num(n) => product *= n,
                                V::Bool(b) => product *= if *b { 1.0 } else { 0.0 },
                                V::Err(e) => return Ok(V::Err(e)),
                                _ => product = 0.0,
                            }
                        }
                        total += product;
                    }
                }
                V::Num(total)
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
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" => {
                let value = num!(0);
                let digits = num!(1).trunc() as i32;
                let factor = 10f64.powi(digits);
                let scaled = value * factor;
                // Excel rounds the decimal it shows, not the binary fraction.
                let scaled = (scaled * 1e9).round() / 1e9;
                let rounded = match name {
                    "ROUND" => scaled.abs().round() * scaled.signum(),
                    "ROUNDUP" => scaled.abs().ceil() * scaled.signum(),
                    _ => scaled.abs().floor() * scaled.signum(),
                };
                V::Num(rounded / factor)
            }
            "MROUND" => {
                let (value, multiple) = (num!(0), num!(1));
                if multiple == 0.0 {
                    V::Num(0.0)
                } else if value * multiple < 0.0 {
                    V::Err("#NUM!")
                } else {
                    V::Num((value / multiple).round() * multiple)
                }
            }
            "INT" => V::Num(num!(0).floor()),
            "TRUNC" => {
                let factor = 10f64.powi(num!(1).trunc() as i32);
                V::Num((num!(0) * factor).trunc() / factor)
            }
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
                let q = value / significance;
                V::Num(
                    if name.starts_with("CEILING") {
                        q.ceil()
                    } else {
                        q.floor()
                    } * significance,
                )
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
                if n < 0.0 {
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
                for (v, from_range) in self.flat(args)? {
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
            "ISEVEN" => V::Bool((num!(0).trunc() as i64) % 2 == 0),
            "ISODD" => V::Bool((num!(0).trunc() as i64) % 2 != 0),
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
                    V::Num(if name == "ROWS" {
                        grid.len()
                    } else {
                        grid.first().map_or(0, Vec::len)
                    } as f64)
                }
            }
            "INDEX" => {
                let grid = self.grid(args, 0)?;
                let row = num!(1, 0.0) as usize;
                let col = num!(2, 0.0) as usize;
                let single_row = grid.len() == 1;
                let (r, c) = match (row, col) {
                    (0, 0) => (0, 0),
                    (n, 0) if single_row => (0, n - 1),
                    (n, 0) => (n - 1, 0),
                    (0, m) => (0, m - 1),
                    (n, m) => (n - 1, m - 1),
                };
                grid.get(r)
                    .and_then(|row| row.get(c))
                    .cloned()
                    .unwrap_or(V::Err("#REF!"))
            }
            "MATCH" => {
                let value = self.arg(args, 0)?;
                let list: Vec<V> = self.grid(args, 1)?.into_iter().flatten().collect();
                let kind = num!(2, 1.0);
                V::Num(match lookup_position(&value, &list, kind) {
                    Some(index) => index as f64 + 1.0,
                    None => return Ok(V::Err("#N/A")),
                })
            }
            "VLOOKUP" | "HLOOKUP" => {
                let value = self.arg(args, 0)?;
                let grid = self.grid(args, 1)?;
                let index = num!(2) as usize;
                let approximate = match args.get(3) {
                    None | Some(Expr::Missing) => true,
                    Some(_) => truth(&self.arg(args, 3)?).unwrap_or(true),
                };
                let keys: Vec<V> = if name == "VLOOKUP" {
                    grid.iter()
                        .map(|row| row.first().cloned().unwrap_or(V::Blank))
                        .collect()
                } else {
                    grid.first().cloned().unwrap_or_default()
                };
                let Some(position) =
                    lookup_position(&value, &keys, if approximate { 1.0 } else { 0.0 })
                else {
                    return Ok(V::Err("#N/A"));
                };
                if index == 0 {
                    return Ok(V::Err("#VALUE!"));
                }
                let found = if name == "VLOOKUP" {
                    grid.get(position).and_then(|row| row.get(index - 1))
                } else {
                    grid.get(index - 1).and_then(|row| row.get(position))
                };
                found.cloned().unwrap_or(V::Err("#REF!"))
            }
            "XLOOKUP" => {
                let value = self.arg(args, 0)?;
                let keys: Vec<V> = self.grid(args, 1)?.into_iter().flatten().collect();
                let results: Vec<V> = self.grid(args, 2)?.into_iter().flatten().collect();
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
                match position.and_then(|p| results.get(p)) {
                    Some(found) => found.clone(),
                    None if args.len() > 3 && !matches!(args[3], Expr::Missing) => {
                        self.arg(args, 3)?
                    }
                    None => V::Err("#N/A"),
                }
            }
            "LOOKUP" => {
                let value = self.arg(args, 0)?;
                let keys: Vec<V> = self.grid(args, 1)?.into_iter().flatten().collect();
                let results: Vec<V> = if args.len() > 2 {
                    self.grid(args, 2)?.into_iter().flatten().collect()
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
                for (v, _) in self.flat(args)? {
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
                for (v, _) in self.flat(&args[2.min(args.len())..])? {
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
                let to = (from + count as usize).min(text.len());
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
                let start = (num!(1) as usize).saturating_sub(1).min(text.len());
                let count = (num!(2) as usize).min(text.len() - start);
                let new = text!(3);
                let mut out: String = text[..start].iter().collect();
                out.push_str(&new);
                out.extend(&text[start + count..]);
                V::text(out)
            }
            "FIND" | "SEARCH" => {
                let needle = text!(0);
                let haystack = text!(1);
                let start = num!(2, 1.0) as usize;
                let chars: Vec<char> = haystack.chars().collect();
                if start == 0 || start > chars.len() + 1 {
                    return Ok(V::Err("#VALUE!"));
                }
                let tail: String = chars[start - 1..].iter().collect();
                let found = if name == "FIND" {
                    tail.find(&needle).map(|byte| tail[..byte].chars().count())
                } else {
                    let tail_chars: Vec<char> = tail.chars().collect();
                    (0..=tail_chars.len()).find(|&i| {
                        (i..=tail_chars.len()).any(|j| {
                            wildcard(&needle, &tail_chars[i..j].iter().collect::<String>())
                        })
                    })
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
                let total = text.len() as u64 * count as u64;
                if total > 32_767 {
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
                match number(&V::text(text.trim())) {
                    Ok(n) => V::Num(n),
                    Err(e) => V::Err(e),
                }
            }
            "DATE" => {
                let (y, m, d) = (
                    num!(0).trunc() as i64,
                    num!(1).trunc() as i64,
                    num!(2).trunc() as i64,
                );
                let y = if (0..1900).contains(&y) { y + 1900 } else { y };
                let value = serial(y, m, d, date1904);
                if value < 0.0 {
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
                    Some(v) => V::Num(v),
                    None => V::Err("#VALUE!"),
                }
            }
            "YEAR" | "MONTH" | "DAY" | "WEEKDAY" => {
                let value = num!(0);
                if value < 0.0 {
                    return Ok(V::Err("#NUM!"));
                }
                let (y, m, d, weekday) = crate::numfmt::civil(value, date1904);
                V::Num(match name {
                    "YEAR" => y as f64,
                    "MONTH" => f64::from(m),
                    "DAY" => f64::from(d),
                    _ => {
                        let kind = num!(1, 1.0) as i64;
                        let w = i64::from(weekday);
                        match kind {
                            2 => ((w + 6) % 7 + 1) as f64,
                            3 => ((w + 6) % 7) as f64,
                            _ => (w + 1) as f64,
                        }
                    }
                })
            }
            "HOUR" | "MINUTE" | "SECOND" => {
                let seconds = (num!(0).fract() * 86_400.0).round() as i64;
                V::Num(match name {
                    "HOUR" => seconds / 3600,
                    "MINUTE" => seconds % 3600 / 60,
                    _ => seconds % 60,
                } as f64)
            }
            "EDATE" | "EOMONTH" => {
                let (y, m, d, _) = crate::numfmt::civil(num!(0), date1904);
                let months = num!(1).trunc() as i64;
                if name == "EDATE" {
                    let last = days_in_month(y, i64::from(m) + months);
                    V::Num(serial(
                        y,
                        i64::from(m) + months,
                        i64::from(d).min(last),
                        date1904,
                    ))
                } else {
                    V::Num(serial(y, i64::from(m) + months + 1, 1, date1904) - 1.0)
                }
            }
            "DAYS" => V::Num((num!(0).floor() - num!(1).floor()).trunc()),
            "DATEDIF" => {
                let (start, end) = (num!(0).floor(), num!(1).floor());
                if start > end {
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
                let holidays: Vec<f64> = match self.numbers(&args[2.min(args.len())..])? {
                    Ok(list) => list.into_iter().map(f64::floor).collect(),
                    Err(e) => return Ok(V::Err(e)),
                };
                let (from, to, sign) = if start <= end {
                    (start, end, 1.0)
                } else {
                    (end, start, -1.0)
                };
                let mut count = 0.0;
                let mut day = from;
                while day <= to {
                    let (_, _, _, weekday) = crate::numfmt::civil(day, date1904);
                    if (1..=5).contains(&weekday) && !holidays.contains(&day) {
                        count += 1.0;
                    }
                    day += 1.0;
                }
                V::Num(count * sign)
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

fn days_in_month(year: i64, month: i64) -> i64 {
    let total = year * 12 + (month - 1);
    let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// A date written `yyyy-mm-dd` or `m/d/yyyy`.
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
