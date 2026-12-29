//! A bounded reader of TrueType fonts: the table directory, the header,
//! the horizontal metrics, the Unicode character map and the quadratic
//! outlines of one `glyf` face. Hinting programs are never run, and CFF
//! outlines, collections, variations and colour tables are not read. Every
//! offset is checked against the bytes it names, and each outline is held
//! to the budgets below, its composite components included. Nothing here
//! reads the environment, a clock, a descriptor or the filesystem: a
//! consumer hands over the font's bytes.

use td_std::sync::Arc;
use td_std::vec::Vec;

/// Storage that holds a font's bytes and owns their charge, such as
/// td-alloc's `BudgetVec<u8>`.
pub trait Held: core::ops::Deref<Target = [u8]> + Send + Sync {}
impl<T: core::ops::Deref<Target = [u8]> + Send + Sync> Held for T {}

/// A font's bytes, shared between the faces and measures made from them:
/// bytes a program read (its pinned faces), or bytes held in a caller's
/// storage and charged to its budget, as a page's own fonts are. A clone
/// shares them; the charge goes with the last.
#[derive(Clone)]
pub enum FaceBytes {
    Shared(Arc<[u8]>),
    Charged(Arc<dyn Held>),
}

impl FaceBytes {
    /// Bytes in `storage`, held until the last owner drops, so its charge
    /// with them: only their shared owner is had beside it.
    pub fn charged(storage: impl Held + 'static) -> Self {
        Self::Charged(Arc::new(storage))
    }

    /// Whether two are the same bytes, not merely equal ones.
    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Shared(a), Self::Shared(b)) => Arc::ptr_eq(a, b),
            (Self::Charged(a), Self::Charged(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl core::ops::Deref for FaceBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Charged(bytes) => bytes,
        }
    }
}

impl From<Arc<[u8]>> for FaceBytes {
    fn from(bytes: Arc<[u8]>) -> Self {
        Self::Shared(bytes)
    }
}

impl core::fmt::Debug for FaceBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FaceBytes({} bytes)", self.len())
    }
}

pub const MAX_FONT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TABLES: usize = 64;
/// Encoding records a cmap searched for its Unicode subtable may have, so
/// a parse costs little whatever the font: real fonts have a few.
pub const MAX_CMAP_RECORDS: usize = 64;
/// Points and contours in one glyph's outline, components included.
pub const MAX_POINTS: usize = 8192;
pub const MAX_CONTOURS: usize = 1024;
/// Components visited expanding one glyph, at every depth together, so a
/// composite fan-out cannot multiply through the depth bound.
pub const MAX_COMPONENTS: usize = 256;
pub const MAX_DEPTH: usize = 8;

pub const MIN_PIXELS_PER_EM: u16 = 6;
pub const MAX_PIXELS_PER_EM: u16 = 256;
/// A cell's width and height, at most; a face whose metrics give more is
/// refused.
pub const MAX_CELL_AXIS: usize = 512;

/// The grid a face lays text on at its pixel size: the width of one
/// advance, the height of one line, the baseline's distance from the
/// cell's top, and the pen's from its left.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cell {
    pub width: usize,
    pub height: usize,
    pub baseline: usize,
    pub pen: usize,
}

impl Cell {
    /// Validate the regular face's grid without creating a raster face.
    pub fn sized(regular: &[u8], size: f32) -> Result<Cell, Error> {
        Self::of(regular, size, false)
    }

    /// A page's own font's grid at `size`, drawn from the pen on a prose
    /// line, so the cell is not laid on: a font with neither `0` nor `M`,
    /// as an icon font is, takes half an em as its width, and one whose
    /// line box is empty an em as its height.
    pub fn page(regular: &[u8], size: f32) -> Result<Cell, Error> {
        Self::of(regular, size, true)
    }

    fn of(regular: &[u8], size: f32, page: bool) -> Result<Cell, Error> {
        let range = f32::from(MIN_PIXELS_PER_EM)..=f32::from(MAX_PIXELS_PER_EM);
        if !range.contains(&size) {
            return Err(Error::Limit("pixels per em"));
        }
        let font = if page {
            Font::page_metrics(regular)?
        } else {
            Font::parse(regular)?
        };
        let scale = size / f32::from(font.units_per_em());
        let pixels = |units: f32| {
            let value = units * scale;
            // Widen before adding half so the largest float below a tie stays below.
            (f64::from(value) + 0.5) as usize
        };
        let advance = match font.cell_advance() {
            None if page => font.units_per_em() / 2,
            advance => advance.ok_or(Error::Missing("cell advance"))?,
        };
        let mut width = pixels(f32::from(advance));
        let baseline = pixels(f32::from(font.ascender()));
        let mut height =
            baseline + pixels(-f32::from(font.descender())) + pixels(f32::from(font.line_gap()));
        if page {
            width = width.max(1);
            if height == 0 {
                height = pixels(f32::from(font.units_per_em())).max(1);
            }
        }
        if width == 0 || height == 0 {
            return Err(Error::Malformed("cell metrics"));
        }
        Cell {
            width,
            height,
            baseline,
            pen: 0,
        }
        .bounded()
    }

    pub fn bounded(self) -> Result<Self, Error> {
        if self.width > MAX_CELL_AXIS || self.height > MAX_CELL_AXIS {
            Err(Error::Limit("cell"))
        } else {
            Ok(self)
        }
    }
}

/// What the reader refuses, naming the item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A range past the end of the bytes or table that holds it.
    Truncated(&'static str),
    Missing(&'static str),
    Unsupported(&'static str),
    Malformed(&'static str),
    Limit(&'static str),
    /// The caller's outline storage refused to grow (`Grow`).
    Refused(&'static str),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (kind, item) = match self {
            Self::Truncated(item) => ("truncated", item),
            Self::Missing(item) => ("missing", item),
            Self::Unsupported(item) => ("unsupported", item),
            Self::Malformed(item) => ("malformed", item),
            Self::Limit(item) => ("limit", item),
            Self::Refused(item) => ("refused", item),
        };
        write!(f, "sfnt: {kind} {item}")
    }
}

impl core::error::Error for Error {}

/// An outline point in font units, y up, on or off the curve.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
    pub on: bool,
}

/// Storage an `Outline` grows into, which the caller may supply: a vector
/// that may refuse to grow, its refusal the outline's `Error::Refused`.
/// `Vec` grows unrefused; a caller charging a budget implements it over
/// its own storage.
pub trait Grow<T> {
    fn as_slice(&self) -> &[T];
    fn as_mut_slice(&mut self) -> &mut [T];
    fn clear(&mut self);
    /// Appends `value`; false where the storage refuses.
    fn put(&mut self, value: T) -> bool;
    /// Appends `values`; false, appending none, where it refuses.
    fn put_slice(&mut self, values: &[T]) -> bool;
    /// Keeps the first `len` items, dropping the rest; none past them.
    fn truncate(&mut self, len: usize);
}

impl<T: Copy> Grow<T> for Vec<T> {
    fn as_slice(&self) -> &[T] {
        self
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        self
    }

    fn clear(&mut self) {
        Vec::clear(self);
    }

    fn put(&mut self, value: T) -> bool {
        self.push(value);
        true
    }

    fn put_slice(&mut self, values: &[T]) -> bool {
        self.extend_from_slice(values);
        true
    }

    fn truncate(&mut self, len: usize) {
        Vec::truncate(self, len);
    }
}

/// A storage's answer as the outline's: a refusal names `item`.
fn grown(ok: bool, item: &'static str) -> Result<(), Error> {
    match ok {
        true => Ok(()),
        false => Err(Error::Refused(item)),
    }
}

/// One glyph's closed contours, reused across glyphs so a caller's steady
/// state allocates nothing; its points, contour ends and decoding flags
/// held in `Vec`s, or in storage the caller supplies (`with_storage`).
#[derive(Clone, Debug, Default)]
pub struct Outline<P = Vec<Point>, E = Vec<usize>, F = Vec<u8>> {
    points: P,
    ends: E,
    flags: F,
    overlap: bool,
}

impl Outline {
    pub fn new() -> Self {
        Self::default()
    }
}

impl<P: Grow<Point>, E: Grow<usize>, F: Grow<u8>> Outline<P, E, F> {
    /// An outline over the caller's storage, which it clears.
    pub fn with_storage(points: P, ends: E, flags: F) -> Self {
        let mut outline = Outline {
            points,
            ends,
            flags,
            overlap: false,
        };
        outline.clear();
        outline
    }

    pub fn clear(&mut self) {
        self.points.clear();
        self.ends.clear();
        self.flags.clear();
        self.overlap = false;
    }

    /// Whether the font marked the outline's contours as overlapping
    /// (`OVERLAP_SIMPLE` or `OVERLAP_COMPOUND`), which coverage resolves
    /// on a finer grid for masks up to `coverage::MAX_OVERSAMPLED_AXIS`.
    pub fn overlap(&self) -> bool {
        self.overlap
    }

    /// Marks a hand-built outline's contours as overlapping.
    pub fn set_overlap(&mut self) {
        self.overlap = true;
    }

    pub fn is_empty(&self) -> bool {
        self.points.as_slice().is_empty()
    }

    pub fn points(&self) -> &[Point] {
        self.points.as_slice()
    }

    /// Each contour's points in order; the last joins the first.
    pub fn contours(&self) -> impl Iterator<Item = &[Point]> {
        let points = self.points.as_slice();
        let mut start = 0;
        self.ends.as_slice().iter().filter_map(move |&end| {
            let contour = points.get(start..end);
            start = end;
            contour
        })
    }

    /// Appends one contour under the same budgets a font's glyph meets; an
    /// empty one is refused. A refusal leaves the contours before it as
    /// they were.
    pub fn push_contour(&mut self, points: &[Point]) -> Result<(), Error> {
        if points.is_empty() {
            return Err(Error::Malformed("empty contour"));
        }
        self.check_room(1, points.len())?;
        let start = self.points.as_slice().len();
        // Taken back whatever a refusing store appended.
        let grew = grown(self.points.put_slice(points), "points").and_then(|()| {
            let end = self.points.as_slice().len();
            grown(self.ends.put(end), "contours")
        });
        if grew.is_err() {
            self.points.truncate(start);
        }
        grew
    }

    /// Add points to the last contour. A failed reservation or a
    /// missing contour leaves the outline intact.
    pub fn extend_contour(&mut self, points: &[Point]) -> Result<(), Error> {
        self.check_room(0, points.len())?;
        let end = self
            .ends
            .as_mut_slice()
            .last_mut()
            .ok_or(Error::Missing("open contour"))?;
        grown(self.points.put_slice(points), "points")?;
        *end = self.points.as_slice().len();
        Ok(())
    }

    fn check_room(&self, contours: usize, points: usize) -> Result<(), Error> {
        if self.ends.as_slice().len().saturating_add(contours) > MAX_CONTOURS {
            return Err(Error::Limit("contours"));
        }
        if self.points.as_slice().len().saturating_add(points) > MAX_POINTS {
            return Err(Error::Limit("points"));
        }
        Ok(())
    }
}

/// A parsed face over the caller's bytes: tables are located and their
/// fixed parts checked once, glyphs are decoded on request.
#[derive(Clone, Copy, Debug)]
pub struct Font<'a> {
    units_per_em: u16,
    /// The lowest and highest any glyph reaches, `head`'s bounding box.
    y_min: i16,
    y_max: i16,
    ascender: i16,
    descender: i16,
    line_gap: i16,
    glyphs: u16,
    long_metrics: u16,
    long_offsets: bool,
    hmtx: &'a [u8],
    loca: &'a [u8],
    glyf: &'a [u8],
    cff: Option<&'a [u8]>,
    /// The Unicode character map `glyph` reads: always present in a face
    /// `parse` admits, possibly absent from a program `parse_program` does.
    cmap: Option<Cmap<'a>>,
    /// The whole `cmap` table, for subtables named by platform and
    /// encoding; empty if the font has none.
    cmap_table: &'a [u8],
    /// The `post` table, for glyph names; empty if the font has none.
    post: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
enum Cmap<'a> {
    /// Format 0: one byte of glyph index for each of 256 codes.
    Bytes(&'a [u8]),
    /// Format 4: the Basic Multilingual Plane in segments.
    Segments(&'a [u8]),
    /// Format 6: one contiguous range of codes.
    Trimmed(&'a [u8]),
    /// Format 12: every plane in sequential groups.
    Groups(&'a [u8]),
}

/// One cmap subtable, resolved by `Font::code_map`: codes to glyphs,
/// a `Copy` handle over the font's bytes.
#[derive(Clone, Copy, Debug)]
pub struct CodeMap<'a> {
    cmap: Cmap<'a>,
    glyphs: u16,
}

impl CodeMap<'_> {
    /// The glyph for `code`: unmapped, the missing glyph or an index past
    /// the face is none. A symbol font's (3,0) map is typically at
    /// `0xF000` plus a byte code; a Macintosh (1,0) map at the byte code.
    pub fn glyph(&self, code: u32) -> Option<u16> {
        let glyph = cmap_glyph(self.cmap, code)?;
        (glyph != 0 && glyph < self.glyphs).then_some(glyph)
    }
}

/// What a constructor requires of the font.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A face to set text in: a Unicode cmap, `hhea` and `hmtx`.
    Face,
    /// A program embedded in a document, which reaches glyphs by id and
    /// gives widths itself: none of those three is required.
    Program,
}

impl<'a> Font<'a> {
    /// A face to set text in: it must map Unicode and give its metrics.
    pub fn parse(data: &'a [u8]) -> Result<Self, Error> {
        Self::parse_as(data, Kind::Face, false)
    }

    /// A page's sfnt metrics, admitting an OTTO container only for
    /// the separate CFF reader to validate and draw.
    pub fn page_metrics(data: &'a [u8]) -> Result<Self, Error> {
        Self::parse_as(data, Kind::Face, true)
    }

    pub fn cff(&self) -> Option<&'a [u8]> {
        self.cff
    }

    /// A font program as a document embeds it, a subset more often than
    /// not: read by glyph id, it need have no Unicode cmap (`glyph` is
    /// then none, and `code_map` reads its other subtables), and no
    /// `hhea` and `hmtx` (both or neither: its line metrics are then zero
    /// and `advance` is none), since the document gives the widths. With
    /// both, they are checked as `parse` checks them; a Unicode subtable
    /// `parse` would refuse leaves `glyph` none.
    pub fn parse_program(data: &'a [u8]) -> Result<Self, Error> {
        Self::parse_as(data, Kind::Program, false)
    }

    fn parse_as(data: &'a [u8], kind: Kind, page: bool) -> Result<Self, Error> {
        if data.len() > MAX_FONT_BYTES {
            return Err(Error::Limit("font bytes"));
        }
        const DIRECTORY: &str = "table directory";
        let otto = match be_u32(data, 0).ok_or(Error::Truncated(DIRECTORY))? {
            0x0001_0000 | 0x7472_7565 => false,
            0x4f54_544f if page => true,
            0x4f54_544f => return Err(Error::Unsupported("CFF outlines")),
            0x7474_6366 => return Err(Error::Unsupported("font collection")),
            _ => return Err(Error::Malformed("sfnt version")),
        };
        let count = usize::from(be_u16(data, 4).ok_or(Error::Truncated(DIRECTORY))?);
        if count > MAX_TABLES {
            return Err(Error::Limit("tables"));
        }
        let mut tables: [([u8; 4], &[u8]); MAX_TABLES] = [([0; 4], &[]); MAX_TABLES];
        for index in 0..count {
            let record = 12 + 16 * index;
            let tag: [u8; 4] = data
                .get(record..record + 4)
                .and_then(|tag| tag.try_into().ok())
                .ok_or(Error::Truncated(DIRECTORY))?;
            let offset = be_u32(data, record + 8).ok_or(Error::Truncated(DIRECTORY))?;
            let length = be_u32(data, record + 12).ok_or(Error::Truncated(DIRECTORY))?;
            let table = usize::try_from(offset)
                .ok()
                .zip(usize::try_from(length).ok())
                .and_then(|(offset, length)| data.get(offset..offset.checked_add(length)?))
                .ok_or(Error::Truncated("table record"))?;
            if tables.iter().take(index).any(|(seen, _)| *seen == tag) {
                return Err(Error::Malformed("duplicate table"));
            }
            *tables.get_mut(index).ok_or(Error::Limit("tables"))? = (tag, table);
        }
        let find = |tag: &[u8; 4]| {
            tables
                .iter()
                .take(count)
                .find(|(seen, _)| seen == tag)
                .map(|(_, table)| *table)
        };
        let table = |tag: &[u8; 4], name| find(tag).ok_or(Error::Missing(name));

        let head = table(b"head", "head")?;
        if head.len() < 54 {
            return Err(Error::Truncated("head"));
        }
        if be_u32(head, 12) != Some(0x5f0f_3cf5) {
            return Err(Error::Malformed("head magic"));
        }
        let units_per_em = be_u16(head, 18).ok_or(Error::Truncated("head"))?;
        if !(16..=16384).contains(&units_per_em) {
            return Err(Error::Malformed("units per em"));
        }
        let bound = |at| {
            be_u16(head, at)
                .map(|v| v as i16)
                .ok_or(Error::Truncated("head"))
        };
        let (y_min, y_max) = (bound(38)?, bound(42)?);
        let long_offsets = match be_u16(head, 50) {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(Error::Malformed("index to location format")),
        };

        let maxp = table(b"maxp", "maxp")?;
        let glyphs = be_u16(maxp, 4).ok_or(Error::Truncated("maxp"))?;
        if glyphs == 0 {
            return Err(Error::Malformed("glyph count"));
        }

        // A program may carry neither: its widths are the document's, and
        // it has no line metrics to give. Both or neither: metrics with no
        // advances to read are no metrics.
        // A face reaches its errors in the order it always did: hhea
        // found and checked before hmtx is looked for.
        let hhea = match kind {
            Kind::Face => Some(table(b"hhea", "hhea")?),
            Kind::Program => find(b"hhea").filter(|_| find(b"hmtx").is_some()),
        };
        let (ascender, descender, line_gap, long_metrics, hmtx) = match hhea {
            None => (0, 0, 0, 0, &[][..]),
            Some(hhea) => {
                if hhea.len() < 36 {
                    return Err(Error::Truncated("hhea"));
                }
                let metric = |at| {
                    be_u16(hhea, at)
                        .map(|v| v as i16)
                        .ok_or(Error::Truncated("hhea"))
                };
                let (ascender, descender, line_gap) = (metric(4)?, metric(6)?, metric(8)?);
                let long_metrics = be_u16(hhea, 34).ok_or(Error::Truncated("hhea"))?;
                if long_metrics == 0 || long_metrics > glyphs {
                    return Err(Error::Malformed("horizontal metric count"));
                }
                let hmtx = table(b"hmtx", "hmtx")?;
                let needed = 4 * usize::from(long_metrics) + 2 * usize::from(glyphs - long_metrics);
                if hmtx.len() < needed {
                    return Err(Error::Truncated("hmtx"));
                }
                (ascender, descender, line_gap, long_metrics, hmtx)
            }
        };

        let (glyf, loca, cff) = if otto {
            if find(b"CFF2").is_some() {
                return Err(Error::Unsupported("CFF2 outlines"));
            }
            if find(b"glyf").is_some() || find(b"loca").is_some() {
                return Err(Error::Unsupported("mixed outlines"));
            }
            if be_u32(maxp, 0) != Some(0x0000_5000) {
                return Err(Error::Malformed("CFF maxp"));
            }
            (&[][..], &[][..], Some(table(b"CFF ", "CFF table")?))
        } else {
            let Some(glyf) = find(b"glyf") else {
                if find(b"CFF ").is_some() || find(b"CFF2").is_some() {
                    return Err(Error::Unsupported("CFF outlines"));
                }
                return Err(Error::Missing("glyf"));
            };
            let loca = table(b"loca", "loca")?;
            let entry = if long_offsets { 4 } else { 2 };
            if loca.len() < entry * (usize::from(glyphs) + 1) {
                return Err(Error::Truncated("loca"));
            }
            (glyf, loca, None)
        };

        // A face needs its Unicode map; a program may have none, or only
        // the symbol and Macintosh ones `code_glyph` reads.
        let (cmap, cmap_table) = match (find(b"cmap"), kind) {
            (Some(table), Kind::Face) => (Some(select_cmap(table)?), table),
            (Some(table), Kind::Program) => match select_cmap(table) {
                Ok(cmap) => (Some(cmap), table),
                Err(_) => (None, table),
            },
            (None, Kind::Face) => return Err(Error::Missing("cmap")),
            (None, Kind::Program) => (None, &[][..]),
        };
        let post = find(b"post").unwrap_or(&[]);
        Ok(Self {
            units_per_em,
            y_min,
            y_max,
            ascender,
            descender,
            line_gap,
            glyphs,
            long_metrics,
            long_offsets,
            hmtx,
            loca,
            glyf,
            cff,
            cmap,
            cmap_table,
            post,
        })
    }

    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// The lowest any glyph reaches, in font units above the baseline, as
    /// the font's `head` states it: data, not a measurement.
    pub fn y_min(&self) -> i16 {
        self.y_min
    }

    /// The highest any glyph reaches, as `head` states it.
    pub fn y_max(&self) -> i16 {
        self.y_max
    }

    /// The `hhea` line metrics in font units: ascender above the baseline
    /// (positive), descender below it (negative) and the gap between lines.
    pub fn ascender(&self) -> i16 {
        self.ascender
    }

    pub fn descender(&self) -> i16 {
        self.descender
    }

    pub fn line_gap(&self) -> i16 {
        self.line_gap
    }

    pub fn glyph_count(&self) -> u16 {
        self.glyphs
    }

    /// The glyph the Unicode character map gives a scalar; unmapped, the
    /// missing glyph, an index past the face, or a program with no Unicode
    /// map is none.
    pub fn glyph(&self, scalar: char) -> Option<u16> {
        let glyph = cmap_glyph(self.cmap?, u32::from(scalar))?;
        (glyph != 0 && glyph < self.glyphs).then_some(glyph)
    }

    /// The cmap subtable for `platform` and `encoding`, in a format this
    /// reader maps (0, 4, 6 or 12), resolved once: a caller that maps
    /// many codes keeps it, rather than finding the subtable per code. A
    /// PDF reader chooses among a TrueType program's (3,1), (3,0) and
    /// (1,0) maps by which it has. None if the font has no such subtable,
    /// or its fixed part runs past the table.
    pub fn code_map(&self, platform: u16, encoding: u16) -> Option<CodeMap<'a>> {
        let cmap = self.find_cmap(platform, encoding)?;
        Some(CodeMap {
            cmap,
            glyphs: self.glyphs,
        })
    }

    /// Whether the font has the subtable `code_map` would resolve.
    pub fn has_cmap(&self, platform: u16, encoding: u16) -> bool {
        self.code_map(platform, encoding).is_some()
    }

    /// `code_map(platform, encoding)`'s glyph for `code`, for one lookup.
    pub fn code_glyph(&self, platform: u16, encoding: u16, code: u32) -> Option<u16> {
        self.code_map(platform, encoding)?.glyph(code)
    }

    fn find_cmap(&self, platform: u16, encoding: u16) -> Option<Cmap<'a>> {
        let cmap = self.cmap_table;
        // No more records than the table holds, whatever its count says.
        let records = cmap.len().saturating_sub(4) / 8;
        let count = usize::from(be_u16(cmap, 2)?).min(records);
        (0..count).find_map(|index| {
            let record = 4 + 8 * index;
            if be_u16(cmap, record)? != platform || be_u16(cmap, record + 2)? != encoding {
                return None;
            }
            let offset = usize::try_from(be_u32(cmap, record + 4)?).ok()?;
            subtable(cmap, offset)?.ok()
        })
    }

    /// Whether the `post` table names glyphs at all (formats 1 and 2),
    /// read from its header alone: a caller that would look up many names
    /// asks first.
    pub fn names_glyphs(&self) -> bool {
        post_names(self.post).is_some()
    }

    /// The glyph's name from the `post` table: one of the 258 standard
    /// Macintosh names, or one the table itself carries. None for a glyph
    /// past the face, a font with no `post`, or a `post` of a format that
    /// names no glyphs (3) or that this reader does not (2.5, 4).
    pub fn glyph_name(&self, glyph: u16) -> Option<&'a [u8]> {
        if glyph >= self.glyphs {
            return None;
        }
        match post_names(self.post)? {
            PostNames::Standard => STANDARD_NAMES.get(usize::from(glyph)).map(|n| n.as_bytes()),
            PostNames::Indexed { indices, names } => {
                let index = usize::from(be_u16(indices, 2 * usize::from(glyph))?);
                match index.checked_sub(STANDARD_NAMES.len()) {
                    None => STANDARD_NAMES.get(index).map(|n| n.as_bytes()),
                    Some(own) => pascal_strings(names).nth(own),
                }
            }
        }
    }

    /// The first glyph whose `post` name, as `glyph_name` reads it, is
    /// `name`; none if no glyph is so named. A format 2 table may carry a
    /// standard name among its own strings, or one of its own twice, so
    /// every index naming it counts: the table's own strings are read
    /// once, those equal to `name` marked, and the glyphs walked once. A
    /// caller that asks for many names keeps what it found.
    pub fn glyph_by_name(&self, name: &[u8]) -> Option<u16> {
        let standard = STANDARD_NAMES.iter().position(|n| n.as_bytes() == name);
        match post_names(self.post)? {
            PostNames::Standard => u16::try_from(standard?).ok().filter(|&g| g < self.glyphs),
            PostNames::Indexed { indices, names } => {
                // An index is a u16, so the table's own strings it can
                // reach number at most 65536 less the standard names.
                let mut own = [0u64; 1024];
                let reach = usize::from(u16::MAX) + 1 - STANDARD_NAMES.len();
                for (k, string) in pascal_strings(names).take(reach).enumerate() {
                    if string == name {
                        if let Some(word) = own.get_mut(k / 64) {
                            *word |= 1 << (k % 64);
                        }
                    }
                }
                let count = (indices.len() / 2).min(usize::from(self.glyphs));
                (0..count)
                    .find(|&g| {
                        let Some(index) = be_u16(indices, 2 * g).map(usize::from) else {
                            return false;
                        };
                        match index.checked_sub(STANDARD_NAMES.len()) {
                            None => standard == Some(index),
                            Some(k) => own.get(k / 64).is_some_and(|w| w & 1 << (k % 64) != 0),
                        }
                    })
                    .and_then(|g| u16::try_from(g).ok())
            }
        }
    }

    /// The glyph's advance width in font units; glyphs past the long
    /// metrics share the last one's, as the format has it. None for a
    /// program with no horizontal metrics.
    pub fn advance(&self, glyph: u16) -> Option<u16> {
        if glyph >= self.glyphs || self.long_metrics == 0 {
            return None;
        }
        let index = usize::from(glyph.min(self.long_metrics - 1));
        be_u16(self.hmtx, 4 * index)
    }

    /// The advance of `0` in font units, falling back to `M`.
    pub fn cell_advance(&self) -> Option<u16> {
        ['0', 'M']
            .into_iter()
            .find_map(|scalar| self.advance(self.glyph(scalar)?))
    }

    /// Decodes the glyph's outline into `into`, replacing what it held.
    /// An empty glyph (a space) leaves it empty.
    pub fn outline<P: Grow<Point>, E: Grow<usize>, F: Grow<u8>>(
        &self,
        glyph: u16,
        into: &mut Outline<P, E, F>,
    ) -> Result<(), Error> {
        into.clear();
        if self.cff.is_some() {
            return Err(Error::Unsupported("CFF outlines"));
        }
        let mut components = 0;
        let result = self.append(glyph, Transform::IDENTITY, 0, into, &mut components);
        if result.is_err() {
            into.clear();
        }
        result
    }

    fn glyph_data(&self, glyph: u16) -> Result<&'a [u8], Error> {
        if glyph >= self.glyphs {
            return Err(Error::Malformed("glyph index"));
        }
        let index = usize::from(glyph);
        let (start, end) = if self.long_offsets {
            let at = |i: usize| be_u32(self.loca, 4 * i).and_then(|v| usize::try_from(v).ok());
            (at(index), at(index + 1))
        } else {
            let at = |i: usize| be_u16(self.loca, 2 * i).map(|v| 2 * usize::from(v));
            (at(index), at(index + 1))
        };
        let (start, end) = start.zip(end).ok_or(Error::Truncated("loca"))?;
        if start > end {
            return Err(Error::Malformed("loca"));
        }
        self.glyf.get(start..end).ok_or(Error::Truncated("glyf"))
    }

    fn append<P: Grow<Point>, E: Grow<usize>, F: Grow<u8>>(
        &self,
        glyph: u16,
        transform: Transform,
        depth: usize,
        out: &mut Outline<P, E, F>,
        components: &mut usize,
    ) -> Result<(), Error> {
        if depth > MAX_DEPTH {
            return Err(Error::Limit("composite depth"));
        }
        let data = self.glyph_data(glyph)?;
        if data.is_empty() {
            return Ok(());
        }
        if data.len() < 10 {
            return Err(Error::Truncated("glyph header"));
        }
        let contours = Reader::new(data, 0).i16("glyph header")?;
        match contours {
            0.. => simple(data, contours as usize, transform, out),
            -1 => self.composite(data, transform, depth, out, components),
            _ => Err(Error::Malformed("contour count")),
        }
    }

    fn composite<P: Grow<Point>, E: Grow<usize>, F: Grow<u8>>(
        &self,
        data: &[u8],
        transform: Transform,
        depth: usize,
        out: &mut Outline<P, E, F>,
        components: &mut usize,
    ) -> Result<(), Error> {
        const ITEM: &str = "composite glyph";
        const WORDS: u16 = 0x0001;
        const XY_VALUES: u16 = 0x0002;
        const SCALE: u16 = 0x0008;
        const MORE: u16 = 0x0020;
        const XY_SCALE: u16 = 0x0040;
        const TWO_BY_TWO: u16 = 0x0080;
        const SCALED_OFFSET: u16 = 0x0800;
        const OVERLAP_COMPOUND: u16 = 0x0400;
        const UNSCALED_OFFSET: u16 = 0x1000;
        let composite_base = out.points.as_slice().len();
        let mut reader = Reader::new(data, 10);
        loop {
            *components += 1;
            if *components > MAX_COMPONENTS {
                return Err(Error::Limit("components"));
            }
            let flags = reader.u16(ITEM)?;
            let child = reader.u16(ITEM)?;
            out.overlap |= flags & OVERLAP_COMPOUND != 0;
            let (first, second) = if flags & WORDS != 0 {
                if flags & XY_VALUES != 0 {
                    (i32::from(reader.i16(ITEM)?), i32::from(reader.i16(ITEM)?))
                } else {
                    (i32::from(reader.u16(ITEM)?), i32::from(reader.u16(ITEM)?))
                }
            } else if flags & XY_VALUES != 0 {
                (i32::from(reader.i8(ITEM)?), i32::from(reader.i8(ITEM)?))
            } else {
                (i32::from(reader.u8(ITEM)?), i32::from(reader.u8(ITEM)?))
            };
            let mut local = Transform::IDENTITY;
            if flags & SCALE != 0 {
                let scale = reader.f2dot14(ITEM)?;
                (local.a, local.d) = (scale, scale);
            } else if flags & XY_SCALE != 0 {
                (local.a, local.d) = (reader.f2dot14(ITEM)?, reader.f2dot14(ITEM)?);
            } else if flags & TWO_BY_TWO != 0 {
                local.a = reader.f2dot14(ITEM)?;
                local.b = reader.f2dot14(ITEM)?;
                local.c = reader.f2dot14(ITEM)?;
                local.d = reader.f2dot14(ITEM)?;
            }
            let base = out.points.as_slice().len();
            if flags & XY_VALUES != 0 {
                let (x, y) = (first as f32, second as f32);
                (local.e, local.f) = if flags & SCALED_OFFSET != 0 && flags & UNSCALED_OFFSET == 0 {
                    (local.a * x + local.c * y, local.b * x + local.d * y)
                } else {
                    (x, y)
                };
                self.append(child, transform.then(local), depth + 1, out, components)?;
            } else {
                // Point matching: the child moves so its point `second`
                // lands on this composite's earlier point `first`.
                self.append(child, transform.then(local), depth + 1, out, components)?;
                let anchor = usize::try_from(first)
                    .ok()
                    .and_then(|i| composite_base.checked_add(i))
                    .filter(|&i| i < base)
                    .and_then(|i| out.points.as_slice().get(i).copied());
                let moved = usize::try_from(second)
                    .ok()
                    .and_then(|i| base.checked_add(i))
                    .and_then(|i| out.points.as_slice().get(i).copied());
                let (Some(anchor), Some(moved)) = (anchor, moved) else {
                    return Err(Error::Malformed("matched point"));
                };
                let (dx, dy) = (anchor.x - moved.x, anchor.y - moved.y);
                for point in out
                    .points
                    .as_mut_slice()
                    .get_mut(base..)
                    .unwrap_or_default()
                {
                    point.x += dx;
                    point.y += dy;
                }
            }
            if flags & MORE == 0 {
                return Ok(());
            }
        }
    }
}

fn simple<P: Grow<Point>, E: Grow<usize>, F: Grow<u8>>(
    data: &[u8],
    contours: usize,
    transform: Transform,
    out: &mut Outline<P, E, F>,
) -> Result<(), Error> {
    const ITEM: &str = "simple glyph";
    const ON_CURVE: u8 = 0x01;
    const OVERLAP_SIMPLE: u8 = 0x40;
    const X_SHORT: u8 = 0x02;
    const Y_SHORT: u8 = 0x04;
    const REPEAT: u8 = 0x08;
    const X_SAME: u8 = 0x10;
    const Y_SAME: u8 = 0x20;
    if contours == 0 {
        return Ok(());
    }
    out.check_room(contours, 0)?;
    let mut reader = Reader::new(data, 10);
    // A refusal part way leaves `out` for the caller to clear, as
    // `Font::outline` does.
    let base = out.points.as_slice().len();
    let mut previous: Option<usize> = None;
    for _ in 0..contours {
        let end = usize::from(reader.u16(ITEM)?);
        if previous.is_some_and(|previous| end <= previous) {
            return Err(Error::Malformed("contour ends"));
        }
        previous = Some(end);
        grown(out.ends.put(base + end + 1), "contours")?;
    }
    let points = previous.map_or(0, |last| last + 1);
    out.check_room(0, points)?;
    let instructions = usize::from(reader.u16(ITEM)?);
    reader.skip(instructions, ITEM)?;

    out.flags.clear();
    while out.flags.as_slice().len() < points {
        let first = out.flags.as_slice().is_empty();
        let flag = reader.u8(ITEM)?;
        out.overlap |= first && flag & OVERLAP_SIMPLE != 0;
        grown(out.flags.put(flag), "flags")?;
        if flag & REPEAT != 0 {
            let repeat = usize::from(reader.u8(ITEM)?);
            if out.flags.as_slice().len() + repeat > points {
                return Err(Error::Malformed("flag repeat"));
            }
            for _ in 0..repeat {
                grown(out.flags.put(flag), "flags")?;
            }
        }
    }
    let mut x = 0i32;
    for &flag in out.flags.as_slice() {
        x += if flag & X_SHORT != 0 {
            let delta = i32::from(reader.u8(ITEM)?);
            if flag & X_SAME != 0 {
                delta
            } else {
                -delta
            }
        } else if flag & X_SAME != 0 {
            0
        } else {
            i32::from(reader.i16(ITEM)?)
        };
        let pushed = out.points.put(Point {
            x: x as f32,
            y: 0.0,
            on: flag & ON_CURVE != 0,
        });
        grown(pushed, "points")?;
    }
    let mut y = 0i32;
    for (point, &flag) in out
        .points
        .as_mut_slice()
        .get_mut(base..)
        .unwrap_or_default()
        .iter_mut()
        .zip(out.flags.as_slice())
    {
        y += if flag & Y_SHORT != 0 {
            let delta = i32::from(reader.u8(ITEM)?);
            if flag & Y_SAME != 0 {
                delta
            } else {
                -delta
            }
        } else if flag & Y_SAME != 0 {
            0
        } else {
            i32::from(reader.i16(ITEM)?)
        };
        (point.x, point.y) = transform.apply(point.x, y as f32);
    }
    Ok(())
}

/// An affine map `x' = a x + c y + e`, `y' = b x + d y + f`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Transform {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl Transform {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    fn apply(self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.c * y + self.e,
            self.b * x + self.d * y + self.f,
        )
    }

    /// `inner` first, then `self`.
    fn then(self, inner: Self) -> Self {
        let (e, f) = self.apply(inner.e, inner.f);
        Self {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            e,
            f,
        }
    }
}

/// The best Unicode subtable: format 12 over format 4, Windows full
/// repertoire over Unicode platform over Windows BMP. A malformed
/// candidate is passed over; the font is refused, with the first
/// candidate's error, only when none is usable.
fn select_cmap(cmap: &[u8]) -> Result<Cmap<'_>, Error> {
    let count = usize::from(be_u16(cmap, 2).ok_or(Error::Truncated("cmap"))?);
    if count > MAX_CMAP_RECORDS {
        return Err(Error::Limit("cmap records"));
    }
    let mut best: Option<(u8, Cmap<'_>)> = None;
    let mut refusal = None;
    for index in 0..count {
        let record = 4 + 8 * index;
        let platform = be_u16(cmap, record).ok_or(Error::Truncated("cmap"))?;
        let encoding = be_u16(cmap, record + 2).ok_or(Error::Truncated("cmap"))?;
        let offset = be_u32(cmap, record + 4)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or(Error::Truncated("cmap"))?;
        let unicode = platform == 0 || (platform == 3 && matches!(encoding, 1 | 10));
        if !unicode {
            continue;
        }
        // A face's Unicode map is format 4 or 12; the byte and trimmed
        // formats only `code_glyph` reads are passed over unread here, as
        // they always were.
        if matches!(be_u16(cmap, offset), Some(0 | 6)) {
            continue;
        }
        let rank = match (platform, encoding) {
            (3, 10) => 0,
            (0, _) => 1,
            _ => 2,
        };
        let candidate = match subtable(cmap, offset) {
            None => continue,
            Some(Err(error)) => {
                refusal.get_or_insert(error);
                continue;
            }
            Some(Ok(Cmap::Groups(table))) => (rank, Cmap::Groups(table)),
            Some(Ok(Cmap::Segments(table))) => (rank + 3, Cmap::Segments(table)),
            Some(Ok(Cmap::Bytes(_) | Cmap::Trimmed(_))) => continue,
        };
        if best.as_ref().is_none_or(|(rank, _)| candidate.0 < *rank) {
            best = Some(candidate);
        }
    }
    match (best, refusal) {
        (Some((_, cmap)), _) => Ok(cmap),
        (None, Some(error)) => Err(error),
        (None, None) => Err(Error::Missing("unicode cmap")),
    }
}

/// The subtable at `offset` with its fixed part checked, or none when its
/// format is not 0, 4, 6 or 12. An offset past the table is truncated.
fn subtable(cmap: &[u8], offset: usize) -> Option<Result<Cmap<'_>, Error>> {
    let at = |delta: usize| offset.checked_add(delta);
    let Some(format) = be_u16(cmap, offset) else {
        return Some(Err(Error::Truncated("cmap")));
    };
    match format {
        0 => Some(
            at(6)
                .and_then(|start| cmap.get(start..start.checked_add(256)?))
                .map(Cmap::Bytes)
                .ok_or(Error::Truncated("cmap format 0")),
        ),
        6 => {
            // first code, entry count, then that many glyph ids
            let table = at(10).and_then(|start| {
                let count = usize::from(be_u16(cmap, at(8)?)?);
                cmap.get(offset..start.checked_add(2 * count)?)
            });
            Some(
                table
                    .map(Cmap::Trimmed)
                    .ok_or(Error::Truncated("cmap format 6")),
            )
        }
        12 => {
            let table = at(4)
                .and_then(|at| be_u32(cmap, at))
                .and_then(|length| usize::try_from(length).ok())
                .and_then(|length| cmap.get(offset..at(length)?))
                .filter(|table| {
                    be_u32(table, 12)
                        .and_then(|groups| usize::try_from(groups).ok())
                        .and_then(|groups| groups.checked_mul(12)?.checked_add(16))
                        .is_some_and(|needed| needed <= table.len())
                });
            Some(
                table
                    .map(Cmap::Groups)
                    .ok_or(Error::Truncated("cmap format 12")),
            )
        }
        4 => {
            const TRUNCATED: Error = Error::Truncated("cmap format 4");
            let Some(table) = at(2)
                .and_then(|at| be_u16(cmap, at))
                .and_then(|length| cmap.get(offset..at(usize::from(length))?))
            else {
                return Some(Err(TRUNCATED));
            };
            let Some(segments2) = be_u16(table, 6).map(usize::from) else {
                return Some(Err(TRUNCATED));
            };
            if segments2 == 0 || segments2 % 2 != 0 {
                return Some(Err(Error::Malformed("cmap format 4 segments")));
            }
            if 16 + 4 * segments2 > table.len() {
                return Some(Err(TRUNCATED));
            }
            Some(Ok(Cmap::Segments(table)))
        }
        _ => None,
    }
}

fn cmap_glyph(cmap: Cmap<'_>, code: u32) -> Option<u16> {
    match cmap {
        Cmap::Bytes(table) => {
            let code = usize::try_from(code).ok()?;
            table.get(code).map(|&glyph| u16::from(glyph))
        }
        Cmap::Segments(table) => segment_glyph(table, code),
        Cmap::Trimmed(table) => {
            let first = u32::from(be_u16(table, 6)?);
            let count = u32::from(be_u16(table, 8)?);
            // Within the range before any arithmetic on it, so no code
            // reaches past the entries whatever the pointer width.
            let index = code.checked_sub(first).filter(|&i| i < count)?;
            be_u16(table, 10 + 2 * usize::try_from(index).ok()?)
        }
        Cmap::Groups(table) => group_glyph(table, code),
    }
}

/// How a `post` table names its glyphs.
enum PostNames<'a> {
    /// Format 1: glyph n is the nth standard Macintosh name.
    Standard,
    /// Format 2: an index per glyph, into the standard names below 258
    /// and the table's own Pascal strings from there.
    Indexed { indices: &'a [u8], names: &'a [u8] },
}

fn post_names(post: &[u8]) -> Option<PostNames<'_>> {
    // Every format has the 32-byte header; a shorter table names nothing.
    if post.len() < 32 {
        return None;
    }
    match be_u32(post, 0)? {
        0x0001_0000 => Some(PostNames::Standard),
        0x0002_0000 => {
            let count = usize::from(be_u16(post, 32)?);
            let indices = post.get(34..34 + 2 * count)?;
            let names = post.get(34 + 2 * count..)?;
            Some(PostNames::Indexed { indices, names })
        }
        _ => None,
    }
}

/// A `post` table's own names, each a length byte and that many bytes,
/// ending where the bytes do.
fn pascal_strings(names: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = names;
    core::iter::from_fn(move || {
        let (&len, tail) = rest.split_first()?;
        let name = tail.get(..usize::from(len))?;
        rest = tail.get(usize::from(len)..)?;
        Some(name)
    })
}

/// The 258 standard Macintosh glyph names, in the order the TrueType
/// `post` table's formats 1 and 2 number them.
const STANDARD_NAMES: &[&str] = &[
    ".notdef",
    ".null",
    "nonmarkingreturn",
    "space",
    "exclam",
    "quotedbl",
    "numbersign",
    "dollar",
    "percent",
    "ampersand",
    "quotesingle",
    "parenleft",
    "parenright",
    "asterisk",
    "plus",
    "comma",
    "hyphen",
    "period",
    "slash",
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "colon",
    "semicolon",
    "less",
    "equal",
    "greater",
    "question",
    "at",
    "A",
    "B",
    "C",
    "D",
    "E",
    "F",
    "G",
    "H",
    "I",
    "J",
    "K",
    "L",
    "M",
    "N",
    "O",
    "P",
    "Q",
    "R",
    "S",
    "T",
    "U",
    "V",
    "W",
    "X",
    "Y",
    "Z",
    "bracketleft",
    "backslash",
    "bracketright",
    "asciicircum",
    "underscore",
    "grave",
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "i",
    "j",
    "k",
    "l",
    "m",
    "n",
    "o",
    "p",
    "q",
    "r",
    "s",
    "t",
    "u",
    "v",
    "w",
    "x",
    "y",
    "z",
    "braceleft",
    "bar",
    "braceright",
    "asciitilde",
    "Adieresis",
    "Aring",
    "Ccedilla",
    "Eacute",
    "Ntilde",
    "Odieresis",
    "Udieresis",
    "aacute",
    "agrave",
    "acircumflex",
    "adieresis",
    "atilde",
    "aring",
    "ccedilla",
    "eacute",
    "egrave",
    "ecircumflex",
    "edieresis",
    "iacute",
    "igrave",
    "icircumflex",
    "idieresis",
    "ntilde",
    "oacute",
    "ograve",
    "ocircumflex",
    "odieresis",
    "otilde",
    "uacute",
    "ugrave",
    "ucircumflex",
    "udieresis",
    "dagger",
    "degree",
    "cent",
    "sterling",
    "section",
    "bullet",
    "paragraph",
    "germandbls",
    "registered",
    "copyright",
    "trademark",
    "acute",
    "dieresis",
    "notequal",
    "AE",
    "Oslash",
    "infinity",
    "plusminus",
    "lessequal",
    "greaterequal",
    "yen",
    "mu",
    "partialdiff",
    "summation",
    "product",
    "pi",
    "integral",
    "ordfeminine",
    "ordmasculine",
    "Omega",
    "ae",
    "oslash",
    "questiondown",
    "exclamdown",
    "logicalnot",
    "radical",
    "florin",
    "approxequal",
    "Delta",
    "guillemotleft",
    "guillemotright",
    "ellipsis",
    "nonbreakingspace",
    "Agrave",
    "Atilde",
    "Otilde",
    "OE",
    "oe",
    "endash",
    "emdash",
    "quotedblleft",
    "quotedblright",
    "quoteleft",
    "quoteright",
    "divide",
    "lozenge",
    "ydieresis",
    "Ydieresis",
    "fraction",
    "currency",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl",
    "daggerdbl",
    "periodcentered",
    "quotesinglbase",
    "quotedblbase",
    "perthousand",
    "Acircumflex",
    "Ecircumflex",
    "Aacute",
    "Edieresis",
    "Egrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Igrave",
    "Oacute",
    "Ocircumflex",
    "apple",
    "Ograve",
    "Uacute",
    "Ucircumflex",
    "Ugrave",
    "dotlessi",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent",
    "ring",
    "cedilla",
    "hungarumlaut",
    "ogonek",
    "caron",
    "Lslash",
    "lslash",
    "Scaron",
    "scaron",
    "Zcaron",
    "zcaron",
    "brokenbar",
    "Eth",
    "eth",
    "Yacute",
    "yacute",
    "Thorn",
    "thorn",
    "minus",
    "multiply",
    "onesuperior",
    "twosuperior",
    "threesuperior",
    "onehalf",
    "onequarter",
    "threequarters",
    "franc",
    "Gbreve",
    "gbreve",
    "Idotaccent",
    "Scedilla",
    "scedilla",
    "Cacute",
    "cacute",
    "Ccaron",
    "ccaron",
    "dcroat",
];

fn segment_glyph(table: &[u8], code: u32) -> Option<u16> {
    let code = u16::try_from(code).ok()?;
    let segments2 = usize::from(be_u16(table, 6)?);
    let segments = segments2 / 2;
    let segment = first_at_least(segments, code.into(), |i| {
        be_u16(table, 14 + 2 * i).map(u32::from)
    })?;
    let start = be_u16(table, 16 + segments2 + 2 * segment)?;
    if code < start {
        return None;
    }
    let delta = be_u16(table, 16 + 2 * segments2 + 2 * segment)?;
    let range_at = 16 + 3 * segments2 + 2 * segment;
    let range = usize::from(be_u16(table, range_at)?);
    if range == 0 {
        return Some(code.wrapping_add(delta));
    }
    let glyph = be_u16(table, range_at + range + 2 * usize::from(code - start))?;
    (glyph != 0).then(|| glyph.wrapping_add(delta))
}

fn group_glyph(table: &[u8], code: u32) -> Option<u16> {
    let groups = usize::try_from(be_u32(table, 12)?).ok()?;
    let group = first_at_least(groups, code, |i| be_u32(table, 16 + 12 * i + 4))?;
    let start = be_u32(table, 16 + 12 * group)?;
    if code < start {
        return None;
    }
    let first = be_u32(table, 16 + 12 * group + 8)?;
    u16::try_from(first.checked_add(code - start)?).ok()
}

/// The first of `count` entries, ascending by `end`, whose end is at least
/// `code`; unsorted tables give a wrong answer, never a fault.
fn first_at_least(count: usize, code: u32, end: impl Fn(usize) -> Option<u32>) -> Option<usize> {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = low + (high - low) / 2;
        if end(middle)? < code {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    (low < count).then_some(low)
}

fn be_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        data.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        data.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], at: usize) -> Self {
        Self { data, at }
    }

    fn skip(&mut self, bytes: usize, item: &'static str) -> Result<(), Error> {
        let end = self
            .at
            .checked_add(bytes)
            .filter(|&end| end <= self.data.len());
        self.at = end.ok_or(Error::Truncated(item))?;
        Ok(())
    }

    fn u8(&mut self, item: &'static str) -> Result<u8, Error> {
        let value = *self.data.get(self.at).ok_or(Error::Truncated(item))?;
        self.at += 1;
        Ok(value)
    }

    fn i8(&mut self, item: &'static str) -> Result<i8, Error> {
        self.u8(item).map(|v| v as i8)
    }

    fn u16(&mut self, item: &'static str) -> Result<u16, Error> {
        let value = be_u16(self.data, self.at).ok_or(Error::Truncated(item))?;
        self.at += 2;
        Ok(value)
    }

    fn i16(&mut self, item: &'static str) -> Result<i16, Error> {
        self.u16(item).map(|v| v as i16)
    }

    fn f2dot14(&mut self, item: &'static str) -> Result<f32, Error> {
        self.i16(item).map(|v| f32::from(v) / 16384.0)
    }
}
