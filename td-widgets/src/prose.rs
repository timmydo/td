//! Prose: text in proportional faces, each glyph its own width, laid
//! into lines by pixel width (td-ui/DESIGN.md, "Proportional faces").
//! `Faces` holds the proportional families' style bytes, and the
//! monospace face's when a program has it; `Metrics` measures with them
//! at a surface's scale, at the prose size or any `Size` within its
//! bound, and answers the cell without them; `wrap` lays styled runs into
//! lines and `draw` streams a line's glyphs. A raster given the same
//! `Faces` (`Raster::with_prose`) draws what `Metrics` measured, from the
//! face `Metrics::source` names at the glyph's size. Nothing here reads
//! the environment, a clock, a descriptor or the filesystem: the
//! consumer hands over the bytes (`pinned_face::prose_or_note` reads the
//! pinned ones).

use td_alloc::Budget;

static ATLAS_ADMISSION: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
pub use td_font::metrics::{LineBox, Reach, UNIT};
mod pages;
pub use td_draw::prose::{Items, Line, Piece, Placed, Run};
use td_std::{sync::Arc, vec::Vec};

use crate::atlas::{Atlas, Slot, Style, PAGE_HEIGHT, PAGE_WIDTH};
use crate::coverage::Work;
use crate::face::{Face, FaceBytes};
use crate::raster::{Scale, TextFamily};
use crate::sfnt::{Cell, Error};
use crate::typeface::Typeface;

pub(crate) use td_font::prose::bitmap_scale;
use td_font::prose::{default_pixels, Styles};
pub use td_font::prose::{
    shown, FontData, PageFaces, Refused, Size, Source, CELL_BASELINE, MAX_MEASURES, MAX_PAGE_FACES,
    MAX_SIZE, MIN_SIZE, SIZE,
};
/// The pages the prose faces hold for sizes other than a raster's own
/// (`SIZE` at its scale): one family at one size each, the page drawn
/// from longest ago remade in its place when another is needed.
pub const PAGES: usize = 8;
/// The keys a page of another size holds before it resets, so its key map
/// is bounded with its page: ample for a frame's text in one family at
/// one size, its four styles together.
pub const PAGE_KEYS: usize = 1024;
/// A key map node's bytes at most: the ordered map's internal node of
/// eleven keys and twelve edges, 728 bytes for these keys and slots.
const KEY_NODE: usize = 768;
/// A page of another size at most: its coverage; its key map, whose
/// nodes but the root hold at least five keys each, so at most a quarter
/// of its keys in nodes, and two more; and its shelves, each at least two
/// rows. The shelf allowance retains headroom over the fixed array.
const PAGE_BYTES: usize =
    PAGE_WIDTH * PAGE_HEIGHT + (PAGE_KEYS / 4 + 2) * KEY_NODE + PAGE_HEIGHT * 48;
/// The coverage scratch the pages share, at most: an accumulator of
/// 514 by 512 floats, a 512-square mask and an outline at its point,
/// contour and flag bounds, each at most twice that in capacity (2.9 MB).
const SCRATCH: usize = 3 << 20;
/// The memory the prose faces hold for sizes other than a raster's own,
/// at most: `PAGES` pages with their key maps and shelves, and their
/// shared scratch; 13,512,704 bytes (13.5 MB, 12.9 MiB).
pub const ATLAS: usize = PAGES * PAGE_BYTES + SCRATCH;
pub use td_draw::overhang;
pub use td_draw::prose::OVERHANG;

fn face_in(styles: &Styles, atlas: Atlas, pixels: u16) -> Result<Face, Error> {
    let (regular, [bold, italic, bold_italic]) = styles.styles();
    Face::sized_in(atlas, regular.clone(), bold.clone(), f32::from(pixels))?
        .with_slant(italic.clone(), bold_italic.clone())
}

/// What a face of another size is made from: a family's styles, or a
/// page's own font (td-ui/DESIGN.md, "Page faces").
#[derive(Clone, Copy)]
pub(crate) enum Bytes<'a> {
    Family(&'a Styles),
    Page(&'a FaceBytes),
}

impl Bytes<'_> {
    /// The face at `pixels` per em, covering into `atlas`'s storage.
    fn face_in(self, atlas: Atlas, pixels: u16) -> Result<Face, Error> {
        match self {
            Self::Family(styles) => face_in(styles, atlas, pixels),
            Self::Page(bytes) => Face::page_in(atlas, bytes.clone(), f32::from(pixels)),
        }
    }

    /// Whether `face_in` takes them at `pixels`, asked before an atlas is
    /// given up for them: a page's own font, checked at no size before it
    /// is held, may refuse a size's cell (`Cell::page`). A family's sizes
    /// are checked by `Faces::new`.
    fn sizes(self, pixels: u16) -> bool {
        match self {
            Self::Family(_) => true,
            Self::Page(bytes) => Cell::page(bytes, f32::from(pixels)).is_ok(),
        }
    }
}

/// The prose faces: Sans and Serif in four styles each, and the monospace
/// face's styles when a program has them (`with_mono`), held once and
/// shared. A raster draws through the faces sized at its scale, made on
/// first use and remade when the scale changes, and a glyph of another
/// `Size` through a face at that size on one of at most `PAGES` pages
/// beside them, `ATLAS` bytes in all; a clone shares the bytes and sizes
/// its own.
#[derive(Debug)]
pub struct Faces {
    bytes: FontData,
    /// The faces at the scale last asked for, or their refusal.
    at: Option<(usize, Option<AtSize>)>,
}

impl Clone for Faces {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            at: None,
        }
    }
}

impl Faces {
    /// Build raster faces over validated font data.
    pub fn from_data(bytes: FontData) -> Self {
        Self { bytes, at: None }
    }

    pub fn data(&self) -> &FontData {
        &self.bytes
    }

    pub fn new(sans: [Vec<u8>; 4], serif: [Vec<u8>; 4]) -> Result<Self, Refused> {
        let sans = Styles::complete(TextFamily::Sans, sans.map(Arc::from))?;
        let serif = Styles::complete(TextFamily::Serif, serif.map(Arc::from))?;
        Ok(Self::from_data(FontData::from_families(sans, serif)))
    }

    /// Attach the caller's static 16-column prose fallback before sizing.
    pub fn with_wide(self, wide: &'static [[u8; 36]]) -> Self {
        Self::from_data(self.bytes.with_wide(wide))
    }

    pub fn with_mono(mut self, typeface: &Typeface) -> Result<Self, Error> {
        self.set_mono(typeface)?;
        Ok(self)
    }

    /// Replace the monospace styles, retaining the family and sized faces on refusal.
    pub fn set_mono(&mut self, typeface: &Typeface) -> Result<(), Error> {
        self.bytes.set_mono(typeface)?;
        self.at = None;
        Ok(())
    }

    /// Whether the monospace face is among them.
    pub fn has_mono(&self) -> bool {
        self.bytes.mono().is_some()
    }

    /// The pages of sizes other than the prose size held at the scale
    /// last drawn at, at most `PAGES`; the scale's own faces are not
    /// among them.
    pub fn pages_held(&self) -> usize {
        self.held().map_or(0, |at| at.pages.held())
    }

    /// The pages made for sizes other than the prose size since the scale
    /// last drawn at was taken, each one remade after it was let go
    /// counted again.
    pub fn pages_made(&self) -> u64 {
        self.held().map_or(0, |at| at.pages.made())
    }

    /// The keys the pages held reset at, the most of any: `PAGE_KEYS`;
    /// none while no page is held.
    pub fn page_keys(&self) -> Option<usize> {
        self.held().and_then(|at| at.pages.keys())
    }

    fn held(&self) -> Option<&AtSize> {
        self.at.as_ref().and_then(|(_, at)| at.as_ref())
    }

    /// The faces sized at `scale`, made when the scale changes; none only
    /// if sizing or atlas allocation was refused there.
    pub(crate) fn at(&mut self, scale: Scale) -> Option<&mut AtSize> {
        let value = scale.value();
        if self.at.as_ref().map(|(at, _)| *at) != Some(value) {
            // The old scale's faces go before the new ones are made.
            self.at = None;
            self.at = Some((value, AtSize::new(&self.bytes, scale).ok()));
        }
        self.at.as_mut().and_then(|(_, at)| at.as_mut())
    }
}

/// The faces at one scale's prose size, each with its own atlas page, the
/// metrics that pick which draws a scalar, and the pages of other sizes.
#[derive(Debug)]
pub(crate) struct AtSize {
    pub(crate) metrics: Metrics,
    sans: Face,
    serif: Face,
    mono: Option<Face>,
    pages: pages::Pages,
}

impl AtSize {
    fn new(bytes: &FontData, scale: Scale) -> Result<Self, Error> {
        let pixels = default_pixels(scale);
        Ok(Self {
            metrics: Metrics::from_data(Some(bytes), scale),
            sans: face_in(bytes.sans(), Atlas::new(&ATLAS_ADMISSION)?, pixels)?,
            serif: face_in(bytes.serif(), Atlas::new(&ATLAS_ADMISSION)?, pixels)?,
            mono: bytes
                .mono()
                .map(|mono| face_in(mono, Atlas::new(&ATLAS_ADMISSION)?, pixels))
                .transpose()?,
            pages: pages::Pages::default(),
        })
    }

    /// The scale's faces drawing `page` from now on: unless its metrics
    /// hold the very same, they forget their measures and the pages of
    /// the old page fonts are let go (`Raster::set_page`).
    pub(crate) fn set_page(&mut self, page: &PageFaces) {
        let same = self
            .metrics
            .data()
            .is_some_and(|bytes| bytes.page().same(page));
        if !same {
            self.metrics.0.set_page(page);
            self.pages.forget_page_faces();
        }
    }

    /// `scalar`'s slot in `style` from the face `source` names for a
    /// glyph of `family` at `pixels` per em, with the atlas it is on: the
    /// scale's own face at its prose size, else one on the pages of other
    /// sizes, made when none holds it. A page font's is covered within
    /// `work`. None when there is no such face, or `work` is spent.
    pub(crate) fn glyph(
        &mut self,
        (source, family): (Source, TextFamily),
        pixels: u16,
        style: Style,
        scalar: char,
        work: &mut Work,
    ) -> Option<(Slot, &Atlas)> {
        // A page's font is drawn from the pages of other sizes at every
        // size; where it does not map the scalar, its glyph is Sans's.
        let family = match (source, family) {
            (Source::Page, TextFamily::Page(place)) => {
                let bytes = self.metrics.data()?.page().get(place)?;
                let bytes = Bytes::Page(bytes);
                if work.left() == 0 {
                    return None;
                }
                return self
                    .pages
                    .glyph(bytes, family, pixels, Style::Regular, scalar, Some(work));
            }
            (_, TextFamily::Page(_)) => TextFamily::Sans,
            (_, family) => family,
        };
        if pixels == default_pixels(self.metrics.scale()) {
            let face = match (source, family) {
                (Source::Family, TextFamily::Sans) => Some(&mut self.sans),
                (Source::Family, TextFamily::Serif) => Some(&mut self.serif),
                (Source::Mono, _) => self.mono.as_mut(),
                _ => None,
            }?;
            let slot = face.glyph(style, scalar);
            return Some((slot, face.atlas()));
        }
        let bytes = self.metrics.data()?;
        let (family, styles) = match (source, family) {
            (Source::Family, TextFamily::Sans) => (TextFamily::Sans, bytes.sans()),
            (Source::Family, TextFamily::Serif) => (TextFamily::Serif, bytes.serif()),
            (Source::Mono, _) => (TextFamily::Mono, bytes.mono()?),
            _ => return None,
        };
        self.pages
            .glyph(Bytes::Family(styles), family, pixels, style, scalar, None)
    }
}

/// UI constructors for the shared prose measurements.
#[derive(Clone, Debug)]
pub struct Metrics(td_font::prose::Metrics);

impl Metrics {
    pub fn new(faces: Option<&Faces>, scale: Scale) -> Self {
        Self::from_data(faces.map(Faces::data), scale)
    }

    fn from_data(data: Option<&FontData>, scale: Scale) -> Self {
        Self(td_font::prose::Metrics::with_budget_provider(
            data,
            scale,
            Budget::new,
        ))
    }

    pub fn from_data_in(data: Option<&FontData>, scale: Scale, budget: &Budget) -> Self {
        Self(td_font::prose::Metrics::from_data_in(data, scale, budget))
    }

    pub fn new_in(faces: Option<&Faces>, scale: Scale, budget: &Budget) -> Self {
        Self::from_data_in(faces.map(Faces::data), scale, budget)
    }
}

impl Metrics {
    pub(crate) fn data(&self) -> Option<&FontData> {
        self.0.data()
    }
    pub fn scale(&self) -> Scale {
        self.0.scale()
    }
    pub fn proportional(&self) -> bool {
        self.0.proportional()
    }
    pub fn line(&self) -> LineBox {
        self.0.line()
    }
    pub fn line_at(&self, size: Size) -> LineBox {
        self.0.line_at(size)
    }
    pub fn top_at(&self, size: Size, baseline: i64) -> i64 {
        self.0.top_at(size, baseline)
    }
    pub fn reach_at(&self, size: Size) -> Reach {
        self.0.reach_at(size)
    }
    pub fn advance(&mut self, family: TextFamily, style: Style, scalar: char) -> u32 {
        self.0.advance(family, style, scalar)
    }
    pub fn advance_at(
        &mut self,
        size: Size,
        family: TextFamily,
        style: Style,
        scalar: char,
    ) -> u32 {
        self.0.advance_at(size, family, style, scalar)
    }
    pub fn source(&mut self, family: TextFamily, style: Style, scalar: char) -> Source {
        self.0.source(family, style, scalar)
    }
    pub fn width(&mut self, family: TextFamily, style: Style, text: &str) -> u32 {
        self.0.width(family, style, text)
    }
    pub fn width_at(&mut self, size: Size, family: TextFamily, style: Style, text: &str) -> u32 {
        self.0.width_at(size, family, style, text)
    }
}

impl core::borrow::Borrow<td_font::prose::Metrics> for Metrics {
    fn borrow(&self) -> &td_font::prose::Metrics {
        &self.0
    }
}
impl core::borrow::BorrowMut<td_font::prose::Metrics> for Metrics {
    fn borrow_mut(&mut self) -> &mut td_font::prose::Metrics {
        &mut self.0
    }
}

impl From<Metrics> for td_font::prose::Metrics {
    fn from(metrics: Metrics) -> Self {
        metrics.0
    }
}

/// Wrap runs measured with the UI's font cache and charged to `budget`.
pub fn wrap(
    metrics: &mut Metrics,
    runs: &[Run],
    width: u32,
    budget: &Budget,
) -> Result<td_alloc::BudgetVec<Line>, td_alloc::BudgetError> {
    td_draw::prose::wrap(&mut metrics.0, runs, width, budget)
}

/// Wrap at most `most` lines using the same cache and storage policy.
pub fn wrap_at_most(
    metrics: &mut Metrics,
    runs: &[Run],
    width: u32,
    most: usize,
    budget: &Budget,
) -> Result<td_alloc::BudgetVec<Line>, td_alloc::BudgetError> {
    td_draw::prose::wrap_at_most(&mut metrics.0, runs, width, most, budget)
}

pub use td_draw::prose::draw;
