use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use clap::parser::ValueSource;
use goat_common::args::{optional, required};
use goat_common::parse::{parse_color, parse_pages, parse_point, parse_rect, selected_page};
use goat_common::paths::{default_out, ensure_parent, out_dir, resolve};
use goat_common::py::parse_float;
use goat_common::{Ctx, GoatError};
use pdf_core::{Document, Point, Rect, SaveOptions};
use pdf_forms::WidgetType;
use pdf_text::{Block, TextFlags};
use serde_json::{Map, Value};

use crate::{EditError, edit_text, ooxml, place, plumber, pyfmt, redact};

fn source(matches: &ArgMatches) -> Result<PathBuf, GoatError> {
    resolve(required::<String>(matches, "file")?)
}

fn output(matches: &ArgMatches, src: &Path, suffix: &str, ext: &str) -> Result<PathBuf, GoatError> {
    let fallback;
    let path = match optional::<String>(matches, "output")?.filter(|s| !s.is_empty()) {
        Some(path) => path.as_str(),
        None => {
            fallback = default_out(&src.to_string_lossy(), suffix, ext)?;
            &fallback
        }
    };
    ensure_parent(path)
}

fn open(src: &Path) -> Result<Document, GoatError> {
    let doc = Document::open(src).map_err(EditError::from)?;
    if doc.needs_password() {
        return Err(GoatError::value_error("document closed or encrypted"));
    }
    Ok(doc)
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

fn write(path: &Path, data: &[u8]) -> Result<(), GoatError> {
    fs::write(path, data).map_err(|e| GoatError::os(&e, path))
}

fn save(doc: &Document, path: &Path) -> Result<(), GoatError> {
    doc.save(
        path,
        &SaveOptions {
            compress_streams: true,
            object_streams: true,
            garbage_collect: true,
            ..SaveOptions::default()
        },
    )
    .map_err(EditError::from)?;
    Ok(())
}

pub(crate) fn redact(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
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
    let mut hits = vec![Vec::new(); page_count];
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
            hits[index].push(Rect::new(x0, y0, x1, y1));
        }
    } else if let Some(pattern) = &pattern {
        for (index, rects) in hits.iter_mut().enumerate() {
            *rects = pdf_text::page_hits(&pdf_text::page_words(&doc, index)?, pattern)?;
        }
    }
    let mut widgets = Vec::new();
    let mut names = HashSet::new();
    for (index, rects) in hits.iter().enumerate() {
        let page = doc.page(index).map_err(EditError::from)?;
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
                dict.get_array(b"Rect")
                    .and_then(Rect::from_array)
                    .is_some_and(|area| {
                        redact::touches(
                            area.transform(&pdf_interp::unrotated_transform(&page)),
                            rects,
                        )
                    })
            };
            if selected {
                names.insert(name.clone());
            }
            widgets.push((widget, name));
        }
    }
    let fields = widgets
        .iter()
        .filter(|(_, name)| names.contains(name))
        .count();
    let mut selected_fields: Vec<_> = names.iter().cloned().collect();
    selected_fields.sort();
    let count: usize = hits.iter().map(Vec::len).sum();
    let mut result = receipt("redact", &src, &[]);
    if let Some(find) = find {
        result.insert("pattern".into(), find.clone().into());
    }
    result.insert("source_sha256".into(), digest.into());
    result.insert("dry_run".into(), matches.get_flag("dry_run").into());
    result.insert("redactions".into(), count.into());
    result.insert("field_redactions".into(), fields.into());
    result.insert("fields".into(), serde_json::json!(selected_fields));
    result.insert(
        "regions".into(),
        hits.iter()
            .enumerate()
            .flat_map(|(index, rects)| {
                rects.iter().map(
                    move |r| serde_json::json!({"page":index + 1,"rect":[r.x0,r.y0,r.x1,r.y1]}),
                )
            })
            .collect(),
    );
    let shared = (!names.is_empty())
        .then_some("A selected field is cleared in every widget sharing its full name.");
    result.insert("warnings".into(), shared.into_iter().chain([
        "This is region removal, not document sanitization. Unselected content, metadata, bookmarks and attachments need separate review."
    ]).collect());
    if matches.get_flag("dry_run") {
        return Ok(result);
    }
    let mut cleared = HashSet::new();
    for (widget, name) in widgets {
        if names.contains(&name) && cleared.insert(name) {
            pdf_forms::clear_field_value(&mut doc, widget)?;
        }
    }
    if count > 0 {
        redact::materialize_resources(&mut doc)?;
    }
    for (index, rects) in hits.iter().enumerate() {
        if !rects.is_empty() {
            redact::apply(&mut doc, index, rects, [0.0; 3])?;
        }
    }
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
    let out = output(matches, &src, "redacted", "pdf")?;
    goat_common::paths::write_new(&out, reopened.source_bytes())?;
    result.insert("outputs".into(), serde_json::json!([out.to_string_lossy()]));
    Ok(result)
}

pub(crate) fn edit_text(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "edited", "pdf")?;
    let find = required::<String>(matches, "find")?;
    let replace = required::<String>(matches, "replace")?;
    let mut doc = open(&src)?;
    let mut count = 0;
    for index in 0..doc.page_count().map_err(EditError::from)? {
        let text = pdf_text::extract_page(&doc, index, TextFlags::DICT)?;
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
        if !edits.is_empty() {
            let rects = edits.iter().map(|edit| edit.rect).collect::<Vec<_>>();
            if count == 0 {
                redact::materialize_resources(&mut doc)?;
            }
            redact::apply(&mut doc, index, &rects, [1.0; 3])?;
            for edit in &edits {
                edit_text::insert(&mut doc, index, edit)?;
            }
            count += edits.len();
        }
    }
    save(&doc, &out)?;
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

pub(crate) fn tables(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let dir = out_dir(
        optional::<String>(matches, "outdir")?.map(String::as_str),
        &src.to_string_lossy(),
        "tables",
    )?;
    let doc = open(&src)?;
    let mut outputs = Vec::new();
    for index in 0..doc.page_count().map_err(EditError::from)? {
        let page = doc.page(index).map_err(EditError::from)?;
        for (table_index, table) in plumber::plumber_page(&doc, &page)?
            .extract_tables()
            .iter()
            .enumerate()
        {
            let path = dir.join(format!("p{}_t{}.csv", index + 1, table_index + 1));
            let mut csv = String::new();
            for row in table {
                let fields = row.iter().map(Option::as_deref).collect::<Vec<_>>();
                csv.push_str(&pyfmt::csv_row(&fields));
            }
            write(&path, csv.as_bytes())?;
            outputs.push(path);
        }
    }
    let mut result = receipt("convert-tables", &src, &outputs);
    result.insert("tables".into(), outputs.len().into());
    Ok(result)
}

pub(crate) fn xlsx(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "xlsx")?;
    let doc = open(&src)?;
    let mut sheets = Vec::new();
    for index in 0..doc.page_count().map_err(EditError::from)? {
        let page = doc.page(index).map_err(EditError::from)?;
        let tables = plumber::plumber_page(&doc, &page)?.extract_tables();
        if !tables.is_empty() {
            let mut rows = Vec::new();
            for table in tables {
                for row in table {
                    let cells = row.into_iter().map(|cell| {
                        let mut value = cell.unwrap_or_default();
                        if let Some((offset, _)) = value.char_indices().nth(32767) { value.truncate(offset); }
                        if value.chars().any(|c| matches!(c, '\u{0}'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}')) {
                            return Err(GoatError::exception("IllegalCharacterError", format!("{value} cannot be used in worksheets.")));
                        }
                        Ok(value)
                    }).collect::<Result<Vec<_>, GoatError>>()?;
                    rows.push(Some(cells));
                }
                rows.push(None);
            }
            sheets.push((format!("page{}", index + 1), rows));
        }
    }
    let count = sheets.len();
    if sheets.is_empty() {
        sheets.push(("empty".into(), Vec::new()));
    }
    write(&out, &ooxml::xlsx(&sheets))?;
    let mut result = receipt("convert-xlsx", &src, &[out]);
    result.insert("sheets".into(), count.into());
    Ok(result)
}

pub(crate) fn docx(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "docx")?;
    let doc = open(&src)?;
    let mut pages = Vec::new();
    for index in 0..doc.page_count().map_err(EditError::from)? {
        pages.push(crate::word::page(&doc, index)?);
    }
    write(&out, &ooxml::docx(&pages))?;
    Ok(receipt("convert-docx", &src, &[out]))
}

pub(crate) fn pptx(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let out = output(matches, &src, "from-pdf", "pptx")?;
    let dpi = *required::<i64>(matches, "dpi")?;
    let doc = open(&src)?;
    let mut slides = Vec::new();
    for index in 0..doc.page_count().map_err(EditError::from)? {
        let page = doc.page(index).map_err(EditError::from)?;
        let bounds = pdf_interp::page_bounds(&page);
        let pixmap = pdf_render::render_page(
            &doc,
            &page,
            &pdf_render::RenderOptions {
                dpi: dpi as f64,
                alpha: false,
                annotations: true,
            },
        )
        .map_err(|e| GoatError::message(e.to_string()))?;
        let png = pdf_codec::encode_png(
            pixmap.data(),
            pixmap.width(),
            pixmap.height(),
            pdf_codec::PngColor::Rgba,
            Some((dpi as f64, dpi as f64)),
        )
        .map_err(|e| GoatError::message(e.to_string()))?;
        slides.push(ooxml::Slide {
            width_emu: (bounds.width() / 72.0 * 914400.0) as u64,
            height_emu: (bounds.height() / 72.0 * 914400.0) as u64,
            png,
        });
    }
    write(&out, &ooxml::pptx(&slides))?;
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

pub(crate) fn add_text(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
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
    save(&doc, &out)?;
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

pub(crate) fn add_image(matches: &ArgMatches, _ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let src = source(matches)?;
    let image = resolve(required::<String>(matches, "image")?)?;
    let out = output(matches, &src, "edited", "pdf")?;
    let picture = place::Picture {
        rect: rect_arg(matches)?,
        rotate: *required::<f64>(matches, "rotate")?,
        opacity: *required::<f64>(matches, "opacity")?,
        stretch: matches.get_flag("stretch"),
    };
    let data = fs::read(&image).map_err(|e| GoatError::os(&e, &image))?;
    let mut doc = open(&src)?;
    let pages = page_list(matches, &doc)?;
    let placements = place::add_image(&mut doc, &pages, &data, &picture)?;
    save(&doc, &out)?;
    let mut result = receipt("edit-add-image", &src, &[out]);
    result.insert(
        "inputs".into(),
        serde_json::json!([src.to_string_lossy(), image.to_string_lossy()]),
    );
    insert_placements(&mut result, &placements);
    Ok(result)
}
