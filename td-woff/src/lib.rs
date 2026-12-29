//! Web font containers (DESIGN.md): which container a font's bytes are
//! in, and WOFF 1.0 and 2.0 decoded into the sfnt bytes td-font reads, in
//! storage the caller supplies. `no_std`; it opens nothing and
//! allocates nothing of its own but td-inflate's Huffman tables.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_inflate::allocation::Reservations;
pub use td_inflate::{RawError, WINDOW_BYTES};

/// The most bytes a decoded font may hold: td-font's own bound.
pub const MAX_SFNT_BYTES: usize = 32 * 1024 * 1024;
/// The most tables a WOFF may hold: td-font's own bound.
pub const MAX_TABLES: usize = 64;

const HEADER: usize = 44;
const ENTRY: usize = 20;
const SFNT_HEADER: usize = 12;
const RECORD: usize = 16;

const TRUETYPE: u32 = 0x0001_0000;
const APPLE_TRUE: u32 = u32::from_be_bytes(*b"true");
const OTTO: u32 = u32::from_be_bytes(*b"OTTO");

/// What a font's first four bytes say it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// An sfnt of TrueType outlines (`00 01 00 00` or `true`), read as
    /// it is.
    TrueType,
    /// An sfnt of CFF outlines (`OTTO`).
    Cff,
    /// A TrueType or OpenType collection (`ttcf`).
    Collection,
    /// WOFF 1.0 (`wOFF`), which `Woff` decodes.
    Woff,
    /// WOFF 2.0 (`wOF2`), decoded by `Woff2`.
    Woff2,
    /// None of these, or fewer than four bytes.
    Unknown,
}

/// The container `bytes` begin as; nothing past the tag is read.
pub fn sniff(bytes: &[u8]) -> Container {
    let Some(&[a, b, c, d]) = bytes.first_chunk::<4>() else {
        return Container::Unknown;
    };
    match &[a, b, c, d] {
        b"\x00\x01\x00\x00" | b"true" => Container::TrueType,
        b"OTTO" => Container::Cff,
        b"ttcf" => Container::Collection,
        b"wOFF" => Container::Woff,
        b"wOF2" => Container::Woff2,
        _ => Container::Unknown,
    }
}

/// Why a container was refused, each naming its item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bytes end before the item.
    Truncated(&'static str),
    /// The item is not as the format has it.
    Malformed(&'static str),
    /// The item passes one of this crate's bounds.
    Limit(&'static str),
    /// The caller's storage is not the size `sfnt_len` asks.
    Storage,
    /// A table's zlib stream did not inflate.
    Inflate(RawError),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Truncated(item) => write!(f, "font container truncated at {item}"),
            Self::Malformed(item) => write!(f, "malformed font container {item}"),
            Self::Limit(item) => write!(f, "font container {item} past its bound"),
            Self::Storage => f.write_str("font container storage is not the decoded size"),
            Self::Inflate(error) => write!(f, "font table did not inflate: {error}"),
        }
    }
}

impl core::error::Error for Error {}

fn u16_at(bytes: &[u8], at: usize, item: &'static str) -> Result<u16, Error> {
    let end = at.checked_add(2).ok_or(Error::Truncated(item))?;
    let field = bytes.get(at..end).ok_or(Error::Truncated(item))?;
    let pair: [u8; 2] = field.try_into().map_err(|_| Error::Truncated(item))?;
    Ok(u16::from_be_bytes(pair))
}

fn u32_at(bytes: &[u8], at: usize, item: &'static str) -> Result<u32, Error> {
    let end = at.checked_add(4).ok_or(Error::Truncated(item))?;
    let field = bytes.get(at..end).ok_or(Error::Truncated(item))?;
    let quad: [u8; 4] = field.try_into().map_err(|_| Error::Truncated(item))?;
    Ok(u32::from_be_bytes(quad))
}

fn usize_at(bytes: &[u8], at: usize, item: &'static str) -> Result<usize, Error> {
    usize::try_from(u32_at(bytes, at, item)?).map_err(|_| Error::Limit(item))
}

/// A byte range of the WOFF file.
#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

impl Span {
    fn overlaps(self, other: Span) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// One table directory entry, read and checked.
#[derive(Clone, Copy)]
struct Table {
    tag: u32,
    data: Span,
    length: usize,
    checksum: u32,
}

/// A WOFF 1.0 file whose header and table directory hold together:
/// every table inside the file, on a four-byte boundary, apart from the
/// others, the header, the directory and the metadata and private
/// blocks, its compressed length no more than its own, and the tags
/// ascending. Its tables are not inflated until `decode`.
pub struct Woff<'a> {
    bytes: &'a [u8],
    flavor: u32,
    tables: usize,
    sfnt_len: usize,
}

impl<'a> Woff<'a> {
    /// Reads and checks `bytes`' header and directory.
    pub fn read(bytes: &'a [u8]) -> Result<Self, Error> {
        if bytes.len() < HEADER {
            return Err(Error::Truncated("header"));
        }
        if sniff(bytes) != Container::Woff {
            return Err(Error::Malformed("signature"));
        }
        let flavor = u32_at(bytes, 4, "flavor")?;
        if !matches!(flavor, TRUETYPE | APPLE_TRUE | OTTO) {
            return Err(Error::Malformed("flavor"));
        }
        if usize_at(bytes, 8, "length")? != bytes.len() {
            return Err(Error::Malformed("length"));
        }
        let tables = usize::from(u16_at(bytes, 12, "table count")?);
        if tables == 0 {
            return Err(Error::Malformed("table count"));
        }
        if tables > MAX_TABLES {
            return Err(Error::Limit("table count"));
        }
        if u16_at(bytes, 14, "reserved")? != 0 {
            return Err(Error::Malformed("reserved"));
        }
        let directory = Span {
            start: 0,
            end: HEADER + ENTRY * tables,
        };
        if directory.end > bytes.len() {
            return Err(Error::Truncated("table directory"));
        }
        let mut blocks = [Span { start: 0, end: 0 }; 2];
        for (block, (at, item)) in blocks
            .iter_mut()
            .zip([(24, "metadata block"), (36, "private block")])
        {
            let offset = usize_at(bytes, at, item)?;
            let length = usize_at(bytes, at + 4, item)?;
            if offset == 0 {
                if length != 0 {
                    return Err(Error::Malformed(item));
                }
                continue;
            }
            let end = offset.checked_add(length).ok_or(Error::Malformed(item))?;
            if offset < directory.end || end > bytes.len() {
                return Err(Error::Malformed(item));
            }
            *block = Span { start: offset, end };
        }
        let mut sfnt_len = SFNT_HEADER + RECORD * tables;
        let mut previous = None;
        for index in 0..tables {
            let table = Self::table_in(bytes, index)?;
            if previous.is_some_and(|tag| tag >= table.tag) {
                return Err(Error::Malformed("table order"));
            }
            previous = Some(table.tag);
            if table.data.start < directory.end || table.data.end > bytes.len() {
                return Err(Error::Malformed("table offset"));
            }
            if table.data.start % 4 != 0 {
                return Err(Error::Malformed("table alignment"));
            }
            if blocks
                .iter()
                .any(|&block| block.start != block.end && block.overlaps(table.data))
            {
                return Err(Error::Malformed("table overlap"));
            }
            for other in 0..index {
                if Self::table_in(bytes, other)?.data.overlaps(table.data) {
                    return Err(Error::Malformed("table overlap"));
                }
            }
            sfnt_len = table
                .length
                .checked_next_multiple_of(4)
                .and_then(|padded| sfnt_len.checked_add(padded))
                .filter(|&total| total <= MAX_SFNT_BYTES)
                .ok_or(Error::Limit("decoded size"))?;
        }
        let [metadata, private] = blocks;
        if metadata.start != metadata.end
            && private.start != private.end
            && metadata.overlaps(private)
        {
            return Err(Error::Malformed("private block"));
        }
        Ok(Self {
            bytes,
            flavor,
            tables,
            sfnt_len,
        })
    }

    /// The directory's `index`th entry, its own fields checked.
    fn table_in(bytes: &[u8], index: usize) -> Result<Table, Error> {
        let at = HEADER + ENTRY * index;
        let tag = u32_at(bytes, at, "table tag")?;
        let offset = usize_at(bytes, at + 4, "table offset")?;
        let stored = usize_at(bytes, at + 8, "table length")?;
        let length = usize_at(bytes, at + 12, "table length")?;
        let checksum = u32_at(bytes, at + 16, "table checksum")?;
        if stored > length {
            return Err(Error::Malformed("table length"));
        }
        if length > MAX_SFNT_BYTES {
            return Err(Error::Limit("table length"));
        }
        let end = offset
            .checked_add(stored)
            .ok_or(Error::Malformed("table offset"))?;
        Ok(Table {
            tag,
            data: Span { start: offset, end },
            length,
            checksum,
        })
    }

    /// The decoded font's container: `TrueType` or `Cff`.
    pub fn flavor(&self) -> Container {
        if self.flavor == OTTO {
            Container::Cff
        } else {
            Container::TrueType
        }
    }

    /// The decoded font's length in bytes, the storage `decode` takes:
    /// its header, table records and each table padded to four bytes.
    pub fn sfnt_len(&self) -> usize {
        self.sfnt_len
    }

    /// Writes the decoded sfnt into `out`, exactly `sfnt_len` bytes: its
    /// header, a record for each table in tag order, and each table, a
    /// stored one copied and a compressed one inflated from its zlib
    /// stream, which must make exactly the table's length, end its data
    /// and match its Adler-32. `window` is DEFLATE's history, at least
    /// `WINDOW_BYTES`; `admission` admits td-inflate's Huffman tables.
    /// On a refusal `out` holds part of a font and is the caller's to
    /// discard.
    pub fn decode(
        &self,
        out: &mut [u8],
        window: &mut [u8],
        admission: &impl Reservations,
    ) -> Result<(), Error> {
        if out.len() != self.sfnt_len {
            return Err(Error::Storage);
        }
        out.fill(0);
        sfnt_header(out, self.flavor, self.tables)?;
        let mut offset = SFNT_HEADER + RECORD * self.tables;
        for index in 0..self.tables {
            let table = Self::table_in(self.bytes, index)?;
            let record = SFNT_HEADER + RECORD * index;
            let length = u32::try_from(table.length).map_err(|_| Error::Limit("table length"))?;
            let start = u32::try_from(offset).map_err(|_| Error::Limit("decoded size"))?;
            put(out, record, &table.tag.to_be_bytes())?;
            put(out, record + 4, &table.checksum.to_be_bytes())?;
            put(out, record + 8, &start.to_be_bytes())?;
            put(out, record + 12, &length.to_be_bytes())?;
            let target = out
                .get_mut(offset..offset + table.length)
                .ok_or(Error::Storage)?;
            let data = self
                .bytes
                .get(table.data.start..table.data.end)
                .ok_or(Error::Truncated("table data"))?;
            if data.len() == table.length {
                target.copy_from_slice(data);
            } else {
                inflate(data, target, window, admission)?;
            }
            offset += table
                .length
                .checked_next_multiple_of(4)
                .ok_or(Error::Limit("decoded size"))?;
        }
        Ok(())
    }
}

fn sfnt_header(out: &mut [u8], flavor: u32, tables: usize) -> Result<(), Error> {
    let count = u16::try_from(tables).map_err(|_| Error::Limit("table count"))?;
    if !(1..=MAX_TABLES).contains(&tables) {
        return Err(Error::Limit("table count"));
    }
    let power = 1u16 << (15 - count.leading_zeros());
    let search = power * 16;
    put(out, 0, &flavor.to_be_bytes())?;
    put(out, 4, &count.to_be_bytes())?;
    put(out, 6, &search.to_be_bytes())?;
    put(out, 8, &(power.trailing_zeros() as u16).to_be_bytes())?;
    put(out, 10, &(count * 16 - search).to_be_bytes())
}

fn put(out: &mut [u8], at: usize, field: &[u8]) -> Result<(), Error> {
    out.get_mut(at..at + field.len())
        .ok_or(Error::Storage)?
        .copy_from_slice(field);
    Ok(())
}

/// A zlib stream (RFC 1950) inflated into all of `target`: no preset
/// dictionary, exactly `target`'s length made, the Adler-32 trailer
/// ending `data`.
fn inflate(
    data: &[u8],
    target: &mut [u8],
    window: &mut [u8],
    admission: &impl Reservations,
) -> Result<(), Error> {
    let [cmf, flg, body @ ..] = data else {
        return Err(Error::Truncated("zlib header"));
    };
    if cmf & 15 != 8 || cmf >> 4 > 7 || (u16::from(*cmf) * 256 + u16::from(*flg)) % 31 != 0 {
        return Err(Error::Malformed("zlib header"));
    }
    if flg & 32 != 0 {
        return Err(Error::Malformed("zlib preset dictionary"));
    }
    let mut made = 0usize;
    let (consumed, produced) = td_inflate::decompress_raw_prefix_streaming(
        admission,
        body,
        target.len(),
        window,
        |byte| {
            let slot = target.get_mut(made).ok_or(RawError::OutputLimit(made))?;
            *slot = byte;
            made += 1;
            Ok(())
        },
    )
    .map_err(Error::Inflate)?;
    if produced != target.len() {
        return Err(Error::Malformed("table inflated length"));
    }
    let trailer = body
        .get(consumed..)
        .ok_or(Error::Truncated("zlib trailer"))?;
    let check: [u8; 4] = trailer
        .try_into()
        .map_err(|_| Error::Malformed("zlib trailer"))?;
    if u32::from_be_bytes(check) != td_inflate::adler32(target) {
        return Err(Error::Malformed("zlib checksum"));
    }
    Ok(())
}

mod woff2;
pub use woff2::{Woff2, WOFF2_SCRATCH};
