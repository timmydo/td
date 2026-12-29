//! A bare CFF program (DESIGN.md §1, "CFF programs"), as a PDF embeds
//! one (`FontFile3` `/Type1C` or `/CIDFontType0C`): its INDEXes and
//! DICTs, its charset, its subroutines and its Type 2 charstrings, each
//! glyph's outline handed to the caller's `Sink` as it is decoded, so
//! reading one holds nothing but fixed stacks.

use crate::sfnt::{Error, MAX_FONT_BYTES, MAX_TABLES};

/// Operands one charstring or DICT operator takes at most (Type 2's
/// argument stack, TN 5177 Appendix B).
pub const MAX_STACK: usize = 48;
/// Subroutine calls nested at most (TN 5177 Appendix B).
pub const MAX_SUBR_DEPTH: usize = 10;
/// Stem hints one glyph declares at most (TN 5177 Appendix B).
pub const MAX_STEMS: usize = 96;
/// Operators and operands one glyph runs at most, its subroutines'
/// included: calls nest, so a glyph's bytes alone do not bound its run.
pub const MAX_OPERATIONS: u32 = 1 << 16;
/// Moves, lines and curves one glyph hands its sink at most.
pub const MAX_SEGMENTS: u32 = 8192;
/// A Top, Font or Private DICT's bytes at most: real ones hold a few
/// hundred, and a glyph's reading scans its Font and Private DICTs again.
pub const MAX_DICT_BYTES: usize = 1024;
/// What reading a program and one glyph's matrix and subroutines takes
/// at most beside its charstring's run: the Top and Private DICTs a
/// parse scans, a CID-keyed glyph's Font DICT (twice: its matrix and
/// its outline) and Private DICT, and FDSelect's ranges by halves. A
/// caller that parses a program a glyph charges this a glyph.
pub const READ_WORK: u32 = 5 * MAX_DICT_BYTES as u32 + 64;

/// Where a glyph's outline goes, in font units, y up: each contour a
/// move, then lines and cubic curves, then a close. A method returning
/// false refuses the outline (`Error::Refused("outline")`).
pub trait Sink {
    fn move_to(&mut self, x: f32, y: f32) -> bool;
    fn line_to(&mut self, x: f32, y: f32) -> bool;
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) -> bool;
    fn close(&mut self) -> bool;
}

/// One CFF INDEX: `count` items, each a range of the program's bytes.
#[derive(Clone, Copy)]
struct Index<'a> {
    bytes: &'a [u8],
    count: usize,
    off_size: usize,
    /// Where the offsets begin.
    offsets: usize,
    /// The byte before the data, from which the offsets count.
    base: usize,
}

impl<'a> Index<'a> {
    const EMPTY: Index<'static> = Index {
        bytes: &[],
        count: 0,
        off_size: 1,
        offsets: 0,
        base: 0,
    };

    /// The INDEX at `at`, and where it ends.
    fn parse(bytes: &'a [u8], at: usize, item: &'static str) -> Result<(Index<'a>, usize), Error> {
        let count = usize::from(u16_at(bytes, at).ok_or(Error::Truncated(item))?);
        if count == 0 {
            let end = at.checked_add(2).ok_or(Error::Truncated(item))?;
            return Ok((Index::EMPTY, end));
        }
        let off_size = usize::from(*bytes.get(at + 2).ok_or(Error::Truncated(item))?);
        if !(1..=4).contains(&off_size) {
            return Err(Error::Malformed(item));
        }
        let offsets = at + 3;
        let table = (count + 1)
            .checked_mul(off_size)
            .and_then(|n| n.checked_add(offsets))
            .ok_or(Error::Truncated(item))?;
        if table > bytes.len() {
            return Err(Error::Truncated(item));
        }
        let index = Index {
            bytes,
            count,
            off_size,
            offsets,
            base: table - 1,
        };
        if index.offset(0) != Some(1) {
            return Err(Error::Malformed(item));
        }
        // The last offset ends the data, after its first byte.
        let end = index
            .offset(count)
            .filter(|&last| last >= 1)
            .and_then(|last| index.base.checked_add(last))
            .filter(|&end| end <= bytes.len())
            .ok_or(Error::Truncated(item))?;
        Ok((index, end))
    }

    fn offset(&self, i: usize) -> Option<usize> {
        let at = self.offsets.checked_add(i.checked_mul(self.off_size)?)?;
        let raw = self.bytes.get(at..at.checked_add(self.off_size)?)?;
        Some(raw.iter().fold(0usize, |n, &b| (n << 8) | usize::from(b)))
    }

    /// Item `i`; none past the count or for offsets out of order.
    fn get(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.count {
            return None;
        }
        let start = self.base.checked_add(self.offset(i)?)?;
        let end = self.base.checked_add(self.offset(i + 1)?)?;
        self.bytes.get(start..end)
    }
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let b = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_be_bytes([*b.first()?, *b.get(1)?]))
}

/// Reads a DICT, handing each operator (escaped ones as `1200 + n`) and
/// its operands to `each`.
fn dict(
    bytes: &[u8],
    item: &'static str,
    mut each: impl FnMut(u16, &[f64]) -> Result<(), Error>,
) -> Result<(), Error> {
    if bytes.len() > MAX_DICT_BYTES {
        return Err(Error::Limit(item));
    }
    let mut stack = [0.0f64; MAX_STACK];
    let mut len = 0;
    let mut at = 0;
    while let Some(&b0) = bytes.get(at) {
        at += 1;
        let value = match b0 {
            0..=21 => {
                let op = if b0 == 12 {
                    let b1 = *bytes.get(at).ok_or(Error::Truncated(item))?;
                    at += 1;
                    1200 + u16::from(b1)
                } else {
                    u16::from(b0)
                };
                each(op, stack.get(..len).unwrap_or(&[]))?;
                len = 0;
                continue;
            }
            28 => {
                let v = u16_at(bytes, at).ok_or(Error::Truncated(item))?;
                at += 2;
                f64::from(v as i16)
            }
            29 => {
                let b = bytes.get(at..at + 4).ok_or(Error::Truncated(item))?;
                at += 4;
                let mut raw = [0u8; 4];
                raw.copy_from_slice(b);
                f64::from(i32::from_be_bytes(raw))
            }
            30 => {
                let (v, used) =
                    real(bytes.get(at..).unwrap_or(&[])).ok_or(Error::Malformed(item))?;
                at += used;
                v
            }
            32..=246 => f64::from(i32::from(b0) - 139),
            247..=254 => {
                let b1 = i32::from(*bytes.get(at).ok_or(Error::Truncated(item))?);
                at += 1;
                if b0 < 251 {
                    f64::from((i32::from(b0) - 247) * 256 + b1 + 108)
                } else {
                    f64::from(-(i32::from(b0) - 251) * 256 - b1 - 108)
                }
            }
            _ => return Err(Error::Malformed(item)),
        };
        let slot = stack.get_mut(len).ok_or(Error::Limit(item))?;
        *slot = value;
        len += 1;
    }
    if len != 0 {
        return Err(Error::Malformed(item));
    }
    Ok(())
}

/// A DICT real (TN 5176 Table 5): its value and the bytes its nibbles
/// took, ended by nibble `f`.
fn real(bytes: &[u8]) -> Option<(f64, usize)> {
    let mut mantissa = 0.0f64;
    let mut scale = 0i32;
    let mut exponent = 0i32;
    let mut exp_sign = 1i32;
    let mut negative = false;
    let mut point = false;
    let mut in_exponent = false;
    let mut digits = 0;
    let mut first = true;
    for (i, &byte) in bytes.iter().enumerate() {
        for nibble in [byte >> 4, byte & 15] {
            let at_start = core::mem::replace(&mut first, false);
            match nibble {
                0..=9 if in_exponent => {
                    exponent = exponent
                        .saturating_mul(10)
                        .saturating_add(i32::from(nibble));
                }
                // Leading zeros are no digits: they hold nothing.
                0 if mantissa == 0.0 => {
                    if point {
                        scale -= 1;
                    }
                }
                0..=9 => {
                    // Past 17 digits binary64 holds no more.
                    if digits < 17 {
                        mantissa = mantissa * 10.0 + f64::from(nibble);
                        digits += 1;
                        if point {
                            scale -= 1;
                        }
                    } else if !point {
                        scale += 1;
                    }
                }
                0xa if !point && !in_exponent => point = true,
                0xb | 0xc if !in_exponent => {
                    in_exponent = true;
                    exp_sign = if nibble == 0xc { -1 } else { 1 };
                }
                // A minus only as the very first nibble.
                0xe if at_start => negative = true,
                0xf => {
                    let power = scale.saturating_add(exp_sign.saturating_mul(exponent));
                    let value = pow10(mantissa, power);
                    return Some((if negative { -value } else { value }, i + 1));
                }
                _ => return None,
            }
        }
    }
    None
}

/// `value` times ten to `power`, by steps, so no float `powi` is needed.
fn pow10(mut value: f64, power: i32) -> f64 {
    let power = power.clamp(-400, 400);
    for _ in 0..power.unsigned_abs() {
        if value == 0.0 || value.is_infinite() {
            break;
        }
        if power > 0 {
            value *= 10.0;
        } else {
            value /= 10.0;
        }
    }
    value
}

/// A thousand units to the em: `FontMatrix`'s default (TN 5176 Table 9).
const DEFAULT_MATRIX: [f64; 6] = [0.001, 0.0, 0.0, 0.001, 0.0, 0.0];

/// `first` then `second`, as a PDF's matrices compose.
fn then(first: &[f64; 6], second: &[f64; 6]) -> [f64; 6] {
    let [a, b, c, d, e, f] = *first;
    let [a2, b2, c2, d2, e2, f2] = *second;
    [
        a * a2 + b * c2,
        a * b2 + b * d2,
        c * a2 + d * c2,
        c * b2 + d * d2,
        e * a2 + f * c2 + e2,
        e * b2 + f * d2 + f2,
    ]
}

/// The charset's form: a predefined one, or a table at an offset.
#[derive(Clone, Copy)]
enum Charset {
    /// ISOAdobe, Expert or ExpertSubset (offsets 0, 1 and 2).
    Predefined(u8),
    /// A CID-keyed font naming no charset: each glyph its own CID.
    Identity,
    Table(usize),
}

/// What draws a glyph: a name-keyed font's one Private DICT, or a
/// CID-keyed font's Font DICTs, chosen per glyph by `FDSelect`.
#[derive(Clone, Copy)]
enum Keyed<'a> {
    Name { local: Index<'a> },
    Cid { fds: Index<'a>, select: usize },
}

/// A bare CFF program's first font, read for its glyphs.
#[derive(Clone, Copy)]
pub struct Cff<'a> {
    bytes: &'a [u8],
    global: Index<'a>,
    charstrings: Index<'a>,
    charset: Charset,
    /// The Top DICT's own, if it gives one.
    font_matrix: Option<[f64; 6]>,
    keyed: Keyed<'a>,
    /// The String INDEX: SIDs from 391 on.
    strings: Index<'a>,
    /// The Top DICT's Encoding: 0 Standard, 1 Expert, else an offset;
    /// none where it does not read.
    encoding: Option<usize>,
}

/// What a Top or Font DICT says that this reader uses.
struct Top {
    charstrings: Option<usize>,
    charset: usize,
    private: Option<(usize, usize)>,
    font_matrix: Option<[f64; 6]>,
    cid: bool,
    fd_array: Option<usize>,
    fd_select: Option<usize>,
    /// Its Encoding, or why it does not read: a CID-keyed font never
    /// uses one, so only a name-keyed font is refused for it.
    encoding: Result<usize, Error>,
}

fn offset(operands: &[f64], item: &'static str) -> Result<usize, Error> {
    match operands {
        [v] if *v >= 0.0 && *v <= MAX_FONT_BYTES as f64 && (*v as usize) as f64 == *v => {
            Ok(*v as usize)
        }
        _ => Err(Error::Malformed(item)),
    }
}

fn top(bytes: &[u8]) -> Result<Top, Error> {
    let mut top = Top {
        charstrings: None,
        charset: 0,
        private: None,
        font_matrix: None,
        cid: false,
        fd_array: None,
        fd_select: None,
        encoding: Ok(0),
    };
    dict(bytes, "top dict", |op, operands| {
        match op {
            15 => top.charset = offset(operands, "charset")?,
            16 => top.encoding = offset(operands, "encoding"),
            17 => top.charstrings = Some(offset(operands, "charstrings")?),
            18 => match operands {
                [size, at] => {
                    top.private = Some((offset(&[*size], "private")?, offset(&[*at], "private")?));
                }
                _ => return Err(Error::Malformed("private")),
            },
            1206 => {
                if operands != [2.0] {
                    return Err(Error::Unsupported("charstring type"));
                }
            }
            1207 => match operands {
                [a, b, c, d, e, f] => top.font_matrix = Some([*a, *b, *c, *d, *e, *f]),
                _ => return Err(Error::Malformed("font matrix")),
            },
            1230 => top.cid = true,
            1236 => top.fd_array = Some(offset(operands, "fd array")?),
            1237 => top.fd_select = Some(offset(operands, "fd select")?),
            _ => {}
        }
        Ok(())
    })?;
    Ok(top)
}

/// The local subroutines a Private DICT at `private` (its size and
/// offset) names; none where it names none.
fn local(bytes: &[u8], private: Option<(usize, usize)>) -> Result<Index<'_>, Error> {
    let Some((size, at)) = private else {
        return Ok(Index::EMPTY);
    };
    let end = at.checked_add(size).ok_or(Error::Truncated("private"))?;
    let dict_bytes = bytes.get(at..end).ok_or(Error::Truncated("private"))?;
    let mut subrs = None;
    dict(dict_bytes, "private", |op, operands| {
        if op == 19 {
            subrs = Some(offset(operands, "subrs")?);
        }
        Ok(())
    })?;
    match subrs {
        Some(relative) => {
            let at = at.checked_add(relative).ok_or(Error::Truncated("subrs"))?;
            Ok(Index::parse(bytes, at, "subrs")?.0)
        }
        None => Ok(Index::EMPTY),
    }
}

impl<'a> Cff<'a> {
    /// Reads `bytes` as a bare CFF program: its header, its Name, Top
    /// DICT, String and Global Subr INDEXes, its first font's Top DICT,
    /// CharStrings, charset and Private DICT, or, CID-keyed, its Font
    /// DICTs and FDSelect, each checked within the bytes.
    pub fn parse(bytes: &'a [u8]) -> Result<Cff<'a>, Error> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(Error::Limit("font bytes"));
        }
        let major = *bytes.first().ok_or(Error::Truncated("header"))?;
        let header = usize::from(*bytes.get(2).ok_or(Error::Truncated("header"))?);
        if major != 1 {
            return Err(Error::Unsupported("cff version"));
        }
        if header < 4 {
            return Err(Error::Malformed("header"));
        }
        let (_names, at) = Index::parse(bytes, header, "name index")?;
        let (tops, at) = Index::parse(bytes, at, "top dict index")?;
        let (strings, at) = Index::parse(bytes, at, "string index")?;
        let (global, _) = Index::parse(bytes, at, "global subrs")?;
        let top = top(tops.get(0).ok_or(Error::Missing("top dict"))?)?;
        let at = top.charstrings.ok_or(Error::Missing("charstrings"))?;
        let (charstrings, _) = Index::parse(bytes, at, "charstrings")?;
        if charstrings.count == 0 {
            return Err(Error::Missing("charstrings"));
        }
        let keyed = if top.cid {
            let at = top.fd_array.ok_or(Error::Missing("fd array"))?;
            let (fds, _) = Index::parse(bytes, at, "fd array")?;
            if fds.count == 0 {
                return Err(Error::Missing("fd array"));
            }
            let select = top.fd_select.ok_or(Error::Missing("fd select"))?;
            match bytes.get(select) {
                Some(0) => {
                    let end = select
                        .checked_add(1 + charstrings.count)
                        .ok_or(Error::Truncated("fd select"))?;
                    if end > bytes.len() {
                        return Err(Error::Truncated("fd select"));
                    }
                }
                Some(3) => {
                    let ranges = usize::from(
                        u16_at(bytes, select + 1).ok_or(Error::Truncated("fd select"))?,
                    );
                    let end = select + 3 + ranges * 3 + 2;
                    if ranges == 0 {
                        return Err(Error::Malformed("fd select"));
                    }
                    if end > bytes.len() {
                        return Err(Error::Truncated("fd select"));
                    }
                }
                Some(_) => return Err(Error::Unsupported("fd select format")),
                None => return Err(Error::Truncated("fd select")),
            }
            Keyed::Cid { fds, select }
        } else {
            Keyed::Name {
                local: local(bytes, top.private)?,
            }
        };
        let charset = match top.charset {
            0..=2 if !top.cid => Charset::Predefined(top.charset as u8),
            // No charset is defined for a CID font but its own: one
            // that names none keeps each CID at its own glyph.
            0..=2 => Charset::Identity,
            at => {
                if !matches!(bytes.get(at), Some(0..=2)) {
                    return Err(Error::Malformed("charset"));
                }
                Charset::Table(at)
            }
        };
        let font_matrix = top.font_matrix;
        if !font_matrix.is_none_or(|m| m.iter().all(|v| v.is_finite())) {
            return Err(Error::Malformed("font matrix"));
        }
        // A name-keyed font whose Encoding does not read keeps its
        // glyphs: a PDF's own encoding and names may map every code.
        let encoding = match keyed {
            Keyed::Cid { .. } => Some(0),
            Keyed::Name { .. } => top
                .encoding
                .ok()
                .filter(|&at| at < 2 || encoding_end(bytes, at).is_ok()),
        };
        Ok(Cff {
            bytes,
            global,
            charstrings,
            charset,
            font_matrix,
            keyed,
            strings,
            encoding,
        })
    }

    /// The matrix `glyph` is drawn by, glyph space to text space: a
    /// CID-keyed font's Font DICT's `FontMatrix`, where it gives one,
    /// then the Top DICT's, where that gives one; a thousand units to
    /// the em where neither does.
    pub fn glyph_matrix(&self, glyph: u16) -> Result<[f64; 6], Error> {
        if usize::from(glyph) >= self.charstrings.count {
            return Err(Error::Missing("glyph"));
        }
        let own = match self.keyed {
            Keyed::Name { .. } => None,
            Keyed::Cid { fds, select } => {
                let fd = self
                    .fd(select, glyph)
                    .ok_or(Error::Malformed("fd select"))?;
                let font = fds.get(fd).ok_or(Error::Malformed("fd select"))?;
                top(font)?.font_matrix
            }
        };
        if !own.is_none_or(|m| m.iter().all(|v| v.is_finite())) {
            return Err(Error::Malformed("font matrix"));
        }
        Ok(match (own, self.font_matrix) {
            (Some(own), Some(top)) => then(&own, &top),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => DEFAULT_MATRIX,
        })
    }

    pub fn glyph_count(&self) -> u16 {
        u16::try_from(self.charstrings.count).unwrap_or(u16::MAX)
    }

    /// Whether the font is CID-keyed (its Top DICT has `ROS`).
    pub fn is_cid(&self) -> bool {
        matches!(self.keyed, Keyed::Cid { .. })
    }

    /// The Top DICT's `FontMatrix`, glyph space to text space: by
    /// default a thousand units to the em. A CID-keyed font's glyphs may
    /// each have their own (`glyph_matrix`).
    pub fn font_matrix(&self) -> [f64; 6] {
        self.font_matrix.unwrap_or(DEFAULT_MATRIX)
    }

    /// The charset's entry for `glyph`: a SID in a name-keyed font, a
    /// CID in a CID-keyed one; glyph 0 is 0. None past the glyphs or the
    /// table.
    pub fn charset_entry(&self, glyph: u16) -> Option<u16> {
        if usize::from(glyph) >= self.charstrings.count {
            return None;
        }
        if glyph == 0 {
            return Some(0);
        }
        let at = match self.charset {
            // ISOAdobe's SIDs run with the glyph to its 228 names; the
            // Expert sets' tables are not carried here.
            Charset::Predefined(0) => return (glyph <= 228).then_some(glyph),
            Charset::Predefined(_) => return None,
            Charset::Identity => return Some(glyph),
            Charset::Table(at) => at,
        };
        let format = *self.bytes.get(at)?;
        let mut at = at + 1;
        if format == 0 {
            return u16_at(self.bytes, at + 2 * (usize::from(glyph) - 1));
        }
        // Ranges: a first entry and how many follow it.
        let mut gid = 1u32;
        loop {
            let first = u16_at(self.bytes, at)?;
            let left = if format == 1 {
                u32::from(*self.bytes.get(at + 2)?)
            } else {
                u32::from(u16_at(self.bytes, at + 2)?)
            };
            if u32::from(glyph) <= gid + left {
                return u16::try_from(u32::from(first) + (u32::from(glyph) - gid)).ok();
            }
            gid += left + 1;
            at += if format == 1 { 3 } else { 4 };
            if gid >= self.charstrings.count as u32 {
                return None;
            }
        }
    }

    /// The glyph a CID-keyed font draws `cid` by, through its charset;
    /// none where the charset does not name it.
    pub fn glyph_for_cid(&self, cid: u16) -> Option<u16> {
        if !self.is_cid() {
            return None;
        }
        self.glyph_for_entry(cid)
    }

    /// The glyph whose charset entry is `entry`: tried as its own glyph,
    /// as subsets keep them, then by one walk of the charset. A charset
    /// naming an entry twice may give either glyph.
    fn glyph_for_entry(&self, entry: u16) -> Option<u16> {
        if self.charset_entry(entry) == Some(entry) {
            return Some(entry);
        }
        self.find_entry(|e| e == entry)
    }

    /// The first glyph whose charset entry `hit` takes, by one walk of
    /// the charset from glyph 0: its entries or its ranges, an entry a
    /// glyph at most.
    fn find_entry(&self, mut hit: impl FnMut(u16) -> bool) -> Option<u16> {
        let count = self.charstrings.count;
        let at = match self.charset {
            Charset::Table(at) => at,
            // ISOAdobe to SID 228, and a CID-keyed font naming none, keep
            // each entry at its glyph; the Expert sets name nothing.
            Charset::Predefined(0) | Charset::Identity => {
                let last = match self.charset {
                    Charset::Identity => count,
                    _ => count.min(229),
                };
                return (0..last)
                    .filter_map(|g| u16::try_from(g).ok())
                    .find(|&g| hit(g));
            }
            Charset::Predefined(_) => return hit(0).then_some(0),
        };
        if hit(0) {
            return Some(0);
        }
        let format = *self.bytes.get(at)?;
        let mut at = at + 1;
        let mut glyph = 1usize;
        while glyph < count {
            if format == 0 {
                if hit(u16_at(self.bytes, at)?) {
                    return u16::try_from(glyph).ok();
                }
                at += 2;
                glyph += 1;
                continue;
            }
            let first = u16_at(self.bytes, at)?;
            let left = if format == 1 {
                u16::from(*self.bytes.get(at + 2)?)
            } else {
                u16_at(self.bytes, at + 2)?
            };
            for step in 0..=left {
                if glyph >= count {
                    return None;
                }
                if hit(first.checked_add(step)?) {
                    return u16::try_from(glyph).ok();
                }
                glyph += 1;
            }
            at += if format == 1 { 3 } else { 4 };
        }
        None
    }

    /// A SID's name: one of the 391 standard strings (TN 5176 Appendix
    /// A), or from 391 on the String INDEX's.
    pub fn sid_name(&self, sid: u16) -> Option<&'a [u8]> {
        let sid = usize::from(sid);
        match STANDARD_STRINGS.get(sid) {
            Some(name) => Some(name.as_bytes()),
            None => self.strings.get(sid - STANDARD_STRINGS.len()),
        }
    }

    /// A name-keyed font's name for `glyph`, through its charset; none in
    /// a CID-keyed font, past the glyphs, or for an Expert charset.
    pub fn glyph_name(&self, glyph: u16) -> Option<&'a [u8]> {
        if self.is_cid() {
            return None;
        }
        self.sid_name(self.charset_entry(glyph)?)
    }

    /// The first glyph a name-keyed font names `name`, by one walk of the
    /// charset comparing each glyph's name: a standard string's, or the
    /// font's own, an own copy of a standard name among them, as a
    /// subsetter may write one.
    pub fn glyph_by_name(&self, name: &[u8]) -> Option<u16> {
        if self.is_cid() {
            return None;
        }
        self.find_entry(|sid| self.sid_name(sid) == Some(name))
    }

    /// A name-keyed font's built-in encoding; none for a CID-keyed font.
    pub fn built_in_encoding(&self) -> Option<BuiltIn> {
        if self.is_cid() {
            return None;
        }
        Some(match self.encoding {
            Some(0) => BuiltIn::Standard,
            Some(1) => BuiltIn::Expert,
            Some(_) => BuiltIn::Custom,
            None => BuiltIn::Unreadable,
        })
    }

    /// The glyph a custom built-in encoding gives `code` (TN 5176 §12):
    /// its table, of format 0 (a code a glyph from glyph 1) or 1 (ranges
    /// of codes), then its supplements, each a code and a SID. None for
    /// the predefined encodings, whose codes a caller maps by name.
    pub fn encoded_glyph(&self, code: u8) -> Option<u16> {
        if self.built_in_encoding() != Some(BuiltIn::Custom) {
            return None;
        }
        let at = self.encoding?;
        let head = *self.bytes.get(at)?;
        let count = *self.bytes.get(at + 1)?;
        let mut glyph = 1u16;
        let mut found = None;
        let supplements = match head & 0x7f {
            0 => {
                for i in 0..usize::from(count) {
                    if *self.bytes.get(at + 2 + i)? == code && found.is_none() {
                        found = Some(glyph);
                    }
                    glyph += 1;
                }
                at + 2 + usize::from(count)
            }
            1 => {
                for r in 0..usize::from(count) {
                    let first = *self.bytes.get(at + 2 + 2 * r)?;
                    let left = *self.bytes.get(at + 3 + 2 * r)?;
                    if found.is_none() && (first..=first.saturating_add(left)).contains(&code) {
                        found = Some(glyph + u16::from(code - first));
                    }
                    glyph += u16::from(left) + 1;
                }
                at + 2 + 2 * usize::from(count)
            }
            _ => return None,
        };
        let found = found.filter(|&g| usize::from(g) < self.charstrings.count);
        if found.is_some() || head & 0x80 == 0 {
            return found;
        }
        let sups = usize::from(*self.bytes.get(supplements)?);
        for s in 0..sups {
            let at = supplements + 1 + 3 * s;
            if *self.bytes.get(at)? == code {
                return self.glyph_for_entry(u16_at(self.bytes, at + 1)?);
            }
        }
        None
    }

    /// The CFF in an OpenType program (`OTTO`): its `CFF ` table read as
    /// `parse` reads a bare one. A program of TrueType outlines is
    /// `Unsupported` here, for `sfnt` to read.
    pub fn parse_open_type(bytes: &'a [u8]) -> Result<Cff<'a>, Error> {
        Cff::parse(Cff::open_type_table(bytes)?)
    }

    /// The bytes of an OpenType program's `CFF ` table, its directory
    /// read as `sfnt` reads one: a bare CFF program for `parse`.
    pub fn open_type_table(bytes: &'a [u8]) -> Result<&'a [u8], Error> {
        const DIRECTORY: &str = "table directory";
        if bytes.len() > MAX_FONT_BYTES {
            return Err(Error::Limit("font bytes"));
        }
        // The versions as `sfnt` reads them, its refusals mirrored.
        match u32_at(bytes, 0).ok_or(Error::Truncated(DIRECTORY))? {
            0x4f54_544f => {}
            0x0001_0000 | 0x7472_7565 => return Err(Error::Unsupported("open type outlines")),
            0x7474_6366 => return Err(Error::Unsupported("font collection")),
            _ => return Err(Error::Malformed("sfnt version")),
        }
        let tables = usize::from(u16_at(bytes, 4).ok_or(Error::Truncated(DIRECTORY))?);
        if tables > MAX_TABLES {
            return Err(Error::Limit("tables"));
        }
        let mut found = None;
        // Every record read and held to the bytes, as `sfnt` holds them.
        for t in 0..tables {
            let record = 12 + 16 * t;
            let tag = bytes
                .get(record..record + 4)
                .ok_or(Error::Truncated(DIRECTORY))?;
            let start = u32_at(bytes, record + 8).ok_or(Error::Truncated(DIRECTORY))?;
            let len = u32_at(bytes, record + 12).ok_or(Error::Truncated(DIRECTORY))?;
            let table = usize::try_from(start)
                .ok()
                .zip(usize::try_from(len).ok())
                .and_then(|(start, len)| bytes.get(start..start.checked_add(len)?))
                .ok_or(Error::Truncated("table record"))?;
            if tag == b"CFF " {
                if found.is_some() {
                    return Err(Error::Malformed("duplicate table"));
                }
                found = Some(table);
            }
        }
        found.ok_or(Error::Missing("CFF table"))
    }

    /// The Font DICT index `glyph` is drawn under, by `FDSelect`.
    fn fd(&self, select: usize, glyph: u16) -> Option<usize> {
        match *self.bytes.get(select)? {
            0 => self
                .bytes
                .get(select + 1 + usize::from(glyph))
                .map(|&fd| usize::from(fd)),
            _ => {
                // Ranges in order of their first glyph (TN 5176 §19):
                // the last whose first is at or before the glyph, found by
                // halves, holds it if the next begins after it.
                let ranges = usize::from(u16_at(self.bytes, select + 1)?);
                let first = |r: usize| u16_at(self.bytes, select + 3 + r * 3);
                let (mut lo, mut hi) = (0, ranges);
                while lo + 1 < hi {
                    let mid = lo + (hi - lo) / 2;
                    if first(mid)? <= glyph {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                let at = select + 3 + lo * 3;
                let next = first(lo + 1)?;
                (first(lo)? <= glyph && glyph < next)
                    .then(|| self.bytes.get(at + 2).map(|&fd| usize::from(fd)))
                    .flatten()
            }
        }
    }

    /// Decodes `glyph`'s charstring into `sink`. A glyph that does not
    /// read stops with its error, what it handed the sink before then
    /// left to the caller to discard.
    pub fn outline(&self, glyph: u16, sink: &mut impl Sink) -> Result<(), Error> {
        self.outline_counted(glyph, sink, &mut 0)
    }

    /// `outline`, adding to `operations` the operators and operands the
    /// glyph's run took, its subroutines' among them, whether it reads or
    /// not: what a caller charges as the glyph's work.
    pub fn outline_counted(
        &self,
        glyph: u16,
        sink: &mut impl Sink,
        operations: &mut u32,
    ) -> Result<(), Error> {
        self.outline_limited(glyph, sink, operations, MAX_OPERATIONS)
    }

    pub(crate) fn outline_limited(
        &self,
        glyph: u16,
        sink: &mut impl Sink,
        operations: &mut u32,
        limit: u32,
    ) -> Result<(), Error> {
        let code = self
            .charstrings
            .get(usize::from(glyph))
            .ok_or(Error::Missing("glyph"))?;
        let local = match self.keyed {
            Keyed::Name { local } => local,
            Keyed::Cid { fds, select } => {
                let fd = self
                    .fd(select, glyph)
                    .ok_or(Error::Malformed("fd select"))?;
                let font = fds.get(fd).ok_or(Error::Malformed("fd select"))?;
                local(self.bytes, top(font)?.private)?
            }
        };
        let mut run = Run {
            stack: [0.0; MAX_STACK],
            len: 0,
            x: 0.0,
            y: 0.0,
            stems: 0,
            width_seen: false,
            open: false,
            ended: false,
            operations: 0,
            limit: limit.min(MAX_OPERATIONS),
            segments: 0,
            global: self.global,
            local,
            sink,
        };
        let ran = run.exec(code, 0);
        *operations = operations.saturating_add(run.operations);
        ran?;
        if !run.ended {
            return Err(Error::Malformed("charstring end"));
        }
        Ok(())
    }

    /// Whether the charset names glyphs: false under the predefined
    /// Expert and ExpertSubset charsets, whose names this crate does not
    /// carry, and in a CID-keyed font.
    pub fn names_glyphs(&self) -> bool {
        !self.is_cid() && !matches!(self.charset, Charset::Predefined(1..))
    }
}

/// Checks a custom encoding at `at` (TN 5176 §12): its format (0 or 1,
/// the high bit flagging supplements), its codes or ranges and its
/// supplements within the bytes; gives where it ends.
fn encoding_end(bytes: &[u8], at: usize) -> Result<usize, Error> {
    const ITEM: &str = "encoding";
    let head = *bytes.get(at).ok_or(Error::Truncated(ITEM))?;
    let count = usize::from(*bytes.get(at + 1).ok_or(Error::Truncated(ITEM))?);
    let table = match head & 0x7f {
        0 => count,
        1 => 2 * count,
        _ => return Err(Error::Malformed(ITEM)),
    };
    let mut end = at + 2 + table;
    if head & 0x80 != 0 {
        let sups = usize::from(*bytes.get(end).ok_or(Error::Truncated(ITEM))?);
        end += 1 + 3 * sups;
    }
    if end > bytes.len() {
        return Err(Error::Truncated(ITEM));
    }
    Ok(end)
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// A subroutine index's bias (TN 5177 §4.7).
fn bias(index: &Index<'_>) -> i64 {
    match index.count {
        0..=1239 => 107,
        1240..=33899 => 1131,
        _ => 32768,
    }
}

/// One glyph's charstring being run.
struct Run<'a, 's, S> {
    stack: [f64; MAX_STACK],
    len: usize,
    x: f64,
    y: f64,
    stems: usize,
    width_seen: bool,
    open: bool,
    ended: bool,
    operations: u32,
    limit: u32,
    segments: u32,
    global: Index<'a>,
    local: Index<'a>,
    sink: &'s mut S,
}

const ITEM: &str = "charstring";

impl<S: Sink> Run<'_, '_, S> {
    fn arg(&self, i: usize) -> f64 {
        self.stack.get(i).copied().unwrap_or(0.0)
    }

    fn operand(&mut self, value: f64) -> Result<(), Error> {
        let slot = self
            .stack
            .get_mut(self.len)
            .ok_or(Error::Limit("charstring stack"))?;
        *slot = value;
        self.len += 1;
        Ok(())
    }

    /// The operands past a width a first stack-clearing operator may
    /// carry: `extra` says whether more operands came than its own.
    fn width(&mut self, extra: bool) -> usize {
        let first = if !self.width_seen && extra { 1 } else { 0 };
        self.width_seen = true;
        first
    }

    fn segment(&mut self) -> Result<(), Error> {
        self.segments += 1;
        if self.segments > MAX_SEGMENTS {
            return Err(Error::Limit("outline segments"));
        }
        Ok(())
    }

    fn refused(ok: bool) -> Result<(), Error> {
        if ok {
            Ok(())
        } else {
            Err(Error::Refused("outline"))
        }
    }

    fn close(&mut self) -> Result<(), Error> {
        if self.open {
            self.open = false;
            Self::refused(self.sink.close())?;
        }
        Ok(())
    }

    fn move_by(&mut self, dx: f64, dy: f64) -> Result<(), Error> {
        self.close()?;
        self.x += dx;
        self.y += dy;
        self.segment()?;
        self.open = true;
        Self::refused(self.sink.move_to(self.x as f32, self.y as f32))
    }

    /// A segment begun with no move starts its contour where the pen is.
    fn begin(&mut self) -> Result<(), Error> {
        if !self.open {
            self.segment()?;
            self.open = true;
            Self::refused(self.sink.move_to(self.x as f32, self.y as f32))?;
        }
        Ok(())
    }

    fn line_by(&mut self, dx: f64, dy: f64) -> Result<(), Error> {
        self.begin()?;
        self.x += dx;
        self.y += dy;
        self.segment()?;
        Self::refused(self.sink.line_to(self.x as f32, self.y as f32))
    }

    fn curve_by(
        &mut self,
        dx1: f64,
        dy1: f64,
        dx2: f64,
        dy2: f64,
        dx3: f64,
        dy3: f64,
    ) -> Result<(), Error> {
        self.begin()?;
        let (x1, y1) = (self.x + dx1, self.y + dy1);
        let (x2, y2) = (x1 + dx2, y1 + dy2);
        self.x = x2 + dx3;
        self.y = y2 + dy3;
        self.segment()?;
        Self::refused(self.sink.curve_to(
            x1 as f32,
            y1 as f32,
            x2 as f32,
            y2 as f32,
            self.x as f32,
            self.y as f32,
        ))
    }

    fn stems(&mut self) -> Result<(), Error> {
        let first = self.width(self.len % 2 == 1);
        // Stems come in pairs: an odd count past the width is malformed.
        if !(self.len - first).is_multiple_of(2) {
            return Err(Error::Malformed(ITEM));
        }
        self.stems += (self.len - first) / 2;
        if self.stems > MAX_STEMS {
            return Err(Error::Limit("stem hints"));
        }
        Ok(())
    }

    /// Runs `code`, `depth` calls deep.
    fn exec(&mut self, code: &[u8], depth: usize) -> Result<(), Error> {
        let mut at = 0;
        while let Some(&b0) = code.get(at) {
            at += 1;
            self.operations += 1;
            if self.operations > self.limit {
                return Err(Error::Limit("charstring operations"));
            }
            match b0 {
                28 => {
                    let v = u16_at(code, at).ok_or(Error::Truncated(ITEM))?;
                    at += 2;
                    self.operand(f64::from(v as i16))?;
                    continue;
                }
                32..=246 => {
                    self.operand(f64::from(i32::from(b0) - 139))?;
                    continue;
                }
                247..=254 => {
                    let b1 = i32::from(*code.get(at).ok_or(Error::Truncated(ITEM))?);
                    at += 1;
                    let v = if b0 < 251 {
                        (i32::from(b0) - 247) * 256 + b1 + 108
                    } else {
                        -(i32::from(b0) - 251) * 256 - b1 - 108
                    };
                    self.operand(f64::from(v))?;
                    continue;
                }
                255 => {
                    let b = code.get(at..at + 4).ok_or(Error::Truncated(ITEM))?;
                    at += 4;
                    let mut raw = [0u8; 4];
                    raw.copy_from_slice(b);
                    self.operand(f64::from(i32::from_be_bytes(raw)) / 65536.0)?;
                    continue;
                }
                _ => {}
            }
            let n = self.len;
            match b0 {
                // hstem, vstem, hstemhm, vstemhm
                1 | 3 | 18 | 23 => self.stems()?,
                // hintmask, cntrmask: stems before it are vstems.
                19 | 20 => {
                    if n > 0 {
                        self.stems()?;
                    } else {
                        self.width_seen = true;
                    }
                    at += self.stems.div_ceil(8);
                    if at > code.len() {
                        return Err(Error::Truncated(ITEM));
                    }
                }
                // rmoveto
                21 => {
                    let f = self.width(n > 2);
                    if n - f != 2 {
                        return Err(Error::Malformed(ITEM));
                    }
                    self.move_by(self.arg(f), self.arg(f + 1))?;
                }
                // hmoveto, vmoveto
                22 | 4 => {
                    let f = self.width(n > 1);
                    if n - f != 1 {
                        return Err(Error::Malformed(ITEM));
                    }
                    let d = self.arg(f);
                    if b0 == 22 {
                        self.move_by(d, 0.0)?;
                    } else {
                        self.move_by(0.0, d)?;
                    }
                }
                // rlineto
                5 => {
                    if n == 0 || !n.is_multiple_of(2) {
                        return Err(Error::Malformed(ITEM));
                    }
                    for i in (0..n).step_by(2) {
                        self.line_by(self.arg(i), self.arg(i + 1))?;
                    }
                }
                // hlineto, vlineto: alternating
                6 | 7 => {
                    if n == 0 {
                        return Err(Error::Malformed(ITEM));
                    }
                    let mut horizontal = b0 == 6;
                    for i in 0..n {
                        let d = self.arg(i);
                        if horizontal {
                            self.line_by(d, 0.0)?;
                        } else {
                            self.line_by(0.0, d)?;
                        }
                        horizontal = !horizontal;
                    }
                }
                // rrcurveto
                8 => {
                    if n == 0 || !n.is_multiple_of(6) {
                        return Err(Error::Malformed(ITEM));
                    }
                    for i in (0..n).step_by(6) {
                        self.curve6(i)?;
                    }
                }
                // rcurveline
                24 => {
                    if n < 8 || !(n - 2).is_multiple_of(6) {
                        return Err(Error::Malformed(ITEM));
                    }
                    for i in (0..n - 2).step_by(6) {
                        self.curve6(i)?;
                    }
                    self.line_by(self.arg(n - 2), self.arg(n - 1))?;
                }
                // rlinecurve
                25 => {
                    if n < 8 || !(n - 6).is_multiple_of(2) {
                        return Err(Error::Malformed(ITEM));
                    }
                    for i in (0..n - 6).step_by(2) {
                        self.line_by(self.arg(i), self.arg(i + 1))?;
                    }
                    self.curve6(n - 6)?;
                }
                // vvcurveto, hhcurveto
                26 | 27 => {
                    let mut i = n % 4;
                    if i > 1 || n < 4 {
                        return Err(Error::Malformed(ITEM));
                    }
                    let mut across = if i == 1 { self.arg(0) } else { 0.0 };
                    while i + 4 <= n {
                        let (a, b, c, d) = (
                            self.arg(i),
                            self.arg(i + 1),
                            self.arg(i + 2),
                            self.arg(i + 3),
                        );
                        if b0 == 26 {
                            self.curve_by(across, a, b, c, 0.0, d)?;
                        } else {
                            self.curve_by(a, across, b, c, d, 0.0)?;
                        }
                        across = 0.0;
                        i += 4;
                    }
                }
                // vhcurveto, hvcurveto: alternating, a last odd operand
                // the final curve's cross delta.
                30 | 31 => {
                    if n < 4 || !matches!(n % 8, 0 | 1 | 4 | 5) {
                        return Err(Error::Malformed(ITEM));
                    }
                    let mut horizontal = b0 == 31;
                    let mut i = 0;
                    while i + 4 <= n {
                        let last = if n - i == 5 { self.arg(i + 4) } else { 0.0 };
                        let (a, b, c, d) = (
                            self.arg(i),
                            self.arg(i + 1),
                            self.arg(i + 2),
                            self.arg(i + 3),
                        );
                        if horizontal {
                            self.curve_by(a, 0.0, b, c, last, d)?;
                        } else {
                            self.curve_by(0.0, a, b, c, d, last)?;
                        }
                        horizontal = !horizontal;
                        i += if n - i == 5 { 5 } else { 4 };
                    }
                }
                // callsubr, callgsubr
                10 | 29 => {
                    if n == 0 {
                        return Err(Error::Malformed(ITEM));
                    }
                    if depth >= MAX_SUBR_DEPTH {
                        return Err(Error::Limit("subroutine depth"));
                    }
                    let index = if b0 == 10 { self.local } else { self.global };
                    self.len -= 1;
                    let number = self.arg(self.len);
                    let i = (number as i64)
                        .checked_add(bias(&index))
                        .ok_or(Error::Malformed(ITEM))?;
                    let subr = usize::try_from(i)
                        .ok()
                        .and_then(|i| index.get(i))
                        .ok_or(Error::Missing("subroutine"))?;
                    self.exec(subr, depth + 1)?;
                    if self.ended {
                        return Ok(());
                    }
                    continue;
                }
                // return
                11 => return Ok(()),
                // endchar
                14 => {
                    let f = self.width(n == 1 || n == 5);
                    if n - f == 4 {
                        return Err(Error::Unsupported("seac"));
                    }
                    if n - f != 0 {
                        return Err(Error::Malformed(ITEM));
                    }
                    self.close()?;
                    self.ended = true;
                    return Ok(());
                }
                12 => {
                    let b1 = *code.get(at).ok_or(Error::Truncated(ITEM))?;
                    at += 1;
                    self.flex(b1, n)?;
                }
                _ => return Err(Error::Malformed(ITEM)),
            }
            self.len = 0;
        }
        Ok(())
    }

    fn curve6(&mut self, i: usize) -> Result<(), Error> {
        self.curve_by(
            self.arg(i),
            self.arg(i + 1),
            self.arg(i + 2),
            self.arg(i + 3),
            self.arg(i + 4),
            self.arg(i + 5),
        )
    }

    /// The flex operators (TN 5177 §4.1), each two curves, drawn as
    /// curves whatever their depth.
    fn flex(&mut self, op: u8, n: usize) -> Result<(), Error> {
        let v: [f64; 13] = core::array::from_fn(|i| self.arg(i));
        let a = |i: usize| v.get(i).copied().unwrap_or(0.0);
        match (op, n) {
            // flex
            (35, 13) => {
                self.curve6(0)?;
                self.curve6(6)
            }
            // hflex
            (34, 7) => {
                let (d1, d2, dy2, d3, d4, d5, d6) = (a(0), a(1), a(2), a(3), a(4), a(5), a(6));
                self.curve_by(d1, 0.0, d2, dy2, d3, 0.0)?;
                self.curve_by(d4, 0.0, d5, -dy2, d6, 0.0)
            }
            // hflex1
            (36, 9) => {
                let (dx1, dy1, dx2, dy2, dx3) = (a(0), a(1), a(2), a(3), a(4));
                let (dx4, dx5, dy5, dx6) = (a(5), a(6), a(7), a(8));
                self.curve_by(dx1, dy1, dx2, dy2, dx3, 0.0)?;
                self.curve_by(dx4, 0.0, dx5, dy5, dx6, -(dy1 + dy2 + dy5))
            }
            // flex1: the last a dx or a dy by which the deltas run more.
            (37, 11) => {
                let (mut sx, mut sy) = (0.0, 0.0);
                for i in (0..10).step_by(2) {
                    sx += a(i);
                    sy += a(i + 1);
                }
                let d6 = a(10);
                let (dx6, dy6) = if fabs(sx) > fabs(sy) {
                    (d6, -sy)
                } else {
                    (-sx, d6)
                };
                self.curve6(0)?;
                self.curve_by(a(6), a(7), a(8), a(9), dx6, dy6)
            }
            (34..=37, _) => Err(Error::Malformed(ITEM)),
            // dotsection: deprecated, and a no-op (TN 5177 Appendix B).
            (0, _) => Ok(()),
            _ => Err(Error::Unsupported("charstring operator")),
        }
    }
}

fn fabs(v: f64) -> f64 {
    if v < 0.0 {
        -v
    } else {
        v
    }
}

/// A name-keyed font's built-in encoding (TN 5176 §12): one of the two
/// predefined, whose codes a caller maps by name, or its own table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuiltIn {
    Standard,
    Expert,
    Custom,
    /// A custom one that does not read: its format not TN 5176's, or its
    /// table or supplements past the bytes. It maps no code.
    Unreadable,
}

/// The 391 standard strings, SIDs 0 to 390 (TN 5176 Appendix A).
const STANDARD_STRINGS: &[&str] = &[
    ".notdef",
    "space",
    "exclam",
    "quotedbl",
    "numbersign",
    "dollar",
    "percent",
    "ampersand",
    "quoteright",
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
    "quoteleft",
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
    "exclamdown",
    "cent",
    "sterling",
    "fraction",
    "yen",
    "florin",
    "section",
    "currency",
    "quotesingle",
    "quotedblleft",
    "guillemotleft",
    "guilsinglleft",
    "guilsinglright",
    "fi",
    "fl",
    "endash",
    "dagger",
    "daggerdbl",
    "periodcentered",
    "paragraph",
    "bullet",
    "quotesinglbase",
    "quotedblbase",
    "quotedblright",
    "guillemotright",
    "ellipsis",
    "perthousand",
    "questiondown",
    "grave",
    "acute",
    "circumflex",
    "tilde",
    "macron",
    "breve",
    "dotaccent",
    "dieresis",
    "ring",
    "cedilla",
    "hungarumlaut",
    "ogonek",
    "caron",
    "emdash",
    "AE",
    "ordfeminine",
    "Lslash",
    "Oslash",
    "OE",
    "ordmasculine",
    "ae",
    "dotlessi",
    "lslash",
    "oslash",
    "oe",
    "germandbls",
    "onesuperior",
    "logicalnot",
    "mu",
    "trademark",
    "Eth",
    "onehalf",
    "plusminus",
    "Thorn",
    "onequarter",
    "divide",
    "brokenbar",
    "degree",
    "thorn",
    "threequarters",
    "twosuperior",
    "registered",
    "minus",
    "eth",
    "multiply",
    "threesuperior",
    "copyright",
    "Aacute",
    "Acircumflex",
    "Adieresis",
    "Agrave",
    "Aring",
    "Atilde",
    "Ccedilla",
    "Eacute",
    "Ecircumflex",
    "Edieresis",
    "Egrave",
    "Iacute",
    "Icircumflex",
    "Idieresis",
    "Igrave",
    "Ntilde",
    "Oacute",
    "Ocircumflex",
    "Odieresis",
    "Ograve",
    "Otilde",
    "Scaron",
    "Uacute",
    "Ucircumflex",
    "Udieresis",
    "Ugrave",
    "Yacute",
    "Ydieresis",
    "Zcaron",
    "aacute",
    "acircumflex",
    "adieresis",
    "agrave",
    "aring",
    "atilde",
    "ccedilla",
    "eacute",
    "ecircumflex",
    "edieresis",
    "egrave",
    "iacute",
    "icircumflex",
    "idieresis",
    "igrave",
    "ntilde",
    "oacute",
    "ocircumflex",
    "odieresis",
    "ograve",
    "otilde",
    "scaron",
    "uacute",
    "ucircumflex",
    "udieresis",
    "ugrave",
    "yacute",
    "ydieresis",
    "zcaron",
    "exclamsmall",
    "Hungarumlautsmall",
    "dollaroldstyle",
    "dollarsuperior",
    "ampersandsmall",
    "Acutesmall",
    "parenleftsuperior",
    "parenrightsuperior",
    "twodotenleader",
    "onedotenleader",
    "zerooldstyle",
    "oneoldstyle",
    "twooldstyle",
    "threeoldstyle",
    "fouroldstyle",
    "fiveoldstyle",
    "sixoldstyle",
    "sevenoldstyle",
    "eightoldstyle",
    "nineoldstyle",
    "commasuperior",
    "threequartersemdash",
    "periodsuperior",
    "questionsmall",
    "asuperior",
    "bsuperior",
    "centsuperior",
    "dsuperior",
    "esuperior",
    "isuperior",
    "lsuperior",
    "msuperior",
    "nsuperior",
    "osuperior",
    "rsuperior",
    "ssuperior",
    "tsuperior",
    "ff",
    "ffi",
    "ffl",
    "parenleftinferior",
    "parenrightinferior",
    "Circumflexsmall",
    "hyphensuperior",
    "Gravesmall",
    "Asmall",
    "Bsmall",
    "Csmall",
    "Dsmall",
    "Esmall",
    "Fsmall",
    "Gsmall",
    "Hsmall",
    "Ismall",
    "Jsmall",
    "Ksmall",
    "Lsmall",
    "Msmall",
    "Nsmall",
    "Osmall",
    "Psmall",
    "Qsmall",
    "Rsmall",
    "Ssmall",
    "Tsmall",
    "Usmall",
    "Vsmall",
    "Wsmall",
    "Xsmall",
    "Ysmall",
    "Zsmall",
    "colonmonetary",
    "onefitted",
    "rupiah",
    "Tildesmall",
    "exclamdownsmall",
    "centoldstyle",
    "Lslashsmall",
    "Scaronsmall",
    "Zcaronsmall",
    "Dieresissmall",
    "Brevesmall",
    "Caronsmall",
    "Dotaccentsmall",
    "Macronsmall",
    "figuredash",
    "hypheninferior",
    "Ogoneksmall",
    "Ringsmall",
    "Cedillasmall",
    "questiondownsmall",
    "oneeighth",
    "threeeighths",
    "fiveeighths",
    "seveneighths",
    "onethird",
    "twothirds",
    "zerosuperior",
    "foursuperior",
    "fivesuperior",
    "sixsuperior",
    "sevensuperior",
    "eightsuperior",
    "ninesuperior",
    "zeroinferior",
    "oneinferior",
    "twoinferior",
    "threeinferior",
    "fourinferior",
    "fiveinferior",
    "sixinferior",
    "seveninferior",
    "eightinferior",
    "nineinferior",
    "centinferior",
    "dollarinferior",
    "periodinferior",
    "commainferior",
    "Agravesmall",
    "Aacutesmall",
    "Acircumflexsmall",
    "Atildesmall",
    "Adieresissmall",
    "Aringsmall",
    "AEsmall",
    "Ccedillasmall",
    "Egravesmall",
    "Eacutesmall",
    "Ecircumflexsmall",
    "Edieresissmall",
    "Igravesmall",
    "Iacutesmall",
    "Icircumflexsmall",
    "Idieresissmall",
    "Ethsmall",
    "Ntildesmall",
    "Ogravesmall",
    "Oacutesmall",
    "Ocircumflexsmall",
    "Otildesmall",
    "Odieresissmall",
    "OEsmall",
    "Oslashsmall",
    "Ugravesmall",
    "Uacutesmall",
    "Ucircumflexsmall",
    "Udieresissmall",
    "Yacutesmall",
    "Thornsmall",
    "Ydieresissmall",
    "001.000",
    "001.001",
    "001.002",
    "001.003",
    "Black",
    "Bold",
    "Book",
    "Light",
    "Medium",
    "Regular",
    "Roman",
    "Semibold",
];

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::STANDARD_STRINGS;

    /// The table's count and each run's ends, as TN 5176 Appendix A
    /// numbers them.
    #[test]
    fn the_standard_strings_are_where_their_sids_say() {
        assert_eq!(STANDARD_STRINGS.len(), 391);
        for (sid, name) in [
            (0, ".notdef"),
            (1, "space"),
            (34, "A"),
            (59, "Z"),
            (66, "a"),
            (91, "z"),
            (95, "asciitilde"),
            (96, "exclamdown"),
            (104, "quotesingle"),
            (137, "emdash"),
            (138, "AE"),
            (170, "copyright"),
            (171, "Aacute"),
            (228, "zcaron"),
            (174, "Agrave"),
            (199, "Zcaron"),
            (229, "exclamsmall"),
            (250, "threequartersemdash"),
            (266, "ff"),
            (274, "Asmall"),
            (299, "Zsmall"),
            (300, "colonmonetary"),
            (302, "rupiah"),
            (314, "figuredash"),
            (346, "commainferior"),
            (347, "Agravesmall"),
            (348, "Aacutesmall"),
            (363, "Ethsmall"),
            (377, "Thornsmall"),
            (378, "Ydieresissmall"),
            (379, "001.000"),
            (382, "001.003"),
            (383, "Black"),
            (390, "Semibold"),
        ] {
            assert_eq!(STANDARD_STRINGS.get(sid), Some(&name), "SID {sid}");
        }
        // No name twice.
        for (i, a) in STANDARD_STRINGS.iter().enumerate() {
            assert!(!STANDARD_STRINGS[..i].contains(a), "{a} twice");
        }
    }
}
