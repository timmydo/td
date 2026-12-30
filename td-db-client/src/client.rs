//! A blocking client over a connection its caller supplies (DESIGN.md
//! §16): one request outstanding, strict request and answer, every
//! answer checked against the request it answers.
//!
//! The caller dials and checks the socket (`td_fs::check_server_socket`)
//! and hands it over as a [`Transport`]; it computes the schema's
//! SHA-256 for [`Client::hello`] with td-primitives. The client holds
//! one frame buffer, taken from the caller's [`Budget`] when it is
//! made; no call allocates after that.
//!
//! A failure of the transport, or an answer that is malformed or not
//! one the request takes, leaves the connection's state unknown: the
//! client refuses every later call with [`Error::Closed`], and the
//! caller drops it and connects again.
//!
//! # Outcomes of a transaction
//!
//! [`Client::txn`] answers an [`Outcome`], and [`Outcome::class`] says
//! what the caller does next (DESIGN.md §12). A send is a *resend* when
//! it carries an operation an earlier send left [`Class::Resolve`]:
//! such an answer is definite about that request only.
//!
//! | Outcome | First send | Resend |
//! | --- | --- | --- |
//! | `Committed` | committed | committed |
//! | `Aborted(Abandoned)` | not applied | not applied |
//! | other `Aborted` | not applied | resolve |
//! | `Refused(Busy)` | retry | resolve |
//! | `Refused` `Denied`, `TooLarge`, `SchemaChanged` | not applied | resolve |
//! | any other `Refused` | resolve | resolve |
//! | `NotSent`, the request refused before sending | not applied | resolve |
//! | `NotSent`, the transport failed | retry | resolve |
//! | `Unknown` | resolve | resolve |
//!
//! *Retry* sends the same request again, on a new connection if this
//! one failed: this send applied nothing, and no earlier one exists.
//! On a resend nothing is retried, since an earlier send may have
//! committed: only `Resolve` says, and a fence it commits keeps the
//! earlier send from committing after. *Resolve* sends [`Client::resolve`] with
//! the operation's id, epoch and expiry, on a new connection if this
//! one failed; its answer is final but for [`Resolved::Lost`] and a
//! [`Refusal`], after which the caller resolves again. An operation
//! with an all-zero id has no receipt: an `Unknown` one is reconciled
//! from the application's own state.

use crate::schema::Schema;
use crate::wire::{
    self, AbortReason, Answer, Arg, CallIn, Head, Kind, Ready, Resolve, Row, Rows, Shape, TxnHead,
    WireError, BLOB_DATA_MAX, BODY_MAX, BUF, CONTINUATION_MAX, HEAD, PROTOCOL, ROWS_MAX,
};
use core::fmt;
use td_alloc::{Budget, BudgetVec};

/// Why a transport could not move bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// The peer closed the connection.
    Closed,
    /// A read or write timed out.
    TimedOut,
    /// Another failure; an OS error number, or 0.
    Failed(i32),
}

/// A connection to the server. A caller implements it over the stream
/// it dialed (a `UnixStream`, whose timeouts it sets).
pub trait Transport {
    /// Write all of `bytes`. `Ok` only once every byte was handed to
    /// the connection: an error means the frame was not wholly sent,
    /// so the server never acts on it.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError>;

    /// Fill all of `buf`.
    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError>;
}

/// An answer that refuses a request (DESIGN.md §16): the ones any
/// request may get, `SchemaChanged` and `Barrier`. The server's message,
/// if any, is [`Client::message`] until the next call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not run: a queue, slot or arena is full. Try again later.
    Busy,
    /// The request's deadline passed.
    Deadline,
    /// Not permitted: the role does not hold the statement, or the
    /// server does not speak the protocol.
    Denied,
    /// Past a server limit the frame's own bounds do not show.
    TooLarge,
    /// The store found damage, in a blob's chunk if named.
    Corrupt { blob: Option<([u8; 32], u64)> },
    /// The store failed.
    Fatal,
    /// The store's schema is no longer the one `Hello` presented:
    /// connect again with the new digest.
    SchemaChanged,
    /// The store was restored or imported and awaits the operator.
    Barrier,
}

impl Refusal {
    fn of(a: &Answer<'_>) -> Option<Refusal> {
        Some(match *a {
            Answer::Busy(_) => Refusal::Busy,
            Answer::Deadline => Refusal::Deadline,
            Answer::Denied(_) => Refusal::Denied,
            Answer::TooLarge => Refusal::TooLarge,
            Answer::Corrupt { blob, .. } => Refusal::Corrupt {
                blob: blob.map(|(id, chunk)| (*id, chunk)),
            },
            Answer::Fatal(_) => Refusal::Fatal,
            Answer::SchemaChanged => Refusal::SchemaChanged,
            Answer::Barrier => Refusal::Barrier,
            _ => return None,
        })
    }
}

/// Why a call failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The request was not wholly sent; the connection is unusable.
    Send(TransportError),
    /// The request was sent and its answer not wholly read; the
    /// connection is unusable.
    Receive(TransportError),
    /// The answer was malformed, or not one the request takes; the
    /// connection is unusable.
    Protocol(WireError),
    /// The request does not encode: an argument not of its parameter's
    /// type, a statement of the other kind, a field out of range.
    /// Nothing was sent.
    Request(WireError),
    /// The server refused the request.
    Refused(Refusal),
    /// The request ran and stopped: a query's constraint or bound, an
    /// upload or read the server refused.
    Aborted(AbortReason),
    /// An earlier failure left the connection unusable, or the call is
    /// out of order (a blob's data outside an upload).
    Closed,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Send(e) => write!(f, "send: {e:?}"),
            Error::Receive(e) => write!(f, "receive: {e:?}"),
            Error::Protocol(e) => write!(f, "protocol: {e}"),
            Error::Request(e) => write!(f, "request: {e}"),
            Error::Refused(r) => write!(f, "refused: {r:?}"),
            Error::Aborted(a) => write!(f, "aborted: {a:?}"),
            Error::Closed => f.write_str("connection closed"),
        }
    }
}

impl core::error::Error for Error {}

/// A query's continuation: opaque, carried back verbatim. Empty for a
/// query from its start; a partial page leaves the next page's.
#[derive(Clone, Copy)]
pub struct Continuation {
    len: u16,
    bytes: [u8; CONTINUATION_MAX],
}

impl Default for Continuation {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Continuation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Continuation({} bytes)", self.len)
    }
}

impl Continuation {
    pub const fn new() -> Self {
        Self {
            len: 0,
            bytes: [0; CONTINUATION_MAX],
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Take a token kept elsewhere, as one that outlived its connection.
    pub fn set(&mut self, bytes: &[u8]) -> Result<(), WireError> {
        let d = self
            .bytes
            .get_mut(..bytes.len())
            .ok_or(WireError::Range("continuation"))?;
        d.copy_from_slice(bytes);
        self.len = bytes.len() as u16;
        Ok(())
    }
}

/// A page's end (DESIGN.md §16, `Done`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Done {
    /// A `scan` or the storage reads cut the page: the continuation
    /// resumes it.
    pub partial: bool,
    pub rows: u32,
    /// Row visits taken.
    pub work: u64,
}

/// `Begin`'s snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub commit_seq: u64,
    pub now_ms: u64,
}

/// What a caller does after a transaction (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Committed,
    /// Definitely not applied.
    NotApplied,
    /// Not applied: send the same request again. Only a first send's.
    Retry,
    /// Unknown: resolve the operation.
    Resolve,
}

/// A transaction's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome<'a> {
    /// Durable at `commit_seq`; `result` is each call's return in
    /// order, checked by its command, read with [`wire::results`].
    Committed { commit_seq: u64, result: &'a [u8] },
    /// The transaction ran and stopped at call `call`, or was refused
    /// by a receipt rule.
    Aborted { reason: AbortReason, call: u16 },
    /// Refused before it ran: `Busy`, `Denied`, `TooLarge`,
    /// `SchemaChanged`.
    Refused(Refusal),
    /// Not wholly sent.
    NotSent(Error),
    /// Sent, and its fate is unknown: the answer was lost, malformed,
    /// or `Deadline`, `Corrupt` or `Fatal`.
    Unknown(Error),
}

impl Outcome<'_> {
    /// What to do next; `resend` when this send repeated an operation
    /// an earlier send left to resolve.
    pub fn class(&self, resend: bool) -> Class {
        match self {
            Outcome::Committed { .. } => Class::Committed,
            Outcome::Aborted {
                reason: AbortReason::Abandoned,
                ..
            } => Class::NotApplied,
            Outcome::Unknown(_) => Class::Resolve,
            // An earlier send may have committed: only its receipt or
            // fence says.
            _ if resend => Class::Resolve,
            Outcome::Refused(Refusal::Busy) => Class::Retry,
            Outcome::Refused(Refusal::Denied | Refusal::TooLarge | Refusal::SchemaChanged) => {
                Class::NotApplied
            }
            Outcome::Refused(_) => Class::Resolve,
            Outcome::NotSent(Error::Request(_)) => Class::NotApplied,
            Outcome::NotSent(_) => Class::Retry,
            Outcome::Aborted { .. } => Class::NotApplied,
        }
    }
}

/// `Resolve`'s answer (DESIGN.md §12).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolved<'a> {
    /// The operation committed; its result unless withheld, its role no
    /// longer holding every statement it called.
    Committed {
        commit_seq: u64,
        result: Option<&'a [u8]>,
    },
    /// `Abandoned`: a fence holds, and the operation never applies.
    /// `Mismatch`: another operation's receipt holds the id; nothing
    /// is proven of the one asked about.
    Aborted(AbortReason),
    /// Never applied, and now fenced.
    Absent,
    /// No proof either way: reconcile from application state.
    Forgotten,
    /// Refused: resolve again later.
    Refused(Refusal),
    /// Lost on the connection: resolve again, on a new one.
    Lost(Error),
}

/// Where the connection stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Open,
    /// An upload's bytes still to send.
    Uploading(u64),
    Broken,
}

/// A connection's client over `schema`, the one its `Hello` names.
pub struct Client<'s, T: Transport> {
    t: T,
    s: &'s Schema<'s>,
    buf: BudgetVec<u8>,
    state: State,
    /// The buffer holds this call's last answer, whole.
    answered: bool,
}

impl<'s, T: Transport> Client<'s, T> {
    /// A client over the connected `transport`, its frame buffer from
    /// `budget`.
    pub fn new(transport: T, schema: &'s Schema<'s>, budget: &Budget) -> Result<Self, Error> {
        let attach = Self::prepare(schema, budget)?;
        Ok(attach(transport))
    }

    /// Reserve the single frame before opening a connection. Attach the
    /// transport once, or drop the reservation if the dial fails.
    pub fn prepare(
        schema: &'s Schema<'s>,
        budget: &Budget,
    ) -> Result<impl FnOnce(T) -> Self, Error> {
        let buf =
            BudgetVec::filled(budget, BUF, 0).map_err(|_| Error::Request(WireError::Space))?;
        Ok(move |transport| Self {
            t: transport,
            s: schema,
            buf,
            state: State::Open,
            answered: false,
        })
    }

    pub fn schema(&self) -> &'s Schema<'s> {
        self.s
    }

    /// Give back the transport, as to close it.
    pub fn into_transport(self) -> T {
        self.t
    }

    /// The message of the last answer when it was a refusal that
    /// carries one, `Busy`, `Denied`, `Corrupt` or `Fatal`; empty
    /// otherwise. Valid until the next call.
    pub fn message(&self) -> &str {
        if !self.answered {
            return "";
        }
        let Some(head) = self.buf.get(..HEAD).and_then(|h| Head::parse(h).ok()) else {
            return "";
        };
        let body = self.buf.get(HEAD..HEAD + head.body).unwrap_or_default();
        match Answer::decode(head, body) {
            Ok(Answer::Busy(m) | Answer::Denied(m) | Answer::Fatal(m)) => m,
            Ok(Answer::Corrupt { message, .. }) => message,
            _ => "",
        }
    }

    /// A statement's declaration index, what a call names.
    pub fn statement(&self, name: &str) -> Option<u16> {
        self.s.statement(name)
    }

    /// The `limit` of a query, if it has one.
    pub fn limit(&self, statement: u16) -> Option<u32> {
        self.s.limit(statement)
    }

    /// Start a call: no answer yet, and the connection usable.
    fn open(&mut self) -> Result<(), Error> {
        self.answered = false;
        match self.state {
            State::Open => Ok(()),
            _ => Err(Error::Closed),
        }
    }

    fn send(&mut self, len: usize) -> Result<(), Error> {
        let frame = self
            .buf
            .get(..len)
            .ok_or(Error::Request(WireError::Space))?;
        self.t.write_all(frame).map_err(|e| {
            self.state = State::Broken;
            Error::Send(e)
        })
    }

    /// Read the next frame into the buffer; its head.
    fn receive(&mut self) -> Result<Head, Error> {
        self.answered = false;
        let r = (|| {
            let head = self.buf.get_mut(..HEAD).ok_or(Error::Closed)?;
            self.t.read_exact(head).map_err(Error::Receive)?;
            let h = Head::parse(head).map_err(Error::Protocol)?;
            if h.kind.is_request() {
                return Err(Error::Protocol(WireError::Unexpected(h.kind)));
            }
            let body = self
                .buf
                .get_mut(HEAD..HEAD + h.body)
                .ok_or(Error::Protocol(WireError::Length(h.body as u32)))?;
            self.t.read_exact(body).map_err(Error::Receive)?;
            Ok(h)
        })();
        match r {
            Ok(_) => self.answered = true,
            Err(_) => self.state = State::Broken,
        }
        r
    }

    /// The protocol error `e`: the connection is unusable.
    fn broken(&mut self, e: WireError) -> Error {
        self.state = State::Broken;
        Error::Protocol(e)
    }

    /// Send the frame in the buffer and read one answer; what `take`
    /// makes of it, or the refusal it is, or a protocol error.
    fn call<R>(
        &mut self,
        len: usize,
        refusals: &[Kind],
        take: impl FnOnce(Answer<'_>) -> Result<R, WireError>,
    ) -> Result<R, Error> {
        self.send(len)?;
        let h = self.receive()?;
        let body = self.buf.get(HEAD..HEAD + h.body).unwrap_or_default();
        let r = match Answer::decode(h, body) {
            Ok(a) if a.is_common() || refusals.contains(&a.kind()) => {
                Err(Error::Refused(Refusal::of(&a).ok_or(Error::Closed)?))
            }
            Ok(a) => take(a).map_err(Error::Protocol),
            Err(e) => Err(Error::Protocol(e)),
        };
        if let Err(Error::Protocol(_)) = r {
            self.state = State::Broken;
        }
        r
    }

    /// Present the schema's SHA-256, `digest`, and a name for the
    /// server's observation; the store's identity and limits.
    /// `SchemaChanged` says the store serves another schema; `Barrier`
    /// that it awaits the operator.
    pub fn hello(&mut self, digest: &[u8; 32], name: &str) -> Result<Ready, Error> {
        self.open()?;
        let req = wire::Request::Hello {
            protocol: PROTOCOL,
            digest,
            name,
        };
        let n = req.encode(&mut self.buf).map_err(Error::Request)?;
        let r = self.call(n, &[Kind::SchemaChanged, Kind::Barrier], |a| match a {
            Answer::Ready(r) => Ok(r),
            a => Err(WireError::Unexpected(a.kind())),
        });
        match r {
            // One that the server does not take it answers and closes
            // without reading, maybe before this was sent.
            Err(Error::Send(TransportError::Closed | TransportError::Failed(_)))
                if self.receive().is_ok_and(|h| {
                    let body = self.buf.get(HEAD..HEAD + h.body).unwrap_or_default();
                    matches!(Answer::decode(h, body), Ok(Answer::Busy(_)))
                }) =>
            {
                self.state = State::Broken;
                Err(Error::Refused(Refusal::Busy))
            }
            Err(e @ Error::Send(_)) => {
                self.answered = false;
                Err(e)
            }
            r => r,
        }
    }

    /// Pin a snapshot for the queries that follow, at most `max_age_ms`.
    pub fn begin(&mut self, max_age_ms: u32) -> Result<Snapshot, Error> {
        self.open()?;
        let n = wire::Request::Begin { max_age_ms }
            .encode(&mut self.buf)
            .map_err(Error::Request)?;
        self.call(n, &[], |a| match a {
            Answer::Snapshot { commit_seq, now_ms } => Ok(Snapshot { commit_seq, now_ms }),
            a => Err(WireError::Unexpected(a.kind())),
        })
    }

    /// Release the snapshot.
    pub fn end(&mut self) -> Result<(), Error> {
        self.simple(wire::Request::End, |a| match a {
            Answer::Ended => Ok(()),
            a => Err(WireError::Unexpected(a.kind())),
        })
    }

    /// The store clock now, in milliseconds: the server's wall clock,
    /// never behind the `now()` of the last commit a read can see, so
    /// the base for a transaction's `expires_ms`.
    pub fn now(&mut self) -> Result<u64, Error> {
        self.simple(wire::Request::Now, |a| match a {
            Answer::Time(t) => Ok(t),
            a => Err(WireError::Unexpected(a.kind())),
        })
    }

    fn simple<R>(
        &mut self,
        req: wire::Request<'_>,
        take: impl FnOnce(Answer<'_>) -> Result<R, WireError>,
    ) -> Result<R, Error> {
        self.open()?;
        let n = req.encode(&mut self.buf).map_err(Error::Request)?;
        self.call(n, &[], take)
    }

    /// Run query `statement` with `args`, from `cont` (empty for its
    /// start), each row to `sink`. A partial page leaves `cont` the
    /// next page's; a whole one empties it. A query that fails after
    /// rows reached `sink` gave an incomplete page: discard them.
    /// `Refused(Busy)` applied nothing. Most often its role's executors
    /// stayed in use through the server's wait for one (DESIGN.md §16):
    /// the client holds no clock and does not retry, and the caller
    /// sends it again after a pause of its own, within its own
    /// deadline. Within `begin`, a `message` of `snapshot expired` says
    /// the snapshot is past its age or revoked and the server has ended
    /// it, perhaps after rows reached `sink`: the query sent again
    /// would read a new snapshot of its own, so the caller starts its
    /// `begin` block again instead.
    pub fn query(
        &mut self,
        statement: u16,
        args: &[Arg<'_>],
        cont: &mut Continuation,
        sink: &mut dyn FnMut(Row<'_>),
    ) -> Result<Done, Error> {
        self.open()?;
        let shape = Shape::query(self.s, statement).map_err(Error::Request)?;
        let given = (!cont.is_empty()).then(|| cont.as_bytes());
        let n = wire::encode_query(&mut self.buf, self.s, statement, args, given)
            .map_err(Error::Request)?;
        self.send(n)?;
        let mut rows = 0u32;
        loop {
            let h = self.receive()?;
            let body = self.buf.get(HEAD..HEAD + h.body).unwrap_or_default();
            let a = match Answer::decode(h, body) {
                Ok(a) => a,
                Err(e) => return Err(self.broken_at(e)),
            };
            match a {
                Answer::Rows(b) => {
                    let page = match Rows::new(&shape, b) {
                        Ok(p) => p,
                        Err(e) => return Err(self.broken_at(e)),
                    };
                    let total = rows.saturating_add(page.total());
                    if total > ROWS_MAX || (shape.is_count() && total > 1) {
                        return Err(self.broken_at(WireError::Range("rows")));
                    }
                    rows = total;
                    for row in page {
                        sink(row);
                    }
                }
                Answer::Done {
                    partial,
                    rows: r,
                    work,
                    continuation,
                } => {
                    if r != rows {
                        return Err(self.broken_at(WireError::Range("rows")));
                    }
                    if cont.set(continuation).is_err() {
                        return Err(self.broken_at(WireError::Range("continuation")));
                    }
                    return Ok(Done {
                        partial,
                        rows,
                        work,
                    });
                }
                Answer::Aborted { reason, call } => {
                    let ok = matches!(
                        reason,
                        AbortReason::Constraint(_)
                            | AbortReason::Budget
                            | AbortReason::Invalid
                            | AbortReason::Handles
                    );
                    if !ok || call != 0 {
                        return Err(self.broken_at(WireError::Unexpected(Kind::Aborted)));
                    }
                    return Err(Error::Aborted(reason));
                }
                a if a.is_common() || a.kind() == Kind::SchemaChanged => {
                    return Err(Error::Refused(Refusal::of(&a).ok_or(Error::Closed)?));
                }
                a => {
                    let k = a.kind();
                    return Err(self.broken_at(WireError::Unexpected(k)));
                }
            }
        }
    }

    fn broken_at(&mut self, e: WireError) -> Error {
        self.broken(e)
    }

    /// Send one transaction of `calls` (DESIGN.md §12) and classify its
    /// answer.
    pub fn txn(&mut self, head: &TxnHead, calls: &[CallIn<'_>]) -> Outcome<'_> {
        if let Err(e) = self.open() {
            return Outcome::NotSent(e);
        }
        let n = match wire::encode_txn(&mut self.buf, self.s, head, calls) {
            Ok(n) => n,
            Err(e) => return Outcome::NotSent(Error::Request(e)),
        };
        if let Err(e) = self.send(n) {
            return Outcome::NotSent(e);
        }
        let h = match self.receive() {
            Ok(h) => h,
            Err(e) => return Outcome::Unknown(e),
        };
        let schema = self.s;
        let decided = {
            let body = self.buf.get(HEAD..HEAD + h.body).unwrap_or_default();
            match Answer::decode(h, body) {
                Ok(Answer::Committed {
                    commit_seq,
                    withheld: false,
                    result,
                }) => {
                    // `calls` encoded, so there are at most CALLS_MAX.
                    let mut ids = [0u16; wire::CALLS_MAX];
                    for (id, c) in ids.iter_mut().zip(calls) {
                        *id = c.statement;
                    }
                    let statements = ids.get(..calls.len()).unwrap_or_default();
                    wire::results(schema, statements, result, &mut |_, _| {}).map(|()| commit_seq)
                }
                Ok(Answer::Aborted { reason, call })
                    if reason != AbortReason::Handles && usize::from(call) < calls.len() =>
                {
                    return Outcome::Aborted { reason, call }
                }
                Ok(
                    a @ (Answer::Busy(_)
                    | Answer::Denied(_)
                    | Answer::TooLarge
                    | Answer::SchemaChanged),
                ) => match Refusal::of(&a) {
                    Some(r) => return Outcome::Refused(r),
                    None => Err(WireError::Unexpected(a.kind())),
                },
                Ok(a @ (Answer::Deadline | Answer::Corrupt { .. } | Answer::Fatal(_))) => {
                    match Refusal::of(&a) {
                        Some(r) => return Outcome::Unknown(Error::Refused(r)),
                        None => Err(WireError::Unexpected(a.kind())),
                    }
                }
                Ok(a) => Err(WireError::Unexpected(a.kind())),
                Err(e) => Err(e),
            }
        };
        match decided {
            Ok(commit_seq) => Outcome::Committed {
                commit_seq,
                result: self.buf.get(HEAD + 8..HEAD + h.body).unwrap_or_default(),
            },
            Err(e) => Outcome::Unknown(self.broken(e)),
        }
    }

    /// What became of operation `r.op_id` under this role (DESIGN.md
    /// §12), with the epoch and expiry its `Txn` carried.
    pub fn resolve(&mut self, r: &Resolve) -> Resolved<'_> {
        if let Err(e) = self.open() {
            return Resolved::Lost(e);
        }
        let n = match wire::Request::Resolve(*r).encode(&mut self.buf) {
            Ok(n) => n,
            Err(e) => return Resolved::Lost(Error::Request(e)),
        };
        if let Err(e) = self.send(n) {
            return Resolved::Lost(e);
        }
        let h = match self.receive() {
            Ok(h) => h,
            Err(e) => return Resolved::Lost(e),
        };
        let decided = {
            let body = self.buf.get(HEAD..HEAD + h.body).unwrap_or_default();
            match Answer::decode(h, body) {
                Ok(Answer::Committed {
                    commit_seq,
                    withheld,
                    ..
                }) => Ok((commit_seq, withheld)),
                Ok(Answer::Aborted {
                    reason: reason @ (AbortReason::Abandoned | AbortReason::Mismatch),
                    call: 0,
                }) => return Resolved::Aborted(reason),
                Ok(Answer::Absent) => return Resolved::Absent,
                Ok(Answer::Forgotten) => return Resolved::Forgotten,
                Ok(a) if a.is_common() => match Refusal::of(&a) {
                    Some(r) => return Resolved::Refused(r),
                    None => Err(WireError::Unexpected(a.kind())),
                },
                Ok(a) => Err(WireError::Unexpected(a.kind())),
                Err(e) => Err(e),
            }
        };
        match decided {
            Ok((commit_seq, withheld)) => Resolved::Committed {
                commit_seq,
                result: (!withheld)
                    .then(|| self.buf.get(HEAD + 8..HEAD + h.body).unwrap_or_default()),
            },
            Err(e) => Resolved::Lost(self.broken(e)),
        }
    }

    /// Wait until a counter of `channels`, each a channel's declaration
    /// index and the counter it waits past, ascending, moves past it,
    /// or `timeout_ms`; the counters into `counters`, in order.
    pub fn wait(
        &mut self,
        channels: &[(u8, u64)],
        timeout_ms: u32,
        counters: &mut [u64],
    ) -> Result<(), Error> {
        self.open()?;
        if counters.len() < channels.len() {
            return Err(Error::Request(WireError::Space));
        }
        let n = wire::encode_wait(&mut self.buf, channels, timeout_ms).map_err(Error::Request)?;
        self.call(n, &[], |a| match a {
            Answer::Woken(c) if c.len() == channels.len() => {
                for (d, v) in counters.iter_mut().zip(c.iter()) {
                    *d = v;
                }
                Ok(())
            }
            a => Err(WireError::Unexpected(a.kind())),
        })
    }

    /// Begin an upload of `length` bytes whose SHA-256 is `sha256`
    /// (DESIGN.md §11); send them with [`Client::blob_data`] and end
    /// with [`Client::blob_end`]. A store that grows holds the request
    /// until there is room, 9 s at most, so allow 10 s for the answer.
    /// [`AbortReason::Space`] means insufficient room or too many extents:
    /// grow the store or free contiguous space before retrying. Room a
    /// commit in progress, uploads (this client's own unlinked ones among
    /// them) or a checkpoint's releases hold is `Busy`.
    pub fn blob_begin(
        &mut self,
        length: u64,
        sha256: &[u8; 32],
        timeout_ms: u32,
    ) -> Result<(), Error> {
        self.open()?;
        let n = wire::Request::BlobBegin {
            length,
            sha256,
            timeout_ms,
        }
        .encode(&mut self.buf)
        .map_err(Error::Request)?;
        self.call(n, &[], |a| match a {
            Answer::Uploading => Ok(Ok(())),
            Answer::Aborted {
                reason: AbortReason::Space,
                call: 0,
            } => Ok(Err(Error::Aborted(AbortReason::Space))),
            a => Err(WireError::Unexpected(a.kind())),
        })??;
        self.state = State::Uploading(length);
        Ok(())
    }

    /// Send the upload's next bytes, at most 64 KiB; no answer.
    pub fn blob_data(&mut self, data: &[u8]) -> Result<(), Error> {
        self.answered = false;
        let State::Uploading(left) = self.state else {
            return Err(Error::Closed);
        };
        if data.is_empty() || data.len() > BLOB_DATA_MAX || data.len() as u64 > left {
            return Err(Error::Request(WireError::Range("blob data")));
        }
        let n = wire::Request::BlobData(data)
            .encode(&mut self.buf)
            .map_err(Error::Request)?;
        self.send(n)?;
        self.state = State::Uploading(left - data.len() as u64);
        Ok(())
    }

    /// End the upload; the blob's id, which a `blob` argument passes on
    /// this connection. A length or digest other than declared is
    /// [`AbortReason::Invalid`].
    pub fn blob_end(&mut self) -> Result<[u8; 32], Error> {
        self.answered = false;
        let State::Uploading(_) = self.state else {
            return Err(Error::Closed);
        };
        let n = wire::Request::BlobEnd
            .encode(&mut self.buf)
            .map_err(Error::Request)?;
        self.state = State::Open;
        self.call(n, &[], |a| match a {
            Answer::Ticket(id) => Ok(Ok(*id)),
            Answer::Aborted {
                reason: AbortReason::Invalid,
                call: 0,
            } => Ok(Err(Error::Aborted(AbortReason::Invalid))),
            a => Err(WireError::Unexpected(a.kind())),
        })?
    }

    /// Read up to `out.len()` bytes (at most a frame's body) of the
    /// blob a query on this connection's snapshot returned, from
    /// `offset`; how many. A `snapshot expired` refusal has ended the
    /// snapshot, as [`Client::query`] says.
    pub fn blob_read(
        &mut self,
        handle: &[u8; 32],
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        self.open()?;
        let want = out.len().min(BODY_MAX);
        let n = wire::Request::BlobRead {
            handle,
            offset,
            length: want as u32,
        }
        .encode(&mut self.buf)
        .map_err(Error::Request)?;
        self.call(n, &[], |a| match a {
            Answer::Bytes(b) if b.len() <= want => {
                let d = out.get_mut(..b.len()).ok_or(WireError::Long)?;
                d.copy_from_slice(b);
                Ok(Ok(b.len()))
            }
            Answer::Aborted {
                reason: AbortReason::Invalid,
                call: 0,
            } => Ok(Err(Error::Aborted(AbortReason::Invalid))),
            a => Err(WireError::Unexpected(a.kind())),
        })?
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
mod tests;
