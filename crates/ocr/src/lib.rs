//! Text recognition through the macOS Vision framework.
//!
//! [`recognize`] runs Vision's accurate text recognizer, with language
//! correction on, over an 8-bit gray or RGBA bitmap and returns the lines it
//! read with per-word corner quads. Vision can leave whole lines of a page
//! unread while its text detector still finds them; that ink is read again
//! in narrow pieces. [`repair_model_cache`] moves aside the recognizer
//! models macOS compiled wrongly for this program, so they are compiled
//! again. Coordinates are pixels of the bitmap with a top-left origin. On
//! every other target the crate builds and [`recognize`] returns
//! [`OcrError::Unsupported`].

use std::fmt;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::sync::{Mutex, PoisonError};

#[cfg(target_os = "macos")]
mod model_cache;
#[cfg(target_os = "macos")]
mod vision;

mod reader;

pub use reader::{Reader, serve};

/// Whether this process has loaded the recognizer models, or decided to
/// leave them be: set by the first [`repair_model_cache`], which holds it
/// while it moves models, and by every [`recognize`].
#[cfg(target_os = "macos")]
static MODELS_IN_USE: Mutex<bool> = Mutex::new(false);

/// Sample layout of a [`Bitmap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// One byte per pixel, 0 black to 255 white.
    Gray8,
    /// Four bytes per pixel, R G B A, color not multiplied by alpha.
    Rgba8,
    /// Four bytes per pixel, R G B A, color already multiplied by alpha
    /// (the layout `pdf-raster` pixmaps use).
    Rgba8Premultiplied,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray8 => 1,
            Self::Rgba8 | Self::Rgba8Premultiplied => 4,
        }
    }
}

/// A borrowed image. Row `y` starts at byte `y * stride` of `data`, and
/// `data` holds at least `stride * height` bytes.
#[derive(Debug, Clone, Copy)]
pub struct Bitmap<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes from the start of one row to the next, at least
    /// `width * format.bytes_per_pixel()`.
    pub stride: usize,
    pub format: PixelFormat,
    pub data: &'a [u8],
}

/// Recognition settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrOptions {
    /// Vision language codes in priority order, such as `en-US`, `fr-FR`,
    /// `zh-Hans` (see [`supported_languages`]). Empty leaves Vision's default
    /// (English). A code Vision does not list is
    /// [`OcrError::UnsupportedLanguage`], never silently ignored.
    pub languages: Vec<String>,
    /// Let Vision pick the language itself (macOS 13 and later; ignored on
    /// older systems, which lack the setting).
    pub detect_language: bool,
}

impl Default for OcrOptions {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            detect_language: true,
        }
    }
}

/// An axis-aligned box in bitmap pixels, origin at the top-left corner, y
/// growing downward.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A position in bitmap pixels, origin at the top-left corner, y growing
/// downward.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// The corners Vision gives a run of text, named in the text's own
/// orientation: `top_left` is where the first character's top edge starts
/// and `bottom_left` lies below it. Skewed or rotated text gives a turned
/// quadrilateral.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quad {
    pub top_left: Point,
    pub top_right: Point,
    pub bottom_right: Point,
    pub bottom_left: Point,
}

impl Quad {
    /// The smallest axis-aligned box holding all four corners.
    pub fn bounds(&self) -> Rect {
        let corners = [
            self.top_left,
            self.top_right,
            self.bottom_right,
            self.bottom_left,
        ];
        let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
        let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for corner in corners {
            x0 = x0.min(corner.x);
            y0 = y0.min(corner.y);
            x1 = x1.max(corner.x);
            y1 = y1.max(corner.y);
        }
        Rect {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }
}

/// A run of non-whitespace characters inside a [`Line`].
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    /// Where Vision places the word; `None` when Vision gave no box for its
    /// character range.
    pub quad: Option<Quad>,
}

/// One recognized line of text. Lines come in Vision's reading order; a
/// line read on the second pass sits after the nearest line above it in
/// the same column.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    /// Vision's confidence for the line, 0.0 to 1.0.
    pub confidence: f32,
    pub quad: Quad,
    /// The line's whitespace-separated words, in text order.
    pub words: Vec<Word>,
}

/// What [`repair_model_cache`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelRepair {
    /// Model folders compiled wrongly, each moved to the second path; the
    /// next request compiles each again.
    pub moved: Vec<(PathBuf, PathBuf)>,
    /// Model folders compiled wrongly that could not be moved, each with
    /// why.
    pub stuck: Vec<(PathBuf, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrError {
    /// This target has no Vision framework.
    Unsupported,
    /// The bitmap's dimensions, stride and buffer do not agree.
    InvalidBitmap(String),
    /// A requested language is not one Vision's accurate recognizer lists.
    UnsupportedLanguage {
        language: String,
        supported: Vec<String>,
    },
    /// Vision or Core Graphics refused the image or the request.
    Vision(String),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("OCR needs the macOS Vision framework"),
            Self::InvalidBitmap(detail) => write!(f, "invalid bitmap for OCR: {detail}"),
            Self::UnsupportedLanguage {
                language,
                supported,
            } => write!(
                f,
                "OCR language {language:?} is not supported; supported: {}",
                supported.join(", ")
            ),
            Self::Vision(detail) => write!(f, "text recognition failed: {detail}"),
        }
    }
}

impl std::error::Error for OcrError {}

/// The language codes Vision's accurate recognizer accepts on this system,
/// in Vision's order.
pub fn supported_languages() -> Result<Vec<String>, OcrError> {
    #[cfg(target_os = "macos")]
    {
        vision::supported_languages()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(OcrError::Unsupported)
    }
}

/// Moves to the temporary folder each recognizer model macOS compiled
/// wrongly for this program, so the next recognition compiles it again; a
/// model compiled wrongly skips or misreads long lines on every run until
/// then. Looks only in `~/Library/Caches/<program>/com.apple.e5rt.e5bundlecache`,
/// `<program>` being the name of the file the process was started from,
/// and moves only a model whose descriptor names one compiled function
/// twice while a width has none. Runs once per process, before its first
/// [`recognize`], which waits for it; `None` once either has run, as the
/// models are then in use, and on every other target.
pub fn repair_model_cache() -> Option<ModelRepair> {
    #[cfg(target_os = "macos")]
    {
        let mut in_use = MODELS_IN_USE.lock().unwrap_or_else(PoisonError::into_inner);
        if std::mem::replace(&mut *in_use, true) {
            return None;
        }
        let repair = model_cache::repair_own();
        if !repair.moved.is_empty() {
            reader::unsettle();
        }
        Some(repair)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The recognizer models macOS compiled wrongly for this program, found as
/// [`repair_model_cache`] finds them but left in place: after a repair and
/// a recognition, the models compiled wrongly while it ran. Empty on every
/// other target.
pub fn damaged_models() -> Vec<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        model_cache::damaged_own()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Recognize the text in `bitmap`.
///
/// RGBA bitmaps are composited over white first, as page pixels over paper;
/// Vision itself ignores alpha. An image with no width or height, or one
/// Vision finds no text in, gives an empty list. Runs synchronously on the
/// calling thread and may be called from several threads at once. The first
/// call in a process after boot can take tens of seconds while the system
/// loads its recognition models; later calls take tens to hundreds of
/// milliseconds per page.
pub fn recognize(bitmap: &Bitmap<'_>, options: &OcrOptions) -> Result<Vec<Line>, OcrError> {
    #[cfg(target_os = "macos")]
    {
        if bitmap.width == 0 || bitmap.height == 0 {
            return Ok(Vec::new());
        }
        check_layout(bitmap)?;
        *MODELS_IN_USE.lock().unwrap_or_else(PoisonError::into_inner) = true;
        vision::recognize(bitmap, options)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (bitmap, options);
        Err(OcrError::Unsupported)
    }
}

#[cfg(target_os = "macos")]
fn check_layout(bitmap: &Bitmap<'_>) -> Result<(), OcrError> {
    let row = (bitmap.width as usize)
        .checked_mul(bitmap.format.bytes_per_pixel())
        .ok_or_else(|| OcrError::InvalidBitmap("the row size overflows".into()))?;
    if bitmap.stride < row {
        return Err(OcrError::InvalidBitmap(format!(
            "stride {} is shorter than a {row}-byte row",
            bitmap.stride
        )));
    }
    let needed = bitmap
        .stride
        .checked_mul(bitmap.height as usize)
        .ok_or_else(|| OcrError::InvalidBitmap("the image size overflows".into()))?;
    if bitmap.data.len() < needed {
        return Err(OcrError::InvalidBitmap(format!(
            "{} bytes given, {needed} needed for {}x{} at stride {}",
            bitmap.data.len(),
            bitmap.width,
            bitmap.height,
            bitmap.stride
        )));
    }
    Ok(())
}
