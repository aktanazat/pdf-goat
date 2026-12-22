//! Spreadsheet formulas: the tokenizer, references moved with their cells, and (in
//! [`eval`]) the parser and evaluator that recalculates what an edit changes.

pub mod eval;

/// One token of a formula's text.
#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    Number(String),
    Text(String),
    Bool(bool),
    Error(String),
    /// A cell or range reference, with its sheet prefix when it has one.
    Reference(String),
    /// A function name, without its opening parenthesis.
    Function(String),
    Name(String),
    Operator(String),
    Open,
    Close,
    Comma,
    Semicolon,
    ArrayOpen,
    ArrayClose,
    Space,
}

const ERRORS: [&str; 10] = [
    "#NULL!",
    "#DIV/0!",
    "#VALUE!",
    "#REF!",
    "#NAME?",
    "#NUM!",
    "#N/A",
    "#GETTING_DATA",
    "#SPILL!",
    "#CALC!",
];

fn is_cell_ref(text: &str) -> bool {
    crate::sheet::cells::parse_ref(text).is_some()
        && text
            .trim_start_matches('$')
            .starts_with(|c: char| c.is_ascii_alphabetic())
}

fn is_row_ref(text: &str) -> bool {
    let t = text.trim_start_matches('$');
    !t.is_empty()
        && t.chars().all(|c| c.is_ascii_digit())
        && crate::sheet::cells::parse_ref(&format!("A{t}")).is_some()
}

fn is_col_ref(text: &str) -> bool {
    let t = text.trim_start_matches('$');
    !t.is_empty()
        && t.chars().all(|c| c.is_ascii_alphabetic())
        && crate::sheet::cells::parse_ref(&format!("{t}1")).is_some()
}

/// Whether `text` (without a sheet prefix) is a reference: a cell, a range of cells, or a
/// range of whole columns or rows.
fn is_reference(text: &str) -> bool {
    match text.split_once(':') {
        Some((a, b)) => {
            (is_cell_ref(a) && is_cell_ref(b))
                || (is_col_ref(a) && is_col_ref(b))
                || (is_row_ref(a) && is_row_ref(b))
        }
        None => is_cell_ref(text),
    }
}

/// Splits a formula into tokens. A leading `=` is skipped.
pub fn tokenize(formula: &str) -> Vec<Token> {
    let chars: Vec<char> = formula.trim_start_matches('=').chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut in_array = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match ch {
            ' ' | '\n' | '\r' | '\t' => {
                while index < chars.len() && chars[index].is_whitespace() {
                    index += 1;
                }
                tokens.push(Token::Space);
            }
            '"' => {
                let mut text = String::new();
                index += 1;
                while index < chars.len() {
                    if chars[index] == '"' {
                        if chars.get(index + 1) == Some(&'"') {
                            text.push('"');
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    text.push(chars[index]);
                    index += 1;
                }
                tokens.push(Token::Text(text));
            }
            '#' => {
                let rest: String = chars[index..].iter().collect();
                let upper = rest.to_ascii_uppercase();
                match ERRORS.iter().find(|e| upper.starts_with(*e)) {
                    Some(error) => {
                        index += error.chars().count();
                        tokens.push(Token::Error((*error).to_owned()));
                    }
                    None => {
                        // A spill mark (`A1#`) or other `#` this reader does not know:
                        // kept as written.
                        index += 1;
                        tokens.push(Token::Operator("#".into()));
                    }
                }
            }
            '(' => {
                tokens.push(Token::Open);
                index += 1;
            }
            ')' => {
                tokens.push(Token::Close);
                index += 1;
            }
            '{' => {
                in_array += 1;
                tokens.push(Token::ArrayOpen);
                index += 1;
            }
            '}' => {
                in_array = in_array.saturating_sub(1);
                tokens.push(Token::ArrayClose);
                index += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                index += 1;
            }
            ';' => {
                tokens.push(if in_array > 0 {
                    Token::Semicolon
                } else {
                    Token::Comma
                });
                index += 1;
            }
            '+' | '-' | '*' | '/' | '^' | '&' | '=' | '%' => {
                tokens.push(Token::Operator(ch.to_string()));
                index += 1;
            }
            '<' | '>' => {
                let next = chars.get(index + 1).copied();
                let op = match (ch, next) {
                    ('<', Some('=')) => "<=",
                    ('<', Some('>')) => "<>",
                    ('>', Some('=')) => ">=",
                    _ => {
                        if ch == '<' {
                            "<"
                        } else {
                            ">"
                        }
                    }
                };
                index += op.len();
                tokens.push(Token::Operator(op.to_owned()));
            }
            '\'' => {
                // A quoted sheet name, then `!` and the reference.
                let mut name = String::from("'");
                index += 1;
                while index < chars.len() {
                    if chars[index] == '\'' {
                        if chars.get(index + 1) == Some(&'\'') {
                            name.push_str("''");
                            index += 2;
                            continue;
                        }
                        name.push('\'');
                        index += 1;
                        break;
                    }
                    name.push(chars[index]);
                    index += 1;
                }
                let mut reference = name;
                while index < chars.len()
                    && (chars[index].is_alphanumeric()
                        || matches!(chars[index], '!' | '$' | ':' | '_' | '.' | '#'))
                {
                    reference.push(chars[index]);
                    index += 1;
                }
                tokens.push(Token::Reference(reference));
            }
            c if c.is_ascii_digit() || c == '.' => {
                let start = index;
                while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.')
                {
                    index += 1;
                }
                // Whole rows (`1:3`) read as references.
                if chars.get(index) == Some(&':') {
                    let mut end = index + 1;
                    while end < chars.len() && (chars[end].is_ascii_digit() || chars[end] == '$') {
                        end += 1;
                    }
                    let text: String = chars[start..end].iter().collect();
                    if is_reference(&text) {
                        index = end;
                        tokens.push(Token::Reference(text));
                        continue;
                    }
                }
                if index < chars.len()
                    && matches!(chars[index], 'e' | 'E')
                    && chars
                        .get(index + 1)
                        .is_some_and(|c| c.is_ascii_digit() || matches!(c, '+' | '-'))
                {
                    index += 2;
                    while index < chars.len() && chars[index].is_ascii_digit() {
                        index += 1;
                    }
                }
                tokens.push(Token::Number(chars[start..index].iter().collect()));
            }
            _ => {
                let start = index;
                while index < chars.len()
                    && (chars[index].is_alphanumeric()
                        || matches!(chars[index], '_' | '.' | '$' | '!' | ':' | '\\' | '?' | '['))
                {
                    // A bracketed part (a table's columns, `[#This Row]`, or another
                    // workbook's number) is one piece of the word, to its matching `]`;
                    // `'` escapes the character after it.
                    if chars[index] == '[' {
                        let mut depth = 0usize;
                        while index < chars.len() {
                            match chars[index] {
                                '\'' => {
                                    index += 2;
                                    continue;
                                }
                                '[' => depth += 1,
                                ']' => {
                                    depth = depth.saturating_sub(1);
                                    if depth == 0 {
                                        index += 1;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                            index += 1;
                        }
                        index = index.min(chars.len());
                        continue;
                    }
                    // A colon ends the word unless a reference continues after it.
                    if chars[index] == ':' {
                        let mut end = index + 1;
                        while end < chars.len()
                            && (chars[end].is_ascii_alphanumeric() || chars[end] == '$')
                        {
                            end += 1;
                        }
                        let candidate: String = chars[start..end].iter().collect();
                        let bare = candidate
                            .rsplit_once('!')
                            .map_or(candidate.as_str(), |(_, r)| r);
                        if !is_reference(bare) {
                            break;
                        }
                    }
                    index += 1;
                }
                if index == start {
                    // A character no formula uses: kept as an operator so nothing is lost.
                    tokens.push(Token::Operator(ch.to_string()));
                    index += 1;
                    continue;
                }
                let word: String = chars[start..index].iter().collect();
                let upper = word.to_ascii_uppercase();
                let bare = word.rsplit_once('!').map_or(word.as_str(), |(_, r)| r);
                if chars.get(index) == Some(&'(') {
                    tokens.push(Token::Function(word));
                    tokens.push(Token::Open);
                    index += 1;
                } else if upper == "TRUE" || upper == "FALSE" {
                    tokens.push(Token::Bool(upper == "TRUE"));
                } else if is_reference(bare) {
                    tokens.push(Token::Reference(word));
                } else {
                    tokens.push(Token::Name(word));
                }
            }
        }
    }
    tokens
}

/// The formula text of `tokens`.
pub fn render(tokens: &[Token]) -> String {
    let mut out = String::new();
    for token in tokens {
        match token {
            Token::Number(text)
            | Token::Reference(text)
            | Token::Name(text)
            | Token::Operator(text) => {
                out.push_str(text);
            }
            Token::Error(text) => out.push_str(text),
            Token::Text(text) => {
                out.push('"');
                out.push_str(&text.replace('"', "\"\""));
                out.push('"');
            }
            Token::Bool(value) => out.push_str(if *value { "TRUE" } else { "FALSE" }),
            Token::Function(name) => out.push_str(name),
            Token::Open => out.push('('),
            Token::Close => out.push(')'),
            Token::Comma => out.push(','),
            Token::Semicolon => out.push(';'),
            Token::ArrayOpen => out.push('{'),
            Token::ArrayClose => out.push('}'),
            Token::Space => out.push(' '),
        }
    }
    out
}

/// Moves one part of a reference (`A1`, `$A1`, `A`, `1`) by `dc` columns and `dr` rows,
/// leaving absolute parts; `None` when it moves off the grid.
fn shift_part(part: &str, dc: i64, dr: i64) -> Option<String> {
    let mut out = String::new();
    let chars: Vec<char> = part.chars().collect();
    let mut index = 0;
    let absolute_col = chars.first() == Some(&'$');
    if absolute_col {
        index += 1;
    }
    let letters_start = index;
    while index < chars.len() && chars[index].is_ascii_alphabetic() {
        index += 1;
    }
    let letters: String = chars[letters_start..index].iter().collect();
    let absolute_row = chars.get(index) == Some(&'$');
    if absolute_row {
        index += 1;
    }
    let digits: String = chars[index..].iter().collect();
    if !letters.is_empty() {
        let col = crate::sheet::cells::parse_ref(&format!("{letters}1"))?.0 as i64;
        let col = if absolute_col { col } else { col + dc };
        if !(0..16_384).contains(&col) {
            return None;
        }
        if absolute_col {
            out.push('$');
        }
        out.push_str(&crate::sheet::cells::column_name(col as u32));
    }
    if !digits.is_empty() {
        let row: i64 = digits.parse().ok()?;
        let row = if absolute_row { row } else { row + dr };
        if !(1..=1_048_576).contains(&row) {
            return None;
        }
        if absolute_row {
            out.push('$');
        }
        out.push_str(&row.to_string());
    }
    Some(out)
}

/// A reference moved by `dc` columns and `dr` rows; `#REF!` when it leaves the grid.
pub fn shift_reference(reference: &str, dc: i64, dr: i64) -> String {
    let (sheet, rest) = match reference.rsplit_once('!') {
        Some((sheet, rest)) => (Some(sheet), rest),
        None => (None, reference),
    };
    let moved: Option<Vec<String>> = rest
        .split(':')
        .map(|part| shift_part(part, dc, dr))
        .collect();
    match (moved, sheet) {
        (Some(parts), Some(sheet)) => format!("{sheet}!{}", parts.join(":")),
        (Some(parts), None) => parts.join(":"),
        (None, _) => "#REF!".to_owned(),
    }
}

/// A formula copied `dc` columns and `dr` rows away, as shared formulas and fills copy:
/// relative references move, absolute ones stay.
pub fn shift(formula: &str, dc: i64, dr: i64) -> String {
    let tokens: Vec<Token> = tokenize(formula)
        .into_iter()
        .map(|token| match token {
            Token::Reference(reference) => Token::Reference(shift_reference(&reference, dc, dr)),
            other => other,
        })
        .collect();
    render(&tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_references_move_and_absolute_ones_stay() {
        assert_eq!(shift("A1+$B$2*C$3", 1, 2), "B3+$B$2*D$3");
        assert_eq!(shift("SUM(A1:A10)", 0, 5), "SUM(A6:A15)");
        assert_eq!(shift("'My Sheet'!A1&\"A1\"", 2, 0), "'My Sheet'!C1&\"A1\"");
        assert_eq!(shift("A1", -1, 0), "#REF!");
        assert_eq!(shift("SUM(B:B)", 1, 0), "SUM(C:C)");
        assert_eq!(shift("SUM(2:3)", 0, 1), "SUM(3:4)");
    }

    #[test]
    fn names_past_the_last_column_or_row_are_not_cells() {
        let tokens = tokenize("=A2*Price1+Sales2024+XFD1048576+XFE1+A1048577");
        assert!(tokens.contains(&Token::Name("Price1".into())));
        assert!(tokens.contains(&Token::Name("Sales2024".into())));
        assert!(tokens.contains(&Token::Reference("XFD1048576".into())));
        assert!(tokens.contains(&Token::Name("XFE1".into())));
        assert!(tokens.contains(&Token::Name("A1048577".into())));
        assert_eq!(shift("A2*Price1", 0, 1), "A3*Price1");
    }

    #[test]
    fn table_references_and_spill_marks_survive_unchanged() {
        for formula in [
            "SUM(Table1[[#This Row],[Amount]])",
            "Table1[@[Unit Price]]*2",
            "SUM(Table1[[#Headers],[#Data],[a'[b'] ]])",
            "[1]Sheet1!A1+A1#",
        ] {
            assert_eq!(render(&tokenize(formula)), formula);
        }
        assert_eq!(
            shift("Table1[[#This Row],[Amount]]+A1", 0, 1),
            "Table1[[#This Row],[Amount]]+A2"
        );
    }

    #[test]
    fn tokens_tell_names_from_references_and_functions() {
        let tokens = tokenize("=IF(Total>1E3,LOG10(x1),Sheet2!B2:C4)");
        assert!(tokens.contains(&Token::Function("IF".into())));
        assert!(tokens.contains(&Token::Name("Total".into())));
        assert!(tokens.contains(&Token::Number("1E3".into())));
        assert!(tokens.contains(&Token::Function("LOG10".into())));
        assert!(tokens.contains(&Token::Reference("x1".into())));
        assert!(tokens.contains(&Token::Reference("Sheet2!B2:C4".into())));
        assert_eq!(render(&tokens), "IF(Total>1E3,LOG10(x1),Sheet2!B2:C4)");
    }
}
