//! An outline face at one pixel size: the style bytes a consumer read, the
//! cell the face's metrics give or the grid it is fitted to, and the atlas
//! its glyphs are covered into on first use. A lookup answers from the atlas; only a miss parses
//! the face, finds the glyph and covers it. Nothing here reads the
//! environment, a clock, a descriptor or the filesystem: the consumer
//! hands over the bytes.

use core::sync::atomic::{AtomicU64, Ordering};
use td_std::sync::Arc;
use td_std::vec::Vec;

use crate::atlas::{Atlas, Slot, Style};
use crate::coverage::{Mask, Rasterizer, Work, MAX_MASK_AXIS, OVERWORK};
use crate::sfnt::{Error, Font, Outline, MAX_POINTS};
use crate::style::stand_in;

pub use crate::sfnt::{Cell, FaceBytes, MAX_PIXELS_PER_EM, MIN_PIXELS_PER_EM};

pub const MAX_CELL_AXIS: usize = crate::sfnt::MAX_CELL_AXIS;

/// How a face is sized: fitted to a fixed grid cell (`Face::fit`), or at
/// a size in pixels per em, possibly fractional, on the cell its own
/// metrics give (`Face::sized`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sizing {
    Cell { width: usize, height: usize },
    PixelsPerEm(f32),
}

/// What covering a glyph uses between glyphs: the outline, the area
/// accumulator and the mask, kept so a steady state allocates nothing.
/// A face holds its own; faces covering in turn may share one
/// (`Face::glyph_with`).
#[derive(Clone, Debug, Default)]
pub struct Scratch {
    rasterizer: Rasterizer,
    outline: Outline,
    mask: Mask,
}

// Supplied only by the crate library. The compositor and recipe
// evaluator mount this file without the CFF interpreter.
type CffOutline = fn(&Font<'_>, u16, f32, &mut Outline, &mut Work) -> Result<(), Error>;

#[derive(Clone, Debug)]
pub struct Face {
    /// Unique to each face made, and each `with_slant`, within the process;
    /// a clone keeps it, since it draws the same glyphs.
    id: u64,
    regular: FaceBytes,
    cff: Option<CffOutline>,
    /// The bold, italic and bold italic styles, each with its pixels per
    /// font unit, since units per em may differ between styles.
    styles: [Option<(FaceBytes, f32)>; 3],
    /// Pixels per font unit for the regular style.
    scale: f32,
    /// The size glyphs are covered at, unrounded.
    size: f32,
    pixels_per_em: u16,
    cell: Cell,
    atlas: Atlas,
    scratch: Scratch,
}

/// A face identity, unique within the process: at one a nanosecond, the
/// count would take centuries to wrap.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A miss's fixed cost in `Work`: the parses of the face and the glyph's
/// composite components, which its points do not show.
pub const MISS_WORK: u64 = 2048;

static GLYPH_ADMISSION: crate::allocation::Alloc = crate::allocation::Alloc::UNLIMITED;

impl Face {
    /// Parses each style and derives the cell from the regular one: the
    /// rounded advance of `0` (else `M`) wide, the rounded ascender to the
    /// baseline, and the rounded descender and line gap below it.
    pub fn new(regular: Vec<u8>, bold: Option<Vec<u8>>, pixels_per_em: u16) -> Result<Self, Error> {
        if !(MIN_PIXELS_PER_EM..=MAX_PIXELS_PER_EM).contains(&pixels_per_em) {
            return Err(Error::Limit("pixels per em"));
        }
        Self::sized(
            regular.into(),
            bold.map(Arc::from),
            f32::from(pixels_per_em),
        )
    }

    /// `new` over shared style bytes at `size` pixels per em, which may be
    /// fractional: the cell is the size's rounded metrics, as `new`'s.
    pub fn sized(regular: Arc<[u8]>, bold: Option<Arc<[u8]>>, size: f32) -> Result<Self, Error> {
        let regular = FaceBytes::from(regular);
        let cell = Cell::sized(&regular, size)?;
        Self::build(regular, bold.map(FaceBytes::from), size, cell, None, None)
    }

    /// `sized` covering into `atlas`, emptied first, rather than a new
    /// one: a caller remaking faces in turn keeps their pages' storage.
    pub fn sized_in(
        mut atlas: Atlas,
        regular: Arc<[u8]>,
        bold: Option<Arc<[u8]>>,
        size: f32,
    ) -> Result<Self, Error> {
        atlas.reset();
        let regular = FaceBytes::from(regular);
        let cell = Cell::sized(&regular, size)?;
        Self::build(
            regular,
            bold.map(FaceBytes::from),
            size,
            cell,
            Some(atlas),
            None,
        )
    }

    /// A page's own font at `size` pixels per em, covering into `atlas`,
    /// emptied first: one style, drawn from the pen on a prose line, so
    /// its cell is not laid on (`Cell::page`: a font with neither `0` nor
    /// `M`, as an icon font is, takes half an em as its width, and one
    /// whose line box is empty an em as its height).
    pub(crate) fn page_by(
        mut atlas: Atlas,
        regular: FaceBytes,
        size: f32,
        cff: CffOutline,
    ) -> Result<Self, Error> {
        atlas.reset();
        let cell = Cell::page(&regular, size)?;
        Self::build(regular, None, size, cell, Some(atlas), Some(cff))
    }

    /// `fit` or `sized`, as `sizing` asks.
    pub fn with_sizing(
        regular: Arc<[u8]>,
        bold: Option<Arc<[u8]>>,
        sizing: Sizing,
    ) -> Result<Self, Error> {
        Self::with_sizing_bytes(regular.into(), bold.map(FaceBytes::from), sizing)
    }

    fn with_sizing_bytes(
        regular: FaceBytes,
        bold: Option<FaceBytes>,
        sizing: Sizing,
    ) -> Result<Self, Error> {
        match sizing {
            Sizing::Cell { width, height } => Self::fit_bytes(regular, bold, width, height),
            Sizing::PixelsPerEm(size) => {
                let cell = Cell::sized(&regular, size)?;
                Self::build(regular, bold, size, cell, None, None)
            }
        }
    }

    /// This face's styles again at another sizing, with an empty atlas.
    pub fn resized(&self, sizing: Sizing) -> Result<Self, Error> {
        let [bold, italic, bold_italic] = &self.styles;
        let bytes =
            |style: &Option<(FaceBytes, f32)>| style.as_ref().map(|(bytes, _)| bytes.clone());
        Self::with_sizing_bytes(self.regular.clone(), bytes(bold), sizing)?
            .with_slant_bytes(bytes(italic), bytes(bold_italic))
    }

    /// A face fitted to a fixed `width` by `height` grid cell, so text laid
    /// out on that grid needs no other change: the largest size, fractional,
    /// whose advance fits the width and whose em fits the height, so a
    /// width-bound advance fills the cell and full-cell glyphs meet their
    /// neighbours. The advance is centred across the cell and the line box
    /// (ascender to descender) down it, the baseline below the cell if that
    /// is where centring puts it; what the line box holds past the cell's
    /// height is clipped with it. A bold style is covered at the same
    /// size, scaled by its own units per em.
    pub fn fit(
        regular: Arc<[u8]>,
        bold: Option<Arc<[u8]>>,
        width: usize,
        height: usize,
    ) -> Result<Self, Error> {
        Self::fit_bytes(regular.into(), bold.map(FaceBytes::from), width, height)
    }

    fn fit_bytes(
        regular: FaceBytes,
        bold: Option<FaceBytes>,
        width: usize,
        height: usize,
    ) -> Result<Self, Error> {
        if width == 0 || height == 0 {
            return Err(Error::Malformed("cell metrics"));
        }
        let font = Font::parse(&regular)?;
        let units_per_em = f64::from(font.units_per_em());
        let advance = f64::from(font.cell_advance().ok_or(Error::Missing("cell advance"))?);
        if advance == 0.0 {
            return Err(Error::Malformed("cell metrics"));
        }
        let pixels_per_em = (width as f64 * units_per_em / advance)
            .min(height as f64)
            .min(f64::from(MAX_PIXELS_PER_EM));
        let scale = pixels_per_em / units_per_em;
        let pen = crate::math::round((width as f64 - advance * scale) / 2.0).max(0.0);
        let middle = (f64::from(font.ascender()) + f64::from(font.descender())) / 2.0;
        // Below the cell when a tall line box leans up: centring decides
        // what is clipped, and the raster clips to the cell.
        let baseline = crate::math::round(height as f64 / 2.0 + middle * scale).max(0.0);
        let cell = Cell {
            width,
            height,
            baseline: baseline as usize,
            pen: pen as usize,
        };
        let pixels_per_em = pixels_per_em as f32;
        let range = f32::from(MIN_PIXELS_PER_EM)..=f32::from(MAX_PIXELS_PER_EM);
        if !range.contains(&pixels_per_em) {
            return Err(Error::Limit("pixels per em"));
        }
        Self::build(regular, bold, pixels_per_em, cell.bounded()?, None, None)
    }

    fn build(
        regular: FaceBytes,
        bold: Option<FaceBytes>,
        pixels_per_em: f32,
        cell: Cell,
        atlas: Option<Atlas>,
        cff: Option<CffOutline>,
    ) -> Result<Self, Error> {
        let scale = if cff.is_some() {
            pixels_per_em / f32::from(Font::page_metrics(&regular)?.units_per_em())
        } else {
            scale_of(&regular, pixels_per_em)?
        };
        let bold = bold
            .map(|bold| scale_of(&bold, pixels_per_em).map(|scale| (bold, scale)))
            .transpose()?;
        // Validate both styles before requesting a new page.
        let atlas = match atlas {
            Some(atlas) => atlas,
            None => Atlas::new(&GLYPH_ADMISSION)?,
        };
        Ok(Self {
            id: next_id(),
            regular,
            cff,
            styles: [bold, None, None],
            scale,
            size: pixels_per_em,
            pixels_per_em: crate::math::round32(pixels_per_em) as u16,
            cell,
            atlas,
            scratch: Scratch::default(),
        })
    }

    /// The face's atlas, its page's storage for another face
    /// (`sized_in`).
    pub fn into_atlas(self) -> Atlas {
        self.atlas
    }

    /// This face with italic and bold italic styles, covered at its size
    /// on its cell, and its atlas emptied. Either may be absent; a slanted
    /// style the face lacks draws upright.
    pub fn with_slant(
        self,
        italic: Option<Arc<[u8]>>,
        bold_italic: Option<Arc<[u8]>>,
    ) -> Result<Self, Error> {
        self.with_slant_bytes(
            italic.map(FaceBytes::from),
            bold_italic.map(FaceBytes::from),
        )
    }

    fn with_slant_bytes(
        mut self,
        italic: Option<FaceBytes>,
        bold_italic: Option<FaceBytes>,
    ) -> Result<Self, Error> {
        let size = self.size;
        let scaled = |bytes: Option<FaceBytes>| {
            bytes
                .map(|bytes| scale_of(&bytes, size).map(|scale| (bytes, scale)))
                .transpose()
        };
        let [_, italic_slot, bold_italic_slot] = &mut self.styles;
        *italic_slot = scaled(italic)?;
        *bold_italic_slot = scaled(bold_italic)?;
        self.id = next_id();
        // A slot covered, or found missing, before the change would
        // otherwise answer for the new styles.
        self.atlas.reset();
        Ok(self)
    }

    pub fn cell(&self) -> Cell {
        self.cell
    }

    /// The size glyphs are covered at, rounded: a fitted face's is
    /// fractional.
    pub fn pixels_per_em(&self) -> u16 {
        self.pixels_per_em
    }

    /// An identity no other face made in this process shares, but a clone,
    /// which draws the same glyphs: a cache keyed on it holds one face's
    /// pixels.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The size glyphs are covered at, unrounded.
    pub fn size(&self) -> f32 {
        self.size
    }

    pub fn atlas(&self) -> &Atlas {
        &self.atlas
    }

    /// The atlas's dirty band, taken: the rows a GPU backend uploads.
    pub fn take_dirty(&mut self) -> Option<(usize, usize)> {
        self.atlas.take_dirty()
    }

    /// The style a glyph is drawn in: the one asked for when the face has
    /// it, else bold italic falls to italic and then bold, and any style to
    /// regular.
    pub fn style(&self, bold: bool, italic: bool) -> Style {
        Style::from_flags(bold, italic).resolve(|style| self.source(style).is_some())
    }

    /// A style's bytes and scale other than the regular one's.
    fn source(&self, style: Style) -> Option<&(FaceBytes, f32)> {
        let [bold, italic, bold_italic] = &self.styles;
        match style {
            Style::Regular => None,
            Style::Bold => bold.as_ref(),
            Style::Italic => italic.as_ref(),
            Style::BoldItalic => bold_italic.as_ref(),
        }
    }

    /// The scalar's slot in `style`, as `style` resolves it from what the
    /// face has, covering it on a miss. A scalar a style lacks is covered
    /// from the regular one, and one the face lacks from its
    /// `style::stand_in`; one neither covers, or whose glyph it refuses,
    /// is recorded missing so the caller's fallback answers without another
    /// parse. A placed entry is valid until the atlas's next reset, which
    /// any later miss may cause: a caller holding entries across lookups
    /// compares `atlas().epoch()`.
    pub fn glyph(&mut self, style: Style, scalar: char) -> Slot {
        let mut scratch = core::mem::take(&mut self.scratch);
        let slot = self.glyph_with(&mut scratch, style, scalar);
        self.scratch = scratch;
        slot
    }

    /// `glyph`, covering in `scratch` rather than the face's own.
    pub fn glyph_with(&mut self, scratch: &mut Scratch, style: Style, scalar: char) -> Slot {
        self.glyph_within(scratch, &mut Work::new(u64::MAX), style, scalar)
            .unwrap_or(Slot::Missing)
    }

    /// `glyph_with` for a face whose outlines are not trusted: a miss is
    /// charged to `work`, `MISS_WORK` and what its outline and its cover
    /// cost, an outline refused as one of `MAX_POINTS`. None where `work`
    /// has too little, with no other glyph tried and nothing recorded, so
    /// a later lookup with work left covers the glyph.
    pub fn glyph_within(
        &mut self,
        scratch: &mut Scratch,
        work: &mut Work,
        style: Style,
        scalar: char,
    ) -> Option<Slot> {
        let style = style.resolve(|style| self.source(style).is_some());
        if let Some(slot) = self.atlas.get(style, scalar) {
            return Some(slot);
        }
        work.take(MISS_WORK).ok()?;
        let styled = self
            .source(style)
            .and_then(|(bytes, scale)| Some((Font::parse(bytes).ok()?, *scale)));
        let regular = Font::page_metrics(&self.regular)
            .ok()
            .map(|font| (font, self.scale));
        let Scratch {
            rasterizer,
            outline,
            mask,
        } = scratch;
        // A glyph refused for the work it takes, not one that takes the last.
        let mut spent = false;
        let covered = style.find_glyph(scalar, stand_in(scalar), |candidate, wanted| {
            if spent {
                return None;
            }
            let (font, scale) = if candidate == Style::Regular {
                regular.as_ref()?
            } else {
                styled.as_ref()?
            };
            let glyph = font.glyph(wanted)?;
            let decoded = if font.cff().is_some() {
                (self.cff?)(font, glyph, *scale, outline, work)
            } else {
                font.outline(glyph, outline)
            };
            if let Err(why) = decoded {
                spent = why == OVERWORK || work.take(MAX_POINTS as u64).is_err();
                return None;
            }
            let scale = fitted(outline, *scale);
            let covered = rasterizer.rasterize_within(&GLYPH_ADMISSION, outline, scale, work, mask);
            spent = covered == Err(OVERWORK);
            covered.ok()
        });
        if spent {
            return None;
        }
        Some(match covered {
            Some(()) => self.atlas.place(style, scalar, &scratch.mask),
            None => {
                self.atlas.record(style, scalar, Slot::Missing);
                Slot::Missing
            }
        })
    }
}

/// `scale`, or for an outline whose mask at it would pass
/// `MAX_MASK_AXIS` on an axis, the largest scale at which it fits: such a
/// glyph is covered smaller, scaled about its pen, rather than refused,
/// so its ink stays inside what its outline spans at full scale: inside
/// its advance where the outline is, and inside `prose`'s reach.
fn fitted(outline: &Outline, scale: f32) -> f32 {
    let mut bounds: Option<(f32, f32, f32, f32)> = None;
    for point in outline.points() {
        let (x, y) = (point.x, point.y);
        bounds = Some(match bounds {
            None => (x, y, x, y),
            Some((left, bottom, right, top)) => {
                (left.min(x), bottom.min(y), right.max(x), top.max(y))
            }
        });
    }
    let Some((left, bottom, right, top)) = bounds else {
        return scale;
    };
    let axis = MAX_MASK_AXIS as f32;
    let pixels =
        |low: f32, high: f32| crate::math::ceil32(high * scale) - crate::math::floor32(low * scale);
    if pixels(left, right) <= axis && pixels(bottom, top) <= axis {
        return scale;
    }
    // Two pixels short of the axis, for the floor and the ceiling.
    let extent = (right - left).max(top - bottom);
    if extent > 0.0 && extent.is_finite() {
        scale.min((axis - 2.0) / extent)
    } else {
        scale
    }
}

/// Pixels per font unit at `pixels_per_em` for the face in `bytes`.
fn scale_of(bytes: &[u8], pixels_per_em: f32) -> Result<f32, Error> {
    Font::parse(bytes).map(|font| pixels_per_em / f32::from(font.units_per_em()))
}
