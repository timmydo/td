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
use td_font::family::{Advance, FamilyLines, Measured, Monospace};
pub(crate) use td_font::metrics::pixels;
use td_font::metrics::BitmapCell;
pub use td_font::metrics::{LineBox, Reach, UNIT};
mod cache;
mod items;
mod pages;
mod wrap;
pub use items::Items;
use std::ops::Range;
use std::sync::Arc;
pub use wrap::{wrap, wrap_at_most, Line, Piece, Placed};

use crate::atlas::{Atlas, Slot, Style, PAGE_HEIGHT, PAGE_WIDTH};
use crate::face::Face;
use crate::raster::{Draw, GlyphStyle, Primitive, Rect, Scale, TextFamily};
use crate::sfnt::Error;
use crate::typeface::Typeface;
use crate::{CELL_HEIGHT, CELL_WIDTH};

pub use td_font::prose::{FontData, Refused, MAX_SIZE, MIN_SIZE, SIZE};
use td_font::prose::{Styles, MAX_SCALE};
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
/// rows, their array's capacity at most twice their count.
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
/// The bitmap face's baseline below its cell's top: Unifont's 16 rows hold
/// 14 above it and 2 below.
pub const CELL_BASELINE: usize = 14;
const BITMAP: BitmapCell = BitmapCell {
    width: CELL_WIDTH as u16,
    height: CELL_HEIGHT as u16,
    baseline: CELL_BASELINE as u16,
};
/// How far left of its pen a glyph's ink may hang and still be drawn by
/// `draw`: one em of the prose size at the largest scale. A glyph of
/// another `Size` hangs as far as `overhang` says.
pub const OVERHANG: u32 = SIZE as u32 * MAX_SCALE as u32;
/// Measurements `Metrics` holds before it forgets them all and starts
/// again, so its memory is bounded whatever text it measures.
pub const MAX_MEASURES: usize = 8192;
/// A prose glyph's size: `DEFAULT`, the prose size `SIZE` at the
/// surface's scale, or a whole number of device pixels per em within
/// `MIN_SIZE` and `MAX_SIZE`, which does not move with the scale. A size
/// equal to the default at a raster's scale draws exactly as the default.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Size(u8);

// A size is one byte, so a `GlyphStyle` naming one is no larger than one
// without: wrapping copies a style with every glyph.
const _: () = assert!(MAX_SIZE <= u8::MAX as u16);

impl Size {
    /// The prose size at the surface's scale.
    pub const DEFAULT: Self = Self(0);

    /// `pixels` device pixels per em, refused outside `MIN_SIZE` and
    /// `MAX_SIZE` as `Error::Limit("prose size")`.
    pub fn new(pixels: u32) -> Result<Self, Error> {
        u16::try_from(pixels)
            .ok()
            .filter(|pixels| (MIN_SIZE..=MAX_SIZE).contains(pixels))
            .and_then(|pixels| u8::try_from(pixels).ok())
            .map(Self)
            .ok_or(Error::Limit("prose size"))
    }

    /// `pixels` device pixels per em brought within `MIN_SIZE` and
    /// `MAX_SIZE`.
    pub fn clamped(pixels: u32) -> Self {
        let pixels = pixels.clamp(u32::from(MIN_SIZE), u32::from(MAX_SIZE));
        Self(u8::try_from(pixels).unwrap_or(u8::MAX))
    }

    pub fn is_default(self) -> bool {
        self.0 == 0
    }

    /// Device pixels per em at `scale`.
    pub fn pixels(self, scale: Scale) -> u16 {
        match self.0 {
            0 => default_pixels(scale),
            pixels => u16::from(pixels),
        }
    }

    /// Device pixels per em at any scale, or none for the default.
    fn fixed(self) -> Option<u16> {
        (self.0 != 0).then_some(u16::from(self.0))
    }
}

/// How far left of its pen a glyph of `size` may hang its ink at `scale`,
/// and so how far past a clip `draw` streams it: one em, in pixels.
pub fn overhang(size: Size, scale: Scale) -> u32 {
    u32::from(size.pixels(scale))
}

/// The prose size at `scale`, in pixels per em.
fn default_pixels(scale: Scale) -> u16 {
    SIZE.saturating_mul(u16::try_from(scale.value()).unwrap_or(1))
}

/// The bitmap face's whole scale for prose at `pixels` per em: its 16-row
/// em nearest the size, at least one; the surface's scale at the prose
/// size.
pub(crate) fn bitmap_scale(pixels: u16) -> usize {
    BITMAP.scale_at(pixels) as usize
}

/// Which face draws a scalar: the cell (no prose faces, or a `Cell`
/// glyph), the prose family in its style or regular, the monospace face
/// (its stand-in included), or the bitmap face.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Cell,
    Family,
    Mono,
    Bitmap,
}

fn face_in(styles: &Styles, atlas: Atlas, pixels: u16) -> Result<Face, Error> {
    let (regular, [bold, italic, bold_italic]) = styles.styles();
    Face::sized_in(atlas, regular.clone(), bold.clone(), f32::from(pixels))?
        .with_slant(italic.clone(), bold_italic.clone())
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

    pub fn with_mono(self, typeface: &Typeface) -> Result<Self, Error> {
        self.bytes.with_mono(typeface).map(Self::from_data)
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
    /// if one is refused there, which `new`'s checks rule out.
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
            sans: face_in(bytes.sans(), Atlas::new(), pixels)?,
            serif: face_in(bytes.serif(), Atlas::new(), pixels)?,
            mono: bytes
                .mono()
                .map(|mono| face_in(mono, Atlas::new(), pixels))
                .transpose()?,
            pages: pages::Pages::default(),
        })
    }

    /// `scalar`'s slot in `style` from the face `source` names for a
    /// glyph of `family` at `pixels` per em, with the atlas it is on: the
    /// scale's own face at its prose size, else one on the pages of other
    /// sizes, made when none holds it. None when there is no such face.
    pub(crate) fn glyph(
        &mut self,
        (source, family): (Source, TextFamily),
        pixels: u16,
        style: Style,
        scalar: char,
    ) -> Option<(Slot, &Atlas)> {
        if pixels == default_pixels(self.metrics.scale) {
            let face = match (source, family) {
                (Source::Family, TextFamily::Sans) => Some(&mut self.sans),
                (Source::Family, TextFamily::Serif) => Some(&mut self.serif),
                (Source::Mono, _) => self.mono.as_mut(),
                _ => None,
            }?;
            let slot = face.glyph(style, scalar);
            return Some((slot, face.atlas()));
        }
        let bytes = self.metrics.bytes.as_ref()?;
        let (family, styles) = match (source, family) {
            (Source::Family, TextFamily::Sans) => (TextFamily::Sans, bytes.sans()),
            (Source::Family, TextFamily::Serif) => (TextFamily::Serif, bytes.serif()),
            (Source::Mono, _) => (TextFamily::Mono, bytes.mono()?),
            _ => return None,
        };
        self.pages.glyph(styles, family, pixels, style, scalar)
    }
}

/// What a prose consumer measures with at one scale: each scalar's
/// advance in `UNIT`s of a pixel, from the face that draws it, and the
/// line box, at the prose size or another `Size`. Built from the faces a
/// raster draws with, so measuring and drawing agree; without them it
/// answers the cell at every size.
#[derive(Clone, Debug)]
pub struct Metrics {
    scale: Scale,
    bytes: Option<FontData>,
    lines: FamilyLines,
    /// The line box at the prose size, or the cell's.
    line: LineBox,
    /// The monospace face's one advance and its units per em.
    mono: Option<Advance>,
    measures: cache::Cache,
}

impl Metrics {
    /// The metrics of `faces` at `scale`, or of the cell without them.
    pub fn new(faces: Option<&Faces>, scale: Scale) -> Self {
        Self::from_data(faces.map(Faces::data), scale)
    }

    /// Measures using a caller's shared budget for the optional cache.
    /// Cache admission failure falls back to the same uncached measurements.
    pub fn new_in(faces: Option<&Faces>, scale: Scale, budget: &Budget) -> Self {
        Self::from_data_in(faces.map(Faces::data), scale, budget)
    }

    pub fn from_data_in(data: Option<&FontData>, scale: Scale, budget: &Budget) -> Self {
        let mut out = Self::from_data(data, scale);
        out.measures = cache::Cache::new(budget);
        out
    }

    /// Measure shared bytes without constructing a raster face.
    fn from_data(bytes: Option<&FontData>, scale: Scale) -> Self {
        let cell = LineBox {
            height: (CELL_HEIGHT * scale.value()) as u32,
            baseline: (CELL_BASELINE * scale.value()) as u32,
        };
        let lines = bytes.map_or_else(FamilyLines::default, |bytes| {
            FamilyLines::new(
                bytes.sans().family(),
                bytes.serif().family(),
                bytes.mono().map(Styles::family),
            )
        });
        let line = lines.line_at(default_pixels(scale));
        let mono = bytes
            .and_then(|bytes| bytes.mono())
            .and_then(|mono| mono.family().cell_advance());
        Self {
            scale,
            bytes: line.and(bytes).cloned(),
            lines,
            line: line.unwrap_or(cell),
            mono,
            measures: cache::Cache::default(),
        }
    }

    pub fn scale(&self) -> Scale {
        self.scale
    }

    /// Whether it measures proportional faces rather than the cell.
    pub fn proportional(&self) -> bool {
        self.bytes.is_some()
    }

    /// The line box: the cell's, `CELL_HEIGHT` at the scale with the
    /// bitmap face's baseline, without proportional faces.
    pub fn line(&self) -> LineBox {
        self.line
    }

    /// The line box at `size`: from the higher of Sans's and Serif's
    /// regular ascenders to the lower of their descenders, each summed in
    /// `UNIT`s at the size and rounded once; the cell's at every size
    /// without proportional faces.
    pub fn line_at(&self, size: Size) -> LineBox {
        match (&self.bytes, size.fixed()) {
            (Some(_), Some(pixels)) => self.lines.line_at(pixels).unwrap_or(self.line),
            _ => self.line,
        }
    }

    /// The top a glyph of `size` is drawn at (a `Glyph`'s `y`) for its
    /// baseline to fall at `baseline`: what aligns glyphs of several sizes
    /// on one baseline.
    pub fn top_at(&self, size: Size, baseline: i64) -> i64 {
        baseline.saturating_sub(i64::from(self.line_at(size).baseline))
    }

    /// How far ink of a glyph of `size` may reach past its line box
    /// (`line_at`): every face's highest and lowest reach as its `head`
    /// states them at the size, a pixel more for coverage's rounding, and
    /// the bitmap face's cell at its scale for the size; none without
    /// proportional faces, whose cell is the line. A consumer culling by
    /// line boxes widens them by it.
    pub fn reach_at(&self, size: Size) -> Reach {
        if self.bytes.is_none() {
            return Reach::default();
        }
        let pixels = size.pixels(self.scale);
        self.lines
            .ink_reach(self.line_at(size), pixels, BITMAP.line_at(pixels))
    }

    /// `scalar`'s advance in `family` and `style`, in `UNIT`s of a pixel:
    /// that of the face that draws it, `CELL_WIDTH` at the scale for the
    /// cell and the bitmap face.
    pub fn advance(&mut self, family: TextFamily, style: Style, scalar: char) -> u32 {
        self.measure(family, style, scalar)
            .map_or(self.cell_width(), |(_, width)| width)
    }

    /// `advance` at `size`: a family's advance in its units at the size's
    /// pixels per em, unhinted, rounded to a `UNIT`; the monospace face's
    /// one advance at the size; the bitmap face's `CELL_WIDTH` at its
    /// whole scale for the size (`bitmap_scale`); the cell's at the
    /// surface's scale whatever the size.
    #[inline]
    pub fn advance_at(
        &mut self,
        size: Size,
        family: TextFamily,
        style: Style,
        scalar: char,
    ) -> u32 {
        let Some((glyph, default_advance)) = self.measure(family, style, scalar) else {
            return self.cell_width();
        };
        let Some(pixels) = size.fixed() else {
            return default_advance;
        };
        if pixels == default_pixels(self.scale) {
            return default_advance;
        }
        glyph.at(pixels, BITMAP.advance_at(pixels))
    }

    /// Which face draws `scalar` in `family` and `style`, at every size:
    /// the family's style, else its regular; else the monospace face in
    /// its style or regular, or its stand-in; else the bitmap face.
    /// `Mono` starts at the monospace face; a `Cell` glyph, or any without
    /// proportional faces, is the cell's.
    pub fn source(&mut self, family: TextFamily, style: Style, scalar: char) -> Source {
        match self.measure(family, style, scalar).map(|(glyph, _)| glyph) {
            None => Source::Cell,
            Some(Measured::Family { .. }) => Source::Family,
            Some(Measured::Mono(_)) => Source::Mono,
            Some(Measured::Bitmap) => Source::Bitmap,
        }
    }

    /// The width in pixels of `text` set in one run from a pen at zero:
    /// its advances summed in `UNIT`s, then rounded.
    pub fn width(&mut self, family: TextFamily, style: Style, text: &str) -> u32 {
        let total = text.chars().fold(0u64, |total, scalar| {
            total.saturating_add(u64::from(self.advance(family, style, shown(scalar))))
        });
        pixels(total)
    }

    /// `width` at `size`.
    pub fn width_at(&mut self, size: Size, family: TextFamily, style: Style, text: &str) -> u32 {
        let total = text.chars().fold(0u64, |total, scalar| {
            let advance = self.advance_at(size, family, style, shown(scalar));
            total.saturating_add(u64::from(advance))
        });
        pixels(total)
    }

    fn cell_width(&self) -> u32 {
        (CELL_WIDTH * self.scale.value()) as u32 * UNIT
    }

    fn measure(&mut self, family: TextFamily, style: Style, scalar: char) -> Option<cache::Value> {
        if family == TextFamily::Cell {
            return None;
        }
        let bytes = self.bytes.as_ref()?;
        let key = (family, style, scalar);
        if let Some(value) = self.measures.get(key) {
            return Some(value);
        }
        let value = Self::measure_anew(bytes, self.mono, self.scale, key);
        self.measures.insert(key, value);
        Some(value)
    }

    #[cold]
    fn measure_anew(
        bytes: &FontData,
        mono: Option<Advance>,
        scale: Scale,
        key: cache::Key,
    ) -> cache::Value {
        let (family, style, scalar) = key;
        let styles = match family {
            TextFamily::Sans => Some(bytes.sans()),
            TextFamily::Serif => Some(bytes.serif()),
            TextFamily::Mono | TextFamily::Cell => None,
        };
        let glyph = Measured::lookup(
            styles.map(Styles::family),
            bytes.mono().zip(mono).map(|(styles, cell)| Monospace {
                family: styles.family(),
                cell,
            }),
            style,
            scalar,
        );
        let pixels = default_pixels(scale);
        (glyph, glyph.at(pixels, BITMAP.advance_at(pixels)))
    }
}

/// The scalar prose shows for `scalar`: a tab is a space, another control
/// the replacement character, as a text run draws one.
pub fn shown(scalar: char) -> char {
    match scalar {
        '\t' => ' ',
        scalar if scalar.is_control() => '\u{fffd}',
        scalar => scalar,
    }
}

/// A piece of styled text handed to `wrap`: its glyphs' style, family
/// included, and a tag of the caller's that comes back on every piece of
/// it (a link's index, say).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Run<'a> {
    pub text: &'a str,
    pub style: GlyphStyle,
    pub tag: usize,
}

/// Streams `line`'s glyphs with its left at `x` and its top at `y`, each
/// in its piece's style, inside `bounds` and clipped to `damage`; nothing
/// when the two do not meet, and no glyph whose pen is past the clip's
/// right by `OVERHANG` or by the em of the line's largest `Size`,
/// whichever is more, so a glyph whose ink hangs left of its pen still
/// draws its part inside the clip and a repaint of part of a line equals
/// the whole line's inside its damage. Each glyph's line box at its size
/// has its top at `y`: glyphs of several sizes are top-aligned, not on
/// one baseline (`Metrics::top_at` places them on one).
pub fn draw(
    line: &Line,
    (x, y): (i64, i64),
    bounds: Rect,
    damage: Rect,
    sink: &mut dyn FnMut(Draw),
) {
    let Some(clip) = bounds.intersection(damage) else {
        return;
    };
    let reach = line
        .pieces
        .iter()
        .filter_map(|piece| piece.style.size.fixed())
        .map(u32::from)
        .fold(OVERHANG, u32::max);
    let right = clip
        .x
        .saturating_add(i64::from(clip.width))
        .saturating_add(i64::from(reach));
    for piece in &line.pieces {
        for placed in line.glyphs.get(piece.glyphs.clone()).unwrap_or(&[]) {
            let pen = x.saturating_add(i64::from(placed.x));
            if pen >= right {
                return;
            }
            sink(Draw {
                clip,
                primitive: Primitive::Glyph {
                    x: pen,
                    y,
                    scalar: placed.scalar,
                    style: piece.style,
                },
            });
        }
    }
}
