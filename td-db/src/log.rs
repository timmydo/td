//! The commit log (DESIGN.md §5): a ring of 4,096-byte sectors holding
//! one entry per commit group, the group buffer that encodes an entry,
//! and a validating decoder that borrows everything it returns.
//!
//! ```text
//! entry       := header[96] payload[len] zero padding to a sector
//! transaction := n_ops:u32 op*   (a receipt is ordinary puts)
//! op          := 1 put tree:u32 klen:u16 vlen:u32 key value
//!              | 2 delete tree:u32 klen:u16 key
//!              | 3 blob_link id[32] length:u64 n:u16 (start:u64 blocks:u32)*n
//!                            hash[16]*chunks(length)
//!              | 4 blob_ref id[32] delta:i32
//!              | 5 tree_new tree:u32 kind:u8
//!              | 6 tree_drop tree:u32
//! ```

use crate::blob::{self, BLOBS, REF_LEN, RUN_LEN};
use crate::bytes::{array, put, put_u32, put_u64, u32_at, u64_at};
use crate::checksum::H128;
use crate::error::{Corrupt, Error};
use crate::io::Storage;
use crate::layout::{BLOCK64, SECTOR};

pub const MAGIC: &[u8; 8] = b"TDDBLOG1";
/// Header bytes before the payload.
pub const HEADER: usize = 96;
/// Payload bytes in one entry (one group).
pub const MAX_PAYLOAD: usize = 8 << 20;
/// Payload bytes one transaction may take.
pub const MAX_TXN_PAYLOAD: usize = 4 << 20;
/// Transactions in one entry.
pub const MAX_COUNT: u32 = 64;
/// A transaction's stored result, in its receipt (DESIGN.md §12).
pub const MAX_RESULT: usize = 16 << 10;
/// The largest entry on the ring, padded.
pub const MAX_ENTRY: usize = pad(HEADER + MAX_PAYLOAD);
/// How far past a failed entry recovery looks for a later valid one:
/// through the start of an entry following one of the largest size.
pub const PROBE: u64 = MAX_ENTRY as u64;
pub const SECTOR64: u64 = SECTOR as u64;

pub const OP_PUT: u8 = 1;
pub const OP_DELETE: u8 = 2;
pub const OP_BLOB_LINK: u8 = 3;
pub const OP_BLOB_REF: u8 = 4;
pub const OP_TREE_NEW: u8 = 5;
pub const OP_TREE_DROP: u8 = 6;

/// Fixed bytes of a transaction record before its ops: the op count.
pub const TXN_FIXED: usize = 4;

/// `n` rounded up to whole sectors.
pub const fn pad(n: usize) -> usize {
    n.div_ceil(SECTOR) * SECTOR
}

fn corrupt(what: &'static str) -> Error {
    Error::corrupt(what, Corrupt::NO_BLOCK)
}

/// One logical tree operation, as a transaction carries it and as the
/// decoder returns it, borrowing its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op<'a> {
    Put {
        tree: u32,
        key: &'a [u8],
        value: &'a [u8],
    },
    Delete {
        tree: u32,
        key: &'a [u8],
    },
    TreeNew {
        tree: u32,
        kind: u8,
    },
    TreeDrop {
        tree: u32,
    },
    /// A new blob: its extents become live and its manifest rows are
    /// written (DESIGN.md §11). `runs` holds `n` encoded extents,
    /// `hashes` one 16-byte hash per 64 KiB chunk.
    BlobLink {
        id: &'a [u8; 32],
        length: u64,
        runs: &'a [u8],
        hashes: &'a [u8],
    },
    /// A reference gained (+1) or lost (-1); at zero the extents are
    /// released at this commit.
    BlobRef {
        id: &'a [u8; 32],
        delta: i32,
    },
}

impl Op<'_> {
    pub fn tree(&self) -> u32 {
        match *self {
            Op::Put { tree, .. }
            | Op::Delete { tree, .. }
            | Op::TreeNew { tree, .. }
            | Op::TreeDrop { tree } => tree,
            Op::BlobLink { .. } | Op::BlobRef { .. } => BLOBS,
        }
    }

    /// Encoded bytes, or `None` if a length does not fit its field.
    pub fn encoded_len(&self) -> Option<usize> {
        match *self {
            Op::Put { key, value, .. } => {
                u16::try_from(key.len()).ok()?;
                u32::try_from(value.len()).ok()?;
                11usize.checked_add(key.len())?.checked_add(value.len())
            }
            Op::Delete { key, .. } => {
                u16::try_from(key.len()).ok()?;
                7usize.checked_add(key.len())
            }
            Op::TreeNew { .. } => Some(6),
            Op::TreeDrop { .. } => Some(5),
            Op::BlobLink { runs, hashes, .. } => {
                u16::try_from(runs.len() / RUN_LEN).ok()?;
                43usize.checked_add(runs.len())?.checked_add(hashes.len())
            }
            Op::BlobRef { .. } => Some(REF_LEN),
        }
    }
}

/// One transaction's log record: its tree operations, receipt puts
/// included (DESIGN.md §5, §12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxnRecord<'a> {
    pub ops: &'a [Op<'a>],
}

impl TxnRecord<'_> {
    /// Encoded bytes, or `None` if a length does not fit its field.
    pub fn encoded_len(&self) -> Option<usize> {
        ops_len(self.ops)
    }
}

/// Encoded bytes of `ops` as one transaction's record.
pub fn ops_len(ops: &[Op<'_>]) -> Option<usize> {
    u32::try_from(ops.len()).ok()?;
    let mut n = TXN_FIXED;
    for op in ops {
        n = n.checked_add(op.encoded_len()?)?;
    }
    Some(n)
}

/// A bounds-checked writer over a fixed slice.
struct Out<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl Out<'_> {
    fn bytes(&mut self, b: &[u8]) -> Option<()> {
        put(self.buf, self.at, b)?;
        self.at = self.at.checked_add(b.len())?;
        Some(())
    }

    fn u8(&mut self, v: u8) -> Option<()> {
        self.bytes(&[v])
    }

    fn u16(&mut self, v: u16) -> Option<()> {
        self.bytes(&v.to_le_bytes())
    }

    fn u32(&mut self, v: u32) -> Option<()> {
        self.bytes(&v.to_le_bytes())
    }

    fn op(&mut self, op: &Op<'_>) -> Option<()> {
        match *op {
            Op::Put { tree, key, value } => {
                self.u8(OP_PUT)?;
                self.u32(tree)?;
                self.u16(u16::try_from(key.len()).ok()?)?;
                self.u32(u32::try_from(value.len()).ok()?)?;
                self.bytes(key)?;
                self.bytes(value)
            }
            Op::Delete { tree, key } => {
                self.u8(OP_DELETE)?;
                self.u32(tree)?;
                self.u16(u16::try_from(key.len()).ok()?)?;
                self.bytes(key)
            }
            Op::TreeNew { tree, kind } => {
                self.u8(OP_TREE_NEW)?;
                self.u32(tree)?;
                self.u8(kind)
            }
            Op::TreeDrop { tree } => {
                self.u8(OP_TREE_DROP)?;
                self.u32(tree)
            }
            Op::BlobLink {
                id,
                length,
                runs,
                hashes,
            } => {
                self.u8(OP_BLOB_LINK)?;
                self.bytes(id)?;
                self.bytes(&length.to_le_bytes())?;
                self.u16(u16::try_from(runs.len() / RUN_LEN).ok()?)?;
                self.bytes(runs)?;
                self.bytes(hashes)
            }
            Op::BlobRef { id, delta } => {
                self.u8(OP_BLOB_REF)?;
                self.bytes(id)?;
                self.bytes(&delta.to_le_bytes())
            }
        }
    }
}

/// A bounds-checked reader over a borrowed slice.
struct In<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).ok_or(corrupt("log record"))?;
        let b = self.buf.get(self.at..end).ok_or(corrupt("log record"))?;
        self.at = end;
        Ok(b)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let b = self.take(N)?;
        array(b, 0).ok_or(corrupt("log record"))
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(u8::from_le_bytes(self.fixed()?))
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.fixed()?))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.fixed()?))
    }

    fn id(&mut self) -> Result<&'a [u8; 32], Error> {
        self.take(32)?.try_into().map_err(|_| corrupt("log record"))
    }

    fn rest(&self) -> &'a [u8] {
        self.buf.get(self.at..).unwrap_or_default()
    }

    fn op(&mut self) -> Result<Op<'a>, Error> {
        match self.u8()? {
            OP_PUT => {
                let tree = self.u32()?;
                let klen = usize::from(self.u16()?);
                let vlen = usize::try_from(self.u32()?).map_err(|_| corrupt("log record"))?;
                let key = self.take(klen)?;
                let value = self.take(vlen)?;
                Ok(Op::Put { tree, key, value })
            }
            OP_DELETE => {
                let tree = self.u32()?;
                let klen = usize::from(self.u16()?);
                Ok(Op::Delete {
                    tree,
                    key: self.take(klen)?,
                })
            }
            OP_TREE_NEW => Ok(Op::TreeNew {
                tree: self.u32()?,
                kind: self.u8()?,
            }),
            OP_TREE_DROP => Ok(Op::TreeDrop { tree: self.u32()? }),
            OP_BLOB_LINK => {
                let id = self.id()?;
                let length = u64::from_le_bytes(self.fixed()?);
                let n = usize::from(self.u16()?);
                let runs = self.take(n.checked_mul(RUN_LEN).ok_or(corrupt("log record"))?)?;
                let hashes = usize::try_from(blob::chunks(length))
                    .ok()
                    .and_then(|c| c.checked_mul(16))
                    .ok_or(corrupt("blob link"))?;
                let hashes = self.take(hashes)?;
                blob::check_link(length, runs, hashes).map_err(|_| corrupt("blob link"))?;
                Ok(Op::BlobLink {
                    id,
                    length,
                    runs,
                    hashes,
                })
            }
            OP_BLOB_REF => {
                let id = self.id()?;
                let delta = i32::from_le_bytes(self.fixed()?);
                if delta != 1 && delta != -1 {
                    return Err(corrupt("blob reference delta"));
                }
                Ok(Op::BlobRef { id, delta })
            }
            _ => Err(corrupt("log operation code")),
        }
    }
}

/// An entry's header fields; the checksum covers bytes 16..96+len.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryHeader {
    pub checksum: H128,
    pub lsn: u64,
    pub prev: H128,
    pub store_epoch: [u8; 16],
    pub first_seq: u64,
    pub count: u32,
    pub len: u32,
    pub now_ms: i64,
}

impl EntryHeader {
    /// Parse the first [`HEADER`] bytes; `None` unless the magic, the
    /// zero field and the count and length limits all hold. The
    /// checksum is not checked here.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if array::<8>(bytes, 16).as_ref() != Some(MAGIC) || u64_at(bytes, 88)? != 0 {
            return None;
        }
        let h = Self {
            checksum: H128(array(bytes, 0)?),
            lsn: u64_at(bytes, 24)?,
            prev: H128(array(bytes, 32)?),
            store_epoch: array(bytes, 48)?,
            first_seq: u64_at(bytes, 64)?,
            count: u32_at(bytes, 72)?,
            len: u32_at(bytes, 76)?,
            now_ms: i64::from_le_bytes(array(bytes, 80)?),
        };
        let len = usize::try_from(h.len).ok()?;
        if !(1..=MAX_COUNT).contains(&h.count) || len > MAX_PAYLOAD {
            return None;
        }
        h.first_seq.checked_add(u64::from(h.count))?;
        // Its end is a place: `lsn + size64` never wraps.
        h.lsn.checked_add(pad(HEADER + len) as u64)?;
        Some(h)
    }

    pub fn payload_len(&self) -> usize {
        // `parse` bounds it by MAX_PAYLOAD.
        usize::try_from(self.len).unwrap_or(MAX_PAYLOAD)
    }

    /// Bytes the entry occupies on the ring.
    pub fn size(&self) -> usize {
        pad(HEADER + self.payload_len())
    }

    pub fn size64(&self) -> u64 {
        self.size() as u64
    }

    /// The commit sequence of its last transaction.
    pub fn last_seq(&self) -> u64 {
        self.first_seq.saturating_add(u64::from(self.count) - 1)
    }

    fn encode(&self, out: &mut [u8]) -> Option<()> {
        put(out, 16, MAGIC)?;
        put_u64(out, 24, self.lsn)?;
        put(out, 32, &self.prev.0)?;
        put(out, 48, &self.store_epoch)?;
        put_u64(out, 64, self.first_seq)?;
        put_u32(out, 72, self.count)?;
        put_u32(out, 76, self.len)?;
        put(out, 80, &self.now_ms.to_le_bytes())?;
        put_u64(out, 88, 0)
    }
}

/// The checksum an entry's header must carry: H128 of bytes 16..96+len.
pub fn entry_checksum(entry: &[u8], len: usize) -> Option<H128> {
    Some(H128::of(entry.get(16..HEADER.checked_add(len)?)?))
}

/// Parse and checksum a whole entry held at the start of `entry`, and
/// require its padding to be zero: a sector the checksum does not cover
/// that holds anything else was torn or damaged.
pub fn verify(entry: &[u8]) -> Option<EntryHeader> {
    let h = EntryHeader::parse(entry)?;
    let padding = entry.get(HEADER + h.payload_len()..h.size())?;
    (entry_checksum(entry, h.payload_len())? == h.checksum && padding.iter().all(|&b| b == 0))
        .then_some(h)
}

/// The transactions of an entry's payload, decoded in place.
pub struct Txns<'a> {
    input: In<'a>,
    left: u32,
}

/// One decoded transaction; its ops are validated already.
#[derive(Clone, Copy, Debug)]
pub struct TxnView<'a> {
    n_ops: u32,
    ops: &'a [u8],
}

impl<'a> TxnView<'a> {
    pub fn op_count(&self) -> u32 {
        self.n_ops
    }

    pub fn ops(&self) -> Ops<'a> {
        Ops {
            input: In {
                buf: self.ops,
                at: 0,
            },
            left: self.n_ops,
        }
    }
}

impl<'a> Txns<'a> {
    pub fn new(payload: &'a [u8], count: u32) -> Self {
        Self {
            input: In {
                buf: payload,
                at: 0,
            },
            left: count,
        }
    }

    /// The next transaction, every op of it checked; `None` after the
    /// last, which must end the payload exactly.
    pub fn next_txn(&mut self) -> Result<Option<TxnView<'a>>, Error> {
        if self.left == 0 {
            if !self.input.rest().is_empty() {
                return Err(corrupt("log payload length"));
            }
            return Ok(None);
        }
        self.left -= 1;
        let input = &mut self.input;
        let n_ops = input.u32()?;
        let start = input.at;
        for _ in 0..n_ops {
            input.op()?;
        }
        let ops = input
            .buf
            .get(start..input.at)
            .ok_or(corrupt("log record"))?;
        Ok(Some(TxnView { n_ops, ops }))
    }
}

/// The ops of one decoded transaction.
pub struct Ops<'a> {
    input: In<'a>,
    left: u32,
}

impl<'a> Ops<'a> {
    pub fn next_op(&mut self) -> Result<Option<Op<'a>>, Error> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        self.input.op().map(Some)
    }
}

/// Check that `payload` is exactly `count` well-formed transactions;
/// returns how many ops they hold.
pub fn validate(payload: &[u8], count: u32) -> Result<u64, Error> {
    let mut txns = Txns::new(payload, count);
    let mut ops = 0u64;
    while let Some(t) = txns.next_txn()? {
        ops = ops.saturating_add(u64::from(t.op_count()));
    }
    Ok(ops)
}

/// What sealing a group's entry needs besides its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seal {
    pub lsn: u64,
    pub prev: H128,
    pub store_epoch: [u8; 16],
    pub first_seq: u64,
    pub now_ms: i64,
}

/// A transaction being appended: where it starts and ends in the
/// payload, and its ops so far.
#[derive(Clone, Copy, Debug)]
struct OpenTxn {
    start: usize,
    end: usize,
    ops: u32,
}

/// The group buffer: one entry under construction, allocated once.
pub struct GroupBuf {
    buf: Vec<u8>,
    len: usize,
    count: u32,
    open: Option<OpenTxn>,
}

impl GroupBuf {
    pub fn new(admission: &(impl td_alloc::Reservations + ?Sized)) -> Result<Self, Error> {
        Ok(Self {
            buf: td_alloc::filled_vec(admission, MAX_ENTRY, 0)?,
            len: 0,
            count: 0,
            open: None,
        })
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.count = 0;
        self.open = None;
    }

    pub fn payload_len(&self) -> usize {
        self.len
    }

    pub fn count(&self) -> u32 {
        self.count
    }

    /// The ring bytes the entry would take with `more` payload bytes.
    pub fn entry_size_with(&self, more: usize) -> usize {
        pad(HEADER.saturating_add(self.len).saturating_add(more))
    }

    /// Append `txn`, or refuse with nothing appended: `Invalid` when it
    /// could never fit an entry, `Busy` when this group is full.
    pub fn encode(&mut self, txn: &TxnRecord<'_>) -> Result<(), Error> {
        let n = txn
            .encoded_len()
            .ok_or(Error::Invalid("transaction field too long"))?;
        if n > MAX_TXN_PAYLOAD {
            return Err(Error::Invalid("transaction too large"));
        }
        if self.count >= MAX_COUNT || self.len.saturating_add(n) > MAX_PAYLOAD {
            return Err(Error::Busy("group full"));
        }
        self.begin_txn()?;
        for op in txn.ops {
            if let Err(e) = self.push_op(op) {
                self.abort_txn();
                return Err(e);
            }
        }
        self.end_txn()
    }

    /// Start appending a transaction op by op; `Busy` when the group
    /// holds 64 or its payload is full.
    pub fn begin_txn(&mut self) -> Result<(), Error> {
        if self.open.is_some() {
            return Err(Error::Invalid("transaction already open"));
        }
        let end = self.len.saturating_add(TXN_FIXED);
        if self.count >= MAX_COUNT || end > MAX_PAYLOAD {
            return Err(Error::Busy("group full"));
        }
        self.open = Some(OpenTxn {
            start: self.len,
            end,
            ops: 0,
        });
        Ok(())
    }

    /// Append one op to the open transaction. `Invalid` when the
    /// transaction would pass its limits, `Busy` when the group's
    /// payload would; nothing is appended either way.
    pub fn push_op(&mut self, op: &Op<'_>) -> Result<(), Error> {
        let mut t = self.open.ok_or(Error::Invalid("no open transaction"))?;
        let n = op
            .encoded_len()
            .ok_or(Error::Invalid("transaction field too long"))?;
        let end = t.end.saturating_add(n);
        if end - t.start > MAX_TXN_PAYLOAD || t.ops == u32::MAX {
            return Err(Error::Invalid("transaction too large"));
        }
        if end > MAX_PAYLOAD {
            return Err(Error::Busy("group full"));
        }
        let dst = self
            .buf
            .get_mut(HEADER + t.end..HEADER + end)
            .ok_or(Error::Invalid("group buffer"))?;
        let mut out = Out { buf: dst, at: 0 };
        if out.op(op) != Some(()) || out.at != n {
            return Err(Error::Invalid("group buffer"));
        }
        t.end = end;
        t.ops += 1;
        self.open = Some(t);
        Ok(())
    }

    /// Finish the open transaction: it joins the group.
    pub fn end_txn(&mut self) -> Result<(), Error> {
        let t = self.open.ok_or(Error::Invalid("no open transaction"))?;
        let at = HEADER + t.start;
        put(&mut self.buf, at, &t.ops.to_le_bytes()).ok_or(Error::Invalid("group buffer"))?;
        self.len = t.end;
        self.count += 1;
        self.open = None;
        Ok(())
    }

    /// Drop the open transaction's bytes.
    pub fn abort_txn(&mut self) {
        self.open = None;
    }

    /// Fill in the header, checksum and zero padding; returns the whole
    /// entry as it goes on the ring, and its header.
    pub fn seal(&mut self, seal: &Seal) -> Result<(&[u8], EntryHeader), Error> {
        if self.count == 0 {
            return Err(Error::Invalid("empty group"));
        }
        let len = u32::try_from(self.len).map_err(|_| Error::Invalid("group buffer"))?;
        let mut h = EntryHeader {
            checksum: H128::ZERO,
            lsn: seal.lsn,
            prev: seal.prev,
            store_epoch: seal.store_epoch,
            first_seq: seal.first_seq,
            count: self.count,
            len,
            now_ms: seal.now_ms,
        };
        let size = h.size();
        let entry = self
            .buf
            .get_mut(..size)
            .ok_or(Error::Invalid("group buffer"))?;
        h.encode(entry).ok_or(Error::Invalid("group buffer"))?;
        if let Some(tail) = entry.get_mut(HEADER + self.len..) {
            tail.fill(0);
        }
        h.checksum = entry_checksum(entry, self.len).ok_or(Error::Invalid("group buffer"))?;
        put(entry, 0, &h.checksum.0).ok_or(Error::Invalid("group buffer"))?;
        Ok((entry, h))
    }

    /// The whole buffer, for reading entries back during recovery.
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Lend the buffer out (no allocation: an empty `Vec` takes its
    /// place) so that its bytes can be decoded while the engine changes.
    pub fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    pub fn restore(&mut self, buf: Vec<u8>) {
        self.buf = buf;
    }
}

/// One of the ring's two copies (DESIGN.md §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mirror {
    /// The first half of the log area.
    A,
    /// The second half.
    B,
}

/// The copies, in the order a group writes them.
pub const MIRRORS: [Mirror; 2] = [Mirror::A, Mirror::B];

/// The ring's place in the file: two copies, A in the first half of the
/// log area and B in the second. LSN `lsn` lives at position
/// `lsn mod bytes` of each copy; an access crossing a copy's end
/// continues at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    first_block: u64,
    /// Bytes of one copy: the ring's capacity.
    bytes: u64,
}

impl Ring {
    /// The ring over `blocks` log blocks from `first_block`, an even
    /// number: each copy takes half.
    pub fn new(first_block: u64, blocks: u64) -> Result<Self, Error> {
        if !blocks.is_multiple_of(2) {
            return Err(Error::Invalid("log ring"));
        }
        let bytes = (blocks / 2)
            .checked_mul(BLOCK64)
            .filter(|&b| b >= MIN_RING)
            .ok_or(Error::Invalid("log ring"))?;
        first_block
            .checked_add(blocks)
            .and_then(|e| e.checked_mul(BLOCK64))
            .ok_or(Error::Invalid("log ring"))?;
        Ok(Self { first_block, bytes })
    }

    /// The ring's capacity: the bytes of one copy.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The storage spans of `len` bytes at `lsn` in `copy`: up to the
    /// copy's end, then from its start.
    fn spans(&self, copy: Mirror, lsn: u64, len: usize) -> Result<[(u64, usize); 2], Error> {
        let len64 = len as u64;
        if len64 > self.bytes {
            return Err(Error::Invalid("log access larger than the ring"));
        }
        let pos = lsn % self.bytes;
        let half = match copy {
            Mirror::A => 0,
            Mirror::B => self.bytes,
        };
        let base = self.first_block * BLOCK64 + half;
        let first = usize::try_from((self.bytes - pos).min(len64))
            .map_err(|_| Error::Invalid("log access"))?;
        Ok([(base + pos, first), (base, len - first)])
    }

    /// Read `buf.len()` bytes at `lsn` from one copy.
    pub fn read(
        &self,
        storage: &dyn Storage,
        copy: Mirror,
        lsn: u64,
        buf: &mut [u8],
    ) -> Result<(), Error> {
        let mut at = 0;
        for (offset, n) in self.spans(copy, lsn, buf.len())? {
            if n > 0 {
                let dst = buf
                    .get_mut(at..at + n)
                    .ok_or(Error::Invalid("log access"))?;
                storage.read_at(dst, offset)?;
                at += n;
            }
        }
        Ok(())
    }

    /// Write `buf` at `lsn` to copy A, then, as separate writes, to
    /// copy B. Nothing is synced.
    pub fn write(&self, storage: &dyn Storage, lsn: u64, buf: &[u8]) -> Result<(), Error> {
        for copy in MIRRORS {
            let mut at = 0;
            for (offset, n) in self.spans(copy, lsn, buf.len())? {
                if n > 0 {
                    let src = buf.get(at..at + n).ok_or(Error::Invalid("log access"))?;
                    storage.write_at(src, offset)?;
                    at += n;
                }
            }
        }
        Ok(())
    }
}

/// The smallest ring: one sector.
const MIN_RING: u64 = SECTOR64;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::sim::{Rng, SimStorage};

    fn sample_ops() -> Vec<Op<'static>> {
        vec![
            Op::TreeNew { tree: 16, kind: 1 },
            Op::Put {
                tree: 16,
                key: b"alpha",
                value: b"one",
            },
            Op::Put {
                tree: 16,
                key: b"",
                value: &[7; 300],
            },
            Op::Delete {
                tree: 16,
                key: b"alpha",
            },
            Op::TreeDrop { tree: 17 },
            // 70,000 bytes: two chunks in nine blocks, two runs.
            Op::BlobLink {
                id: &[9; 32],
                length: 70_000,
                runs: &RUNS,
                hashes: &[5; 32],
            },
            Op::BlobRef {
                id: &[9; 32],
                delta: -1,
            },
        ]
    }

    const RUNS: [u8; 24] = [
        200, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 100, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0,
    ];

    fn seal_for(lsn: u64) -> Seal {
        Seal {
            lsn,
            prev: H128::of(b"prev"),
            store_epoch: [3; 16],
            first_seq: 41,
            now_ms: -12,
        }
    }

    /// Decode an entry back into owned ops per transaction.
    fn decode_all(payload: &[u8], count: u32) -> Result<Vec<(TxnView<'_>, Vec<Op<'_>>)>, Error> {
        let mut txns = Txns::new(payload, count);
        let mut out = Vec::new();
        while let Some(t) = txns.next_txn()? {
            let mut ops = t.ops();
            let mut v = Vec::new();
            while let Some(op) = ops.next_op()? {
                v.push(op);
            }
            out.push((t, v));
        }
        Ok(out)
    }

    #[test]
    fn encode_decode_round_trip() {
        let ops = sample_ops();
        let a = TxnRecord { ops: &ops };
        let b = TxnRecord { ops: &[] };
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        g.encode(&a).unwrap();
        g.encode(&b).unwrap();
        assert_eq!(
            g.payload_len(),
            a.encoded_len().unwrap() + b.encoded_len().unwrap()
        );
        let (entry, h) = g.seal(&seal_for(8192)).unwrap();
        assert_eq!(entry.len() % SECTOR, 0);
        assert_eq!(verify(entry), Some(h));
        assert_eq!((h.first_seq, h.count, h.last_seq()), (41, 2, 42));
        let payload = &entry[HEADER..HEADER + h.payload_len()];
        assert_eq!(validate(payload, 2).unwrap(), ops.len() as u64);
        let got = decode_all(payload, 2).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0.op_count() as usize, ops.len());
        assert_eq!(got[0].1, ops);
        assert!(got[1].1.is_empty());
        // A count that disagrees with the payload is refused.
        assert!(validate(payload, 1).is_err());
        assert!(validate(payload, 3).is_err());
        // The buffer is reused: a smaller second entry pads with zeros.
        g.clear();
        g.encode(&b).unwrap();
        let (entry, h) = g.seal(&seal_for(0)).unwrap();
        assert_eq!(entry.len(), SECTOR);
        assert!(entry[HEADER + h.payload_len()..].iter().all(|&x| x == 0));
        assert_eq!(verify(entry), Some(h));
    }

    #[test]
    fn limits_refuse_before_appending() {
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        let long = vec![0u8; 70_000];
        let ops = [Op::Delete {
            tree: 1,
            key: &long,
        }];
        let t = TxnRecord { ops: &ops };
        assert_eq!(
            g.encode(&t),
            Err(Error::Invalid("transaction field too long"))
        );
        let small = TxnRecord { ops: &[] };
        for _ in 0..MAX_COUNT {
            g.encode(&small).unwrap();
        }
        assert_eq!(g.encode(&small), Err(Error::Busy("group full")));
        assert_eq!(g.count(), MAX_COUNT);
        // Payload: two 4 MiB transactions fill a group.
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        let value = vec![1u8; 4000];
        let n = (MAX_TXN_PAYLOAD - TXN_FIXED) / (11 + 4000);
        let ops: Vec<Op<'_>> = (0..n)
            .map(|_| Op::Put {
                tree: 1,
                key: b"",
                value: &value,
            })
            .collect();
        let t = TxnRecord { ops: &ops };
        g.encode(&t).unwrap();
        g.encode(&t).unwrap();
        assert_eq!(g.encode(&t), Err(Error::Busy("group full")));
        // One op more than a transaction may hold is refused, op by op
        // as whole.
        let more: Vec<Op<'_>> = ops.iter().chain(&ops[..1]).copied().collect();
        let mut h = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        assert_eq!(
            h.encode(&TxnRecord { ops: &more }),
            Err(Error::Invalid("transaction too large"))
        );
        h.begin_txn().unwrap();
        for op in &ops {
            h.push_op(op).unwrap();
        }
        assert_eq!(
            h.push_op(&ops[0]),
            Err(Error::Invalid("transaction too large"))
        );
        h.abort_txn();
        assert_eq!((h.count(), h.payload_len()), (0, 0));
        let (entry, h) = g.seal(&seal_for(0)).unwrap();
        assert!(entry.len() <= MAX_ENTRY);
        assert_eq!(verify(entry), Some(h));
    }

    #[test]
    fn decoder_refuses_unknown_codes() {
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        let ops = [Op::TreeDrop { tree: 5 }];
        g.encode(&TxnRecord { ops: &ops }).unwrap();
        let (entry, h) = g.seal(&seal_for(0)).unwrap();
        let mut payload = entry[HEADER..HEADER + h.payload_len()].to_vec();
        let code = TXN_FIXED;
        for c in [0, 7] {
            payload[code] = c;
            assert_eq!(
                validate(&payload, 1),
                Err(Error::corrupt("log operation code", Corrupt::NO_BLOCK))
            );
        }
    }

    /// A blob link's extents must cover its length exactly and its
    /// hashes its chunks; a reference moves by one.
    #[test]
    fn decoder_checks_blob_ops() {
        let encode = |op: Op<'_>| {
            let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
            g.encode(&TxnRecord { ops: &[op] }).unwrap();
            let (entry, h) = g.seal(&seal_for(0)).unwrap();
            entry[HEADER..HEADER + h.payload_len()].to_vec()
        };
        let link = |length, runs: &'static [u8]| Op::BlobLink {
            id: &[1; 32],
            length,
            runs,
            hashes: &[0; 32],
        };
        assert!(validate(&encode(link(70_000, &RUNS)), 1).is_ok());
        let bad = Error::corrupt("blob link", Corrupt::NO_BLOCK);
        // Extents one block over the length, one short; a run of none.
        assert_eq!(validate(&encode(link(73_729, &RUNS)), 1), Err(bad));
        let one_chunk = Op::BlobLink {
            id: &[1; 32],
            length: 65_536,
            runs: &RUNS,
            hashes: &[0; 16],
        };
        assert_eq!(validate(&encode(one_chunk), 1), Err(bad));
        let mut empty = RUNS;
        empty[8] = 0;
        empty[20] = 9;
        let empty: &'static [u8] = Box::leak(Box::new(empty));
        assert_eq!(validate(&encode(link(70_000, empty)), 1), Err(bad));
        // Too few hashes for its chunks: the record runs short.
        let short = encode(Op::BlobLink {
            id: &[1; 32],
            length: 70_000,
            runs: &RUNS,
            hashes: &[0; 16],
        });
        assert!(validate(&short, 1).is_err());
        let r = encode(Op::BlobRef {
            id: &[1; 32],
            delta: 2,
        });
        assert_eq!(
            validate(&r, 1),
            Err(Error::corrupt("blob reference delta", Corrupt::NO_BLOCK))
        );
    }

    #[test]
    fn seeded_mutations_never_panic() {
        let ops = sample_ops();
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        for _ in 0..3 {
            g.encode(&TxnRecord { ops: &ops }).unwrap();
        }
        let (entry, h) = g.seal(&seal_for(4096)).unwrap();
        let entry = entry.to_vec();
        let mut rng = Rng::new(31);
        // The padding is outside the checksum but must be zero.
        let mut padded = entry.clone();
        *padded.last_mut().unwrap() = 1;
        assert_eq!(verify(&padded), None);
        for _ in 0..3000 {
            let mut bad = entry.clone();
            for _ in 0..1 + rng.below(6) {
                let at = rng.below(bad.len() as u64) as usize;
                bad[at] = rng.next_u64() as u8;
            }
            if let Some(m) = verify(&bad) {
                // Only a mutation that rewrote the same bytes passes.
                assert_eq!(m, h);
                assert_eq!(bad, entry);
            }
            // The payload decoder alone takes arbitrary bytes.
            let count = 1 + rng.below(70) as u32;
            let _ = validate(&bad[HEADER..HEADER + h.payload_len()], count);
            let _ = decode_all(&bad[HEADER..], count);
        }
        // Arbitrary bytes.
        for _ in 0..2000 {
            let mut junk = vec![0u8; rng.below(400) as usize];
            rng.fill(&mut junk);
            let _ = EntryHeader::parse(&junk);
            let _ = verify(&junk);
            let _ = validate(&junk, 1 + rng.below(4) as u32);
        }
    }

    #[test]
    fn header_parse_checks_its_fields() {
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        g.encode(&TxnRecord { ops: &[] }).unwrap();
        let (entry, _) = g.seal(&seal_for(0)).unwrap();
        let entry = entry.to_vec();
        for (at, v) in [(16usize, 0u8), (88, 1), (72, 0), (72, 65), (79, 1)] {
            let mut bad = entry.clone();
            if at == 72 {
                bad[72..76].copy_from_slice(&u32::from(v).to_le_bytes());
            } else {
                bad[at] = v;
            }
            assert_eq!(EntryHeader::parse(&bad), None, "byte {at}");
        }
    }

    #[test]
    fn ring_wraps_at_its_end_in_both_copies() {
        let s = SimStorage::new(12 * BLOCK64, 12 * BLOCK64, 1).unwrap();
        let ring = Ring::new(4, 4).unwrap();
        assert_eq!(ring.bytes(), 2 * BLOCK64);
        let mut data = vec![0u8; 3 * SECTOR];
        Rng::new(2).fill(&mut data);
        // LSN 3 laps in, one sector before the end: wraps after it.
        let lsn = 3 * ring.bytes() + 3 * SECTOR64;
        let writes = s.stats().unwrap().writes;
        ring.write(&s, lsn, &data).unwrap();
        // Two spans per copy, each its own write.
        assert_eq!(s.stats().unwrap().writes - writes, 4);
        let mut raw = vec![0u8; SECTOR];
        for base in [4 * BLOCK64, 6 * BLOCK64] {
            s.read_at(&mut raw, base + 3 * SECTOR64).unwrap();
            assert_eq!(raw, data[..SECTOR]);
            s.read_at(&mut raw, base).unwrap();
            assert_eq!(raw, data[SECTOR..2 * SECTOR]);
        }
        for copy in MIRRORS {
            let mut back = vec![0u8; 3 * SECTOR];
            ring.read(&s, copy, lsn, &mut back).unwrap();
            assert_eq!(back, data);
        }
        // Nothing outside the log area was touched.
        s.read_at(&mut raw, 8 * BLOCK64).unwrap();
        assert!(raw.iter().all(|&b| b == 0));
        let too_big = vec![0u8; 2 * BLOCK + 1];
        assert!(ring.write(&s, 0, &too_big).is_err());
        assert!(Ring::new(4, 0).is_err());
        assert!(Ring::new(4, 3).is_err());
    }

    use crate::layout::BLOCK;
}
