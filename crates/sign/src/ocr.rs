//! Searchable OCR with embedded Unicode fonts. Forced OCR replaces the old page
//! content by its raster, so neither visible nor hidden old text survives twice.
//! A page that is one scanned image is read at the scan's own resolution, each
//! word's invisible text is fitted to its ink (see [`layout`]), and the result
//! is saved as a PDF/A-2 candidate the way `convert pdfa` saves one: level U
//! when every font maps its glyphs to Unicode, else level B. Before the first
//! page is read, recognizer models macOS compiled wrongly for this program
//! are moved aside to be compiled again, each named in the warnings.

use std::cell::RefCell;
use std::time::Duration;

use goat_common::GoatError;
use goat_common::pool::{PoolTuning, map_open};
use pdf_core::{
    Dict, Document, Encryption, Matrix, ObjRef, Object, Operation, Page, Rect, SaveOptions, Stream,
    parse_content,
};
use pdf_inspect::PdfaLevel;
use pdf_interp::{Device, ImageNeed, ImagePlacement, Interpreter, RunOptions};
use pdf_ocr::Reader;
use pdf_raster::Pixmap;
use pdf_render::{Budget, RenderOptions, render_page};

mod font;
mod layout;

/// Resolution for pages that are not one scanned image.
const DPI: f64 = 300.0;
/// Scans are read at their own resolution within this range and at its
/// nearer end outside it: Vision drops lines of small type in 100 dpi scans
/// read as they are and in 600 dpi scans resampled to 300 dpi.
const MIN_DPI: f64 = 150.0;
const MAX_DPI: f64 = 600.0;
/// Bytes one pixel of a page costs while it is read: the RGBA page, its gray copy, and
/// the copy recognition reads. A scan's own resolution may ask for as many pixels as the
/// memory available holds at that cost; a larger page is read at [`DPI`] as before.
const SCAN_BYTES_PER_PIXEL: f64 = 6.0;
/// An image covering this share of the page is the page's scan.
const SCAN_COVER: f64 = 0.5;

/// The OCR result and the standard it was saved to.
pub struct OcrOutput {
    pub data: Vec<u8>,
    /// "PDF/A-2u" or "PDF/A-2b", or `None` when the PDF/A conversion failed
    /// and the plain OCR result was kept.
    pub standard: Option<&'static str>,
    pub warnings: Vec<String>,
    /// Recognizer models macOS compiled wrongly while the pages were read: lines may be
    /// missing, and a second run, which moves them aside first, reads with models compiled
    /// anew (see [`reread_warning`]).
    pub recompiled: Vec<std::path::PathBuf>,
}

/// Reads `data`'s pages, as many at once as `tuning` allows: recognizing one keeps a part of the
/// machine busy, and the system runs several requests side by side.
pub fn ocr_document(data: Vec<u8>, force: bool, tuning: &PoolTuning) -> Result<OcrOutput, String> {
    let mut doc = Document::load(data).map_err(|e| e.to_string())?;
    if doc.needs_password() {
        return Err("the document is encrypted".to_owned());
    }
    let mut fonts = font::Fonts::default();
    let pages = doc.pages().map_err(|e| e.to_string())?;
    let every: Vec<usize> = (0..pages.len()).collect();
    let told = |error: GoatError| error.to_string();
    let unread: Vec<usize> = if force {
        every
    } else {
        let blank = |doc: &&Document, index: usize| Ok(!page_has_text(doc, &pages[index]));
        let blank = map_open(&every, tuning, || &doc, blank).map_err(told)?;
        every.into_iter().filter(|&index| blank[index]).collect()
    };
    // Before the first page is read, while no recognizer model is loaded.
    let repair = if unread.is_empty() {
        None
    } else {
        pdf_ocr::repair_model_cache()
    };
    // Reading a page takes far longer than starting a thread.
    let tuning = PoolTuning {
        min_pages: 1,
        switch_after: Duration::ZERO,
        ..*tuning
    };
    let budget = Budget::of_available_memory();
    let reader = || PageReader {
        interpreter: Interpreter::new(),
        recognizer: RefCell::default(),
    };
    let read = |reader: &PageReader, index: usize| {
        reader
            .read(&doc, &pages[index], &budget, force)
            .map_err(GoatError::message)
    };
    let reads = map_open(&unread, &tuning, reader, read).map_err(told)?;
    for (index, read) in unread.into_iter().zip(reads) {
        apply_page(&mut doc, &pages[index], read, &mut fonts)?;
    }
    let (mut warnings, recompiled) = match repair {
        Some(repair) => {
            let recompiled = pdf_ocr::damaged_models()
                .into_iter()
                .filter(|model| !repair.stuck.iter().any(|(stuck, _)| stuck == model))
                .collect();
            (model_warnings(&repair), recompiled)
        }
        None => (Vec::new(), Vec::new()),
    };
    let plain = doc
        .save_to_bytes(&SaveOptions {
            compress_streams: true,
            garbage_collect: force,
            ..Default::default()
        })
        .map_err(|e| e.to_string())?;
    Ok(match pdfa(&plain) {
        Ok((data, standard)) => OcrOutput {
            data,
            standard: Some(standard),
            warnings,
            recompiled,
        },
        Err(warning) => {
            warnings.push(warning);
            OcrOutput {
                data: plain,
                standard: None,
                warnings,
                recompiled,
            }
        }
    })
}

/// One warning per recognizer model [`pdf_ocr::repair_model_cache`] found
/// compiled wrongly before the pages were read.
fn model_warnings(repair: &pdf_ocr::ModelRepair) -> Vec<String> {
    let moved = repair.moved.iter().map(|(model, to)| {
        format!(
            "macOS had compiled part of the text recognizer wrongly, which skips or misreads \
             long lines; moved {} to {} so macOS compiles it again, which adds about 15 seconds \
             to this run",
            model.display(),
            to.display()
        )
    });
    let stuck = repair.stuck.iter().map(|(model, error)| {
        format!(
            "macOS has compiled part of the text recognizer wrongly, which skips or misreads \
             long lines, and {} could not be moved aside: {error}",
            model.display()
        )
    });
    moved.chain(stuck).collect()
}

/// The warning for models macOS compiled wrongly while a file was read, ending in `command`,
/// which reads it again into a new file: its output stays, and pdf-goat writes over nothing.
pub fn reread_warning(models: &[std::path::PathBuf], command: &str) -> String {
    let models: Vec<String> = models
        .iter()
        .map(|model| model.display().to_string())
        .collect();
    format!(
        "macOS compiled part of the text recognizer wrongly while this file was read, so long \
         lines may be skipped or misread; running OCR again moves {} aside so macOS compiles \
         it again. Read it into a new file and use that one: `{command}`",
        models.join(" and ")
    )
}

/// The OCR result as a PDF/A-2 candidate and the standard it meets, or a
/// warning naming why it could not become one. The conversion runs on a
/// reloaded copy, so a failure leaves the plain result intact.
fn pdfa(plain: &[u8]) -> Result<(Vec<u8>, &'static str), String> {
    let skipped = |standard: &str, reason: String| format!("saved without {standard}: {reason}");
    let mut doc = Document::load(plain.to_vec()).map_err(|e| skipped("PDF/A", e.to_string()))?;
    let (level, standard) = if fonts_map_to_unicode(&doc) {
        (PdfaLevel::U, "PDF/A-2u")
    } else {
        (PdfaLevel::B, "PDF/A-2b")
    };
    pdf_inspect::make_pdfa(&mut doc, level).map_err(|e| skipped(standard, e.to_string()))?;
    let data = doc
        .save_to_bytes(&SaveOptions {
            compress_streams: true,
            object_streams: true,
            garbage_collect: true,
            encryption: Encryption::Remove,
            version: Some((1, 7)),
            ..SaveOptions::default()
        })
        .map_err(|e| skipped(standard, e.to_string()))?;
    Ok((data, standard))
}

/// Level U needs a Unicode mapping for every glyph. The OCR fonts always
/// carry a ToUnicode map; a font kept from the source may not, and then the
/// file stays at level B.
fn fonts_map_to_unicode(doc: &Document) -> bool {
    doc.object_ids().into_iter().all(|id| {
        doc.get(id)
            .is_ok_and(|object| object_maps_to_unicode(&object))
    })
}

/// Whether every font dictionary in `object` that shows text has a
/// ToUnicode map. CIDFonts show text through their Type0 parent.
/// Direct objects cannot contain themselves; one nested deeper than the stack holds counts
/// as not mapped.
fn object_maps_to_unicode(object: &Object) -> bool {
    if pdf_host::stack::check().is_err() {
        return false;
    }
    let dict = match object {
        Object::Dict(dict) => dict,
        Object::Stream(stream) => &stream.dict,
        Object::Array(items) => {
            return items.iter().all(object_maps_to_unicode);
        }
        _ => return true,
    };
    let font = dict.get_name(b"Type") == Some(b"Font") || dict.get(b"BaseFont").is_some();
    let descendant = matches!(
        dict.get_name(b"Subtype"),
        Some(b"CIDFontType0" | b"CIDFontType2")
    );
    if font && !descendant && dict.get(b"ToUnicode").is_none() {
        return false;
    }
    dict.iter().all(|(_, value)| object_maps_to_unicode(value))
}

/// The resolution to read `page` at: its scan's own, clamped to
/// [`MIN_DPI`]..=[`MAX_DPI`], when one image covers [`SCAN_COVER`] of it.
fn page_dpi(doc: &Document, interpreter: &Interpreter, page: &Page) -> f64 {
    let bounds = pdf_interp::page_bounds(page);
    let mut scan = ScanImage {
        page: bounds,
        best: None,
    };
    let options = RunOptions {
        annotations: false,
        ..RunOptions::default()
    };
    if interpreter
        .run_page_contents(doc, page, &mut scan, &options)
        .is_err()
    {
        return DPI;
    }
    let Some((_, dpi)) = scan.best else {
        return DPI;
    };
    let square_inches = bounds.width() * bounds.height() / (72.0 * 72.0);
    let pixels = pdf_host::memory::available() as f64 / SCAN_BYTES_PER_PIXEL;
    let budget = (pixels / square_inches).sqrt();
    dpi.clamp(MIN_DPI, MAX_DPI).min(budget.max(DPI))
}

/// Finds the image covering most of the page and its resolution.
struct ScanImage {
    page: Rect,
    /// (share of the page covered, dots per inch)
    best: Option<(f64, f64)>,
}

impl ScanImage {
    fn see(&mut self, width: u32, height: u32, ctm: &Matrix, bbox: &Rect) {
        let covered = bbox.normalized().intersect(&self.page);
        let area = self.page.width() * self.page.height();
        if covered.is_empty() || area <= 0.0 {
            return;
        }
        let cover = covered.width() * covered.height() / area;
        // Device space is 72 per inch; the unit square's sides carry the
        // image's columns and rows.
        let across = ctm.a.hypot(ctm.b);
        let down = ctm.c.hypot(ctm.d);
        let dpi = (72.0 * f64::from(width) / across).max(72.0 * f64::from(height) / down);
        if cover >= SCAN_COVER
            && dpi.is_finite()
            && dpi > 0.0
            && self.best.is_none_or(|(best, _)| cover > best)
        {
            self.best = Some((cover, dpi));
        }
    }
}

impl Device for ScanImage {
    fn wants_image(&mut self, placement: &ImagePlacement<'_>) -> ImageNeed {
        self.see(
            placement.width,
            placement.height,
            &placement.ctm,
            &placement.bbox,
        );
        ImageNeed::Nothing
    }
}

/// What reading a page found.
struct PageRead {
    words: Vec<Placed>,
    /// The raster's pixels → the page.
    to_page: Matrix,
    /// The page's look, which forced OCR puts in place of its content.
    raster: Option<Stream>,
}

/// A word's text, whether a space follows it on its line, and its box.
struct Placed {
    text: String,
    space: bool,
    place: layout::WordBox,
}

/// Reads pages on one thread.
struct PageReader {
    interpreter: Interpreter,
    recognizer: RefCell<Reader>,
}

impl PageReader {
    /// Renders `page` at its scan's resolution and recognizes its text.
    fn read(
        &self,
        doc: &Document,
        page: &Page,
        budget: &Budget,
        force: bool,
    ) -> Result<PageRead, String> {
        let interpreter = &self.interpreter;
        let options = RenderOptions {
            dpi: page_dpi(doc, interpreter, page),
            alpha: false,
            annotations: false,
        };
        let _reservation = budget.reserve_page(page, options.dpi);
        let pixmap = render_page(doc, interpreter, page, &options).map_err(|e| e.to_string())?;
        let gray = pixmap.to_gray8(255);
        let lines = self
            .recognizer
            .borrow_mut()
            .read(pixmap.width(), pixmap.height(), &gray)
            .map_err(|e| e.to_string())?;
        page_read(page, &pixmap, &gray, options.dpi, &lines, force)
    }
}

/// What `lines`, recognized on `pixmap` (in gray `gray`), a rendering of `page` at `dpi`, put on
/// the page.
fn page_read(
    page: &Page,
    pixmap: &Pixmap,
    gray: &[u8],
    dpi: f64,
    lines: &[pdf_ocr::Line],
    force: bool,
) -> Result<PageRead, String> {
    let to_pixels = pdf_interp::page_transform(page).concat(&Matrix::scale(dpi / 72.0, dpi / 72.0));
    let to_page = to_pixels
        .invert()
        .ok_or("the OCR page transform is singular")?;
    let ink = layout::Ink {
        width: pixmap.width() as usize,
        height: pixmap.height() as usize,
        gray,
    };
    let words = lines
        .iter()
        .flat_map(|line| {
            let count = line.words.len();
            line.words
                .iter()
                .zip(layout::place_words(&ink, line))
                .enumerate()
                .filter_map(move |(index, (word, place))| {
                    let place = place?;
                    (!word.text.is_empty()).then(|| Placed {
                        text: word.text.clone(),
                        space: index + 1 < count,
                        place,
                    })
                })
        })
        .collect();
    let raster = force.then(|| {
        let mut parms = Dict::new();
        parms.insert("Predictor", 15);
        parms.insert("Colors", 3);
        parms.insert("Columns", i64::from(pixmap.width()));
        let mut image = Dict::new();
        image.insert("Type", Object::name("XObject"));
        image.insert("Subtype", Object::name("Image"));
        image.insert("Width", i64::from(pixmap.width()));
        image.insert("Height", i64::from(pixmap.height()));
        image.insert("ColorSpace", Object::name("DeviceRGB"));
        image.insert("BitsPerComponent", 8);
        image.insert("Filter", Object::name("FlateDecode"));
        image.insert("DecodeParms", parms);
        // Packed here, on the page's own thread, and small to hold until the document is saved.
        let rows = pdf_codec::encode_predicted(&pixmap.to_rgb8([255; 3]), pixmap.width(), 3);
        Stream::new(image, rows)
    });
    Ok(PageRead {
        words,
        to_page,
        raster,
    })
}

/// Puts what was read on `page`: an invisible text layer over its content, or over the raster
/// that replaces it.
fn apply_page(
    doc: &mut Document,
    page: &Page,
    read: PageRead,
    fonts: &mut font::Fonts,
) -> Result<(), String> {
    let PageRead {
        words,
        to_page,
        raster,
    } = read;
    let force = raster.is_some();
    if !force && words.is_empty() {
        return Ok(());
    }
    let mut resources = if force {
        Dict::new()
    } else {
        page.resources.clone()
    };
    let mut xobjects = doc
        .resolve_dict(resources.get(b"XObject").unwrap_or(&Object::Null))
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let mut ops = Vec::new();
    if let Some(raster) = raster {
        let side = |key: &[u8]| raster.dict.get_i64(key).unwrap_or(0) as f64;
        let (width, height) = (side(b"Width"), side(b"Height"));
        let placement = Matrix::new(width, 0.0, 0.0, -height, 0.0, height).concat(&to_page);
        xobjects.insert("GoatRaster", doc.add(raster));
        ops.push(operation(b"q", Vec::new()));
        ops.push(matrix_operation(b"cm", placement));
        ops.push(operation(b"Do", vec![Object::name("GoatRaster")]));
        ops.push(operation(b"Q", Vec::new()));
    }
    if !words.is_empty() {
        let embedded = fonts.embed(doc, words.iter().flat_map(|word| word.text.chars()))?;
        let layer = text_layer(&words, &embedded, to_page)?;
        let mut form_resources = Dict::new();
        form_resources.insert("Font", embedded.resources);
        let crop = page.crop_box();
        let mut form = Dict::new();
        form.insert("Type", Object::name("XObject"));
        form.insert("Subtype", Object::name("Form"));
        form.insert(
            "BBox",
            [crop.x0, crop.y0, crop.x1, crop.y1]
                .into_iter()
                .map(Object::Real)
                .collect::<Vec<_>>(),
        );
        form.insert("Resources", form_resources);
        let mut name = "GoatOCR".to_owned();
        let mut index = 1usize;
        while xobjects.get(name.as_bytes()).is_some() {
            name = format!("GoatOCR{index}");
            index += 1;
        }
        xobjects.insert(name.as_str(), doc.add(Stream::new(form, layer)));
        ops.push(operation(b"q", Vec::new()));
        ops.push(operation(b"Do", vec![Object::name(name)]));
        ops.push(operation(b"Q", Vec::new()));
    }
    resources.insert("XObject", xobjects);
    let mut contents = Vec::new();
    if !force {
        // Keep the old page's graphics state from leaking into the OCR form.
        contents.push(Object::Reference(
            doc.add(Stream::new(Dict::new(), b"q\n".to_vec())),
        ));
        contents.extend(page.content_refs().into_iter().map(Object::Reference));
        contents.push(Object::Reference(
            doc.add(Stream::new(Dict::new(), b"Q\n".to_vec())),
        ));
    }
    contents.push(Object::Reference(
        doc.add(Stream::new(Dict::new(), pdf_core::write_content(&ops))),
    ));
    let mut page_dict = page.dict.clone();
    page_dict.insert("Resources", resources);
    page_dict.insert("Contents", contents);
    doc.set(page.id, page_dict);
    Ok(())
}

/// Each word is fitted to its box in pixel space, turned with its line, then
/// mapped back through the renderer's exact crop/rotation/UserUnit transform.
/// CID codes preserve every Unicode scalar.
fn text_layer(
    words: &[Placed],
    fonts: &font::PageFonts,
    to_page: Matrix,
) -> Result<Vec<u8>, String> {
    let mut ops = vec![
        operation(b"BT", Vec::new()),
        operation(b"Tr", vec![Object::Integer(3)]),
    ];
    for operator in [b"Tc", b"Tw", b"Ts"] {
        ops.push(operation(operator, vec![Object::Integer(0)]));
    }
    for word in words {
        let (mut width, mut ascent, mut descent) = (0.0f64, 0.0f64, 0.0f64);
        for ch in word.text.chars() {
            let glyph = fonts.glyph(ch)?;
            width += glyph.advance;
            ascent = ascent.max(glyph.ascent);
            descent = descent.min(glyph.descent);
        }
        if width <= 0.0 || ascent <= descent {
            return Err("OCR word has invalid font metrics".to_owned());
        }
        let place = word.place;
        let size = place.height / (ascent - descent);
        let stretch = place.width / (width * size) * 100.0;
        let lift = ascent * size;
        ops.push(operation(b"Tz", vec![Object::Real(stretch)]));
        ops.push(matrix_operation(
            b"Tm",
            Matrix::new(
                place.along[0],
                place.along[1],
                -place.down[0],
                -place.down[1],
                place.origin.x + place.down[0] * lift,
                place.origin.y + place.down[1] * lift,
            )
            .concat(&to_page),
        ));
        let mut current = None;
        let mut encoded = Vec::with_capacity(word.text.len() * 2 + 2);
        for ch in word.text.chars().chain(word.space.then_some(' ')) {
            let glyph = fonts.glyph(ch)?;
            if current != Some(glyph.font) {
                if !encoded.is_empty() {
                    ops.push(operation(
                        b"Tj",
                        vec![Object::string(std::mem::take(&mut encoded))],
                    ));
                }
                ops.push(operation(
                    b"Tf",
                    vec![
                        Object::name(fonts.names[glyph.font].as_str()),
                        Object::Real(size),
                    ],
                ));
                current = Some(glyph.font);
            }
            encoded.extend_from_slice(&glyph.code.to_be_bytes());
        }
        ops.push(operation(b"Tj", vec![Object::string(encoded)]));
    }
    ops.push(operation(b"ET", Vec::new()));
    Ok(pdf_core::write_content(&ops))
}

fn operation(operator: &[u8], operands: Vec<Object>) -> Operation {
    Operation::new(operator, operands)
}

fn matrix_operation(operator: &[u8], matrix: Matrix) -> Operation {
    operation(
        operator,
        [matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f]
            .into_iter()
            .map(Object::Real)
            .collect(),
    )
}

fn page_has_text(doc: &Document, page: &Page) -> bool {
    let Ok(content) = doc.page_content(page) else {
        return false;
    };
    content_has_text(doc, &content, &page.resources, &mut Vec::new())
}

/// `chain` holds the forms being read, outermost first: a form that shows itself adds no
/// text, and forms nest as deep as the stack holds.
fn content_has_text(
    doc: &Document,
    content: &[u8],
    resources: &Dict,
    chain: &mut Vec<ObjRef>,
) -> bool {
    let ops = parse_content(content).unwrap_or_default();
    if ops
        .iter()
        .any(|op| matches!(op.operator.as_slice(), b"Tj" | b"TJ" | b"'" | b"\""))
    {
        return true;
    }
    if pdf_host::stack::check().is_err() {
        return false;
    }
    let xobjects = doc
        .resolve_dict(resources.get(b"XObject").unwrap_or(&Object::Null))
        .ok()
        .flatten()
        .unwrap_or_default();
    ops.iter()
        .filter(|op| op.operator.as_slice() == b"Do")
        .any(|op| {
            let Some(name) = op.operands.first().and_then(Object::as_name) else {
                return false;
            };
            let Some(object) = xobjects.get(name) else {
                return false;
            };
            let id = object.as_reference();
            if id.is_some_and(|id| chain.contains(&id)) {
                return false;
            }
            let Some(stream) = doc.resolve_stream(object).ok().flatten() else {
                return false;
            };
            if stream.dict.get_name(b"Subtype") != Some(b"Form") {
                return false;
            }
            let Ok(decoded) = doc.decode_stream(&stream) else {
                return false;
            };
            let inner = doc
                .resolve_dict(stream.dict.get(b"Resources").unwrap_or(&Object::Null))
                .ok()
                .flatten()
                .unwrap_or_default();
            chain.extend(id);
            let text = content_has_text(doc, &decoded.data, &inner, chain);
            if id.is_some() {
                chain.pop();
            }
            text
        })
}

#[cfg(test)]
mod tests;
