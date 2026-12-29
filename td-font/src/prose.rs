//! Shared style bytes for proportional prose and its monospace fallback.
use crate::family::{Advance, Family, FamilyLines, Measured, Monospace};
use crate::metrics::{pixels, BitmapCell, LineBox, Reach, UNIT};
use td_alloc::Budget;
mod cache;
mod cff;
mod page;
use crate::metrics::InkBounds;
use crate::sfnt::{Cell, Error, Font};
use crate::style::Style;
use cache::Glyph;
pub use page::{PageFaces, MAX_PAGE_FACES};
use td_std::sync::Arc;

/// Which faces a glyph is drawn from. `Cell` is the grid every widget
/// lays text out on; the others are prose (`prose`): drawn from the pen
/// at the glyph's `x` with the prose line's baseline below its `y`, at the
/// glyph's `prose::Size`, and clipped only by the draw's clip. A raster
/// without the prose faces draws a prose glyph as a `Cell` one.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum TextFamily {
    #[default]
    Cell,
    Sans,
    Serif,
    /// The monospace face's outlines on a prose line, for code in prose.
    Mono,
    /// A page's own font at its place among `PageFaces` (td-font's
    /// DESIGN.md, "Page fonts"); Sans where it does not map a scalar.
    Page(u8),
}

impl TextFamily {
    /// A number for each family, distinct for each page font's place.
    pub fn code(self) -> u32 {
        match self {
            Self::Cell => 0,
            Self::Sans => 1,
            Self::Serif => 2,
            Self::Mono => 3,
            Self::Page(place) => 4 + u32::from(place),
        }
    }
}

/// The prose size in pixels per em at scale one; the device size is the
/// scale times it.
pub const SIZE: u16 = 16;
/// The least prose size a glyph may name, in device pixels per em: the
/// outline face's least, at which a Latin x-height is three pixels.
pub const MIN_SIZE: u16 = 6;
/// The greatest prose size a glyph may name, in device pixels per em: a
/// 64-pixel heading at scale three, 96 at two. An atlas page holds 44 to
/// 58 Latin glyphs of Noto at it.
pub const MAX_SIZE: u16 = 192;
/// The largest scale `Scale` admits, at which `Faces::new` checks a face
/// still sizes.
pub const MAX_SCALE: u8 = 4;

/// The optional bold, italic and bold italic files in order.
pub type OtherStyles = [Option<Arc<[u8]>>; 3];

/// One family's style bytes: the regular, then bold, italic and bold
/// italic as it has them.
#[derive(Clone, Debug)]
pub struct Styles {
    regular: Arc<[u8]>,
    others: OtherStyles,
}

impl Styles {
    /// Every style parsed, and the face sized at the least and greatest
    /// prose sizes and the prose size at the least and greatest scales, so
    /// a face that exists sizes at every size a glyph may name.
    fn checked(regular: Arc<[u8]>, others: OtherStyles) -> Result<Self, (Style, Error)> {
        let styles = Self { regular, others };
        for style in [
            Style::Regular,
            Style::Bold,
            Style::Italic,
            Style::BoldItalic,
        ] {
            if let Some(bytes) = styles.family().bytes(style) {
                Font::parse(bytes).map_err(|why| (style, why))?;
            }
        }
        for pixels in [SIZE, SIZE * u16::from(MAX_SCALE), MIN_SIZE, MAX_SIZE] {
            Cell::sized(&styles.regular, f32::from(pixels)).map_err(|why| (Style::Regular, why))?;
        }
        Ok(styles)
    }

    pub fn family(&self) -> Family<'_> {
        let [bold, italic, bold_italic] = &self.others;
        Family {
            regular: &self.regular,
            bold: bold.as_deref(),
            italic: italic.as_deref(),
            bold_italic: bold_italic.as_deref(),
        }
    }

    /// Shared regular, bold, italic and bold italic file handles.
    pub fn styles(&self) -> (&Arc<[u8]>, &OtherStyles) {
        (&self.regular, &self.others)
    }

    /// Validate all four styles in order, reporting the family on failure.
    pub fn complete(
        family: TextFamily,
        [regular, bold, italic, bold_italic]: [Arc<[u8]>; 4],
    ) -> Result<Self, Refused> {
        Self::checked(regular, [Some(bold), Some(italic), Some(bold_italic)]).map_err(
            |(style, error)| Refused {
                family,
                style,
                error,
            },
        )
    }
}

/// Validated font bytes shared by measurement and raster faces.
#[derive(Clone, Debug)]
pub struct FontData {
    sans: Styles,
    serif: Styles,
    mono: Option<Styles>,
    wide: &'static [[u8; 36]],
    /// The page fonts a `Metrics` measures (`Metrics::set_page`). Data
    /// built for faces holds none, so a scale's metrics made from it
    /// start without any until given a page's.
    page: PageFaces,
}

/// A family's style `Faces::new` refused, and why.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Refused {
    pub family: TextFamily,
    pub style: Style,
    pub error: Error,
}

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:?} {:?}: {}", self.family, self.style, self.error)
    }
}

impl core::error::Error for Refused {}

pub type StyleBytes = (Arc<[u8]>, OtherStyles);

impl FontData {
    /// Validate Sans and Serif in regular, bold, italic and bold italic order.
    pub fn new(sans: [Arc<[u8]>; 4], serif: [Arc<[u8]>; 4]) -> Result<Self, Refused> {
        Ok(Self::from_families(
            Styles::complete(TextFamily::Sans, sans)?,
            Styles::complete(TextFamily::Serif, serif)?,
        ))
    }

    pub fn from_families(sans: Styles, serif: Styles) -> Self {
        Self {
            sans,
            serif,
            mono: None,
            wide: &[],
            page: PageFaces::default(),
        }
    }

    /// The page fonts it measures.
    pub fn page(&self) -> &PageFaces {
        &self.page
    }

    /// Add a static 16×16 fallback ordered by big-endian scalar number.
    /// Each four-byte key precedes 16 MSB-first rows of two bytes each.
    pub fn with_wide(mut self, wide: &'static [[u8; 36]]) -> Self {
        self.wide = wide;
        self
    }

    pub fn wide_glyph(&self, scalar: char) -> Option<&'static [[u8; 2]; CELL_HEIGHT]> {
        let key = (scalar as u32).to_be_bytes();
        let at = self
            .wide
            .binary_search_by_key(&key, |entry| {
                entry.first_chunk::<4>().copied().unwrap_or_default()
            })
            .ok()?;
        let rows = self.wide.get(at)?.get(4..)?.as_chunks::<2>().0;
        rows.try_into().ok()
    }

    pub fn sans(&self) -> &Styles {
        &self.sans
    }
    pub fn serif(&self) -> &Styles {
        &self.serif
    }
    pub fn mono(&self) -> Option<&Styles> {
        self.mono.as_ref()
    }

    pub fn with_mono(mut self, styles: impl Into<StyleBytes>) -> Result<Self, Error> {
        self.set_mono(styles)?;
        Ok(self)
    }

    /// Replace the monospace family only after every supplied style passes.
    pub fn set_mono(&mut self, styles: impl Into<StyleBytes>) -> Result<(), Error> {
        let (regular, others) = styles.into();
        self.mono = Some(Styles::checked(regular, others).map_err(|(_, why)| why)?);
        Ok(())
    }
}
/// What the raster refuses: an argument outside its contract, or a size
/// past a ceiling. Validation precedes every write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeometryError {
    InvalidArgument,
    Limit,
}

impl core::fmt::Display for GeometryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::InvalidArgument => "invalid-argument",
            Self::Limit => "limit",
        })
    }
}

impl core::error::Error for GeometryError {}

/// An integer scale, 1 through 4, applied to every cell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scale(u8);

impl Default for Scale {
    fn default() -> Self {
        Self(1)
    }
}

impl Scale {
    pub fn new(value: u8) -> Result<Self, GeometryError> {
        if !(1..=MAX_SCALE).contains(&value) {
            return Err(GeometryError::InvalidArgument);
        }
        Ok(Self(value))
    }
    pub fn value(self) -> usize {
        usize::from(self.0)
    }
}

pub const CELL_WIDTH: usize = 8;
pub const CELL_HEIGHT: usize = 16;
/// The bitmap face's baseline below its cell's top: Unifont's 16 rows hold
/// 14 above it and 2 below.
pub const CELL_BASELINE: usize = 14;
const BITMAP: BitmapCell = BitmapCell {
    width: CELL_WIDTH as u16,
    height: CELL_HEIGHT as u16,
    baseline: CELL_BASELINE as u16,
};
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
    pub fn fixed(self) -> Option<u16> {
        (self.0 != 0).then_some(u16::from(self.0))
    }
}

/// The prose size at `scale`, in pixels per em.
pub fn default_pixels(scale: Scale) -> u16 {
    SIZE.saturating_mul(u16::try_from(scale.value()).unwrap_or(1))
}

/// The bitmap face's whole scale for prose at `pixels` per em: its 16-row
/// em nearest the size, at least one; the surface's scale at the prose
/// size.
pub fn bitmap_scale(pixels: u16) -> usize {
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
    Wide,
    Invisible,
    /// A page's own font (`TextFamily::Page`), which maps the scalar.
    Page,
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
    /// The page fonts' outline bounds, by place (`reach_at`).
    page_ink: [Option<InkBounds>; MAX_PAGE_FACES],
    measures: cache::Cache,
}

impl Metrics {
    /// Measures a page's own fonts from now on, in place of those given
    /// before, forgetting what it measured unless they are the very same.
    /// Without proportional faces it measures the cell still.
    pub fn set_page(&mut self, page: &PageFaces) {
        let Some(bytes) = &mut self.bytes else {
            return;
        };
        if bytes.page.same(page) {
            return;
        }
        bytes.page = page.clone();
        self.page_ink = page_ink(page);
        self.measures.clear();
    }

    pub fn from_data_in(data: Option<&FontData>, scale: Scale, budget: &Budget) -> Self {
        Self::from_data(data, scale, cache::Cache::new(budget))
    }

    /// Request a budget on the first cache miss. The argument to the provider
    /// is the maximum storage needed for a full cache and its replacement.
    pub fn with_budget_provider(
        data: Option<&FontData>,
        scale: Scale,
        provide: fn(usize) -> Result<Budget, td_alloc::BudgetError>,
    ) -> Self {
        Self::from_data(data, scale, cache::Cache::deferred(provide))
    }

    pub fn data(&self) -> Option<&FontData> {
        self.bytes.as_ref()
    }
    /// Measure shared bytes without constructing a raster face.
    fn from_data(bytes: Option<&FontData>, scale: Scale, measures: cache::Cache) -> Self {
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
        let bytes = line.and(bytes).cloned();
        let page_ink = bytes
            .as_ref()
            .map_or([None; MAX_PAGE_FACES], |bytes| page_ink(&bytes.page));
        Self {
            scale,
            bytes,
            lines,
            line: line.unwrap_or(cell),
            mono,
            page_ink,
            measures,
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
        let (line, bitmap) = (self.line_at(size), BITMAP.line_at(pixels));
        let families = self.lines.ink_reach(line, pixels, bitmap);
        let page = line.ink_reach(
            self.page_ink
                .iter()
                .copied()
                .map_while(core::convert::identity),
            pixels,
            bitmap,
        );
        Reach {
            above: families.above.max(page.above),
            below: families.below.max(page.below),
        }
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

    /// A snapshot of which scalars have no ink or advance. A painter
    /// can skip them while the metrics replay a run's advances.
    pub fn invisible(&self, family: TextFamily) -> impl Fn(char) -> bool + use<> {
        let enabled =
            family != TextFamily::Cell && self.data().is_some_and(|bytes| !bytes.wide.is_empty());
        move |scalar| {
            enabled
                && matches!(scalar,
                    '\u{061c}' | '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
                    '\u{2066}'..='\u{2069}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'
                )
        }
    }

    /// Which face draws `scalar` in `family` and `style`, at every size:
    /// the family's style, else its regular; else the monospace face in
    /// its style or regular, or its stand-in; else the bitmap face.
    /// `Mono` starts at the monospace face; a `Cell` glyph, or any without
    /// proportional faces, is the cell's.
    pub fn source(&mut self, family: TextFamily, style: Style, scalar: char) -> Source {
        match self.measure(family, style, scalar).map(|(glyph, _)| glyph) {
            None => Source::Cell,
            Some(Glyph::Page(_)) => Source::Page,
            Some(Glyph::Wide) => Source::Wide,
            Some(Glyph::Invisible) => Source::Invisible,
            Some(Glyph::Measured(Measured::Family { .. })) => Source::Family,
            Some(Glyph::Measured(Measured::Mono(_))) => Source::Mono,
            Some(Glyph::Measured(Measured::Bitmap)) => Source::Bitmap,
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
        if self.invisible(family)(scalar) {
            return Some((Glyph::Invisible, 0));
        }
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
        let pixels = default_pixels(scale);
        // A page's font where it maps the scalar; elsewhere Sans's.
        if let TextFamily::Page(place) = family {
            let in_page = bytes.page.get(place).and_then(|bytes| {
                let font = Font::page_metrics(bytes).ok()?;
                Some(Advance {
                    units: font.advance(font.glyph(scalar)?)?,
                    units_per_em: font.units_per_em(),
                })
            });
            if let Some(advance) = in_page {
                return (Glyph::Page(advance), advance.at(pixels));
            }
        }
        let styles = match family {
            TextFamily::Sans | TextFamily::Page(_) => Some(bytes.sans()),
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
        let glyph = if glyph == Measured::Bitmap && bytes.wide_glyph(scalar).is_some() {
            Glyph::Wide
        } else {
            Glyph::Measured(glyph)
        };
        (glyph, glyph.at(pixels, BITMAP.advance_at(pixels)))
    }
}

/// Each page font's outline bounds, by place.
fn page_ink(page: &PageFaces) -> [Option<InkBounds>; MAX_PAGE_FACES] {
    core::array::from_fn(|place| {
        let font = Font::page_metrics(page.get(u8::try_from(place).ok()?)?).ok()?;
        Some(InkBounds::from(&font))
    })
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
