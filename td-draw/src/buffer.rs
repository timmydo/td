use crate::{Composition, GlyphStyle, Primitive, Rect, Surface, Weight};
use core::cell::Cell;
use td_font::prose::{GeometryError, CELL_HEIGHT, CELL_WIDTH};
use td_font::style::Style;
use td_pixels::Fitted;
use td_std::vec::Vec;

/// Reusable pixel storage for tight RGB captures of a scene over black.
#[derive(Default)]
pub struct FrameScratch {
    pixels: Vec<u8>,
}

impl FrameScratch {
    /// Check the surface before acquiring the bitmap face or growing storage.
    /// The packed rows borrow this buffer until the next capture.
    pub fn capture<'a, S: AsRef<[u32]> + 'a>(
        &mut self,
        admission: &dyn td_alloc::Reservations,
        scene: &(impl Composition + ?Sized),
        font: impl FnOnce() -> Result<td_font::cell::CellFont<'a, S>, GeometryError>,
    ) -> Result<(Surface, &[u8]), GeometryError> {
        let surface = scene.surface();
        surface.check()?;
        let font = font()?;
        let stride = surface.width * 4;
        // A scene may leave pixels untouched, including after a shrink.
        self.pixels.clear();
        td_alloc::resize_in(admission, &mut self.pixels, stride * surface.height, 0)
            .map_err(|_| GeometryError::Limit)?;
        let len = XrgbBuffer::new(&mut self.pixels, surface, stride)?.capture_rgb(scene, &font)?;
        self.pixels.truncate(len);
        Ok((surface, &self.pixels))
    }

    /// Take the packed rows after success. Contents are unspecified on error.
    pub fn into_storage(self) -> Vec<u8> {
        self.pixels
    }
}

/// A caller-owned XRGB frame with four-byte pixels in B, G, R, X order.
pub struct XrgbBuffer<'a> {
    pixels: &'a mut [u8],
    surface: Surface,
    stride: usize,
}

impl<'a> XrgbBuffer<'a> {
    pub fn new(
        pixels: &'a mut [u8],
        surface: Surface,
        stride: usize,
    ) -> Result<Self, GeometryError> {
        surface.check_buffer(stride, pixels.len())?;
        Ok(Self {
            pixels,
            surface,
            stride,
        })
    }

    pub fn surface(&self) -> Surface {
        self.surface
    }

    /// Paints a composition in stream order, using its colors and the fixed
    /// bitmap faces. The caller lends a cell (including its chosen fallback)
    /// for each scalar. The scene and buffer must agree on size and scale.
    pub fn paint_bitmap<'font>(
        &mut self,
        scene: &(impl Composition + ?Sized),
        damage: Rect,
        mut rows: impl FnMut(char) -> &'font [u8; CELL_HEIGHT],
    ) -> Result<(), GeometryError> {
        if self.surface != scene.surface() {
            return Err(GeometryError::InvalidArgument);
        }
        let scale = self.surface.scale.value() as u8;
        scene.emit(damage, &mut |draw| match draw.primitive {
            Primitive::Fill { rect, color } => self.fill(draw.clip, rect, color),
            Primitive::Glyph {
                x,
                y,
                scalar,
                style,
            } => {
                self.glyph(draw.clip, (x, y), rows(scalar), style, scale);
            }
            Primitive::Mark { x, y, scalar, ink } => self.mark(draw.clip, (x, y), scalar, ink),
            Primitive::Image { id, rect } => {
                scene.picture_scaled(id, &mut |picture, factor| {
                    self.image_scaled(draw.clip, rect, picture, factor)
                });
            }
        });
        Ok(())
    }

    /// Paint the full scene over the existing pixels through a borrowed PSF2
    /// cell face. Return the length of the packed RGB prefix.
    pub fn capture_rgb<S: AsRef<[u32]>>(
        mut self,
        scene: &(impl Composition + ?Sized),
        font: &td_font::cell::CellFont<'_, S>,
    ) -> Result<usize, GeometryError> {
        self.paint_bitmap(scene, self.surface.bounds(), |scalar| font.rows(scalar))?;
        Ok(self.pack_rgb())
    }

    /// Visible pixels only, excluding row padding and trailing storage.
    pub fn row_mut(&mut self, y: usize) -> Option<&mut [[u8; 4]]> {
        if y >= self.surface.height {
            return None;
        }
        let start = y * self.stride;
        Some(
            self.pixels
                .get_mut(start..start + self.surface.width * 4)?
                .as_chunks_mut::<4>()
                .0,
        )
    }

    /// Replaces the beginning of the backing storage with tight RGB rows
    /// and returns their length. Bytes past that prefix stay as they were.
    pub fn pack_rgb(mut self) -> usize {
        self.pack_rgb_prefix()
    }

    /// Formats the P6 header in caller scratch before packing the body in
    /// place. A short header buffer leaves the frame untouched.
    pub fn ppm_parts<'h>(
        mut self,
        scratch: &'h mut [u8],
    ) -> Result<(&'h [u8], &'a [u8]), GeometryError> {
        let header = self.surface.ppm_header_in(scratch)?;
        let len = self.pack_rgb_prefix();
        let rgb = self
            .pixels
            .get(..len)
            .ok_or(GeometryError::InvalidArgument)?;
        Ok((header, rgb))
    }

    fn pack_rgb_prefix(&mut self) -> usize {
        let cells = Cell::from_mut(self.pixels).as_slice_of_cells();
        let source = cells
            .chunks_exact(self.stride)
            .take(self.surface.height)
            .flat_map(|row| row.as_chunks::<4>().0.iter().take(self.surface.width));
        for ([blue, green, red, _], [out_r, out_g, out_b]) in source.zip(cells.as_chunks::<3>().0) {
            // The shorter destination never overtakes the source. Read
            // the whole pixel first where the two still overlap.
            let rgb = (red.get(), green.get(), blue.get());
            out_r.set(rgb.0);
            out_g.set(rgb.1);
            out_b.set(rgb.2);
        }
        self.surface.width * self.surface.height * 3
    }

    fn area(&self, clip: Rect, rect: Rect) -> Option<Rect> {
        clip.intersection(self.surface.bounds())?.intersection(rect)
    }

    /// Paints the lit pixels of a hint at the surface's integer scale.
    pub fn mark(&mut self, clip: Rect, (x, y): (i64, i64), scalar: char, ink: u32) {
        let scale = self.surface.scale.value();
        let rect = Rect {
            x,
            y,
            width: (crate::hint::WIDTH * scale) as u32,
            height: (crate::hint::HEIGHT * scale) as u32,
        };
        let rows = crate::hint::glyph(scalar);
        let color = (ink | 0xff000000).to_le_bytes();
        self.bitmap(clip, rect, scale, |row| {
            let bits = rows.get(row).copied().unwrap_or(0);
            move |column| (bits & (0b1000 >> column) != 0).then_some(color)
        });
    }

    /// Paints a fixed cell from borrowed MSB-first rows. Each source pixel
    /// covers a square of side `scale`; zero scale paints nothing.
    pub fn glyph(
        &mut self,
        clip: Rect,
        (x, y): (i64, i64),
        rows: &[u8; CELL_HEIGHT],
        style: GlyphStyle,
        scale: u8,
    ) {
        self.mask_glyph(clip, (x, y), style, scale, CELL_WIDTH, |row| {
            u16::from(rows.get(row).copied().unwrap_or(0)) << 8
        });
    }

    /// Paint a prose fallback as one 16-column mask, including styling
    /// across the boundary between its two bytes.
    pub fn wide_glyph(
        &mut self,
        clip: Rect,
        at: (i64, i64),
        rows: &[[u8; 2]; CELL_HEIGHT],
        style: GlyphStyle,
        scale: u8,
    ) {
        self.mask_glyph(clip, at, style, scale, 2 * CELL_WIDTH, |row| {
            u16::from_be_bytes(rows.get(row).copied().unwrap_or_default())
        });
    }

    fn mask_glyph(
        &mut self,
        clip: Rect,
        (x, y): (i64, i64),
        style: GlyphStyle,
        scale: u8,
        width: usize,
        bits: impl Fn(usize) -> u16,
    ) {
        let rect = Rect {
            x,
            y,
            width: width as u32 * u32::from(scale),
            height: CELL_HEIGHT as u32 * u32::from(scale),
        };
        let ink = (style.ink | 0xff000000).to_le_bytes();
        let fringe = (style.weight == Weight::Medium).then(|| {
            let background = style.background.to_le_bytes();
            let mix = |ink, bg| ((u16::from(ink) + 2 * u16::from(bg)) / 3) as u8;
            let [b, g, r, _] = ink;
            let [bb, bg, br, _] = background;
            [mix(b, bb), mix(g, bg), mix(r, br), 255]
        });
        let bold = matches!(style.font_style, Style::Bold | Style::BoldItalic);
        let italic = matches!(style.font_style, Style::Italic | Style::BoldItalic);
        self.bitmap(clip, rect, usize::from(scale), |row| {
            let mut lit = bits(row);
            if italic && row < CELL_HEIGHT / 2 {
                lit >>= 1;
            }
            if bold {
                lit |= lit >> 1;
            }
            move |column| {
                let mask = 0x8000 >> column;
                if lit & mask != 0 {
                    Some(ink)
                } else if (lit >> 1) & mask != 0 {
                    fringe
                } else {
                    None
                }
            }
        });
    }

    fn bitmap<P>(&mut self, clip: Rect, rect: Rect, scale: usize, row: impl Fn(usize) -> P)
    where
        P: Fn(usize) -> Option<[u8; 4]>,
    {
        let Some(area) = self.area(clip, rect) else {
            return;
        };
        let left = (area.x - rect.x) as usize;
        for y in area.y..area.y + i64::from(area.height) {
            let paint = row((y - rect.y) as usize / scale);
            if let Some(span) = self.span_mut(y, area) {
                for (offset, out) in span.iter_mut().enumerate() {
                    if let Some(color) = paint((left + offset) / scale) {
                        *out = color;
                    }
                }
            }
        }
    }

    fn image_area(&self, clip: Rect, rect: Rect, fitted: &Fitted, factor: usize) -> Option<Rect> {
        let extent = |n: usize| u32::try_from(n.saturating_mul(factor)).unwrap_or(u32::MAX);
        self.area(
            clip,
            Rect {
                width: rect.width.min(extent(fitted.width)),
                height: rect.height.min(extent(fitted.height)),
                ..rect
            },
        )
    }

    fn span_mut(&mut self, y: i64, area: Rect) -> Option<&mut [[u8; 4]]> {
        let x = area.x as usize;
        self.row_mut(y as usize)?
            .get_mut(x..x + area.width as usize)
    }

    /// Fills the intersection of the rectangle, clip and surface with opaque RGB.
    pub fn fill(&mut self, clip: Rect, rect: Rect, color: u32) {
        let Some(area) = self.area(clip, rect) else {
            return;
        };
        let pixel = (color | 0xff000000).to_le_bytes();
        for y in area.y..area.y + i64::from(area.height) {
            if let Some(row) = self.span_mut(y, area) {
                row.fill(pixel);
            }
        }
    }

    /// Blends `fitted` with its top left at `rect`'s, inside `clip`: each
    /// premultiplied pixel over the buffer's, which is opaque.
    pub fn image(&mut self, clip: Rect, rect: Rect, fitted: &Fitted) {
        let Some(area) = self.image_area(clip, rect, fitted, 1) else {
            return;
        };
        // The area lies inside the surface and the picture, so its
        // coordinates and offsets are non-negative; a row at a time, the
        // picture's and the buffer's slices taken once.
        let (left, width) = ((area.x - rect.x) as usize, area.width as usize);
        for y in area.y..area.y + i64::from(area.height) {
            let (Some(top), Some(under)) = (
                fitted_span(fitted, (y - rect.y) as usize, left, width),
                self.span_mut(y, area),
            ) else {
                continue;
            };
            for (out, top) in under.iter_mut().zip(top) {
                td_pixels::over_opaque(out, top);
            }
        }
    }

    /// Blends `fitted` drawn `factor` times its size, each of its pixels
    /// a square `factor` on a side, with its top left at `rect`'s, inside
    /// `clip`: what `image` draws of `fitted.fit_exact` at that size,
    /// with no copy made.
    pub fn image_scaled(&mut self, clip: Rect, rect: Rect, fitted: &Fitted, factor: usize) {
        if factor <= 1 {
            return self.image(clip, rect, fitted);
        }
        let Some(area) = self.image_area(clip, rect, fitted, factor) else {
            return;
        };
        // As `image`: the area lies inside the surface and the picture
        // drawn, so its offsets are non-negative. A source row is taken
        // once a destination row, each of its pixels a run `factor` long
        // (the first cut by the clip): an opaque one filled, a clear one
        // skipped, any other blended.
        let left = (area.x - rect.x) as usize;
        let (first, phase) = (left / factor, left % factor);
        for y in area.y..area.y + i64::from(area.height) {
            let source_y = (y - rect.y) as usize / factor;
            let (Some(top), Some(mut rest)) = (
                fitted_span(fitted, source_y, 0, fitted.width),
                self.span_mut(y, area),
            ) else {
                continue;
            };
            let mut run = factor - phase;
            for top in top.iter().skip(first) {
                if rest.is_empty() {
                    break;
                }
                let (span, after) = rest.split_at_mut(run.min(rest.len()));
                match top[3] {
                    255 => span.fill(*top),
                    0 => {}
                    _ => {
                        for out in span.iter_mut() {
                            td_pixels::over_opaque(out, top);
                        }
                    }
                }
                rest = after;
                run = factor;
            }
        }
    }
}

// Fitted's public dimensions can exceed its storage.
fn fitted_span(fitted: &Fitted, y: usize, x: usize, width: usize) -> Option<&[[u8; 4]]> {
    let start = y.checked_mul(fitted.width)?.checked_add(x)?;
    fitted
        .bgra
        .as_chunks::<4>()
        .0
        .get(start..start.checked_add(width)?)
}
