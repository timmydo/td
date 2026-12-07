//! Map the ordinary scene onto physical scanout without changing its mode.
use crate::desktop;
use crate::output::OutputDimensions;
use std::cell::RefCell;

pub(crate) struct Viewport {
    pub size: OutputDimensions,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    pixels: RefCell<Vec<u8>>,
}

// Keep all configured clients inside the same scale-1 surface admission
// bound, including commits arriving after the desktop returns to native.
pub(crate) fn admitted_size(width: u16, height: u16, screen: OutputDimensions) -> OutputDimensions {
    let (w, h) = (usize::from(width), usize::from(height));
    let limit_x = screen
        .width
        .saturating_mul(crate::server::MAX_SURFACE_OUTPUT_MULTIPLIER)
        .min(crate::MAX_UI_DIMENSION);
    let limit_y = screen
        .height
        .saturating_mul(crate::server::MAX_SURFACE_OUTPUT_MULTIPLIER)
        .min(crate::MAX_UI_DIMENSION);
    let width = w.min(limit_x).min(limit_y.saturating_mul(w) / h).max(1);
    let height = h.min(limit_y).min(limit_x.saturating_mul(h) / w).max(1);
    OutputDimensions { width, height }
}

impl Viewport {
    pub fn new(
        admission: &impl crate::allocation::Reservations,
        size: OutputDimensions,
        screen: OutputDimensions,
    ) -> Result<Self, String> {
        desktop::geometry(size.width, size.height, 0).ok_or_else(|| {
            crate::allocation::string_in(admission, "unsupported desktop size").unwrap_or_default()
        })?;
        let width = size
            .width
            .min(screen.width)
            .min(screen.height.saturating_mul(size.width) / size.height)
            .max(1);
        let height = size
            .height
            .min(screen.height)
            .min(screen.width.saturating_mul(size.height) / size.width)
            .max(1);
        let pixels = crate::allocation::filled_vec(admission, size.width * size.height * 4, 0u8)
            .map_err(|_| String::new())?;
        Ok(Self {
            size,
            width,
            height,
            left: screen.width.saturating_sub(width) / 2,
            top: screen.height.saturating_sub(height) / 2,
            pixels: RefCell::new(pixels),
        })
    }

    pub fn at(&self, x: usize, y: usize) -> Option<(usize, usize)> {
        let x = x.checked_sub(self.left)?;
        let y = y.checked_sub(self.top)?;
        (x < self.width && y < self.height).then(|| {
            (
                x * self.size.width / self.width,
                y * self.size.height / self.height,
            )
        })
    }

    pub fn paint(&self, frame: &mut [u8], stride: usize, draw: impl FnOnce(&mut [u8])) {
        let mut pixels = self.pixels.borrow_mut();
        draw(&mut pixels);
        frame.fill(0);
        let source_stride = self.size.width * 4;
        for (y, target) in frame
            .chunks_mut(stride)
            .skip(self.top)
            .take(self.height)
            .enumerate()
        {
            let start = y * self.size.height / self.height * source_stride;
            let Some(row) = pixels.get(start..start + source_stride) else {
                return;
            };
            let Some(target) = target.get_mut(self.left * 4..(self.left + self.width) * 4) else {
                return;
            };
            if target.len() == row.len() {
                target.copy_from_slice(row);
            } else {
                for (x, pixel) in target.chunks_exact_mut(4).enumerate() {
                    let source = x * self.size.width / self.width * 4;
                    if let Some(color) = row.get(source..source + 4) {
                        pixel.copy_from_slice(color);
                    }
                }
            }
        }
    }
}
