//! PPM output over a caller-owned writer.
use std::io::{self, Write};
pub use td_photo_core::image::*;

/// Writes a binary `P6` PPM with a 255 maximum.
pub fn write_ppm(image: &Rgb8, out: &mut dyn Write) -> io::Result<()> {
    if !image.is_consistent() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image buffer does not match its axes",
        ));
    }
    write!(out, "P6\n{} {}\n255\n", image.width, image.height)?;
    out.write_all(&image.data)?;
    out.flush()
}
