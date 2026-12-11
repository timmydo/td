//! Fixed-cell PSF2 bitmaps with a Unicode table, as used by td's pinned face.

use core::fmt;

const MAGIC: [u8; 4] = [0x72, 0xb5, 0x4a, 0x86];
const HEADER: usize = 32;
const MAX_DIMENSION: usize = 64;
const PAGE: usize = 256;
const UNICODE_PAGES: usize = char::MAX as usize / PAGE + 1;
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
    TableCount {
        found: usize,
        declared: usize,
    },
    ExcessGlyphs(usize),
    TrailingBytes(usize),
    InvalidUtf8(usize),
    EmptyMap,
    NoFallback,
    IndexStorage,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IndexStorage => f.write_str("psf2 index storage is too small"),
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
            Self::TableCount { found, declared } => write!(
                f,
                "psf2 table describes {found} glyphs, header declares {declared}"
            ),
            Self::ExcessGlyphs(n) => write!(f, "psf2 table describes more than {n} glyphs"),
            Self::TrailingBytes(n) => write!(f, "psf2 table has {n} bytes after its last entry"),
            Self::InvalidUtf8(index) => write!(f, "psf2 table entry {index} is not UTF-8"),
            Self::EmptyMap => f.write_str("psf2 table maps no scalars"),
            Self::NoFallback => f.write_str("psf2 face has neither U+FFFD nor a space"),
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

const SEPARATOR: u8 = 0xff;
const SEQUENCE: u8 = 0xfe;

/// A fully validated PSF2 face borrowing its bitmap and Unicode sections.
#[derive(Clone, Copy, Debug)]
pub struct Face<'a> {
    layout: Layout,
    bitmaps: &'a [u8],
    table: &'a [u8],
    fallback: usize,
    directory: usize,
    index_words: usize,
}

impl<'a> Face<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        let layout = Layout::read(bytes)?;
        let (bitmaps, table) = layout.split(bytes)?;
        let mut count = 0;
        let mut pages = [0u64; UNICODE_PAGES.div_ceil(64)];
        let mut directory = 0;
        let (mut replacement, mut space) = (None, None);
        for entry in table.split_inclusive(|&byte| byte == SEPARATOR) {
            let Some(entry) = entry.strip_suffix(&[SEPARATOR]) else {
                if count == layout.count {
                    return Err(Error::TrailingBytes(entry.len()));
                }
                break;
            };
            if count >= layout.count {
                return Err(Error::ExcessGlyphs(layout.count));
            }
            for (run, bytes) in entry.split(|&byte| byte == SEQUENCE).enumerate() {
                let text = core::str::from_utf8(bytes).map_err(|_| Error::InvalidUtf8(count))?;
                if run == 0 {
                    for scalar in text.chars() {
                        let page = scalar as usize / PAGE;
                        let word = pages.get_mut(page / 64).ok_or(Error::Size)?;
                        *word |= 1 << (page % 64);
                        directory = directory.max(page + 1);
                        match scalar {
                            '\u{fffd}' if replacement.is_none() => replacement = Some(count),
                            ' ' if space.is_none() => space = Some(count),
                            _ => {}
                        }
                    }
                }
            }
            count += 1;
        }
        if count != layout.count {
            return Err(Error::TableCount {
                found: count,
                declared: layout.count,
            });
        }
        if directory == 0 {
            return Err(Error::EmptyMap);
        }
        let leaves: usize = pages.iter().map(|word| word.count_ones() as usize).sum();
        let fallback = replacement.or(space).ok_or(Error::NoFallback)?;
        Ok(Self {
            layout,
            bitmaps,
            table,
            fallback,
            directory,
            index_words: directory + leaves * PAGE,
        })
    }

    /// The checked layout and the exact bytes it addresses.
    pub fn bitmaps(self) -> (Layout, &'a [u8]) {
        (self.layout, self.bitmaps)
    }

    /// The first replacement glyph, or the first space when the face has none.
    pub fn fallback(self) -> usize {
        self.fallback
    }

    /// Number of u32 words required by index_in.
    pub fn index_words(self) -> usize {
        self.index_words
    }

    /// Build a lookup in caller storage. A short buffer is left untouched.
    pub fn index_in<S: AsMut<[u32]> + AsRef<[u32]>>(
        self,
        mut storage: S,
    ) -> Result<Index<S>, Error> {
        let words = storage
            .as_mut()
            .get_mut(..self.index_words)
            .ok_or(Error::IndexStorage)?;
        words.fill(0);
        let mut next = self.directory;
        for (scalar, glyph) in self.mappings() {
            let code = scalar as usize;
            let offset = words.get_mut(code / PAGE).ok_or(Error::Size)?;
            if *offset == 0 {
                *offset = next as u32;
                next += PAGE;
            }
            let at = *offset as usize + code % PAGE;
            let slot = words.get_mut(at).ok_or(Error::Size)?;
            if *slot == 0 {
                // Zero marks a missing glyph. MAX_GLYPHS fits in u32.
                *slot = glyph as u32 + 1;
            }
        }
        Ok(Index {
            storage,
            layout: self.layout,
            fallback: self.fallback(),
            directory: self.directory,
        })
    }

    /// Standalone scalars and their glyph indices in file order. For duplicate
    /// scalars a first-match index retains the earliest glyph.
    pub fn mappings(self) -> impl Iterator<Item = (char, usize)> + 'a {
        self.table
            .split(|&byte| byte == SEPARATOR)
            .enumerate()
            .flat_map(|(index, entry)| {
                let singles = entry
                    .split(|&byte| byte == SEQUENCE)
                    .next()
                    .unwrap_or_default();
                core::str::from_utf8(singles)
                    .unwrap_or_default()
                    .chars()
                    .map(move |scalar| (scalar, index))
            })
    }
}

#[derive(Debug)]
pub struct Index<S> {
    storage: S,
    layout: Layout,
    fallback: usize,
    directory: usize,
}

impl<S: AsRef<[u32]>> Index<S> {
    /// Bitmap geometry of the face that supplied this index.
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// The directly mapped glyph, its stand-in, or this face's fallback.
    pub fn resolve(&self, scalar: char) -> usize {
        self.get(scalar)
            .or_else(|| crate::style::stand_in(scalar).and_then(|drawn| self.get(drawn)))
            .unwrap_or(self.fallback)
    }

    /// First standalone glyph for this scalar.
    pub fn get(&self, scalar: char) -> Option<usize> {
        let code = scalar as usize;
        let words = self.storage.as_ref();
        let directory = words.get(..self.directory)?;
        let &offset = directory.get(code / PAGE)?;
        if offset == 0 {
            return None;
        }
        let at = (offset as usize).checked_add(code % PAGE)?;
        Some(words.get(at)?.checked_sub(1)? as usize)
    }
}
