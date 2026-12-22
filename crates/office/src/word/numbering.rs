//! `numbering.xml`: list definitions, their instances and overrides, and the counters that
//! number paragraphs as the document is read.

use std::collections::HashMap;

use crate::theme::Theme;
use crate::xml::{NodeId, Ns, Xml};

use super::props::{ParaProps, RunProps, number};

#[derive(Clone, Debug)]
pub struct Level {
    pub start: i64,
    pub format: String,
    pub text: String,
    pub justify: String,
    /// What follows the number: `tab`, `space`, or `nothing`.
    pub suffix: String,
    /// The level whose numbering restarts this one, from 1; 0 never.
    pub restart: Option<usize>,
    pub legal: bool,
    pub para: ParaProps,
    pub run: RunProps,
}

impl Default for Level {
    fn default() -> Self {
        Self {
            start: 1,
            format: "decimal".into(),
            text: String::new(),
            justify: "left".into(),
            suffix: "tab".into(),
            restart: None,
            legal: false,
            para: ParaProps::default(),
            run: RunProps::default(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Abstract {
    levels: Vec<Level>,
    /// A numbering style this definition takes its levels from.
    style_link: Option<String>,
}

#[derive(Clone, Debug)]
struct Instance {
    abstract_id: String,
    overrides: HashMap<usize, (Option<i64>, Option<Level>)>,
}

/// The lists of a document and their running counters.
#[derive(Default)]
pub struct Numbering {
    abstracts: HashMap<String, Abstract>,
    instances: HashMap<String, Instance>,
    /// Counters by abstract list, one per level.
    counters: HashMap<String, Vec<i64>>,
    /// Instances whose start overrides have been applied.
    started: Vec<String>,
}

fn parse_level(xml: &Xml, node: NodeId, theme: &Theme) -> Level {
    let mut level = Level::default();
    for child in xml.children(node) {
        let value = || xml.attr_any(child, "val").map(|v| v.into_owned());
        match xml.local(child) {
            "start" => level.start = number(xml, child, "val").map_or(1, |v| v as i64),
            "numFmt" => level.format = value().unwrap_or_else(|| "decimal".into()),
            "lvlText" => level.text = value().unwrap_or_default(),
            "lvlJc" => level.justify = value().unwrap_or_else(|| "left".into()),
            "suff" => level.suffix = value().unwrap_or_else(|| "tab".into()),
            "lvlRestart" => {
                level.restart = number(xml, child, "val").map(|v| v.max(0.0) as usize);
            }
            "isLgl" => level.legal = super::props::on_off(xml, child),
            "pPr" => level.para = ParaProps::parse(xml, child, theme),
            "rPr" => level.run = RunProps::parse(xml, child, theme),
            _ => {}
        }
    }
    level
}

impl Numbering {
    pub fn parse(xml: &Xml, theme: &Theme) -> Numbering {
        let mut numbering = Numbering::default();
        let root = xml.root();
        for node in xml.children(root) {
            match xml.local(node) {
                "abstractNum" => {
                    let Some(id) = xml.attr_any(node, "abstractNumId").map(|v| v.into_owned())
                    else {
                        continue;
                    };
                    let mut levels = Vec::new();
                    for lvl in xml.children_named(node, Ns::W, "lvl") {
                        let index = number(xml, lvl, "ilvl").map_or(levels.len(), |v| v as usize);
                        if index < 9 {
                            levels.resize(levels.len().max(index + 1), Level::default());
                            levels[index] = parse_level(xml, lvl, theme);
                        }
                    }
                    let style_link = xml
                        .child(node, Ns::W, "numStyleLink")
                        .and_then(|link| xml.attr_any(link, "val"))
                        .map(|v| v.into_owned());
                    numbering
                        .abstracts
                        .insert(id, Abstract { levels, style_link });
                }
                "num" => {
                    let Some(id) = xml.attr_any(node, "numId").map(|v| v.into_owned()) else {
                        continue;
                    };
                    let Some(abstract_id) = xml
                        .child(node, Ns::W, "abstractNumId")
                        .and_then(|child| xml.attr_any(child, "val"))
                        .map(|v| v.into_owned())
                    else {
                        continue;
                    };
                    let mut overrides = HashMap::new();
                    for item in xml.children_named(node, Ns::W, "lvlOverride") {
                        let index = number(xml, item, "ilvl").map_or(0, |v| v.max(0.0) as usize);
                        let start = xml
                            .child(item, Ns::W, "startOverride")
                            .and_then(|start| number(xml, start, "val"))
                            .map(|v| v as i64);
                        let level = xml
                            .child(item, Ns::W, "lvl")
                            .map(|lvl| parse_level(xml, lvl, theme));
                        overrides.insert(index, (start, level));
                    }
                    numbering.instances.insert(
                        id,
                        Instance {
                            abstract_id,
                            overrides,
                        },
                    );
                }
                _ => {}
            }
        }
        numbering
    }

    /// Follows a numbering style link to the definition that has the levels, through the
    /// style's own numbering instance.
    fn resolve_abstract(&self, id: &str, styles: &super::styles::Styles) -> Option<String> {
        let mut current = id.to_owned();
        let mut seen = Vec::new();
        loop {
            if seen.contains(&current) {
                return Some(current);
            }
            seen.push(current.clone());
            let definition = self.abstracts.get(&current)?;
            let Some(link) = &definition.style_link else {
                return Some(current);
            };
            let Some(style) = styles.get(link) else {
                return Some(current);
            };
            let Some(num) = &style.para.num_id else {
                return Some(current);
            };
            let Some(instance) = self.instances.get(num) else {
                return Some(current);
            };
            current = instance.abstract_id.clone();
        }
    }

    /// Advances the counters for a paragraph of `num` at `level` and returns its label.
    pub fn next(
        &mut self,
        num: &str,
        level: usize,
        styles: &super::styles::Styles,
    ) -> Option<(String, Level)> {
        let instance = self.instances.get(num)?.clone();
        let abstract_id = self.resolve_abstract(&instance.abstract_id, styles)?;
        let definition = self.abstracts.get(&abstract_id)?.clone();
        let levels: Vec<Level> = (0..9)
            .map(|index| match instance.overrides.get(&index) {
                Some((_, Some(level))) => level.clone(),
                _ => definition.levels.get(index).cloned().unwrap_or_default(),
            })
            .collect();
        let this = levels.get(level)?.clone();
        let counters = self
            .counters
            .entry(abstract_id.clone())
            .or_insert_with(|| levels.iter().map(|l| l.start - 1).collect());
        if !self.started.contains(&num.to_owned()) {
            self.started.push(num.to_owned());
            for (index, (start, _)) in &instance.overrides {
                if let (Some(start), Some(counter)) = (start, counters.get_mut(*index)) {
                    *counter = start - 1;
                    for (deeper, counter) in counters.iter_mut().enumerate().skip(index + 1) {
                        *counter = levels[deeper].start - 1;
                    }
                }
            }
        }
        counters[level] += 1;
        for (deeper, counter) in counters.iter_mut().enumerate().skip(level + 1) {
            let restart = levels[deeper].restart;
            // Deeper levels restart after a shallower one unless told otherwise.
            if restart.is_none_or(|r| r != 0 && r <= level + 1) {
                *counter = levels[deeper].start - 1;
            }
        }
        let values = counters.clone();
        if this.format == "bullet" {
            return Some((this.text.clone(), this));
        }
        if this.format == "none" {
            return Some((String::new(), this));
        }
        let mut label = String::new();
        let mut chars = this.text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '%'
                && let Some(digit) = chars.peek().and_then(|d| d.to_digit(10))
            {
                chars.next();
                let index = (digit as usize).saturating_sub(1);
                let value = values.get(index).copied().unwrap_or(1).max(0);
                let format = if this.legal {
                    "decimal"
                } else {
                    levels.get(index).map_or("decimal", |l| l.format.as_str())
                };
                label.push_str(&format_number(value, format));
                continue;
            }
            label.push(ch);
        }
        Some((label, this))
    }
}

/// A number in a Word number format.
pub fn format_number(value: i64, format: &str) -> String {
    match format {
        "upperRoman" => roman(value),
        "lowerRoman" => roman(value).to_lowercase(),
        "upperLetter" => letters(value, b'A'),
        "lowerLetter" => letters(value, b'a'),
        "decimalZero" => format!("{value:02}"),
        "ordinal" => {
            let suffix = match (value % 10, value % 100) {
                (_, 11..=13) => "th",
                (1, _) => "st",
                (2, _) => "nd",
                (3, _) => "rd",
                _ => "th",
            };
            format!("{value}{suffix}")
        }
        "cardinalText" => cardinal(value),
        "ordinalText" => ordinal_text(value),
        "decimalEnclosedCircle" if (1..=20).contains(&value) => {
            char::from_u32(0x2460 + value as u32 - 1)
                .map_or_else(|| value.to_string(), String::from)
        }
        "decimalEnclosedParen" => format!("({value})"),
        "russianLower" => cyrillic(value, false),
        "russianUpper" => cyrillic(value, true),
        "none" => String::new(),
        _ => value.to_string(),
    }
}

fn roman(mut n: i64) -> String {
    if !(1..4000).contains(&n) {
        return n.to_string();
    }
    let mut out = String::new();
    for (value, numeral) in [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ] {
        while n >= value {
            out.push_str(numeral);
            n -= value;
        }
    }
    out
}

/// Word's letter numbering: A..Z, then AA..ZZ, AAA...
fn letters(n: i64, base: u8) -> String {
    if n < 1 {
        return n.to_string();
    }
    let index = ((n - 1) % 26) as u8;
    let count = ((n - 1) / 26 + 1) as usize;
    std::iter::repeat_n(char::from(base + index), count).collect()
}

fn cyrillic(n: i64, upper: bool) -> String {
    const LETTERS: &str = "абвгдежзиклмнопрстуфхцчшщэюя";
    if n < 1 {
        return n.to_string();
    }
    let letters: Vec<char> = LETTERS.chars().collect();
    let index = ((n - 1) % letters.len() as i64) as usize;
    let count = ((n - 1) / letters.len() as i64 + 1) as usize;
    let letter = letters[index];
    let letter: String = if upper {
        letter.to_uppercase().collect()
    } else {
        letter.to_string()
    };
    letter.repeat(count)
}

fn cardinal(n: i64) -> String {
    const ONES: [&str; 20] = [
        "Zero",
        "One",
        "Two",
        "Three",
        "Four",
        "Five",
        "Six",
        "Seven",
        "Eight",
        "Nine",
        "Ten",
        "Eleven",
        "Twelve",
        "Thirteen",
        "Fourteen",
        "Fifteen",
        "Sixteen",
        "Seventeen",
        "Eighteen",
        "Nineteen",
    ];
    const TENS: [&str; 10] = [
        "", "", "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety",
    ];
    match n {
        0..=19 => ONES[n as usize].to_owned(),
        20..=99 => {
            let tens = TENS[(n / 10) as usize];
            if n % 10 == 0 {
                tens.to_owned()
            } else {
                format!("{tens}-{}", ONES[(n % 10) as usize].to_lowercase())
            }
        }
        100..=999 => {
            let rest = n % 100;
            if rest == 0 {
                format!("{} Hundred", ONES[(n / 100) as usize])
            } else {
                format!(
                    "{} Hundred {}",
                    ONES[(n / 100) as usize],
                    cardinal(rest).to_lowercase()
                )
            }
        }
        _ => n.to_string(),
    }
}

fn ordinal_text(n: i64) -> String {
    let text = cardinal(n);
    let irregular = [
        ("One", "First"),
        ("Two", "Second"),
        ("Three", "Third"),
        ("Five", "Fifth"),
        ("Eight", "Eighth"),
        ("Nine", "Ninth"),
        ("Twelve", "Twelfth"),
        ("one", "first"),
        ("two", "second"),
        ("three", "third"),
        ("five", "fifth"),
        ("eight", "eighth"),
        ("nine", "ninth"),
    ];
    for (from, to) in irregular {
        if let Some(stem) = text.strip_suffix(from) {
            return format!("{stem}{to}");
        }
    }
    if let Some(stem) = text.strip_suffix('y') {
        return format!("{stem}ieth");
    }
    format!("{text}th")
}

#[cfg(test)]
mod tests {
    use super::format_number;

    #[test]
    fn numbers_format_as_word_does() {
        for (value, format, expected) in [
            (4, "upperRoman", "IV"),
            (27, "lowerLetter", "aa"),
            (3, "ordinal", "3rd"),
            (12, "ordinal", "12th"),
            (21, "cardinalText", "Twenty-one"),
            (2, "ordinalText", "Second"),
            (3, "russianLower", "в"),
            (5, "decimalZero", "05"),
        ] {
            assert_eq!(format_number(value, format), expected, "{value} {format}");
        }
    }
}
