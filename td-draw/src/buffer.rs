use crate::Surface;
use td_font::prose::GeometryError;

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
}
