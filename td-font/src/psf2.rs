//! Fixed-cell PSF2 bitmaps with a Unicode table, as used by td's pinned face.

use core::fmt;

const MAGIC: [u8; 4] = [0x72, 0xb5, 0x4a, 0x86];
const HEADER: usize = 32;
const MAX_DIMENSION: usize = 64;
const MAX_GLYPHS: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Magic,
    ShortHeader(usize),
    Version,
    HeaderSize(usize),
    NoTable,
    Size,
    GlyphCount(usize),
    Dimensions(usize, usize),
    CharSize {
        declared: usize,
        needed: usize,
        width: usize,
        height: usize,
    },
    ShortBitmaps(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Magic => f.write_str("not a PSF2 face"),
            Self::ShortHeader(at) => write!(f, "psf2 header is short at {at}"),
            Self::Version => f.write_str("psf2 version is not 0"),
            Self::HeaderSize(size) => write!(f, "psf2 headersize is {size}, expected {HEADER}"),
            Self::NoTable => f.write_str("psf2 face carries no Unicode table"),
            Self::Size => f.write_str("psf2 size does not fit"),
            Self::GlyphCount(n) => write!(f, "psf2 declares {n} glyphs"),
            Self::Dimensions(w, h) => write!(f, "psf2 cell is {w}x{h}"),
            Self::CharSize {
                declared,
                needed,
                width,
                height,
            } => write!(
                f,
                "psf2 charsize {declared} is not the {needed} bytes a {width}x{height} cell needs"
            ),
            Self::ShortBitmaps(n) => write!(f, "psf2 bitmaps need {n} bytes"),
        }
    }
}

impl core::error::Error for Error {}

/// Checked geometry of the bitmap section. It can be retained with an owned
/// copy of that section or used directly on the borrowed input.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    width: usize,
    height: usize,
    count: usize,
    row_bytes: usize,
    glyph_bytes: usize,
    bitmap_bytes: usize,
}

impl Layout {
    /// Reads the fixed header. The bitmap extent is checked by `split`.
    pub fn read(face: &[u8]) -> Result<Self, Error> {
        if face.first_chunk() != Some(&MAGIC) {
            return Err(Error::Magic);
        }
        let word = |at: usize| {
            let bytes = face
                .get(at..)
                .and_then(|rest| rest.first_chunk())
                .ok_or(Error::ShortHeader(at))?;
            Ok(u32::from_le_bytes(*bytes))
        };
        let size = |at| usize::try_from(word(at)?).map_err(|_| Error::Size);
        if word(4)? != 0 {
            return Err(Error::Version);
        }
        let header = size(8)?;
        if header != HEADER {
            return Err(Error::HeaderSize(header));
        }
        if word(12)? & 1 == 0 {
            return Err(Error::NoTable);
        }
        let count = size(16)?;
        let declared = size(20)?;
        let height = size(24)?;
        let width = size(28)?;
        if !(1..=MAX_GLYPHS).contains(&count) {
            return Err(Error::GlyphCount(count));
        }
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(Error::Dimensions(width, height));
        }
        let row_bytes = width.div_ceil(8);
        let glyph_bytes = row_bytes * height;
        if declared != glyph_bytes {
            return Err(Error::CharSize {
                declared,
                needed: glyph_bytes,
                width,
                height,
            });
        }
        let bitmap_bytes = count.checked_mul(glyph_bytes).ok_or(Error::Size)?;
        Ok(Self {
            width,
            height,
            count,
            row_bytes,
            glyph_bytes,
            bitmap_bytes,
        })
    }

    /// Borrows the bitmap bytes and the remaining Unicode table from the file.
    pub fn split(self, face: &[u8]) -> Result<(&[u8], &[u8]), Error> {
        face.get(HEADER..)
            .and_then(|body| body.split_at_checked(self.bitmap_bytes))
            .ok_or(Error::ShortBitmaps(self.bitmap_bytes))
    }

    pub fn width(self) -> usize {
        self.width
    }
    pub fn height(self) -> usize {
        self.height
    }
    pub fn glyph_count(self) -> usize {
        self.count
    }

    /// The indexed glyph from the bitmap section returned by `split`.
    pub fn bitmap(self, bitmaps: &[u8], index: usize) -> Option<&[u8]> {
        if index >= self.count {
            return None;
        }
        let start = index * self.glyph_bytes;
        bitmaps.get(start..start + self.glyph_bytes)
    }

    pub fn row(self, bitmaps: &[u8], index: usize, row: usize) -> Option<&[u8]> {
        if row >= self.height {
            return None;
        }
        let start = row * self.row_bytes;
        self.bitmap(bitmaps, index)?
            .get(start..start + self.row_bytes)
    }

    /// PSF2 stores columns most-significant-bit first.
    pub fn pixel(self, bitmaps: &[u8], index: usize, column: usize, row: usize) -> bool {
        column < self.width
            && self
                .row(bitmaps, index, row)
                .and_then(|bytes| bytes.get(column / 8))
                .is_some_and(|byte| byte & (0x80 >> (column % 8)) != 0)
    }
}
