use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use clap::parser::ValueSource;
use clap::{Arg, ArgAction, ArgMatches, Command};
use goat_common::args::{int_value, many, optional, required};
use goat_common::parse::{page_indices, parse_rect};
use goat_common::paths;
use goat_common::pool::{PageTask, PoolTuning, map_open, map_pages};
use goat_common::{Ctx, GoatError, Registry, Verb};
use pdf_core::{Document, Rect};
use pdf_interp::{Interpreter, page_transform, unrotated_transform};
use pdf_raster::Pixmap;
use serde_json::{Map, Value, json};

use crate::budget::{BYTES_PER_PIXEL, Budget};
use crate::{RenderOptions, area_size, render_area};

pub(crate) fn register(registry: &mut Registry) {
    registry.command(Verb::new(
        Command::new("render")
            .about("render pages to images")
            .arg(Arg::new("file").required(true))
            .arg(Arg::new("pages").long("pages").help("default: all pages"))
            .arg(
                Arg::new("dpi")
                    .long("dpi")
                    .value_parser(int_value)
                    .default_value("150"),
            )
            .arg(
                Arg::new("format")
                    .long("format")
                    .value_parser(["png", "jpg", "ppm"])
                    .default_value("png"),
            )
            .arg(
                Arg::new("clip")
                    .long("clip")
                    .help("render only x0,y0,x1,y1 in PDF points"),
            )
            .arg(Arg::new("outdir").short('o').long("outdir"))
            .arg(
                Arg::new("sheet")
                    .long("sheet")
                    .value_parser(int_value)
                    .conflicts_with_all(["clip", "mark"])
                    .help("put the pages in one image, this many across, each under its number"),
            )
            .arg(
                Arg::new("mark")
                    .long("mark")
                    .action(ArgAction::Append)
                    .help("outline x0,y0,x1,y1 in the frame search reports; repeat for more"),
            ),
        render,
    ));
    registry.family_verb(
        "compare",
        Verb::new(
            Command::new("visual")
                .about("pixel diff")
                .arg(Arg::new("file").required(true))
                .arg(Arg::new("other").required(true))
                .arg(
                    Arg::new("dpi")
                        .long("dpi")
                        .value_parser(int_value)
                        .default_value("100"),
                )
                .arg(Arg::new("outdir").short('o').long("outdir")),
            visual,
        ),
    );
}

fn error(value: impl std::fmt::Display) -> GoatError {
    GoatError::message(value.to_string())
}

/// An open document as one thread renders it.
struct RenderDoc {
    doc: Arc<Document>,
    interpreter: Interpreter,
}

impl RenderDoc {
    fn open(path: &Path) -> Result<Self, GoatError> {
        let doc = Document::open(path).map_err(error)?;
        if doc.needs_password() {
            return Err(GoatError::value_error("document closed or encrypted"));
        }
        Ok(Self::over(Arc::new(doc)))
    }

    fn over(doc: Arc<Document>) -> Self {
        Self {
            doc,
            interpreter: Interpreter::new(),
        }
    }

    /// The width and height in pixels of page `index` at `dpi`, cut to `clip`.
    fn size(&self, index: usize, dpi: f64, clip: Option<Rect>) -> Result<(u64, u64), GoatError> {
        let page = self.doc.page(index).map_err(error)?;
        Ok(area_size(&page, dpi, clip))
    }

    /// Page `index` at `dpi`, cut to `clip` (points on the page as displayed), with each
    /// of `marks` outlined where it shows. Marks are in the frame `search` reports.
    fn page(
        &self,
        index: usize,
        dpi: f64,
        clip: Option<Rect>,
        marks: &[Rect],
    ) -> Result<Pixmap, GoatError> {
        let page = self.doc.page(index).map_err(error)?;
        let (mut pixmap, to_pixels) = render_area(
            &self.doc,
            &self.interpreter,
            &page,
            &RenderOptions {
                dpi,
                ..RenderOptions::default()
            },
            clip,
            true,
        )
        .map_err(error)?;
        // The search frame ignores /Rotate; the pixmap shows the page as displayed.
        let to_pixels = unrotated_transform(&page)
            .invert()
            .ok_or_else(|| GoatError::message("page has a singular transform"))?
            .concat(&page_transform(&page))
            .concat(&to_pixels);
        let width = (dpi / 72.0 * 1.5).round().max(2.0) as i64;
        for mark in marks {
            outline(&mut pixmap, mark.transform(&to_pixels), width);
        }
        Ok(pixmap)
    }
}

struct RenderTask {
    doc: Arc<Document>,
    directory: PathBuf,
    stem: String,
    format: String,
    dpi: f64,
    clip: Option<Rect>,
    marks: Vec<Rect>,
    budget: Budget,
    /// Where writes record their temporary files.
    ctx: Ctx,
}

impl PageTask for RenderTask {
    type Doc = RenderDoc;
    type Value = String;

    fn open(&self) -> Result<Self::Doc, GoatError> {
        Ok(RenderDoc::over(Arc::clone(&self.doc)))
    }

    fn page(&self, doc: &mut Self::Doc, index: usize) -> Result<Self::Value, GoatError> {
        let (width, height) = doc.size(index, self.dpi, self.clip)?;
        let _reservation = self
            .budget
            .reserve(width.saturating_mul(height).saturating_mul(BYTES_PER_PIXEL));
        let pixmap = doc.page(index, self.dpi, self.clip, &self.marks)?;
        let output =
            self.directory
                .join(format!("{}_p{:03}.{}", self.stem, index + 1, self.format));
        save_image(&self.ctx, &output, pixmap, &self.format, self.dpi)?;
        Ok(output.to_string_lossy().into_owned())
    }
}

fn save_image(
    ctx: &Ctx,
    path: &Path,
    pixmap: Pixmap,
    format: &str,
    dpi: f64,
) -> Result<(), GoatError> {
    let rgb = pixmap.to_rgb8([255; 3]);
    let size = (pixmap.width(), pixmap.height());
    drop(pixmap);
    save_rgb(ctx, path, &rgb, size, format, dpi)
}

fn encode_rgb(
    rgb: &[u8],
    (width, height): (u32, u32),
    format: &str,
    dpi: f64,
) -> Result<Vec<u8>, GoatError> {
    match format {
        "png" => pdf_codec::encode_png(
            rgb,
            width,
            height,
            pdf_codec::PngColor::Rgb,
            Some((dpi, dpi)),
        )
        .map_err(error),
        "jpg" => pdf_codec::encode_jpeg(
            rgb,
            width,
            height,
            pdf_codec::JpegColor::Rgb,
            88,
            Some((dpi, dpi)),
        )
        .map_err(error),
        "ppm" => {
            let mut bytes = format!("P6\n{} {}\n255\n", width, height).into_bytes();
            bytes.extend_from_slice(rgb);
            Ok(bytes)
        }
        _ => Err(GoatError::value_error("unsupported image format")),
    }
}

fn save_rgb(
    ctx: &Ctx,
    path: &Path,
    rgb: &[u8],
    size: (u32, u32),
    format: &str,
    dpi: f64,
) -> Result<(), GoatError> {
    let data = encode_rgb(rgb, size, format, dpi)?;
    save_bytes(ctx, path, &data)
}

/// One encoded image returned directly from memory (no disk write/read round-trip).
pub struct MemoryImage {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
}

/// Result of an in-process memory render (single page, multi-page batch, or contact sheet).
pub struct InMemoryRender {
    pub metadata: Map<String, Value>,
    pub images: Vec<MemoryImage>,
}

/// Renders pages or a contact sheet from an already-open `Arc<Document>` directly into
/// memory-encoded PNG/JPEG bytes, using the parallel page pool for multi-page requests.
#[allow(clippy::too_many_arguments)]
pub fn render_in_memory(
    doc: Arc<Document>,
    source: &Path,
    pages_spec: Option<&str>,
    dpi: Option<i64>,
    format: &str,
    clip_spec: Option<&str>,
    mark_specs: &[String],
    sheet_cols: Option<i64>,
    tuning: &PoolTuning,
) -> Result<InMemoryRender, GoatError> {
    if format != "png" && format != "jpg" {
        return Err(GoatError::value_error("format must be 'png' or 'jpg'"));
    }
    let mime = if format == "jpg" {
        "image/jpeg"
    } else {
        "image/png"
    };
    let clip = clip_spec
        .map(|value| area(value, "--clip"))
        .transpose()?;
    let marks = mark_specs
        .iter()
        .map(|value| area(value, "--mark"))
        .collect::<Result<Vec<_>, _>>()?;
    if sheet_cols.is_some() && (clip.is_some() || !marks.is_empty()) {
        return Err(GoatError::message(
            "--sheet cannot be combined with --clip or --mark",
        ));
    }
    let indices = page_indices(pages_spec, doc.page_count().map_err(error)?)?;
    if let Some(clip) = clip {
        for &index in &indices {
            let page = doc.page(index).map_err(error)?;
            if pdf_interp::page_bounds(&page).intersect(&clip).is_empty() {
                return Err(GoatError::message(format!(
                    "--clip does not overlap page {}",
                    index + 1
                )));
            }
        }
    }
    let heavy = tuning.for_heavy();
    if let Some(columns) = sheet_cols {
        let columns = usize::try_from(columns)
            .ok()
            .filter(|&columns| columns > 0)
            .ok_or_else(|| GoatError::message("--sheet must be 1 or more pages across"))?;
        let dpi_val = dpi.unwrap_or(SHEET_DPI);
        let built = sheet(&doc, &indices, columns, dpi_val as f64, &heavy)?;
        let bytes = encode_rgb(&built.rgb, (built.width, built.height), format, dpi_val as f64)?;
        let metadata = Map::from_iter([
            ("verb".into(), json!("render")),
            ("inputs".into(), json!([source])),
            ("outputs".into(), json!([])),
            ("dpi".into(), json!(dpi_val)),
            ("format".into(), json!(format)),
            ("width".into(), json!(built.width)),
            ("height".into(), json!(built.height)),
            ("cells".into(), json!(built.cells)),
            ("marks".into(), json!([])),
            ("ok".into(), json!(true)),
        ]);
        return Ok(InMemoryRender {
            metadata,
            images: vec![MemoryImage {
                bytes,
                mime,
                width: built.width,
                height: built.height,
            }],
        });
    }

    let dpi_val = dpi.unwrap_or(96);
    let budget = Budget::of_available_memory();
    let doc_ref = Arc::clone(&doc);
    let marks_ref = &marks;
    let images = map_open(
        &indices,
        &heavy,
        || RenderDoc::over(Arc::clone(&doc_ref)),
        |reader, index| {
            let (width, height) = reader.size(index, dpi_val as f64, clip)?;
            let _reservation =
                budget.reserve(width.saturating_mul(height).saturating_mul(BYTES_PER_PIXEL));
            let pixmap = reader.page(index, dpi_val as f64, clip, marks_ref)?;
            let size = (pixmap.width(), pixmap.height());
            let rgb = pixmap.to_rgb8([255; 3]);
            drop(pixmap);
            let bytes = encode_rgb(&rgb, size, format, dpi_val as f64)?;
            Ok(MemoryImage {
                bytes,
                mime,
                width: size.0,
                height: size.1,
            })
        },
    )?;
    let marks_json: Vec<[f64; 4]> = marks.iter().map(|r| [r.x0, r.y0, r.x1, r.y1]).collect();
    let metadata = Map::from_iter([
        ("verb".into(), json!("render")),
        ("inputs".into(), json!([source])),
        ("outputs".into(), json!([])),
        ("pages".into(), json!(indices.iter().map(|i| i + 1).collect::<Vec<_>>())),
        ("dpi".into(), json!(dpi_val)),
        ("format".into(), json!(format)),
        ("clip".into(), json!(clip.map(|r| [r.x0, r.y0, r.x1, r.y1]))),
        ("marks".into(), json!(marks_json)),
        ("ok".into(), json!(true)),
    ]);
    Ok(InMemoryRender { metadata, images })
}

fn save_bytes(ctx: &Ctx, path: &Path, data: &[u8]) -> Result<(), GoatError> {
    paths::write_new(ctx, path, paths::Access::Default, data)
}

/// Opaque magenta, premultiplied.
const MARK: [u8; 4] = [255, 0, 255, 255];

/// Paints a ring `width` pixels wide just outside `area` (pixels), so whatever the area
/// holds stays visible. Parts off the image are dropped.
fn outline(pixmap: &mut Pixmap, area: Rect, width: i64) {
    let (x0, y0) = (area.x0.floor() as i64, area.y0.floor() as i64);
    let (x1, y1) = (area.x1.ceil() as i64, area.y1.ceil() as i64);
    for band in [
        [x0 - width, y0 - width, x1 + width, y0],
        [x0 - width, y1, x1 + width, y1 + width],
        [x0 - width, y0, x0, y1],
        [x1, y0, x1 + width, y1],
    ] {
        paint(pixmap, band);
    }
}

/// Fills pixels `[left, top, right, bottom)` that fall on the image with [`MARK`].
fn paint(pixmap: &mut Pixmap, [left, top, right, bottom]: [i64; 4]) {
    let (width, height) = (i64::from(pixmap.width()), i64::from(pixmap.height()));
    let (left, right) = (
        left.clamp(0, width) as usize,
        right.clamp(0, width) as usize,
    );
    let (top, bottom) = (
        top.clamp(0, height) as usize,
        bottom.clamp(0, height) as usize,
    );
    let stride = pixmap.stride();
    let data = pixmap.data_mut();
    for row in top..bottom {
        let start = row * stride;
        for pixel in data[start + left * 4..start + right * 4]
            .as_chunks_mut::<4>()
            .0
        {
            *pixel = MARK;
        }
    }
}

/// An `x0,y0,x1,y1` option value as a rectangle with positive area.
fn area(value: &str, flag: &str) -> Result<Rect, GoatError> {
    let numbers = parse_rect(value)?;
    let [x0, y0, x1, y1] = numbers.as_slice() else {
        return Err(GoatError::value_error("Rect: bad seq len"));
    };
    let area = Rect::new(*x0, *y0, *x1, *y1).normalized();
    if area.is_empty() {
        return Err(GoatError::message(format!(
            "{flag} must have positive area"
        )));
    }
    Ok(area)
}

fn render(args: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let source = paths::resolve(required::<String>(args, "file")?)?;
    let mut doc = RenderDoc::open(&source)?;
    let dpi = *required::<i64>(args, "dpi")?;
    let format = required::<String>(args, "format")?;
    let clip = optional::<String>(args, "clip")?
        .map(|value| area(value, "--clip"))
        .transpose()?;
    let marks = many::<String>(args, "mark")?
        .into_iter()
        .map(|value| area(value, "--mark"))
        .collect::<Result<Vec<_>, _>>()?;
    let indices = page_indices(
        optional::<String>(args, "pages")?.map(String::as_str),
        doc.doc.page_count().map_err(error)?,
    )?;
    if let Some(clip) = clip {
        for &index in &indices {
            let page = doc.doc.page(index).map_err(error)?;
            if pdf_interp::page_bounds(&page).intersect(&clip).is_empty() {
                return Err(GoatError::message(format!(
                    "--clip does not overlap page {}",
                    index + 1
                )));
            }
        }
    }
    let stem = paths::stem(&source.to_string_lossy()).to_owned();
    let directory = paths::out_dir(
        optional::<String>(args, "outdir")?.map(String::as_str),
        &source.to_string_lossy(),
        "render",
    )?;
    if let Some(columns) = optional::<i64>(args, "sheet")? {
        let columns = usize::try_from(*columns)
            .ok()
            .filter(|&columns| columns > 0)
            .ok_or_else(|| GoatError::message("--sheet must be 1 or more pages across"))?;
        // Pages side by side are for looking over, not reading: small unless asked otherwise.
        let dpi = match args.value_source("dpi") {
            Some(ValueSource::CommandLine) => dpi,
            _ => SHEET_DPI,
        };
        let sheet = sheet(&doc.doc, &indices, columns, dpi as f64, &ctx.pool()?.for_heavy())?;
        let output = directory.join(format!("{stem}_sheet.{format}"));
        let (width, height) = (sheet.width, sheet.height);
        save_rgb(
            ctx,
            &output,
            &sheet.rgb,
            (width, height),
            format,
            dpi as f64,
        )?;
        return Ok(Map::from_iter([
            ("verb".into(), json!("render")),
            ("inputs".into(), json!([source])),
            ("outputs".into(), json!([output])),
            ("dpi".into(), json!(dpi)),
            ("format".into(), json!(format)),
            ("width".into(), json!(width)),
            ("height".into(), json!(height)),
            ("cells".into(), json!(sheet.cells)),
        ]));
    }
    let task = RenderTask {
        doc: Arc::clone(&doc.doc),
        directory,
        stem,
        format: format.clone(),
        dpi: dpi as f64,
        clip,
        marks,
        budget: Budget::of_available_memory(),
        ctx: ctx.clone(),
    };
    let outputs = map_pages(&task, &mut doc, &indices, &ctx.pool()?.for_heavy())?;
    let marks: Vec<[f64; 4]> = task
        .marks
        .iter()
        .map(|r| [r.x0, r.y0, r.x1, r.y1])
        .collect();
    Ok(Map::from_iter([
        ("verb".into(), json!("render")),
        ("inputs".into(), json!([source])),
        ("outputs".into(), json!(outputs)),
        ("dpi".into(), json!(dpi)),
        ("format".into(), json!(format)),
        ("clip".into(), json!(clip.map(|r| [r.x0, r.y0, r.x1, r.y1]))),
        ("marks".into(), json!(marks)),
    ]))
}

/// The resolution of a sheet's pages when `--dpi` is not given: a Letter page comes 425 pixels
/// wide, with headings and layout clear.
const SHEET_DPI: i64 = 50;
/// The pixels between a sheet's cells and around them, and the gray they are.
const GAP: usize = 8;
const GROUND: u8 = 160;
/// The digits page numbers are drawn with, three columns by five rows, top row first.
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];
/// Pixels to a dot of a digit, and the height of the strip a page's number stands in.
const DOT: usize = 3;
const LABEL: usize = 5 * DOT + 6;

/// Pages side by side in one image.
struct Sheet {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
    /// Each page's number and its rectangle in pixels.
    cells: Vec<Value>,
}

/// `pages` in rows of `columns`, each under its number.
fn sheet(
    doc: &Arc<Document>,
    pages: &[usize],
    columns: usize,
    dpi: f64,
    tuning: &PoolTuning,
) -> Result<Sheet, GoatError> {
    let sizes = RenderDoc::over(Arc::clone(doc));
    let sizes: Vec<(usize, usize)> = pages
        .iter()
        .map(|&index| {
            let (width, height) = sizes.size(index, dpi, None)?;
            Ok((width as usize, height as usize))
        })
        .collect::<Result<_, GoatError>>()?;
    let columns = columns.min(pages.len()).max(1);
    let column = sizes.iter().map(|&(width, _)| width).max().unwrap_or(0);
    let width = GAP + columns * (column + GAP);
    let mut tops = Vec::with_capacity(pages.len());
    let mut height = GAP;
    for row in sizes.chunks(columns) {
        tops.extend(row.iter().map(|_| height));
        height += row.iter().map(|&(_, height)| height).max().unwrap_or(0) + LABEL + GAP;
    }
    // The sheet, and its rows filtered and packed as it is written.
    pdf_host::memory::check_items(width as u64 * 3 * 3, height as u64)
        .map_err(|shortfall| GoatError::message(format!("a {width}x{height} sheet {shortfall}")))?;
    let mut rgb = vec![GROUND; width * height * 3];
    let mut cells = Vec::with_capacity(pages.len());
    for (at, ((&index, &size), &top)) in pages.iter().zip(&sizes).zip(&tops).enumerate() {
        let left = GAP + at % columns * (column + GAP);
        label(&mut rgb, width, left, top, index + 1);
        let top = top + LABEL;
        cells.push([left, top, left + size.0, top + size.1]);
    }
    let sheet = Mutex::new(rgb);
    let budget = Budget::of_available_memory();
    let places: Vec<usize> = (0..pages.len()).collect();
    let draw = |reader: &RenderDoc, place: usize| {
        let (page_width, page_height) = sizes[place];
        let _reservation = budget.reserve((page_width * page_height * 7) as u64);
        let pixmap = reader.page(pages[place], dpi, None, &[])?;
        let (row, pixels) = (pixmap.width() as usize * 3, pixmap.to_rgb8([255; 3]));
        let ([left, top, ..], bytes) = (cells[place], row.min(page_width * 3));
        let mut rgb = sheet.lock().unwrap_or_else(PoisonError::into_inner);
        for (y, line) in pixels
            .chunks_exact(row.max(1))
            .take(page_height)
            .enumerate()
        {
            let start = ((top + y) * width + left) * 3;
            rgb[start..start + bytes].copy_from_slice(&line[..bytes]);
        }
        Ok(())
    };
    map_open(&places, tuning, || RenderDoc::over(Arc::clone(doc)), draw)?;
    let cells = pages
        .iter()
        .zip(&cells)
        .map(|(index, rect)| json!({"page": index + 1, "rect": rect}))
        .collect();
    let side = |length: usize| {
        u32::try_from(length).map_err(|_| GoatError::message("the sheet is too large for an image"))
    };
    Ok(Sheet {
        width: side(width)?,
        height: side(height)?,
        rgb: sheet.into_inner().unwrap_or_else(PoisonError::into_inner),
        cells,
    })
}

/// Draws `number` in black with its top left at `left`, `top` of an image `width` pixels wide.
/// Digits past the image's edge are left out.
fn label(rgb: &mut [u8], width: usize, left: usize, top: usize, number: usize) {
    for (place, digit) in number.to_string().bytes().enumerate() {
        let x = left + place * 4 * DOT;
        if x + 3 * DOT > width {
            break;
        }
        for (row, bits) in DIGITS[usize::from(digit - b'0')].iter().enumerate() {
            for column in (0..3).filter(|column| bits >> (2 - column) & 1 == 1) {
                for y in 0..DOT {
                    let start = ((top + row * DOT + y) * width + x + column * DOT) * 3;
                    rgb[start..start + DOT * 3].fill(0);
                }
            }
        }
    }
}

struct VisualTask {
    docs: (Arc<Document>, Arc<Document>),
    directory: PathBuf,
    dpi: f64,
    budget: Budget,
    ctx: Ctx,
}

impl PageTask for VisualTask {
    type Doc = (RenderDoc, RenderDoc);
    type Value = (String, Value);

    fn open(&self) -> Result<Self::Doc, GoatError> {
        Ok((
            RenderDoc::over(Arc::clone(&self.docs.0)),
            RenderDoc::over(Arc::clone(&self.docs.1)),
        ))
    }

    fn page(&self, doc: &mut Self::Doc, index: usize) -> Result<Self::Value, GoatError> {
        let (left_width, left_height) = doc.0.size(index, self.dpi, None)?;
        let (right_width, right_height) = doc.1.size(index, self.dpi, None)?;
        let _reservation = self.budget.reserve(visual_footprint(
            (left_width, left_height),
            (right_width, right_height),
        ));
        let left = doc.0.page(index, self.dpi, None, &[])?;
        let (width, height) = (left.width(), left.height());
        let mut difference = left.to_rgb8([255; 3]);
        drop(left);
        let right = doc.1.page(index, self.dpi, None, &[])?;
        let (right_width, right_height) = (right.width() as usize, right.height() as usize);
        let right_rgb = right.to_rgb8([255; 3]);
        drop(right);
        let right_rgb = resize_rgb(
            right_rgb,
            right_width,
            right_height,
            width as usize,
            height as usize,
        );
        let mut changed = 0u64;
        let mut bbox = [width, height, 0, 0];
        for (i, (a, b)) in difference
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(right_rgb.as_chunks::<3>().0)
            .enumerate()
        {
            for (a, b) in a.iter_mut().zip(b) {
                *a = a.abs_diff(*b);
            }
            let gray = (19595 * u32::from(a[0])
                + 38470 * u32::from(a[1])
                + 7471 * u32::from(a[2])
                + 32768)
                >> 16;
            changed += u64::from(gray != 0);
            if a.iter().any(|value| *value != 0) {
                let (x, y) = (i as u32 % width, i as u32 / width);
                bbox = [
                    bbox[0].min(x),
                    bbox[1].min(y),
                    bbox[2].max(x + 1),
                    bbox[3].max(y + 1),
                ];
            }
        }
        drop(right_rgb);
        let output = self.directory.join(format!("diff_p{}.png", index + 1));
        let png = pdf_codec::encode_png(&difference, width, height, pdf_codec::PngColor::Rgb, None)
            .map_err(error)?;
        save_bytes(&self.ctx, &output, &png)?;
        let ratio = (changed as f64 / (u64::from(width) * u64::from(height)) as f64 * 10000.0)
            .round_ties_even()
            / 10000.0;
        Ok((
            output.to_string_lossy().into_owned(),
            json!({
                "page": index + 1, "changed_ratio": ratio,
                "bbox": (bbox[2] != 0 && bbox[3] != 0).then_some(bbox),
            }),
        ))
    }
}

/// The most a comparison of a `left` and a `right` page (width, height in pixels) holds at
/// once: the left page renders and saves within [`BYTES_PER_PIXEL`], the right one renders
/// beside the left's RGB copy, and `resize_rgb` holds both RGB copies with its rows.
fn visual_footprint(left: (u64, u64), right: (u64, u64)) -> u64 {
    let rgb = |width: u64, height: u64| width.saturating_mul(height).saturating_mul(3);
    let rendering =
        |(width, height): (u64, u64)| width.saturating_mul(height).saturating_mul(BYTES_PER_PIXEL);
    let mut resizing = rgb(left.0, left.1).saturating_add(rgb(right.0, right.1));
    if left.0 != right.0 {
        resizing = resizing.saturating_add(rgb(left.0, right.1));
    }
    if left.1 != right.1 {
        resizing = resizing.saturating_add(rgb(left.0, left.1));
    }
    rendering(left)
        .max(rgb(left.0, left.1).saturating_add(rendering(right)))
        .max(resizing)
}

fn visual(args: &ArgMatches, ctx: &Ctx) -> Result<Map<String, Value>, GoatError> {
    let left = paths::resolve(required::<String>(args, "file")?)?;
    let right = paths::resolve(required::<String>(args, "other")?)?;
    let directory = paths::out_dir(
        optional::<String>(args, "outdir")?.map(String::as_str),
        &left.to_string_lossy(),
        "diff",
    )?;
    let docs = (RenderDoc::open(&left)?.doc, RenderDoc::open(&right)?.doc);
    let task = VisualTask {
        docs,
        directory,
        dpi: *required::<i64>(args, "dpi")? as f64,
        budget: Budget::of_available_memory(),
        ctx: ctx.clone(),
    };
    let mut docs = task.open()?;
    let count = docs
        .0
        .doc
        .page_count()
        .map_err(error)?
        .min(docs.1.doc.page_count().map_err(error)?);
    let indices: Vec<_> = (0..count).collect();
    let (outputs, pages): (Vec<_>, Vec<_>) =
        map_pages(&task, &mut docs, &indices, &ctx.pool()?.for_heavy())?
            .into_iter()
            .unzip();
    Ok(Map::from_iter([
        ("verb".into(), json!("compare-visual")),
        ("inputs".into(), json!([left, right])),
        ("outputs".into(), json!(outputs)),
        ("pages".into(), json!(pages)),
    ]))
}

// The visual comparison contract uses Pillow's default bicubic RGB resize:
// widened support when reducing, normalized 22-bit coefficients and rounding
// after each axis, rather than a bilinear point sample.
fn coefficients(input: usize, output: usize) -> Vec<(usize, Vec<i32>)> {
    let scale = input as f64 / output as f64;
    let filter_scale = scale.max(1.0);
    let support = filter_scale * 2.0;
    (0..output)
        .map(|x| {
            let center = (x as f64 + 0.5) * scale;
            let start = ((center - support + 0.5) as isize).clamp(0, input as isize) as usize;
            let end = ((center + support + 0.5) as isize).clamp(0, input as isize) as usize;
            let values: Vec<_> = (start..end)
                .map(|i| {
                    let x = ((i as f64 - center + 0.5) / filter_scale).abs();
                    if x < 1.0 {
                        ((1.5 * x - 2.5) * x) * x + 1.0
                    } else if x < 2.0 {
                        ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0
                    } else {
                        0.0
                    }
                })
                .collect();
            let total: f64 = values.iter().sum();
            (
                start,
                values
                    .into_iter()
                    .map(|v| (v / total * f64::from(1 << 22)).round() as i32)
                    .collect(),
            )
        })
        .collect()
}

fn resize_rgb(
    mut data: Vec<u8>,
    width: usize,
    height: usize,
    new_width: usize,
    new_height: usize,
) -> Vec<u8> {
    if width != new_width {
        let weights = coefficients(width, new_width);
        let mut out = vec![0; new_width * height * 3];
        for y in 0..height {
            for (x, (start, weights)) in weights.iter().enumerate() {
                for c in 0..3 {
                    let sum = weights
                        .iter()
                        .enumerate()
                        .fold(1i64 << 21, |sum, (i, &weight)| {
                            sum + i64::from(data[(y * width + start + i) * 3 + c])
                                * i64::from(weight)
                        });
                    out[(y * new_width + x) * 3 + c] = (sum >> 22).clamp(0, 255) as u8;
                }
            }
        }
        data = out;
    }
    if height != new_height {
        let weights = coefficients(height, new_height);
        let mut out = vec![0; new_width * new_height * 3];
        for (y, (start, weights)) in weights.iter().enumerate() {
            for x in 0..new_width {
                for c in 0..3 {
                    let sum = weights
                        .iter()
                        .enumerate()
                        .fold(1i64 << 21, |sum, (i, &weight)| {
                            sum + i64::from(data[((start + i) * new_width + x) * 3 + c])
                                * i64::from(weight)
                        });
                    out[(y * new_width + x) * 3 + c] = (sum >> 22).clamp(0, 255) as u8;
                }
            }
        }
        data = out;
    }
    data
}

#[cfg(test)]
mod tests {
    use pdf_core::{Dict, Document, Object, Rect, Stream};

    use std::sync::Arc;
    use std::time::Duration;

    use goat_common::Ctx;
    use goat_common::pool::{PoolTuning, map_pages};
    use pdf_core::SaveOptions;

    use super::{RenderDoc, RenderTask, resize_rgb, visual_footprint};
    use crate::budget::Budget;

    #[test]
    fn a_visual_comparison_reserves_its_peak_not_two_pages() {
        // Rendering the right page beside the left page's RGB copy: 3 + 11 bytes a pixel.
        assert_eq!(visual_footprint((100, 200), (100, 200)), 100 * 200 * 14);
        // A wide page against a tall one also holds the width pass of the resize.
        assert_eq!(
            visual_footprint((1000, 10), (10, 1000)),
            3 * (1000 * 10 + 10 * 1000 + 1000 * 1000 + 1000 * 10)
        );
    }

    /// A 40 pt square page turned `rotation` degrees whose content fills PDF x 8..20,
    /// y 4..24 black.
    fn square_page(rotation: i64) -> RenderDoc {
        let mut doc = Document::new();
        let page = doc
            .insert_blank_page(0, Rect::new(0.0, 0.0, 40.0, 40.0))
            .unwrap();
        let content = doc.add(Stream::new(Dict::new(), b"0 g 8 4 12 20 re f".to_vec()));
        let mut dict = doc.get(page).unwrap().as_dict().unwrap().clone();
        dict.insert("Contents", content);
        dict.insert("Rotate", Object::Integer(rotation));
        doc.set(page, dict);
        RenderDoc::over(Arc::new(doc))
    }

    /// A mark given the rectangle `search` reports for a shape rings that shape on the
    /// image, also when a clip moves the image's origin or /Rotate turns the page.
    #[test]
    fn marks_ring_search_rectangles_where_the_page_shows_them() {
        // `search` measures from the unrotated crop box's top-left, y down.
        let square = Rect::new(8.0, 16.0, 20.0, 36.0);
        let [black, mark, white]: [Option<[u8; 4]>; 3] =
            [[0, 0, 0, 255], [255, 0, 255, 255], [255; 4]].map(Some);
        // Where the square lands at 144 dpi, as [left, top, right, bottom) pixels.
        for (rotation, clip, [left, top, right, bottom]) in [
            (0, None, [16, 32, 40, 72]),
            (0, Some(Rect::new(4.0, 10.0, 30.0, 40.0)), [8, 12, 32, 52]),
            // Turned a quarter clockwise, PDF (x, y) shows at (y, x).
            (90, None, [8, 16, 48, 40]),
        ] {
            let image = square_page(rotation)
                .page(0, 144.0, clip, &[square])
                .unwrap();
            let (middle_x, middle_y) = ((left + right) / 2, (top + bottom) / 2);
            // From the square's last pixel outward: the 3-pixel ring, then the page.
            for ((x, y), (dx, dy)) in [
                ((left, middle_y), (-1, 0)),
                ((right - 1, middle_y), (1, 0)),
                ((middle_x, top), (0, -1)),
                ((middle_x, bottom - 1), (0, 1)),
            ] {
                let at = |step: i32| image.pixel((x + dx * step) as u32, (y + dy * step) as u32);
                assert_eq!(
                    [at(0), at(1), at(3), at(4)],
                    [black, mark, mark, white],
                    "rotation {rotation}, clip {clip:?}, edge pixel ({x}, {y})"
                );
            }
        }
    }

    /// Workers that wait on a budget too small for two pages at once still write the
    /// files the sequential run writes, byte for byte.
    #[test]
    fn pooled_renders_under_a_tight_budget_match_the_sequential_files() {
        let mut doc = Document::new();
        for index in 0..24 {
            let size = 30.0 + f64::from(index % 5) * 10.0;
            let page = doc
                .insert_blank_page(index as usize, Rect::new(0.0, 0.0, size, size + 8.0))
                .unwrap();
            let paint = format!(
                "{} g {} 4 12 20 re f 1 0 0 rg 2 2 {} 6 re f",
                f64::from(index) / 24.0,
                index % 9,
                size / 2.0
            );
            let content = doc.add(Stream::new(Dict::new(), paint.into_bytes()));
            let mut dict = doc.get(page).unwrap().as_dict().unwrap().clone();
            dict.insert("Contents", content);
            dict.insert("Rotate", Object::Integer(i64::from(index % 4) * 90));
            doc.set(page, dict);
        }
        let root = std::env::temp_dir().join(format!("pdf-render-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("pages.pdf");
        doc.save(&source, &SaveOptions::default()).unwrap();
        let doc = RenderDoc::open(&source).unwrap().doc;
        let indices: Vec<usize> = (0..24).collect();
        let run = |name: &str, tuning: PoolTuning, budget: u64| {
            let directory = root.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            let task = RenderTask {
                doc: Arc::clone(&doc),
                directory,
                stem: "pages".to_owned(),
                format: "png".to_owned(),
                dpi: 300.0,
                clip: None,
                marks: vec![Rect::new(2.0, 2.0, 10.0, 10.0)],
                budget: Budget::new(budget),
                ctx: Ctx::new(root.join("home")),
            };
            let mut handle = RenderDoc::over(Arc::clone(&doc));
            map_pages(&task, &mut handle, &indices, &tuning)
                .unwrap()
                .into_iter()
                .map(|path| std::fs::read(path).unwrap())
                .collect::<Vec<_>>()
        };
        let sequential = run(
            "sequential",
            PoolTuning {
                max_workers: 1,
                min_pages: 1,
                switch_after: Duration::MAX,
            },
            u64::MAX,
        );
        // A 70 x 78 pt page at 300 dpi is about 1.04 MB at 11 bytes per pixel.
        let pooled = run(
            "pooled",
            PoolTuning {
                max_workers: 6,
                min_pages: 1,
                switch_after: Duration::ZERO,
            },
            1_500_000,
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(sequential.len(), 24);
        assert!(
            sequential == pooled,
            "pooled files differ from sequential ones"
        );
    }

    #[test]
    fn different_page_sizes_use_bicubic_filtering_in_both_directions() {
        let pixels = vec![
            255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 128, 64, 32,
        ];
        // Independent Pillow RGB.resize results, including negative lobes and
        // the widened reduction filter. Bilinear and nearest both differ.
        assert_eq!(resize_rgb(pixels.clone(), 3, 2, 1, 1), [109, 110, 94]);
        assert_eq!(
            resize_rgb(pixels, 3, 2, 5, 3),
            [
                255, 0, 0, 171, 101, 0, 0, 255, 0, 0, 98, 169, 0, 0, 255, 128, 0, 0, 131, 100, 50,
                128, 255, 128, 92, 122, 144, 59, 25, 135, 0, 0, 0, 90, 98, 106, 255, 255, 255, 196,
                145, 119, 126, 53, 0,
            ]
        );
    }
}
