//! A connection thread (DESIGN.md §16): it owns one slot, serves the
//! streams handed to it one at a time, reads each request into the
//! slot's buffer, answers queries, snapshots, uploads, reads, waits and
//! `Stats` itself, and queues transactions, resolves and the writer's
//! admin requests for the writer, waiting unlocked for its answer.
//! Nothing is allocated per request.

use super::admin::{self as adm, Body};
use super::answer;
use super::{
    encode, exec_admit, lock, Conn, Gen, Hub, Refused, Slot, St, DONE_AT, HANDLES, SNAPSHOT_IDLE,
    TICK,
};
use crate::config::ROLES_MAX;
use crate::exec::{Call, ExecError, Executor};
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use td_db::error::Error;
use td_db::io::Clock;
use td_db_client::schema::SOURCE_MAX;
use td_db_client::wire::{
    encode_woken, AbortReason, Admin, Answer, Head, Kind, Limits, Ready, Request, Rows, Shape,
    BODY_MAX, HEAD, PROTOCOL, TXN_DEADLINE_MAX_MS, WAIT_CHANNELS,
};

const EXPIRY_GRACE_NS: u64 = 1_000_000_000;
/// How long a page's frame may take to write while its query holds an
/// executor: a peer slower than this loses the connection, not another
/// role its executor.
const HELD_WRITE: Duration = Duration::from_secs(1);

/// What becomes of the connection after a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Keep,
    Close,
    /// The writer's request: queue it and wait.
    Queue,
}

/// Serve slot `i` until the generation ends; at a stop, close it.
pub(crate) fn run<'d>(
    hub: &Hub<'d>,
    gen: &Gen<'_>,
    i: usize,
    slot: &Mutex<Slot<'_, 'd>>,
    admin: bool,
) {
    loop {
        if !hub.running() {
            close(hub, i, &mut lock(slot).conn.st);
            return;
        }
        if hub.ending() {
            return;
        }
        let has = lock(slot).conn.st.stream.is_some();
        if !has {
            let Some((stream, role)) = hub.handoff(admin).pop(TICK) else {
                continue;
            };
            let mut g = lock(slot);
            open(hub, i, g.conn, stream, role);
        }
        match serve(hub, gen, i, slot) {
            Next::Keep => {}
            Next::Close => close(hub, i, &mut lock(slot).conn.st),
            Next::Queue => {
                if writer(hub, gen, i, slot) == Next::Close {
                    close(hub, i, &mut lock(slot).conn.st);
                }
            }
        }
    }
}

fn open(hub: &Hub<'_>, i: usize, c: &mut Conn<'_>, stream: UnixStream, role: usize) {
    c.have = 0;
    let st = &mut c.st;
    st.stream = Some(stream);
    st.role = role;
    st.bound = None;
    st.last = Instant::now();
    st.write_limit = Duration::from_millis(u64::from(hub.cfg.write_timeout_ms));
    if let Some(o) = hub.obs.get(i) {
        o.role
            .store(u8::try_from(role).unwrap_or(u8::MAX - 1), Ordering::Relaxed);
    }
}

/// Close the slot's connection, dropping what it holds.
fn close(hub: &Hub<'_>, i: usize, st: &mut St<'_>) {
    if st.stream.take().is_none() {
        return;
    }
    st.snap = None;
    st.hold = None;
    st.upload = None;
    st.refused = None;
    for t in st.tickets.iter_mut() {
        *t = None;
    }
    st.handles_len = 0;
    st.source.clear();
    sync_held(hub, st);
    hub.release(st.role);
    if let Some(o) = hub.obs.get(i) {
        o.role.store(u8::MAX, Ordering::Relaxed);
        o.snap_ms.store(0, Ordering::Relaxed);
    }
}

/// How long the connection may idle now.
fn idle_limit(hub: &Hub<'_>, st: &St<'_>) -> Duration {
    let ms = match hub.cfg.roles().get(st.role) {
        Some(r) => r.idle_ms,
        None => hub.cfg.admin_idle_ms,
    };
    let d = Duration::from_millis(u64::from(ms));
    if st.snap.is_some() {
        d.min(SNAPSHOT_IDLE)
    } else {
        d
    }
}

/// Read until a whole frame is in the buffer, a tick passes, or the
/// stream ends or sends a malformed head: `Some(true)` a frame,
/// `Some(false)` a tick.
fn read_frame(c: &mut Conn<'_>) -> Option<bool> {
    let Conn { inbuf, have, st } = c;
    let stream = st.stream.as_mut()?;
    loop {
        let want = if *have < HEAD {
            HEAD
        } else {
            let head = Head::parse(inbuf.as_slice().get(..HEAD)?).ok()?;
            if !head.kind.is_request() {
                return None;
            }
            HEAD.checked_add(head.body)?
        };
        if *have >= want {
            return Some(true);
        }
        let buf = inbuf.get_mut(*have..want)?;
        match stream.read(buf) {
            Ok(0) => return None,
            Ok(n) => {
                *have += n;
                st.last = Instant::now();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Some(false)
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

fn write_out(st: &mut St<'_>) -> Next {
    let n = st.out_len;
    write_from(st, false, n)
}

/// Write `out`'s first `n` bytes, or `scratch`'s from `DONE_AT`, within
/// the write limit.
fn write_from(st: &mut St<'_>, done: bool, n: usize) -> Next {
    let bytes = if done {
        st.scratch
            .as_slice()
            .get(DONE_AT..DONE_AT.saturating_add(n))
    } else {
        st.out.as_slice().get(..n)
    };
    let (Some(s), Some(b)) = (st.stream.as_mut(), bytes) else {
        return Next::Close;
    };
    if write_by(s, b, Instant::now() + st.write_limit) {
        // Idle time runs from the answer: a long request is not idle.
        st.last = Instant::now();
        Next::Keep
    } else {
        Next::Close
    }
}

/// Count the connection's uploads and unlinked tickets against its
/// role's (DESIGN.md §11): whatever was dropped since, by a commit, a
/// close, or a new `BlobBegin`, is returned.
fn sync_held(hub: &Hub<'_>, st: &mut St<'_>) {
    // A ticket past its deadline links nothing: its share returns. A
    // second's grace keeps this behind the store's own expiry.
    let now = hub.now_ns();
    for (t, until) in st.tickets.iter_mut().zip(st.ticket_until.iter()) {
        if t.is_some() && now > until.saturating_add(EXPIRY_GRACE_NS) {
            *t = None;
        }
    }
    let tickets = st.tickets.iter().filter(|t| t.is_some()).count();
    let now = u32::from(st.upload.is_some()) + u32::try_from(tickets).unwrap_or(u32::MAX);
    if now == st.held {
        return;
    }
    if let Some(c) = hub.uploads.get(st.role) {
        if now > st.held {
            c.fetch_add(now - st.held, Ordering::SeqCst);
        } else {
            c.fetch_sub(st.held - now, Ordering::SeqCst);
        }
    }
    st.held = now;
}

/// A pooled executor a query holds, counted against its role's share
/// until dropped.
struct Lease<'p, 's> {
    exec: MutexGuard<'p, Executor<'s>>,
    held: &'p Mutex<[u32; ROLES_MAX]>,
    role: usize,
}

impl Drop for Lease<'_, '_> {
    fn drop(&mut self) {
        if let Some(n) = lock(self.held).get_mut(self.role) {
            *n = n.saturating_sub(1);
        }
    }
}

/// An executor from the pool for role `role`'s query: `None` past its
/// share (DESIGN.md §16) or when every one is in use.
fn lease<'p, 's>(hub: &'p Hub<'_>, gen: &'p Gen<'s>, role: usize) -> Option<Lease<'p, 's>> {
    let mut held = lock(&hub.execs);
    let pool = u32::try_from(gen.pool.len()).unwrap_or(u32::MAX);
    if !exec_admit(held.as_slice(), hub.cfg.roles(), pool, role) {
        return None;
    }
    let exec = gen.pool.iter().find_map(|m| match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    })?;
    *held.get_mut(role)? += 1;
    Some(Lease {
        exec,
        held: &hub.execs,
        role,
    })
}

/// Write all of `b` by `deadline`: the socket's timeout is what is left
/// before each write, so a peer reading a little at a time cannot
/// stretch it (`SO_SNDTIMEO` bounds one wait, not the frame).
pub(super) fn write_by(s: &mut UnixStream, mut b: &[u8], deadline: Instant) -> bool {
    while !b.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || s.set_write_timeout(Some(left)).is_err() {
            return false;
        }
        match s.write(b) {
            Ok(0) => return false,
            Ok(n) => b = b.get(n..).unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    true
}

fn send(st: &mut St<'_>, a: &Answer<'_>) -> Next {
    st.out_len = encode(&mut st.out, a);
    write_out(st)
}

/// Read and serve one request, or a tick of none.
fn serve<'d>(hub: &Hub<'d>, gen: &Gen<'_>, i: usize, slot: &Mutex<Slot<'_, 'd>>) -> Next {
    let mut g = lock(slot);
    match read_frame(g.conn) {
        None => return Next::Close,
        Some(false) => {
            let st = &mut g.conn.st;
            if st.last.elapsed() > idle_limit(hub, st) {
                return Next::Close;
            }
            return Next::Keep;
        }
        // A frame read as the generation ends is the next one's.
        Some(true) if hub.ending() => return Next::Keep,
        Some(true) => {}
    }
    if let Some(o) = hub.obs.get(i) {
        o.requests.fetch_add(1, Ordering::Relaxed);
    }
    let Conn { inbuf, have, st } = &mut *g.conn;
    st.received_ns = hub.now_ns();
    let frame = inbuf.as_slice().get(..*have).unwrap_or_default();
    let next = request(hub, gen, i, frame, st);
    if next != Next::Queue {
        *have = 0;
    }
    sync_held(hub, st);
    next
}

/// The writer's request in the slot's buffer: queue it, wait for its
/// answer with the slot unlocked, and send it.
fn writer(hub: &Hub<'_>, gen: &Gen<'_>, i: usize, slot: &Mutex<Slot<'_, '_>>) -> Next {
    let (Some(mail), Ok(idx)) = (hub.mail.get(i), u16::try_from(i)) else {
        return Next::Close;
    };
    mail.arm();
    let stopping = || hub.stopping() || !hub.running();
    if !hub.queue.enqueue(idx) {
        let mut g = lock(slot);
        let c = &mut *g.conn;
        let kind = c
            .inbuf
            .as_slice()
            .get(..HEAD)
            .and_then(|h| Head::parse(h).ok());
        c.have = 0;
        // Not taken: a `Prepare` sent again starts over.
        c.st.source.clear();
        let a = match kind.map(|h| h.kind) {
            Some(Kind::Txn) if !stopping() => Answer::SchemaChanged,
            _ if stopping() => Answer::Busy("the server is stopping"),
            _ => Answer::Busy("the schema is changing"),
        };
        return send(&mut c.st, &a);
    }
    let posted = mail.wait(&|| hub.writer_done());
    let mut g = lock(slot);
    g.conn.have = 0;
    if !posted {
        // The writer is gone without answering: nothing will. A hold it
        // left before it went is dropped with the request, not kept
        // pinning its checkpoint for as long as the connection stays.
        g.conn.st.hold = None;
        let a = if stopping() {
            Answer::Busy("the server is stopping")
        } else {
            Answer::Busy("the schema is changing")
        };
        return send(&mut g.conn.st, &a);
    }
    sync_held(hub, &mut g.conn.st);
    if g.conn.st.hold.is_some() {
        // A backup or verify: its stream, from the writer's hold.
        return if super::hold::serve(hub, gen, &mut g.conn.st) {
            Next::Keep
        } else {
            Next::Close
        };
    }
    write_out(&mut g.conn.st)
}

/// Serve `frame`, a whole request.
fn request<'d>(hub: &Hub<'d>, gen: &Gen<'_>, i: usize, frame: &[u8], st: &mut St<'d>) -> Next {
    let admin = st.role >= hub.admin_role();
    let Some(head) = frame.get(..HEAD).and_then(|h| Head::parse(h).ok()) else {
        return Next::Close;
    };
    let body = frame.get(HEAD..).unwrap_or_default();
    // A connection bound to a schema no longer active: its queries and
    // transactions are another schema's frames.
    let stale = st.bound.is_some() && st.bound.as_ref() != gen.digest();
    if stale && matches!(head.kind, Kind::Query | Kind::Txn | Kind::Resolve) {
        return send(st, &Answer::SchemaChanged);
    }
    let Ok(req) = Request::decode(head, body, gen.s) else {
        // A malformed frame closes the connection.
        return Next::Close;
    };
    let schema_role = gen.role(st.role);
    if !matches!(
        req,
        Request::Admin {
            admin: Admin::Prepare,
            ..
        }
    ) {
        // A `Prepare` abandoned before its last frame starts over.
        st.source.clear();
    }
    match req {
        Request::Hello {
            protocol, digest, ..
        } => hello(hub, gen, st, protocol, digest, admin),
        Request::Admin { admin: a, body } => {
            if !admin {
                return send(st, &Answer::Denied("the admin socket's"));
            }
            admin_request(hub, gen, st, a, body)
        }
        Request::Now => {
            let now = u64::try_from(hub.db.clock().wall_ms()).unwrap_or(0);
            send(st, &Answer::Time(now))
        }
        Request::Wait {
            channels,
            timeout_ms,
        } => {
            let mut counters = [0u64; WAIT_CHANNELS];
            let n = channels.len();
            let until = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
            let moved = || channels.iter().any(|(ch, since)| hub.wake.get(ch) != since);
            loop {
                if moved() || hub.ending() || !hub.running() {
                    break;
                }
                let now = Instant::now();
                if now >= until {
                    break;
                }
                hub.wake.wait_for((until - now).min(TICK), &moved);
            }
            for (c, (ch, _)) in counters.iter_mut().zip(channels.iter()) {
                *c = hub.wake.get(ch);
            }
            st.out_len =
                encode_woken(&mut st.out, counters.get(..n).unwrap_or_default()).unwrap_or(0);
            write_out(st)
        }
        _ if admin => send(st, &Answer::Denied("the admin socket takes admin requests")),
        _ if st.bound.is_none() => send(st, &Answer::Denied("Hello first")),
        Request::Begin { max_age_ms } => {
            st.snap = None;
            st.handles_len = 0;
            match hub.db.snapshot() {
                Ok(s) => {
                    let a = Answer::Snapshot {
                        commit_seq: s.commit_seq(),
                        now_ms: u64::try_from(s.now_ms()).unwrap_or(0),
                    };
                    let limit = max_age_ms.min(hub.cfg.snapshot_max_ms);
                    st.snap_limit = u64::from(limit) * 1_000_000;
                    st.snap = Some(s);
                    if let Some(o) = hub.obs.get(i) {
                        o.snap_ms.store(hub.ms(), Ordering::Relaxed);
                    }
                    send(st, &a)
                }
                Err(e) => send(st, &answer::store_error(&e)),
            }
        }
        Request::End => {
            st.snap = None;
            st.handles_len = 0;
            if let Some(o) = hub.obs.get(i) {
                o.snap_ms.store(0, Ordering::Relaxed);
            }
            send(st, &Answer::Ended)
        }
        Request::Query {
            statement,
            args,
            continuation,
        } => {
            let Some(r) = schema_role.filter(|_| gen.cat.is_some()) else {
                return send(st, &Answer::SchemaChanged);
            };
            if !answer::grants(gen.s, r, statement) {
                return send(st, &Answer::Denied("not granted"));
            }
            let Some(lease) = lease(hub, gen, st.role) else {
                return send(st, &Answer::Busy("the role's executors are in use"));
            };
            if let Some(o) = hub.obs.get(i) {
                o.statement.store(u32::from(statement), Ordering::Relaxed);
            }
            let call = Call {
                statement,
                args,
                uploads: &[],
            };
            let n = query(hub, gen, st, lease, &call, continuation);
            if let Some(o) = hub.obs.get(i) {
                o.statement.store(u32::MAX, Ordering::Relaxed);
            }
            n
        }
        Request::Txn { head, calls } => {
            let (Some(r), Some(cat)) = (schema_role, gen.cat) else {
                return send(st, &Answer::SchemaChanged);
            };
            if head.deadline_ms > TXN_DEADLINE_MAX_MS {
                return send(st, &Answer::Denied("a deadline past 10 s"));
            }
            if calls.iter().any(|c| !answer::grants(gen.s, r, c.statement)) {
                return send(st, &Answer::Denied("not granted"));
            }
            match answer::canonical(cat, &calls, &mut st.scratch, &mut st.ids) {
                Ok((len, n)) => {
                    st.canon_len = len;
                    st.ids_len = n;
                    Next::Queue
                }
                Err(_) => send(st, &Answer::TooLarge),
            }
        }
        Request::Resolve(_) => match schema_role {
            Some(_) => Next::Queue,
            None => send(st, &Answer::SchemaChanged),
        },
        Request::BlobBegin {
            length,
            sha256,
            timeout_ms,
        } => {
            st.upload = None;
            st.refused = None;
            sync_held(hub, st);
            if schema_role.is_none() {
                return send(st, &Answer::SchemaChanged);
            }
            // The store's uploads are 16 in all: a role without a
            // statement to link one takes none, and the others their
            // share (DESIGN.md §11).
            if !gen.blobs.get(st.role).copied().unwrap_or(false) {
                return send(
                    st,
                    &Answer::Denied("no statement of the role's takes a blob"),
                );
            }
            if length > hub.cfg.blob_max {
                return send(st, &Answer::TooLarge);
            }
            if st.held >= hub.cfg.uploads_per_connection {
                return send(st, &Answer::Busy("the connection's uploads"));
            }
            let (Some(count), Some(role)) =
                (hub.uploads.get(st.role), hub.cfg.roles().get(st.role))
            else {
                return Next::Close;
            };
            let reserved = count.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < role.uploads).then_some(n + 1)
            });
            if reserved.is_err() {
                return send(st, &Answer::Busy("the role's uploads"));
            }
            st.held += 1;
            let timeout = timeout_ms.min(hub.cfg.upload_timeout_ms);
            match hub.db.begin_upload(length, sha256, u64::from(timeout)) {
                Ok(u) => {
                    st.upload = Some(u);
                    st.upload_until = hub
                        .now_ns()
                        .saturating_add(u64::from(timeout).saturating_mul(1_000_000));
                    send(st, &Answer::Uploading)
                }
                Err(e) => {
                    count.fetch_sub(1, Ordering::SeqCst);
                    st.held -= 1;
                    match e {
                        Error::Space => send(st, &Answer::Busy("no space for the upload")),
                        Error::Invalid(m) => send(st, &Answer::Denied(m)),
                        e => send(st, &answer::store_error(&e)),
                    }
                }
            }
        }
        Request::BlobData(d) => {
            if let Some(u) = st.upload.as_mut() {
                if let Err(e) = u.write(d) {
                    st.upload = None;
                    st.refused = Some(match e {
                        Error::Invalid(_) => Refused::Invalid,
                        e => Refused::Store(e),
                    });
                }
                Next::Keep
            } else if st.refused.is_some() {
                // Read to `BlobEnd`, which answers the refusal.
                Next::Keep
            } else {
                Next::Close
            }
        }
        Request::BlobEnd => {
            if let Some(r) = st.refused.take() {
                return match r {
                    Refused::Invalid => send(st, &invalid()),
                    Refused::Store(e) => send(st, &answer::store_error(&e)),
                };
            }
            let Some(u) = st.upload.take() else {
                return Next::Close;
            };
            match u.end() {
                Ok(t) => {
                    let id = *t.id();
                    let free = st.tickets.iter().position(Option::is_none);
                    let at = free.unwrap_or(st.tickets_next % st.tickets.len().max(1));
                    st.tickets_next = at.wrapping_add(1);
                    if let Some(slot) = st.tickets.get_mut(at) {
                        *slot = Some(t);
                    }
                    if let Some(u) = st.ticket_until.get_mut(at) {
                        *u = st.upload_until;
                    }
                    send(st, &Answer::Ticket(&id))
                }
                Err(Error::Invalid(_)) => send(st, &invalid()),
                Err(e) => send(st, &answer::store_error(&e)),
            }
        }
        Request::BlobRead {
            handle,
            offset,
            length,
        } => blob_read(st, handle, offset, length),
    }
}

fn invalid() -> Answer<'static> {
    Answer::Aborted {
        reason: AbortReason::Invalid,
        call: 0,
    }
}

fn hello(
    hub: &Hub<'_>,
    gen: &Gen<'_>,
    st: &mut St<'_>,
    protocol: u16,
    digest: &[u8; 32],
    admin: bool,
) -> Next {
    if protocol != PROTOCOL {
        return send(st, &Answer::Denied("protocol"));
    }
    let snap = match hub.db.snapshot() {
        Ok(s) => s,
        Err(e) => return send(st, &answer::store_error(&e)),
    };
    let idle_ms = hub
        .cfg
        .roles()
        .get(st.role)
        .map_or(hub.cfg.admin_idle_ms, |r| r.idle_ms);
    let ready = Answer::Ready(Ready {
        store_id: hub.store_id,
        store_epoch: hub.epoch,
        schema_version: gen.version(),
        commit_seq: snap.commit_seq(),
        limits: Limits {
            blob_max: hub.cfg.blob_max,
            snapshot_age_max_ms: hub.cfg.snapshot_max_ms,
            statement_deadline_ms: hub.cfg.statement_deadline_ms,
            txn_deadline_max_ms: TXN_DEADLINE_MAX_MS,
            idle_ms,
        },
    });
    if admin {
        // The admin's requests are not the schema's.
        return send(st, &ready);
    }
    let Some(cat) = gen.cat else {
        return send(st, &Answer::SchemaChanged);
    };
    if gen.role(st.role).is_none() {
        return send(st, &Answer::Denied("a role the schema does not declare"));
    }
    if digest != cat.digest() {
        return send(st, &Answer::SchemaChanged);
    }
    match Executor::catalog_current(&snap, cat) {
        Ok(()) => {}
        Err(ExecError::Store(e)) => return send(st, &answer::store_error(&e)),
        Err(_) => return send(st, &Answer::SchemaChanged),
    }
    drop(snap);
    if hub.barrier.load(Ordering::SeqCst) {
        return send(st, &Answer::Barrier);
    }
    st.bound = Some(*digest);
    send(st, &ready)
}

/// Run a query, sending its rows a frame at a time and then `Done`. A
/// frame sent while the executor is held must go within `HELD_WRITE`;
/// the last rows and `Done` are encoded with it and sent once it is
/// back in the pool (DESIGN.md §16).
fn query<'d>(
    hub: &Hub<'d>,
    gen: &Gen<'_>,
    st: &mut St<'d>,
    mut lease: Lease<'_, '_>,
    call: &Call<'_>,
    continuation: Option<&[u8]>,
) -> Next {
    let held = st.snap.is_some();
    if st
        .snap
        .as_ref()
        .is_some_and(|s| !s.valid() || s.age_ns() > st.snap_limit)
    {
        st.snap = None;
        return send(st, &Answer::Busy("snapshot expired"));
    }
    let snap = match st.snap.take() {
        Some(s) => s,
        None => match hub.db.snapshot() {
            Ok(s) => s,
            Err(e) => return send(st, &answer::store_error(&e)),
        },
    };
    let shape = Shape::query(gen.s, call.statement).ok();
    let name = hub.cfg.roles().get(st.role).map_or("", |r| r.name());
    let deadline = st
        .received_ns
        .saturating_add(u64::from(hub.cfg.statement_deadline_ms) * 1_000_000);
    let held_write = st.write_limit.min(HELD_WRITE);
    let mut used = 0usize;
    let mut late = false;
    let mut lost = false;
    let r = {
        let St {
            stream,
            out,
            scratch,
            handles,
            handles_len,
            ..
        } = &mut *st;
        let mut sink = |row: &[u8]| -> Result<(), ExecError> {
            if hub.now_ns() > deadline {
                late = true;
                return Err(ExecError::Budget("deadline"));
            }
            if used + row.len() > BODY_MAX && used > 0 {
                let rows = scratch.as_slice().get(..used).unwrap_or_default();
                let n = encode(out, &Answer::Rows(rows));
                let by = Instant::now() + held_write;
                let sent = match (stream.as_mut(), out.as_slice().get(..n)) {
                    (Some(s), Some(b)) => write_by(s, b, by),
                    _ => false,
                };
                if !sent {
                    lost = true;
                    return Err(ExecError::Invalid("the peer is gone"));
                }
                used = 0;
            }
            let end = used + row.len();
            scratch
                .get_mut(used..end)
                .ok_or(ExecError::Invalid("a row past a frame"))?
                .copy_from_slice(row);
            used = end;
            if held {
                record(shape.as_ref(), row, handles, handles_len);
            }
            Ok(())
        };
        lease.exec.query(&snap, name, call, continuation, &mut sink)
    };
    // Encoded while the executor is held, its continuation with it; sent
    // after.
    let mut rows_len = 0;
    let mut done_len = 0;
    if let (Ok(d), false, false) = (&r, lost, late) {
        let St { out, scratch, .. } = &mut *st;
        if used > 0 {
            let rows = scratch.as_slice().get(..used).unwrap_or_default();
            rows_len = encode(out, &Answer::Rows(rows));
        }
        let cont = if d.partial {
            lease.exec.continuation()
        } else {
            &[]
        };
        let a = Answer::Done {
            partial: d.partial,
            rows: u32::try_from(d.rows).unwrap_or(u32::MAX),
            work: d.work,
            continuation: cont,
        };
        done_len = scratch.get_mut(DONE_AT..).map_or(0, |b| encode(b, &a));
    }
    drop(lease);
    if held {
        st.snap = Some(snap);
    } else {
        drop(snap);
    }
    if lost {
        return Next::Close;
    }
    if late {
        return send(st, &Answer::Deadline);
    }
    match r {
        Ok(_) => {
            if rows_len > 0 && write_from(st, false, rows_len) == Next::Close {
                return Next::Close;
            }
            if done_len == 0 {
                return Next::Close;
            }
            write_from(st, true, done_len)
        }
        Err(e) => send(st, &answer::query_error(&e)),
    }
}

/// Remember the blob ids of a row the snapshot's query gave.
fn record(shape: Option<&Shape>, row: &[u8], handles: &mut [[u8; 32]], len: &mut usize) {
    let Some(shape) = shape else { return };
    let Ok(rows) = Rows::new(shape, row) else {
        return;
    };
    for r in rows {
        for v in r.iter() {
            if let td_db_types::Value::Blob(id) = v {
                let known = handles.get(..*len).unwrap_or_default().contains(id);
                if !known && *len < HANDLES {
                    if let Some(h) = handles.get_mut(*len) {
                        *h = *id;
                        *len += 1;
                    }
                }
            }
        }
    }
}

fn blob_read(st: &mut St<'_>, handle: &[u8; 32], offset: u64, length: u32) -> Next {
    let known = st
        .handles
        .as_slice()
        .get(..st.handles_len)
        .unwrap_or_default()
        .contains(handle);
    if st
        .snap
        .as_ref()
        .is_some_and(|s| !s.valid() || s.age_ns() > st.snap_limit)
    {
        st.snap = None;
        return send(st, &Answer::Busy("snapshot expired"));
    }
    let r = {
        let St { snap, scratch, .. } = &mut *st;
        let Some(snap) = snap.as_ref().filter(|_| known) else {
            return send(st, &invalid());
        };
        let out = scratch.get_mut(..length as usize).unwrap_or_default();
        match snap.blob(handle) {
            Ok(Some(b)) => b.read(offset, out),
            Ok(None) => Err(Error::Invalid("no such blob")),
            Err(e) => Err(e),
        }
    };
    match r {
        Ok(n) => {
            let St { out, scratch, .. } = &mut *st;
            let bytes = scratch.as_slice().get(..n).unwrap_or_default();
            st.out_len = encode(out, &Answer::Bytes(bytes));
            write_out(st)
        }
        Err(Error::Invalid(_)) => send(st, &invalid()),
        Err(e) => send(st, &answer::store_error(&e)),
    }
}

/// A fixed buffer `write!` fills, cut at its end.
struct Text<'b> {
    buf: &'b mut [u8],
    len: usize,
}

impl std::fmt::Write for Text<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        let d = self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        d.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn admin_request(hub: &Hub<'_>, gen: &Gen<'_>, st: &mut St<'_>, a: Admin, body: &[u8]) -> Next {
    match a {
        Admin::Stats => stats(hub, gen, st),
        Admin::Checkpoint | Admin::Activate => Next::Queue,
        Admin::Prepare => {
            let (Some(&last), Some(bytes)) = (body.first(), body.get(1..)) else {
                return refuse(st, "a prepare body is last:u8 and source bytes");
            };
            if st.source.len() + bytes.len() > SOURCE_MAX {
                st.source.clear();
                return refuse(st, "a source past 1 MiB");
            }
            if st.source.try_extend_from_slice(bytes).is_err() {
                st.source.clear();
                return refuse(st, "the server's memory");
            }
            if last != 0 {
                return Next::Queue;
            }
            let mut b = [0u8; 8];
            let mut w = Body::ok(&mut b);
            w.u32(u32::try_from(st.source.len()).unwrap_or(u32::MAX));
            let n = w.len();
            send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
        }
        Admin::Verify | Admin::Backup => {
            if super::hold::audit_free(gen).is_none() {
                return refuse(st, "a backup or verify is running");
            }
            Next::Queue
        }
        Admin::SetBarrier => match body {
            [0 | 1] => Next::Queue,
            _ => refuse(st, "a barrier body is set:u8, 0 or 1"),
        },
        Admin::Follow => send(st, &Answer::Denied("not built yet: section 17's steps")),
        Admin::Grow => send(st, &Answer::Denied("offline: td-db-server grow")),
    }
}

fn refuse(st: &mut St<'_>, message: &str) -> Next {
    let mut b = [0u8; 260];
    let n = adm::refused(&mut b, message);
    send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
}

/// `Stats`: `name value` lines in `Stream` frames, then `Status`.
fn stats(hub: &Hub<'_>, gen: &Gen<'_>, st: &mut St<'_>) -> Next {
    let e = &hub.engine;
    let migration = match e.migration.load(Ordering::Relaxed) {
        1 => "prepared",
        2 => "begun",
        3 => "ready",
        4 => "failed",
        _ => "none",
    };
    let cache = hub.db.cache();
    let mut t = Text {
        buf: st.scratch.get_mut(..BODY_MAX).unwrap_or_default(),
        len: 0,
    };
    let r = Ordering::Relaxed;
    let _ = write!(
        t,
        "version {}\ncommit_seq {}\nlog_used {}\nlog_capacity {}\n\
         clock_gap_ms {}\ncheckpoints {}\ngroups {}\nmaintenance {}\n\
         migration {}\nsnapshots {}\ncache_frames {}\ncache_dirty {}\n\
         uptime_ms {}\nmemory_bytes {}\nholds {}\nbarrier {}\n",
        gen.version(),
        e.commit_seq.load(r),
        e.log_used.load(r),
        e.log_capacity.load(r),
        e.clock_gap_ms.load(r),
        e.checkpoints.load(r),
        e.groups.load(r),
        e.maintenance.load(r),
        migration,
        hub.db.snapshots(),
        cache.frames(),
        cache.dirty(),
        hub.ms(),
        e.memory.load(r),
        hub.db.holds(),
        u8::from(hub.barrier.load(Ordering::SeqCst)),
    );
    let now = hub.ms();
    for (k, role) in hub.cfg.roles().iter().enumerate() {
        let n = hub
            .obs
            .iter()
            .filter(|o| usize::from(o.role.load(r)) == k)
            .count();
        let _ = writeln!(t, "connections {} {}", role.name(), n);
    }
    for (k, o) in hub.obs.iter().enumerate() {
        let role = o.role.load(r);
        if role == u8::MAX {
            continue;
        }
        let snap = o.snap_ms.load(r);
        let age = if snap == 0 {
            0
        } else {
            now.saturating_sub(snap)
        };
        let _ = writeln!(
            t,
            "slot {} role {} requests {} snapshot_age_ms {}",
            k,
            role,
            o.requests.load(r),
            age
        );
    }
    let n = t.len;
    let St { out, scratch, .. } = &mut *st;
    let text = scratch.as_slice().get(..n).unwrap_or_default();
    st.out_len = encode(out, &Answer::Stream(text));
    if write_out(st) == Next::Close {
        return Next::Close;
    }
    send(st, &Answer::Status(&[adm::OK]))
}
