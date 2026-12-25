//! Clipped, allocation-free XRGB painting over the pinned 8x16 face and
//! the 4x5 hint face: the rectangle, glyph and mark primitives, the
//! integer scale, the palette td-owned chrome shares, scrollbar geometry,
//! the text-run and hint-run painters and the raster that writes them
//! into a caller-owned buffer. A program's scene composes these and
//! streams draws through [`Composition`]; nothing here reads the
//! environment, a clock or a descriptor. A raster given an outline face
//! (`with_face`) executes glyphs through its atlas instead, below the same
//! draw stream, and one given the prose faces (`with_prose`) draws a
//! prose glyph (`TextFamily`) in its proportional face.

use crate::atlas::{Entry, Slot, PAGE_WIDTH};
use crate::coverage::Work;
use crate::face::Face;
use crate::font::Font;
use crate::picture::Fitted;
use crate::prose::{bitmap_scale, AtSize, Faces, Metrics, Source, CELL_BASELINE};
use crate::theme::{Theme, SAND};
use crate::typeface::Typeface;
use crate::{CELL_HEIGHT, CELL_WIDTH};
use td_std::vec::Vec;

pub use td_draw::palette::{
    ACCENT, BORDER, BUBBLE, CHROME, INACTIVE_SELECTION, INK, LINE_NUMBER, MISSPELLED, PAPER,
    SELECTED, SUCCESS, WARNING,
};

pub use td_font::prose::{GeometryError as Error, Scale};

pub use td_draw::{
    fill, Composition, Draw, GlyphStyle, Primitive, Rect, Scrollbar, Surface, TextFamily, Weight,
    XrgbBuffer, MAX_AXIS, MAX_FRAME_BYTES,
};

pub use td_draw::{hint_run, text_run};

/// The tight RGB rows of a painted frame: `pixels` as a `Raster` over
/// `surface` at `stride` left them, three bytes per pixel, row-major, for
/// a PPM body or a page of one. Validation mirrors `Raster::new`.
pub fn rgb(pixels: &[u8], surface: Surface, stride: usize) -> Result<Vec<u8>, Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    rgb_in(&admission, pixels, surface, stride)
}

/// Validate the XRGB source before admitting tight RGB rows.
pub fn rgb_in(
    admission: &dyn td_alloc::Reservations,
    pixels: &[u8],
    surface: Surface,
    stride: usize,
) -> Result<Vec<u8>, Error> {
    copy_pixels(admission, pixels, surface, stride, &[])
}

/// Encode a padded XRGB surface directly into one admitted P6 buffer.
pub fn ppm_from_xrgb_in(
    admission: &dyn td_alloc::Reservations,
    pixels: &[u8],
    surface: Surface,
    stride: usize,
) -> Result<Vec<u8>, Error> {
    let mut scratch = [0; Surface::PPM_HEADER_BYTES];
    let header = surface.ppm_header_in(&mut scratch)?;
    copy_pixels(admission, pixels, surface, stride, header)
}

fn copy_pixels(
    admission: &dyn td_alloc::Reservations,
    pixels: &[u8],
    surface: Surface,
    stride: usize,
    header: &[u8],
) -> Result<Vec<u8>, Error> {
    surface.check_buffer(stride, pixels.len())?;
    let len = header.len() + surface.width * surface.height * 3;
    let mut out = td_alloc::filled_vec(admission, len, 0).map_err(|_| Error::Limit)?;
    let (prefix, rgb) = out.split_at_mut_checked(header.len()).ok_or(Error::Limit)?;
    prefix.copy_from_slice(header);
    for (row, target) in pixels.chunks(stride).zip(rgb.chunks_mut(surface.width * 3)) {
        for ([blue, green, red, _], pixel) in row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(target.as_chunks_mut::<3>().0)
        {
            *pixel = [*red, *green, *blue];
        }
    }
    Ok(out)
}

/// A binary PPM over rows `rgb` produced. This compatibility helper
/// copies the supplied bytes verbatim and returns empty on storage refusal.
pub fn ppm(surface: Surface, rgb: &[u8]) -> Vec<u8> {
    let admission = td_alloc::Alloc::UNLIMITED;
    copy_ppm(&admission, surface, rgb).unwrap_or_default()
}

/// Validate tight RGB rows and copy them into one admitted P6 buffer.
pub fn ppm_in(
    admission: &dyn td_alloc::Reservations,
    surface: Surface,
    rgb: &[u8],
) -> Result<Vec<u8>, Error> {
    surface.check_rgb(rgb.len())?;
    copy_ppm(admission, surface, rgb)
}

fn copy_ppm(
    admission: &dyn td_alloc::Reservations,
    surface: Surface,
    rgb: &[u8],
) -> Result<Vec<u8>, Error> {
    let mut scratch = [0; Surface::PPM_HEADER_BYTES];
    let header = surface.ppm_header_in(&mut scratch)?;
    let len = header.len().checked_add(rgb.len()).ok_or(Error::Limit)?;
    let mut out = td_alloc::filled_vec(admission, len, 0).map_err(|_| Error::Limit)?;
    let (prefix, body) = out.split_at_mut_checked(header.len()).ok_or(Error::Limit)?;
    prefix.copy_from_slice(header);
    body.copy_from_slice(rgb);
    Ok(out)
}

/// Borrow a validated cell face over the pinned bitmap and its index.
pub fn cell_font(font: &Font) -> Result<td_font::cell::CellFont<'_, Vec<u32>>, Error> {
    let (index, glyphs) = font.indexed_bitmaps();
    td_font::cell::CellFont::new(index, glyphs)
}

/// Private prefix for the mixed text frame accepted by td-gpu.
pub const RAMP_BYTES: usize = 16 * 256 * 4;

/// What covering a page's own fonts' glyphs and blending them may cost one
/// raster, in `Work`'s units, about a nanosecond each. Past it their
/// glyphs draw from the bitmap face.
pub const PAGE_FONT_WORK: u64 = 1 << 26;
/// What a pixel of such a glyph blended costs in them.
const BLEND_WORK: u64 = 2;

struct Ramps<'a> {
    table: &'a mut [u8],
    colors: [Option<(u32, u32)>; 16],
}

impl Ramps<'_> {
    fn register(&mut self, style: GlyphStyle) -> Option<u8> {
        let pair = (style.background, style.ink);
        for (i, (slot, bytes)) in self
            .colors
            .iter_mut()
            .zip(self.table.as_chunks_mut::<1024>().0.iter_mut())
            .enumerate()
        {
            if slot.is_none() {
                *slot = Some(pair);
                for (a, out) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    out.copy_from_slice(&(mix(pair.0, pair.1, a as u8) | 0xff000000).to_le_bytes());
                }
            }
            if *slot == Some(pair) {
                return Some(i as u8);
            }
        }
        None
    }
}

/// Resolve a pending mixed frame for SHM, or a span before image blending.
pub fn resolve_text(table: &[u8], pixels: &mut [[u8; 4]]) {
    for pixel in pixels {
        let [alpha, id, _, x] = *pixel;
        if x & 128 == 0 {
            let i = usize::from(u16::from_le_bytes([alpha, id & 15])) * 4;
            if let Some(color) = table.get(i..i + 4) {
                pixel.copy_from_slice(color);
            }
        }
    }
}

pub struct Raster<'pixels, 'font> {
    buffer: XrgbBuffer<'pixels>,
    ramps: Option<Ramps<'pixels>>,
    // Keep one pair per raster so alternating styles cannot churn the table.
    ramp: Option<(u32, u32, GlyphRamp)>,
    font: td_font::cell::CellFont<'font, Vec<u32>>,
    face: Option<&'font mut Face>,
    /// The prose faces at this raster's scale, when it was given them.
    prose: Option<&'font mut AtSize>,
    /// What covering and blending page fonts' glyphs may still cost.
    page_work: Work,
    /// The cell's metrics, lent when there are no prose faces.
    cell: Metrics,
    theme: &'static Theme,
}

impl<'pixels, 'font> Raster<'pixels, 'font> {
    /// Validation precedes all writes. Padding and excess storage stay intact.
    pub fn new(
        pixels: &'pixels mut [u8],
        font: &'font Font,
        surface: Surface,
        stride: usize,
    ) -> Result<Self, Error> {
        surface.check()?;
        let font = cell_font(font)?;
        Ok(Self {
            buffer: XrgbBuffer::new(pixels, surface, stride)?,
            ramps: None,
            ramp: None,
            font,
            face: None,
            prose: None,
            page_work: Work::new(PAGE_FONT_WORK),
            cell: Metrics::new(None, surface.scale),
            theme: &SAND,
        })
    }

    pub(crate) fn defer_text(&mut self, table: &'pixels mut [u8]) {
        self.ramps = Some(Ramps {
            table,
            colors: [None; 16],
        });
    }

    fn resolve_under(&mut self, clip: Rect, rect: Rect) {
        let Some(ramps) = &self.ramps else { return };
        let Some(area) = clip
            .intersection(rect)
            .and_then(|r| r.intersection(self.buffer.surface().bounds()))
        else {
            return;
        };
        let start = area.x as usize;
        for y in area.y..area.y + i64::from(area.height) {
            if let Some(span) = self
                .buffer
                .row_mut(y as usize)
                .and_then(|line| line.get_mut(start..start + area.width as usize))
            {
                resolve_text(ramps.table, span);
            }
        }
    }

    /// Executes every `Glyph` through `face` from here on: in the face's
    /// cell at the draw's origin, from its pen, covered into its atlas on
    /// first use and blended over the style's explicit background, in the
    /// style its `font_style` picks as the face has it (a weight is no
    /// bold: `Weight::Medium` is the bitmap face's body text). A scalar
    /// the face lacks draws from the bitmap face, centred in the cell. The
    /// face is sized for the surface's pixels, scale included, by its
    /// owner, and the composition must lay its glyphs out on the face's
    /// cell: one laid out on the bitmap grid overlaps or gaps wherever the
    /// two cells differ, which a face fitted to that grid (`Face::fit`)
    /// never does.
    pub fn with_face(mut self, face: &'font mut Face) -> Self {
        self.face = Some(face);
        self
    }

    /// `with_face` through `typeface`'s face fitted to the grid at this
    /// raster's scale; the bitmap face still draws when there is no
    /// typeface or the fit is refused.
    pub fn with_typeface(self, typeface: Option<&'font mut Typeface>) -> Self {
        let scale = self.buffer.surface().scale;
        match typeface.and_then(|typeface| typeface.face(scale)) {
            Some(face) => self.with_face(face),
            None => self,
        }
    }

    /// Draws every prose glyph (a `GlyphStyle` whose family is not
    /// `Cell`) from `faces` at its size (`prose::Size`, the prose size at
    /// this raster's scale unless it names another): its pen at the draw's
    /// `x`, the prose line's baseline at that size
    /// (`prose::Metrics::line_at`) below its `y`, clipped only by the
    /// draw's clip. Which face draws a scalar is what
    /// `prose::Metrics::source` answers: the family in its style or
    /// regular, then the monospace face (its stand-in included), then the
    /// bitmap face at its whole scale for the size
    /// (`prose::Metrics::advance_at`) with its baseline on the line's. A
    /// size other than this scale's prose size draws from the faces'
    /// pages of other sizes (`prose::ATLAS`). Without faces, prose glyphs
    /// draw as `Cell` glyphs do.
    pub fn with_prose(mut self, faces: Option<&'font mut Faces>) -> Self {
        let scale = self.buffer.surface().scale;
        self.prose = faces.and_then(|faces| faces.at(scale));
        self
    }

    /// Draws a page's own fonts from now on (td-ui/DESIGN.md, "Page
    /// faces"), in place of those given before, for the faces at this
    /// raster's scale: unless they are the very same, what was drawn and
    /// measured of the old ones is let go, their bytes with it. Without
    /// prose faces a page font is the cell's and this does nothing.
    pub fn set_page(&mut self, page: &crate::prose::PageFaces) {
        if let Some(prose) = self.prose.as_deref_mut() {
            prose.set_page(page);
        }
    }

    /// What is left of `PAGE_FONT_WORK`.
    pub fn page_work_left(&self) -> u64 {
        self.page_work.left()
    }

    /// The measurements of the faces this raster draws prose with, at its
    /// scale, lent: the prose faces' own when it has them, whose cache
    /// lives as long as those faces at this scale, else the cell's. Give
    /// the faces page fonts through `set_page`, never td-font's `set_page`
    /// on these: that would leave their pages of the old fonts drawn.
    pub fn metrics(&mut self) -> &mut Metrics {
        match self.prose.as_deref_mut() {
            Some(prose) => &mut prose.metrics,
            None => &mut self.cell,
        }
    }

    /// Draws every colour of the shared palette in `theme`'s from here on
    /// (`Theme::map`); other colours are drawn as they are given.
    pub fn with_theme(mut self, theme: &'static Theme) -> Self {
        self.theme = theme;
        self
    }

    /// Paints a composition laid out for this exact surface; a mismatch is
    /// refused before anything is written.
    pub fn paint(
        &mut self,
        scene: &(impl Composition + ?Sized),
        damage: Rect,
    ) -> Result<(), Error> {
        if self.buffer.surface() != scene.surface() {
            return Err(Error::InvalidArgument);
        }
        scene.emit(damage, &mut |draw| match draw.primitive {
            Primitive::Image { id, rect } => {
                scene.picture_scaled(id, &mut |fitted, factor| {
                    self.image_scaled(draw.clip, rect, fitted, factor)
                });
            }
            _ => self.draw(draw),
        });
        Ok(())
    }

    /// Blends `fitted` with its top left at `rect`'s, inside `clip`: each
    /// premultiplied pixel over the buffer's, which is opaque.
    pub fn image(&mut self, clip: Rect, rect: Rect, fitted: &Fitted) {
        self.resolve_under(clip, rect);
        self.buffer.image(clip, rect, fitted);
    }

    /// Blends `fitted` drawn `factor` times its size, each of its pixels
    /// a square `factor` on a side, with its top left at `rect`'s, inside
    /// `clip`: what `image` draws of `fitted.fit_exact` at that size,
    /// with no copy made.
    pub fn image_scaled(&mut self, clip: Rect, rect: Rect, fitted: &Fitted, factor: usize) {
        self.resolve_under(clip, rect);
        self.buffer.image_scaled(clip, rect, fitted, factor);
    }

    pub fn draw(&mut self, draw: Draw) {
        let Some(clip) = draw.clip.intersection(self.buffer.surface().bounds()) else {
            return;
        };
        let draw = Draw {
            primitive: self.theme.primitive(draw.primitive),
            ..draw
        };
        let Primitive::Glyph {
            x,
            y,
            scalar,
            style,
        } = draw.primitive
        else {
            return self.shape(clip, draw.primitive);
        };
        if style.family != TextFamily::Cell && self.prose.is_some() {
            return self.prose_glyph(clip, (x, y), scalar, style);
        }
        let Some(face) = self.face.as_deref_mut() else {
            return self.shape(clip, draw.primitive);
        };
        let cell = face.cell();
        let bounds = Rect {
            x,
            y,
            width: u32::try_from(cell.width).unwrap_or(u32::MAX),
            height: u32::try_from(cell.height).unwrap_or(u32::MAX),
        };
        let Some(clip) = clip.intersection(bounds) else {
            return;
        };
        // The stream's weights are the bitmap face's: Medium is its body
        // text, the fringe thickening a thin face, so a weight is no bold;
        // the glyph's font style picks the outline's.
        match face.glyph(style.font_style, scalar) {
            Slot::Placed(entry) => {
                let origin = (
                    x.saturating_add(cell.pen as i64),
                    y.saturating_add(cell.baseline as i64),
                );
                blend(
                    &mut self.buffer,
                    (&mut self.ramp, self.ramps.as_mut()),
                    face.atlas().page(),
                    entry,
                    origin,
                    clip,
                    style,
                );
            }
            Slot::Blank => {}
            Slot::Missing => {
                let scale = self.buffer.surface().scale.value();
                let inset = |cell: usize, glyph: usize| (cell as i64 - (glyph * scale) as i64) / 2;
                let primitive = Primitive::Glyph {
                    x: x.saturating_add(inset(cell.width, CELL_WIDTH)),
                    y: y.saturating_add(inset(cell.height, CELL_HEIGHT)),
                    scalar,
                    style,
                };
                self.shape(clip, primitive);
            }
        }
    }

    /// A prose glyph from the face `Metrics::source` names, falling to the
    /// next when that face's glyph is refused, and to the bitmap face last.
    fn prose_glyph(&mut self, clip: Rect, (x, y): (i64, i64), scalar: char, style: GlyphStyle) {
        let Some(prose) = self.prose.as_deref_mut() else {
            return;
        };
        let scale = self.buffer.surface().scale;
        let pixels = style.size.pixels(scale);
        let baseline = i64::from(prose.metrics.line_at(style.size).baseline);
        let origin = (x, y.saturating_add(baseline));
        let source = prose.metrics.source(style.family, style.font_style, scalar);
        let chain: &[Source] = match source {
            Source::Family => &[Source::Family, Source::Mono],
            Source::Mono => &[Source::Mono],
            Source::Page => &[Source::Page],
            Source::Invisible => return,
            Source::Wide => {
                let size = bitmap_scale(pixels);
                let y = origin.1.saturating_sub((CELL_BASELINE * size) as i64);
                if let Some(rows) = prose
                    .metrics
                    .data()
                    .and_then(|data| data.wide_glyph(scalar))
                {
                    self.buffer
                        .wide_glyph(clip, (x, y), rows, style, size as u8);
                }
                return;
            }
            Source::Bitmap | Source::Cell => &[],
        };
        for &source in chain {
            let face = (source, style.family);
            let work = &mut self.page_work;
            match prose.glyph(face, pixels, style.font_style, scalar, work) {
                Some((Slot::Placed(entry), atlas)) => {
                    if source == Source::Page {
                        let drawn = placed(entry, origin).intersection(clip);
                        let pixels = drawn.map_or(0, |r| u64::from(r.width) * u64::from(r.height));
                        if work.take(BLEND_WORK * pixels).is_err() {
                            break;
                        }
                    }
                    let page = atlas.page();
                    return blend(
                        &mut self.buffer,
                        (&mut self.ramp, self.ramps.as_mut()),
                        page,
                        entry,
                        origin,
                        clip,
                        style,
                    );
                }
                Some((Slot::Blank, _)) => return,
                Some((Slot::Missing, _)) | None => {}
            }
        }
        // The bitmap face at its scale for the size, as measured, its
        // baseline on the line's; the cell's at the surface's scale.
        let bitmap = match source {
            Source::Cell => scale.value(),
            _ => bitmap_scale(pixels),
        };
        let top = (CELL_BASELINE * bitmap) as i64;
        let primitive = Primitive::Glyph {
            x,
            y: origin.1.saturating_sub(top),
            scalar,
            style,
        };
        self.shape_at(clip, primitive, bitmap);
    }

    fn shape(&mut self, clip: Rect, primitive: Primitive) {
        self.shape_at(clip, primitive, self.buffer.surface().scale.value());
    }

    /// Paint a fill, or a bitmap glyph or mark at a whole `scale`.
    fn shape_at(&mut self, clip: Rect, primitive: Primitive, scale: usize) {
        match primitive {
            Primitive::Fill { rect, color } => self.buffer.fill(clip, rect, color),
            Primitive::Mark { x, y, scalar, ink } => self.buffer.mark(clip, (x, y), scalar, ink),
            Primitive::Image { .. } => {}
            Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } => {
                self.buffer
                    .glyph(clip, (x, y), self.font.rows(scalar), style, scale as u8);
            }
        }
    }
}

/// Where `entry` falls with the pen at `(x, y)`.
fn placed(entry: Entry, (x, y): (i64, i64)) -> Rect {
    Rect {
        x: x.saturating_add(i64::from(entry.left)),
        y: y.saturating_sub(i64::from(entry.top)),
        width: u32::try_from(entry.width).unwrap_or(0),
        height: u32::try_from(entry.height).unwrap_or(0),
    }
}

/// Covers `entry` from the atlas page over the pen at `origin`, inside
/// `clip`: each pixel's colour is the style's background moved toward its
/// ink by the coverage, never a read of the buffer.
fn blend(
    buffer: &mut XrgbBuffer<'_>,
    (cache, ramps): (&mut Option<(u32, u32, GlyphRamp)>, Option<&mut Ramps<'_>>),
    page: &[u8],
    entry: Entry,
    origin: (i64, i64),
    clip: Rect,
    style: GlyphStyle,
) {
    let rect = placed(entry, origin);
    let Some(area) = rect.intersection(clip) else {
        return;
    };
    let id = ramps.and_then(|r| r.register(style));
    let (paper, ink, table) = cache.get_or_insert_with(|| {
        (
            style.background,
            style.ink,
            GlyphRamp::new(style.background, style.ink, 0xff),
        )
    });
    let ramp = (*paper == style.background && *ink == style.ink).then_some(table);
    // The clip lies inside the surface, so the area's coordinates are
    // non-negative and its offsets into the glyph are within the entry.
    for py in area.y..area.y + i64::from(area.height) {
        let row = (entry.y + (py - rect.y) as usize) * PAGE_WIDTH + entry.x;
        let Some(line) = buffer.row_mut(py as usize) else {
            continue;
        };
        for px in area.x..area.x + i64::from(area.width) {
            let alpha = page.get(row + (px - rect.x) as usize).copied().unwrap_or(0);
            if alpha == 0 {
                continue;
            }
            let color = match (id, &ramp) {
                (Some(index), _) => [alpha, index, 0, 0],
                (_, Some(table)) => table.pixel(alpha),
                _ => (mix(style.background, style.ink, alpha) | 0xff000000).to_le_bytes(),
            };
            if let Some(pixel) = line.get_mut(px as usize) {
                *pixel = color;
            }
        }
    }
}

/// Coverage is one byte. The terminal and the toolkit use different X bytes.
pub(crate) struct GlyphRamp([[u8; 4]; 256]);

impl GlyphRamp {
    pub(crate) const fn new(from: u32, to: u32, x: u8) -> Self {
        let mut pixels = [[0; 4]; 256];
        let mut rest = pixels.as_mut_slice();
        let mut alpha = 0;
        while let Some((pixel, tail)) = rest.split_first_mut() {
            *pixel = (mix(from, to, alpha) | ((x as u32) << 24)).to_le_bytes();
            rest = tail;
            alpha = alpha.saturating_add(1);
        }
        Self(pixels)
    }

    pub(crate) fn pixel(&self, alpha: u8) -> [u8; 4] {
        self.0.get(usize::from(alpha)).copied().unwrap_or_default()
    }
}

/// `from` moved toward `to` by `alpha` of 255, per channel, rounded.
const fn mix(from: u32, to: u32, alpha: u8) -> u32 {
    let alpha = alpha as u32;
    let mut color = 0;
    let mut shift = 0;
    while shift < 24 {
        let from = (from >> shift) & 255;
        let to = (to >> shift) & 255;
        color |= ((from * (255 - alpha) + to * alpha + 127) / 255) << shift;
        shift += 8;
    }
    color
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn mixed_text_matches_software_through_images_clips_and_ramp_exhaustion() {
        let surface = Surface::new(256, 18, Scale::default()).unwrap();
        let font = crate::font::pinned().unwrap();
        let mut reference = [255; 256 * 18 * 4];
        let mut mixed = reference;
        let mut table = [0; RAMP_BYTES];
        let entry = Entry {
            x: 0,
            y: 0,
            left: 0,
            top: 0,
            width: 256,
            height: 1,
        };
        let page: [u8; 256] = core::array::from_fn(|i| i as u8);
        let admission = td_alloc::Alloc::UNLIMITED;
        let mut picture = Fitted::transparent(&admission, 1, 1).unwrap();
        picture.bgra.copy_from_slice(&[48, 16, 0, 128]);
        for (out, defer) in [(&mut reference, false), (&mut mixed, true)] {
            let mut r = Raster::new(out, &font, surface, 1024).unwrap();
            if defer {
                r.defer_text(&mut table);
            }
            for row in 0..18 {
                let style = GlyphStyle::regular(0x456712 + row as u32, 0xf1f2f3);
                blend(
                    &mut r.buffer,
                    (&mut r.ramp, r.ramps.as_mut()),
                    &page,
                    entry,
                    (-1, row),
                    surface.bounds(),
                    style,
                );
            }
            let area = Rect {
                x: 50,
                y: 2,
                width: 4,
                height: 4,
            };
            r.image_scaled(surface.bounds(), area, &picture, 4);
            r.image(surface.bounds(), Rect { x: 100, ..area }, &picture);
        }
        assert_eq!(mixed[3], 0);
        assert_eq!(mixed[16 * 1024 + 3], 255);
        resolve_text(&table, mixed.as_chunks_mut::<4>().0);
        assert!(mixed == reference);
    }
}
