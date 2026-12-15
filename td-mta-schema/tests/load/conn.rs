//! A role connection over the server's socket, as td-mta's storage
//! facade will hold one: snapshot reads that follow every page, and
//! write transactions sent with a receipt, uploads first, resent while
//! `Busy`, each one that commits logged for the model with the store
//! clock it ran at.

use crate::gen::Body;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db_client::client::{
    Client, Continuation, Error, Outcome, Refusal, Resolved, Transport, TransportError,
};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, AbortReason, Arg, CallIn, Resolve, TxnHead, BLOB_DATA_MAX};
use td_db_types::Value;

/// A value, owned: an argument or a decoded result item.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum V {
    N,
    B(bool),
    U(u64),
    T(i64),
    By(Vec<u8>),
    S(String),
    /// A blob argument: the transaction's upload at this index.
    Up(usize),
    /// A blob id read back.
    Hash([u8; 32]),
}

impl V {
    pub fn u(&self) -> u64 {
        match self {
            V::U(n) => *n,
            _ => 0,
        }
    }

    pub fn t(&self) -> i64 {
        match self {
            V::T(n) => *n,
            _ => 0,
        }
    }

    pub fn id(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        if let V::By(b) = self {
            if b.len() == 16 {
                out.copy_from_slice(b);
            }
        }
        out
    }

    fn of(v: Value<'_>) -> V {
        match v {
            Value::Null => V::N,
            Value::Bool(b) => V::B(b),
            Value::Uint(n) => V::U(n),
            Value::Int(n) | Value::Time(n) => V::T(n),
            Value::Bytes(b) => V::By(b.to_vec()),
            Value::Text(t) => V::S(t.to_string()),
            Value::Blob(b) => V::Hash(*b),
        }
    }

    /// As an argument, blob `i` being `blobs[i]`.
    pub fn value<'a>(&'a self, blobs: &'a [[u8; 32]]) -> Value<'a> {
        match self {
            V::N => Value::Null,
            V::B(b) => Value::Bool(*b),
            V::U(n) => Value::Uint(*n),
            V::T(n) => Value::Time(*n),
            V::By(b) => Value::Bytes(b),
            V::S(t) => Value::Text(t),
            V::Up(i) => blobs.get(*i).map_or(Value::Null, Value::Blob),
            V::Hash(h) => Value::Blob(h),
        }
    }
}

pub fn by(b: &[u8]) -> A {
    A::V(V::By(b.to_vec()))
}
pub fn u(n: u64) -> A {
    A::V(V::U(n))
}
pub fn t(n: i64) -> A {
    A::V(V::T(n))
}
pub fn s(x: &str) -> A {
    A::V(V::S(x.to_string()))
}
pub fn b(x: bool) -> A {
    A::V(V::B(x))
}
pub fn null() -> A {
    A::V(V::N)
}
pub fn up(i: usize) -> A {
    A::V(V::Up(i))
}
pub fn ids(xs: &[[u8; 16]]) -> A {
    A::Arr(xs.iter().map(|x| V::By(x.to_vec())).collect())
}

/// An argument: a value or an array.
#[derive(Clone, Debug)]
pub enum A {
    V(V),
    Arr(Vec<V>),
}

/// The values of each array argument, borrowed for encoding.
pub fn arrays<'a>(args: &'a [A], blobs: &'a [[u8; 32]]) -> Vec<Vec<Value<'a>>> {
    args.iter()
        .map(|x| match x {
            A::Arr(xs) => xs.iter().map(|v| v.value(blobs)).collect(),
            A::V(_) => Vec::new(),
        })
        .collect()
}

pub fn encode_args<'a>(
    args: &'a [A],
    arrays: &'a [Vec<Value<'a>>],
    blobs: &'a [[u8; 32]],
) -> Vec<Arg<'a>> {
    args.iter()
        .zip(arrays)
        .map(|(x, arr)| match x {
            A::V(v) => Arg::Value(v.value(blobs)),
            A::Arr(_) => Arg::Array(arr),
        })
        .collect()
}

/// The roles the workload connects as: td-mta's service logins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Frontend,
    Receive,
    Relay,
    Owner,
}

impl Role {
    pub const ALL: &'static [Role] = &[Role::Frontend, Role::Receive, Role::Relay, Role::Owner];

    pub fn name(self) -> &'static str {
        match self {
            Role::Frontend => "frontend",
            Role::Receive => "receive",
            Role::Relay => "relay",
            Role::Owner => "owner",
        }
    }
}

/// One write transaction: its calls, and the blobs its `V::Up`
/// arguments name, which it uploads first.
#[derive(Clone, Debug)]
pub struct Txn {
    pub role: Role,
    pub calls: Vec<(&'static str, Vec<A>)>,
    pub blobs: Vec<Body>,
}

impl Txn {
    pub fn new(role: Role) -> Self {
        Txn {
            role,
            calls: Vec::new(),
            blobs: Vec::new(),
        }
    }

    pub fn call(mut self, name: &'static str, args: Vec<A>) -> Self {
        self.calls.push((name, args));
        self
    }

    /// Add a blob: the argument naming it.
    pub fn blob(&mut self, b: Body) -> A {
        self.blobs.push(b);
        up(self.blobs.len() - 1)
    }
}

/// The harness's own last call of every logged transaction: its store
/// clock, which the model runs it at.
pub const CLOCK: &str = "load_clock";

/// A transaction that committed, as the model replays it.
#[derive(Clone, Debug)]
pub struct Committed {
    pub seq: u64,
    pub now_ms: i64,
    pub txn: Txn,
}

/// A transaction whose fate the server's death left unknown.
#[derive(Clone, Debug)]
pub struct InFlight {
    pub op_id: [u8; 16],
    pub epoch: [u8; 16],
    pub expires_ms: u64,
    pub txn: Txn,
}

/// What the workload's connections share: the log of commits and of
/// transactions in flight when the server went, and counters.
#[derive(Default)]
pub struct Log {
    pub committed: Mutex<Vec<Committed>>,
    pub in_flight: Mutex<Vec<InFlight>>,
    /// Whether to keep commits for a model: the timing runs do not.
    pub keep: bool,
    pub busy: AtomicU64,
    pub commits: AtomicU64,
    pub longest_busy_ms: AtomicU64,
    /// Transactions resent after a `ReadBudget` abort.
    pub budget_retries: AtomicU64,
    /// Connections replaced to drop an abandoned transaction's tickets.
    pub abandoned: AtomicU64,
}

impl Log {
    pub fn new(keep: bool) -> Arc<Log> {
        Arc::new(Log {
            keep,
            ..Log::default()
        })
    }
}

/// Why a connection's request did not finish.
#[derive(Debug)]
pub enum Fail {
    /// The server went away: expected in a crash soak.
    Gone(String),
    /// Anything else: a finding.
    Wrong(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Gone(m) => write!(f, "server gone: {m}"),
            Fail::Wrong(m) => write!(f, "{m}"),
        }
    }
}

/// A connection the server's death broke: refused or closed, not a
/// read that timed out, which is a hang.
fn lost(e: &Error) -> bool {
    match e {
        Error::Send(_) | Error::Closed => true,
        Error::Receive(t) => !matches!(t, TransportError::TimedOut),
        _ => false,
    }
}

fn gone_or_wrong(what: &str, e: &Error) -> Fail {
    match e {
        e if lost(e) => Fail::Gone(format!("{what}: {e}")),
        _ => Fail::Wrong(format!("{what}: {e}")),
    }
}

/// How long a transaction may be answered `Busy` before that is a
/// finding: a Busy storm.
pub const BUSY_LIMIT: Duration = Duration::from_secs(120);

/// How often a transaction is resent after a `ReadBudget` abort before
/// that is a finding. td-db's writer aborts a transaction's 257th
/// cache miss before it reads, keeping the pages it loaded, so that
/// a resend proceeds (td-db DESIGN.md §12): each resend may load
/// 256 more, and past half the cache's frames, 4,096 pages at the
/// default, it ends `Footprint`, a finding, so 16 sends, 15 resends,
/// reach one end or the other on a quiet store. Other bounds
/// terminate the request immediately.
pub const BUDGET_RETRIES: u32 = 16;

pub struct Sock(pub UnixStream);

impl Transport for Sock {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.0
            .write_all(bytes)
            .map_err(|e| TransportError::Failed(e.raw_os_error().unwrap_or(0)))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.0.read_exact(buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => TransportError::Closed,
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                TransportError::TimedOut
            }
            _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
        })
    }
}

/// A commit's returned rows, as (call, row).
pub type Rows = Vec<(u16, Vec<V>)>;

/// How a transaction ended.
#[derive(Debug)]
pub enum End {
    /// Committed: each returning call's rows, as (call, row).
    Committed(Rows),
    /// A guard: the call and its abort code.
    Refused(u16, u16),
}

pub struct Conn<'s> {
    role: Role,
    run: PathBuf,
    schema: &'s Schema<'s>,
    digest: [u8; 32],
    budget: &'s Budget,
    c: Client<'s, Sock>,
    pub epoch: [u8; 16],
    now_ms: u64,
    at: Instant,
    tag: [u8; 8],
    next: u64,
    log: Arc<Log>,
    buf: Vec<u8>,
    /// Tickets uploaded for a transaction that did not commit, which a
    /// resend from a new snapshot passes again, with when each was.
    unspent: Vec<(Body, [u8; 32], Instant)>,
}

/// The upload timeout asked for, which the server holds an unlinked
/// ticket for against the connection's uploads.
const UPLOAD_MS: u32 = 300_000;
/// How long a staged ticket is passed again: well inside its timeout.
const TICKET_KEEP: Duration = Duration::from_secs(240);

pub fn connect<'s>(
    run: &Path,
    role: Role,
    schema: &'s Schema<'s>,
    digest: &[u8; 32],
    log: &Arc<Log>,
    budget: &'s Budget,
) -> Result<Conn<'s>, Fail> {
    let path = run.join(role.name()).join("socket");
    let st = UnixStream::connect(&path).map_err(|e| Fail::Gone(format!("connect: {e}")))?;
    st.set_read_timeout(Some(Duration::from_secs(60)))
        .map_err(|e| Fail::Wrong(format!("socket: {e}")))?;
    let mut c =
        Client::new(Sock(st), schema, budget).map_err(|e| Fail::Wrong(format!("client: {e}")))?;
    let ready = c
        .hello(digest, "td-mta-load")
        .map_err(|e| gone_or_wrong("Hello", &e))?;
    let now_ms = c.now().map_err(|e| gone_or_wrong("Now", &e))?;
    let mut tag = [0u8; 8];
    td_primitives::random::fill(&mut tag).map_err(|_| Fail::Wrong("no random source".into()))?;
    Ok(Conn {
        role,
        run: run.to_path_buf(),
        schema,
        digest: *digest,
        budget,
        c,
        epoch: ready.store_epoch,
        now_ms,
        at: Instant::now(),
        tag,
        next: 0,
        log: log.clone(),
        buf: Vec::new(),
        unspent: Vec::new(),
    })
}

impl<'s> Conn<'s> {
    /// Give up the tickets of a transaction that will not be sent
    /// again. The server holds an unlinked ticket against the
    /// connection's uploads until a commit links it, it expires or the
    /// connection closes, so a new connection replaces this one.
    pub fn abandon(&mut self) -> Result<(), Fail> {
        if self.unspent.is_empty() {
            return Ok(());
        }
        *self = connect(
            &self.run,
            self.role,
            self.schema,
            &self.digest,
            &self.log,
            self.budget,
        )?;
        self.log.abandoned.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// A request answered after `Busy`: the longest such wait.
    fn busy_over(&self, since: Option<Instant>) {
        if let Some(b) = since {
            let ms = u64::try_from(b.elapsed().as_millis()).unwrap_or(0);
            self.log.longest_busy_ms.fetch_max(ms, Ordering::Relaxed);
        }
    }

    fn st(&self, name: &str) -> Result<u16, Fail> {
        self.c
            .statement(name)
            .ok_or_else(|| Fail::Wrong(format!("no statement {name}")))
    }

    /// The store clock as this connection last learned it, moved on by
    /// the time since.
    pub fn clock_ms(&self) -> u64 {
        self.now_ms + u64::try_from(self.at.elapsed().as_millis()).unwrap_or(0)
    }

    /// A snapshot for the reads that follow; its clock.
    pub fn begin(&mut self) -> Result<i64, Fail> {
        let s = self
            .c
            .begin(30_000)
            .map_err(|e| gone_or_wrong("Begin", &e))?;
        Ok(s.now_ms as i64)
    }

    pub fn end(&mut self) -> Result<(), Fail> {
        self.c.end().map_err(|e| gone_or_wrong("End", &e))
    }

    /// The server's last commit, from a fresh snapshot.
    pub fn commit_seq(&mut self) -> Result<u64, Fail> {
        let s = self
            .c
            .begin(30_000)
            .map_err(|e| gone_or_wrong("Begin", &e))?;
        self.end()?;
        Ok(s.commit_seq)
    }

    /// One query's page from `cont`: whether partial, and its rows.
    pub fn page(
        &mut self,
        name: &str,
        args: &[A],
        cont: &mut Continuation,
        rows: &mut Vec<Vec<V>>,
    ) -> Result<bool, Fail> {
        let st = self.st(name)?;
        let arrays = arrays(args, &[]);
        let a = encode_args(args, &arrays, &[]);
        let mut busy_since: Option<Instant> = None;
        loop {
            let start = rows.len();
            let r = self.c.query(st, &a, cont, &mut |row| {
                rows.push(
                    (0..row.len())
                        .filter_map(|i| row.get(i))
                        .map(V::of)
                        .collect(),
                );
            });
            match r {
                Ok(d) => {
                    self.busy_over(busy_since);
                    return Ok(d.partial);
                }
                Err(Error::Refused(Refusal::Busy)) => {
                    rows.truncate(start);
                    self.log.busy.fetch_add(1, Ordering::Relaxed);
                    let since = *busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > BUSY_LIMIT {
                        return Err(Fail::Wrong(format!(
                            "a Busy storm: {name} answered Busy for {} s",
                            since.elapsed().as_secs()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => return Err(gone_or_wrong(name, &e)),
            }
        }
    }

    /// Every row of a query, following its partial pages.
    pub fn rows(&mut self, name: &str, args: &[A]) -> Result<Vec<Vec<V>>, Fail> {
        let mut out = Vec::new();
        let mut cont = Continuation::new();
        while self.page(name, args, &mut cont, &mut out)? {}
        Ok(out)
    }

    /// Bytes of a blob a query in this snapshot returned, from `offset`.
    pub fn blob_read(
        &mut self,
        handle: &[u8; 32],
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, Fail> {
        self.c
            .blob_read(handle, offset, out)
            .map_err(|e| gone_or_wrong("BlobRead", &e))
    }

    fn upload(&mut self, body: &Body) -> Result<[u8; 32], Fail> {
        let mut data = std::mem::take(&mut self.buf);
        body.bytes(&mut data);
        let digest = td_db::checksum::sha256(&data);
        let e = |e: Error| gone_or_wrong("an upload", &e);
        let mut busy_since: Option<Instant> = None;
        let r = loop {
            // Every upload slot of the store taken: `Busy`, sent again.
            match self.c.blob_begin(data.len() as u64, &digest, UPLOAD_MS) {
                Err(Error::Refused(Refusal::Busy)) => {
                    self.log.busy.fetch_add(1, Ordering::Relaxed);
                    let since = *busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > BUSY_LIMIT {
                        break Err(Fail::Wrong(format!(
                            "a Busy storm: an upload answered Busy for {} s",
                            since.elapsed().as_secs()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(3));
                    continue;
                }
                Err(x) => break Err(e(x)),
                Ok(()) => self.busy_over(busy_since),
            }
            let sent = data
                .chunks(BLOB_DATA_MAX)
                .try_for_each(|chunk| self.c.blob_data(chunk).map_err(e));
            break sent.and_then(|()| self.c.blob_end().map_err(e));
        };
        self.buf = data;
        r
    }

    /// Upload `blobs` now, for a transaction sent later on this
    /// connection, so that uploads overlap another's commit.
    pub fn stage(&mut self, blobs: &[Body]) -> Result<(), Fail> {
        // A ticket near its timeout is uploaded again rather than sent.
        self.unspent.retain(|(_, _, at)| at.elapsed() < TICKET_KEEP);
        for b in blobs {
            if !self.unspent.iter().any(|(x, _, _)| x == b) {
                let t = self.upload(b)?;
                self.unspent.push((*b, t, Instant::now()));
            }
        }
        Ok(())
    }

    /// Send `txn` with a receipt, its blobs uploaded first and the
    /// clock call last; resent while `Busy`. A commit is logged; a send
    /// the server's death left unknown is logged in flight and is
    /// `Gone`.
    pub fn txn(&mut self, txn: &Txn) -> Result<End, Fail> {
        if txn.role != self.role {
            return Err(Fail::Wrong(format!(
                "a {} Txn on a {} connection",
                txn.role.name(),
                self.role.name()
            )));
        }
        self.stage(&txn.blobs)?;
        let mut tickets = Vec::with_capacity(txn.blobs.len());
        for b in &txn.blobs {
            let kept = self
                .unspent
                .iter()
                .find(|(x, _, _)| x == b)
                .map(|(_, t, _)| *t);
            tickets.push(kept.ok_or_else(|| Fail::Wrong("a staged ticket lost".into()))?);
        }
        let clock_args: Vec<A> = Vec::new();
        let mut sts = Vec::with_capacity(txn.calls.len() + 1);
        for (name, _) in &txn.calls {
            sts.push(self.st(name)?);
        }
        sts.push(self.st(CLOCK)?);
        let all: Vec<&[A]> = txn
            .calls
            .iter()
            .map(|(_, a)| a.as_slice())
            .chain(std::iter::once(clock_args.as_slice()))
            .collect();
        let arrays: Vec<Vec<Value<'_>>> = all.iter().flat_map(|a| arrays(a, &tickets)).collect();
        // `arrays` is flat: each call's slice of it.
        let mut at = 0;
        let mut args: Vec<Vec<Arg<'_>>> = Vec::with_capacity(all.len());
        for a in &all {
            let mine = &arrays[at..at + a.len()];
            at += a.len();
            args.push(encode_args(a, mine, &tickets));
        }
        let calls: Vec<CallIn<'_>> = sts
            .iter()
            .zip(&args)
            .map(|(st, a)| CallIn {
                statement: *st,
                args: a,
            })
            .collect();
        self.next += 1;
        let mut op_id = [0u8; 16];
        op_id[..8].copy_from_slice(&self.tag);
        op_id[8..].copy_from_slice(&self.next.to_be_bytes());
        let expiry = |now| {
            td_mta_schema::receipt_expiry_ms(now)
                .ok_or_else(|| Fail::Wrong("transaction expiry overflow".into()))
        };
        let mut head = TxnHead {
            op_id,
            epoch: self.epoch,
            expires_ms: expiry(self.clock_ms())?,
            deadline_ms: 10_000,
        };
        let mut busy_since: Option<Instant> = None;
        let mut budget_retries = 0;
        let schema = self.c.schema();
        loop {
            let outcome = self.c.txn(&head, &calls);
            match outcome {
                Outcome::Committed { commit_seq, result } => {
                    let mut rows = Vec::new();
                    wire::results(schema, &sts, result, &mut |call, r| {
                        rows.push((
                            call,
                            (0..r.len()).filter_map(|i| r.get(i)).map(V::of).collect(),
                        ));
                    })
                    .map_err(|_| Fail::Wrong("a result that does not decode".into()))?;
                    self.unspent.retain(|(b, _, _)| !txn.blobs.contains(b));
                    self.committed(commit_seq, &mut rows, txn, busy_since)?;
                    return Ok(End::Committed(rows));
                }
                Outcome::Aborted {
                    reason: AbortReason::Constraint(code),
                    call,
                } => {
                    self.busy_over(busy_since);
                    return Ok(End::Refused(call, code));
                }
                Outcome::Aborted {
                    reason: AbortReason::ReadBudget,
                    ..
                } if budget_retries < BUDGET_RETRIES => {
                    // A new operation: nothing of the aborted one
                    // applied. A Busy wait before it ended when it ran.
                    self.busy_over(busy_since.take());
                    budget_retries += 1;
                    self.log.budget_retries.fetch_add(1, Ordering::Relaxed);
                    self.next += 1;
                    head.op_id[8..].copy_from_slice(&self.next.to_be_bytes());
                    head.expires_ms = expiry(self.clock_ms())?;
                }
                Outcome::Aborted { reason, call } => {
                    return Err(Fail::Wrong(format!(
                        "{} aborted {reason:?} at call {call}",
                        txn.calls.first().map_or("", |c| c.0)
                    )))
                }
                Outcome::Refused(Refusal::Busy) => {
                    self.log.busy.fetch_add(1, Ordering::Relaxed);
                    let since = *busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > BUSY_LIMIT {
                        return Err(Fail::Wrong(format!(
                            "a Busy storm: {} answered Busy for {} s",
                            txn.calls.first().map_or("", |c| c.0),
                            since.elapsed().as_secs()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(3));
                }
                Outcome::Refused(r) => return Err(Fail::Wrong(format!("Txn refused {r:?}"))),
                Outcome::NotSent(Error::Request(e)) => {
                    return Err(Fail::Wrong(format!(
                        "{} not sent: {e:?}",
                        txn.calls.first().map_or("", |c| c.0)
                    )))
                }
                Outcome::NotSent(e) | Outcome::Unknown(e) => {
                    let gone = lost(&e);
                    if let Ok(mut v) = self.log.in_flight.lock() {
                        v.push(InFlight {
                            op_id: head.op_id,
                            epoch: self.epoch,
                            expires_ms: head.expires_ms,
                            txn: txn.clone(),
                        });
                    }
                    return Err(if gone {
                        Fail::Gone(format!("Txn: {e}"))
                    } else {
                        Fail::Wrong(format!("Txn unknown: {e}"))
                    });
                }
            }
        }
    }

    fn committed(
        &mut self,
        seq: u64,
        rows: &mut Rows,
        txn: &Txn,
        busy_since: Option<Instant>,
    ) -> Result<(), Fail> {
        let clock = txn.calls.len() as u16;
        let now_ms = match rows.last() {
            Some((c, r)) if *c == clock => r.first().map_or(0, V::t),
            _ => return Err(Fail::Wrong("no clock in a commit's result".into())),
        };
        rows.pop();
        self.log.commits.fetch_add(1, Ordering::Relaxed);
        self.busy_over(busy_since);
        if self.log.keep {
            if let Ok(mut v) = self.log.committed.lock() {
                v.push(Committed {
                    seq,
                    now_ms,
                    txn: txn.clone(),
                });
            }
        }
        Ok(())
    }

    /// Resolve an operation the last server's death left unknown: the
    /// commit, if it committed, or none if fenced.
    pub fn resolve(&mut self, f: &InFlight) -> Result<Option<Committed>, Fail> {
        let r = Resolve {
            op_id: f.op_id,
            epoch: f.epoch,
            expires_ms: f.expires_ms,
        };
        let mut sts = Vec::new();
        for (name, _) in &f.txn.calls {
            sts.push(self.st(name)?);
        }
        sts.push(self.st(CLOCK)?);
        let schema = self.c.schema();
        let mut busy_since: Option<Instant> = None;
        loop {
            let out = match self.c.resolve(&r) {
                // A refusal is transient: the resolve is sent again.
                Resolved::Refused(Refusal::Busy) => None,
                Resolved::Committed {
                    commit_seq,
                    result: Some(result),
                } => {
                    let mut now_ms = None;
                    let clock = f.txn.calls.len() as u16;
                    let decoded = wire::results(schema, &sts, result, &mut |call, row| {
                        if call == clock {
                            now_ms = row.get(0).map(|v| V::of(v).t());
                        }
                    });
                    Some(match (decoded, now_ms) {
                        (Ok(()), Some(now_ms)) => Ok(Some(Committed {
                            seq: commit_seq,
                            now_ms,
                            txn: f.txn.clone(),
                        })),
                        (Ok(()), None) => Err(Fail::Wrong("no clock in a resolved result".into())),
                        (Err(_), _) => {
                            Err(Fail::Wrong("a resolved result that does not decode".into()))
                        }
                    })
                }
                Resolved::Absent | Resolved::Aborted(AbortReason::Abandoned) => Some(Ok(None)),
                Resolved::Lost(e) => Some(Err(gone_or_wrong("Resolve", &e))),
                other => Some(Err(Fail::Wrong(format!(
                    "an unknown operation resolved {other:?}"
                )))),
            };
            if let Some(out) = out {
                self.busy_over(busy_since);
                return out;
            }
            self.log.busy.fetch_add(1, Ordering::Relaxed);
            let since = *busy_since.get_or_insert_with(Instant::now);
            if since.elapsed() > BUSY_LIMIT {
                return Err(Fail::Wrong(format!(
                    "a Busy storm: Resolve answered Busy for {} s",
                    since.elapsed().as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}
