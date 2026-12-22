//! Spreadsheet number formats: sections with conditions and colours, digit placeholders,
//! grouping, scaling, percents, exponents, fractions, dates, times, elapsed time, and
//! the General format.

use pdf_compose::print::Color;

/// A value as its format shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Formatted {
    pub text: String,
    pub color: Option<Color>,
}

/// The format codes of the built-in number format ids.
pub fn builtin(id: u32) -> Option<&'static str> {
    Some(match id {
        0 => "General",
        1 => "0",
        2 => "0.00",
        3 => "#,##0",
        4 => "#,##0.00",
        5 => "\"$\"#,##0_);(\"$\"#,##0)",
        6 => "\"$\"#,##0_);[Red](\"$\"#,##0)",
        7 => "\"$\"#,##0.00_);(\"$\"#,##0.00)",
        8 => "\"$\"#,##0.00_);[Red](\"$\"#,##0.00)",
        9 => "0%",
        10 => "0.00%",
        11 => "0.00E+00",
        12 => "# ?/?",
        13 => "# ??/??",
        14 => "m/d/yyyy",
        15 => "d-mmm-yy",
        16 => "d-mmm",
        17 => "mmm-yy",
        18 => "h:mm AM/PM",
        19 => "h:mm:ss AM/PM",
        20 => "h:mm",
        21 => "h:mm:ss",
        22 => "m/d/yyyy h:mm",
        37 => "#,##0_);(#,##0)",
        38 => "#,##0_);[Red](#,##0)",
        39 => "#,##0.00_);(#,##0.00)",
        40 => "#,##0.00_);[Red](#,##0.00)",
        41 => "_(* #,##0_);_(* \\(#,##0\\);_(* \"-\"_);_(@_)",
        42 => "_(\"$\"* #,##0_);_(\"$\"* \\(#,##0\\);_(\"$\"* \"-\"_);_(@_)",
        43 => "_(* #,##0.00_);_(* \\(#,##0.00\\);_(* \"-\"??_);_(@_)",
        44 => "_(\"$\"* #,##0.00_);_(\"$\"* \\(#,##0.00\\);_(\"$\"* \"-\"??_);_(@_)",
        45 => "mm:ss",
        46 => "[h]:mm:ss",
        47 => "mm:ss.0",
        48 => "##0.0E+0",
        49 => "@",
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Literal(String),
    /// `0`, `#`, or `?`.
    Digit(char),
    Point,
    Comma,
    Percent,
    Exponent(bool),
    Slash,
    Text,
    /// The `General` keyword inside a section.
    General,
    /// A date or time part: `yyyy`, `mm`, `d`, `h`, `ss`, `AM/PM`, `[h]`, `.00`, ...
    Date(String),
}

#[derive(Clone, Debug, Default)]
struct Section {
    tokens: Vec<Token>,
    color: Option<Color>,
    condition: Option<(String, f64)>,
}

fn named_color(name: &str) -> Option<Color> {
    let rgb = |r: u8, g: u8, b: u8| Color {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a: 1.0,
    };
    Some(match name.to_ascii_lowercase().as_str() {
        "black" => rgb(0, 0, 0),
        "white" => rgb(255, 255, 255),
        "red" => rgb(255, 0, 0),
        "green" => rgb(0, 128, 0),
        "blue" => rgb(0, 0, 255),
        "yellow" => rgb(255, 255, 0),
        "magenta" => rgb(255, 0, 255),
        "cyan" => rgb(0, 255, 255),
        _ => return None,
    })
}

fn parse_section(text: &str) -> Section {
    let mut section = Section::default();
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    let mut literal = String::new();
    let flush = |literal: &mut String, tokens: &mut Vec<Token>| {
        if !literal.is_empty() {
            tokens.push(Token::Literal(std::mem::take(literal)));
        }
    };
    let mut tokens = Vec::new();
    while index < chars.len() {
        let ch = chars[index];
        if matches!(ch, 'G' | 'g')
            && chars[index..]
                .iter()
                .take(7)
                .collect::<String>()
                .eq_ignore_ascii_case("general")
        {
            flush(&mut literal, &mut tokens);
            tokens.push(Token::General);
            index += 7;
            continue;
        }
        match ch {
            '"' => {
                index += 1;
                while index < chars.len() && chars[index] != '"' {
                    literal.push(chars[index]);
                    index += 1;
                }
                index += 1;
            }
            '\\' => {
                if let Some(&next) = chars.get(index + 1) {
                    literal.push(next);
                }
                index += 2;
            }
            '_' => {
                // Space as wide as the next character.
                literal.push(' ');
                index += 2;
            }
            '*' => {
                // Repeat to fill the cell: drawn once wide as nothing.
                index += 2;
            }
            '[' => {
                let end = chars[index..]
                    .iter()
                    .position(|&c| c == ']')
                    .map_or(chars.len(), |p| index + p);
                let inner: String = chars[index + 1..end].iter().collect();
                let lower = inner.to_ascii_lowercase();
                if let Some(color) = named_color(&inner) {
                    section.color = Some(color);
                } else if let Some(index) = lower.strip_prefix("color") {
                    section.color = index.parse::<usize>().ok().and_then(indexed_color);
                } else if let Some(rest) = inner.strip_prefix('$') {
                    // A currency or locale: the text before the dash is shown.
                    let symbol = rest.split('-').next().unwrap_or("");
                    literal.push_str(symbol);
                } else if matches!(lower.as_str(), "h" | "hh" | "m" | "mm" | "s" | "ss")
                    || lower.chars().all(|c| matches!(c, 'h' | 'm' | 's'))
                {
                    flush(&mut literal, &mut tokens);
                    tokens.push(Token::Date(format!("[{lower}]")));
                } else if let Some(condition) = parse_condition(&inner) {
                    section.condition = Some(condition);
                }
                index = end + 1;
            }
            '0' | '#' | '?' => {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Digit(ch));
                index += 1;
            }
            '.' => {
                flush(&mut literal, &mut tokens);
                // Fractional seconds after a seconds part.
                let after_seconds = tokens.iter().rev().find_map(|t| match t {
                    Token::Date(part) => Some(part.starts_with('s') || part.starts_with("[s")),
                    Token::Literal(_) => None,
                    _ => Some(false),
                });
                if after_seconds == Some(true) && chars.get(index + 1) == Some(&'0') {
                    let mut part = String::from(".");
                    index += 1;
                    while chars.get(index) == Some(&'0') {
                        part.push('0');
                        index += 1;
                    }
                    tokens.push(Token::Date(part));
                } else {
                    tokens.push(Token::Point);
                    index += 1;
                }
            }
            ',' => {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Comma);
                index += 1;
            }
            '%' => {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Percent);
                index += 1;
            }
            'E' | 'e' if matches!(chars.get(index + 1), Some('+' | '-')) => {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Exponent(chars[index + 1] == '+'));
                index += 2;
            }
            '/' if tokens.iter().any(|t| matches!(t, Token::Digit(_)))
                && !tokens.iter().any(|t| matches!(t, Token::Date(_))) =>
            {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Slash);
                index += 1;
            }
            '@' => {
                flush(&mut literal, &mut tokens);
                tokens.push(Token::Text);
                index += 1;
            }
            'A' | 'a' => {
                let rest: String = chars[index..].iter().take(5).collect();
                if rest.eq_ignore_ascii_case("am/pm") {
                    flush(&mut literal, &mut tokens);
                    tokens.push(Token::Date("am/pm".into()));
                    index += 5;
                } else if chars[index..]
                    .iter()
                    .take(3)
                    .collect::<String>()
                    .eq_ignore_ascii_case("a/p")
                {
                    flush(&mut literal, &mut tokens);
                    tokens.push(Token::Date("a/p".into()));
                    index += 3;
                } else {
                    literal.push(ch);
                    index += 1;
                }
            }
            'y' | 'Y' | 'm' | 'M' | 'd' | 'D' | 'h' | 'H' | 's' | 'S' | 'g' | 'G' | 'b' | 'B' => {
                flush(&mut literal, &mut tokens);
                let lower = ch.to_ascii_lowercase();
                let mut part = String::new();
                while index < chars.len() && chars[index].to_ascii_lowercase() == lower {
                    part.push(lower);
                    index += 1;
                }
                if matches!(lower, 'g' | 'b') {
                    // Era and Buddhist years are shown as the plain year.
                    tokens.push(Token::Date("yyyy".into()));
                } else {
                    tokens.push(Token::Date(part));
                }
            }
            _ => {
                literal.push(ch);
                index += 1;
            }
        }
    }
    flush(&mut literal, &mut tokens);
    section.tokens = tokens;
    section
}

fn parse_condition(text: &str) -> Option<(String, f64)> {
    let operators = ["<=", ">=", "<>", "<", ">", "="];
    let operator = operators.iter().find(|op| text.starts_with(**op))?;
    let value = text[operator.len()..].trim().parse().ok()?;
    Some(((*operator).to_owned(), value))
}

fn indexed_color(index: usize) -> Option<Color> {
    crate::theme::indexed_color(index.checked_sub(1)? + 8)
}

fn split_sections(code: &str) -> Vec<String> {
    let mut sections = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut bracket = false;
    let mut escaped = false;
    for ch in code.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !quoted => {
                escaped = true;
                current.push(ch);
            }
            '"' => {
                quoted = !quoted;
                current.push(ch);
            }
            '[' if !quoted => {
                bracket = true;
                current.push(ch);
            }
            ']' if !quoted => {
                bracket = false;
                current.push(ch);
            }
            ';' if !quoted && !bracket => sections.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    sections.push(current);
    sections
}

fn matches_condition(condition: &(String, f64), value: f64) -> bool {
    let (operator, limit) = condition;
    match operator.as_str() {
        "<" => value < *limit,
        "<=" => value <= *limit,
        ">" => value > *limit,
        ">=" => value >= *limit,
        "=" => value == *limit,
        "<>" => value != *limit,
        _ => false,
    }
}

/// Text shown through a format's text section, when it has one.
pub fn format_text(text: &str, code: &str) -> String {
    let sections = split_sections(code);
    let section = match sections.len() {
        4.. => &sections[3],
        _ if sections.iter().any(|s| s.contains('@')) => sections
            .iter()
            .find(|s| s.contains('@'))
            .map_or("", |s| s.as_str()),
        _ => return text.to_owned(),
    };
    let parsed = parse_section(section);
    let mut out = String::new();
    for token in &parsed.tokens {
        match token {
            Token::Text => out.push_str(text),
            Token::Literal(literal) => out.push_str(literal),
            _ => {}
        }
    }
    out
}

/// `value` shown in `code`.
pub fn format(value: f64, code: &str, date1904: bool) -> Formatted {
    if !value.is_finite() {
        return Formatted {
            text: "#NUM!".into(),
            color: None,
        };
    }
    let code = code.trim();
    if code.is_empty() || code.eq_ignore_ascii_case("general") {
        return Formatted {
            text: general(value),
            color: None,
        };
    }
    let texts = split_sections(code);
    let sections: Vec<Section> = texts.iter().map(|s| parse_section(s)).collect();
    // Pick the section: explicit conditions first, else positive, negative, zero.
    let has_conditions = sections.iter().any(|s| s.condition.is_some());
    let (section, signed) = if has_conditions {
        let found = sections.iter().take(3).position(|s| {
            s.condition
                .as_ref()
                .is_some_and(|c| matches_condition(c, value))
        });
        match found {
            Some(index) => (&sections[index], index == 0 && value < 0.0),
            None => {
                let fallback = sections
                    .iter()
                    .take(3)
                    .position(|s| s.condition.is_none())
                    .unwrap_or(0);
                (&sections[fallback], value < 0.0)
            }
        }
    } else if value < 0.0 && sections.len() >= 2 {
        (&sections[1], false)
    } else if value == 0.0 && sections.len() >= 3 {
        (&sections[2], false)
    } else {
        (&sections[0], value < 0.0)
    };
    let magnitude = if sections.len() >= 2 && !has_conditions || has_conditions && !signed {
        value.abs()
    } else {
        value
    };
    let is_date = section.tokens.iter().any(|t| matches!(t, Token::Date(_)));
    let text = if is_date && !(0.0..2_958_466.0).contains(&magnitude) {
        // Before 1900 (or 1904) or after 9999 a date has no text; Excel fills the cell
        // with #.
        "#".repeat(8)
    } else if is_date {
        date(magnitude, &section.tokens, date1904)
    } else if section.tokens.iter().any(|t| matches!(t, Token::Digit(_))) {
        number(magnitude, &section.tokens)
    } else {
        // Literals only, or General inside a section.
        let mut out = String::new();
        for token in &section.tokens {
            match token {
                Token::Literal(literal) => out.push_str(literal),
                Token::General | Token::Text => out.push_str(&general(magnitude)),
                Token::Percent => out.push('%'),
                _ => {}
            }
        }
        out
    };
    Formatted {
        text,
        color: section.color,
    }
}

/// How a decimal is cut to its places.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rounding {
    /// Half away from zero, as Excel shows numbers and as ROUND rounds.
    HalfAway,
    /// Away from zero when anything is cut, as ROUNDUP.
    Up,
    /// Toward zero, as ROUNDDOWN and TRUNC.
    Down,
}

/// The decimal digits of `value` as Excel holds a number: the double's 15 significant
/// decimal digits, most significant first, and the power of ten of the first one.
fn significant(value: f64) -> (Vec<u8>, i32) {
    let text = format!("{:.14e}", value.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let digits = mantissa
        .bytes()
        .filter(u8::is_ascii_digit)
        .map(|b| b - b'0')
        .collect();
    (digits, exponent.parse().unwrap_or(0))
}

/// Cuts `digits` (the first at power `exponent`) after the first `keep` of them by
/// `mode`, carrying into a new leading digit when rounding up overflows.
fn cut(digits: &mut Vec<u8>, exponent: &mut i32, keep: i64, mode: Rounding) {
    if keep < 0 {
        // Every digit is cut, the first more than one place below the cut.
        let any = digits.iter().any(|&d| d != 0);
        digits.clear();
        if mode == Rounding::Up && any {
            // One unit at the place cut to.
            digits.push(1);
            *exponent += (1 - keep) as i32;
        }
        return;
    }
    let keep = keep as usize;
    if keep >= digits.len() {
        return;
    }
    let up = match mode {
        Rounding::HalfAway => digits[keep] >= 5,
        Rounding::Up => digits[keep..].iter().any(|&d| d != 0),
        Rounding::Down => false,
    };
    digits.truncate(keep);
    if up {
        let mut index = keep;
        loop {
            if index == 0 {
                digits.insert(0, 1);
                *exponent += 1;
                break;
            }
            index -= 1;
            if digits[index] == 9 {
                digits[index] = 0;
            } else {
                digits[index] += 1;
                break;
            }
        }
    }
}

/// `value` cut to `places` decimal places (negative places cut to tens, hundreds, ...):
/// first to the 15 significant digits Excel keeps, then by `mode`. Every number pdf-goat
/// shows or rounds goes through here. Returns whether it is negative (never for zero),
/// its integer digits, and exactly `max(places, 0)` fraction digits.
pub fn decimal(value: f64, places: i32, mode: Rounding) -> (bool, String, String) {
    let fraction_places = places.max(0) as usize;
    if !value.is_finite() || value == 0.0 {
        return (false, "0".into(), "0".repeat(fraction_places));
    }
    let (mut digits, mut exponent) = significant(value);
    let keep = i64::from(exponent) + 1 + i64::from(places);
    cut(&mut digits, &mut exponent, keep, mode);
    let digit = |place: i32| -> char {
        let index = i64::from(exponent) - i64::from(place);
        let d = usize::try_from(index)
            .ok()
            .and_then(|i| digits.get(i))
            .copied()
            .unwrap_or(0);
        char::from(b'0' + d)
    };
    let integer: String = if exponent >= 0 && !digits.is_empty() {
        (0..=exponent).rev().map(digit).collect()
    } else {
        "0".into()
    };
    let fraction: String = (1..=fraction_places as i32).map(|p| digit(-p)).collect();
    let zero = integer.bytes().all(|b| b == b'0') && fraction.bytes().all(|b| b == b'0');
    (value < 0.0 && !zero, integer, fraction)
}

/// `value` rounded to `places` decimal places by `mode`, as ROUND, ROUNDUP, ROUNDDOWN,
/// and TRUNC compute it.
pub fn round(value: f64, places: i32, mode: Rounding) -> f64 {
    let (negative, integer, fraction) = decimal(value, places, mode);
    let text = format!(
        "{}{integer}.{}",
        if negative { "-" } else { "" },
        if fraction.is_empty() { "0" } else { &fraction }
    );
    text.parse().unwrap_or(0.0)
}

/// `value` as its 15 significant decimal digits, as Excel compares and stores numbers.
pub fn fifteen(value: f64) -> f64 {
    if !value.is_finite() || value == 0.0 {
        return value;
    }
    format!("{:.14e}", value).parse().unwrap_or(value)
}

/// `value` in scientific notation with up to `places` mantissa decimals: `1.23457E+11`.
fn scientific(value: f64, places: usize) -> String {
    let (mut digits, mut exponent) = significant(value);
    cut(
        &mut digits,
        &mut exponent,
        places as i64 + 1,
        Rounding::HalfAway,
    );
    digits.resize(places + 1, 0);
    let mut mantissa = char::from(b'0' + digits[0]).to_string();
    let rest: String = digits[1..].iter().map(|d| char::from(b'0' + d)).collect();
    let rest = rest.trim_end_matches('0');
    if !rest.is_empty() {
        mantissa.push('.');
        mantissa.push_str(rest);
    }
    format!(
        "{}{mantissa}E{}{:02}",
        if value < 0.0 { "-" } else { "" },
        if exponent < 0 { '-' } else { '+' },
        exponent.abs()
    )
}

/// `value` with `places` decimals, trailing fraction zeros removed.
pub fn trimmed(value: f64, places: i32) -> String {
    let (negative, integer, fraction) = decimal(value, places, Rounding::HalfAway);
    let fraction = fraction.trim_end_matches('0');
    format!(
        "{}{integer}{}{fraction}",
        if negative { "-" } else { "" },
        if fraction.is_empty() { "" } else { "." }
    )
}

/// The General format: up to eleven characters, switching to scientific notation for
/// very large and very small numbers.
pub fn general(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return "0".into();
    }
    let magnitude = value.abs();
    if !(1e-9..1e11).contains(&magnitude) {
        return scientific(value, 5);
    }
    let integer_digits = if magnitude >= 1.0 {
        magnitude.log10().floor() as i32 + 1
    } else {
        1
    };
    trimmed(value, (10 - integer_digits).max(0))
}

/// `value` written with up to 15 significant digits, the text a formula makes of a
/// number (`=1/3&""` is `0.333333333333333`).
pub fn text15(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return "0".into();
    }
    let (_, exponent) = significant(value);
    if !(-10..15).contains(&exponent) {
        return scientific(value, 14);
    }
    trimmed(value, 14 - exponent)
}

fn number(value: f64, tokens: &[Token]) -> String {
    let point = tokens.iter().position(|t| *t == Token::Point);
    let exponent = tokens.iter().position(|t| matches!(t, Token::Exponent(_)));
    let slash = tokens.iter().position(|t| *t == Token::Slash);
    if let Some(slash) = slash {
        return fraction(value, tokens, slash);
    }
    let percents = tokens.iter().filter(|t| **t == Token::Percent).count();
    let mut value = value * 100f64.powi(percents as i32);
    // Commas right after the last digit placeholder, before any exponent, scale by
    // thousands.
    let integer_end = point.or(exponent).unwrap_or(tokens.len());
    let last_digit = tokens[..integer_end]
        .iter()
        .rposition(|t| matches!(t, Token::Digit(_)));
    let mantissa_end = exponent.unwrap_or(tokens.len());
    let mut scale_commas = 0;
    if let Some(last) = tokens[..mantissa_end]
        .iter()
        .rposition(|t| matches!(t, Token::Digit(_)))
    {
        let mut index = last + 1;
        while index < mantissa_end && tokens[index] == Token::Comma {
            scale_commas += 1;
            index += 1;
        }
    }
    value /= 1000f64.powi(scale_commas);
    let grouping = last_digit.is_some_and(|last| {
        tokens[..last].iter().enumerate().any(|(i, t)| {
            *t == Token::Comma && tokens[..i].iter().any(|t| matches!(t, Token::Digit(_)))
        })
    });
    let fraction_end = exponent.unwrap_or(tokens.len());
    let decimals: Vec<char> = point.map_or_else(Vec::new, |p| {
        tokens[p + 1..fraction_end]
            .iter()
            .filter_map(|t| match t {
                Token::Digit(d) => Some(*d),
                _ => None,
            })
            .collect()
    });
    let integer_places: Vec<char> = tokens[..integer_end]
        .iter()
        .filter_map(|t| match t {
            Token::Digit(d) => Some(*d),
            _ => None,
        })
        .collect();
    let mut exponent_value = 0i32;
    if exponent.is_some() && value != 0.0 {
        // Engineering-style formats group the exponent by the integer places.
        let step = integer_places.len().max(1) as i32;
        let raw = value.abs().log10().floor() as i32;
        exponent_value = if step > 1 {
            raw.div_euclid(step) * step
        } else {
            raw
        };
        value /= 10f64.powi(exponent_value);
    }
    let (negative, int_text, frac_text) = decimal(value, decimals.len() as i32, Rounding::HalfAway);
    let int_digits: Vec<char> = if int_text == "0" {
        Vec::new()
    } else {
        int_text.chars().collect()
    };
    // Fill integer placeholders from the right.
    let mut int_out: Vec<char> = Vec::new();
    let mut digits = int_digits.iter().rev();
    for place in integer_places.iter().rev() {
        match digits.next() {
            Some(d) => int_out.push(*d),
            None => match place {
                '0' => int_out.push('0'),
                '?' => int_out.push(' '),
                _ => {}
            },
        }
    }
    let extra: Vec<char> = digits.copied().collect();
    int_out.extend(extra);
    int_out.reverse();
    let mut integer: String = int_out.into_iter().collect();
    if grouping {
        integer = group(&integer);
    }
    let mut trimmed: Vec<char> = (0..decimals.len())
        .map(|index| frac_text.chars().nth(index).unwrap_or('0'))
        .collect();
    // Trailing optional zeros vanish.
    for (index, place) in decimals.iter().enumerate().rev() {
        if trimmed[index] == '0' && *place != '0' {
            trimmed[index] = if *place == '?' { ' ' } else { '\0' };
        } else {
            break;
        }
    }
    let fraction_out: String = trimmed.into_iter().filter(|c| *c != '\0').collect();
    // Assemble, keeping literals where they stand.
    let mut out = String::new();
    if negative
        && (integer
            .trim()
            .chars()
            .any(|c| c.is_ascii_digit() && c != '0')
            || fraction_out.chars().any(|c| c.is_ascii_digit() && c != '0'))
    {
        out.push('-');
    }
    let mut placed_integer = false;
    let mut placed_fraction = false;
    let mut in_exponent = false;
    let mut exponent_places = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Literal(literal) => out.push_str(literal),
            Token::Percent => out.push('%'),
            Token::Text => {}
            Token::Digit(_) if in_exponent => exponent_places += 1,
            Token::Digit(_) if point.is_none_or(|p| index < p) => {
                if !placed_integer {
                    out.push_str(&integer);
                    placed_integer = true;
                }
            }
            Token::Digit(_) => {
                if !placed_fraction {
                    out.push_str(&fraction_out);
                    placed_fraction = true;
                }
            }
            Token::Point => {
                if !placed_integer {
                    out.push_str(&integer);
                    placed_integer = true;
                }
                out.push('.');
            }
            Token::Comma => {}
            Token::Exponent(plus) => {
                if !placed_integer {
                    out.push_str(&integer);
                    placed_integer = true;
                }
                out.push('E');
                if exponent_value < 0 {
                    out.push('-');
                } else if *plus {
                    out.push('+');
                }
                in_exponent = true;
                out.push('\u{1}');
            }
            Token::Slash | Token::Date(_) | Token::General => {}
        }
    }
    if in_exponent {
        let digits = format!(
            "{:0width$}",
            exponent_value.abs(),
            width = exponent_places.max(1)
        );
        out = out.replacen('\u{1}', &digits, 1);
    }
    out
}

fn group(integer: &str) -> String {
    let digits: Vec<char> = integer.chars().collect();
    let first_digit = digits
        .iter()
        .position(|c| c.is_ascii_digit())
        .unwrap_or(digits.len());
    let (lead, body) = digits.split_at(first_digit);
    let mut out: String = lead.iter().collect();
    for (index, ch) in body.iter().enumerate() {
        if index > 0 && (body.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*ch);
    }
    out
}

fn fraction(value: f64, tokens: &[Token], slash: usize) -> String {
    let negative = value < 0.0;
    let value = value.abs();
    // Digits before the numerator's run are the whole part.
    let numerator_start = tokens[..slash]
        .iter()
        .rposition(|t| !matches!(t, Token::Digit(_)))
        .map_or(0, |p| p + 1);
    let has_whole = tokens[..numerator_start]
        .iter()
        .any(|t| matches!(t, Token::Digit(_)));
    let denominator_tokens: Vec<&Token> = tokens[slash + 1..]
        .iter()
        .take_while(|t| matches!(t, Token::Digit(_) | Token::Literal(_)))
        .collect();
    let fixed: Option<u64> = {
        let text: String = tokens[slash + 1..]
            .iter()
            .map_while(|t| match t {
                Token::Literal(l) if l.chars().all(|c| c.is_ascii_digit()) => Some(l.clone()),
                Token::Digit('0') => Some("0".into()),
                _ => None,
            })
            .collect();
        text.parse().ok().filter(|d| *d > 0)
    };
    let places = denominator_tokens
        .iter()
        .filter(|t| matches!(t, Token::Digit(_)))
        .count()
        .max(1);
    let whole = if has_whole { value.trunc() } else { 0.0 };
    let rest = value - whole;
    let (numerator, denominator) = match fixed {
        Some(denominator) => ((rest * denominator as f64).round() as u64, denominator),
        None => best_fraction(rest, 10u64.pow(places as u32) - 1),
    };
    let (whole, numerator) = if numerator == denominator && denominator > 0 {
        (whole + 1.0, 0)
    } else {
        (whole, numerator)
    };
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if has_whole && (whole > 0.0 || numerator == 0) {
        out.push_str(&format!("{}", whole as u64));
    }
    if numerator > 0 {
        if has_whole && whole > 0.0 {
            out.push(' ');
        }
        out.push_str(&format!("{numerator}/{denominator}"));
    } else if !has_whole {
        out.push('0');
    }
    out
}

/// The closest fraction to `value` (0..1) with a denominator up to `limit`.
fn best_fraction(value: f64, limit: u64) -> (u64, u64) {
    let mut best = (0, 1);
    let mut error = value;
    for denominator in 1..=limit.max(1) {
        let numerator = (value * denominator as f64).round() as u64;
        let candidate = (value - numerator as f64 / denominator as f64).abs();
        if candidate < error - 1e-12 {
            error = candidate;
            best = (numerator, denominator);
        }
    }
    best
}

/// A date serial as (year, month, day, day of week with Sunday 0).
pub fn civil(serial: f64, date1904: bool) -> (i64, u32, u32, u32) {
    // Wide enough that no serial a double holds overflows the arithmetic below.
    let days = i128::from(serial.floor() as i64);
    if !date1904 && days == 60 {
        // The day the 1900 calendar wrongly holds.
        return (1900, 2, 29, 4);
    }
    if !date1904 && days == 0 {
        return (1900, 1, 0, 6);
    }
    // Days from 1970-01-01.
    let unix = if date1904 {
        days - 24107
    } else if days < 60 {
        days - 25568
    } else {
        days - 25569
    };
    let z = unix + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    let weekday = (unix + 4).rem_euclid(7) as u32;
    (year as i64, month, day, weekday)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

fn date(value: f64, tokens: &[Token], date1904: bool) -> String {
    let twelve_hour = tokens
        .iter()
        .any(|t| matches!(t, Token::Date(p) if p == "am/pm" || p == "a/p"));
    // Round to the precision shown: fractional seconds or whole seconds.
    let fraction_places = tokens
        .iter()
        .find_map(|t| match t {
            Token::Date(p) if p.starts_with('.') => Some(p.len() - 1),
            _ => None,
        })
        .unwrap_or(0);
    let unit = 86_400.0 * 10f64.powi(fraction_places as i32);
    let ticks = (value * unit).round();
    let days = (ticks / unit).floor();
    let day_ticks = ticks - days * unit;
    let total_seconds = day_ticks / 10f64.powi(fraction_places as i32);
    let hours = (total_seconds / 3600.0).floor() as i64;
    let minutes = ((total_seconds % 3600.0) / 60.0).floor() as i64;
    let seconds = (total_seconds % 60.0).floor() as i64;
    let sub = day_ticks as i64 % 10i64.pow(fraction_places as u32).max(1);
    let (year, month, day, weekday) = civil(days, date1904);
    let elapsed_seconds = value * 86_400.0;
    let mut out = String::new();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::Literal(literal) => out.push_str(literal),
            Token::Date(part) => {
                // `m` means minutes after an hour or before a second part.
                let minute = part.starts_with('m')
                    && !part.starts_with("[m")
                    && part.len() <= 2
                    && (tokens[..index].iter().rev().find_map(|t| match t {
                        Token::Date(p) => Some(p.starts_with('h') || p.starts_with("[h")),
                        _ => None,
                    }) == Some(true)
                        || tokens[index + 1..].iter().find_map(|t| match t {
                            Token::Date(p) => Some(p.starts_with('s') || p.starts_with("[s")),
                            _ => None,
                        }) == Some(true));
                let text = match part.as_str() {
                    "y" | "yy" => format!("{:02}", year.rem_euclid(100)),
                    p if p.starts_with('y') => format!("{year:04}"),
                    "m" if minute => minutes.to_string(),
                    "mm" if minute => format!("{minutes:02}"),
                    "m" => month.to_string(),
                    "mm" => format!("{month:02}"),
                    "mmm" => MONTHS[(month - 1) as usize][..3].to_owned(),
                    "mmmmm" => MONTHS[(month - 1) as usize][..1].to_owned(),
                    p if p.starts_with('m') => MONTHS[(month - 1) as usize].to_owned(),
                    "d" => day.to_string(),
                    "dd" => format!("{day:02}"),
                    "ddd" => DAYS[weekday as usize][..3].to_owned(),
                    p if p.starts_with('d') => DAYS[weekday as usize].to_owned(),
                    "h" | "hh" => {
                        let shown = if twelve_hour {
                            let h = hours % 12;
                            if h == 0 { 12 } else { h }
                        } else {
                            hours
                        };
                        if part == "hh" {
                            format!("{shown:02}")
                        } else {
                            shown.to_string()
                        }
                    }
                    "s" => seconds.to_string(),
                    "ss" => format!("{seconds:02}"),
                    p if p.starts_with('s') => format!("{seconds:02}"),
                    "am/pm" => if hours < 12 { "AM" } else { "PM" }.to_owned(),
                    "a/p" => if hours < 12 { "A" } else { "P" }.to_owned(),
                    p if p.starts_with("[h") => {
                        let h = (elapsed_seconds / 3600.0).floor() as i64;
                        format!("{h:0width$}", width = p.len() - 2)
                    }
                    p if p.starts_with("[m") => {
                        let m = (elapsed_seconds / 60.0).floor() as i64;
                        format!("{m:0width$}", width = p.len() - 2)
                    }
                    p if p.starts_with("[s") => {
                        let s = elapsed_seconds.floor() as i64;
                        format!("{s:0width$}", width = p.len() - 2)
                    }
                    p if p.starts_with('.') => {
                        format!(".{sub:0width$}", width = fraction_places)
                    }
                    other => other.to_owned(),
                };
                out.push_str(&text);
            }
            Token::Digit(d) => out.push(*d),
            Token::Point => out.push('.'),
            Token::Comma => out.push(','),
            Token::Percent => out.push('%'),
            Token::Slash => out.push('/'),
            Token::Exponent(_) | Token::Text | Token::General => {}
        }
    }
    out
}

/// Whether a format code shows dates or times.
pub fn is_date(code: &str) -> bool {
    split_sections(code).first().is_some_and(|first| {
        parse_section(first)
            .tokens
            .iter()
            .any(|t| matches!(t, Token::Date(_)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(value: f64, code: &str) -> String {
        format(value, code, false).text
    }

    #[test]
    fn numbers_fill_their_placeholders() {
        assert_eq!(show(1234.567, "#,##0.00"), "1,234.57");
        assert_eq!(show(0.5, "0%"), "50%");
        assert_eq!(show(-3.0, "0.0"), "-3.0");
        assert_eq!(show(-3.0, "0.0;(0.0)"), "(3.0)");
        assert_eq!(show(0.0, "0;-0;\"zero\""), "zero");
        assert_eq!(show(1_500_000.0, "#,##0.0,,\"M\""), "1.5M");
        assert_eq!(show(5.0, "000"), "005");
        assert_eq!(show(1.5, "#.##"), "1.5");
        assert_eq!(show(12345.0, "0.00E+00"), "1.23E+04");
        assert_eq!(show(1234.0, "[$€-407] #,##0"), "€ 1,234");
        assert_eq!(show(1234.0, "\"$\"#,##0_);(\"$\"#,##0)"), "$1,234 ");
    }

    #[test]
    fn general_shows_eleven_characters() {
        assert_eq!(general(1.0 / 3.0), "0.333333333");
        assert_eq!(general(123456.0), "123456");
        assert_eq!(general(1.0e12), "1E+12");
        assert_eq!(general(-2.5), "-2.5");
    }

    #[test]
    fn general_inside_sections_is_not_a_date() {
        assert_eq!(show(-2.5, "General;[Red]\\-General"), "-2.5");
        assert_eq!(show(4.0, "General\" units\""), "4 units");
        assert!(!is_date("General"));
        assert!(is_date("yyyy-mm-dd"));
    }

    #[test]
    fn dates_and_times_use_the_1900_calendar() {
        assert_eq!(show(45000.0, "yyyy-mm-dd"), "2023-03-15");
        assert_eq!(show(45000.75, "m/d/yyyy h:mm AM/PM"), "3/15/2023 6:00 PM");
        assert_eq!(show(1.5, "[h]:mm"), "36:00");
        assert_eq!(show(45000.0, "dddd, mmmm d"), "Wednesday, March 15");
        assert_eq!(show(0.5, "h:mm:ss"), "12:00:00");
        assert_eq!(show(60.0, "yyyy-mm-dd"), "1900-02-29");
        assert_eq!(show(61.0, "yyyy-mm-dd"), "1900-03-01");
    }

    #[test]
    fn fractions_pick_the_closest_denominator() {
        assert_eq!(show(1.5, "# ?/?"), "1 1/2");
        assert_eq!(show(0.333, "# ??/??"), "1/3");
        assert_eq!(show(2.25, "# ?/8"), "2 2/8");
    }

    #[test]
    fn conditions_and_colours_choose_sections() {
        let shown = format(150.0, "[Red][>100]0;[Blue]0", false);
        assert_eq!(shown.text, "150");
        assert!(shown.color.is_some());
        assert_eq!(format_text("abc", "0;0;0;\"<\"@\">\""), "<abc>");
    }
}
