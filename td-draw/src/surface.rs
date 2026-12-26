use crate::Rect;
use td_font::prose::{GeometryError as Error, Scale};
use td_std::vec::Vec;

pub const MAX_AXIS: usize = 8192;
/// A window over a whole 8K screen, 7680 by 4320, is 127 MiB. A frame is
/// allocated by the window's own size, so a small one costs nothing more.
pub const MAX_FRAME_BYTES: usize = 128 * 1024 * 1024;

/// The surface a composition is laid out for and a raster paints: pixel
/// axes and one integer scale. `new` holds the axes to the ceilings below;
/// `Raster::new` holds them again, so a literal is admitted on the same
/// terms as a constructed value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Surface {
    pub width: usize,
    pub height: usize,
    pub scale: Scale,
}

impl Surface {
    /// Enough scratch for a binary PPM header and two decimal usize values.
    pub const PPM_HEADER_BYTES: usize =
        b"P6\n \n255\n".len() + 2 * (usize::MAX.ilog10() as usize + 1);

    pub fn ppm_header(self) -> impl core::fmt::Display {
        core::fmt::from_fn(move |f| write!(f, "P6\n{} {}\n255\n", self.width, self.height))
    }

    pub fn ppm_header_in(self, scratch: &mut [u8]) -> Result<&[u8], Error> {
        td_alloc::format_into(scratch, format_args!("{}", self.ppm_header()))
            .map(str::as_bytes)
            .map_err(|_| Error::Limit)
    }

    /// Require precisely one RGB triple per pixel, without row padding.
    pub fn check_rgb(self, len: usize) -> Result<(), Error> {
        self.check()?;
        if len != self.width * self.height * 3 {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }

    /// Turn tight RGB rows into a binary PPM in place. Invalid dimensions,
    /// a mismatched length or refused growth leave the original bytes intact.
    pub fn prepend_ppm_header_in(
        self,
        admission: &dyn td_alloc::Reservations,
        rgb: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let len = rgb.len();
        self.check_rgb(len)?;
        let mut scratch = [0; Self::PPM_HEADER_BYTES];
        let header = self.ppm_header_in(&mut scratch)?;
        td_alloc::resize_in(admission, rgb, len + header.len(), 0).map_err(|_| Error::Limit)?;
        rgb.copy_within(..len, header.len());
        rgb.get_mut(..header.len())
            .ok_or(Error::Limit)?
            .copy_from_slice(header);
        Ok(())
    }

    pub fn new(width: usize, height: usize, scale: Scale) -> Result<Self, Error> {
        let surface = Self {
            width,
            height,
            scale,
        };
        surface.check()?;
        Ok(surface)
    }
    /// Nonzero axes through `MAX_AXIS`, and at most `MAX_FRAME_BYTES` of
    /// tight four-byte pixels.
    pub fn check(self) -> Result<(), Error> {
        if self.width == 0 || self.height == 0 || self.width > MAX_AXIS || self.height > MAX_AXIS {
            return Err(Error::InvalidArgument);
        }
        if self
            .width
            .checked_mul(self.height)
            .and_then(|n| n.checked_mul(4))
            .is_none_or(|n| n > MAX_FRAME_BYTES)
        {
            return Err(Error::Limit);
        }
        Ok(())
    }
    /// Validate a padded XRGB frame before reading or writing its storage.
    pub fn check_buffer(self, stride: usize, len: usize) -> Result<(), Error> {
        self.check()?;
        if stride < self.width * 4 || !stride.is_multiple_of(4) {
            return Err(Error::InvalidArgument);
        }
        let needed = stride.checked_mul(self.height).ok_or(Error::Limit)?;
        if needed > MAX_FRAME_BYTES {
            return Err(Error::Limit);
        }
        if len < needed {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }
    pub fn bounds(self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: u32::try_from(self.width).unwrap_or(u32::MAX),
            height: u32::try_from(self.height).unwrap_or(u32::MAX),
        }
    }
}
