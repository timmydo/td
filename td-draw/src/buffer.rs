use crate::{Rect, Surface};
use td_font::prose::GeometryError;
use td_pixels::Fitted;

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

    fn area(&self, clip: Rect, rect: Rect) -> Option<Rect> {
        clip.intersection(self.surface.bounds())?.intersection(rect)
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
        let rect = Rect {
            width: rect
                .width
                .min(u32::try_from(fitted.width).unwrap_or(u32::MAX)),
            height: rect
                .height
                .min(u32::try_from(fitted.height).unwrap_or(u32::MAX)),
            ..rect
        };
        let Some(area) = self.area(clip, rect) else {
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
