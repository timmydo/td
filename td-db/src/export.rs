//! Logical export (DESIGN.md §17): a store's logical state at one
//! snapshot as a canonical stream of chained frames, read back by
//! `verify-export` and `import`. This module holds the framing, the
//! [`Encoder`] every writer of a stream feeds (the server's executor,
//! which knows the schema, and converters from other stores), the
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

/// Where an [`Encoder`] stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Ledger,
    Tables,
    Rows,
    Blobs,
    Index,
}

/// What a whole encoded stream held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encoded {
    /// Frames, the trailer included, and bytes.
    pub frames: u64,
    pub bytes: u64,
    pub counts: Counts,
    pub sha256: [u8; 32],
}

/// [`Encoder::blobs_end`]'s refusal of a stream whose content is not
/// the state its header names: the one refusal that says the feeder's
/// two passes disagree, not that its input was malformed.
pub const STATE_MISMATCH: &str = "an export's content is not the state its header names";

/// The writer's side of the stream's content (DESIGN.md §17), over a
/// [`Writer`]: the frames in their order, the rows packed into frames
/// as [`read`] requires, blob data split at [`DATA_MAX`], the index's
/// offsets placed from the blobs' lengths, and the state digest
/// recomputed from what it writes and held to the header's. Whoever
/// knows the state feeds it: the server's executor from a snapshot,
/// a converter from another store.
///
/// It refuses, before writing it, everything [`read`] refuses that one
/// call can show: a header whose schema is not one or whose source is
/// not the one given, ledger rows other than the header's count or out
/// of key order, a table frame or formats frame that does not decode,
/// tables out of name order, a row that does not decode as its table's
/// columns, blobs out of id order or named by no row, data in another
/// split or not hashing to its blob's id. What only the whole stream
/// shows it refuses at the first call that can: blob references other
/// than the rows' and a state other than the header's at
/// [`Encoder::blobs_end`], before the blobs' end frame; an index other
/// than the blobs' at [`Encoder::finish`], before the trailer. A
/// refusal leaves the stream unfinished; its bytes are not an export.
/// `body` is the frame scratch, at least [`BODY_MAX`] bytes; nothing
/// else is held.
pub struct Encoder<'s, 'b> {
    w: Writer<'s>,
    check: Canon,
    state: [u8; 32],
    body: &'b mut [u8],
    used: usize,
    counts: Counts,
    stage: Stage,
    /// Whether the store has a schema (a version), so tables.
    schema: bool,
    /// Ledger rows still owed, and the last one's key.
    ledger_left: u32,
    last_key: Option<u64>,
    /// The last table's name, for their order, and its column types,
    /// which its rows decode as.
    last_table: ([u8; NAME_MAX], usize, bool),
    types: [(Type, bool); TABLE_COLUMNS],
    ncols: usize,
    /// The current blob: its id, its bytes still owed, their hash, and
    /// whether its scratch is lent by [`Encoder::piece`].
    blob: [u8; 32],
    left: u64,
    blob_sha: Sha256,
    lent: bool,
    last_blob: Option<[u8; 32]>,
    /// Blob references, the rows' and the blob heads', as sums of terms.
    named: u128,
    counted: u128,
    /// The blobs' id-and-offset pairs as their frames lie and as the
    /// index gives them.
    by_blobs: Sha256,
    by_index: Sha256,
    /// Where the next blob's frame lies, as the index places it, and
    /// where the blobs' end frame lies, which the last blob's length
    /// must place it at.
    next_blob: u64,
    blobs_end: u64,
    indexed: u64,
}

impl<'s, 'b> Encoder<'s, 'b> {
    /// Begin the stream: its header and the schema `source` in pieces.
    /// `header`'s source length and digest must be `source`'s, and a
    /// store without a schema (version 0) has no source and no ledger.
    pub fn new(
        sink: &'s mut dyn FnMut(&[u8]) -> Result<(), Error>,
        body: &'b mut [u8],
        header: &Header,
        source: &[u8],
    ) -> Result<Self, Error> {
        if body.len() < BODY_MAX {
            return Err(Error::Invalid("an export's scratch under a frame"));
        }
        if usize::try_from(header.source_len).ok() != Some(source.len()) {
            return Err(Error::Invalid("a header whose source is not the one given"));
        }
        if source.len() > SOURCE_MAX {
            return Err(Error::Invalid("a schema source past 1 MiB"));
        }
        let schema = header.version != 0;
        if schema == source.is_empty()
            || (!schema && (header.digest != [0; 32] || header.ledger_rows != 0))
        {
            return Err(Error::Invalid("a header whose schema is not one"));
        }
        if schema {
            let mut h = Sha256::new();
            h.update(source);
            if h.finalize() != header.digest {
                return Err(Error::Invalid("a source other than the header's digest"));
            }
        }
        let mut check = Canon::new(STATE_TAG);
        check.u64(header.version);
        check.bytes(&header.digest);
        let mut w = Writer::new(sink);
        w.frame(KIND_HEADER, &header.encode())?;
        for piece in source.chunks(BODY_MAX) {
            w.frame(KIND_SOURCE, piece)?;
        }
        Ok(Self {
            w,
            check,
            state: header.state,
            body,
            used: 0,
            counts: Counts::default(),
            stage: if header.ledger_rows > 0 {
                Stage::Ledger
            } else {
                Stage::Tables
            },
            schema,
            ledger_left: header.ledger_rows,
            last_key: None,
            last_table: ([0; NAME_MAX], 0, false),
            types: [(Type::Bool, false); TABLE_COLUMNS],
            ncols: 0,
            blob: [0; 32],
            left: 0,
            blob_sha: Sha256::new(),
            lent: false,
            last_blob: None,
            named: 0,
            counted: 0,
            by_blobs: Sha256::new(),
            by_index: Sha256::new(),
            next_blob: 0,
            blobs_end: 0,
            indexed: 0,
        })
    }

    fn order(&self, want: Stage) -> Result<(), Error> {
        if self.stage == want {
            Ok(())
        } else {
            Err(Error::Invalid("an export's frame out of its place"))
        }
    }

    /// A ledger row: its key, `version:u64` big endian, and its value;
    /// as many as the header says, keys ascending.
    pub fn ledger(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.order(Stage::Ledger)?;
        let k = match <[u8; 8]>::try_from(key) {
            Ok(k) => u64::from_be_bytes(k),
            Err(_) => return Err(Error::Invalid("a ledger key other than a version")),
        };
        if self.last_key.is_some_and(|last| last >= k) {
            return Err(Error::Invalid("ledger rows out of order"));
        }
        let n = key.len().saturating_add(value.len());
        let body = self
            .body
            .get_mut(..n)
            .filter(|_| n <= BODY_MAX)
            .ok_or(Error::Invalid("a ledger row past a frame"))?;
        let (kd, vd) = body.split_at_mut(key.len());
        kd.copy_from_slice(key);
        vd.copy_from_slice(value);
        self.w.frame(KIND_LEDGER, body)?;
        self.last_key = Some(k);
        self.ledger_left -= 1;
        if self.ledger_left == 0 {
            self.stage = Stage::Tables;
        }
        Ok(())
    }

    /// A table: its frame's body (the digest's own bytes), then its
    /// formats frame of `format` and each column's `since`, in its
    /// table frame's order. Both frames are checked before either is
    /// written.
    pub fn table(
        &mut self,
        table: &[u8],
        format: u16,
        since: impl IntoIterator<Item = u16>,
    ) -> Result<(), Error> {
        self.order(Stage::Tables)?;
        if !self.schema {
            return Err(Error::Invalid("a table of a store without a schema"));
        }
        let t = Table::parse(table).ok_or(Error::Invalid("a table frame that does not decode"))?;
        let name = t.name.as_bytes();
        let (prev, plen, any) = &self.last_table;
        if *any && name <= prev.get(..*plen).unwrap_or_default() {
            return Err(Error::Invalid("tables out of name order"));
        }
        let scratch = self
            .body
            .get_mut(..BODY_MAX)
            .ok_or(Error::Invalid("a formats frame"))?;
        let mut n = 0usize;
        for f in core::iter::once(format).chain(since) {
            scratch
                .get_mut(n..n + 2)
                .ok_or(Error::Invalid("a formats frame past a frame"))?
                .copy_from_slice(&f.to_be_bytes());
            n += 2;
        }
        let formats = scratch.get(..n).unwrap_or_default();
        let ncols = t.columns().len();
        if Formats::parse(formats, ncols).is_none() {
            return Err(Error::Invalid("a formats frame of another shape"));
        }
        let mut last = [0u8; NAME_MAX];
        last.get_mut(..name.len())
            .ok_or(Error::Invalid("a table's name"))?
            .copy_from_slice(name);
        let mut types = [(Type::Bool, false); TABLE_COLUMNS];
        for (d, c) in types.iter_mut().zip(t.columns()) {
            *d = (c.ty, c.nullable);
        }
        self.w.frame(KIND_TABLE, table)?;
        self.check.bytes(table);
        self.counts.tables += 1;
        self.w.frame(KIND_FORMATS, formats)?;
        self.last_table = (last, name.len(), true);
        self.types = types;
        self.ncols = ncols;
        self.used = 0;
        self.stage = Stage::Rows;
        Ok(())
    }

    fn flush_rows(&mut self) -> Result<(), Error> {
        if self.used > 0 {
            let body = self
                .body
                .get(..self.used)
                .ok_or(Error::Invalid("a rows frame"))?;
            self.w.frame(KIND_ROWS, body)?;
            self.check.bytes(body);
            self.used = 0;
        }
        Ok(())
    }

    /// A row of the last table in its canonical bytes: `01` and each
    /// column's value (`digest::put_value`), in primary key order; it
    /// must decode as the table's columns, exactly. Rows are packed
    /// whole, a frame started only when the row would not fit the one
    /// before.
    pub fn row(&mut self, row: &[u8]) -> Result<(), Error> {
        self.order(Stage::Rows)?;
        if row.len() > BODY_MAX {
            return Err(Error::Invalid("a row past a frame"));
        }
        if row.first() != Some(&1) {
            return Err(Error::Invalid("a row without its marker"));
        }
        let mut at = 1usize;
        let mut named = 0u128;
        for &(ty, nullable) in self.types.iter().take(self.ncols) {
            let rest = row.get(at..).unwrap_or_default();
            let (v, n) = digest::decode_value(ty, nullable, rest)
                .map_err(|_| Error::Invalid("a row's value that does not decode"))?;
            if let Value::Blob(id) = v {
                named = named.wrapping_add(ref_term(id));
            }
            at += n;
        }
        if at != row.len() {
            return Err(Error::Invalid("a row with bytes past its values"));
        }
        if self.used + row.len() > BODY_MAX {
            self.flush_rows()?;
        }
        self.body
            .get_mut(self.used..self.used + row.len())
            .ok_or(Error::Invalid("a rows frame"))?
            .copy_from_slice(row);
        self.used += row.len();
        self.named = self.named.wrapping_add(named);
        self.counts.rows += 1;
        Ok(())
    }

    /// The last table's rows ended.
    pub fn table_end(&mut self) -> Result<(), Error> {
        self.order(Stage::Rows)?;
        self.flush_rows()?;
        self.w.frame(KIND_END, END)?;
        self.check.bytes(END);
        self.stage = Stage::Tables;
        Ok(())
    }

    /// The tables ended; the blobs follow.
    pub fn tables_end(&mut self) -> Result<(), Error> {
        self.order(Stage::Tables)?;
        self.w.frame(KIND_END, END)?;
        self.check.bytes(END);
        self.next_blob = self.w.offset();
        self.stage = Stage::Blobs;
        Ok(())
    }

    /// A blob, in id order, named by `refs` of the rows; its `length`
    /// bytes follow by [`Encoder::data`] or [`Encoder::piece`].
    pub fn blob(&mut self, id: &[u8; 32], length: u64, refs: u64) -> Result<(), Error> {
        self.order(Stage::Blobs)?;
        if self.left != 0 || self.used != 0 {
            return Err(Error::Invalid("a blob before the last one's bytes"));
        }
        if self.last_blob.is_some_and(|l| l >= *id) {
            return Err(Error::Invalid("blobs out of id order"));
        }
        if refs == 0 {
            return Err(Error::Invalid("a blob no row names"));
        }
        if length == 0 && *id != empty_id() {
            return Err(Error::Invalid("a blob whose bytes are not its id's"));
        }
        let body = blob_body(id, length, refs);
        let at = self.w.offset();
        self.w.frame(KIND_BLOB, &body)?;
        pair(&mut self.by_blobs, id, at);
        self.check.bytes(&body);
        self.counted = self
            .counted
            .wrapping_add(ref_term(id).wrapping_mul(u128::from(refs)));
        self.counts.blobs += 1;
        self.counts.blob_bytes = self.counts.blob_bytes.saturating_add(length);
        self.last_blob = Some(*id);
        self.blob = *id;
        self.blob_sha = Sha256::new();
        self.left = length;
        Ok(())
    }

    /// More of the current blob's bytes, in pieces of any size: framed
    /// at [`DATA_MAX`], the last frame once the blob is whole. Not
    /// mixed with [`Encoder::piece`].
    pub fn data(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        self.order(Stage::Blobs)?;
        if self.lent {
            return Err(Error::Invalid("data into a lent piece"));
        }
        let owed = self.left.saturating_sub(self.used as u64);
        if bytes.len() as u64 > owed {
            return Err(Error::Invalid("a blob's data past its length"));
        }
        while !bytes.is_empty() {
            let room = DATA_MAX - self.used;
            let n = room.min(bytes.len());
            let (piece, rest) = bytes.split_at(n);
            self.body
                .get_mut(self.used..self.used + n)
                .ok_or(Error::Invalid("a data frame"))?
                .copy_from_slice(piece);
            self.used += n;
            bytes = rest;
            if self.used == DATA_MAX || self.used as u64 == self.left {
                self.write_data()?;
            }
        }
        Ok(())
    }

    /// The scratch for the current blob's next frame, exactly the bytes
    /// it takes: [`DATA_MAX`] but the last. Filled, it is written by
    /// [`Encoder::commit`]. Not mixed with a partly given
    /// [`Encoder::data`].
    pub fn piece(&mut self) -> Result<&mut [u8], Error> {
        self.order(Stage::Blobs)?;
        if self.used != 0 || self.lent {
            return Err(Error::Invalid("a piece after part of one"));
        }
        if self.left == 0 {
            return Err(Error::Invalid("a piece past a blob's length"));
        }
        let want = usize::try_from(self.left.min(DATA_MAX as u64)).unwrap_or(DATA_MAX);
        self.used = want;
        self.lent = true;
        self.body
            .get_mut(..want)
            .ok_or(Error::Invalid("a data frame"))
    }

    /// Write the data frame [`Encoder::piece`] lent.
    pub fn commit(&mut self) -> Result<(), Error> {
        self.order(Stage::Blobs)?;
        if !self.lent {
            return Err(Error::Invalid("a commit of no piece"));
        }
        self.lent = false;
        self.write_data()
    }

    /// The data frame in the scratch: a whole [`DATA_MAX`] or the
    /// blob's last bytes, which with those before must hash to its id.
    fn write_data(&mut self) -> Result<(), Error> {
        let last = self.used as u64 == self.left;
        if self.used == 0 || (self.used != DATA_MAX && !last) {
            return Err(Error::Invalid("a blob's data in another split"));
        }
        let body = self
            .body
            .get(..self.used)
            .ok_or(Error::Invalid("a data frame"))?;
        self.blob_sha.update(body);
        if last {
            let sha = core::mem::replace(&mut self.blob_sha, Sha256::new()).finalize();
            if sha != self.blob {
                return Err(Error::Invalid("a blob whose bytes are not its id's"));
            }
        }
        self.w.frame(KIND_DATA, body)?;
        self.left -= self.used as u64;
        self.used = 0;
        Ok(())
    }

    /// The blobs ended. Their references must be the rows' and the
    /// state digest of everything written the header's, else the
    /// stream is refused before the blobs' end frame, the latter with
    /// [`STATE_MISMATCH`].
    pub fn blobs_end(&mut self) -> Result<(), Error> {
        self.order(Stage::Blobs)?;
        if self.left != 0 || self.used != 0 || self.lent {
            return Err(Error::Invalid("a blob shorter than its length"));
        }
        if self.named != self.counted {
            return Err(Error::Invalid("blob references other than the rows'"));
        }
        let mut check = core::mem::replace(&mut self.check, Canon::new(STATE_TAG));
        check.bytes(END);
        if check.finish() != self.state {
            return Err(Error::Invalid(STATE_MISMATCH));
        }
        self.blobs_end = self.w.offset();
        self.w.frame(KIND_END, END)?;
        self.counts.index_at = self.w.offset();
        self.stage = Stage::Index;
        Ok(())
    }

    /// The index's next entry: each blob again in id order, with its
    /// length, which places its frame.
    pub fn index(&mut self, id: &[u8; 32], length: u64) -> Result<(), Error> {
        self.order(Stage::Index)?;
        if self.indexed >= self.counts.blobs {
            return Err(Error::Invalid("an index past the blobs"));
        }
        let e = index_entry(id, self.next_blob);
        self.body
            .get_mut(self.used..self.used + ENTRY)
            .ok_or(Error::Invalid("an index frame"))?
            .copy_from_slice(&e);
        pair(&mut self.by_index, id, self.next_blob);
        self.used += ENTRY;
        self.indexed += 1;
        self.next_blob = self.next_blob.saturating_add(blob_frames_len(length));
        if self.used == INDEX_ENTRIES * ENTRY {
            self.flush_index()?;
        }
        Ok(())
    }

    fn flush_index(&mut self) -> Result<(), Error> {
        if self.used > 0 {
            let body = self
                .body
                .get(..self.used)
                .ok_or(Error::Invalid("an index frame"))?;
            self.w.frame(KIND_INDEX, body)?;
            self.used = 0;
        }
        Ok(())
    }

    /// The trailer, once every blob is indexed where its frame lies:
    /// what was written.
    pub fn finish(mut self) -> Result<Encoded, Error> {
        self.order(Stage::Index)?;
        if self.indexed != self.counts.blobs {
            return Err(Error::Invalid("an index short of the blobs"));
        }
        let by_blobs = core::mem::replace(&mut self.by_blobs, Sha256::new()).finalize();
        let by_index = core::mem::replace(&mut self.by_index, Sha256::new()).finalize();
        // Each blob's length places the next one's frame, and the
        // last one's the blobs' end.
        if by_blobs != by_index || self.next_blob != self.blobs_end {
            return Err(Error::Invalid("an index other than the blobs'"));
        }
        self.flush_index()?;
        let sha256 = self.w.trailer(&self.counts)?;
        Ok(Encoded {
            frames: self.w.frames(),
            bytes: self.w.offset(),
            counts: self.counts,
            sha256,
        })
    }
}

/// The empty blob's id.
fn empty_id() -> [u8; 32] {
    Sha256::new().finalize()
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
