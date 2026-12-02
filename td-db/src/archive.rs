//! The log archive's formats (DESIGN.md §17): the header that names an
//! archive, and its segments, each a run of the log's entries byte for
//! byte behind a header and sealed by a trailer, written once whole.
//! The files themselves, the blob copies beside them and the archiver
//! that writes them are the server's; this is the format and its reader.
//!
//! ```text
//! archive  checksum[16] = H128 of bytes 16..4096
//!          "TDDBARH1" format:u32 (1) zero:u32
//!          store_id[16] store_epoch[16]
//!          start_lsn:u64 start_seq:u64 start_chain[16] start_now_ms:i64,
//!          then zeros
//! segment  header[4096] entry+ seal[4096]
//! header   checksum[16] = H128 of bytes 16..4096
//!          "TDDBARC1" format:u32 (2) zero:u32
//!          store_id[16] store_epoch[16]
//!          first_lsn:u64 first_seq:u64 first_chain[16] first_now_ms:i64,
//!          then zeros
//! entry    a log entry as the ring holds it: header, payload, zero
//!          padding to a sector (DESIGN.md §5)
//! seal     checksum[16] = H128 of bytes 16..4096
//!          "TDDBARCS" end_lsn:u64 end_seq:u64 end_chain[16]
//!          end_now_ms:i64 entries:u64 header[16], then zeros
//! ```
//!
//! A place is the log's position after an entry: its LSN, the last
//! commit sequence before it, the chain value there (the checksum of
//! the entry before it) and that entry's clock. The archive's `start`
//! is where its history begins: the first segment begins there, and
//! each later one where the one before ends. A segment's entries follow
//! one another from its `first` place: each at the LSN after the one
//! before, chained to it, its commits next, its clock not behind, in
//! the header's epoch. The seal repeats where the segment ends, how
//! many entries it holds, at least one, and its header's checksum.
//!
//! Integers are little endian. Every checksum is unkeyed (DESIGN.md §4):
//! it finds damage, not a forger.

use crate::bytes::{array, put, put_u32, put_u64, u32_at, u64_at};
use crate::checksum::H128;
use crate::log::{EntryHeader, SECTOR64};
use crate::superblock::LogPos;
use std::fmt;
use std::io::Read;

pub const ARCHIVE_MAGIC: &[u8; 8] = b"TDDBARH1";
pub const ARCHIVE_FORMAT: u32 = 1;
pub const MAGIC: &[u8; 8] = b"TDDBARC1";
pub const SEAL_MAGIC: &[u8; 8] = b"TDDBARCS";
pub const FORMAT: u32 = 2;
/// The archive's header, a segment's header and its seal take one log
/// sector each, so that a segment's entries lie at sector boundaries as
/// on the ring.
pub const SECTOR: usize = crate::layout::SECTOR;

/// A place in the log and its clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Place {
    pub pos: LogPos,
    pub now_ms: i64,
}

/// Encode `id`, `epoch` and `place` behind `magic` and `format`, sealed by
/// the sector's checksum.
fn encode_named(
    out: &mut [u8; SECTOR],
    magic: &[u8; 8],
    format: u32,
    id: &[u8; 16],
    epoch: &[u8; 16],
    place: &Place,
) {
    out.fill(0);
    // Every field lies inside the sector.
    let _ = put(out, 16, magic);
    let _ = put_u32(out, 24, format);
    let _ = put(out, 32, id);
    let _ = put(out, 48, epoch);
    let _ = put_u64(out, 64, place.pos.lsn);
    let _ = put_u64(out, 72, place.pos.seq);
    let _ = put(out, 80, &place.pos.chain.0);
    let _ = put(out, 96, &place.now_ms.to_le_bytes());
    let sum = H128::of(out.get(16..).unwrap_or_default());
    let _ = put(out, 0, &sum.0);
}

/// Decode what [`encode_named`] wrote: `None` unless it verifies, is
/// whole and names a place at a sector.
fn decode_named(
    b: &[u8],
    magic: &[u8; 8],
    format: u32,
) -> Option<([u8; 16], [u8; 16], Place, H128)> {
    let b = b.get(..SECTOR)?;
    if array::<8>(b, 16).as_ref() != Some(magic) {
        return None;
    }
    let sum = H128(array(b, 0)?);
    if sum != H128::of(b.get(16..)?) || u32_at(b, 24)? != format || u32_at(b, 28)? != 0 {
        return None;
    }
    if b.get(104..)?.iter().any(|&x| x != 0) {
        return None;
    }
    let place = Place {
        pos: LogPos {
            lsn: u64_at(b, 64)?,
            seq: u64_at(b, 72)?,
            chain: H128(array(b, 80)?),
        },
        now_ms: i64::from_le_bytes(array(b, 96)?),
    };
    if !place.pos.lsn.is_multiple_of(SECTOR64) {
        return None;
    }
    Some((array(b, 32)?, array(b, 48)?, place, sum))
}

/// The archive's header: whose log it holds and where its history
/// begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveHeader {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub start: Place,
}

impl ArchiveHeader {
    pub fn encode(&self, out: &mut [u8; SECTOR]) {
        encode_named(
            out,
            ARCHIVE_MAGIC,
            ARCHIVE_FORMAT,
            &self.store_id,
            &self.store_epoch,
            &self.start,
        );
    }

    /// `None` unless it verifies and is whole.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let (store_id, store_epoch, start, _) = decode_named(b, ARCHIVE_MAGIC, ARCHIVE_FORMAT)?;
        Some(Self {
            store_id,
            store_epoch,
            start,
        })
    }
}

/// A segment's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    /// The place where the segment begins.
    pub first: Place,
}

impl Header {
    pub fn encode(&self, out: &mut [u8; SECTOR]) {
        encode_named(
            out,
            MAGIC,
            FORMAT,
            &self.store_id,
            &self.store_epoch,
            &self.first,
        );
    }

    /// Decode a header sector: `None` unless it verifies and is whole.
    pub fn decode(b: &[u8]) -> Option<(Self, H128)> {
        let (store_id, store_epoch, first, sum) = decode_named(b, MAGIC, FORMAT)?;
        Some((
            Self {
                store_id,
                store_epoch,
                first,
            },
            sum,
        ))
    }
}

/// A segment's seal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seal {
    pub end: Place,
    pub entries: u64,
    /// The checksum of the header it seals.
    pub header: H128,
}

impl Seal {
    pub fn encode(&self, out: &mut [u8; SECTOR]) {
        out.fill(0);
        let _ = put(out, 16, SEAL_MAGIC);
        let _ = put_u64(out, 24, self.end.pos.lsn);
        let _ = put_u64(out, 32, self.end.pos.seq);
        let _ = put(out, 40, &self.end.pos.chain.0);
        let _ = put(out, 56, &self.end.now_ms.to_le_bytes());
        let _ = put_u64(out, 64, self.entries);
        let _ = put(out, 72, &self.header.0);
        let sum = H128::of(out.get(16..).unwrap_or_default());
        let _ = put(out, 0, &sum.0);
    }

    /// Decode a seal sector: `None` unless it verifies, is whole, ends
    /// at a sector and seals at least one entry.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let b = b.get(..SECTOR)?;
        if array::<8>(b, 16).as_ref() != Some(SEAL_MAGIC) {
            return None;
        }
        if H128(array(b, 0)?) != H128::of(b.get(16..)?) {
            return None;
        }
        if b.get(88..)?.iter().any(|&x| x != 0) {
            return None;
        }
        let seal = Self {
            end: Place {
                pos: LogPos {
                    lsn: u64_at(b, 24)?,
                    seq: u64_at(b, 32)?,
                    chain: H128(array(b, 40)?),
                },
                now_ms: i64::from_le_bytes(array(b, 56)?),
            },
            entries: u64_at(b, 64)?,
            header: H128(array(b, 72)?),
        };
        (seal.end.pos.lsn.is_multiple_of(SECTOR64) && seal.entries > 0).then_some(seal)
    }

    /// Whether this seal can end the segment `header` begins, `len`
    /// bytes long, as its first and last sectors alone say: the entries
    /// between fill it exactly, at least one, each a sector or more and
    /// a commit or more, its clock not behind the start's. What the
    /// entries hold is the reader's.
    pub fn ends(&self, header: &Header, sum: H128, len: u64) -> bool {
        let between = len
            .checked_sub(2 * SECTOR64)
            .filter(|&b| b.is_multiple_of(SECTOR64))
            .filter(|&b| self.entries.checked_mul(SECTOR64).is_some_and(|m| m <= b));
        self.header == sum
            && self.entries > 0
            && between.and_then(|b| header.first.pos.lsn.checked_add(b)) == Some(self.end.pos.lsn)
            && header
                .first
                .pos
                .seq
                .checked_add(self.entries)
                .is_some_and(|m| self.end.pos.seq >= m)
            && self.end.now_ms >= header.first.now_ms
    }
}

/// Why a segment was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveError {
    /// The file failed to read.
    Read(std::io::ErrorKind),
    /// Its header does not verify.
    Header,
    /// It ends before its seal: a segment is written whole, so it was
    /// cut short.
    Truncated,
    /// Bytes that do not verify, or a verified entry or seal where it
    /// may not be.
    Malformed(&'static str),
    /// Bytes after its seal.
    Trailing,
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::Read(k) => write!(f, "reading the segment: {k}"),
            ArchiveError::Header => f.write_str("a segment header that does not verify"),
            ArchiveError::Truncated => f.write_str("a segment that ends before its seal"),
            ArchiveError::Malformed(m) => write!(f, "a malformed segment: {m}"),
            ArchiveError::Trailing => f.write_str("bytes after the segment's seal"),
        }
    }
}

/// What a segment's next place holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    /// An entry, verified and following the one before; its bytes are
    /// the buffer's first `size()`.
    Entry(EntryHeader),
    /// The seal, matching what came before, and nothing after it.
    Sealed(Seal),
}

/// Fill `buf` from `r`: the bytes read, short only at the end.
fn fill<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, ArchiveError> {
    let mut n = 0;
    while n < buf.len() {
        let rest = buf.get_mut(n..).unwrap_or_default();
        match r.read(rest) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ArchiveError::Read(e.kind())),
        }
    }
    Ok(n)
}

/// A segment read from its start: its header, then each entry in turn,
/// checked as recovery checks the log's (DESIGN.md §7): each verifies,
/// lies at the LSN after the one before, chains to it, carries the next
/// commits, a clock not behind and the header's epoch, and decodes;
/// then its seal, which must repeat what came before.
pub struct Reader<R: Read> {
    r: R,
    header: Header,
    sum: H128,
    at: Place,
    entries: u64,
    done: bool,
}

impl<R: Read> Reader<R> {
    /// Read and check the header, into `buf`, at least a sector.
    pub fn open(mut r: R, buf: &mut [u8]) -> Result<Self, ArchiveError> {
        let head = buf.get_mut(..SECTOR).ok_or(ArchiveError::Header)?;
        if fill(&mut r, head)? != SECTOR {
            return Err(ArchiveError::Header);
        }
        let (header, sum) = Header::decode(head).ok_or(ArchiveError::Header)?;
        Ok(Self {
            r,
            header,
            sum,
            at: header.first,
            entries: 0,
            done: false,
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The place after the last entry read, or the header's.
    pub fn at(&self) -> Place {
        self.at
    }

    pub fn entries(&self) -> u64 {
        self.entries
    }

    /// The next item, an entry read into `buf`, at least
    /// [`crate::log::MAX_ENTRY`] bytes.
    pub fn next(&mut self, buf: &mut [u8]) -> Result<Item, ArchiveError> {
        if self.done {
            return Err(ArchiveError::Malformed("read past its end"));
        }
        let head = buf
            .get_mut(..SECTOR)
            .ok_or(ArchiveError::Malformed("a buffer under a sector"))?;
        if fill(&mut self.r, head)? < SECTOR {
            self.done = true;
            return Err(ArchiveError::Truncated);
        }
        if array::<8>(head, 16).as_ref() == Some(SEAL_MAGIC) {
            self.done = true;
            // A seal of no entries, or off a sector, does not decode.
            let seal =
                Seal::decode(head).ok_or(ArchiveError::Malformed("a seal that does not verify"))?;
            if seal.end != self.at || seal.entries != self.entries || seal.header != self.sum {
                return Err(ArchiveError::Malformed("a seal of other contents"));
            }
            let mut one = [0u8; 1];
            if fill(&mut self.r, &mut one)? != 0 {
                return Err(ArchiveError::Trailing);
            }
            return Ok(Item::Sealed(seal));
        }
        let bad = ArchiveError::Malformed("an entry that does not verify");
        let Some(h) = EntryHeader::parse(head) else {
            self.done = true;
            return Err(bad);
        };
        let size = h.size();
        let rest = buf
            .get_mut(SECTOR..size)
            .ok_or(ArchiveError::Malformed("a buffer under an entry"))?;
        if fill(&mut self.r, rest)? != rest.len() {
            self.done = true;
            return Err(ArchiveError::Truncated);
        }
        let Some(v) = buf.get(..size).and_then(crate::log::verify) else {
            self.done = true;
            return Err(bad);
        };
        if v.lsn != self.at.pos.lsn
            || v.prev != self.at.pos.chain
            || self.at.pos.seq.checked_add(1) != Some(v.first_seq)
            || v.now_ms < self.at.now_ms
            || v.store_epoch != self.header.store_epoch
        {
            self.done = true;
            return Err(ArchiveError::Malformed("an entry out of sequence"));
        }
        let end = v
            .lsn
            .checked_add(v.size64())
            .ok_or(ArchiveError::Malformed("an entry past the last place"))?;
        let payload = buf
            .get(crate::log::HEADER..crate::log::HEADER + v.payload_len())
            .unwrap_or_default();
        crate::log::validate(payload, v.count)
            .map_err(|_| ArchiveError::Malformed("an entry that does not decode"))?;
        self.at = Place {
            pos: LogPos {
                lsn: end,
                seq: v.last_seq(),
                chain: v.checksum,
            },
            now_ms: v.now_ms,
        };
        self.entries = self.entries.saturating_add(1);
        Ok(Item::Entry(v))
    }
}

/// One `blob_link` of an entry: the blob's id and length, and its
/// extents and chunk hashes as the entry holds them.
#[derive(Clone, Copy, Debug)]
pub struct Link<'a> {
    pub id: &'a [u8; 32],
    pub length: u64,
    pub runs: &'a [u8],
    pub hashes: &'a [u8],
}

/// Call `f` for each blob the verified entry `entry`, whose header is
/// `h`, links, in its order: at most one an upload slot.
pub fn each_link<E: From<crate::error::Error>>(
    entry: &[u8],
    h: &EntryHeader,
    mut f: impl FnMut(Link<'_>) -> Result<(), E>,
) -> Result<(), E> {
    let payload = entry
        .get(crate::log::HEADER..crate::log::HEADER + h.payload_len())
        .ok_or(crate::error::Error::Invalid("a log entry"))?;
    let mut txns = crate::log::Txns::new(payload, h.count);
    while let Some(t) = txns.next_txn()? {
        let mut ops = t.ops();
        while let Some(op) = ops.next_op()? {
            if let crate::log::Op::BlobLink {
                id,
                length,
                runs,
                hashes,
            } = op
            {
                f(Link {
                    id,
                    length,
                    runs,
                    hashes,
                })?;
            }
        }
    }
    Ok(())
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn hex(out: &mut [u8], at: usize, bytes: &[u8]) -> Option<()> {
    for (i, b) in bytes.iter().enumerate() {
        let o = out.get_mut(at + 2 * i..at + 2 * i + 2)?;
        o.copy_from_slice(&[
            *HEX.get(usize::from(b >> 4))?,
            *HEX.get(usize::from(b & 15))?,
        ]);
    }
    Some(())
}

/// Lowercase hex `s` into `out`, half its length.
pub fn unhex(s: &[u8], out: &mut [u8]) -> Option<()> {
    if s.len() != 2 * out.len() {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    for (i, o) in out.iter_mut().enumerate() {
        *o = (digit(*s.get(2 * i)?)? << 4) | digit(*s.get(2 * i + 1)?)?;
    }
    Some(())
}

/// The bytes of a segment's file name: `seg-` and its first LSN in 16
/// hex digits, so that names sort by LSN.
pub const SEGMENT_NAME: usize = 4 + 16;
/// A blob copy's: `blob-` and its SHA-256 in hex.
pub const BLOB_NAME: usize = 5 + 64;
/// An epoch's archive directory's: the store id and epoch in hex.
pub const EPOCH_NAME: usize = 32 + 1 + 32;

pub fn segment_name(first_lsn: u64) -> [u8; SEGMENT_NAME] {
    let mut n = [0u8; SEGMENT_NAME];
    let _ = put(&mut n, 0, b"seg-");
    let _ = hex(&mut n, 4, &first_lsn.to_be_bytes());
    n
}

/// A segment's first LSN, from its name.
pub fn parse_segment_name(name: &[u8]) -> Option<u64> {
    if name.len() != SEGMENT_NAME || name.get(..4)? != b"seg-" {
        return None;
    }
    let mut lsn = [0u8; 8];
    unhex(name.get(4..)?, &mut lsn)?;
    Some(u64::from_be_bytes(lsn))
}

pub fn blob_name(id: &[u8; 32]) -> [u8; BLOB_NAME] {
    let mut n = [0u8; BLOB_NAME];
    let _ = put(&mut n, 0, b"blob-");
    let _ = hex(&mut n, 5, id);
    n
}

pub fn parse_blob_name(name: &[u8]) -> Option<[u8; 32]> {
    if name.len() != BLOB_NAME || name.get(..5)? != b"blob-" {
        return None;
    }
    let mut id = [0u8; 32];
    unhex(name.get(5..)?, &mut id)?;
    Some(id)
}

/// The name of the store `store_id`'s archive directory for its epoch
/// `epoch`, under the configured archive directory.
pub fn epoch_name(store_id: &[u8; 16], epoch: &[u8; 16]) -> [u8; EPOCH_NAME] {
    let mut n = [b'-'; EPOCH_NAME];
    let _ = hex(&mut n, 0, store_id);
    let _ = hex(&mut n, 33, epoch);
    n
}

/// Hex of `bytes` into `out`, twice their length: for names and lines.
pub fn hex_into(out: &mut [u8], bytes: &[u8]) -> Option<usize> {
    hex(out, 0, bytes)?;
    Some(2 * bytes.len())
}
