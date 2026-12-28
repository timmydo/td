//! Self-contained pack verification. See gitformat-pack and td-forge/DESIGN.md.

use crate::{crc32, meter, Format, Tip};
use td_alloc::{extend_from_slice_in, format_into, push_in, with_capacity_in, Reservations};
use td_std::vec::Vec;

mod delta;
mod graph;
mod parallel;
mod pinned;
pub use parallel::{Verified, Workers, MAX_WORKERS};
use pinned::Input;
mod index;
mod snapshot;
pub use index::{
    candidate_header, IdSet, Index, Reader, ReplayError, RepoPath, Revision, Thin, Writer,
};
use snapshot::Limits;
pub use snapshot::{CachedIndex, SnapshotIndex};

/// The most one operation carries and holds: a pushed pack, an export, a
/// completion, or the packed bytes one request reads.
pub const MAX_PACK: usize = 256 << 20;
/// The private verified index and checkpoint cuts store u32 offsets.
/// Git's v2 index uses its large table for the upper half of that range.
pub const MAX_SNAPSHOT: usize = u32::MAX as usize;
const MAX_ENTRIES: usize = 500_000;
const MAX_OBJECT: usize = 64 << 20;
const MAX_INFLATED: usize = 512 << 20;
const MAX_CHAIN_BYTES: usize = 256 << 20;
const MAX_DEPTH: u8 = 64;
const MAX_RECONSTRUCTED: u64 = 32 << 30;
const MAX_BLOCKS: usize = 1 << 20;

/// What one complete verification of a snapshot may inflate and
/// reconstruct in all. An advance and a read always have their own
/// bounded budget.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Allowance {
    /// MAX_INFLATED bytes and MAX_BLOCKS blocks inflated and
    /// MAX_RECONSTRUCTED bytes of bodies: a pack a sender supplied.
    #[default]
    Bounded,
    /// No total: every part of a stored snapshot passed its own bounded
    /// admission, and the caller bounds the time.
    Timed,
}

// The per-operation caps. Tests lower them to cross them with small
// histories.
#[derive(Clone, Copy)]
struct Caps {
    pack: usize,
    entries: usize,
    links: usize,
    snapshot: usize,
    inflated: usize,
    blocks: usize,
    reconstructed: u64,
}

const CAPS: Caps = Caps {
    pack: MAX_PACK,
    entries: MAX_ENTRIES,
    links: graph::MAX_LINKS,
    snapshot: MAX_SNAPSHOT,
    inflated: MAX_INFLATED,
    blocks: MAX_BLOCKS,
    reconstructed: MAX_RECONSTRUCTED,
};

#[cfg(not(test))]
fn caps() -> Caps {
    CAPS
}

#[cfg(test)]
fn caps() -> Caps {
    tests::LOWERED.with(core::cell::Cell::get)
}

/// The most one pack's header may announce.
#[derive(Clone, Copy)]
struct Most {
    bytes: usize,
    entries: usize,
    over: Bound,
}

impl Most {
    /// A pack a sender supplied: what one push may add.
    fn sent() -> Self {
        let caps = caps();
        Self {
            bytes: caps.pack,
            entries: caps.entries,
            over: Bound::Pack,
        }
    }

    /// A whole snapshot, which grew by such packs or which the operator
    /// chose. Its bytes bound its entries.
    fn stored() -> Self {
        Self {
            bytes: caps().snapshot,
            entries: usize::MAX,
            over: Bound::Snapshot,
        }
    }

    fn of(allowance: Allowance) -> Self {
        match allowance {
            Allowance::Bounded => Self::sent(),
            Allowance::Timed => Self::stored(),
        }
    }
}

/// One operation's own work: the entries it inflates, the bodies it
/// reconstructs and the links it records. Nothing carries from one
/// operation to the next.
#[derive(Clone, Copy)]
struct Budget {
    inflation: Inflation,
    reconstructed: u64,
    links: usize,
}

impl Budget {
    fn bounded() -> Self {
        let caps = caps();
        Self {
            inflation: Inflation {
                bytes: caps.inflated,
                blocks: caps.blocks,
            },
            reconstructed: caps.reconstructed,
            links: caps.links,
        }
    }

    fn of(allowance: Allowance) -> Self {
        match allowance {
            Allowance::Bounded => Self::bounded(),
            Allowance::Timed => Self {
                inflation: Inflation {
                    bytes: usize::MAX,
                    blocks: usize::MAX,
                },
                reconstructed: u64::MAX,
                links: usize::MAX,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Id {
    Sha1([u8; 20]),
    Sha256([u8; 32]),
}

impl core::fmt::Display for Id {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let mut buf = [0; 64];
        let n = td_encoding::hex_into(self.as_bytes(), &mut buf).ok_or(core::fmt::Error)?;
        let text = buf.get(..n).ok_or(core::fmt::Error)?;
        f.write_str(core::str::from_utf8(text).map_err(|_| core::fmt::Error)?)
    }
}

impl Id {
    pub fn from_hex(format: Format, text: &str) -> Option<Self> {
        if !format.valid_id(text) {
            return None;
        }
        let mut raw = [0; 32];
        td_encoding::from_hex_into(text.as_bytes(), &mut raw)?;
        Self::read(format, &mut raw.as_slice()).ok()
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Sha1(raw) => raw,
            Self::Sha256(raw) => raw,
        }
    }

    pub(crate) fn read(format: Format, input: &mut &[u8]) -> Result<Self, Error> {
        Ok(match format {
            Format::Sha1 => Self::Sha1(bytes(input)?),
            Format::Sha256 => Self::Sha256(bytes(input)?),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

#[derive(Debug)]
pub struct Object {
    pub id: Id,
    pub kind: Kind,
    pub offset: usize,
    pub size: usize,
    pub depth: u8,
    pub crc: u32,
}

/// Where an object sits in its snapshot's delta chains: the deltas
/// between it and a whole object, and the bytes reconstructed along that
/// path, as the verifier counts them against MAX_DEPTH and
/// MAX_CHAIN_BYTES.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Shape {
    pub depth: u8,
    pub chain: usize,
}

/// A verification cap a pack, snapshot or completion crossed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bound {
    /// MAX_PACK bytes in one pack a sender supplied or an operation wrote.
    Pack,
    /// MAX_SNAPSHOT bytes in one snapshot, a base and increment together.
    Snapshot,
    /// MAX_ENTRIES entries in one pack a sender supplied.
    Entries,
    /// MAX_OBJECT bytes in one object or delta.
    Object,
    /// MAX_INFLATED bytes of entry data in one operation.
    Inflated,
    /// MAX_BLOCKS DEFLATE blocks in one operation.
    Blocks,
    /// MAX_CHAIN_BYTES of objects reconstructed along one delta chain.
    Chain,
    /// MAX_DEPTH deltas in one chain, counted from its whole object.
    Depth,
    /// MAX_RECONSTRUCTED bytes of objects in one operation.
    Reconstructed,
    /// Typed links one operation records or walks.
    Links,
    /// Objects a thin push holds in memory, MAX_PACK bytes in all.
    Memory,
}

impl core::fmt::Display for Bound {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Pack => write!(f, "pack size ({} MiB)", MAX_PACK >> 20),
            Self::Snapshot => write!(f, "snapshot size ({MAX_SNAPSHOT} bytes)"),
            Self::Entries => write!(f, "object count ({MAX_ENTRIES})"),
            Self::Object => write!(f, "object size ({} MiB)", MAX_OBJECT >> 20),
            Self::Inflated => write!(f, "inflated entry data ({} MiB)", MAX_INFLATED >> 20),
            Self::Blocks => write!(f, "DEFLATE block count ({MAX_BLOCKS})"),
            Self::Chain => write!(f, "delta chain size ({} MiB)", MAX_CHAIN_BYTES >> 20),
            Self::Depth => write!(f, "delta chain depth ({MAX_DEPTH})"),
            Self::Reconstructed => {
                write!(
                    f,
                    "reconstructed object data ({} GiB)",
                    MAX_RECONSTRUCTED >> 30
                )
            }
            Self::Links => write!(f, "object link count ({})", graph::MAX_LINKS),
            Self::Memory => write!(f, "objects held for completion ({} MiB)", MAX_PACK >> 20),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Allocation,
    Limit,
    /// A pack or snapshot over a verification cap.
    Exceeds(Bound),
    Framing,
    Checksum,
    Zlib,
    Delta,
    Duplicate,
    Tip,
    Index,
    Missing,
    Read,
    Malformed(Kind),
    WrongKind,
    NotFile,
    NotDirectory,
    Unreachable,
    Cycle,
    Worker,
    NonLinear,
}

impl From<td_alloc::Error> for Error {
    fn from(_: td_alloc::Error) -> Self {
        Self::Allocation
    }
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], Error> {
    let (data, rest) = input.split_at_checked(n).ok_or(Error::Framing)?;
    *input = rest;
    Ok(data)
}

fn bytes<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], Error> {
    take(input, N)?.try_into().map_err(|_| Error::Framing)
}

fn byte(input: &mut &[u8]) -> Result<u8, Error> {
    let [b] = bytes(input)?;
    Ok(b)
}

// The entry type occupies three of the first seven bits. Delta sizes
// have all seven available. Neither needs more than 27 bits here.
fn size(input: &mut &[u8], mut b: u8, first_bits: u32) -> Result<usize, Error> {
    let mut n = usize::from(b) & ((1 << first_bits) - 1);
    let mut shift = first_bits;
    while b & 128 != 0 {
        if shift > 26 {
            return Err(Error::Exceeds(Bound::Object));
        }
        b = byte(input)?;
        n |= usize::from(b & 127) << shift;
        shift += 7;
    }
    if n > MAX_OBJECT {
        return Err(Error::Exceeds(Bound::Object));
    }
    Ok(n)
}

fn base_offset(input: &mut &[u8], offset: usize) -> Result<usize, Error> {
    let mut b = byte(input)?;
    let mut distance = usize::from(b & 127);
    while b & 128 != 0 {
        b = byte(input)?;
        distance = distance
            .checked_add(1)
            .and_then(|n| n.checked_mul(128))
            .and_then(|n| n.checked_add(usize::from(b & 127)))
            .ok_or(Error::Delta)?;
    }
    if distance == 0 {
        return Err(Error::Delta);
    }
    offset.checked_sub(distance).ok_or(Error::Delta)
}

#[derive(Clone, Copy)]
struct Inflation {
    bytes: usize,
    blocks: usize,
}

fn zlib_header(input: &mut &[u8], len: usize, remaining: &mut Inflation) -> Result<(), Error> {
    remaining.bytes = remaining
        .bytes
        .checked_sub(len)
        .ok_or(Error::Exceeds(Bound::Inflated))?;
    meter::add(&meter::INFLATED, len);
    // Accept the standard Git 32 KiB zlib window and no dictionary.
    let header @ [method, flags] = bytes(input)?;
    if method != 0x78 || flags & 32 != 0 || !u16::from_be_bytes(header).is_multiple_of(31) {
        return Err(Error::Zlib);
    }
    Ok(())
}

fn inflate_error(e: td_inflate::RawError) -> Error {
    match e {
        td_inflate::RawError::Allocation => Error::Allocation,
        td_inflate::RawError::BlockLimit(_) => Error::Exceeds(Bound::Blocks),
        _ => Error::Zlib,
    }
}

fn inflate(
    admission: &impl Reservations,
    input: &mut &[u8],
    len: usize,
    remaining: &mut Inflation,
) -> Result<Vec<u8>, Error> {
    zlib_header(input, len, remaining)?;
    // The rest of the snapshot follows the entry. The inflater refuses a
    // longer input than this, which holds any one entry.
    const WINDOW: usize = td_inflate::MAX_GZIP_INPUT_BYTES as usize;
    let entry = input.get(..input.len().min(WINDOW)).unwrap_or_default();
    let (data, used, blocks) =
        td_inflate::decompress_raw_prefix_bounded(admission, entry, len, remaining.blocks)
            .map_err(inflate_error)?;
    take(input, used)?;
    checked_body(admission, data, len, blocks, remaining, bytes(input)?)
}

fn checked_body(
    admission: &impl Reservations,
    data: Vec<u8>,
    len: usize,
    blocks: usize,
    remaining: &mut Inflation,
    trailer: [u8; 4],
) -> Result<Vec<u8>, Error> {
    remaining.blocks = remaining
        .blocks
        .checked_sub(blocks)
        .ok_or(Error::Exceeds(Bound::Blocks))?;
    if data.len() != len || u32::from_be_bytes(trailer) != crc32::adler32(&data) {
        return Err(Error::Zlib);
    }
    // Retained bodies and kept entries hold no spare capacity.
    if data.capacity() > len {
        return td_alloc::copy_vec(admission, &data).map_err(Error::from);
    }
    Ok(data)
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Base {
    Whole(Kind),
    Offset(usize),
    Reference(Id),
}

struct Entry {
    offset: usize,
    base: Base,
    // Empty unless kept: a resolver inflates an entry of its own section
    // again when it visits it, so no more than one chain stays resident.
    data: Vec<u8>,
    crc: u32,
    // The inflated length and a delta's declared base and result sizes,
    // read before the data is released.
    sizes: Result<(usize, usize), Error>,
    inflated: usize,
}

impl Entry {
    fn new(offset: usize, base: Base, mut data: Vec<u8>, crc: u32, keep: bool) -> Self {
        let sizes = match base {
            Base::Whole(_) => Ok((0, data.len())),
            _ => delta_header(&mut data.as_slice()),
        };
        let inflated = data.len();
        if !keep {
            data = Vec::new();
        }
        Self {
            offset,
            base,
            data,
            crc,
            sizes,
            inflated,
        }
    }

    // The result a delta declares over a base of `base_len` bytes.
    fn target(&self, base_len: usize) -> Result<usize, Error> {
        match self.sizes? {
            (base, result) if base == base_len => Ok(result),
            _ => Err(Error::Delta),
        }
    }
}

fn entry(
    admission: &impl Reservations,
    format: Format,
    input: &mut &[u8],
    offset: usize,
    remaining: &mut Inflation,
) -> Result<(Base, Vec<u8>), Error> {
    let (base, len) = entry_head(format, input, offset)?;
    let data = inflate(admission, input, len, remaining)?;
    Ok((base, data))
}

// An entry's header: its base and the inflated length of its data,
// leaving `input` at its zlib stream.
fn entry_head(format: Format, input: &mut &[u8], offset: usize) -> Result<(Base, usize), Error> {
    let b = byte(input)?;
    let len = size(input, b, 4)?;
    let base = match (b >> 4) & 7 {
        1 => Base::Whole(Kind::Commit),
        2 => Base::Whole(Kind::Tree),
        3 => Base::Whole(Kind::Blob),
        4 => Base::Whole(Kind::Tag),
        6 => Base::Offset(base_offset(input, offset)?),
        7 => Base::Reference(Id::read(format, input)?),
        _ => return Err(Error::Framing),
    };
    Ok((base, len))
}

#[derive(Clone, Copy)]
struct Section<'a> {
    data: &'a [u8],
    count: usize,
    crc: bool,
}

impl Section<'_> {
    // Git's v2 index records a CRC per packed object. The private
    // snapshot index discards those values. Neither checks against
    // an expected CRC during verification, as packs carry none.
    fn private(self) -> Self {
        Self { crc: false, ..self }
    }
}

type ReadAt<'a> = dyn Fn(usize, &mut [u8]) -> Result<(), Error> + 'a;

#[derive(Clone, Copy)]
struct Prior<'a> {
    end: usize,
    read: &'a ReadAt<'a>,
}

/// A received pack with a checked header and trailer.
pub struct Increment<'a> {
    tip: Tip<'a>,
    extra: Section<'a>,
}

impl Increment<'_> {
    fn base_section<'a>(&self, body: &'a [u8]) -> Result<Section<'a>, Error> {
        let size = body
            .len()
            .checked_add(self.tip.format.width())
            .ok_or(Error::Exceeds(Bound::Snapshot))?;
        if size > self.base_limit() {
            return Err(Error::Exceeds(Bound::Snapshot));
        }
        let (prefix, data) = body.split_first_chunk::<12>().ok_or(Error::Framing)?;
        let count = self.tip.entry_count(prefix, size, Most::stored())?;
        Ok(Section {
            data,
            count,
            crc: false,
        })
    }

    /// For a cache miss, verify the old closure from an authenticated
    /// header and entries. The caller checks every raw file digest.
    pub fn rebuild_index(
        &self,
        admission: &impl Reservations,
        old: Id,
        body: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        if old.as_bytes().len() != self.tip.format.width() {
            return Err(Error::Tip);
        }
        let base = self.base_section(body)?;
        let mut index = self.tip.build_index(admission, base, old, &hash)?;
        self.verify_memory(admission, &mut index, body, &hash)?;
        Ok(index)
    }

    fn verify_memory(
        &self,
        admission: &impl Reservations,
        index: &mut SnapshotIndex,
        body: &[u8],
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        let read = |at: usize, dst: &mut [u8]| {
            dst.copy_from_slice(
                body.get(at..)
                    .and_then(|b| b.get(..dst.len()))
                    .ok_or(Error::Read)?,
            );
            Ok(())
        };
        self.tip.verify_append(
            admission,
            index,
            Prior {
                end: body.len(),
                read: &read,
            },
            self.extra,
            hash,
        )?;
        Ok(())
    }

    /// Join the exact authenticated header and entries used for a
    /// successful index extension. This only encodes the result.
    pub fn checkpoint(
        &self,
        admission: &impl Reservations,
        mut snapshot: Vec<u8>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Vec<u8>, Error> {
        let count = joined(self.base_section(&snapshot)?.count, self.extra.count)?;
        // Moving all entries together preserves OFS_DELTA distances.
        td_alloc::reserve_vec_exact(
            admission,
            &mut snapshot,
            self.extra.data.len() + self.tip.format.width(),
        )?;
        snapshot
            .get_mut(8..12)
            .ok_or(Error::Framing)?
            .copy_from_slice(&count.to_be_bytes());
        extend_from_slice_in(admission, &mut snapshot, self.extra.data)?;
        let trailer = hash(self.tip.format, &snapshot);
        if trailer.as_bytes().len() != self.tip.format.width() {
            return Err(Error::Checksum);
        }
        extend_from_slice_in(admission, &mut snapshot, trailer.as_bytes())?;
        Ok(snapshot)
    }

    pub fn base_limit(&self) -> usize {
        caps().snapshot.saturating_sub(self.extra.data.len())
    }

    /// Reuse only verifier output bound to the advertised closure.
    /// Return None on a cache miss. Verify every old delta base read.
    /// The hash callback must support SHA-256 even for SHA-1 repositories.
    pub fn extend_index(
        &self,
        admission: &impl Reservations,
        old: Id,
        header: (&[u8; 12], usize),
        cache: &CachedIndex,
        read: &ReadAt<'_>,
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Option<SnapshotIndex>, Error> {
        let (prefix, size) = header;
        if old.as_bytes().len() != self.tip.format.width() {
            return Err(Error::Tip);
        }
        let count = self.tip.entry_count(prefix, size, Most::stored())?;
        if size > self.base_limit() {
            return Err(Error::Exceeds(Bound::Snapshot));
        }
        let end = size - self.tip.format.width();
        let mut index = match SnapshotIndex::decode(
            admission,
            old,
            count,
            end,
            &cache.digest,
            &cache.bytes,
            &hash,
        ) {
            Ok(index) => index,
            Err(Error::Allocation) => return Err(Error::Allocation),
            Err(_) => return Ok(None),
        };
        self.tip.verify_append(
            admission,
            &mut index,
            Prior { end, read },
            self.extra,
            &hash,
        )?;
        Ok(Some(index))
    }
}

// The entry count of a base and what extends it.
fn joined(base: usize, extra: usize) -> Result<u32, Error> {
    base.checked_add(extra)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(Error::Exceeds(Bound::Snapshot))
}

fn entries(
    admission: &impl Reservations,
    format: Format,
    section: Section<'_>,
    start: usize,
    remaining: &mut Inflation,
    keep: bool,
) -> Result<Vec<Entry>, Error> {
    let mut entries = with_capacity_in(admission, section.count)?;
    let mut input = section.data;
    for _ in 0..section.count {
        let before = input;
        let offset = start + (section.data.len() - input.len());
        let (base, data) = entry(admission, format, &mut input, offset, remaining)?;
        // Only REF_DELTA may refer outside its original pack.
        if matches!(base, Base::Offset(at) if at < start) {
            return Err(Error::Delta);
        }
        let packed = before
            .get(..before.len() - input.len())
            .ok_or(Error::Framing)?;
        let crc = if section.crc { crc32::crc32(packed) } else { 0 };
        push_in(
            admission,
            &mut entries,
            Entry::new(offset, base, data, crc, keep),
        )?;
    }
    if !input.is_empty() {
        return Err(Error::Framing);
    }
    Ok(entries)
}

fn copy_field(input: &mut &[u8], flags: u8, width: u32) -> Result<usize, Error> {
    let mut value = 0;
    for i in 0..width {
        if flags & (1 << i) != 0 {
            value |= usize::from(byte(input)?) << (8 * i);
        }
    }
    Ok(value)
}

// A delta program's declared base and result sizes, leaving `input` at
// its instructions.
fn delta_header(input: &mut &[u8]) -> Result<(usize, usize), Error> {
    // Git patch-delta rejects instruction streams shorter than four bytes.
    if input.len() < 4 {
        return Err(Error::Delta);
    }
    let first = byte(input)?;
    let base = size(input, first, 7)?;
    let first = byte(input)?;
    Ok((base, size(input, first, 7)?))
}

fn delta_length(input: &mut &[u8], base_len: usize) -> Result<usize, Error> {
    match delta_header(input)? {
        (base, result) if base == base_len => Ok(result),
        _ => Err(Error::Delta),
    }
}

// The smaller of a chain's remaining bytes and the operation's remaining
// reconstruction work, named for the bound it is.
fn tighter(chain: usize, reconstructed: usize) -> (usize, Bound) {
    if reconstructed < chain {
        (reconstructed, Bound::Reconstructed)
    } else {
        (chain, Bound::Chain)
    }
}

fn reconstruct(
    admission: &impl Reservations,
    mut input: &[u8],
    base: &[u8],
    available: usize,
    over: Bound,
    kind: Kind,
    out: &mut Vec<u8>,
) -> Result<usize, Error> {
    let len = delta_length(&mut input, base.len())?;
    if len > available {
        return Err(Error::Exceeds(over));
    }
    meter::add(&meter::RECONSTRUCTED, len);
    // Check the entire delta before reserving its advertised result.
    segments(input, base, len, |_| Ok(()))?;
    begin_object(admission, out, kind, len)?;
    let start = out.len();
    segments(input, base, len, |data| {
        extend_from_slice_in(admission, out, data).map_err(Error::from)
    })?;
    Ok(start)
}

fn segments(
    mut input: &[u8],
    base: &[u8],
    mut left: usize,
    mut visit: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    while !input.is_empty() {
        let op = byte(&mut input)?;
        let data = match op {
            0 => return Err(Error::Delta),
            1..=127 => take(&mut input, usize::from(op))?,
            _ => {
                let offset = copy_field(&mut input, op, 4)?;
                let n = copy_field(&mut input, op >> 4, 3)?;
                let n = if n == 0 { 65536 } else { n };
                base.get(offset..)
                    .and_then(|s| s.get(..n))
                    .ok_or(Error::Delta)?
            }
        };
        left = left.checked_sub(data.len()).ok_or(Error::Delta)?;
        visit(data)?;
    }
    if left != 0 {
        return Err(Error::Delta);
    }
    Ok(())
}

fn begin_object(
    admission: &impl Reservations,
    scratch: &mut Vec<u8>,
    kind: Kind,
    len: usize,
) -> Result<(), Error> {
    let mut buf = [0; 32];
    let header =
        format_into(&mut buf, format_args!("{} {len}\0", kind.name())).map_err(|_| Error::Limit)?;
    scratch.clear();
    td_alloc::reserve_vec_exact(admission, scratch, header.len() + len)?;
    extend_from_slice_in(admission, scratch, header.as_bytes())?;
    Ok(())
}

fn identify(
    admission: &impl Reservations,
    scratch: &mut Vec<u8>,
    format: Format,
    hash: &impl Fn(Format, &[u8]) -> Id,
    kind: Kind,
    data: &[u8],
) -> Result<Id, Error> {
    begin_object(admission, scratch, kind, data.len())?;
    extend_from_slice_in(admission, scratch, data)?;
    Ok(hash(format, scratch))
}

fn children(entries: &[Entry], key: Base) -> Result<impl Iterator<Item = &Entry>, Error> {
    let start = entries.partition_point(|e| e.base < key);
    Ok(entries
        .get(start..)
        .ok_or(Error::Delta)?
        .iter()
        .take_while(move |e| e.base == key))
}

// The positions of `children`, for a resolver that tracks visits.
fn child_positions(entries: &[Entry], key: Base) -> core::ops::Range<usize> {
    let start = entries.partition_point(|e| e.base < key);
    let end = entries.partition_point(|e| e.base <= key);
    start..end.max(start)
}

struct Resolver<'a, A, H> {
    admission: &'a A,
    graph: Option<&'a mut graph::Graph>,
    hash: H,
    format: Format,
    scratch: Vec<u8>,
    objects: Vec<Object>,
    // This operation's reconstructed bytes left, for old bases and new
    // objects alike.
    remaining: u64,
    // Entries at or past `split` are this section's, stored from
    // `section` on; earlier ones are old bases, kept resident.
    split: usize,
    section: Input<'a>,
    // One flag per entry, or none where every entry has a unique parent.
    visited: Vec<bool>,
}

impl<A: Reservations, H: Fn(Format, &[u8]) -> Id> Resolver<'_, A, H> {
    // Inflate a section entry again. The scan charged and checked it.
    fn load(&self, item: &Entry) -> Result<Vec<u8>, Error> {
        let at = item.offset.checked_sub(self.split).ok_or(Error::Index)?;
        let section = match self.section {
            Input::Bytes(section) => section.data,
            Input::Files(source, _) => {
                let mut budget = Inflation {
                    bytes: item.inflated,
                    blocks: usize::MAX,
                };
                let (base, data, _) =
                    source.entry(self.admission, self.format, item.offset, &mut budget)?;
                if base != item.base || data.len() != item.inflated {
                    return Err(Error::Framing);
                }
                return Ok(data);
            }
        };
        let mut input = section.get(at..).ok_or(Error::Framing)?;
        let (_, len) = entry_head(self.format, &mut input, item.offset)?;
        let mut unmetered = Inflation {
            bytes: len,
            blocks: usize::MAX,
        };
        inflate(self.admission, &mut input, len, &mut unmetered)
    }

    // Visit children by either key, including forward references. Only
    // reconstructed ancestors on this bounded path have to stay resident.
    fn visit(
        &mut self,
        entries: &[Entry],
        at: usize,
        kind: Kind,
        parent: Option<&[u8]>,
        depth: u8,
        mut available: usize,
    ) -> Result<(), Error> {
        let item = entries.get(at).ok_or(Error::Index)?;
        if self.objects.len() >= entries.len() {
            return Err(Error::Duplicate);
        }
        // Reaching an entry twice needs a duplicate ID; refuse it before
        // inflating the entry again.
        if let Some(seen) = self.visited.get_mut(at) {
            if *seen {
                return Err(Error::Duplicate);
            }
            *seen = true;
        }
        let offset = item.offset;
        let lazy = offset >= self.split;
        let mut result = Vec::new();
        let (id, data) = if let Some(base) = parent {
            let left = usize::try_from(self.remaining).unwrap_or(usize::MAX);
            let (cap, over) = tighter(available, left);
            // Check the declared sizes before inflating the program.
            if item.target(base.len())? > cap {
                return Err(Error::Exceeds(over));
            }
            let loaded;
            let program = if lazy {
                loaded = self.load(item)?;
                loaded.as_slice()
            } else {
                item.data.as_slice()
            };
            let start = reconstruct(self.admission, program, base, cap, over, kind, &mut result)?;
            let data = result.get(start..).ok_or(Error::Delta)?;
            available -= data.len();
            self.remaining -= data.len() as u64;
            ((self.hash)(self.format, &result), data)
        } else {
            self.remaining = self
                .remaining
                .checked_sub(item.target(0)? as u64)
                .ok_or(Error::Exceeds(Bound::Reconstructed))?;
            if lazy {
                result = self.load(item)?;
            }
            let data = if lazy { &result } else { &item.data };
            let id = identify(
                self.admission,
                &mut self.scratch,
                self.format,
                &self.hash,
                kind,
                data,
            )?;
            (id, data.as_slice())
        };
        meter::add(&meter::VERIFIED, 1);
        if let Some(graph) = self.graph.as_mut().filter(|_| lazy) {
            graph.record(self.admission, self.format, id, kind, data)?;
        }
        push_in(
            self.admission,
            &mut self.objects,
            Object {
                id,
                kind,
                offset,
                size: data.len(),
                depth,
                crc: item.crc,
            },
        )?;

        for key in [Base::Offset(offset), Base::Reference(id)] {
            for child in child_positions(entries, key) {
                if depth == MAX_DEPTH {
                    return Err(Error::Exceeds(Bound::Depth));
                }
                self.visit(entries, child, kind, Some(data), depth + 1, available)?;
            }
        }
        Ok(())
    }
}

impl Tip<'_> {
    fn entry_count(self, prefix: &[u8; 12], size: usize, most: Most) -> Result<usize, Error> {
        if size > most.bytes {
            return Err(Error::Exceeds(most.over));
        }
        if !self.accepts_pack(prefix, size as u64) {
            return Err(Error::Framing);
        }
        let count = u32::from_be_bytes(*prefix.last_chunk().ok_or(Error::Framing)?) as usize;
        if count > most.entries {
            return Err(Error::Exceeds(Bound::Entries));
        }
        // Entry header, zlib header, shortest DEFLATE stream and Adler-32.
        if count > (size - prefix.len() - self.format.width()) / 9 {
            return Err(Error::Framing);
        }
        Ok(count)
    }

    /// Verify the pack and require exactly the closure of this branch.
    pub fn verify_snapshot(
        self,
        admission: &impl Reservations,
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Vec<Object>, Error> {
        let section = self.section(pack, Most::of(self.allowance), &hash)?;
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let budget = Budget::of(self.allowance);
        let (objects, _) = self.verify_section(admission, section, tip, &hash, None, budget)?;
        Ok(objects)
    }

    /// Verify a complete branch and retain its typed closure and links.
    pub fn snapshot_index(
        self,
        admission: &impl Reservations,
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        let section = self.section(pack, Most::of(self.allowance), &hash)?;
        let tip = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        self.build_index(admission, section, tip, &hash)
    }

    fn build_index(
        self,
        admission: &impl Reservations,
        section: Section<'_>,
        tip: Id,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        let budget = Budget::of(self.allowance);
        let (objects, limits) =
            self.verify_section(admission, section.private(), tip, hash, None, budget)?;
        Self::collect_index(admission, tip, limits, objects)
    }

    fn collect_index(
        admission: &impl Reservations,
        tip: Id,
        limits: Limits,
        objects: Vec<Object>,
    ) -> Result<SnapshotIndex, Error> {
        let mut index = SnapshotIndex {
            tip,
            limits,
            records: Vec::new(),
            order: Vec::new(),
        };
        index.include(admission, objects)?;
        Ok(index)
    }

    // The count of links carries from the base; the work budget does not.
    fn verify_section(
        self,
        admission: &impl Reservations,
        section: Section<'_>,
        tip: Id,
        hash: &impl Fn(Format, &[u8]) -> Id,
        base: Option<(&SnapshotIndex, Prior<'_>)>,
        budget: Budget,
    ) -> Result<(Vec<Object>, Limits), Error> {
        let prior = base.map_or(0, |(index, _)| index.limits.links);
        let mut graph = graph::Graph::new(prior, budget.links);
        let objects = self.resolve(admission, section, hash, Some(&mut graph), base, budget)?;
        let limits = Limits {
            links: graph.link_count(),
        };
        graph.check(admission, tip, base.map(|(index, _)| index))?;
        Ok((objects, limits))
    }

    /// Check the incoming envelope before opening any prior pack.
    pub fn increment<'a>(
        &'a self,
        incoming: &'a [u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Increment<'a>, Error> {
        Ok(Increment {
            tip: *self,
            extra: self.section(incoming, Most::sent(), &hash)?,
        })
    }

    fn verify_append(
        self,
        admission: &impl Reservations,
        index: &mut SnapshotIndex,
        base: Prior<'_>,
        extra: Section<'_>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<(), Error> {
        let new = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        let (objects, limits) = self.verify_section(
            admission,
            extra.private(),
            new,
            hash,
            Some((index, base)),
            // Only what this advance adds and the old bases it needs.
            Budget::bounded(),
        )?;
        index.tip = new;
        index.limits = limits;
        index.include(admission, objects)?;
        Ok(())
    }

    /// Extend an immutable snapshot with a possibly thin pack. Check the
    /// incoming envelope before loading the old pack. The loader receives
    /// its maximum size and must authenticate the returned snapshot
    /// against trusted storage metadata before supplying a cache.
    /// With a cache, `hash` must also support SHA-256 even for SHA-1 packs.
    pub fn extend_snapshot<E: From<Error>>(
        self,
        admission: &impl Reservations,
        old: Id,
        incoming: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
        load: impl FnOnce(usize) -> Result<(Vec<u8>, Option<CachedIndex>), E>,
    ) -> Result<(Vec<u8>, SnapshotIndex), E> {
        if old.as_bytes().len() != self.format.width() {
            return Err(Error::Tip.into());
        }
        let extra = self.section(incoming, Most::sent(), &hash)?;
        let (snapshot, cache) = load(caps().snapshot.saturating_sub(extra.data.len()))?;
        Ok(self.merge_sections(admission, old, snapshot, extra, hash, cache)?)
    }

    fn merge_sections(
        self,
        admission: &impl Reservations,
        old: Id,
        mut snapshot: Vec<u8>,
        extra: Section<'_>,
        hash: impl Fn(Format, &[u8]) -> Id,
        cache: Option<CachedIndex>,
    ) -> Result<(Vec<u8>, SnapshotIndex), Error> {
        if snapshot.len() > caps().snapshot.saturating_sub(extra.data.len()) {
            return Err(Error::Exceeds(Bound::Snapshot));
        }
        let base = self.frame(&snapshot, Most::stored())?;
        let mut index = self.verified_index(admission, old, base, &snapshot, cache, &hash)?;
        snapshot.truncate(12 + base.data.len());
        let update = Increment { tip: self, extra };
        update.verify_memory(admission, &mut index, &snapshot, &hash)?;
        Ok((update.checkpoint(admission, snapshot, hash)?, index))
    }

    fn verified_index(
        self,
        admission: &impl Reservations,
        tip: Id,
        section: Section<'_>,
        pack: &[u8],
        cache: Option<CachedIndex>,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<SnapshotIndex, Error> {
        if let Some(c) = cache {
            // The loader authenticated the snapshot. A matching cache
            // establishes that the Git trailer was verified too.
            match SnapshotIndex::decode(
                admission,
                tip,
                section.count,
                12 + section.data.len(),
                &c.digest,
                &c.bytes,
                hash,
            ) {
                Ok(index) => return Ok(index),
                Err(Error::Allocation) => return Err(Error::Allocation),
                Err(_) => {}
            }
        }
        self.check_trailer(pack, hash)?;
        self.build_index(admission, section, tip, hash)
    }

    /// Check a self-contained pack and index it by object ID. The caller
    /// supplies the exact hash for the format. This checks the tip's type
    /// but does not parse object contents or establish graph closure.
    pub fn verify_pack(
        self,
        admission: &impl Reservations,
        pack: &[u8],
        hash: impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Vec<Object>, Error> {
        let section = self.section(pack, Most::of(self.allowance), &hash)?;
        let objects = self.resolve(
            admission,
            section,
            &hash,
            None,
            None,
            Budget::of(self.allowance),
        )?;
        let id = Id::from_hex(self.format, self.id).ok_or(Error::Tip)?;
        if !objects.iter().any(|o| o.id == id && o.kind == Kind::Commit) {
            return Err(Error::Tip);
        }
        Ok(objects)
    }

    fn section<'a>(
        self,
        pack: &'a [u8],
        most: Most,
        hash: &impl Fn(Format, &[u8]) -> Id,
    ) -> Result<Section<'a>, Error> {
        let section = self.frame(pack, most)?;
        self.check_trailer(pack, hash)?;
        Ok(section)
    }

    fn frame(self, pack: &[u8], most: Most) -> Result<Section<'_>, Error> {
        let prefix = pack.first_chunk::<12>().ok_or(Error::Framing)?;
        let count = self.entry_count(prefix, pack.len(), most)?;
        Ok(Section {
            data: pack
                .get(12..pack.len() - self.format.width())
                .ok_or(Error::Framing)?,
            count,
            crc: true,
        })
    }

    fn check_trailer(self, pack: &[u8], hash: &impl Fn(Format, &[u8]) -> Id) -> Result<(), Error> {
        let (body, mut trailer) = pack
            .split_at_checked(
                pack.len()
                    .checked_sub(self.format.width())
                    .ok_or(Error::Framing)?,
            )
            .ok_or(Error::Framing)?;
        if hash(self.format, body) != Id::read(self.format, &mut trailer)? {
            return Err(Error::Checksum);
        }
        Ok(())
    }

    fn resolve(
        self,
        admission: &impl Reservations,
        section: Section<'_>,
        hash: &impl Fn(Format, &[u8]) -> Id,
        graph: Option<&mut graph::Graph>,
        base: Option<(&SnapshotIndex, Prior<'_>)>,
        budget: Budget,
    ) -> Result<Vec<Object>, Error> {
        let (resolver, entries) =
            Resolver::prepare(admission, self.format, section, hash, graph, base, budget)?;
        resolver.finish(&entries, base, false)
    }
}

impl<'a, A: Reservations, H: Fn(Format, &[u8]) -> Id> Resolver<'a, A, H> {
    fn prepare(
        admission: &'a A,
        format: Format,
        section: impl Into<Input<'a>>,
        hash: H,
        graph: Option<&'a mut graph::Graph>,
        base: Option<(&SnapshotIndex, Prior<'_>)>,
        mut budget: Budget,
    ) -> Result<(Self, Vec<Entry>), Error> {
        let split = base.map_or(12, |(_, old)| old.end);
        let section = section.into();
        let inflation = &mut budget.inflation;
        let mut entries = match section {
            Input::Bytes(section) => entries(admission, format, section, split, inflation, false)?,
            Input::Files(source, count) => source.scan(admission, format, count, inflation)?,
        };
        meter::resolution(entries.len(), base.is_some());
        if let Some((index, old)) = base {
            index.add_bases(admission, format, old, &mut entries, inflation)?;
        }
        entries.sort_unstable_by_key(|entry| entry.base);
        let count = entries.len();
        let resolver = Resolver {
            admission,
            graph,
            hash,
            format,
            scratch: Vec::new(),
            objects: with_capacity_in(admission, count)?,
            remaining: budget.reconstructed,
            split,
            section,
            visited: td_alloc::filled_vec(admission, count, false)?,
        };
        Ok((resolver, entries))
    }

    fn finish(
        mut self,
        entries: &[Entry],
        base: Option<(&SnapshotIndex, Prior<'_>)>,
        blobs_done: bool,
    ) -> Result<Vec<Object>, Error> {
        for (at, entry) in entries.iter().enumerate() {
            if let Base::Whole(kind) = entry.base {
                if blobs_done && kind == Kind::Blob {
                    continue;
                }
                self.visit(entries, at, kind, None, 0, MAX_CHAIN_BYTES)?;
            }
        }
        let mut objects = self.objects;
        if objects.len() != entries.len() {
            return Err(Error::Delta);
        }
        objects.sort_unstable_by_key(|object| object.id);
        if objects
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a.id == b.id))
        {
            return Err(Error::Duplicate);
        }
        if let Some((index, _)) = base {
            for object in &objects {
                let record = index.find(object.id);
                if object.offset < self.split {
                    if !record.is_some_and(|r| r.offset == object.offset && r.kind == object.kind) {
                        return Err(Error::Index);
                    }
                } else if record.is_some() {
                    return Err(Error::Duplicate);
                }
            }
            objects.retain(|object| object.offset >= self.split);
        }
        Ok(objects)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use td_alloc::Alloc;

    #[allow(clippy::indexing_slicing)]
    mod reconstruction;

    std::thread_local! {
        pub(super) static LOWERED: core::cell::Cell<Caps> = const { core::cell::Cell::new(CAPS) };
    }

    // This thread's per-operation caps, as changed, until dropped.
    pub(super) struct Lower(Caps);

    impl Lower {
        pub(super) fn caps(change: impl FnOnce(&mut Caps)) -> Self {
            let previous = LOWERED.with(core::cell::Cell::get);
            let mut caps = previous;
            change(&mut caps);
            LOWERED.with(|c| c.set(caps));
            Self(previous)
        }
    }

    impl Drop for Lower {
        fn drop(&mut self) {
            LOWERED.with(|c| c.set(self.0));
        }
    }

    pub(super) const TIP: Tip<'static> = Tip {
        format: Format::Sha1,
        id: "0101010101010101010101010101010101010101",
        reference: "refs/heads/main",
        allowance: Allowance::Bounded,
    };

    // A stored DEFLATE block inside a standard zlib stream.
    pub(super) fn stream(data: &[u8]) -> Vec<u8> {
        let n = u16::try_from(data.len()).unwrap();
        let mut out = vec![0x78, 1, 1];
        out.extend(n.to_le_bytes());
        out.extend((!n).to_le_bytes());
        out.extend(data);
        out.extend(td_inflate::adler32(data).to_be_bytes());
        out
    }

    pub(super) fn pack(count: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = b"PACK\0\0\0\x03".to_vec();
        out.extend(count.to_be_bytes());
        out.extend(payload);
        out.extend([9; 20]);
        out
    }

    pub(super) fn hash(_: Format, data: &[u8]) -> Id {
        let marker = match data {
            b"commit 1\0a" => 1,
            b"commit 2\0ab" => 2,
            b"commit 3\0abc" => 3,
            _ => 9,
        };
        Id::Sha1([marker; 20])
    }

    fn apply(
        admission: &Alloc,
        input: &[u8],
        base: &[u8],
        available: usize,
    ) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        let start = reconstruct(
            admission,
            input,
            base,
            available,
            Bound::Chain,
            Kind::Blob,
            &mut bytes,
        )?;
        Ok(bytes.get(start..).unwrap().to_vec())
    }

    pub(super) fn mixed() -> Vec<u8> {
        // Forward REF to the last entry, then OFS to the REF.
        let mut data = vec![0x76];
        data.extend([1; 20]);
        data.extend(stream(&[1, 2, 0x90, 1, 1, b'b']));
        data.extend([0x66, u8::try_from(data.len()).unwrap()]);
        data.extend(stream(&[2, 3, 0x90, 2, 1, b'c']));
        data.push(0x11);
        data.extend(stream(b"a"));
        pack(3, &data)
    }

    pub(super) fn whole(data: &mut Vec<u8>, kind: u8, body: &[u8]) {
        let mut byte = kind << 4 | (body.len() & 15) as u8;
        let mut n = body.len() >> 4;
        while n > 0 {
            data.push(byte | 128);
            byte = (n & 127) as u8;
            n >>= 7;
        }
        data.push(byte);
        data.extend(stream(body));
    }
    #[test]
    fn bounds_name_their_caps() {
        assert_eq!(Bound::Pack.to_string(), "pack size (256 MiB)");
        assert_eq!(
            Bound::Snapshot.to_string(),
            "snapshot size (4294967295 bytes)"
        );
        assert_eq!(Bound::Depth.to_string(), "delta chain depth (64)");
        assert_eq!(Bound::Chain.to_string(), "delta chain size (256 MiB)");
        for bound in [
            Bound::Entries,
            Bound::Object,
            Bound::Inflated,
            Bound::Blocks,
            Bound::Reconstructed,
            Bound::Links,
            Bound::Memory,
        ] {
            let name = bound.to_string();
            assert!(name.ends_with(')') && name.contains(" ("), "{name}");
        }
    }

    #[test]
    fn thin_update_keeps_offsets_local_and_requires_the_previous_commit() {
        let a = Alloc::UNLIMITED;
        let old = Id::Sha1([3; 20]);
        let commit = |tree: u8, parent: &str| {
            format!(
                "tree {}\n{parent}author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
                format!("{tree:02x}").repeat(20)
            )
        };
        let tree = |blob: u8| [b"100644 f\0".as_slice(), &[blob; 20]].concat();
        let previous = commit(4, "");
        let digest = |_: Format, bytes: &[u8]| {
            Id::Sha1(
                [match bytes {
                    b"blob 1\0a" => 5,
                    b"blob 2\0ab" => 6,
                    b"blob 1\0x" => 7,
                    b"blob 2\0xy" => 8,
                    _ if bytes.starts_with(b"tree ") && bytes.ends_with(&[5]) => 4,
                    _ if bytes.starts_with(b"tree ") => 2,
                    _ if bytes.starts_with(b"commit ") && bytes.ends_with(previous.as_bytes()) => 3,
                    _ if bytes.starts_with(b"commit ") => 1,
                    _ => 9,
                }; 20],
            )
        };
        let mut data = Vec::new();
        whole(&mut data, 1, previous.as_bytes());
        whole(&mut data, 2, &tree(5));
        let blob = data.len();
        whole(&mut data, 3, b"a");
        let distance = u8::try_from(data.len() - blob).unwrap();
        let snapshot = pack(3, &data);
        let incoming = |base: &[u8], parent: &str| {
            let mut data = base.to_vec();
            data.extend(stream(&[1, 2, 0x90, 1, 1, b'b']));
            whole(&mut data, 2, &tree(6));
            whole(&mut data, 1, commit(2, parent).as_bytes());
            pack(3, &data)
        };
        let parent = format!("parent {old}\n");
        let reference = [&[0x76][..], &[5; 20]].concat();
        let thin = incoming(&reference, &parent);
        let extend = |a: &Alloc, old, pack: &[u8]| {
            TIP.extend_snapshot(a, old, pack, digest, |limit| {
                assert_eq!(limit, MAX_SNAPSHOT - (pack.len() - 32));
                Ok::<_, Error>((snapshot.clone(), None))
            })
            .map(|(pack, _)| pack)
        };
        assert_eq!(
            TIP.verify_snapshot(&a, &thin, digest).unwrap_err(),
            Error::Delta
        );
        let full = extend(&a, old, &thin).unwrap();
        let rows = TIP.verify_snapshot(&a, &full, digest).unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows.last().unwrap().depth, 1);
        assert_eq!(
            extend(&a, old, &incoming(&[0x66, distance], &parent)),
            Err(Error::Delta)
        );
        assert_eq!(
            extend(&a, old, &incoming(&reference, "")),
            Err(Error::Unreachable)
        );
        assert_eq!(extend(&a, Id::Sha1([1; 20]), &thin), Err(Error::Tip));
        let mut local = Vec::new();
        whole(&mut local, 3, b"x");
        local.extend([0x66, u8::try_from(local.len()).unwrap()]);
        local.extend(stream(&[1, 2, 0x90, 1, 1, b'y']));
        let mut two = tree(7);
        two.extend(b"100644 g\0");
        two.extend([8; 20]);
        whole(&mut local, 2, &two);
        whole(&mut local, 1, commit(2, &parent).as_bytes());
        let joined = extend(&a, old, &pack(4, &local)).unwrap();
        let rows = TIP.verify_snapshot(&a, &joined, digest).unwrap();
        assert_eq!(rows.last().unwrap().depth, 1);
        whole(&mut local, 3, b"a");
        assert_eq!(extend(&a, old, &pack(5, &local)), Err(Error::Duplicate));
        let rewind = Tip {
            id: &"03".repeat(20),
            ..TIP
        };
        assert_eq!(
            rewind
                .extend_snapshot(&a, old, &thin, digest, |_| Ok((snapshot.clone(), None)))
                .map(|(pack, _)| pack),
            Err(Error::Tip)
        );
        let mut damaged = thin.clone();
        *damaged.last_mut().unwrap() ^= 1;
        for (invalid, error) in [(&damaged, Error::Checksum), (&pack(0, &[]), Error::Framing)] {
            assert_eq!(
                TIP.extend_snapshot(&a, old, invalid, digest, |_| Err(Error::Read))
                    .map(|(pack, _)| pack),
                Err(error)
            );
        }
        let success = (0..128).find(|&n| match extend(&Alloc::new(n), old, &thin) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), full);
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
    }

    #[test]
    fn cached_push_reuses_the_typed_closure_and_charges_only_new_entries() {
        use core::cell::Cell;
        let a = Alloc::UNLIMITED;
        let old = Id::Sha1([2; 20]);
        let previous = Tip {
            id: &old.to_string(),
            ..TIP
        };
        let commit = |tree: u8, parents: &str| {
            format!(
                "tree {}\n{parents}author T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
                Id::Sha1([tree; 20])
            )
        };
        let mut data = Vec::new();
        whole(&mut data, 1, commit(3, "").as_bytes());
        let tree = |id: u8| [b"100644 f\0".as_slice(), &[id; 20]].concat();
        let mut files = tree(4);
        files.extend(b"100644 g\0");
        files.extend([5; 20]);
        files.extend(b"100644 h\0");
        files.extend([8; 20]);
        whole(&mut data, 2, &files);
        let start = data.len();
        whole(&mut data, 3, b"a");
        data.extend([0x66, (data.len() - start) as u8]);
        data.extend(stream(&[1, 2, 0x90, 1, 1, b'b']));
        data.push(0x76);
        data.extend([5; 20]);
        data.extend(stream(&[2, 3, 0x90, 2, 1, b'd']));
        let base = pack(5, &data);
        let mut extra = vec![0x76];
        extra.extend([5; 20]);
        extra.extend(stream(&[2, 3, 0x90, 2, 1, b'c']));
        extra.push(0x76);
        extra.extend([8; 20]);
        extra.extend(stream(&[3, 4, 0x90, 3, 1, b'e']));
        let mut new_files = tree(6);
        new_files.extend(b"100644 h\0");
        new_files.extend([10; 20]);
        whole(&mut extra, 2, &new_files);
        let parent = format!("parent {old}\n");
        whole(&mut extra, 1, commit(7, &parent).as_bytes());
        let incoming = pack(4, &extra);
        let old_hashes = Cell::new(0);
        let tip_hashes = Cell::new(0);
        let old_checksums = Cell::new(0);
        let digest = |format: Format, bytes: &[u8]| {
            if bytes == base.get(..base.len() - 20).unwrap() {
                old_checksums.set(old_checksums.get() + 1);
            }
            if format == Format::Sha256 {
                return Id::Sha256([8; 32]);
            }
            let n = match bytes {
                b"blob 1\0a" => 4,
                b"blob 2\0ab" => 5,
                b"blob 3\0abc" => 6,
                b"blob 3\0abd" => 8,
                b"blob 4\0abde" => 10,
                _ if bytes.starts_with(b"blob 1\0") => *bytes.last().unwrap(),
                _ if bytes.starts_with(b"tree ") && bytes.ends_with(&[10]) => 7,
                _ if bytes.starts_with(b"tree ") => 3,
                _ if bytes.starts_with(b"commit ") && bytes.ends_with(commit(3, "").as_bytes()) => {
                    old_hashes.set(old_hashes.get() + 1);
                    2
                }
                _ if bytes.starts_with(b"commit ") => {
                    tip_hashes.set(tip_hashes.get() + 1);
                    1
                }
                _ => 9,
            };
            Id::Sha1([n; 20])
        };
        let mut index = previous.snapshot_index(&a, &base, digest).unwrap();
        let encode = |index: &SnapshotIndex| index.encode(&a, &[7; 32], |_| [8; 32]).unwrap();
        let cached = |bytes, pack: &[u8]| {
            TIP.extend_snapshot(&a, old, pack, digest, |_| {
                Ok::<_, Error>((
                    base.clone(),
                    Some(CachedIndex {
                        bytes,
                        digest: [7; 32],
                    }),
                ))
            })
        };
        old_hashes.set(0);
        old_checksums.set(0);
        let (full, fast) = cached(encode(&index), &incoming).unwrap();
        assert_eq!(old_hashes.get(), 0);
        assert_eq!(old_checksums.get(), 0);
        let rebuilt = TIP.snapshot_index(&a, &full, digest).unwrap();
        assert_eq!(encode(&fast), encode(&rebuilt));
        let cached_base = CachedIndex {
            bytes: encode(&index),
            digest: [7; 32],
        };
        let update = TIP.increment(&incoming, digest).unwrap();
        let body = base.get(..base.len() - 20).unwrap();
        let cold = update.rebuild_index(&a, old, body, digest).unwrap();
        assert_eq!(encode(&cold), encode(&rebuilt));
        assert_eq!(update.checkpoint(&a, body.to_vec(), digest).unwrap(), full);
        let check = |id, prefix: &[u8; 12], size, cache: &CachedIndex| {
            update.extend_index(
                &a,
                id,
                (prefix, size),
                cache,
                &|_, _| Err(Error::Read),
                digest,
            )
        };
        let prefix = base.first_chunk().unwrap();
        for (id, header, size, error) in [
            (Id::Sha256([2; 32]), prefix, base.len(), Error::Tip),
            (old, &[0; 12], base.len(), Error::Framing),
            (
                old,
                prefix,
                update.base_limit() + 1,
                Error::Exceeds(Bound::Snapshot),
            ),
        ] {
            assert_eq!(check(id, header, size, &cached_base).err(), Some(error));
        }
        let mut too_many = *prefix;
        too_many
            .last_chunk_mut::<4>()
            .unwrap()
            .copy_from_slice(&(MAX_ENTRIES as u32).to_be_bytes());
        // More than one push may add is a miss, as for any other pack.
        assert!(matches!(
            check(old, &too_many, update.base_limit(), &cached_base),
            Ok(None)
        ));
        assert!(check(Id::Sha1([3; 20]), prefix, base.len(), &cached_base)
            .unwrap()
            .is_none());
        // The test hash is constant, so the malformed ranks reach decode.
        for i in 0..5 {
            let mut bad = CachedIndex {
                bytes: encode(&index),
                digest: [7; 32],
            };
            let ranks = bad.bytes.len() - 32 - index.order.len() * 4;
            match i {
                0 => bad.digest = [4; 32],
                1 => *bad.bytes.last_mut().unwrap() ^= 1,
                2 => bad
                    .bytes
                    .get_mut(ranks..ranks + 4)
                    .unwrap()
                    .copy_from_slice(&1u32.to_be_bytes()),
                3 => bad.bytes.copy_within(ranks..ranks + 4, ranks + 4),
                _ => bad.bytes.get_mut(ranks..ranks + 4).unwrap().fill(255),
            }
            assert!(check(old, prefix, base.len(), &bad).unwrap().is_none());
        }
        let incremental = |a: &Alloc, read: &ReadAt<'_>| {
            TIP.increment(&incoming, digest)?.extend_index(
                a,
                old,
                (base.first_chunk().unwrap(), base.len()),
                &cached_base,
                read,
                digest,
            )
        };
        let calls = Cell::new(0);
        let load_base = |at: usize, dst: &mut [u8]| {
            assert!(at >= 12 + start && at + dst.len() <= base.len() - 20);
            calls.set(calls.get() + 1);
            dst.copy_from_slice(base.get(at..at + dst.len()).unwrap());
            Ok(())
        };
        assert!((0..128).any(|n| {
            calls.set(0);
            match incremental(&Alloc::new(n), &load_base) {
                Err(Error::Allocation) => false,
                result => {
                    assert_eq!(encode(&result.unwrap().unwrap()), encode(&rebuilt));
                    assert_eq!(calls.get(), 3);
                    true
                }
            }
        }));
        assert_eq!(
            incremental(&a, &|_, _| Err(Error::Read)).err(),
            Some(Error::Read)
        );
        // Extend the last old entry by one byte after its zlib stream.
        assert_eq!(
            update
                .extend_index(
                    &a,
                    old,
                    (prefix, base.len() + 1),
                    &cached_base,
                    &|at, dst| {
                        dst.copy_from_slice(base.get(at..at + dst.len()).unwrap());
                        Ok(())
                    },
                    digest
                )
                .err(),
            Some(Error::Checksum)
        );
        assert!(incremental(&a, &|at, dst| {
            load_base(at, dst)?;
            *dst.last_mut().unwrap() ^= 1;
            Ok(())
        })
        .is_err());
        let read = |a: &Alloc, path: &[u8]| {
            let path = RepoPath::new(path)?;
            TIP.reader(
                a,
                &full,
                Some(CachedIndex {
                    bytes: encode(&fast),
                    digest: [7; 32],
                }),
                digest,
            )?
            .read_path(path)
            .map(|(_, body)| body)
        };
        old_hashes.set(0);
        assert_eq!(read(&a, b"h").unwrap(), b"abde");
        assert_eq!(old_hashes.get(), 0);
        let mut cache = CachedIndex {
            bytes: encode(&fast),
            digest: [7; 32],
        };
        let prefix = full.first_chunk().unwrap();
        let load = |pos: usize, dst: &mut [u8]| {
            // Neither the old commit nor its tree belongs to this chain.
            assert!(pos >= 12 + start);
            dst.copy_from_slice(full.get(pos..pos + dst.len()).unwrap());
            Ok(())
        };
        let pinned = |a: &Alloc, cache: &CachedIndex| {
            let Some(mut reader) =
                TIP.indexed_reader(a, prefix, full.len(), cache, &load, digest)?
            else {
                return Ok(None);
            };
            reader.read_path(RepoPath::new(b"h")?).map(Some)
        };
        assert!((0..128).any(|n| match pinned(&Alloc::new(n), &cache) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap().unwrap().1, b"abde");
                true
            }
        }));
        assert!(matches!(
            TIP.indexed_reader(
                &a,
                prefix,
                full.len(),
                &cache,
                &|_, _| Err(Error::Read),
                digest
            ),
            Err(Error::Read)
        ));
        cache.digest = [0; 32];
        assert!(pinned(&a, &cache).unwrap().is_none());
        cache.digest = [7; 32];
        *cache.bytes.last_mut().unwrap() ^= 1;
        assert!(pinned(&a, &cache).unwrap().is_none());
        let mut broken = encode(&fast);
        *broken.last_mut().unwrap() ^= 1;
        for cache in [
            None,
            Some(CachedIndex {
                digest: [7; 32],
                bytes: broken,
            }),
            Some(CachedIndex {
                digest: [0; 32],
                bytes: encode(&fast),
            }),
        ] {
            old_hashes.set(0);
            tip_hashes.set(0);
            let mut reader = TIP.reader(&a, &full, cache, digest).unwrap();
            // One full verification and one indexed lookup of the tip.
            assert_eq!(tip_hashes.get(), 2);
            for _ in 0..2 {
                let (id, body) = reader.read_path(RepoPath::new(b"h").unwrap()).unwrap();
                assert_eq!(id, Id::Sha1([10; 20]));
                assert_eq!(body, b"abde");
            }
            assert_eq!(tip_hashes.get(), 2);
            assert_eq!(old_hashes.get(), 1);
            assert_eq!(reader.read_blob(Id::Sha1([5; 20])).unwrap(), b"ab");
            for n in [2, 3] {
                assert_eq!(reader.read_blob(Id::Sha1([n; 20])), Err(Error::WrongKind));
            }
            for absent in [Id::Sha1([11; 20]), Id::Sha256([5; 32])] {
                assert_eq!(reader.read_blob(absent), Err(Error::Missing));
            }
        }
        let historical = |a: &Alloc| {
            let cache = CachedIndex {
                bytes: encode(&fast),
                digest: [7; 32],
            };
            TIP.reader(a, &full, Some(cache), digest)?
                .read_blob(Id::Sha1([8; 20]))
        };
        assert!((0..128).any(|n| match historical(&Alloc::new(n)) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), b"abd");
                true
            }
        }));
        let mut corrupt = full.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(matches!(
            TIP.reader(&a, &corrupt, None, digest),
            Err(Error::Checksum)
        ));
        assert_eq!(read(&a, b"f/x"), Err(Error::NotFile));
        assert_eq!(read(&a, b"missing"), Err(Error::NotFile));
        assert_eq!(read(&a, &vec![b'a'; 4097]), Err(Error::Limit));
        assert_eq!(read(&a, &b"f/".repeat(65)), Err(Error::Limit));
        let success = (0..128).find(|&n| match read(&Alloc::new(n), b"f") {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), b"abc");
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
        assert_eq!(
            TIP.extend_snapshot(&a, Id::Sha256([2; 32]), &incoming, digest, |_| Err(
                Error::Read
            ))
            .err(),
            Some(Error::Tip)
        );
        struct Refuse(Cell<usize>);
        impl Reservations for Refuse {
            fn admit_allocation(&self) -> Result<(), td_alloc::Error> {
                self.0.set(self.0.get() + 1);
                Err(td_alloc::Error)
            }
        }
        let refuse = Refuse(Cell::new(0));
        assert_eq!(
            TIP.extend_snapshot(&refuse, old, &incoming, digest, |_| {
                Ok::<_, Error>((
                    base.clone(),
                    Some(CachedIndex {
                        bytes: encode(&index),
                        digest: [7; 32],
                    }),
                ))
            })
            .err(),
            Some(Error::Allocation)
        );
        assert_eq!(refuse.0.get(), 1);
        let mut duplicate = Vec::new();
        whole(&mut duplicate, 3, b"a");
        assert_eq!(
            cached(encode(&index), &pack(1, &duplicate)).err(),
            Some(Error::Duplicate)
        );

        // The old REF and OFS already cost two levels. At the limit
        // resolution succeeds and the missing new tip is diagnosed.
        let mut chain = vec![0x74];
        chain.extend([8; 20]);
        chain.extend(stream(&[3, 1, 1, 11]));
        let mut last = 0;
        for depth in 4..=MAX_DEPTH + 1 {
            let offset = chain.len();
            chain.extend([0x64, (offset - last) as u8]);
            chain.extend(stream(&[1, 1, 1, depth + 8]));
            last = offset;
            if depth >= MAX_DEPTH {
                let error = if depth == MAX_DEPTH {
                    Error::Tip
                } else {
                    Error::Exceeds(Bound::Depth)
                };
                assert_eq!(
                    cached(encode(&index), &pack(u32::from(depth - 2), &chain)).err(),
                    Some(error)
                );
            }
        }
        for (tree, parents, error) in [
            (4, parent.as_str(), Error::WrongKind),
            (3, "", Error::Unreachable),
            (6, parent.as_str(), Error::Missing),
        ] {
            let mut data = Vec::new();
            whole(
                &mut data,
                1,
                format!("{}new", commit(tree, parents)).as_bytes(),
            );
            assert_eq!(cached(encode(&index), &pack(1, &data)).err(), Some(error));
        }
        for i in 0..4 {
            let mut bad = encode(&index);
            match i {
                0 => *bad.last_mut().unwrap() ^= 1,
                1 => *bad.get_mut(8).unwrap() ^= 1,
                2 => *bad.get_mut(40).unwrap() ^= 1,
                _ => bad.clear(),
            }
            old_hashes.set(0);
            old_checksums.set(0);
            assert_eq!(cached(bad, &incoming).unwrap().0, full);
            assert_eq!(old_hashes.get(), 1);
            assert_eq!(old_checksums.get(), 1);
        }
        let mut damaged = base.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(
            TIP.extend_snapshot(&a, old, &incoming, digest, |_| Ok::<_, Error>((
                damaged, None
            )))
            .err(),
            Some(Error::Checksum)
        );
        let initial = index.limits;
        for i in 0..4 {
            index.limits = initial;
            // The caps are the advance's own; only the count of links
            // carries, in 32 bits.
            let (_lower, bound) = match i {
                0 => (Lower::caps(|c| c.reconstructed = 0), Bound::Reconstructed),
                1 => {
                    index.limits.links = u32::MAX as usize;
                    (Lower::caps(|_| {}), Bound::Links)
                }
                2 => (Lower::caps(|c| c.blocks = 0), Bound::Blocks),
                _ => (Lower::caps(|c| c.inflated = 0), Bound::Inflated),
            };
            assert_eq!(
                cached(encode(&index), &incoming).err(),
                Some(Error::Exceeds(bound))
            );
        }
    }

    #[test]
    fn snapshot_checks_graph_and_index_under_allocation_refusal() {
        let snapshot = |include_base: bool, tag: bool| {
            let mut data = Vec::new();
            let commit = format!(
                "tree {}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
                "02".repeat(20)
            );
            whole(&mut data, 1, commit.as_bytes());
            let mut tree = Vec::new();
            if include_base {
                tree.extend(b"100644 a\0");
                tree.extend([3; 20]);
            }
            tree.extend(b"100644 b\0");
            tree.extend([4; 20]);
            whole(&mut data, 2, &tree);
            whole(&mut data, 3, b"a");
            data.push(0x76);
            data.extend([3; 20]);
            data.extend(stream(&[1, 2, 0x90, 1, 1, b'b']));
            if tag {
                let body = format!("object {}\ntype commit\ntag v1\n\n", TIP.id);
                whole(&mut data, 4, body.as_bytes());
            }
            pack(if tag { 5 } else { 4 }, &data)
        };
        let digest = |_: Format, data: &[u8]| {
            Id::Sha1(
                [match data {
                    b"blob 1\0a" => 3,
                    b"blob 2\0ab" => 4,
                    _ if data.starts_with(b"commit ") => 1,
                    _ if data.starts_with(b"tree ") => 2,
                    _ if data.starts_with(b"tag ") => 5,
                    _ => 9,
                }; 20],
            )
        };
        let a = Alloc::UNLIMITED;
        let valid = snapshot(true, false);
        let objects = TIP.verify_snapshot(&a, &valid, digest).unwrap();
        assert_eq!(objects.len(), 4);
        assert_eq!(objects.last().unwrap().depth, 1);
        let expected = TIP.index_pack(&a, &valid, digest).unwrap();
        let success = (0..128).find(|&n| match TIP.index_pack(&Alloc::new(n), &valid, digest) {
            Err(Error::Allocation) => false,
            result => {
                assert_eq!(result.unwrap(), expected);
                true
            }
        });
        assert!(success.is_some_and(|n| n > 0));
        for extra in [snapshot(false, false), snapshot(true, true)] {
            TIP.verify_pack(&a, &extra, digest).unwrap();
            assert_eq!(
                TIP.verify_snapshot(&a, &extra, digest).unwrap_err(),
                Error::Unreachable
            );
            assert_eq!(TIP.index_pack(&a, &extra, digest), Err(Error::Unreachable));
        }
    }

    #[test]
    fn indexed_delta_walk_reuses_buffers_and_returns_only_the_last_body() {
        use core::cell::Cell;
        struct Count(Cell<usize>);
        impl Reservations for Count {
            fn admit_allocation(&self) -> Result<(), td_alloc::Error> {
                self.0.set(self.0.get() + 1);
                Ok(())
            }
        }
        let a = Alloc::UNLIMITED;
        let mut data = Vec::new();
        whole(&mut data, 1, &[1; 64]);
        let mut previous = 0;
        for n in 2..=5 {
            let offset = data.len();
            data.extend([0x66, (offset - previous) as u8]);
            data.extend(stream(&[if n == 2 { 64 } else { 2 }, 2, 0x90, 1, 1, n]));
            previous = offset;
        }
        let full = pack(5, &data);
        let digest = |_: Format, bytes: &[u8]| {
            let n = if bytes.starts_with(b"commit ") {
                *bytes.last().unwrap()
            } else {
                9
            };
            Id::Sha1([n; 20])
        };
        let rows = TIP.verify_pack(&a, &full, digest).unwrap();
        let bytes = TIP.encode_index(&a, &full, digest, &rows).unwrap();
        let index = Index::open(
            &a,
            TIP,
            bytes,
            full.first_chunk().unwrap(),
            full.len(),
            full.last_chunk::<20>().unwrap(),
            digest,
        )
        .unwrap();
        let count = Count(Cell::new(0));
        let hashes = Cell::new(0u8);
        let walk = |bad| {
            hashes.set(0);
            index.lookup(
                &count,
                Id::Sha1([5; 20]),
                |offset, dst| {
                    dst.copy_from_slice(full.get(offset..offset + dst.len()).unwrap());
                    Ok(())
                },
                |format, bytes| {
                    let n = hashes.get() + 1;
                    hashes.set(n);
                    if n == 1 {
                        assert_eq!(bytes.strip_prefix(b"commit 64\0").unwrap(), &[1; 64]);
                    } else {
                        assert_eq!(bytes.strip_prefix(b"commit 2\0").unwrap(), &[1, n]);
                    }
                    let id = digest(format, bytes);
                    if id == Id::Sha1([1; 20]) {
                        count.0.set(0);
                    }
                    if id == Id::Sha1([bad; 20]) {
                        Id::Sha1([0; 20])
                    } else {
                        id
                    }
                },
            )
        };
        for bad in 1..=5 {
            assert_eq!(walk(bad), Err(Error::Checksum));
            assert_eq!(hashes.get(), bad);
        }
        let body = walk(0).unwrap().1;
        assert_eq!(hashes.get(), 5);
        assert_eq!(body, [1, 5]);
        assert_eq!(body.capacity(), 2);
        // Both buffers fit every delta. Only the returned bytes need storage.
        assert_eq!(count.0.get(), 1);
    }

    #[test]
    fn indexed_reads_visit_only_the_requested_chain() {
        let pack = mixed();
        let admission = Alloc::UNLIMITED;
        let encode = |a: &Alloc| {
            let objects = TIP.verify_pack(a, &pack, hash)?;
            TIP.encode_index(a, &pack, hash, &objects)
        };
        let index = encode(&admission).unwrap();
        let open = |a: &Alloc, bytes: &[u8]| {
            Index::open(
                a,
                TIP,
                bytes.to_vec(),
                pack.first_chunk().unwrap(),
                pack.len(),
                pack.last_chunk::<20>().unwrap(),
                hash,
            )
        };
        let reader = open(&admission, &index).unwrap();
        for (n, body) in [(1, &b"a"[..]), (2, b"ab"), (3, b"abc")] {
            let mut reads = 0;
            let result = reader
                .lookup(
                    &admission,
                    Id::Sha1([n; 20]),
                    |start, out| {
                        reads += 1;
                        out.copy_from_slice(pack.get(start..start + out.len()).unwrap());
                        Ok(())
                    },
                    hash,
                )
                .unwrap();
            assert_eq!(result, (Kind::Commit, body.to_vec()));
            assert_eq!(reads, n);
        }
        let read = |start: usize, out: &mut [u8]| {
            out.copy_from_slice(pack.get(start..start + out.len()).unwrap());
            Ok(())
        };
        let target = Id::Sha1([3; 20]);
        let mut success = false;
        for attempts in 0..64 {
            let a = Alloc::new(attempts);
            let result = encode(&a)
                .and_then(|bytes| open(&a, &bytes))
                .and_then(|idx| idx.lookup(&a, target, read, hash));
            if result == Err(Error::Allocation) {
                continue;
            }
            assert_eq!(result.unwrap().1, b"abc");
            assert!(attempts > 0);
            success = true;
            break;
        }
        assert!(success);
        assert_eq!(
            reader.lookup(&admission, target, read, |_, _| target),
            Err(Error::Checksum)
        );
        assert_eq!(
            reader.lookup(&admission, target, |_, _| Err(Error::Read), hash),
            Err(Error::Read)
        );
        assert_eq!(
            reader.lookup(
                &Alloc::new(1),
                target,
                |_, data| {
                    data.fill(0);
                    Ok(())
                },
                hash
            ),
            Err(Error::Checksum)
        );
        assert_eq!(
            reader.lookup(&admission, target, read, hash).unwrap().1,
            b"abc"
        );

        // The fixture hash deliberately accepts these index mutations.
        let ids = 8 + 4 * 256;
        let crc = ids + 3 * 20;
        let offsets = crc + 3 * 4;
        for i in [0, 8, ids, offsets, index.len() - 21, index.len() - 1] {
            let mut bad = index.clone();
            *bad.get_mut(i).unwrap() ^= 128;
            assert!(open(&admission, &bad).is_err());
        }
        let mut bad = index.clone();
        *bad.get_mut(crc).unwrap() ^= 1;
        let reader = open(&admission, &bad).unwrap();
        assert_eq!(
            reader.lookup(&admission, target, read, hash),
            Err(Error::Checksum)
        );
        for end in 0..index.len() {
            assert!(open(&admission, index.get(..end).unwrap()).is_err());
        }
    }

    #[test]
    fn forward_and_chained_deltas_with_fallible_storage() {
        let input = mixed();
        let mut success = false;
        for attempts in 0..64 {
            match TIP.verify_pack(&Alloc::new(attempts), &input, hash) {
                Err(Error::Allocation) => continue,
                result => {
                    let objects = result.unwrap();
                    assert_eq!(objects.len(), 3);
                    for (i, object) in objects.iter().enumerate() {
                        assert_eq!(object.depth as usize, i);
                        assert_eq!(object.size, i + 1);
                        assert_eq!(object.kind, Kind::Commit);
                        assert_eq!(object.id, Id::Sha1([i as u8 + 1; 20]));
                    }
                    assert!(attempts > 0);
                    success = true;
                    break;
                }
            }
        }
        assert!(success);
        let admission = Alloc::UNLIMITED;
        assert!(TIP.verify_pack(&admission, &input, hash).is_ok());
    }

    #[test]
    fn inflation_charges_blocks_across_streams_and_retains_exact_bodies() {
        let mut budget = Inflation {
            bytes: 128,
            blocks: 1,
        };
        let data = stream(&[12; 33]);
        let admission = Alloc::UNLIMITED;
        let mut decode = || inflate(&admission, &mut data.as_slice(), 33, &mut budget);
        let body = decode().unwrap();
        assert_eq!(body.capacity(), 33);
        assert_eq!(decode(), Err(Error::Exceeds(Bound::Blocks)));
        assert_eq!(budget.blocks, 0);
    }

    #[test]
    fn index_size_and_digest_width_match_the_pack() {
        let pack = mixed();
        let admission = Alloc::UNLIMITED;
        let expected = TIP
            .index_lengths(pack.first_chunk().unwrap(), pack.len())
            .unwrap();
        let min = 8 + 4 * 256 + 3 * 28 + 40;
        assert_eq!(expected, min..=min + 3 * 8);
        let objects = TIP.verify_pack(&admission, &pack, hash).unwrap();
        assert_eq!(
            TIP.encode_index(&admission, &pack, |_, _| Id::Sha256([9; 32]), &objects),
            Err(Error::Index)
        );
    }

    #[test]
    fn impossible_declarations_fail_before_reservation() {
        let data = stream(&[]);
        assert_eq!(
            inflate(
                &Alloc::new(0),
                &mut data.as_slice(),
                MAX_OBJECT,
                &mut Budget::bounded().inflation
            ),
            Err(Error::Zlib)
        );
        let count = pack(MAX_ENTRIES as u32, &[0; 12]);
        assert_eq!(
            TIP.verify_pack(&Alloc::new(0), &count, hash).unwrap_err(),
            Error::Framing
        );
        let delta = [0, 0x80, 0x80, 0x80, 0x20, 0];
        assert_eq!(
            apply(&Alloc::new(0), &delta, &[], MAX_OBJECT),
            Err(Error::Delta)
        );
    }

    #[test]
    fn an_entry_is_read_from_a_pack_longer_than_the_inflater_takes() {
        // The zeros after the entry are never touched, so take no memory.
        let mut long = vec![0; td_inflate::MAX_GZIP_INPUT_BYTES as usize + 64];
        let entry = stream(b"a");
        long.get_mut(..entry.len()).unwrap().copy_from_slice(&entry);
        let mut rest = long.as_slice();
        let admission = Alloc::UNLIMITED;
        let mut most = Inflation {
            bytes: 1,
            blocks: 1,
        };
        assert_eq!(
            inflate(&admission, &mut rest, 1, &mut most),
            Ok(b"a".to_vec())
        );
        assert_eq!(rest.len(), long.len() - entry.len());
    }

    #[test]
    fn corrupt_entries_even_with_matching_pack_trailer() {
        let admission = Alloc::UNLIMITED;
        let error = |data: &[u8]| TIP.verify_pack(&admission, data, hash).unwrap_err();
        let input = mixed();
        for end in 0..input.len() {
            assert!(TIP
                .verify_pack(&admission, input.get(..end).unwrap(), hash)
                .is_err());
        }
        let mut missing = input.clone();
        *missing.get_mut(13).unwrap() = 4;
        assert_eq!(error(&missing), Error::Delta);
        let mut wrong_offset = input.clone();
        *wrong_offset
            .get_mut(12 + 21 + stream(&[0; 6]).len() + 1)
            .unwrap() -= 1;
        assert_eq!(error(&wrong_offset), Error::Delta);
        let mut object = vec![0x11];
        object.extend(stream(b"a"));
        assert_eq!(error(&pack(2, &object.repeat(2))), Error::Duplicate);
        assert_eq!(error(&pack(1, &object.repeat(2))), Error::Framing);
        assert_eq!(
            error(&pack(u32::MAX, &object)),
            Error::Exceeds(Bound::Entries)
        );
        assert_eq!(error(&pack(1, &[0xff; 32])), Error::Exceeds(Bound::Object));
        assert_eq!(error(&pack(1, &[0x51])), Error::Framing);
        *object.first_mut().unwrap() = 0x12;
        assert_eq!(error(&pack(1, &object)), Error::Zlib);
        *object.first_mut().unwrap() = 0x11;
        for i in [1, 2, object.len() - 1] {
            let mut bad = object.clone();
            *bad.get_mut(i).unwrap() ^= 1;
            assert_eq!(error(&pack(1, &bad)), Error::Zlib);
        }
    }

    #[test]
    fn a_reference_to_copies_is_inflated_once() {
        // Copies of one whole object and a delta referring to its ID.
        let fanout = |copies: usize| {
            let mut object = vec![0x11];
            object.extend(stream(b"a"));
            let mut data = object.repeat(copies);
            data.push(0x76);
            data.extend([1; 20]);
            data.extend(stream(&[1, 2, 0x90, 1, 1, b'b']));
            pack(u32::try_from(copies + 1).unwrap(), &data)
        };
        let least = |works: &dyn Fn(&Alloc) -> bool| (0..512).find(|&n| works(&Alloc::new(n)));
        let verify = |copies| {
            let data = fanout(copies);
            least(&|a| {
                let result = TIP.verify_pack(a, &data, hash).err();
                assert_ne!(result, None);
                result != Some(Error::Allocation)
            })
        };
        let scan = |copies| {
            let data = fanout(copies);
            let section = TIP.frame(&data, Most::sent()).unwrap();
            least(&|a| {
                let mut inflation = Budget::bounded().inflation;
                entries(a, TIP.format, section, 12, &mut inflation, false).is_ok()
            })
        };
        let data = fanout(40);
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(
            TIP.verify_pack(&unlimited, &data, hash).err(),
            Some(Error::Duplicate)
        );
        // The second visit of the delta fails before inflating it again:
        // more copies cost only their scan.
        let more = |f: &dyn Fn(usize) -> Option<usize>| f(40).unwrap() - f(2).unwrap();
        assert_eq!(more(&verify), more(&scan));
    }

    #[test]
    fn growing_deltas_need_only_one_result_buffer_each() {
        let data = mixed();
        // Pay for the input tables and the scan's transient entries, then
        // the object table, visit flags, whole-object scratch, and one
        // allocation per delta result. Inflating an entry again on its
        // visit costs what the scan paid for it: the output and the
        // inflater's state.
        let section = TIP.frame(&data, Most::sent()).unwrap();
        let input_cost = (0..32)
            .find(|&n| {
                entries(
                    &Alloc::new(n),
                    TIP.format,
                    section,
                    12,
                    &mut Budget::bounded().inflation,
                    false,
                )
                .is_ok()
            })
            .unwrap();
        let rows = TIP
            .verify_pack(&Alloc::new(input_cost + 11), &data, hash)
            .unwrap();
        assert!(rows.iter().map(|row| row.size).eq([1, 2, 3]));
        assert_eq!(
            TIP.verify_pack(&Alloc::new(input_cost + 10), &data, hash)
                .err(),
            Some(Error::Allocation)
        );
        // Leave no allocation for the second delta's result. Its byte
        // budget must be checked before attempting to reserve it.
        let resolve = |admission: &Alloc, reconstructed| {
            let budget = Budget {
                reconstructed,
                ..Budget::bounded()
            };
            TIP.resolve(admission, section, &hash, None, None, budget)
                .map(|_| ())
        };
        let short = Alloc::new(input_cost + 10);
        assert_eq!(resolve(&short, 6), Err(Error::Allocation));
        let short = Alloc::new(input_cost + 10);
        assert_eq!(
            resolve(&short, 5),
            Err(Error::Exceeds(Bound::Reconstructed))
        );
        let unlimited = Alloc::UNLIMITED;
        assert_eq!(resolve(&unlimited, 6), Ok(()));
    }

    #[test]
    fn tree_delta_lends_just_its_entries_to_the_graph() {
        let mut data = Vec::new();
        let commit = format!(
            "tree {}\nauthor T <a> 1 +0000\ncommitter T <a> 2 +0000\n\n",
            Id::Sha1([2; 20])
        );
        whole(&mut data, 1, commit.as_bytes());
        whole(&mut data, 2, b"");
        // REF_DELTA from the empty tree to a tree containing it.
        data.extend([0xff, 1]);
        data.extend([3; 20]);
        let mut program = vec![0, 28, 28];
        program.extend(b"40000 d\0");
        program.extend([3; 20]);
        data.extend(stream(&program));
        let a = Alloc::UNLIMITED;
        let rows = TIP
            .verify_snapshot(&a, &pack(3, &data), |_, bytes| {
                Id::Sha1(
                    [match bytes {
                        b"tree 0\0" => 3,
                        _ if bytes.starts_with(b"tree 28\0") => 2,
                        _ if bytes.starts_with(b"commit ") => 1,
                        _ => 9,
                    }; 20],
                )
            })
            .unwrap();
        assert!(rows
            .iter()
            .any(|row| row.kind == Kind::Tree && row.depth == 1 && row.size == 28));
    }

    #[test]
    fn depth_limit() {
        let mut data = vec![0x11];
        data.extend(stream(&[1]));
        let mut previous = 0;
        let admission = Alloc::UNLIMITED;
        let identify = |_: Format, data: &[u8]| {
            if data.starts_with(b"PACK") {
                Id::Sha1([9; 20])
            } else {
                Id::Sha1([*data.last().unwrap(); 20])
            }
        };
        for depth in 1..=MAX_DEPTH + 1 {
            let offset = data.len();
            data.extend([0x64, (offset - previous) as u8]);
            data.extend(stream(&[1, 1, 1, depth + 1]));
            previous = offset;
            if depth >= MAX_DEPTH {
                let result =
                    TIP.verify_pack(&admission, &pack(u32::from(depth) + 1, &data), identify);
                if depth == MAX_DEPTH {
                    assert!(result.is_ok());
                } else {
                    assert_eq!(result.unwrap_err(), Error::Exceeds(Bound::Depth));
                }
            }
        }
    }

    #[test]
    fn delta_bounds_and_sparse_copy_fields() {
        let admission = Alloc::UNLIMITED;
        let delta = |input: &[u8]| apply(&admission, input, b"abc", 4);
        for invalid in [
            &[2, 1, 1, 9][..],
            &[3, 1, 0, 0],
            &[3, 0],
            &[3, 2, 1, 9],
            &[3, 1, 2, 9, 9],
            &[3, 3, 3, 9],
            &[3, 2, 0x91, 2, 2],
            &[3, 2, 0xff, 2],
        ] {
            assert!(delta(invalid).is_err());
        }
        assert_eq!(delta(&[3, 5, 0x90, 3]), Err(Error::Exceeds(Bound::Chain)));
        assert_eq!(delta(&[3, 3, 0x91, 1, 2, 1, b'!']).unwrap(), b"bc!");
        let base = vec![7; 65536];
        assert_eq!(
            apply(
                &admission,
                &[128, 128, 4, 128, 128, 4, 128],
                &base,
                base.len()
            )
            .unwrap(),
            base
        );
        assert_eq!(base_offset(&mut &[0x80, 0][..], 140), Ok(12));
        assert!(base_offset(&mut &[255; 16][..], 140).is_err());
        assert!(base_offset(&mut &[0][..], 140).is_err());
    }
}
