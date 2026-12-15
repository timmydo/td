//! The wire protocol (DESIGN.md §16): frames, the requests and answers
//! they carry, and the typed value encoding by declared parameter and
//! result types. Client and server share this module, so the two sides
//! cannot drift.
//!
//! A frame is `length:u32 LE` (of what follows, 4 to 256 KiB),
//! `kind:u8`, `flags:u8`, `zero:u16`, body. Encoding writes into a
//! caller buffer and returns the frame's length; decoding borrows from
//! one. Neither allocates. Decoding is strict and total: every
//! malformed input is a [`WireError`], never a panic. Values carry no
//! self-description: a call's arguments decode by its statement's
//! parameters and a row by its statement's items, both read from the
//! schema the two sides share.

mod value;

pub use value::{
    results, Arg, ArgRef, Args, Array, CallIn, Returns, Row, Rows, Shape, VALUES_IN_ROW,
};

use crate::schema::{Body, Param, Schema, Statement};
use core::fmt;

/// The protocol `Hello` presents.
pub const PROTOCOL: u16 = 5;
/// The largest length word: what follows it, kind, flags and zero
/// included.
pub const FRAME_MAX: usize = 256 << 10;
/// The length word, kind, flags and zero.
pub const HEAD: usize = 8;
/// A buffer that holds any frame.
pub const BUF: usize = 4 + FRAME_MAX;
/// The longest body; td-db-plan's `FRAME_BODY`, so that a query's
/// widest row fits one `Rows` frame.
pub const BODY_MAX: usize = FRAME_MAX - 4;
/// A `BlobData` frame's bytes, at most (DESIGN.md §11).
pub const BLOB_DATA_MAX: usize = 64 << 10;
/// The largest blob (DESIGN.md §18): the ceiling of `blob_max`.
pub const BLOB_MAX: u64 = 1 << 30;
/// A transaction's result, at most: its receipt's (DESIGN.md §12).
pub const RESULT_MAX: usize = 16 << 10;
/// A query's continuation, at most: a `count`'s running count, eight
/// positions of a mode, a lookup, rows before, a key length and a key
/// of 1,120 bytes, and a 16-byte tag (DESIGN.md §16). The executor's
/// own sum is asserted equal at compile time.
pub const CONTINUATION_MAX: usize = 4 + 8 * (1 + 4 + 2 + 2 + 1120) + 16;
/// Calls in one `Txn`: td-mta's largest flag batch, eight calls and
/// one a mailbox gaining or losing emails, 256 mailboxes each way
/// (DESIGN.md §12).
pub const CALLS_MAX: usize = 520;
// A `Txn`'s count and an abort's call are `u16`s.
const _: () = assert!(CALLS_MAX <= u16::MAX as usize);
/// Channels one `Wait` names.
pub const WAIT_CHANNELS: usize = 64;
/// A `Hello`'s client name, in bytes.
pub const NAME_MAX: usize = 64;
/// A refusal's message, in bytes.
pub const MESSAGE_MAX: usize = 255;
/// Rows one page of a query yields, at most: each is a row visit, and
/// a statement makes at most 65,536 (DESIGN.md §18).
pub const ROWS_MAX: u32 = 65_536;
/// `Begin`'s snapshot age ceiling.
pub const SNAPSHOT_AGE_MAX_MS: u32 = 300_000;
/// A statement's deadline ceiling.
pub const STATEMENT_DEADLINE_MAX_MS: u32 = 30_000;
/// A transaction's deadline ceiling, queueing included.
pub const TXN_DEADLINE_MAX_MS: u32 = 10_000;
/// The longest `Wait`.
pub const WAIT_MAX_MS: u32 = 30_000;
/// The longest an upload may take (DESIGN.md §18).
pub const UPLOAD_TIMEOUT_MAX_MS: u32 = 3_600_000;
/// `Ready`'s `txn_pages` ceiling: half the server's most cache frames,
/// 4,194,304 (DESIGN.md §18).
pub const TXN_PAGES_MAX: u32 = 1 << 21;

/// A frame's kind byte: requests from 0x01, answers from 0x40, the
/// answers any request may get from 0x60.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Hello = 0x01,
    Begin = 0x02,
    End = 0x03,
    Query = 0x04,
    Txn = 0x05,
    Resolve = 0x06,
    BlobBegin = 0x07,
    BlobData = 0x08,
    BlobEnd = 0x09,
    BlobRead = 0x0A,
    Wait = 0x0B,
    Now = 0x0C,
    Stats = 0x20,
    Checkpoint = 0x21,
    Verify = 0x22,
    Backup = 0x23,
    Follow = 0x24,
    Prepare = 0x25,
    Activate = 0x26,
    SetBarrier = 0x27,
    Grow = 0x28,
    Export = 0x29,
    Ready = 0x40,
    Snapshot = 0x41,
    Ended = 0x42,
    Rows = 0x43,
    Done = 0x44,
    Committed = 0x45,
    Aborted = 0x46,
    Absent = 0x47,
    Forgotten = 0x48,
    Uploading = 0x49,
    Ticket = 0x4A,
    Bytes = 0x4B,
    Woken = 0x4C,
    Time = 0x4D,
    Status = 0x50,
    Stream = 0x51,
    Busy = 0x60,
    Deadline = 0x61,
    Denied = 0x62,
    TooLarge = 0x63,
    Corrupt = 0x64,
    Fatal = 0x65,
    SchemaChanged = 0x66,
    Barrier = 0x67,
}

/// Every kind, for tables and tests.
pub const KINDS: &[Kind] = &[
    Kind::Hello,
    Kind::Begin,
    Kind::End,
    Kind::Query,
    Kind::Txn,
    Kind::Resolve,
    Kind::BlobBegin,
    Kind::BlobData,
    Kind::BlobEnd,
    Kind::BlobRead,
    Kind::Wait,
    Kind::Now,
    Kind::Stats,
    Kind::Checkpoint,
    Kind::Verify,
    Kind::Backup,
    Kind::Follow,
    Kind::Prepare,
    Kind::Activate,
    Kind::SetBarrier,
    Kind::Grow,
    Kind::Export,
    Kind::Ready,
    Kind::Snapshot,
    Kind::Ended,
    Kind::Rows,
    Kind::Done,
    Kind::Committed,
    Kind::Aborted,
    Kind::Absent,
    Kind::Forgotten,
    Kind::Uploading,
    Kind::Ticket,
    Kind::Bytes,
    Kind::Woken,
    Kind::Time,
    Kind::Status,
    Kind::Stream,
    Kind::Busy,
    Kind::Deadline,
    Kind::Denied,
    Kind::TooLarge,
    Kind::Corrupt,
    Kind::Fatal,
    Kind::SchemaChanged,
    Kind::Barrier,
];

/// `Query`'s flag: a continuation follows the arguments.
pub const FLAG_CONTINUATION: u8 = 1;
/// `Done`'s flag: a `scan` or the storage reads cut the page.
pub const FLAG_PARTIAL: u8 = 1;
/// `Committed`'s flag: the receipt's result is withheld, its role no
/// longer holding every statement it lists (DESIGN.md §12).
pub const FLAG_WITHHELD: u8 = 1;
/// `Corrupt`'s flag: a blob's id and chunk precede the message.
pub const FLAG_BLOB: u8 = 1;

impl Kind {
    pub fn from_u8(b: u8) -> Option<Kind> {
        KINDS.iter().copied().find(|k| *k as u8 == b)
    }

    /// A request: what a client sends.
    pub fn is_request(self) -> bool {
        (self as u8) < 0x40
    }

    /// An admin request, its body opaque here.
    pub fn is_admin(self) -> bool {
        (0x20..0x40).contains(&(self as u8))
    }

    /// The flag bits this kind defines.
    pub fn flags(self) -> u8 {
        match self {
            Kind::Query => FLAG_CONTINUATION,
            Kind::Done => FLAG_PARTIAL,
            Kind::Committed => FLAG_WITHHELD,
            Kind::Corrupt => FLAG_BLOB,
            _ => 0,
        }
    }
}

/// Why bytes are not a frame, or a value is not of its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The bytes end before a field does.
    Short,
    /// Bytes follow the body's last field.
    Long,
    /// A length word under 4 or over [`FRAME_MAX`].
    Length(u32),
    /// No frame has this kind byte.
    Kind(u8),
    /// A flag bit the frame's kind does not define.
    Flags(u8),
    /// The reserved field is not zero.
    Zero,
    /// A count, enumeration, bound or field outside its range.
    Range(&'static str),
    /// A value not of its declared type: null where none is admitted,
    /// a bool other than 0 or 1, a bitmap bit past the last value, a
    /// number past its width.
    Value(&'static str),
    /// Text or bytes past their declared bound.
    TooLong,
    /// Text that is not UTF-8.
    Utf8,
    /// No such statement, or not one this frame may call.
    Statement,
    /// A parameter or item the schema's validation does not produce.
    Schema,
    /// The caller's buffer cannot hold the frame.
    Space,
    /// A well-formed answer the request does not take.
    Unexpected(Kind),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Short => f.write_str("frame ends early"),
            WireError::Long => f.write_str("bytes after the frame's last field"),
            WireError::Length(n) => write!(f, "length {n} out of range"),
            WireError::Kind(k) => write!(f, "no frame of kind {k:#04x}"),
            WireError::Flags(b) => write!(f, "flags {b:#04x} undefined"),
            WireError::Zero => f.write_str("reserved field not zero"),
            WireError::Range(m) => write!(f, "out of range: {m}"),
            WireError::Value(m) => write!(f, "value: {m}"),
            WireError::TooLong => f.write_str("text or bytes past their bound"),
            WireError::Utf8 => f.write_str("text not UTF-8"),
            WireError::Statement => f.write_str("no such statement of this kind"),
            WireError::Schema => f.write_str("a schema validation does not produce"),
            WireError::Space => f.write_str("buffer too small"),
            WireError::Unexpected(k) => write!(f, "unexpected {k:?}"),
        }
    }
}

impl core::error::Error for WireError {}

/// A frame's head: its kind, flags and body length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub kind: Kind,
    pub flags: u8,
    pub body: usize,
}

impl Head {
    /// Read the first [`HEAD`] bytes of a frame, refusing a length out
    /// of range, an unknown kind, a nonzero reserved field and flags
    /// its kind does not define.
    pub fn parse(b: &[u8]) -> Result<Head, WireError> {
        let mut r = Reader::new(b);
        let length = r.u32()?;
        let kind = r.u8()?;
        let flags = r.u8()?;
        let zero = r.u16()?;
        if length < 4 || length as usize > FRAME_MAX {
            return Err(WireError::Length(length));
        }
        let kind = Kind::from_u8(kind).ok_or(WireError::Kind(kind))?;
        if zero != 0 {
            return Err(WireError::Zero);
        }
        if flags & !kind.flags() != 0 {
            return Err(WireError::Flags(flags));
        }
        Ok(Head {
            kind,
            flags,
            body: length as usize - 4,
        })
    }
}

/// A whole frame's head and body; its length must be the frame's.
pub fn split(frame: &[u8]) -> Result<(Head, &[u8]), WireError> {
    let head = Head::parse(frame)?;
    let body = frame.get(HEAD..).ok_or(WireError::Short)?;
    match body.len().cmp(&head.body) {
        core::cmp::Ordering::Less => Err(WireError::Short),
        core::cmp::Ordering::Greater => Err(WireError::Long),
        core::cmp::Ordering::Equal => Ok((head, body)),
    }
}

/// Reads fields from the front of a body.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(b: &'a [u8]) -> Self {
        Self { b, at: 0 }
    }

    pub(crate) fn at(&self) -> usize {
        self.at
    }

    pub(crate) fn left(&self) -> usize {
        self.b.len().saturating_sub(self.at)
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.at.checked_add(n).ok_or(WireError::Short)?;
        let s = self.b.get(self.at..end).ok_or(WireError::Short)?;
        self.at = end;
        Ok(s)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N], WireError> {
        <[u8; N]>::try_from(self.take(N)?).map_err(|_| WireError::Short)
    }

    pub(crate) fn array_ref<const N: usize>(&mut self) -> Result<&'a [u8; N], WireError> {
        <&[u8; N]>::try_from(self.take(N)?).map_err(|_| WireError::Short)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, WireError> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    pub(crate) fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// Everything left.
    pub(crate) fn rest(&mut self) -> &'a [u8] {
        let s = self.b.get(self.at..).unwrap_or_default();
        self.at = self.b.len();
        s
    }

    /// Refuse bytes left over.
    pub(crate) fn end(&self) -> Result<(), WireError> {
        if self.left() == 0 {
            Ok(())
        } else {
            Err(WireError::Long)
        }
    }

    /// A `len:u8` and that many bytes of UTF-8.
    fn message(&mut self) -> Result<&'a str, WireError> {
        let n = self.u8()?;
        core::str::from_utf8(self.take(usize::from(n))?).map_err(|_| WireError::Utf8)
    }
}

/// Writes one frame into a caller buffer: the head first, its length
/// word filled in by [`Writer::finish`]. A frame past the buffer or
/// past [`FRAME_MAX`] is [`WireError::Space`].
pub struct Writer<'b> {
    buf: &'b mut [u8],
    at: usize,
}

impl<'b> Writer<'b> {
    pub fn frame(buf: &'b mut [u8], kind: Kind, flags: u8) -> Result<Self, WireError> {
        if flags & !kind.flags() != 0 {
            return Err(WireError::Flags(flags));
        }
        let mut w = Self { buf, at: 0 };
        w.bytes(&[0, 0, 0, 0, kind as u8, flags, 0, 0])?;
        Ok(w)
    }

    /// Bytes the frame can still take.
    pub fn room(&self) -> usize {
        self.buf.len().min(BUF).saturating_sub(self.at)
    }

    /// The frame's bytes so far.
    pub fn len(&self) -> usize {
        self.at
    }

    pub fn is_empty(&self) -> bool {
        self.at <= HEAD
    }

    pub fn bytes(&mut self, b: &[u8]) -> Result<(), WireError> {
        if b.len() > self.room() {
            return Err(WireError::Space);
        }
        let end = self.at + b.len();
        self.buf
            .get_mut(self.at..end)
            .ok_or(WireError::Space)?
            .copy_from_slice(b);
        self.at = end;
        Ok(())
    }

    pub fn u8(&mut self, v: u8) -> Result<(), WireError> {
        self.bytes(&[v])
    }

    pub fn u16(&mut self, v: u16) -> Result<(), WireError> {
        self.bytes(&v.to_le_bytes())
    }

    pub fn u32(&mut self, v: u32) -> Result<(), WireError> {
        self.bytes(&v.to_le_bytes())
    }

    pub fn u64(&mut self, v: u64) -> Result<(), WireError> {
        self.bytes(&v.to_le_bytes())
    }

    fn message(&mut self, m: &str) -> Result<(), WireError> {
        let n = u8::try_from(m.len()).map_err(|_| WireError::Range("message"))?;
        self.u8(n)?;
        self.bytes(m.as_bytes())
    }

    /// Fill in the length word; the frame's length.
    pub fn finish(self) -> Result<usize, WireError> {
        let length = u32::try_from(self.at - 4).map_err(|_| WireError::Space)?;
        self.buf
            .get_mut(..4)
            .ok_or(WireError::Space)?
            .copy_from_slice(&length.to_le_bytes());
        Ok(self.at)
    }
}

fn range<T: PartialOrd>(v: T, lo: T, hi: T, what: &'static str) -> Result<T, WireError> {
    if v < lo || v > hi {
        Err(WireError::Range(what))
    } else {
        Ok(v)
    }
}

/// A transaction's identity and limits (DESIGN.md §12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxnHead {
    /// All zero: no receipt, for operations idempotent by construction.
    pub op_id: [u8; 16],
    /// The store epoch `Ready` gave.
    pub epoch: [u8; 16],
    /// At most 24 hours ahead of the store clock; part of the
    /// operation's identity, so a resend carries the original's.
    pub expires_ms: u64,
    /// 1 to 10,000 ms from the server's receipt, queueing included.
    pub deadline_ms: u32,
}

/// `Resolve`: the operation's id, and the epoch and expiry its `Txn`
/// carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolve {
    pub op_id: [u8; 16],
    pub epoch: [u8; 16],
    pub expires_ms: u64,
}

/// An admin request (DESIGN.md §16), framed with its body opaque: its
/// contents belong to the steps that build each one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admin {
    Stats,
    Checkpoint,
    Verify,
    Backup,
    Follow,
    Prepare,
    Activate,
    SetBarrier,
    Grow,
    Export,
}

impl Admin {
    pub fn kind(self) -> Kind {
        match self {
            Admin::Stats => Kind::Stats,
            Admin::Checkpoint => Kind::Checkpoint,
            Admin::Verify => Kind::Verify,
            Admin::Backup => Kind::Backup,
            Admin::Follow => Kind::Follow,
            Admin::Prepare => Kind::Prepare,
            Admin::Activate => Kind::Activate,
            Admin::SetBarrier => Kind::SetBarrier,
            Admin::Grow => Kind::Grow,
            Admin::Export => Kind::Export,
        }
    }

    fn of(kind: Kind) -> Option<Admin> {
        Some(match kind {
            Kind::Stats => Admin::Stats,
            Kind::Checkpoint => Admin::Checkpoint,
            Kind::Verify => Admin::Verify,
            Kind::Backup => Admin::Backup,
            Kind::Follow => Admin::Follow,
            Kind::Prepare => Admin::Prepare,
            Kind::Activate => Admin::Activate,
            Kind::SetBarrier => Admin::SetBarrier,
            Kind::Grow => Admin::Grow,
            Kind::Export => Admin::Export,
            _ => return None,
        })
    }
}

/// The calls of a `Txn` as they arrived, decoded again in order when
/// read, so that no table of offsets grows with the call count;
/// [`Request::decode`] checked them all.
#[derive(Clone, Copy, Debug)]
pub struct Calls<'a> {
    statements: &'a [Statement],
    params: &'a [Param],
    bytes: &'a [u8],
    n: u16,
}

/// One call of a `Txn`: a command's declaration index and its
/// arguments.
#[derive(Clone, Copy, Debug)]
pub struct Call<'a> {
    pub statement: u16,
    pub args: Args<'a>,
}

impl<'a> Calls<'a> {
    pub fn len(&self) -> usize {
        usize::from(self.n)
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// Their encoding, from the first call's statement on.
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Call `i`, decoding the calls before it.
    pub fn get(&self, i: usize) -> Option<Call<'a>> {
        self.iter().nth(i)
    }

    pub fn iter(&self) -> impl Iterator<Item = Call<'a>> + 'a {
        let (statements, params) = (self.statements, self.params);
        let mut r = Reader::new(self.bytes);
        let mut left = self.len();
        // Ended at the first call that does not decode: past it the
        // bytes are misaligned.
        core::iter::from_fn(move || {
            left = left.checked_sub(1)?;
            let c = call(&mut r, statements, params, false).ok();
            if c.is_none() {
                left = 0;
            }
            c
        })
    }
}

/// The parameters of statement `st`, if it is a query (`query`) or a
/// command a role may call.
fn params_of<'a>(
    statements: &'a [Statement],
    params: &'a [Param],
    st: u16,
    query: bool,
) -> Result<&'a [Param], WireError> {
    let s = statements
        .get(usize::from(st))
        .ok_or(WireError::Statement)?;
    let ok = match s.body {
        Body::Query(_) => query,
        Body::Command(_) => !query && !s.migration,
    };
    if !ok {
        return Err(WireError::Statement);
    }
    params.get(s.params.range()).ok_or(WireError::Schema)
}

fn call<'a>(
    r: &mut Reader<'a>,
    statements: &'a [Statement],
    params: &'a [Param],
    query: bool,
) -> Result<Call<'a>, WireError> {
    let statement = r.u16()?;
    let ps = params_of(statements, params, statement, query)?;
    let args = Args::decode(ps, r)?;
    Ok(Call { statement, args })
}

/// The channels of a `Wait`, each with the counter it waits past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channels<'a> {
    bytes: &'a [u8],
}

impl<'a> Channels<'a> {
    pub fn len(&self) -> usize {
        self.bytes.len() / 9
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Channel `i`'s declaration index and the counter it waits past.
    pub fn get(&self, i: usize) -> Option<(u8, u64)> {
        let at = i.checked_mul(9)?;
        let b = self.bytes.get(at..at.checked_add(9)?)?;
        let mut r = Reader::new(b);
        Some((r.u8().ok()?, r.u64().ok()?))
    }

    pub fn iter(&self) -> impl Iterator<Item = (u8, u64)> + 'a {
        let s = *self;
        (0..s.len()).map_while(move |i| s.get(i))
    }
}

/// `Woken`'s counters, in the order the `Wait` named their channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counters<'a> {
    bytes: &'a [u8],
}

impl<'a> Counters<'a> {
    pub fn len(&self) -> usize {
        self.bytes.len() / 8
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<u64> {
        let at = i.checked_mul(8)?;
        let b = self.bytes.get(at..at.checked_add(8)?)?;
        Some(u64::from_le_bytes(<[u8; 8]>::try_from(b).ok()?))
    }

    pub fn iter(&self) -> impl Iterator<Item = u64> + 'a {
        let s = *self;
        (0..s.len()).map_while(move |i| s.get(i))
    }
}

/// A request as the server reads it.
#[derive(Clone, Copy, Debug)]
pub enum Request<'a> {
    Hello {
        protocol: u16,
        digest: &'a [u8; 32],
        name: &'a str,
    },
    Begin {
        max_age_ms: u32,
    },
    End,
    Query {
        statement: u16,
        args: Args<'a>,
        continuation: Option<&'a [u8]>,
    },
    Txn {
        head: TxnHead,
        calls: Calls<'a>,
    },
    Resolve(Resolve),
    BlobBegin {
        length: u64,
        sha256: &'a [u8; 32],
        timeout_ms: u32,
    },
    BlobData(&'a [u8]),
    BlobEnd,
    BlobRead {
        handle: &'a [u8; 32],
        offset: u64,
        length: u32,
    },
    Wait {
        channels: Channels<'a>,
        timeout_ms: u32,
    },
    Now,
    Admin {
        admin: Admin,
        body: &'a [u8],
    },
}

fn txn_head(r: &mut Reader<'_>) -> Result<TxnHead, WireError> {
    Ok(TxnHead {
        op_id: r.array()?,
        epoch: r.array()?,
        expires_ms: r.u64()?,
        deadline_ms: range(r.u32()?, 1, TXN_DEADLINE_MAX_MS, "deadline")?,
    })
}

fn put_txn_head(w: &mut Writer<'_>, h: &TxnHead) -> Result<(), WireError> {
    range(h.deadline_ms, 1, TXN_DEADLINE_MAX_MS, "deadline")?;
    w.bytes(&h.op_id)?;
    w.bytes(&h.epoch)?;
    w.u64(h.expires_ms)?;
    w.u32(h.deadline_ms)
}

fn name(n: &str) -> Result<(), WireError> {
    if n.len() > NAME_MAX {
        return Err(WireError::Range("name"));
    }
    Ok(())
}

impl<'a> Request<'a> {
    /// Decode a request's body, its calls' arguments by `schema`'s
    /// parameters.
    pub fn decode(head: Head, body: &'a [u8], schema: &'a Schema<'_>) -> Result<Self, WireError> {
        if !head.kind.is_request() {
            return Err(WireError::Unexpected(head.kind));
        }
        if body.len() != head.body {
            return Err(WireError::Short);
        }
        let mut r = Reader::new(body);
        let req = match head.kind {
            Kind::Hello => {
                let protocol = r.u16()?;
                let digest = r.array_ref()?;
                let name = r.message()?;
                self::name(name)?;
                Request::Hello {
                    protocol,
                    digest,
                    name,
                }
            }
            Kind::Begin => Request::Begin {
                max_age_ms: range(r.u32()?, 1, SNAPSHOT_AGE_MAX_MS, "snapshot age")?,
            },
            Kind::End => Request::End,
            Kind::Query => {
                let c = call(&mut r, schema.statements(), schema.params(), true)?;
                let continuation = if head.flags & FLAG_CONTINUATION != 0 {
                    let c = r.rest();
                    range(c.len(), 1, CONTINUATION_MAX, "continuation")?;
                    Some(c)
                } else {
                    None
                };
                Request::Query {
                    statement: c.statement,
                    args: c.args,
                    continuation,
                }
            }
            Kind::Txn => {
                let head = txn_head(&mut r)?;
                let n = range(r.u16()?, 1, CALLS_MAX as u16, "calls")?;
                let start = r.at();
                for _ in 0..n {
                    call(&mut r, schema.statements(), schema.params(), false)?;
                }
                Request::Txn {
                    head,
                    calls: Calls {
                        statements: schema.statements(),
                        params: schema.params(),
                        bytes: body.get(start..r.at()).ok_or(WireError::Short)?,
                        n,
                    },
                }
            }
            Kind::Resolve => Request::Resolve(Resolve {
                op_id: r.array()?,
                epoch: r.array()?,
                expires_ms: r.u64()?,
            }),
            Kind::BlobBegin => Request::BlobBegin {
                length: range(r.u64()?, 0, BLOB_MAX, "blob length")?,
                sha256: r.array_ref()?,
                timeout_ms: range(r.u32()?, 1, UPLOAD_TIMEOUT_MAX_MS, "upload timeout")?,
            },
            Kind::BlobData => {
                let d = r.rest();
                range(d.len(), 1, BLOB_DATA_MAX, "blob data")?;
                Request::BlobData(d)
            }
            Kind::BlobEnd => Request::BlobEnd,
            Kind::BlobRead => Request::BlobRead {
                handle: r.array_ref()?,
                offset: r.u64()?,
                length: range(r.u32()?, 1, BODY_MAX as u32, "read length")?,
            },
            Kind::Wait => {
                let n = range(r.u8()?, 1, WAIT_CHANNELS as u8, "channels")?;
                let bytes = r.take(usize::from(n) * 9)?;
                let channels = Channels { bytes };
                let mut last = None;
                for (c, _) in channels.iter() {
                    if usize::from(c) >= WAIT_CHANNELS || last.is_some_and(|l| c <= l) {
                        return Err(WireError::Range("channels ascending, below 64"));
                    }
                    last = Some(c);
                }
                Request::Wait {
                    channels,
                    timeout_ms: range(r.u32()?, 0, WAIT_MAX_MS, "wait")?,
                }
            }
            Kind::Now => Request::Now,
            kind => Request::Admin {
                admin: Admin::of(kind).ok_or(WireError::Unexpected(kind))?,
                body: r.rest(),
            },
        };
        r.end()?;
        Ok(req)
    }

    pub fn kind(&self) -> Kind {
        match self {
            Request::Hello { .. } => Kind::Hello,
            Request::Begin { .. } => Kind::Begin,
            Request::End => Kind::End,
            Request::Query { .. } => Kind::Query,
            Request::Txn { .. } => Kind::Txn,
            Request::Resolve(_) => Kind::Resolve,
            Request::BlobBegin { .. } => Kind::BlobBegin,
            Request::BlobData(_) => Kind::BlobData,
            Request::BlobEnd => Kind::BlobEnd,
            Request::BlobRead { .. } => Kind::BlobRead,
            Request::Wait { .. } => Kind::Wait,
            Request::Now => Kind::Now,
            Request::Admin { admin, .. } => admin.kind(),
        }
    }

    /// Encode into `buf`, arguments as they were decoded; the frame's
    /// length. A client encodes its own calls with [`encode_query`] and
    /// [`encode_txn`].
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize, WireError> {
        let flags = match self {
            Request::Query {
                continuation: Some(_),
                ..
            } => FLAG_CONTINUATION,
            _ => 0,
        };
        let mut w = Writer::frame(buf, self.kind(), flags)?;
        match *self {
            Request::Hello {
                protocol,
                digest,
                name,
            } => {
                self::name(name)?;
                w.u16(protocol)?;
                w.bytes(digest)?;
                w.message(name)?;
            }
            Request::Begin { max_age_ms } => {
                w.u32(range(max_age_ms, 1, SNAPSHOT_AGE_MAX_MS, "snapshot age")?)?
            }
            Request::End | Request::BlobEnd | Request::Now => {}
            Request::Query {
                statement,
                args,
                continuation,
            } => {
                w.u16(statement)?;
                w.bytes(args.bytes())?;
                if let Some(c) = continuation {
                    w.bytes(range_bytes(c, 1, CONTINUATION_MAX, "continuation")?)?;
                }
            }
            Request::Txn { head, calls } => {
                put_txn_head(&mut w, &head)?;
                w.u16(range(calls.n, 1, CALLS_MAX as u16, "calls")?)?;
                w.bytes(calls.bytes)?;
            }
            Request::Resolve(r) => {
                w.bytes(&r.op_id)?;
                w.bytes(&r.epoch)?;
                w.u64(r.expires_ms)?;
            }
            Request::BlobBegin {
                length,
                sha256,
                timeout_ms,
            } => {
                w.u64(range(length, 0, BLOB_MAX, "blob length")?)?;
                w.bytes(sha256)?;
                w.u32(range(
                    timeout_ms,
                    1,
                    UPLOAD_TIMEOUT_MAX_MS,
                    "upload timeout",
                )?)?;
            }
            Request::BlobData(d) => w.bytes(range_bytes(d, 1, BLOB_DATA_MAX, "blob data")?)?,
            Request::BlobRead {
                handle,
                offset,
                length,
            } => {
                w.bytes(handle)?;
                w.u64(offset)?;
                w.u32(range(length, 1, BODY_MAX as u32, "read length")?)?;
            }
            Request::Wait {
                channels,
                timeout_ms,
            } => {
                let n = range(channels.len(), 1, WAIT_CHANNELS, "channels")?;
                w.u8(n as u8)?;
                w.bytes(channels.bytes)?;
                w.u32(range(timeout_ms, 0, WAIT_MAX_MS, "wait")?)?;
            }
            Request::Admin { body, .. } => w.bytes(body)?,
        }
        w.finish()
    }
}

fn range_bytes<'b>(
    b: &'b [u8],
    lo: usize,
    hi: usize,
    what: &'static str,
) -> Result<&'b [u8], WireError> {
    range(b.len(), lo, hi, what)?;
    Ok(b)
}

/// Encode a call's `args` by its `params`, bare, as a `Query` or `Txn`
/// carries them after the statement; their length. This is also the
/// canonical encoding a request digest covers.
pub fn encode_args(buf: &mut [u8], params: &[Param], args: &[Arg<'_>]) -> Result<usize, WireError> {
    let mut w = Writer { buf, at: 0 };
    value::put_args(&mut w, params, args)?;
    Ok(w.at)
}

/// Encode a `Query` of statement `statement` with `args`, resuming
/// from `continuation` when one is given.
pub fn encode_query(
    buf: &mut [u8],
    schema: &Schema<'_>,
    statement: u16,
    args: &[Arg<'_>],
    continuation: Option<&[u8]>,
) -> Result<usize, WireError> {
    let params = params_of(schema.statements(), schema.params(), statement, true)?;
    let flags = if continuation.is_some() {
        FLAG_CONTINUATION
    } else {
        0
    };
    let mut w = Writer::frame(buf, Kind::Query, flags)?;
    w.u16(statement)?;
    value::put_args(&mut w, params, args)?;
    if let Some(c) = continuation {
        w.bytes(range_bytes(c, 1, CONTINUATION_MAX, "continuation")?)?;
    }
    w.finish()
}

/// Encode a `Txn` of `calls`, each a command a role may call.
pub fn encode_txn(
    buf: &mut [u8],
    schema: &Schema<'_>,
    head: &TxnHead,
    calls: &[CallIn<'_>],
) -> Result<usize, WireError> {
    let n = range(calls.len(), 1, CALLS_MAX, "calls")?;
    let mut w = Writer::frame(buf, Kind::Txn, 0)?;
    put_txn_head(&mut w, head)?;
    w.u16(u16::try_from(n).map_err(|_| WireError::Range("calls"))?)?;
    for c in calls {
        let params = params_of(schema.statements(), schema.params(), c.statement, false)?;
        w.u16(c.statement)?;
        value::put_args(&mut w, params, c.args)?;
    }
    w.finish()
}

/// Encode a `Wait` for `channels`, each a declaration index and the
/// counter it waits past, ascending by channel.
pub fn encode_wait(
    buf: &mut [u8],
    channels: &[(u8, u64)],
    timeout_ms: u32,
) -> Result<usize, WireError> {
    let n = range(channels.len(), 1, WAIT_CHANNELS, "channels")?;
    let mut w = Writer::frame(buf, Kind::Wait, 0)?;
    w.u8(n as u8)?;
    let mut last = None;
    for &(c, since) in channels {
        if usize::from(c) >= WAIT_CHANNELS || last.is_some_and(|l| c <= l) {
            return Err(WireError::Range("channels ascending, below 64"));
        }
        last = Some(c);
        w.u8(c)?;
        w.u64(since)?;
    }
    w.u32(range(timeout_ms, 0, WAIT_MAX_MS, "wait")?)?;
    w.finish()
}

/// Encode `Woken` with `counters`, one a channel the `Wait` named.
pub fn encode_woken(buf: &mut [u8], counters: &[u64]) -> Result<usize, WireError> {
    let n = range(counters.len(), 1, WAIT_CHANNELS, "channels")?;
    let mut w = Writer::frame(buf, Kind::Woken, 0)?;
    w.u8(n as u8)?;
    for c in counters {
        w.u64(*c)?;
    }
    w.finish()
}

/// What the server holds a client to (DESIGN.md §16, §18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The largest blob an upload may declare.
    pub blob_max: u64,
    /// `Begin`'s ceiling.
    pub snapshot_age_max_ms: u32,
    /// The deadline a statement runs under.
    pub statement_deadline_ms: u32,
    /// A transaction's deadline ceiling.
    pub txn_deadline_max_ms: u32,
    /// How long a connection may idle outside a snapshot.
    pub idle_ms: u32,
    /// The most distinct pages one transaction's program may read, half
    /// the server's cache frames: one more aborts it
    /// [`AbortReason::Footprint`] (DESIGN.md §12).
    pub txn_pages: u32,
}

/// `Hello`'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ready {
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    /// The catalog head's (DESIGN.md §15).
    pub schema_version: u64,
    pub commit_seq: u64,
    pub limits: Limits,
}

/// Why a request ran and stopped, definitely not applied (DESIGN.md
/// §12, "Outcomes").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortReason {
    /// A constraint: the schema's declared abort code, or 0 for an
    /// undeclared one (a unique key, a check, a foreign key, an
    /// overflow).
    Constraint(u16),
    /// A fixed transaction bound. Resending unchanged cannot help.
    Budget,
    /// The transaction's deadline, in the queue (call 0) or as it ran.
    Deadline,
    /// The store lacks room or an upload would need more than 64 extents.
    Space,
    /// Refused by a rule the frame cannot show: an expiry over 24 hours
    /// ahead, a spent ticket, a continuation not this call's, an upload
    /// whose length or digest differs.
    Invalid,
    /// Past its expiry, with no receipt.
    Expired,
    /// A `Resolve` fenced its operation.
    Abandoned,
    /// A receipt for its id is another operation's.
    Mismatch,
    /// It named another store epoch.
    EpochChanged,
    /// Its program reached more pages than `Ready`'s `txn_pages` or it
    /// alone exceeded the writer's cache, allocation or release limit
    /// during application (call 0). Do not resend it unchanged.
    Footprint,
    /// The page would exceed the snapshot's distinct blob handle limit.
    Handles,
    /// Only a transaction's storage reads for one send ran out.
    /// The cache may retain those pages for a bounded retry.
    ReadBudget,
}

impl AbortReason {
    fn byte(self) -> u8 {
        match self {
            AbortReason::Constraint(_) => 0,
            AbortReason::Budget => 1,
            AbortReason::Deadline => 2,
            AbortReason::Space => 3,
            AbortReason::Invalid => 4,
            AbortReason::Expired => 5,
            AbortReason::Abandoned => 6,
            AbortReason::Mismatch => 7,
            AbortReason::EpochChanged => 8,
            AbortReason::Footprint => 9,
            AbortReason::Handles => 10,
            AbortReason::ReadBudget => 11,
        }
    }

    /// Whether the abort names the call that stopped.
    pub fn has_call(self) -> bool {
        matches!(
            self,
            AbortReason::Constraint(_)
                | AbortReason::Budget
                | AbortReason::ReadBudget
                | AbortReason::Deadline
                | AbortReason::Footprint
        )
    }
}

/// An answer as the client reads it. Bodies borrow the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer<'a> {
    Ready(Ready),
    Snapshot {
        commit_seq: u64,
        now_ms: u64,
    },
    Ended,
    /// Rows by the query's items, decoded with [`Rows`].
    Rows(&'a [u8]),
    Done {
        partial: bool,
        rows: u32,
        work: u64,
        /// Opaque, present exactly when partial.
        continuation: &'a [u8],
    },
    Committed {
        commit_seq: u64,
        withheld: bool,
        result: &'a [u8],
    },
    Aborted {
        reason: AbortReason,
        call: u16,
    },
    Absent,
    Forgotten,
    Uploading,
    Ticket(&'a [u8; 32]),
    Bytes(&'a [u8]),
    Woken(Counters<'a>),
    Time(u64),
    Status(&'a [u8]),
    Stream(&'a [u8]),
    Busy(&'a str),
    Deadline,
    Denied(&'a str),
    TooLarge,
    Corrupt {
        blob: Option<(&'a [u8; 32], u64)>,
        message: &'a str,
    },
    Fatal(&'a str),
    SchemaChanged,
    Barrier,
}

impl<'a> Answer<'a> {
    pub fn decode(head: Head, body: &'a [u8]) -> Result<Self, WireError> {
        if head.kind.is_request() {
            return Err(WireError::Unexpected(head.kind));
        }
        if body.len() != head.body {
            return Err(WireError::Short);
        }
        let mut r = Reader::new(body);
        let flag = head.flags & 1 != 0;
        let a = match head.kind {
            Kind::Ready => Answer::Ready(Ready {
                store_id: r.array()?,
                store_epoch: r.array()?,
                schema_version: r.u64()?,
                commit_seq: r.u64()?,
                limits: Limits {
                    blob_max: range(r.u64()?, 0, BLOB_MAX, "blob_max")?,
                    snapshot_age_max_ms: range(r.u32()?, 1, SNAPSHOT_AGE_MAX_MS, "snapshot age")?,
                    statement_deadline_ms: range(
                        r.u32()?,
                        1,
                        STATEMENT_DEADLINE_MAX_MS,
                        "statement deadline",
                    )?,
                    txn_deadline_max_ms: range(r.u32()?, 1, TXN_DEADLINE_MAX_MS, "txn deadline")?,
                    idle_ms: r.u32()?,
                    txn_pages: range(r.u32()?, 1, TXN_PAGES_MAX, "txn pages")?,
                },
            }),
            Kind::Snapshot => Answer::Snapshot {
                commit_seq: r.u64()?,
                now_ms: r.u64()?,
            },
            Kind::Ended => Answer::Ended,
            Kind::Rows => {
                let b = r.rest();
                range(b.len(), 1, BODY_MAX, "rows")?;
                Answer::Rows(b)
            }
            Kind::Done => {
                let rows = range(r.u32()?, 0, ROWS_MAX, "rows")?;
                let work = r.u64()?;
                let continuation = r.rest();
                if flag {
                    range(continuation.len(), 1, CONTINUATION_MAX, "continuation")?;
                } else if !continuation.is_empty() {
                    return Err(WireError::Long);
                }
                Answer::Done {
                    partial: flag,
                    rows,
                    work,
                    continuation,
                }
            }
            Kind::Committed => {
                let commit_seq = r.u64()?;
                let result = r.rest();
                if flag && !result.is_empty() {
                    return Err(WireError::Long);
                }
                range(result.len(), 0, RESULT_MAX, "result")?;
                Answer::Committed {
                    commit_seq,
                    withheld: flag,
                    result,
                }
            }
            Kind::Aborted => {
                let reason = r.u8()?;
                let call = r.u16()?;
                let code = r.u16()?;
                let reason = match reason {
                    0 => AbortReason::Constraint(code),
                    1 => AbortReason::Budget,
                    2 => AbortReason::Deadline,
                    3 => AbortReason::Space,
                    4 => AbortReason::Invalid,
                    5 => AbortReason::Expired,
                    6 => AbortReason::Abandoned,
                    7 => AbortReason::Mismatch,
                    8 => AbortReason::EpochChanged,
                    9 => AbortReason::Footprint,
                    10 => AbortReason::Handles,
                    11 => AbortReason::ReadBudget,
                    _ => return Err(WireError::Range("abort reason")),
                };
                if code != 0 && !matches!(reason, AbortReason::Constraint(_)) {
                    return Err(WireError::Range("abort code"));
                }
                if (call != 0 && !reason.has_call()) || usize::from(call) >= CALLS_MAX {
                    return Err(WireError::Range("abort call"));
                }
                Answer::Aborted { reason, call }
            }
            Kind::Absent => Answer::Absent,
            Kind::Forgotten => Answer::Forgotten,
            Kind::Uploading => Answer::Uploading,
            Kind::Ticket => Answer::Ticket(r.array_ref()?),
            Kind::Bytes => Answer::Bytes(r.rest()),
            Kind::Woken => {
                let n = range(r.u8()?, 1, WAIT_CHANNELS as u8, "channels")?;
                Answer::Woken(Counters {
                    bytes: r.take(usize::from(n) * 8)?,
                })
            }
            Kind::Time => Answer::Time(r.u64()?),
            Kind::Status => Answer::Status(r.rest()),
            Kind::Stream => Answer::Stream(r.rest()),
            Kind::Busy => Answer::Busy(r.message()?),
            Kind::Deadline => Answer::Deadline,
            Kind::Denied => Answer::Denied(r.message()?),
            Kind::TooLarge => Answer::TooLarge,
            Kind::Corrupt => {
                let blob = if flag {
                    Some((r.array_ref()?, r.u64()?))
                } else {
                    None
                };
                Answer::Corrupt {
                    blob,
                    message: r.message()?,
                }
            }
            Kind::Fatal => Answer::Fatal(r.message()?),
            Kind::SchemaChanged => Answer::SchemaChanged,
            Kind::Barrier => Answer::Barrier,
            kind => return Err(WireError::Unexpected(kind)),
        };
        r.end()?;
        Ok(a)
    }

    pub fn kind(&self) -> Kind {
        match self {
            Answer::Ready(_) => Kind::Ready,
            Answer::Snapshot { .. } => Kind::Snapshot,
            Answer::Ended => Kind::Ended,
            Answer::Rows(_) => Kind::Rows,
            Answer::Done { .. } => Kind::Done,
            Answer::Committed { .. } => Kind::Committed,
            Answer::Aborted { .. } => Kind::Aborted,
            Answer::Absent => Kind::Absent,
            Answer::Forgotten => Kind::Forgotten,
            Answer::Uploading => Kind::Uploading,
            Answer::Ticket(_) => Kind::Ticket,
            Answer::Bytes(_) => Kind::Bytes,
            Answer::Woken(_) => Kind::Woken,
            Answer::Time(_) => Kind::Time,
            Answer::Status(_) => Kind::Status,
            Answer::Stream(_) => Kind::Stream,
            Answer::Busy(_) => Kind::Busy,
            Answer::Deadline => Kind::Deadline,
            Answer::Denied(_) => Kind::Denied,
            Answer::TooLarge => Kind::TooLarge,
            Answer::Corrupt { .. } => Kind::Corrupt,
            Answer::Fatal(_) => Kind::Fatal,
            Answer::SchemaChanged => Kind::SchemaChanged,
            Answer::Barrier => Kind::Barrier,
        }
    }

    /// Encode into `buf`; the frame's length. `Rows` copies rows the
    /// executor encoded, which the client checks by the query's items.
    pub fn encode(&self, buf: &mut [u8]) -> Result<usize, WireError> {
        let flags = match *self {
            Answer::Done { partial: true, .. }
            | Answer::Committed { withheld: true, .. }
            | Answer::Corrupt { blob: Some(_), .. } => 1,
            _ => 0,
        };
        let mut w = Writer::frame(buf, self.kind(), flags)?;
        match *self {
            Answer::Ready(r) => {
                let l = r.limits;
                w.bytes(&r.store_id)?;
                w.bytes(&r.store_epoch)?;
                w.u64(r.schema_version)?;
                w.u64(r.commit_seq)?;
                w.u64(range(l.blob_max, 0, BLOB_MAX, "blob_max")?)?;
                w.u32(range(
                    l.snapshot_age_max_ms,
                    1,
                    SNAPSHOT_AGE_MAX_MS,
                    "snapshot age",
                )?)?;
                w.u32(range(
                    l.statement_deadline_ms,
                    1,
                    STATEMENT_DEADLINE_MAX_MS,
                    "statement deadline",
                )?)?;
                w.u32(range(
                    l.txn_deadline_max_ms,
                    1,
                    TXN_DEADLINE_MAX_MS,
                    "txn deadline",
                )?)?;
                w.u32(l.idle_ms)?;
                w.u32(range(l.txn_pages, 1, TXN_PAGES_MAX, "txn pages")?)?;
            }
            Answer::Snapshot { commit_seq, now_ms } => {
                w.u64(commit_seq)?;
                w.u64(now_ms)?;
            }
            Answer::Ended
            | Answer::Absent
            | Answer::Forgotten
            | Answer::Uploading
            | Answer::Deadline
            | Answer::TooLarge
            | Answer::SchemaChanged
            | Answer::Barrier => {}
            Answer::Rows(b) => w.bytes(range_bytes(b, 1, BODY_MAX, "rows")?)?,
            Answer::Done {
                partial,
                rows,
                work,
                continuation,
            } => {
                w.u32(range(rows, 0, ROWS_MAX, "rows")?)?;
                w.u64(work)?;
                if partial {
                    w.bytes(range_bytes(
                        continuation,
                        1,
                        CONTINUATION_MAX,
                        "continuation",
                    )?)?;
                } else if !continuation.is_empty() {
                    return Err(WireError::Range("a continuation of a whole page"));
                }
            }
            Answer::Committed {
                commit_seq,
                withheld,
                result,
            } => {
                if withheld && !result.is_empty() {
                    return Err(WireError::Range("a withheld result"));
                }
                w.u64(commit_seq)?;
                w.bytes(range_bytes(result, 0, RESULT_MAX, "result")?)?;
            }
            Answer::Aborted { reason, call } => {
                if (call != 0 && !reason.has_call()) || usize::from(call) >= CALLS_MAX {
                    return Err(WireError::Range("abort call"));
                }
                w.u8(reason.byte())?;
                w.u16(call)?;
                w.u16(match reason {
                    AbortReason::Constraint(code) => code,
                    _ => 0,
                })?;
            }
            Answer::Ticket(id) => w.bytes(id)?,
            Answer::Bytes(b) => w.bytes(b)?,
            Answer::Woken(c) => {
                let n = range(c.len(), 1, WAIT_CHANNELS, "channels")?;
                w.u8(n as u8)?;
                w.bytes(c.bytes)?;
            }
            Answer::Time(t) => w.u64(t)?,
            Answer::Status(b) | Answer::Stream(b) => w.bytes(b)?,
            Answer::Busy(m) | Answer::Denied(m) | Answer::Fatal(m) => w.message(m)?,
            Answer::Corrupt { blob, message } => {
                if let Some((id, chunk)) = blob {
                    w.bytes(id)?;
                    w.u64(chunk)?;
                }
                w.message(message)?;
            }
        }
        w.finish()
    }

    /// One of the answers any request may get (DESIGN.md §16): `Busy`,
    /// `Deadline`, `Denied`, `TooLarge`, `Corrupt`, `Fatal`.
    pub fn is_common(&self) -> bool {
        matches!(
            self,
            Answer::Busy(_)
                | Answer::Deadline
                | Answer::Denied(_)
                | Answer::TooLarge
                | Answer::Corrupt { .. }
                | Answer::Fatal(_)
        )
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
pub(crate) mod tests;
