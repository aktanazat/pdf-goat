use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use clap::parser::ValueSource;
use goat_common::args::{optional, required};
use goat_common::parse::{parse_color, parse_pages, parse_point, parse_rect, selected_page};
use goat_common::paths::{
    Access, check_new_output, default_out, new_output, out_dir, resolve, write_new,
};
use goat_common::pool::map_open;
use goat_common::py::parse_float;
use goat_common::{Ctx, GoatError};
use pdf_core::{Document, ObjRef, Point, Rect, SaveOptions};
use pdf_forms::WidgetType;
use pdf_interp::Interpreter;
use pdf_render::Budget;
use pdf_text::{Block, TextFlags, TextReader};
use serde_json::{Map, Value};

use crate::redact::Region;
use crate::{
    EditError, edit_text, font_redact, ink_redact, markdown, ooxml, place, plumber, pyfmt, redact,
};

fn source(matches: &ArgMatches) -> Result<PathBuf, GoatError> {
    resolve(required::<String>(matches, "file")?)
}

/// `-o`, or the default name beside the source.
fn requested(
    matches: &ArgMatches,
    src: &Path,
    suffix: &str,
    ext: &str,
) -> Result<String, GoatError> {
    match optional::<String>(matches, "output")?.filter(|s| !s.is_empty()) {
        Some(path) => Ok(path.clone()),
        None => default_out(&src.to_string_lossy(), suffix, ext),
    }
}

fn output(matches: &ArgMatches, src: &Path, suffix: &str, ext: &str) -> Result<PathBuf, GoatError> {
    new_output(&requested(matches, src, suffix, ext)?)
}

fn open(src: &Path) -> Result<Document, GoatError> {
    let doc = Document::open(src).map_err(EditError::from)?;
    if doc.needs_password() {
        return Err(GoatError::value_error("document closed or encrypted"));
    }
    Ok(doc)
}

/// Computes every page of `doc` on the page pool, each thread with an interpreter of its own.
fn every_page<V: Send>(
    doc: &Document,
    ctx: &Ctx,
    page: impl Fn(&Interpreter, usize) -> Result<V, GoatError> + Sync,
) -> Result<Vec<V>, GoatError> {
    let pages: Vec<usize> = (0..doc.page_count().map_err(EditError::from)?).collect();
    map_open(&pages, &ctx.pool()?, Interpreter::new, page)
}

fn receipt(verb: &str, src: &Path, outputs: &[PathBuf]) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("verb".into(), verb.into());
    result.insert("inputs".into(), serde_json::json!([src.to_string_lossy()]));
    result.insert(
        "outputs".into(),
        outputs
            .iter()
            .map(|p| Value::from(p.to_string_lossy().as_ref()))
            .collect(),
    );
    result
}

fn write(ctx: &Ctx, path: &Path, data: &[u8]) -> Result<(), GoatError> {
    write_new(ctx, path, Access::Default, data)
}

fn save(ctx: &Ctx, doc: &Document, path: &Path) -> Result<(), GoatError> {
    let bytes = doc
        .save_to_bytes(&SaveOptions {
            compress_streams: true,
            object_streams: true,
            garbage_collect: true,
            ..SaveOptions::default()
        })
        .map_err(EditError::from)?;
    write(ctx, path, &bytes)
}

/// Runs `read` for one page of a redaction, failing it when a guard refused it memory or stack
/// even where the reader went on without what it was reading.
fn read_whole<T>(read: impl FnOnce() -> Result<T, GoatError>) -> Result<T, GoatError> {
    let mark = pdf_host::exhaustion::mark();
    let value = read()?;
    match mark.since() {
        Some(what) => Err(unread(what)),
        None => Ok(value),
    }
}

fn unread(what: impl std::fmt::Display) -> GoatError {
    GoatError::message(format!(
        "cannot redact: part of the document could not be read whole ({what}); nothing was written"
    ))
}

pub(crate) fn redact(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    // Anything a guard refused, wherever the code that met the refusal went on without it,
    // is something this redaction did not read: it cannot vouch for the result.
    let mark = pdf_host::exhaustion::mark();
    let find = optional::<String>(matches, "find")?;
    let pattern = find.map(|find| pdf_text::hit_pattern(find)).transpose()?;
    let src = source(matches)?;
    let mut doc = open(&src)?;
    let digest = match optional::<String>(matches, "if_sha256")? {
        Some(expected) => goat_common::selection::require_sha256(doc.source_bytes(), expected)?,
        None => goat_common::selection::sha256(doc.source_bytes()),
    };
    let catalog = doc.catalog().map_err(EditError::from)?;
    let form = doc
        .resolve_key(&catalog, b"AcroForm")
        .map_err(EditError::from)?;
    if let Some(form) = form.as_dict()
        && doc.resolve_key(form, b"XFA").map_err(EditError::from)? != pdf_core::Object::Null
    {
        return Err(GoatError::message(
            "redact cannot remove XFA form data; this PDF has an XFA form",
        ));
    }
    let page_count = doc.page_count().map_err(EditError::from)?;
    let mut hits: Vec<Vec<Region>> = vec![Vec::new(); page_count];
    if let Some(regions) = matches.get_many::<String>("region") {
        for region in regions {
            let (index, [x0, y0, x1, y1]) = goat_common::selection::coordinates::<4>(region)?;
            if index >= page_count {
                return Err(GoatError::message("selected page is outside this PDF"));
            }
            let page = doc.page(index).map_err(EditError::from)?;
            let crop = page
                .crop_box()
                .transform(&pdf_interp::unrotated_transform(&page));
            if x0 < crop.x0 || y0 < crop.y0 || x1 <= x0 || y1 <= y0 || x1 > crop.x1 || y1 > crop.y1
            {
                return Err(GoatError::message(
                    "selected region is outside the unrotated crop box or has no area",
                ));
            }
            hits[index].push(Region::from(Rect::new(x0, y0, x1, y1)));
        }
    } else if let Some(pattern) = &pattern {
        let pages: Vec<usize> = (0..page_count).collect();
        let budget = Budget::of_available_memory();
        hits = map_open(
            &pages,
            &ctx.pool()?,
            || TextReader::new(&doc),
            |reader, index| {
                read_whole(|| {
                    let hits = pdf_text::page_hits(&reader.every_word(index)?, pattern)?;
                    let texts: Vec<Rect> = hits.into_iter().map(|hit| hit.rect).collect();
                    if texts.is_empty() {
                        return Ok(Vec::new());
                    }
                    let (doc, interpreter) = (reader.document(), reader.interpreter());
                    Ok(ink_redact::place(doc, interpreter, &budget, index, &texts)?)
                })
            },
        )?;
    }
    // Find mode clears the field values the pattern matches. Region mode deletes the widgets a
    // region touches and clears the value they share with the field's widgets elsewhere.
    let mut widgets = Vec::new();
    let mut names = HashSet::new();
    let mut deleted = HashSet::new();
    for (index, regions) in hits.iter().enumerate() {
        let touched: HashSet<ObjRef> = if pattern.is_none() && !regions.is_empty() {
            let rects: Vec<Rect> = regions.iter().map(|region| region.shown).collect();
            redact::touched_widgets(&doc, index, &rects)?
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        for widget in pdf_forms::page_widgets(&doc, index)? {
            let object = doc.get(widget).map_err(EditError::from)?;
            let Some(dict) = object.as_dict() else {
                continue;
            };
            let name = pdf_forms::field_full_name(&doc, dict)?;
            let selected = if let Some(pattern) = &pattern {
                matches!(
                    pdf_forms::widget_type(&doc, dict)?,
                    WidgetType::Text | WidgetType::ComboBox
                ) && pattern.is_match(&pdf_forms::field_value_text(&doc, dict)?)?
            } else {
                touched.contains(&widget)
            };
            if selected {
                names.insert(name.clone());
                if pattern.is_none() {
                    deleted.insert(widget);
                }
            }
            widgets.push((widget, name));
        }
    }
    let kept: Vec<_> = widgets
        .into_iter()
        .filter(|(widget, name)| names.contains(name) && !deleted.contains(widget))
        .collect();
    let mut cleared = HashSet::new();
    for (widget, name) in &kept {
        if cleared.insert(name) {
            pdf_forms::clear_field_value(&mut doc, *widget)?;
        }
    }
    if !deleted.is_empty() {
        pdf_forms::detach_widgets(&mut doc, &deleted)?;
    }
    let count: usize = hits.iter().map(Vec::len).sum();
    if count > 0 {
        redact::materialize_resources(&mut doc)?;
        font_redact::materialize_fonts(&mut doc)?;
    }
    let policy = redact::Policy {
        fill: [0.0; 3],
        widgets: pattern.is_none().then_some(&deleted),
        strict: true,
    };
    let touched: Vec<usize> = (0..page_count)
        .filter(|&index| !hits[index].is_empty())
        .collect();
    let look = |interpreter: &Interpreter, index: usize| {
        read_whole(|| {
            Ok(redact::find(
                &doc,
                interpreter,
                index,
                &hits[index],
                policy.strict,
            )?)
        })
    };
    let found = map_open(&touched, &ctx.pool()?, Interpreter::new, look)?;
    let mut reports = Vec::new();
    for (&index, found) in touched.iter().zip(found) {
        reports.push((index, redact::apply(&mut doc, found, &policy)?));
    }
    // No font keeps a record of glyphs only the removed text used.
    let mut fonts: HashMap<ObjRef, font_redact::Glyphs> = HashMap::new();
    for (_, report) in &reports {
        for (font, glyphs) in &report.fonts {
            fonts.entry(*font).or_default().add(glyphs);
        }
    }
    let font_warnings = font_redact::forget(&mut doc, &fonts)?;
    let bytes = doc
        .save_to_bytes(&SaveOptions {
            compress_streams: true,
            object_streams: true,
            garbage_collect: true,
            ..SaveOptions::default()
        })
        .map_err(EditError::from)?;
    let reopened = Document::load(bytes).map_err(EditError::from)?;
    if reopened.page_count().map_err(EditError::from)? != page_count {
        return Err(GoatError::message(
            "redacted candidate lost pages when reopened",
        ));
    }
    for index in 0..page_count {
        let before = doc.page(index).map_err(EditError::from)?;
        let after = reopened.page(index).map_err(EditError::from)?;
        if before.crop_box() != after.crop_box()
            || before.media_box() != after.media_box()
            || before.rotation() != after.rotation()
        {
            return Err(GoatError::message(
                "redacted candidate changed the page geometry",
            ));
        }
        for widget in pdf_forms::page_widgets(&reopened, index)? {
            let object = reopened.get(widget).map_err(EditError::from)?;
            if let Some(field) = object.as_dict()
                && names.contains(&pdf_forms::field_full_name(&reopened, field)?)
            {
                let value = pdf_forms::field_value_text(&reopened, field)?;
                if !value.is_empty() && value != "Off" {
                    return Err(GoatError::message(
                        "selected field value survived redaction",
                    ));
                }
            }
        }
    }
    let widgets_go = pattern.is_none();
    let verify = |interpreter: &Interpreter, index: usize| {
        read_whole(|| {
            Ok(redact::verify(
                &reopened,
                interpreter,
                index,
                &hits[index],
                widgets_go,
            )?)
        })
    };
    map_open(&touched, &ctx.pool()?, Interpreter::new, verify)?;
    let mut removed = redact::Removed::default();
    let mut regions = Vec::new();
    let mut annotations = Vec::new();
    let mut idle = Vec::new();
    let mut lost = Vec::new();
    for (index, report) in &reports {
        removed.add(&report.total);
        let page = doc.page(*index).map_err(EditError::from)?;
        let frame = pdf_interp::unrotated_transform(&page);
        for (region, counts) in hits[*index].iter().zip(&report.regions) {
            let rect = region.shown;
            if region.lost {
                lost.push(format!(
                    "{}:{:.1},{:.1},{:.1},{:.1}",
                    index + 1,
                    rect.x0,
                    rect.y0,
                    rect.x1,
                    rect.y1
                ));
            }
            if *counts == redact::Removed::default() {
                idle.push(format!(
                    "{}:{},{},{},{}",
                    index + 1,
                    rect.x0,
                    rect.y0,
                    rect.x1,
                    rect.y1
                ));
            }
            regions.push(serde_json::json!({
                "page": index + 1,
                "rect": [rect.x0, rect.y0, rect.x1, rect.y1],
                "removed": removed_json(counts),
            }));
        }
        for deleted in &report.annotations {
            let (reason, parent) = match deleted.reason {
                redact::Reason::Region => ("region", None),
                redact::Reason::Reply(id) => ("reply", Some(id.num)),
                redact::Reason::Popup(id) => ("popup", Some(id.num)),
            };
            annotations.push(serde_json::json!({
                "page": index + 1,
                "type": deleted.subtype,
                "rect": deleted.area.map(|area| frame_box(area.transform(&frame))),
                "object": deleted.object.map(|id| id.num),
                "reason": reason,
                "parent": parent,
            }));
        }
    }
    let mut selected_fields: Vec<_> = names.iter().cloned().collect();
    selected_fields.sort();
    let mut result = receipt("redact", &src, &[]);
    if let Some(find) = find {
        result.insert("pattern".into(), find.clone().into());
    }
    result.insert("source_sha256".into(), digest.into());
    result.insert("dry_run".into(), matches.get_flag("dry_run").into());
    result.insert("removed".into(), removed_json(&removed));
    result.insert("field_redactions".into(), kept.len().into());
    result.insert("fields".into(), serde_json::json!(selected_fields));
    result.insert("regions".into(), Value::Array(regions));
    result.insert("annotations".into(), Value::Array(annotations));
    let mut warnings = Vec::new();
    if !names.is_empty() {
        warnings
            .push("A selected field is cleared in every widget sharing its full name.".to_owned());
    }
    if pattern.is_none() {
        warnings.extend(
            idle.iter()
                .map(|region| format!("Region {region} removed nothing.")),
        );
    }
    if !lost.is_empty() {
        warnings.push(format!(
            "It is not certain that these boxes cover the printed word: the text of the scan is off its print, or the print is faint, unusual or close to another line: {}. Look at each, and cut what still shows with --region.",
            lost.join("; ")
        ));
    }
    warnings.extend(font_warnings);
    warnings.push("This is region removal, not document sanitization. Unselected content, metadata, bookmarks and attachments need separate review.".to_owned());
    if let Some(what) = mark.since() {
        return Err(unread(what));
    }
    let requested = requested(matches, &src, "redacted", "pdf")?;
    if matches.get_flag("dry_run") {
        // The run it previews would refuse an existing output; so does the preview.
        check_new_output(&requested)?;
        result.insert("warnings".into(), serde_json::json!(warnings));
        return Ok(result);
    }
    let out = new_output(&requested)?;
    write_new(ctx, &out, Access::Owner, reopened.source_bytes())?;
    result.insert("warnings".into(), serde_json::json!(warnings));
    result.insert("outputs".into(), serde_json::json!([out.to_string_lossy()]));
    Ok(result)
}

fn removed_json(removed: &redact::Removed) -> Value {
    serde_json::json!({
        "glyphs": removed.glyphs,
        "images": removed.images,
        "paths": removed.paths,
        "annotations": removed.annotations,
        "widgets": removed.widgets,
    })
}

pub(crate) fn edit_text(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "edited", "pdf")?;
    let find = required::<String>(matches, "find")?;
    let replace = required::<String>(matches, "replace")?;
    let mut doc = open(&src)?;
    let pages: Vec<usize> = (0..doc.page_count().map_err(EditError::from)?).collect();
    let flags = TextFlags::DICT.without(TextFlags::PRESERVE_IMAGES);
    let read = |reader: &TextReader<&Document>, index| {
        let text = reader.page(index, flags)?;
        let mut edits = Vec::new();
        for block in &text.blocks {
            if let Block::Text(block) = block {
                for line in &block.lines {
                    for span in line.spans(&text) {
                        if span.text.contains(find) {
                            edits.push(edit_text::Replacement {
                                rect: span.bbox,
                                text: span.text.replace(find, replace),
                                size: span.size,
                                color: span.color,
                                origin: span.origin,
                            });
                        }
                    }
                }
            }
        }
        Ok(edits)
    };
    let edits = map_open(&pages, &ctx.pool()?, || TextReader::new(&doc), read)?;
    let edited: Vec<usize> = (0..edits.len())
        .filter(|&index| !edits[index].is_empty())
        .collect();
    if !edited.is_empty() {
        redact::materialize_resources(&mut doc)?;
    }
    let policy = redact::Policy {
        fill: [1.0; 3],
        widgets: None,
        strict: false,
    };
    let find_old = |interpreter: &Interpreter, index: usize| {
        let regions: Vec<Region> = edits[index]
            .iter()
            .map(|edit| Region::from(edit.rect))
            .collect();
        Ok(redact::find(
            &doc,
            interpreter,
            index,
            &regions,
            policy.strict,
        )?)
    };
    let old = map_open(&edited, &ctx.pool()?, Interpreter::new, find_old)?;
    let mut count = 0;
    for (&index, old) in edited.iter().zip(old) {
        redact::apply(&mut doc, old, &policy)?;
        for edit in &edits[index] {
            edit_text::insert(&mut doc, index, edit)?;
        }
        count += edits[index].len();
    }
    save(ctx, &doc, &out)?;
    let mut result = receipt("edit-text", &src, &[out]);
    result.insert("find".into(), find.clone().into());
    result.insert("replace".into(), replace.clone().into());
    result.insert("replacements".into(), count.into());
    result.insert(
        "note".into(),
        "Replaces simple text runs only. It does not reflow text or match embedded fonts.".into(),
    );
    Ok(result)
}

/// The tables of every page.
fn page_tables(doc: &Document, ctx: &Ctx) -> Result<Vec<Vec<plumber::TableRows>>, GoatError> {
    every_page(doc, ctx, |interpreter, index| {
        let page = doc.page(index).map_err(EditError::from)?;
        Ok(plumber::plumber_page(doc, interpreter, &page)?.extract_tables())
    })
}

pub(crate) fn tables(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let dir = out_dir(
        optional::<String>(matches, "outdir")?.map(String::as_str),
        &src.to_string_lossy(),
        "tables",
    )?;
    let doc = open(&src)?;
    let mut outputs = Vec::new();
    for (index, tables) in page_tables(&doc, ctx)?.into_iter().enumerate() {
        for (table_index, table) in tables.iter().enumerate() {
            let path = dir.join(format!("p{}_t{}.csv", index + 1, table_index + 1));
            let mut csv = String::new();
            for row in table {
                let fields = row.iter().map(Option::as_deref).collect::<Vec<_>>();
                csv.push_str(&pyfmt::csv_row(&fields));
            }
            write(ctx, &path, csv.as_bytes())?;
            outputs.push(path);
        }
    }
    let mut result = receipt("convert-tables", &src, &outputs);
    result.insert("tables".into(), outputs.len().into());
    Ok(result)
}

/// The most characters an Excel cell holds (Excel specifications and limits).
const EXCEL_CELL_CHARS: usize = 32_767;

/// The sheet that holds, in parts of at most [`EXCEL_CELL_CHARS`], each table cell too long
/// for its own cell.
const FULL_TEXT_SHEET: &str = "full text";

/// A table cell cut to fit Excel: where it is and all it held.
struct Cut {
    sheet: String,
    cell: String,
    text: String,
}

pub(crate) fn xlsx(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "xlsx")?;
    let doc = open(&src)?;
    let mut sheets = Vec::new();
    let mut cuts = Vec::new();
    for (index, tables) in page_tables(&doc, ctx)?.into_iter().enumerate() {
        if !tables.is_empty() {
            let title = format!("page{}", index + 1);
            let mut rows = Vec::new();
            for table in tables {
                for row in table {
                    let row_number = rows.len() + 1;
                    let cells = row.into_iter().enumerate().map(|(column, cell)| {
                        let mut value = cell.unwrap_or_default();
                        if value.chars().any(|c| matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}')) {
                            return Err(GoatError::exception("IllegalCharacterError", format!("{value} cannot be used in worksheets.")));
                        }
                        if let Some((offset, _)) = value.char_indices().nth(EXCEL_CELL_CHARS) {
                            cuts.push(Cut {
                                sheet: title.clone(),
                                cell: format!("{}{row_number}", ooxml::column_name(column + 1)),
                                text: value.clone(),
                            });
                            value.truncate(offset);
                        }
                        Ok(value)
                    }).collect::<Result<Vec<_>, GoatError>>()?;
                    rows.push(Some(cells));
                }
                rows.push(None);
            }
            sheets.push(ooxml::Sheet {
                title,
                rows,
                literal: false,
            });
        }
    }
    let count = sheets.len();
    if sheets.is_empty() {
        sheets.push(ooxml::Sheet {
            title: "empty".into(),
            rows: Vec::new(),
            literal: false,
        });
    }
    if !cuts.is_empty() {
        sheets.push(full_text(&cuts));
    }
    write(ctx, &out, &ooxml::xlsx(&sheets))?;
    let mut result = receipt("convert-xlsx", &src, &[out]);
    result.insert("sheets".into(), count.into());
    if !cuts.is_empty() {
        let warnings: Vec<String> = cuts
            .iter()
            .map(|cut| {
                format!(
                    "{}!{} holds {} characters, more than the {EXCEL_CELL_CHARS} an Excel cell holds: the cell keeps the first {EXCEL_CELL_CHARS}, and the sheet \"{FULL_TEXT_SHEET}\" holds all of it.",
                    cut.sheet,
                    cut.cell,
                    cut.text.chars().count()
                )
            })
            .collect();
        result.insert("warnings".into(), serde_json::json!(warnings));
    }
    Ok(result)
}

/// The [`FULL_TEXT_SHEET`]: a header row, then one row for each part of each cut cell, in
/// order, every value kept as written.
fn full_text(cuts: &[Cut]) -> ooxml::Sheet {
    let mut rows = vec![Some(
        ["sheet", "cell", "characters", "part", "text"]
            .map(str::to_owned)
            .to_vec(),
    )];
    for cut in cuts {
        let characters = cut.text.chars().count();
        let mut parts = Vec::new();
        let mut rest = cut.text.as_str();
        while !rest.is_empty() {
            let end = rest
                .char_indices()
                .nth(EXCEL_CELL_CHARS)
                .map_or(rest.len(), |(offset, _)| offset);
            parts.push(&rest[..end]);
            rest = &rest[end..];
        }
        let total = parts.len();
        for (number, part) in parts.into_iter().enumerate() {
            rows.push(Some(vec![
                cut.sheet.clone(),
                cut.cell.clone(),
                characters.to_string(),
                format!("{} of {total}", number + 1),
                part.to_owned(),
            ]));
        }
    }
    ooxml::Sheet {
        title: FULL_TEXT_SHEET.to_owned(),
        rows,
        literal: true,
    }
}

pub(crate) fn docx(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "docx")?;
    let doc = open(&src)?;
    let budget = pdf_render::Budget::of_available_memory();
    let pages: Vec<usize> = (0..doc.page_count().map_err(EditError::from)?).collect();
    let pages = map_open(
        &pages,
        &ctx.pool()?,
        || TextReader::new(&doc),
        |reader, index| crate::word::page(reader, &budget, index),
    )?;
    write(ctx, &out, &ooxml::docx(&pages))?;
    Ok(receipt("convert-docx", &src, &[out]))
}

pub(crate) fn markdown(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = optional::<String>(matches, "output")?
        .map(|_| output(matches, &src, "from-pdf", "md"))
        .transpose()?;
    let doc = open(&src)?;
    let count = doc.page_count().map_err(EditError::from)?;
    let pages = match optional::<String>(matches, "pages")? {
        Some(spec) => parse_pages(spec, count)?,
        None => (0..count).collect(),
    };
    let read = |reader: &TextReader<&Document>, index: usize| {
        Ok(markdown::Page {
            number: index + 1,
            layout: crate::word::layout(reader, index, true)?,
        })
    };
    let pages = map_open(&pages, &ctx.pool()?, || TextReader::new(&doc), read)?;
    let written = markdown::write(&pages);
    let mut result = receipt("convert-markdown", &src, out.as_slice());
    result.insert("page_count".into(), count.into());
    result.insert("repeated_lines_left_out".into(), written.repeated.into());
    result.insert("pages_without_text".into(), written.empty.into());
    match &out {
        Some(out) => write(ctx, out, written.text.as_bytes())?,
        None => {
            result.insert("markdown".into(), written.text.into());
        }
    }
    Ok(result)
}

pub(crate) fn pptx(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "pptx")?;
    let dpi = *required::<i64>(matches, "dpi")?;
    let doc = open(&src)?;
    let options = pdf_render::RenderOptions {
        dpi: dpi as f64,
        alpha: false,
        annotations: true,
    };
    let budget = pdf_render::Budget::of_available_memory();
    let slides = every_page(&doc, ctx, |interpreter, index| {
        let page = doc.page(index).map_err(EditError::from)?;
        let bounds = pdf_interp::page_bounds(&page);
        let _reservation = budget.reserve_page(&page, options.dpi);
        let pixmap = pdf_render::render_page(&doc, interpreter, &page, &options)
            .map_err(|e| GoatError::message(e.to_string()))?;
        let png = pdf_codec::encode_png(
            pixmap.data(),
            pixmap.width(),
            pixmap.height(),
            pdf_codec::PngColor::Rgba,
            Some((dpi as f64, dpi as f64)),
        )
        .map_err(|e| GoatError::message(e.to_string()))?;
        Ok(ooxml::Slide {
            width_emu: (bounds.width() / 72.0 * 914400.0) as u64,
            height_emu: (bounds.height() / 72.0 * 914400.0) as u64,
            png,
        })
    })?;
    write(ctx, &out, &ooxml::pptx(&slides))?;
    let mut result = receipt("convert-pptx", &src, &[out]);
    result.insert("slides".into(), slides.len().into());
    Ok(result)
}

fn page_index(matches: &ArgMatches, doc: &Document) -> Result<usize, GoatError> {
    selected_page(
        *required::<i64>(matches, "page")?,
        doc.page_count().map_err(EditError::from)?,
    )
}

/// `--pages` in the order given without repeats, else the one `--page`.
fn page_list(matches: &ArgMatches, doc: &Document) -> Result<Vec<usize>, GoatError> {
    let Some(spec) = optional::<String>(matches, "pages")? else {
        return Ok(vec![page_index(matches, doc)?]);
    };
    let mut seen = HashSet::new();
    Ok(
        parse_pages(spec, doc.page_count().map_err(EditError::from)?)?
            .into_iter()
            .filter(|index| seen.insert(*index))
            .collect(),
    )
}

/// `--rect` as a normalized rectangle.
fn rect_arg(matches: &ArgMatches) -> Result<Rect, GoatError> {
    let values = parse_rect(required::<String>(matches, "rect")?)?;
    let &[x0, y0, x1, y1] = values.as_slice() else {
        return Err(GoatError::value_error("Rect: bad seq len"));
    };
    Ok(Rect::new(x0, y0, x1, y1).normalized())
}

/// A `search`-frame box rounded to 0.1 pt, as `search` reports rectangles.
fn frame_box(rect: Rect) -> Value {
    let round = |v: f64| format!("{v:.1}").parse::<f64>().unwrap_or(v);
    serde_json::json!([
        round(rect.x0),
        round(rect.y0),
        round(rect.x1),
        round(rect.y1)
    ])
}

/// add-text `--color`: `#rrggbb` as `parse_color` reads it, otherwise every comma-separated
/// number. `parse_color` keeps three numbers, which would read a CMYK colour as RGB.
fn text_color(spec: Option<&str>) -> Result<Option<Vec<f64>>, GoatError> {
    match spec {
        Some(spec) if !spec.is_empty() && !spec.trim_start().starts_with('#') => spec
            .split(',')
            .map(parse_float)
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        spec => parse_color(spec),
    }
}

/// `page` and `bbox` of the first placement, and every placement.
fn insert_placements(result: &mut Map<String, Value>, placements: &[(usize, Rect)]) {
    if let Some(&(index, bbox)) = placements.first() {
        result.insert("page".into(), (index + 1).into());
        result.insert("bbox".into(), frame_box(bbox));
    }
    result.insert(
        "placements".into(),
        placements
            .iter()
            .map(|&(index, bbox)| serde_json::json!({"page": index + 1, "bbox": frame_box(bbox)}))
            .collect(),
    );
}

pub(crate) fn add_text(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "edited", "pdf")?;
    let anchor = if matches.get_flag("fit") {
        place::Anchor::Fit {
            rect: rect_arg(matches)?,
            capped: matches.value_source("size") == Some(ValueSource::CommandLine),
        }
    } else {
        let (x, y) = parse_point(required::<String>(matches, "at")?)?;
        place::Anchor::At {
            point: Point::new(x, y),
            width: optional::<f64>(matches, "width")?.copied(),
        }
    };
    let align = match required::<String>(matches, "align")?.as_str() {
        "center" => place::Align::Center,
        "right" => place::Align::Right,
        _ => place::Align::Left,
    };
    let color = text_color(optional::<String>(matches, "color")?.map(String::as_str))?;
    let mut doc = open(&src)?;
    let pages = page_list(matches, &doc)?;
    let drawn = place::add_text(
        &mut doc,
        &pages,
        &place::Text {
            text: required::<String>(matches, "text")?,
            anchor,
            font: required::<String>(matches, "font")?,
            face: optional::<String>(matches, "face")?.map(String::as_str),
            size: *required::<f64>(matches, "size")?,
            color: color.as_deref().unwrap_or(&[0.0]),
            align,
            rotate: *required::<f64>(matches, "rotate")?,
            opacity: *required::<f64>(matches, "opacity")?,
        },
    )?;
    save(ctx, &doc, &out)?;
    let mut result = receipt("edit-add-text", &src, &[out]);
    insert_placements(&mut result, &drawn.placements);
    result.insert("font".into(), drawn.font.into());
    result.insert(
        "size".into(),
        format!("{:.2}", drawn.size)
            .parse::<f64>()
            .unwrap_or(drawn.size)
            .into(),
    );
    Ok(result)
}

pub(crate) fn add_image(matches: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let image = resolve(required::<String>(matches, "image")?)?;
    let out = output(matches, &src, "edited", "pdf")?;
    let picture = place::Picture {
        rect: rect_arg(matches)?,
        rotate: *required::<f64>(matches, "rotate")?,
        opacity: *required::<f64>(matches, "opacity")?,
        stretch: matches.get_flag("stretch"),
    };
    let data = pdf_host::file::read(&image).map_err(|e| GoatError::os(&e, &image))?;
    let mut doc = open(&src)?;
    let pages = page_list(matches, &doc)?;
    let placements = place::add_image(&mut doc, &pages, &data, &picture)?;
    save(ctx, &doc, &out)?;
    let mut result = receipt("edit-add-image", &src, &[out]);
    result.insert(
        "inputs".into(),
        serde_json::json!([src.to_string_lossy(), image.to_string_lossy()]),
    );
    insert_placements(&mut result, &placements);
    Ok(result)
}
