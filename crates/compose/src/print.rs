//! Paged composition for documents that are not HTML: word processing sections, slides,
//! and spreadsheet pages, built directly as box trees and drawings, laid out by the same
//! engine `from-html` uses, and written as PDF.
//!
//! Lengths are CSS px (1/96 in), y down.

use goat_common::GoatError;

pub use crate::html::boxes::{
    Anchor, Anchored, Block, Cell, Fixed, Inline, Kind, Link, Marks, Row, SharedStyle, Table,
    place_cells,
};
pub use crate::html::draw::{
    Cap, Gradient, GradientKind, Join, Matrix, Paint, Path, PathOp, Stroke,
};
pub use crate::html::fonts::{Face, FaceId, FamilyId, Fonts};
pub use crate::html::image::{ImageId, Images};
pub use crate::html::layout::{Group, Item, Shape};
pub use crate::html::paged::{
    BoxLayout, Column, Furniture, PageBox, PageInfo, PageOut, Section, Start,
};
pub use crate::html::pdf::Info;
pub use crate::html::shaping::{Glyph, Unicode};
pub use crate::html::style::{
    BorderStyle, Break, Color, Decoration, Display, Leader, Len, LineHeight, Position, Style,
    TabAlign, TabStop, TextAlign, Transform, VAlign, WhiteSpace,
};

/// Px per point.
pub const PX_PER_PT: f32 = 96.0 / 72.0;

/// `block` laid out at `width` on its own, its top-left corner at (0, 0).
pub fn measure(fonts: &mut Fonts, images: &Images, block: &Block, width: f32) -> BoxLayout {
    crate::html::paged::measure_box(fonts, images, block, width)
}

/// A document being composed: its fonts, its images, and the pages made so far.
pub struct Composer {
    pub fonts: Fonts,
    pub images: Images,
    pages: Vec<PageOut>,
}

impl Default for Composer {
    fn default() -> Self {
        Self::new()
    }
}

impl Composer {
    pub fn new() -> Self {
        Self {
            fonts: Fonts::default(),
            images: Images::default(),
            pages: Vec::new(),
        }
    }

    /// The initial style with `families`, in order of preference, as its font.
    pub fn style(&mut self, families: &[&str]) -> Style {
        let family = self
            .fonts
            .intern(families.iter().map(|name| name.to_lowercase()).collect());
        Style::new(family)
    }

    /// `block` laid out at `width` on its own, its top-left corner at (0, 0).
    pub fn measure(&mut self, block: &Block, width: f32) -> BoxLayout {
        crate::html::paged::measure_box(&mut self.fonts, &self.images, block, width)
    }

    /// Lays out word processing `sections`, with `notes` referenced from their text, and
    /// appends their pages.
    ///
    /// # Errors
    ///
    /// Layout fails when content nests deeper than the stack holds or needs more memory
    /// than the system has.
    pub fn sections(
        &mut self,
        sections: &[Section<'_>],
        notes: &[Block],
        furniture: &mut dyn Furniture,
        background: Color,
    ) -> Result<(), GoatError> {
        let pages = crate::html::paged::sections_pages(
            &mut self.fonts,
            &mut self.images,
            sections,
            notes,
            furniture,
            background,
        )?;
        self.pages.extend(pages);
        Ok(())
    }

    /// Appends a page drawn with `items`.
    pub fn page(&mut self, page: PageOut) {
        self.pages.push(page);
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// The document as PDF bytes.
    ///
    /// # Errors
    ///
    /// A font that cannot be subset, or a document that cannot be serialized.
    pub fn finish(self, info: &Info) -> Result<Vec<u8>, GoatError> {
        crate::html::pdf::write(self.pages, &self.fonts, self.images, info)
    }
}
