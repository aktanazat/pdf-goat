//! `render_human(result)`: the text a person reads when stdout is a terminal.

use std::fmt::Write;

use goat_common::GoatError;
use goat_common::output::human_size;
use goat_common::paths::name;
use goat_common::py::{rstrip, str_value, truthy};
use serde_json::{Map, Value};

/// The result rendered for a terminal, one `\n` after each line.
pub fn render(result: &Map<String, Value>) -> Result<String, GoatError> {
    let mut out = Out::default();
    let verb = match result.get("verb") {
        Some(Value::String(verb)) => verb.as_str(),
        _ => "",
    };
    match verb {
        "capabilities" => capabilities(result, &mut out)?,
        "inspect" => inspect(result, &mut out)?,
        "preflight" => preflight(result, &mut out)?,
        "info" => info(result, &mut out)?,
        "text" => text(result, &mut out)?,
        "search" => search(result, &mut out)?,
        "convert-markdown" if result.contains_key("markdown") => {
            out.line(format_args!("{}", rstrip(&field(result, "markdown")?)));
        }
        "form-list" => form_list(result, &mut out)?,
        "compare-text" => compare_text(result, &mut out)?,
        "jobs" => {
            for job in list(result, "jobs")? {
                let job = object(job)?;
                let outputs = get(job, "outputs")?;
                let outputs = if truthy(outputs) {
                    format!(" -> {} out", length(outputs)?)
                } else {
                    String::new()
                };
                out.line(format_args!(
                    "#{:<4} {}  {:<11} {:<7}{outputs}",
                    field(job, "id")?,
                    field(job, "ts")?,
                    field(job, "verb")?,
                    field(job, "status")?
                ));
            }
        }
        "compress" => {
            out.line(format_args!(
                "{} -> {}  ({}x, saved {})",
                size(result, "original_bytes")?,
                size(result, "compressed_bytes")?,
                field(result, "ratio")?,
                size(result, "saved_bytes")?
            ));
            out.line(format_args!("out  {}", first(result, "outputs")?));
        }
        "convert-from-office" | "office-export" => {
            out.line(format_args!("out  {}", first(result, "outputs")?));
            for warning in list(result, "warnings")? {
                out.line(format_args!("warn {}", str_value(warning)));
            }
            out.line(format_args!(
                "format={}  pages={}",
                field(result, "format")?,
                field(result, "pages")?
            ));
        }
        _ => fallback(result, &mut out)?,
    }
    Ok(out.text)
}

fn capabilities(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    out.line(format_args!("{} commands", field(result, "command_count")?));
    out.line(format_args!("families  {}", joined(result, "families")?));
    out.line(format_args!("commands  {}", joined(result, "commands")?));
    let requested = result.get("requested_command").unwrap_or(&Value::Null);
    if truthy(requested) {
        let schema = object(get(
            object(get(result, "schemas")?)?,
            &str_value(requested),
        )?)?;
        let mut commands: Vec<&str> = object(get(schema, "commands")?)?
            .keys()
            .map(String::as_str)
            .collect();
        commands.sort_unstable();
        let listed = if commands.is_empty() {
            "single command".to_owned()
        } else {
            commands.join(", ")
        };
        out.line(format_args!("{}  {listed}", str_value(requested)));
    }
    Ok(())
}

fn inspect(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    let pages = list(result, "pages")?;
    let start = integer(get(result, "start_page")?)?;
    let count = i64::try_from(pages.len()).unwrap_or(i64::MAX);
    out.line(format_args!(
        "{}: pages {start}-{} of {}",
        first(result, "inputs")?,
        start.saturating_add(count).saturating_sub(1),
        field(result, "total_pages")?
    ));
    for page in pages {
        let page = object(page)?;
        out.line(format_args!(
            "  {}: {}x{}pt, {} words, {} images, {} links",
            field(page, "page")?,
            field(page, "width_pt")?,
            field(page, "height_pt")?,
            field(page, "word_count")?,
            field(page, "image_count")?,
            field(page, "link_count")?
        ));
    }
    let next = get(result, "next_page")?;
    if truthy(next) {
        out.line(format_args!("next page  {}", str_value(next)));
    }
    Ok(())
}

fn preflight(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    let or_unknown = |key| {
        result
            .get(key)
            .map_or_else(|| "unknown".to_owned(), str_value)
    };
    out.line(format_args!(
        "risk {}  pages {}  attachments {}",
        field(result, "risk")?,
        or_unknown("pages"),
        or_unknown("attachments")
    ));
    for finding in list(result, "findings")? {
        let finding = object(finding)?;
        let count = finding
            .get("count")
            .map_or_else(String::new, |count| format!(" ({})", str_value(count)));
        out.line(format_args!(
            "  {}: {}{count}",
            field(finding, "severity")?,
            field(finding, "message")?
        ));
    }
    Ok(())
}

fn info(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    out.line(format_args!("file        {}", first(result, "inputs")?));
    out.line(format_args!("pages       {}", field(result, "pages")?));
    out.line(format_args!(
        "size        {}",
        size(result, "file_size_bytes")?
    ));
    out.line(format_args!("encrypted   {}", field(result, "encrypted")?));
    let form_fields = field(result, "form_field_count")?;
    out.line(format_args!(
        "forms       {} ({form_fields} {})",
        field(result, "has_forms")?,
        plural(&form_fields, "field", "fields")
    ));
    out.line(format_args!("text        {}", field(result, "has_text")?));
    let sizes = list(result, "page_sizes_pt")?
        .iter()
        .map(|size| {
            let size = object(size)?;
            Ok(format!(
                "{}x{}pt",
                field(size, "width")?,
                field(size, "height")?
            ))
        })
        .collect::<Result<Vec<_>, GoatError>>()?;
    out.line(format_args!("page sizes  {}", sizes.join(", ")));
    let metadata = get(result, "metadata")?;
    if truthy(metadata) {
        out.line(format_args!("metadata"));
        for (key, value) in object(metadata)? {
            out.line(format_args!("  {key:<12}{}", str_value(value)));
        }
    }
    Ok(())
}

fn text(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    if let Some(selected) = result.get("selected_pages") {
        out.line(format_args!(
            "# {} chars across {} of {} pages -> {}",
            field(result, "char_count")?,
            selected.as_array().map_or(0, Vec::len),
            field(result, "page_count")?,
            first(result, "outputs")?
        ));
        return Ok(());
    }
    if result.contains_key("page_count") {
        out.line(format_args!(
            "# {} chars across {} pages -> {}",
            field(result, "char_count")?,
            field(result, "page_count")?,
            first(result, "outputs")?
        ));
        return Ok(());
    }
    let pages = list(result, "pages")?;
    out.line(format_args!(
        "# {} chars across {} pages",
        field(result, "char_count")?,
        pages.len()
    ));
    out.line(format_args!(""));
    for page in pages {
        let page = object(page)?;
        out.line(format_args!("----- page {} -----", field(page, "page")?));
        out.line(format_args!("{}", rstrip(&field(page, "text")?)));
    }
    Ok(())
}

fn search(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    let count = field(result, "count")?;
    out.line(format_args!("{count} {}", plural(&count, "hit", "hits")));
    for hit in list(result, "hits")? {
        let hit = object(hit)?;
        out.line(format_args!(
            "  p{}  {}  {}",
            field(hit, "page")?,
            field(hit, "rect")?,
            field(hit, "text")?.replace('\n', " ")
        ));
    }
    if truthy(get(result, "truncated")?) {
        out.line(format_args!("  more hits were not read; raise --limit"));
    }
    Ok(())
}

fn form_list(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    let count = field(result, "field_count")?;
    out.line(format_args!(
        "{count} form {}:",
        plural(&count, "widget", "widgets")
    ));
    for item in list(result, "fields")? {
        let item = object(item)?;
        let state = item.get("checked").map_or_else(String::new, |checked| {
            format!("  checked={}", str_value(checked))
        });
        out.line(format_args!(
            "  p{}  {}  [{}]  = {}{state}",
            field(item, "page")?,
            field(item, "name")?,
            field(item, "type")?,
            field(item, "value")?
        ));
    }
    Ok(())
}

fn compare_text(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    out.line(format_args!(
        "identical {}  added {}  removed {}",
        field(result, "identical")?,
        field(result, "added")?,
        field(result, "removed")?
    ));
    for page in list(result, "pages")? {
        let page = object(page)?;
        let found = get(page, "match")?;
        let target = if truthy(found) {
            let found = object(found)?;
            format!(
                "{} p{} ratio {}",
                name(&field(found, "file")?),
                field(found, "page")?,
                field(found, "ratio")?
            )
        } else {
            "no text".to_owned()
        };
        out.line(format_args!(
            "page {} -> {target}  +{} -{}",
            field(page, "page")?,
            field(page, "added")?,
            field(page, "removed")?
        ));
        for line in list(page, "diff")? {
            out.line(format_args!("  {}", str_value(line)));
        }
        if truthy(get(page, "diff_truncated")?) {
            out.line(format_args!("  ..."));
        }
    }
    for page in list(result, "unmatched")? {
        let page = object(page)?;
        out.line(format_args!(
            "unmatched  {} p{}",
            name(&field(page, "file")?),
            field(page, "page")?
        ));
    }
    Ok(())
}

/// Outputs as `out  path` lines, then every other field as `key=value` on one line.
fn fallback(result: &Map<String, Value>, out: &mut Out) -> Result<(), GoatError> {
    let mut line = Vec::new();
    for (key, value) in result {
        match key.as_str() {
            "inputs" | "verb" => {}
            "outputs" => {
                for output in items(value)? {
                    out.line(format_args!("out  {}", str_value(output)));
                }
            }
            _ => line.push(format!("{key}={}", str_value(value))),
        }
    }
    if !line.is_empty() {
        out.line(format_args!("{}", line.join("  ")));
    }
    Ok(())
}

#[derive(Default)]
struct Out {
    text: String,
}

impl Out {
    fn line(&mut self, line: std::fmt::Arguments<'_>) {
        // Writing into a String cannot fail.
        let _ = self.text.write_fmt(line);
        self.text.push('\n');
    }
}

fn plural<'a>(count: &str, singular: &'a str, plural: &'a str) -> &'a str {
    if count == "1" { singular } else { plural }
}

fn get<'r>(map: &'r Map<String, Value>, key: &str) -> Result<&'r Value, GoatError> {
    map.get(key)
        .ok_or_else(|| GoatError::message(format!("missing '{key}' field in output")))
}

/// `str(result[key])`.
fn field(map: &Map<String, Value>, key: &str) -> Result<String, GoatError> {
    get(map, key).map(str_value)
}

fn object(value: &Value) -> Result<&Map<String, Value>, GoatError> {
    match value {
        Value::Object(map) => Ok(map),
        other => Err(expected_type("object", other)),
    }
}

fn items(value: &Value) -> Result<&[Value], GoatError> {
    match value {
        Value::Array(items) => Ok(items),
        other => Err(expected_type("array", other)),
    }
}

fn list<'r>(map: &'r Map<String, Value>, key: &str) -> Result<&'r [Value], GoatError> {
    items(get(map, key)?)
}

fn first(map: &Map<String, Value>, key: &str) -> Result<String, GoatError> {
    list(map, key)?
        .first()
        .map(str_value)
        .ok_or_else(|| GoatError::message(format!("'{key}' list is empty")))
}

fn joined(map: &Map<String, Value>, key: &str) -> Result<String, GoatError> {
    Ok(list(map, key)?
        .iter()
        .map(str_value)
        .collect::<Vec<_>>()
        .join(", "))
}

fn length(value: &Value) -> Result<usize, GoatError> {
    match value {
        Value::Array(items) => Ok(items.len()),
        Value::Object(map) => Ok(map.len()),
        Value::String(text) => Ok(text.chars().count()),
        other => Err(GoatError::message(format!(
            "cannot measure length of {}",
            type_name(other)
        ))),
    }
}

fn integer(value: &Value) -> Result<i64, GoatError> {
    value
        .as_i64()
        .ok_or_else(|| expected_type("integer", value))
}

/// `human_size(result[key])`.
fn size(map: &Map<String, Value>, key: &str) -> Result<String, GoatError> {
    integer(get(map, key)?).map(human_size)
}

fn expected_type(expected: &str, value: &Value) -> GoatError {
    GoatError::message(format!("expected {expected}, got {}", type_name(value)))
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_f64() => "number",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::render;
    use serde_json::{Map, Value, json};

    fn as_map(value: Value) -> Map<String, Value> {
        value.as_object().expect("object").clone()
    }

    #[test]
    fn info_uses_plain_labels_and_singular_plural_fields() {
        let rendered = render(&as_map(json!({
            "verb": "info",
            "inputs": ["/tmp/doc.pdf"],
            "pages": 2,
            "file_size_bytes": 1024,
            "encrypted": false,
            "has_forms": true,
            "form_field_count": 1,
            "has_text": true,
            "page_sizes_pt": [{ "width": 612, "height": 792 }],
            "metadata": {}
        })))
        .expect("render info");
        assert!(rendered.contains("forms       True (1 field)\n"), "{rendered}");
        assert!(rendered.contains("text        True\n"), "{rendered}");
        assert!(rendered.contains("page sizes  612x792pt\n"), "{rendered}");
        assert!(!rendered.contains("has_forms"), "{rendered}");
        assert!(!rendered.contains("has_text"), "{rendered}");
        assert!(!rendered.contains("page_sizes"), "{rendered}");
    }

    #[test]
    fn search_and_form_list_pluralize_naturally() {
        let one_hit = render(&as_map(json!({
            "verb": "search",
            "count": 1,
            "hits": [],
            "truncated": false
        })))
        .expect("render 1 hit");
        assert_eq!(one_hit, "1 hit\n");

        let two_hits = render(&as_map(json!({
            "verb": "search",
            "count": 2,
            "hits": [],
            "truncated": false
        })))
        .expect("render 2 hits");
        assert_eq!(two_hits, "2 hits\n");

        let one_widget = render(&as_map(json!({
            "verb": "form-list",
            "field_count": 1,
            "fields": []
        })))
        .expect("render 1 widget");
        assert_eq!(one_widget, "1 form widget:\n");

        let zero_widgets = render(&as_map(json!({
            "verb": "form-list",
            "field_count": 0,
            "fields": []
        })))
        .expect("render 0 widgets");
        assert_eq!(zero_widgets, "0 form widgets:\n");
    }

    #[test]
    fn malformed_output_uses_plain_error_messages() {
        let err = render(&as_map(json!({ "verb": "search" }))).expect_err("missing count");
        let text = err.envelope_text();
        assert_eq!(text, "missing 'count' field in output");
        assert!(!text.contains("KeyError"));

        let err = render(&as_map(json!({ "verb": "search", "count": 1, "hits": 42 })))
            .expect_err("non-array hits");
        let text = err.envelope_text();
        assert_eq!(text, "expected array, got integer");
        assert!(!text.contains("TypeError"));
    }
}
