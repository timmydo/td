//! Logical export (DESIGN.md §17): a store's logical state at one
//! snapshot as a canonical stream of chained frames, read back by
//! `verify-export` and `import`. The executor that knows the schema
//! writes the tables' part; this module holds the framing, the
//! reader that checks a stream as it comes, and random access to its
//! blobs by their index.
//!
//! ```text
//! frame    kind:u8 zero[3] len:u32 index:u64 body[len] link[16]
//!          link = H128(previous link ‖ kind..body), the first's
//!          previous link 16 zero bytes; a body at most 256 KiB
//! 1  header  "TDDBEXP1" format:u32 (1) store_id[16] store_epoch[16]
//!            commit_seq:u64 now_ms:i64 version:u64 digest[32]
//!            state[32] source_len:u32 ledger_rows:u32
//! 2  source  a piece of the schema source
//! 3  ledger  a ledger row: its key, version:u64be, then its value
//! 4  table   01 name columns:u16be, each column's name and
//!            type:u8 bound:u16be nullable:u8, names len:u16be bytes
//! 5  rows    one or more rows, each 01 and its values
//! 6  end     00: a table's rows, the tables, the blobs
//! 7  blob    01 id[32] length:u64be refs:u64be
//! 8  data    a piece of the blob before it, 256 KiB but the last
//! 9  index   entries id[32] offset:u64, 4,096 a frame but the last
//! 10 trailer frames:u64 tables:u64 rows:u64 blobs:u64
//!            blob_bytes:u64 index_at:u64 sha256[32]
//! ```
//!
//! Frames come in this order, numbered from 0 by `index`: the header;
//! the source in pieces; the ledger rows ascending; for each table in
//! bytewise name order its table frame, its rows in primary key order
//! and an end; an end; for each blob in id order its blob frame and its
//! data; an end; the index; the trailer. Integers are little endian but
//! for the table, rows, end and blob bodies, which are the state
//! digest's own bytes (`digest`): the state digest is SHA-256 over its
//! tag, the version and schema digest, then those bodies in order. A
//! value is `00` for null or `01` and its typed bytes. An index entry
//! gives the offset of its blob's frame from the stream's start, so a
//! reader of a file finds a blob by binary search. The trailer's
//! counts are the frames before it, the tables, rows, blobs and blob
//! bytes, and where the index begins (the trailer's own offset with no
//! blobs); its SHA-256 is of every byte before it. Nothing follows.
//!
//! The link is unkeyed, like every checksum here (DESIGN.md §4): it
//! finds a damaged, dropped, repeated, reordered or truncated frame,
//! not a forger.

use crate::backup::{arr16, head_bytes, link_of, u32_at, u64_at};
use crate::digest::{self, Canon, STATE_TAG};
use crate::error::Error;
use crate::types::{Type, Value, TABLE_COLUMNS};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use td_primitives::sha::{Digest, Sha256};

pub const MAGIC: &[u8; 8] = b"TDDBEXP1";
pub const FORMAT: u32 = 1;
/// A frame's head: kind, zeros, length, index.
pub const HEAD: usize = 16;
pub const LINK: usize = 16;
/// The largest body: a rows frame holds whole rows, at most this.
pub const BODY_MAX: usize = 256 << 10;
/// A blob's bytes a data frame carries, but the last.
pub const DATA_MAX: usize = BODY_MAX;
/// An index entry: a blob's id and its frame's offset.
pub const ENTRY: usize = 40;
/// Entries an index frame holds, but the last.
pub const INDEX_ENTRIES: usize = 4096;
pub const HEADER_LEN: usize = 140;
pub const TRAILER_LEN: usize = 80;
/// A blob frame's body.
pub const BLOB_LEN: usize = 49;
/// The end frame's body.
pub const END: &[u8] = &[0];
/// Bytes a name takes at most: the schema's (DESIGN.md §13).
pub const NAME_MAX: usize = 64;
/// A schema source's bytes at most (DESIGN.md §18).
pub const SOURCE_MAX: usize = 1 << 20;

pub const KIND_HEADER: u8 = 1;
pub const KIND_SOURCE: u8 = 2;
pub const KIND_LEDGER: u8 = 3;
pub const KIND_TABLE: u8 = 4;
pub const KIND_ROWS: u8 = 5;
pub const KIND_END: u8 = 6;
pub const KIND_BLOB: u8 = 7;
pub const KIND_DATA: u8 = 8;
pub const KIND_INDEX: u8 = 9;
pub const KIND_TRAILER: u8 = 10;
pub const KIND_FORMATS: u8 = 11;

/// What an index frame's references are hashed under.
const REFS_TAG: &[u8] = b"td-db export reference\n";

/// A blob id's term in the reference sums: odd, so that no count
/// short of 2^128 of it sums to nothing.
fn ref_term(id: &[u8]) -> u128 {
    let mut h = Sha256::new();
    h.update(REFS_TAG);
    h.update(id);
    let d = h.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(d.get(..16).unwrap_or(&[0; 16]));
    u128::from_le_bytes(b) | 1
}

/// What a stream's header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub commit_seq: u64,
    pub now_ms: i64,
    /// The schema's version, 0 for a store without one.
    pub version: u64,
    /// The schema source's SHA-256, zeros without one.
    pub digest: [u8; 32],
    /// The state digest of the snapshot (DESIGN.md §17).
    pub state: [u8; 32],
    pub source_len: u32,
    pub ledger_rows: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        let parts: [(usize, &[u8]); 11] = [
            (0, MAGIC),
            (8, &FORMAT.to_le_bytes()),
            (12, &self.store_id),
            (28, &self.store_epoch),
            (44, &self.commit_seq.to_le_bytes()),
            (52, &self.now_ms.to_le_bytes()),
            (60, &self.version.to_le_bytes()),
            (68, &self.digest),
            (100, &self.state),
            (132, &self.source_len.to_le_bytes()),
            (136, &self.ledger_rows.to_le_bytes()),
        ];
        for (at, p) in parts {
            if let Some(d) = b.get_mut(at..at + p.len()) {
                d.copy_from_slice(p);
            }
        }
        b
    }

    fn decode(b: &[u8]) -> Option<Self> {
        if b.len() != HEADER_LEN || b.get(..8) != Some(&MAGIC[..]) || u32_at(b, 8) != FORMAT {
            return None;
        }
        Some(Self {
            store_id: arr16(b, 12),
            store_epoch: arr16(b, 28),
            commit_seq: u64_at(b, 44),
            now_ms: i64::from_le_bytes(u64_at(b, 52).to_le_bytes()),
            version: u64_at(b, 60),
            digest: arr32(b, 68),
            state: arr32(b, 100),
            source_len: u32_at(b, 132),
            ledger_rows: u32_at(b, 136),
        })
    }
}

fn arr32(b: &[u8], at: usize) -> [u8; 32] {
    let mut x = [0u8; 32];
    if let Some(s) = at.checked_add(32).and_then(|end| b.get(at..end)) {
        x.copy_from_slice(s);
    }
    x
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        b.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// What the trailer counts, beside the frames before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub tables: u64,
    pub rows: u64,
    pub blobs: u64,
    pub blob_bytes: u64,
    /// The offset of the index's first frame, or the trailer's when
    /// there are no blobs.
    pub index_at: u64,
}

/// A blob frame's body.
pub fn blob_body(id: &[u8; 32], length: u64, refs: u64) -> [u8; BLOB_LEN] {
    let mut b = [0u8; BLOB_LEN];
    put(&mut b, 0, &[1]);
    put(&mut b, 1, id);
    put(&mut b, 33, &length.to_be_bytes());
    put(&mut b, 41, &refs.to_be_bytes());
    b
}

/// Copy `p` into `b` at `at`, within it.
fn put(b: &mut [u8], at: usize, p: &[u8]) {
    if let Some(d) = b.get_mut(at..at.saturating_add(p.len())) {
        d.copy_from_slice(p);
    }
}

/// The bytes a blob of `length` takes in the stream: its blob frame
/// and its data frames.
pub fn blob_frames_len(length: u64) -> u64 {
    let frame = (HEAD + LINK) as u64;
    let data = length.div_ceil(DATA_MAX as u64);
    (frame + BLOB_LEN as u64)
        .saturating_add(length)
        .saturating_add(data.saturating_mul(frame))
}

/// An index entry.
pub fn index_entry(id: &[u8; 32], offset: u64) -> [u8; ENTRY] {
    let mut e = [0u8; ENTRY];
    put(&mut e, 0, id);
    put(&mut e, 32, &offset.to_le_bytes());
    e
}

/// Where entry `k` of the index starting at `index_at` lies.
fn entry_at(index_at: u64, k: u64) -> Option<u64> {
    let per = INDEX_ENTRIES as u64;
    let frame = (HEAD + INDEX_ENTRIES * ENTRY + LINK) as u64;
    index_at
        .checked_add((k / per).checked_mul(frame)?)?
        .checked_add(HEAD as u64)?
        .checked_add((k % per) * ENTRY as u64)
}

/// A stream being written, a frame at a time, to `sink`.
pub struct Writer<'s> {
    sink: &'s mut dyn FnMut(&[u8]) -> Result<(), Error>,
    link: [u8; 16],
    frames: u64,
    offset: u64,
    all: Sha256,
}

impl<'s> Writer<'s> {
    pub fn new(sink: &'s mut dyn FnMut(&[u8]) -> Result<(), Error>) -> Self {
        Self {
            sink,
            link: [0; 16],
            frames: 0,
            offset: 0,
            all: Sha256::new(),
        }
    }

    /// Write one frame of `kind` holding `body`.
    pub fn frame(&mut self, kind: u8, body: &[u8]) -> Result<(), Error> {
        if body.len() > BODY_MAX {
            return Err(Error::Invalid("an export frame past 256 KiB"));
        }
        let h = head_bytes(kind, body.len(), self.frames)?;
        let mut l = Sha256::new();
        l.update(&self.link);
        l.update(&h);
        l.update(body);
        self.link = link_of(l);
        let link = self.link;
        for piece in [&h[..], body, &link[..]] {
            if kind != KIND_TRAILER {
                self.all.update(piece);
            }
            (self.sink)(piece)?;
        }
        self.frames += 1;
        self.offset += (HEAD + body.len() + LINK) as u64;
        Ok(())
    }

    /// Bytes written so far: where the next frame begins.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Write the trailer: `c` and the SHA-256 of every byte before it,
    /// which it returns.
    pub fn trailer(&mut self, c: &Counts) -> Result<[u8; 32], Error> {
        let sha = std::mem::replace(&mut self.all, Sha256::new()).finalize();
        let mut b = [0u8; TRAILER_LEN];
        let fields = [
            self.frames,
            c.tables,
            c.rows,
            c.blobs,
            c.blob_bytes,
            c.index_at,
        ];
        for (i, v) in fields.iter().enumerate() {
            put(&mut b, 8 * i, &v.to_le_bytes());
        }
        put(&mut b, 48, &sha);
        self.frame(KIND_TRAILER, &b)?;
        Ok(sha)
    }
}

/// Why a stream was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportError {
    /// The source failed to read.
    Read(std::io::ErrorKind),
    /// It ended before its trailer, or inside a frame.
    Truncated,
    /// A frame's bytes do not chain from the one before, or it is not
    /// numbered where it lies.
    Chain(u64),
    /// A frame that is not where it may be, or does not decode, or a
    /// count, digest or SHA-256 the stream does not give.
    Malformed(&'static str),
    /// Bytes after the trailer.
    Trailing,
    /// The reader's caller refused an item.
    Refused(Error),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExportError::Read(k) => write!(f, "reading the export: {k}"),
            ExportError::Truncated => f.write_str("the export ends before its trailer"),
            ExportError::Chain(i) => write!(f, "frame {i} does not chain from the one before"),
            ExportError::Malformed(m) => write!(f, "a malformed export: {m}"),
            ExportError::Trailing => f.write_str("bytes after the export's trailer"),
            ExportError::Refused(e) => write!(f, "{e}"),
        }
    }
}

/// A column of a table frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Col<'b> {
    pub name: &'b str,
    pub ty: Type,
    pub nullable: bool,
}

const NO_COL: Col<'static> = Col {
    name: "",
    ty: Type::Bool,
    nullable: false,
};

/// A table frame: the table's name and its live columns.
#[derive(Clone, Copy, Debug)]
pub struct Table<'b> {
    pub name: &'b str,
    /// The frame's body as it came.
    pub raw: &'b [u8],
    cols: [Col<'b>; TABLE_COLUMNS],
    n: usize,
}

/// A formats frame: the table's row format and the format each of its
/// columns, in its table frame's order, was added in.
#[derive(Clone, Copy, Debug)]
pub struct Formats<'b> {
    pub format: u16,
    since: &'b [u8],
}

impl Formats<'_> {
    /// Column `i`'s format.
    pub fn since(&self, i: usize) -> Option<u16> {
        be16(self.since, i.checked_mul(2)?)
    }

    pub fn len(&self) -> usize {
        self.since.len() / 2
    }

    pub fn is_empty(&self) -> bool {
        self.since.is_empty()
    }

    /// Parse a formats frame's body for a table of `n` columns: each
    /// column's format at most the table's and at least the one before.
    pub fn parse(b: &[u8], n: usize) -> Option<Formats<'_>> {
        let format = be16(b, 0)?;
        let since = b.get(2..)?;
        if since.len() != n.checked_mul(2)? {
            return None;
        }
        let mut last = 0;
        for i in 0..n {
            let s = be16(since, 2 * i)?;
            if s > format || s < last {
                return None;
            }
            last = s;
        }
        Some(Formats { format, since })
    }
}

impl<'b> Table<'b> {
    pub fn columns(&self) -> &[Col<'b>] {
        self.cols.get(..self.n).unwrap_or_default()
    }

    /// Parse a table frame's body: one or more columns, names of 1 to
    /// 64 bytes, a column's unique, types within their limits.
    pub fn parse(b: &'b [u8]) -> Option<Self> {
        if b.first() != Some(&1) {
            return None;
        }
        let mut at = 1;
        let name = name_at(b, &mut at)?;
        let n = usize::from(be16(b, at)?);
        at += 2;
        if n == 0 || n > TABLE_COLUMNS {
            return None;
        }
        let mut t = Table {
            name,
            raw: b,
            cols: [NO_COL; TABLE_COLUMNS],
            n,
        };
        for i in 0..n {
            let cname = name_at(b, &mut at)?;
            let code = *b.get(at)?;
            let bound = be16(b, at + 1)?;
            let nullable = match b.get(at + 3)? {
                0 => false,
                1 => true,
                _ => return None,
            };
            at += 4;
            let ty = digest::type_of(code, bound)?;
            if t.columns().iter().take(i).any(|c| c.name == cname) {
                return None;
            }
            *t.cols.get_mut(i)? = Col {
                name: cname,
                ty,
                nullable,
            };
        }
        (at == b.len()).then_some(t)
    }
}

fn name_at<'b>(b: &'b [u8], at: &mut usize) -> Option<&'b str> {
    let n = usize::from(be16(b, *at)?);
    if n == 0 || n > NAME_MAX {
        return None;
    }
    let s = std::str::from_utf8(b.get(*at + 2..*at + 2 + n)?).ok()?;
    *at += 2 + n;
    Some(s)
}

/// One thing a stream holds, in order, each handed over once its frame
/// has been read whole and checked against the chain.
#[derive(Clone, Copy, Debug)]
pub enum Item<'b> {
    Header(&'b Header),
    /// A piece of the schema source.
    Source(&'b [u8]),
    /// A ledger row: its key, `version:u64` big endian, and value.
    Ledger(&'b [u8], &'b [u8]),
    Table(&'b Table<'b>),
    /// The last table's row formats.
    Formats(&'b Formats<'b>),
    /// A row of the last table, a value a column.
    Row(&'b [Value<'b>]),
    /// The last table's rows ended.
    TableEnd,
    /// A blob, its frame at `offset`; its bytes follow as `Data`.
    Blob {
        id: &'b [u8; 32],
        length: u64,
        refs: u64,
        offset: u64,
    },
    Data(&'b [u8]),
}

/// What a whole stream held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Summary {
    pub header: Header,
    /// Frames, the trailer included.
    pub frames: u64,
    pub counts: Counts,
    pub sha256: [u8; 32],
    /// The stream's length in bytes.
    pub bytes: u64,
}

/// Where a reader stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Header,
    Source,
    Ledger,
    Tables,
    Formats,
    Rows,
    Blobs,
    /// A blob's bytes, this many left.
    Data(u64),
    Index,
}

fn read_exact<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<(), ExportError> {
    let mut at = 0;
    while at < buf.len() {
        let dst = buf.get_mut(at..).ok_or(ExportError::Truncated)?;
        match r.read(dst) {
            Ok(0) => return Err(ExportError::Truncated),
            Ok(n) => at += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(ExportError::Read(e.kind())),
        }
    }
    Ok(())
}

/// The id-and-offset pairs of the blobs, hashed as the blob frames give
/// them and again as the index does: equal when the index is theirs.
fn pair(h: &mut Sha256, id: &[u8], offset: u64) {
    h.update(id);
    h.update(&offset.to_le_bytes());
}

/// Read a whole stream from `r`, every frame checked in order before
/// anything of it is handed to `f`; the stream's summary once its
/// trailer checked and nothing follows it. `buf` holds a frame's body:
/// at least [`BODY_MAX`] bytes. Beside the chain it checks the order
/// and shape of every frame, the source's length and SHA-256 against
/// the header, ledger keys ascending, table names ascending, each row
/// decoding as its table's columns declare, blob ids ascending and each
/// blob's bytes hashing to its id in the canonical split, the index
/// naming each blob's frame, the trailer's counts and SHA-256, and the
/// state digest of the content against the header's. A refusal by `f`
/// ends it as [`ExportError::Refused`].
pub fn read<R: Read>(
    mut r: R,
    buf: &mut [u8],
    f: &mut dyn FnMut(Item<'_>) -> Result<(), Error>,
) -> Result<Summary, ExportError> {
    let bad = ExportError::Malformed;
    if buf.len() < BODY_MAX {
        return Err(bad("a reader's buffer under a frame"));
    }
    let mut link = [0u8; LINK];
    let mut index = 0u64;
    let mut offset = 0u64;
    let mut all = Sha256::new();
    let mut phase = Phase::Header;
    let mut header: Option<Header> = None;
    let mut canon: Option<Canon> = None;
    let mut source = (0u64, Sha256::new());
    let mut ledger = (0u32, None::<u64>);
    let mut last_table = ([0u8; NAME_MAX], 0usize, false);
    let mut types = [(Type::Bool, false); TABLE_COLUMNS];
    let mut ncols = 0usize;
    let mut c = Counts::default();
    let mut last_blob: Option<[u8; 32]> = None;
    let mut blob = ([0u8; 32], Sha256::new());
    let mut by_blobs = Sha256::new();
    let mut by_index = Sha256::new();
    let mut indexed = 0u64;
    // The last rows frame's length in this table, for the packing rule.
    let mut packed: Option<usize> = None;
    // Blob references: the rows' and the blob heads', as sums of terms.
    let (mut named, mut counted) = (0u128, 0u128);
    loop {
        let mut head = [0u8; HEAD];
        read_exact(&mut r, &mut head)?;
        let [kind, ..] = head;
        let len = u32_at(&head, 4) as usize;
        if head.get(1..4) != Some(&[0, 0, 0][..]) || u64_at(&head, 8) != index {
            return Err(ExportError::Chain(index));
        }
        if len > BODY_MAX {
            return Err(bad("a frame past 256 KiB"));
        }
        let body = buf.get_mut(..len).ok_or(bad("a frame's length"))?;
        read_exact(&mut r, body)?;
        let mut got = [0u8; LINK];
        read_exact(&mut r, &mut got)?;
        let mut h = Sha256::new();
        h.update(&link);
        h.update(&head);
        h.update(body);
        let want = link_of(h);
        if got != want {
            return Err(ExportError::Chain(index));
        }
        link = want;
        let at = offset;
        offset += (HEAD + len + LINK) as u64;
        let body: &[u8] = body;
        if kind == KIND_TRAILER {
            if phase != Phase::Index {
                return Err(bad("a trailer out of its place"));
            }
            let (Some(header), Some(canon)) = (header, canon.take()) else {
                return Err(bad("a trailer before the header"));
            };
            if indexed == 0 {
                c.index_at = at;
            }
            let sha = all.finalize();
            if len != TRAILER_LEN || u64_at(body, 0) != index {
                return Err(bad("a trailer of another shape"));
            }
            let counts = Counts {
                tables: u64_at(body, 8),
                rows: u64_at(body, 16),
                blobs: u64_at(body, 24),
                blob_bytes: u64_at(body, 32),
                index_at: u64_at(body, 40),
            };
            if counts != c || arr32(body, 48) != sha {
                return Err(bad("a trailer whose counts or SHA-256 differ"));
            }
            if indexed != c.blobs || by_blobs.finalize() != by_index.finalize() {
                return Err(bad("an index other than the blobs'"));
            }
            if canon.finish() != header.state {
                return Err(bad("a state digest other than the header's"));
            }
            let mut more = [0u8; 1];
            return match r.read(&mut more) {
                Ok(0) => Ok(Summary {
                    header,
                    frames: index + 1,
                    counts: c,
                    sha256: sha,
                    bytes: offset,
                }),
                Ok(_) => Err(ExportError::Trailing),
                Err(e) => Err(ExportError::Read(e.kind())),
            };
        }
        all.update(&head);
        all.update(body);
        all.update(&got);
        let refused = ExportError::Refused;
        match (phase, kind) {
            (Phase::Header, KIND_HEADER) => {
                let hd = Header::decode(body).ok_or(bad("a header of another format"))?;
                if (hd.version == 0) != (hd.source_len == 0)
                    || (hd.version == 0 && (hd.digest != [0; 32] || hd.ledger_rows != 0))
                {
                    return Err(bad("a header whose schema is not one"));
                }
                if hd.source_len as usize > SOURCE_MAX {
                    return Err(bad("a schema source past 1 MiB"));
                }
                let mut cn = Canon::new(STATE_TAG);
                cn.u64(hd.version);
                cn.bytes(&hd.digest);
                canon = Some(cn);
                header = Some(hd);
                f(Item::Header(&hd)).map_err(refused)?;
                phase = after_source(&hd);
            }
            (Phase::Source, KIND_SOURCE) => {
                let hd = header.ok_or(bad("a source before the header"))?;
                // Each piece a whole body but the last, as the writer
                // splits it.
                let left = u64::from(hd.source_len).saturating_sub(source.0);
                if len as u64 != left.min(BODY_MAX as u64) {
                    return Err(bad("a source of another split"));
                }
                source.0 += len as u64;
                source.1.update(body);
                f(Item::Source(body)).map_err(refused)?;
                if source.0 == u64::from(hd.source_len) {
                    let sha = std::mem::replace(&mut source.1, Sha256::new()).finalize();
                    if sha != hd.digest {
                        return Err(bad("a source other than the header's digest"));
                    }
                    phase = if hd.ledger_rows > 0 {
                        Phase::Ledger
                    } else {
                        Phase::Tables
                    };
                }
            }
            (Phase::Ledger, KIND_LEDGER) => {
                let hd = header.ok_or(bad("a ledger before the header"))?;
                let key = be64(body, 0).ok_or(bad("a ledger row without its key"))?;
                if ledger.1.is_some_and(|k| k >= key) {
                    return Err(bad("ledger rows out of order"));
                }
                ledger = (ledger.0 + 1, Some(key));
                let (k, v) = body.split_at(8);
                f(Item::Ledger(k, v)).map_err(refused)?;
                if ledger.0 == hd.ledger_rows {
                    phase = Phase::Tables;
                }
            }
            (Phase::Tables, KIND_TABLE) => {
                if header.is_some_and(|h| h.version == 0) {
                    return Err(bad("a table of a store without a schema"));
                }
                let t = Table::parse(body).ok_or(bad("a table frame that does not decode"))?;
                let name = t.name.as_bytes();
                let (prev, plen, any) = &last_table;
                if *any && name <= prev.get(..*plen).unwrap_or_default() {
                    return Err(bad("tables out of name order"));
                }
                let mut p = [0u8; NAME_MAX];
                p.get_mut(..name.len())
                    .ok_or(bad("a table's name"))?
                    .copy_from_slice(name);
                last_table = (p, name.len(), true);
                ncols = t.columns().len();
                for (d, col) in types.iter_mut().zip(t.columns()) {
                    *d = (col.ty, col.nullable);
                }
                if let Some(cn) = canon.as_mut() {
                    cn.bytes(body);
                }
                c.tables += 1;
                f(Item::Table(&t)).map_err(refused)?;
                packed = None;
                phase = Phase::Formats;
            }
            (Phase::Formats, KIND_FORMATS) => {
                let fm =
                    Formats::parse(body, ncols).ok_or(bad("a formats frame of another shape"))?;
                f(Item::Formats(&fm)).map_err(refused)?;
                phase = Phase::Rows;
            }
            (Phase::Rows, KIND_ROWS) => {
                if body.is_empty() {
                    return Err(bad("a rows frame of no row"));
                }
                let mut at = 0usize;
                while at < body.len() {
                    let start = at;
                    if body.get(at) != Some(&1) {
                        return Err(bad("a row without its marker"));
                    }
                    at += 1;
                    let mut vals = [Value::Null; TABLE_COLUMNS];
                    for (v, &(ty, nullable)) in vals.iter_mut().zip(types.iter()).take(ncols) {
                        let rest = body.get(at..).ok_or(bad("a row's value"))?;
                        let (x, n) = digest::decode_value(ty, nullable, rest)
                            .map_err(|_| bad("a row's value that does not decode"))?;
                        if let Value::Blob(id) = x {
                            named = named.wrapping_add(ref_term(id));
                        }
                        *v = x;
                        at += n;
                    }
                    // The writer starts a frame only when the row would
                    // not fit the one before.
                    if start == 0 && packed.is_some_and(|p| p + at <= BODY_MAX) {
                        return Err(bad("rows not packed as a writer packs them"));
                    }
                    c.rows += 1;
                    f(Item::Row(vals.get(..ncols).unwrap_or_default())).map_err(refused)?;
                }
                packed = Some(len);
                if let Some(cn) = canon.as_mut() {
                    cn.bytes(body);
                }
            }
            (Phase::Rows | Phase::Tables | Phase::Blobs, KIND_END) => {
                if body != END {
                    return Err(bad("an end frame of another body"));
                }
                if let Some(cn) = canon.as_mut() {
                    cn.bytes(body);
                }
                phase = match phase {
                    Phase::Rows => {
                        f(Item::TableEnd).map_err(refused)?;
                        Phase::Tables
                    }
                    Phase::Tables => Phase::Blobs,
                    _ => {
                        if named != counted {
                            return Err(bad("blob references other than the rows'"));
                        }
                        Phase::Index
                    }
                };
            }
            (Phase::Blobs, KIND_BLOB) => {
                if len != BLOB_LEN || body.first() != Some(&1) {
                    return Err(bad("a blob frame of another shape"));
                }
                let id = arr32(body, 1);
                let length = be64(body, 33).ok_or(bad("a blob frame"))?;
                let refs = be64(body, 41).ok_or(bad("a blob frame"))?;
                if last_blob.is_some_and(|l| l >= id) {
                    return Err(bad("blobs out of id order"));
                }
                if refs == 0 {
                    return Err(bad("a blob no row names"));
                }
                counted = counted.wrapping_add(ref_term(&id).wrapping_mul(u128::from(refs)));
                last_blob = Some(id);
                pair(&mut by_blobs, &id, at);
                if let Some(cn) = canon.as_mut() {
                    cn.bytes(body);
                }
                c.blobs += 1;
                c.blob_bytes = c.blob_bytes.saturating_add(length);
                blob = (id, Sha256::new());
                f(Item::Blob {
                    id: &id,
                    length,
                    refs,
                    offset: at,
                })
                .map_err(refused)?;
                phase = if length == 0 {
                    blob_whole(&mut blob)?;
                    Phase::Blobs
                } else {
                    Phase::Data(length)
                };
            }
            (Phase::Data(left), KIND_DATA) => {
                let want = left.min(DATA_MAX as u64);
                if len as u64 != want {
                    return Err(bad("a blob's data in another split"));
                }
                blob.1.update(body);
                f(Item::Data(body)).map_err(refused)?;
                let left = left - want;
                phase = if left == 0 {
                    blob_whole(&mut blob)?;
                    Phase::Blobs
                } else {
                    Phase::Data(left)
                };
            }
            (Phase::Index, KIND_INDEX) => {
                let n = (len / ENTRY) as u64;
                if !len.is_multiple_of(ENTRY)
                    || n == 0
                    || n > INDEX_ENTRIES as u64
                    || indexed + n > c.blobs
                    || (n != INDEX_ENTRIES as u64 && indexed + n != c.blobs)
                {
                    return Err(bad("an index frame of another shape"));
                }
                if indexed == 0 {
                    c.index_at = at;
                }
                for e in body.as_chunks::<ENTRY>().0 {
                    pair(
                        &mut by_index,
                        e.get(..32).unwrap_or_default(),
                        u64_at(e, 32),
                    );
                }
                indexed += n;
            }
            _ => return Err(bad("a frame out of its place")),
        }
        index += 1;
    }
}

/// The phase after the header: the source, the ledger or the tables.
fn after_source(h: &Header) -> Phase {
    if h.source_len > 0 {
        Phase::Source
    } else if h.ledger_rows > 0 {
        Phase::Ledger
    } else {
        Phase::Tables
    }
}

/// A blob's bytes are whole: they must hash to its id.
fn blob_whole(b: &mut ([u8; 32], Sha256)) -> Result<(), ExportError> {
    let sha = std::mem::replace(&mut b.1, Sha256::new()).finalize();
    if sha != b.0 {
        return Err(ExportError::Malformed(
            "a blob whose bytes are not its id's",
        ));
    }
    Ok(())
}

fn read_at(file: &File, buf: &mut [u8], at: u64) -> Result<(), ExportError> {
    file.read_exact_at(buf, at).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => ExportError::Truncated,
        k => ExportError::Read(k),
    })
}

/// Where the frame of blob `id` lies in the stream in `file`, whose
/// summary `s` a whole [`read`] gave: a binary search of its index.
pub fn find_blob(file: &File, s: &Summary, id: &[u8; 32]) -> Result<Option<u64>, ExportError> {
    let (mut lo, mut hi) = (0u64, s.counts.blobs);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let at = entry_at(s.counts.index_at, mid).ok_or(ExportError::Malformed("an index"))?;
        let mut e = [0u8; ENTRY];
        read_at(file, &mut e, at)?;
        match e.get(..32).unwrap_or_default().cmp(&id[..]) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(Some(u64_at(&e, 32))),
        }
    }
    Ok(None)
}

/// Read one frame of `kind` at `at` in `file` into `buf`, checked
/// against the link before it and numbered `index` when given; its
/// body's length and index.
fn frame_at(
    file: &File,
    at: u64,
    kind: u8,
    index: Option<u64>,
    buf: &mut [u8],
) -> Result<(usize, u64), ExportError> {
    let bad = ExportError::Malformed;
    let mut prev = [0u8; LINK];
    let before = at.checked_sub(LINK as u64).ok_or(bad("a frame's offset"))?;
    read_at(file, &mut prev, before)?;
    let mut head = [0u8; HEAD];
    read_at(file, &mut head, at)?;
    let len = u32_at(&head, 4) as usize;
    let i = u64_at(&head, 8);
    if head.first() != Some(&kind) || head.get(1..4) != Some(&[0, 0, 0][..]) || len > BODY_MAX {
        return Err(bad("a blob's frame of another kind"));
    }
    if index.is_some_and(|n| n != i) {
        return Err(ExportError::Chain(i));
    }
    let body = buf.get_mut(..len).ok_or(bad("a frame's length"))?;
    let past = |n: usize| at.checked_add(n as u64).ok_or(bad("a frame's offset"));
    read_at(file, body, past(HEAD)?)?;
    let mut got = [0u8; LINK];
    read_at(file, &mut got, past(HEAD + len)?)?;
    let mut h = Sha256::new();
    h.update(&prev);
    h.update(&head);
    h.update(body);
    if link_of(h) != got {
        return Err(ExportError::Chain(i));
    }
    Ok((len, i))
}

/// What [`read_blob`] hands over: the blob's id and length, then its
/// bytes a piece at a time.
#[derive(Clone, Copy, Debug)]
pub enum Piece<'b> {
    Head { id: &'b [u8; 32], length: u64 },
    Data(&'b [u8]),
}

/// Read the blob whose frame lies at `offset` in `file`: its frame and
/// each data frame checked against the link before it, consecutive, in
/// the canonical split, its id and length then each piece of its bytes
/// handed to `f`, and the whole hashed to its id. `buf` holds a
/// frame's body, at least [`BODY_MAX`]. Its id and length.
pub fn read_blob(
    file: &File,
    offset: u64,
    buf: &mut [u8],
    f: &mut dyn FnMut(Piece<'_>) -> Result<(), Error>,
) -> Result<([u8; 32], u64), ExportError> {
    let bad = ExportError::Malformed;
    let (len, mut index) = frame_at(file, offset, KIND_BLOB, None, buf)?;
    let body = buf.get(..len).unwrap_or_default();
    if len != BLOB_LEN || body.first() != Some(&1) {
        return Err(bad("a blob frame of another shape"));
    }
    let id = arr32(body, 1);
    let length = be64(body, 33).ok_or(bad("a blob frame"))?;
    f(Piece::Head { id: &id, length }).map_err(ExportError::Refused)?;
    let mut at = offset
        .checked_add((HEAD + BLOB_LEN + LINK) as u64)
        .ok_or(bad("a blob frame's offset"))?;
    let mut left = length;
    let mut sha = Sha256::new();
    while left > 0 {
        index = index
            .checked_add(1)
            .ok_or(bad("a frame index past its range"))?;
        let (n, _) = frame_at(file, at, KIND_DATA, Some(index), buf)?;
        if n as u64 != left.min(DATA_MAX as u64) {
            return Err(bad("a blob's data in another split"));
        }
        let piece = buf.get(..n).unwrap_or_default();
        sha.update(piece);
        f(Piece::Data(piece)).map_err(ExportError::Refused)?;
        left -= n as u64;
        at = at
            .checked_add((HEAD + n + LINK) as u64)
            .ok_or(bad("a blob frame's offset"))?;
    }
    if sha.finalize() != id {
        return Err(bad("a blob whose bytes are not its id's"));
    }
    Ok((id, length))
}
