#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! Bounded primary-image AVIF decoding into straight-alpha RGBA.

use core::fmt;
use td_std::vec::Vec;
mod container;
#[cfg(test)]
mod tests;

pub const MAX_INPUT_BYTES: usize = 64 << 20;
pub const MAX_AXIS: usize = 16384;
pub const MAX_IMAGE_PIXELS: usize = 16 << 20;
pub const MAX_BOXES: usize = 4096;
pub const MAX_ITEMS: usize = 256;
pub const MAX_PROPERTIES: usize = 256;
pub const MAX_EXTENTS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub width: usize,
    pub height: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    NotAvif,
    Truncated,
    Container,
    Axis,
    Limit,
    Allocation,
    OutputLength,
    Unsupported,
    Bitstream,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAvif => "not an AVIF file",
            Self::Truncated => "AVIF data ends early",
            Self::Container => "malformed AVIF container",
            Self::Axis => "AVIF dimensions exceed the pixel budget",
            Self::OutputLength => "RGBA destination has the wrong length",
            Self::Allocation => "AVIF buffer allocation failed",
            Self::Limit => "AVIF parsing budget exceeded",
            Self::Unsupported => "unsupported AVIF feature",
            Self::Bitstream => "malformed AV1 image data",
        })
    }
}
impl core::error::Error for Error {}

fn dimensions(width: usize, height: usize) -> Result<Header, Error> {
    if width == 0
        || height == 0
        || width > MAX_AXIS
        || height > MAX_AXIS
        || width
            .checked_mul(height)
            .is_none_or(|n| n > MAX_IMAGE_PIXELS)
    {
        return Err(Error::Axis);
    }
    Ok(Header { width, height })
}

/// The primary coded image, before AV1 pixel decoding. An image item can
/// occupy several extents; extraction joins only its admitted bytes.
pub struct ImageItem {
    pub header: Header,
    pub av1_config: [u8; 4],
    pub data: Vec<u8>,
    pub colour: Option<Colour>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colour {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

/// Cropped AV1 planes ready for conversion into the caller's RGBA storage.
pub struct Decoded {
    image: td_av1::Yuv8,
    colour: Colour,
}

/// Inspect only the first file-type box; this does not validate the image.
pub fn is_avif(bytes: &[u8]) -> bool {
    container::is_avif(bytes)
}

pub fn header(admission: &impl td_alloc::Reservations, bytes: &[u8]) -> Result<Header, Error> {
    header_with_coded_len(admission, bytes).map(|(header, _)| header)
}

/// Dimensions and the total selected extent length, counting repeated ranges.
pub fn header_with_coded_len(
    admission: &impl td_alloc::Reservations,
    bytes: &[u8],
) -> Result<(Header, usize), Error> {
    let parsed = container::parse(admission, bytes)?;
    Ok((parsed.header, parsed.length))
}

pub fn primary_image(
    admission: &impl td_alloc::Reservations,
    bytes: &[u8],
) -> Result<ImageItem, Error> {
    let item = container::parse(admission, bytes)?;
    let mut data = Vec::new();
    td_alloc::reserve_vec_exact(admission, &mut data, item.length)
        .map_err(|_| Error::Allocation)?;
    for extent in item.extents {
        data.extend_from_slice(extent);
    }
    Ok(ImageItem {
        header: item.header,
        av1_config: item.config,
        data,
        colour: item.colour,
    })
}

fn codec_error(error: td_av1::Error) -> Error {
    match error {
        td_av1::Error::Truncated => Error::Truncated,
        td_av1::Error::Bitstream => Error::Bitstream,
        td_av1::Error::Unsupported => Error::Unsupported,
        td_av1::Error::Allocation => Error::Allocation,
        td_av1::Error::Limit => Error::Limit,
    }
}

/// Decode the supported eight-bit 4:2:0 still-picture subset. Other AV1
/// tools, alpha, animation, transforms and HDR return `Unsupported`.
pub fn decode_planes(
    admission: &impl td_alloc::Reservations,
    bytes: &[u8],
) -> Result<Decoded, Error> {
    let item = primary_image(admission, bytes)?;
    let header = td_av1::header(&item.data).map_err(codec_error)?;
    if (header.width, header.height) != (item.header.width, item.header.height)
        || header.config != item.av1_config
    {
        return Err(Error::Container);
    }
    let colour = Colour {
        primaries: u16::from(header.primaries),
        transfer: u16::from(header.transfer),
        matrix: u16::from(header.matrix),
        full_range: header.full_range,
    };
    if item.colour.is_some_and(|c| c != colour) {
        return Err(Error::Container);
    }
    if ![1, 2].contains(&colour.primaries)
        || ![1, 2, 13].contains(&colour.transfer)
        || ![1, 2, 5, 6].contains(&colour.matrix)
    {
        return Err(Error::Unsupported);
    }
    let image = td_av1::decode(admission, &item.data).map_err(codec_error)?;
    Ok(Decoded { image, colour })
}

impl Decoded {
    pub fn header(&self) -> Header {
        Header {
            width: self.image.header.width,
            height: self.image.header.height,
        }
    }

    /// Exact destination length for these validated dimensions.
    pub fn rgba_len(&self) -> usize {
        self.image.header.width * self.image.header.height * 4
    }

    /// Convert into exactly four bytes per pixel. A length refusal leaves
    /// the destination untouched. The conversion allocates no scratch.
    pub fn write_rgba(&self, out: &mut [u8]) -> Result<(), Error> {
        if out.len() != self.rgba_len() {
            return Err(Error::OutputLength);
        }
        let width = self.image.header.width;
        let [y, u, v] = &self.image.planes;
        let chroma_width = width.div_ceil(2);
        for (row, pixels) in out.chunks_exact_mut(width * 4).enumerate() {
            for (col, dst) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let at = row * width + col;
                let chroma = (row / 2) * chroma_width + col / 2;
                let samples = [
                    *y.get(at).ok_or(Error::Bitstream)?,
                    *u.get(chroma).ok_or(Error::Bitstream)?,
                    *v.get(chroma).ok_or(Error::Bitstream)?,
                ];
                let [r, g, b] = rgb(samples, self.colour);
                *dst = [r, g, b, 255];
            }
        }
        Ok(())
    }
}

fn rgb([y, cb, cr]: [u8; 3], colour: Colour) -> [u8; 3] {
    // BT.601/709 inverse matrices at sixteen fractional bits; unspecified
    // matrix uses BT.601. Chroma uses nearest 4:2:0 samples.
    let (scale, offset, red, gu, gv, blue) = match (colour.full_range, colour.matrix == 1) {
        (true, false) => (65536, 0, 91881, 22554, 46802, 116130),
        (true, true) => (65536, 0, 103206, 12276, 30679, 121609),
        (false, false) => (76309, 16, 104597, 25675, 53279, 132201),
        (false, true) => (76309, 16, 117489, 13975, 34925, 138438),
    };
    let y = (i32::from(y) - offset) * scale;
    let (cb, cr) = (i32::from(cb) - 128, i32::from(cr) - 128);
    [y + red * cr, y - gu * cb - gv * cr, y + blue * cb]
        .map(|v| ((v + 32768) >> 16).clamp(0, 255) as u8)
}
