//! A connection thread (DESIGN.md §16): it owns one slot, serves the
//! streams handed to it one at a time, reads each request into the
//! slot's buffer, answers queries, snapshots, uploads, reads, waits and
//! `Stats` itself, and queues transactions, resolves and the writer's
//! admin requests for the writer, waiting unlocked for its answer.
//! Nothing is allocated per request.

use super::admin::{self as adm, Body};
use super::answer;
use super::early::Early;
use super::growlog::unpack;
use super::room::{short, UPLOAD_HOLD};
use super::{
    encode, lock, Conn, Gen, Held, Hub, Posted, Refused, SSnap, Slot, St, Uploading, DONE_AT,
    GROW_AT_MAX, GROW_FILLING, GROW_OFF, GROW_WAITING, SNAPSHOT_IDLE, TICK,
};
use crate::exec::{Call, ExecError, Executor};
use crate::file;
use std::fmt::Write as _;
use std::io::{self, IoSlice, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use td_db::error::Error;
use td_db::layout::BLOCK64;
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
/// A query judges its deadline at every this many rows it yields, and
/// before each frame it sends while it runs (DESIGN.md §16): a clock
/// reading is a system call on some clock sources, more than a cached
/// row costs, and a page of fewer rows is held by its plan's bounds,
/// as one yielding none is.
const DEADLINE_ROWS: u32 = 64;

/// A query page's deadline, judged as [`DEADLINE_ROWS`] says.
struct Late {
    deadline_ns: u64,
    rows: u32,
}

impl Late {
    fn new(deadline_ns: u64) -> Self {
        Self {
            deadline_ns,
            rows: 0,
        }
    }

    /// Whether the deadline has passed as a row is yielded, reading
    /// `now` only when the row is one judged.
    fn row(&mut self, now: impl FnOnce() -> u64) -> bool {
        self.rows = self.rows.wrapping_add(1);
        self.rows.is_multiple_of(DEADLINE_ROWS) && now() > self.deadline_ns
    }

    /// Whether it has passed as a frame is about to be sent.
    fn frame(&self, now: impl FnOnce() -> u64) -> bool {
        now() > self.deadline_ns
    }
}

/// What becomes of the connection after a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    Keep,
    Close,
    /// The writer's request: queue it and wait.
    Queue,
    /// A backup's, export's or verify's: the same, the generation's
    /// `Audit` taken first and held until its last `Stream` frame, then
    /// released before its `Status`.
    QueueAudit,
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
        // `ending` before `running`: a stop clears `running` before it
        // ends the generation, so an end seen here with `running` clear
        // after is a stop's, and the slot is closed before the archiver
        // drains; one seen with it set is a swap's, the slot kept.
        let ending = hub.ending();
        #[cfg(test)]
        between_flags(hub, admin, slot);
        if !hub.running() {
            close(hub, i, &mut lock(slot).conn.st);
            return;
        }
        if ending {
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
                if writer(hub, i, slot, None) == Next::Close {
                    close(hub, i, &mut lock(slot).conn.st);
                }
            }
            Next::QueueAudit => {
                // Taken before the request is queued, so that two cannot
                // both have the writer checkpoint and hold.
                let next = match super::hold::audit_free(gen) {
                    Some(a) => writer(hub, i, slot, Some(a)),
                    None => {
                        let mut g = lock(slot);
                        g.conn.have = 0;
                        refuse(&mut g.conn.st, "a backup, export or verify is running")
                    }
                };
                if next == Next::Close {
                    close(hub, i, &mut lock(slot).conn.st);
                }
            }
        }
    }
}

/// Set by a test: the thread of a role slot holding an upload's copy,
/// in a server of the archive the test watches, waits between its two
/// loads of the hub's flags, saying so in `PAUSED_FLAGS`, until the
/// generation ends (at most 20 s), as one preempted there would.
#[cfg(test)]
pub(crate) static PAUSE_FLAGS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
pub(crate) static PAUSED_FLAGS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set by a test: a blob read, in a server of the archive the test
/// watches, waits once it has found the blob until its snapshot is no
/// longer valid (at most 20 s), so that it expires before the chunks
/// are read.
#[cfg(test)]
pub(crate) static EXPIRE_READ: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
fn expire_read(hub: &Hub<'_>, snap: &SSnap<'_>) {
    if !hub.watched() || !EXPIRE_READ.load(Ordering::SeqCst) {
        return;
    }
    let until = Instant::now() + Duration::from_secs(20);
    while snap.valid() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
fn between_flags(hub: &Hub<'_>, admin: bool, slot: &Mutex<Slot<'_, '_>>) {
    if admin
        || !hub.watched()
        || !PAUSE_FLAGS.load(Ordering::SeqCst)
        || lock(slot).conn.st.tee.is_none()
    {
        return;
    }
    PAUSED_FLAGS.store(true, Ordering::SeqCst);
    let until = Instant::now() + Duration::from_secs(20);
    while !hub.ending() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn open(hub: &Hub<'_>, i: usize, c: &mut Conn<'_>, stream: UnixStream, role: usize) {
    c.have = 0;
    let st = &mut c.st;
    st.stream = Some(stream);
    st.stopper = false;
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
    let Some(stream) = st.stream.take() else {
        return;
    };
    if st.stopper && !hub.running() {
        hub.stoppers.keep(stream);
    } else {
        drop(stream);
    }
    end_snap(hub, i, st);
    st.hold = None;
    st.upload = None;
    st.tee = None;
    st.refused = None;
    for t in st.tickets.iter_mut() {
        *t = None;
    }
    st.source.clear();
    sync_held(hub, st);
    hub.release(st.role);
    if let Some(o) = hub.obs.get(i) {
        o.role.store(u8::MAX, Ordering::Relaxed);
    }
}

/// Drop slot `i`'s `Begin` snapshot, if it holds one, and what came of
/// it: the blob ids its rows gave and its age in `Stats`.
fn end_snap(hub: &Hub<'_>, i: usize, st: &mut St<'_>) {
    st.snap = None;
    st.handles_len = 0;
    if let Some(o) = hub.obs.get(i) {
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

/// Write `out`'s first `out_len` bytes within the write limit.
fn write_out(st: &mut St<'_>) -> Next {
    let n = st.out_len;
    write_page(st, n, 0)
}

/// Write `out`'s first `rows` bytes and `scratch`'s `done` from
/// `DONE_AT` (a page's last rows and its `Done`, either possibly
/// empty) together within the write limit.
fn write_page(st: &mut St<'_>, rows: usize, done: usize) -> Next {
    let r = st.out.as_slice().get(..rows);
    let d = match done {
        0 => Some(&[][..]),
        n => st
            .scratch
            .as_slice()
            .get(DONE_AT..DONE_AT.saturating_add(n)),
    };
    let (Some(s), Some(r), Some(d)) = (st.stream.as_mut(), r, d) else {
        return Next::Close;
    };
    if write_by(s, &mut [IoSlice::new(r), IoSlice::new(d)], st.write_limit) {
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
    let now = if st.tickets.iter().any(Option::is_some) {
        hub.now_ns()
    } else {
        0
    };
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

/// A query's deadline (DESIGN.md §16): the statement deadline from its
/// request's last byte read.
fn query_deadline(hub: &Hub<'_>, st: &St<'_>) -> u64 {
    st.received_ns
        .saturating_add(u64::from(hub.cfg.statement_deadline_ms) * 1_000_000)
}

/// A writer whose next waits a timeout bounds: a socket's
/// `SO_SNDTIMEO`.
pub(super) trait Timed: Write {
    fn set_wait(&mut self, wait: Duration) -> io::Result<()>;
}

impl Timed for UnixStream {
    fn set_wait(&mut self, wait: Duration) -> io::Result<()> {
        self.set_write_timeout(Some(wait))
    }
}

/// Write all of `bufs`, in order, within `limit` from now: the socket's
/// timeout is what is left before each write, so a peer reading a
/// little at a time cannot stretch it (`SO_SNDTIMEO` bounds one wait,
/// not the frame). Frames given together go in one system call when
/// the socket takes them whole.
pub(super) fn write_by(s: &mut impl Timed, mut bufs: &mut [IoSlice<'_>], limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    let mut left = limit;
    IoSlice::advance_slices(&mut bufs, 0);
    while !bufs.is_empty() {
        if left.is_zero() || s.set_wait(left).is_err() {
            return false;
        }
        match s.write_vectored(bufs) {
            Ok(0) => return false,
            Ok(n) => IoSlice::advance_slices(&mut bufs, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
        // Whatever is left (empty slices dropped) has the time left.
        IoSlice::advance_slices(&mut bufs, 0);
        if !bufs.is_empty() {
            left = deadline.saturating_duration_since(Instant::now());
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
    if !matches!(next, Next::Queue | Next::QueueAudit) {
        *have = 0;
    }
    sync_held(hub, st);
    next
}

/// The writer's request in the slot's buffer: queue it, wait for its
/// answer with the slot unlocked, and send it; a hold the writer left,
/// served with `audit`, which every path drops before its last frame
/// is sent, so that a request sent once it is read finds it free.
fn writer(
    hub: &Hub<'_>,
    i: usize,
    slot: &Mutex<Slot<'_, '_>>,
    audit: Option<MutexGuard<'_, super::Audit<'_>>>,
) -> Next {
    let (Some(mail), Ok(idx)) = (hub.mail.get(i), u16::try_from(i)) else {
        return Next::Close;
    };
    let stopping = || hub.stopping() || !hub.running();
    let gone = || hub.ending() || !hub.running();
    let mut take = || {
        audit.is_some().then(|| {
            let mut own = Own::take(&mut lock(slot).conn.st);
            if hub.db.behind() {
                await_pages(&hub.audit_early, &mut own, super::hold::KEEPALIVE, &gone);
            }
            own
        })
    };
    let (own, posted, mut g) = loop {
        let turns = hub.room.turns();
        let waited = queue_wait(
            mail,
            &mut take,
            &mut || hub.queue.enqueue(idx),
            &|| hub.writer_done(),
            super::hold::KEEPALIVE,
        );
        let (own, posted) = match waited {
            Ok(w) => w,
            Err(own) => {
                drop(audit);
                let mut g = lock(slot);
                if let Some(o) = own {
                    // Not queued: the stream goes back unwritten.
                    let _ = o.put(&mut g.conn.st);
                }
                return refuse_queue(&mut g, stopping());
            }
        };
        let Some(Posted::Short(e)) = posted else {
            break (own, posted.is_some(), lock(slot));
        };
        // Nothing of it was applied: it may run again as it is, here
        // rather than by a client that knows no better.
        let until = lock(slot).conn.st.room_until;
        if hub.room.wait(turns, until, &gone) {
            continue;
        }
        let mut g = lock(slot);
        if gone() {
            return refuse_queue(&mut g, stopping());
        }
        if e == Error::Space {
            hub.engine.space_refusals.fetch_add(1, Ordering::Relaxed);
        }
        break (own, true, g);
    };
    g.conn.have = 0;
    if let Some(o) = own {
        if !o.put(&mut g.conn.st) {
            // Shut down at its keepalive's failure: nothing more is sent.
            g.conn.st.hold = None;
            return Next::Close;
        }
    }
    if !posted {
        // The writer is gone without answering: nothing will. A hold it
        // left before it went is dropped with the request, not kept
        // pinning its checkpoint for as long as the connection stays.
        g.conn.st.hold = None;
        drop(audit);
        return send(&mut g.conn.st, &Answer::Busy(over(stopping())));
    }
    sync_held(hub, &mut g.conn.st);
    if g.conn.st.hold.is_some() {
        // A backup, export or verify: its stream, from the writer's hold.
        return if super::hold::serve(hub, &mut g.conn.st, audit) {
            Next::Keep
        } else {
            Next::Close
        };
    }
    // No hold: an audit the writer refused gives the `Audit` up first.
    drop(audit);
    write_out(&mut g.conn.st)
}

/// Have the pages of an audit's checkpoint written first, and wait for it,
/// `gone` saying that nobody will: the checkpoint thread writes them, so
/// that no sync, however long, keeps this one from the keepalives that
/// follow each `every` of silence.
fn await_pages(early: &Early, own: &mut Own, every: Duration, gone: &dyn Fn() -> bool) {
    early.ask();
    while !early.written() && !own.broken && !gone() {
        std::thread::sleep(TICK.min(every));
        own.keepalive(every);
    }
    early.clear();
}

/// Queue a writer's request with `enqueue` and wait on `mail` for its
/// answer, `gone` saying no writer will post it. An audit's stream is
/// first held out of its slot by `take`, before the request is queued:
/// once queued, the writer may lock the slot through its whole
/// checkpoint, and the keepalives sent from here after each `every` of
/// silence need no lock it holds. `Err` when the queue refused the
/// request, with the stream to give back.
fn queue_wait(
    mail: &super::Mail,
    take: &mut dyn FnMut() -> Option<Own>,
    enqueue: &mut dyn FnMut() -> bool,
    gone: &dyn Fn() -> bool,
    every: Duration,
) -> Result<(Option<Own>, Option<Posted>), Option<Own>> {
    mail.arm();
    let mut own = take();
    if !enqueue() {
        return Err(own);
    }
    let posted = mail.wait(&mut || {
        if let Some(o) = own.as_mut() {
            o.keepalive(every);
        }
        gone()
    });
    Ok((own, posted))
}

/// Answer a request the writer's queue refused.
fn refuse_queue(g: &mut MutexGuard<'_, Slot<'_, '_>>, stopping: bool) -> Next {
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
        Some(Kind::Txn) if !stopping => Answer::SchemaChanged,
        _ => Answer::Busy(over(stopping)),
    };
    send(&mut c.st, &a)
}

/// Why a generation's end refuses a request.
fn over(stopping: bool) -> &'static str {
    if stopping {
        "the server is stopping"
    } else {
        "the schema is changing"
    }
}

/// Whether an upload of `length` bytes may fit in the store at its
/// maximum: what is live and the blocks it takes, no margin counted.
fn may_fit(hub: &Hub<'_>, length: u64) -> bool {
    let max = hub.engine.size_max.load(Ordering::Relaxed) / BLOCK64;
    hub.db
        .space()
        .is_ok_and(|s| s.prefix.saturating_add(s.used) + length.div_ceil(BLOCK64) <= max)
}

/// A connection's stream held by its thread, out of the slot, while a
/// backup, export or verify waits on the writer's checkpoint: only this
/// thread writes to it until the answer is posted and it is put back,
/// so keepalives and the answer never interleave.
struct Own {
    stream: Option<UnixStream>,
    last: Instant,
    limit: Duration,
    broken: bool,
}

impl Own {
    fn take(st: &mut St<'_>) -> Self {
        Self {
            stream: st.stream.take(),
            last: st.last,
            limit: st.write_limit,
            broken: false,
        }
    }

    /// An empty `Stream` frame once the connection has been silent for
    /// `every`, so that its reader's timeout bounds a silence, not the
    /// wait (DESIGN.md §17). A write that fails, whole or after a part,
    /// shuts the stream down: no frame follows it.
    fn keepalive(&mut self, every: Duration) {
        if self.broken || self.last.elapsed() < every {
            return;
        }
        let mut b = [0u8; 32];
        let n = encode(&mut b, &Answer::Stream(&[]));
        let sent = match (self.stream.as_mut(), b.get(..n)) {
            (Some(s), Some(frame)) => write_by(s, &mut [IoSlice::new(frame)], self.limit),
            _ => false,
        };
        if sent {
            self.last = Instant::now();
        } else {
            self.broken = true;
            if let Some(s) = self.stream.as_ref() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    /// Put the stream back: false if a keepalive broke it.
    fn put(self, st: &mut St<'_>) -> bool {
        st.stream = self.stream;
        st.last = self.last;
        !self.broken
    }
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
        Request::Now => match hub.db.store_now_ms() {
            Ok(now) => send(st, &Answer::Time(u64::try_from(now).unwrap_or(0))),
            Err(e) => send(st, &answer::store_error(&e)),
        },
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
            end_snap(hub, i, st);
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
            end_snap(hub, i, st);
            send(st, &Answer::Ended)
        }
        Request::Query {
            statement,
            args,
            continuation,
        } => {
            // A generation has executors exactly when it has a catalog.
            let (Some(r), Some(execs)) = (schema_role, gen.execs) else {
                return send(st, &Answer::SchemaChanged);
            };
            if !answer::grants(gen.s, r, statement) {
                return send(st, &Answer::Denied("not granted"));
            }
            // Before the wait for an executor, which it would take only to
            // give back.
            if expired(st) {
                end_snap(hub, i, st);
                return send(st, &answer::SNAPSHOT_EXPIRED);
            }
            let call = Call {
                statement,
                args,
                uploads: &[],
            };
            let deadline = query_deadline(hub, st);
            let page = execs.with_executor(
                st.role,
                || hub.now_ns(),
                deadline,
                |exec| {
                    if let Some(o) = hub.obs.get(i) {
                        o.statement.store(u32::from(statement), Ordering::Relaxed);
                    }
                    query(hub, gen, i, st, exec, &call, continuation)
                },
            );
            if let Some(o) = hub.obs.get(i) {
                o.statement.store(u32::MAX, Ordering::Relaxed);
            }
            match page {
                Some(Page::Write { rows, done }) => write_page(st, rows, done),
                Some(Page::Close) => Next::Close,
                None => send(st, &Answer::Busy("the role's executors are in use")),
            }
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
                    st.room_until =
                        Instant::now() + Duration::from_millis(u64::from(head.deadline_ms));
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
            st.tee = None;
            st.refused = None;
            sync_held(hub, st);
            if schema_role.is_none() {
                return send(st, &Answer::SchemaChanged);
            }
            // The store's uploads are 24 in all: a role without a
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
            // Under an archive its bytes go to the archive too, there
            // before its ticket is answered (DESIGN.md §17).
            let tee = match hub
                .archive
                .dir
                .as_ref()
                .map(|d| crate::archive::Tee::begin(d, i))
            {
                Some(Err(e)) => {
                    count.fetch_sub(1, Ordering::SeqCst);
                    st.held -= 1;
                    hub.log.line(format_args!("archive: an upload's copy: {e}"));
                    return send(st, &Answer::Busy("the archive"));
                }
                Some(Ok(t)) => Some(t),
                None => None,
            };
            let hold = Duration::from_millis(u64::from(timeout)).min(UPLOAD_HOLD);
            let until = Instant::now() + hold;
            let gone = || hub.ending() || !hub.running();
            let begun = loop {
                let turns = hub.room.turns();
                let r = hub.db.begin_upload(length, sha256, u64::from(timeout));
                if !r.as_ref().is_err_and(short) || !may_fit(hub, length) {
                    break r;
                }
                // The writer takes its need now rather than at a tick.
                hub.queue.wake();
                if !hub.room.wait(turns, until, &gone) {
                    break r;
                }
            };
            match begun {
                Ok(up) => {
                    // Its trigram set, extracted as its bytes arrive,
                    // while a trigram index is on a blob column. A set's
                    // buffer is one of an upload or a ticket the role
                    // counted, so the pool has one (DESIGN.md §10, §14).
                    let sets = hub.sets;
                    let set = if gen.blob_trigrams { sets.take() } else { None };
                    st.upload = Some(Uploading { up, set });
                    st.tee = tee;
                    st.upload_until = hub
                        .now_ns()
                        .saturating_add(u64::from(timeout).saturating_mul(1_000_000));
                    send(st, &Answer::Uploading)
                }
                Err(e) => {
                    count.fetch_sub(1, Ordering::SeqCst);
                    st.held -= 1;
                    match e {
                        e if short(&e) && gone() => {
                            send(st, &Answer::Busy(over(hub.stopping() || !hub.running())))
                        }
                        // Too few blocks or too many extents for one
                        // manifest. Both require a change in available
                        // space (DESIGN.md §6, §11, §16).
                        Error::Space => {
                            hub.engine.space_refusals.fetch_add(1, Ordering::Relaxed);
                            send(
                                st,
                                &Answer::Aborted {
                                    reason: AbortReason::Space,
                                    call: 0,
                                },
                            )
                        }
                        Error::Invalid(m) => send(st, &Answer::Denied(m)),
                        e => send(st, &answer::store_error(&e)),
                    }
                }
            }
        }
        Request::BlobData(d) => {
            if let Some(u) = st.upload.as_mut() {
                if let Err(e) = u.up.write(d) {
                    st.upload = None;
                    st.tee = None;
                    st.refused = Some(match e {
                        Error::Invalid(_) => Refused::Invalid,
                        e => Refused::Store(e),
                    });
                } else if let Some(Err(e)) = st.tee.as_mut().map(|t| t.write(d)) {
                    hub.log.line(format_args!("archive: an upload's copy: {e}"));
                    st.upload = None;
                    st.tee = None;
                    st.refused = Some(Refused::Archive);
                } else if let Some(s) = u.set.as_mut() {
                    // The bytes the store took, as its hash did.
                    s.write(d);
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
                    Refused::Archive => send(st, &Answer::Busy("the archive")),
                };
            }
            let Some(Uploading { up, mut set }) = st.upload.take() else {
                return Next::Close;
            };
            let tee = st.tee.take();
            match up.end() {
                Ok(t) => {
                    let id = *t.id();
                    if let Some(s) = set.as_mut() {
                        s.end();
                    }
                    // The archive has the bytes before the ticket is
                    // answered; else the ticket goes, its extents with
                    // it (DESIGN.md §17).
                    if let Some(Err(e)) = tee.map(|c| c.finish(&id)) {
                        drop(t);
                        hub.log.line(format_args!("archive: an upload's copy: {e}"));
                        return send(st, &Answer::Busy("the archive"));
                    }
                    // A ticket for the same blob is superseded: the
                    // writer links the first it finds, so the new one
                    // takes its slot, and the old one's extents and set
                    // go back now.
                    let same = st
                        .tickets
                        .iter()
                        .position(|h| h.as_ref().is_some_and(|h| *h.ticket.id() == id));
                    let free = st.tickets.iter().position(Option::is_none);
                    let at = same
                        .or(free)
                        .unwrap_or(st.tickets_next % st.tickets.len().max(1));
                    st.tickets_next = at.wrapping_add(1);
                    if let Some(slot) = st.tickets.get_mut(at) {
                        *slot = Some(Held { ticket: t, set });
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
        } => blob_read(hub, i, st, handle, offset, length),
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
            txn_pages: hub.db.cache().txn_pages(),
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

/// Whether the connection's `Begin` snapshot is revoked or past its age
/// limit.
fn expired(st: &St<'_>) -> bool {
    st.snap
        .as_ref()
        .is_some_and(|s| !s.valid() || s.age_ns() > st.snap_limit)
}

/// The snapshot slot `i`'s query reads: the connection's `Begin` one,
/// dropped and refused once [`expired`], or a new one.
fn query_snap<'d>(hub: &Hub<'d>, i: usize, st: &mut St<'d>) -> Result<SSnap<'d>, Error> {
    if expired(st) {
        end_snap(hub, i, st);
        return Err(Error::SnapshotExpired);
    }
    match st.snap.take() {
        Some(s) => Ok(s),
        None => hub.db.snapshot(),
    }
}

/// What a query leaves to write once its executor is back in the pool.
enum Page {
    /// `out`'s first `rows` bytes and `done` of the scratch from
    /// `DONE_AT`, as [`write_page`] writes them: a page's last rows and
    /// `Done`, or a refusal alone.
    Write { rows: usize, done: usize },
    /// The peer is gone, or the page's end did not encode.
    Close,
}

/// A refusal encoded in `out`, to write once the executor is back.
fn refusal(st: &mut St<'_>, a: &Answer<'_>) -> Page {
    Page::Write {
        rows: encode(&mut st.out, a),
        done: 0,
    }
}

/// Run a query on `exec`, sending its rows a frame at a time: the one
/// write made holding an executor, each frame within `HELD_WRITE`. Its
/// last rows and `Done`, its continuation copied out, or its refusal
/// are encoded here and written by the caller once the executor is
/// back in the pool (DESIGN.md §16).
fn query<'d>(
    hub: &Hub<'d>,
    gen: &Gen<'_>,
    i: usize,
    st: &mut St<'d>,
    exec: &mut Executor<'_>,
    call: &Call<'_>,
    continuation: Option<&[u8]>,
) -> Page {
    let held = st.snap.is_some();
    // A `Begin` snapshot may have expired during the wait.
    let snap = match query_snap(hub, i, st) {
        Ok(s) => s,
        Err(e) => return refusal(st, &answer::store_error(&e)),
    };
    let shape = Shape::query(gen.s, call.statement).ok();
    let name = hub.cfg.roles().get(st.role).map_or("", |r| r.name());
    let mut late_at = Late::new(query_deadline(hub, st));
    let held_write = st.write_limit.min(HELD_WRITE);
    let mut used = 0usize;
    let mut late = false;
    // Remember a page only on Done. Even a refusal after streamed
    // frames leaves all earlier pages' grants intact.
    let mut page_len = st.handles_len;
    let mut full = false;
    let mut lost = false;
    let r = {
        let St {
            stream,
            out,
            scratch,
            handles,
            ..
        } = &mut *st;
        let mut sink = |row: &[u8]| -> Result<(), ExecError> {
            if late_at.row(|| hub.now_ns()) {
                late = true;
                return Err(ExecError::Budget("deadline"));
            }
            if used + row.len() > BODY_MAX && used > 0 {
                if late_at.frame(|| hub.now_ns()) {
                    late = true;
                    return Err(ExecError::Budget("deadline"));
                }
                let rows = scratch.as_slice().get(..used).unwrap_or_default();
                let n = encode(out, &Answer::Rows(rows));
                let sent = match (stream.as_mut(), out.as_slice().get(..n)) {
                    (Some(s), Some(b)) => write_by(s, &mut [IoSlice::new(b)], held_write),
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
                let shape = shape.as_ref().ok_or(ExecError::Invalid("query shape"))?;
                let rows = Rows::new(shape, row).map_err(|_| ExecError::Invalid("query row"))?;
                if !record(rows, handles, &mut page_len) {
                    full = true;
                    return Err(ExecError::Budget("snapshot handles"));
                }
            }
            Ok(())
        };
        exec.query(&snap, name, call, continuation, &mut sink)
    };
    // Encoded while the executor is held, its continuation with it.
    let mut rows_len = 0;
    let mut done_len = 0;
    if let (Ok(d), false, false) = (&r, lost, late) {
        st.handles_len = page_len;
        let St { out, scratch, .. } = &mut *st;
        if used > 0 {
            let rows = scratch.as_slice().get(..used).unwrap_or_default();
            rows_len = encode(out, &Answer::Rows(rows));
        }
        let cont = if d.partial { exec.continuation() } else { &[] };
        let a = Answer::Done {
            partial: d.partial,
            rows: u32::try_from(d.rows).unwrap_or(u32::MAX),
            work: d.work,
            continuation: cont,
        };
        done_len = scratch.get_mut(DONE_AT..).map_or(0, |b| encode(b, &a));
    }
    // Expired or revoked as the page ran: answered so, a `Begin`
    // snapshot ends with it, else kept for its next query to find.
    let ends = !lost && !late && matches!(r, Err(ExecError::Store(Error::SnapshotExpired)));
    if held && !ends {
        st.snap = Some(snap);
    } else {
        drop(snap);
        if held {
            end_snap(hub, i, st);
        }
    }
    if lost {
        return Page::Close;
    }
    if late {
        return refusal(st, &Answer::Deadline);
    }
    match r {
        Ok(_) if done_len == 0 => Page::Close,
        Ok(_) => Page::Write {
            rows: rows_len,
            done: done_len,
        },
        Err(_) if full => refusal(
            st,
            &Answer::Aborted {
                reason: AbortReason::Handles,
                call: 0,
            },
        ),
        Err(e) => refusal(st, &answer::query_error(&e)),
    }
}

/// Remember the blob ids of a row the snapshot's query gave.
fn record(rows: Rows<'_>, handles: &mut [[u8; 32]], len: &mut usize) -> bool {
    for r in rows {
        for v in r.iter() {
            if let td_db_types::Value::Blob(id) = v {
                if handles.get(..*len).is_some_and(|seen| seen.contains(id)) {
                    continue;
                }
                let Some(slot) = handles.get_mut(*len) else {
                    return false;
                };
                *slot = *id;
                *len += 1;
            }
        }
    }
    true
}

fn blob_read(
    hub: &Hub<'_>,
    i: usize,
    st: &mut St<'_>,
    handle: &[u8; 32],
    offset: u64,
    length: u32,
) -> Next {
    let known = st
        .handles
        .as_slice()
        .get(..st.handles_len)
        .unwrap_or_default()
        .contains(handle);
    if expired(st) {
        end_snap(hub, i, st);
        return send(st, &answer::SNAPSHOT_EXPIRED);
    }
    let r = {
        let St { snap, scratch, .. } = &mut *st;
        let Some(snap) = snap.as_ref().filter(|_| known) else {
            return send(st, &invalid());
        };
        let out = scratch.get_mut(..length as usize).unwrap_or_default();
        match snap.blob(handle) {
            Ok(Some(b)) => {
                #[cfg(test)]
                expire_read(hub, snap);
                b.read(offset, out)
            }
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
        // Expired or revoked since the check, as the blob was read.
        Err(Error::SnapshotExpired) => {
            end_snap(hub, i, st);
            send(st, &answer::SNAPSHOT_EXPIRED)
        }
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
        Admin::Verify | Admin::Backup | Admin::Export => Next::QueueAudit,
        Admin::SetBarrier => match body {
            [0 | 1] => Next::Queue,
            _ => refuse(st, "a barrier body is set:u8, 0 or 1"),
        },
        Admin::Follow => send(st, &Answer::Denied("not built yet: section 17's steps")),
        Admin::Grow => match body.len() {
            8 => Next::Queue,
            _ => refuse(st, "a grow body is to:u64"),
        },
    }
}

fn refuse(st: &mut St<'_>, message: &str) -> Next {
    let mut b = [0u8; 260];
    let n = adm::refused(&mut b, message);
    send(st, &Answer::Status(b.get(..n).unwrap_or_default()))
}

/// The archive's `Stats` lines (DESIGN.md §16).
fn archive_stats(hub: &Hub<'_>, t: &mut Text<'_>) {
    let r = Ordering::Relaxed;
    let log = hub.db.log_state().unwrap_or_default();
    let a = &hub.archive;
    if let Some(dir) = a.dir.as_ref() {
        let _ = write!(
            t,
            "archive {}\narchive_start_lsn {}\narchived_lsn {}\narchive_behind_bytes {}\n\
             archive_segments {}\narchive_stalled {}\n",
            dir.path().display(),
            a.start_lsn.load(r),
            log.archived_lsn,
            log.end.lsn.saturating_sub(log.archived_lsn),
            a.segments.load(r),
            u8::from(a.stalled.load(r)),
        );
    }
}

/// Where the store's space is, in bytes, from one reading of the free
/// set: the size is the prefix, used, pending, upload and free bytes;
/// then the growth, as the writer last published it (DESIGN.md §16).
fn space_stats(hub: &Hub<'_>, t: &mut Text<'_>) {
    let s = hub.db.space().unwrap_or_default();
    let bytes = |blocks: u64| blocks.saturating_mul(BLOCK64);
    let e = &hub.engine;
    let r = Ordering::Relaxed;
    // Acquire: the `grows` the writer counted before this state, which
    // is one word with its target.
    let (state, target) = unpack(e.growth.load(Ordering::Acquire));
    let state = match state {
        GROW_OFF => "off",
        GROW_FILLING => "filling",
        GROW_WAITING => "waiting",
        GROW_AT_MAX => "at-max",
        _ => "idle",
    };
    let _ = write!(
        t,
        "size_bytes {}\nsize_max_bytes {}\nprefix_bytes {}\nused_bytes {}\n\
         pending_bytes {}\nupload_bytes {}\nfree_bytes {}\nreserve_bytes {}\n\
         usable_bytes {}\nspace_refusals {}\ngrow_state {state}\ngrow_target_bytes {}\n\
         grow_filled_bytes {}\ngrows {}\ngrow_failures {}\n\
         disk_free_bytes {}\n",
        bytes(s.size),
        e.size_max.load(r).max(bytes(s.size)),
        bytes(s.prefix),
        bytes(s.used),
        bytes(s.pending),
        bytes(s.upload),
        bytes(s.free),
        bytes(s.reserve),
        bytes(s.usable()),
        e.space_refusals.load(r),
        target,
        e.grow_filled.load(r).saturating_sub(bytes(s.size)),
        e.grows.load(r),
        e.grow_failures.load(r),
        file::disk_free(hub.db.cache().storage().file()),
    );
}

/// `Stats`: `name value` lines in a `Stream` frame, then `Status`.
fn stats(hub: &Hub<'_>, gen: &Gen<'_>, st: &mut St<'_>) -> Next {
    let e = &hub.engine;
    let migration = match e.migration.load(Ordering::Relaxed) {
        1 => "prepared",
        2 => "begun",
        3 => "ready",
        4 => "failed",
        5 => "refused",
        _ => "none",
    };
    let cache = hub.db.cache();
    let mut t = Text {
        buf: st.scratch.get_mut(..BODY_MAX).unwrap_or_default(),
        len: 0,
    };
    let r = Ordering::Relaxed;
    let rows = e.migration_rows.load(r);
    let _ = write!(
        t,
        "version {}\ncommit_seq {}\nlog_used {}\nlog_capacity {}\n\
         clock_gap_ms {}\ncheckpoints {}\ncheckpoint_parts {}\n\
         groups {}\nmaintenance {}\n\
         migration {}\nmigration_rows {}\nmigration_rows_most {}\n\
         migration_idle_ms {}\nmigration_short_bytes {}\n\
         snapshots {}\ncache_frames {}\ncache_dirty {}\n\
         uptime_ms {}\nmemory_bytes {}\nholds {}\nbarrier {}\n",
        gen.version(),
        e.commit_seq.load(r),
        e.log_used.load(r),
        e.log_capacity.load(r),
        e.clock_gap_ms.load(r),
        e.checkpoints.load(r),
        e.parts.load(r),
        e.groups.load(r),
        e.maintenance.load(r),
        migration,
        rows,
        e.migration_rows_most.load(r).max(rows),
        hub.ms().saturating_sub(e.migration_moved.load(r)),
        e.migration_short.load(r),
        hub.db.snapshots(),
        cache.frames(),
        cache.dirty(),
        hub.ms(),
        e.memory.load(r),
        hub.db.holds(),
        u8::from(hub.barrier.load(Ordering::SeqCst)),
    );
    space_stats(hub, &mut t);
    archive_stats(hub, &mut t);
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
    let rows = encode(out, &Answer::Stream(text));
    // Its `Status` goes with it, in one write (DESIGN.md §16).
    let done = scratch
        .get_mut(DONE_AT..)
        .map_or(0, |b| encode(b, &Answer::Status(&[adm::OK])));
    write_page(st, rows, done)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::io::Read;

    /// A writer that takes at most `take` bytes a call, after any
    /// interruptions queued, and records the waits it was given.
    struct Trickle {
        got: Vec<u8>,
        take: usize,
        interrupt: u32,
        waits: Vec<Duration>,
    }

    impl Write for Trickle {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.write_vectored(&[IoSlice::new(b)])
        }

        fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
            if self.interrupt > 0 {
                self.interrupt -= 1;
                return Err(io::ErrorKind::Interrupted.into());
            }
            let mut n = 0;
            for b in bufs {
                let k = b.len().min(self.take - n);
                self.got.extend_from_slice(&b[..k]);
                n += k;
            }
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Timed for Trickle {
        fn set_wait(&mut self, wait: Duration) -> io::Result<()> {
            self.waits.push(wait);
            Ok(())
        }
    }

    /// A partial vectored write that ends inside the first frame, one
    /// that spans both, and an interrupted one: every byte goes out once
    /// and in order, each write's wait no longer than the last's; a peer
    /// that takes nothing fails it.
    #[test]
    fn write_by_resumes_a_partial_vectored_write() {
        let (a, b) = (b"rows-frame".as_slice(), b"done".as_slice());
        let mut w = Trickle {
            got: Vec::new(),
            take: 4,
            interrupt: 1,
            waits: Vec::new(),
        };
        let limit = Duration::from_secs(10);
        let mut bufs = [IoSlice::new(&[]), IoSlice::new(a), IoSlice::new(b)];
        assert!(write_by(&mut w, &mut bufs, limit));
        assert_eq!(w.got, b"rows-framedone");
        // 4, 4 (to "rows-fra"), 4 spanning ("me" + "do"), 2: and the
        // interrupted one first.
        assert_eq!(w.waits.len(), 5);
        assert!(w.waits.windows(2).all(|p| p[1] <= p[0]));
        assert!(w.waits.iter().all(|&d| d <= limit && !d.is_zero()));
        let mut dead = Trickle {
            got: Vec::new(),
            take: 0,
            interrupt: 0,
            waits: Vec::new(),
        };
        assert!(!write_by(&mut dead, &mut [IoSlice::new(a)], limit));
        // Nothing to write: no wait set, nothing written.
        assert!(write_by(&mut dead, &mut [IoSlice::new(&[])], limit));
        assert!(dead.waits.len() == 1 && dead.got.is_empty());
    }

    /// A page judges its deadline at every 64th row and at each frame:
    /// a 128-row page reads the clock twice, not 128 times, a point
    /// query not at all, and a page past its deadline ends within 64
    /// rows.
    #[test]
    fn a_page_judges_its_deadline_every_64_rows() {
        let readings = std::cell::Cell::new(0u32);
        let clock = std::cell::Cell::new(0u64);
        let now = || {
            readings.set(readings.get() + 1);
            clock.get()
        };
        let mut late = Late::new(100);
        assert!(!late.row(now));
        assert_eq!(readings.get(), 0);
        for _ in 1..128 {
            assert!(!late.row(now));
        }
        assert_eq!(readings.get(), 2);
        assert!(!late.frame(now));
        assert_eq!(readings.get(), 3);
        // Past it after the 130th row: the 192nd, the next judged, ends.
        for _ in 128..130 {
            assert!(!late.row(now));
        }
        clock.set(101);
        let ended = (131..=256).find(|_| late.row(now));
        assert_eq!(ended, Some(192));
        assert!(late.frame(now));
    }

    fn keepalive_frame() -> Vec<u8> {
        let mut b = [0u8; 32];
        let n = encode(&mut b, &Answer::Stream(&[]));
        b[..n].to_vec()
    }

    /// Whoever writes the pages first may be in one sync for long: the
    /// reader hears of it all the same.
    #[test]
    fn keepalives_go_on_while_the_pages_are_written_first() {
        let (a, peer) = UnixStream::pair().unwrap();
        let every = Duration::from_millis(20);
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut own = Own {
            stream: Some(a),
            last: Instant::now(),
            limit: Duration::from_secs(1),
            broken: false,
        };
        let early = Early::default();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !early.asked() {
                    std::thread::sleep(Duration::from_millis(1));
                }
                early.begins();
                // Its one sync lasts until two of them have come.
                let mut two = vec![0; 2 * keepalive_frame().len()];
                (&peer).read_exact(&mut two).unwrap();
                assert_eq!(two, keepalive_frame().repeat(2));
                early.ends();
            });
            await_pages(&early, &mut own, every, &|| false);
        });
        assert!(!own.broken && !early.written());
        // Nobody writes them any more, or nobody reads.
        await_pages(&early, &mut own, every, &|| true);
        drop(peer);
        await_pages(&early, &mut own, every, &|| false);
        assert!(own.broken && !early.asked());
    }

    #[test]
    fn keepalives_go_on_while_the_writer_holds_the_slot() {
        let (a, mut peer) = UnixStream::pair().unwrap();
        let slot = Mutex::new(Some(a));
        let mail = super::super::Mail::new();
        let (held, writer_holds) = std::sync::mpsc::channel();
        let mut own = None;
        let (frames, first) = std::sync::mpsc::channel();
        let limit = Some(Duration::from_secs(10));
        peer.set_read_timeout(limit).unwrap();
        std::thread::scope(|sc| {
            let mut take = || {
                Some(Own {
                    stream: slot.lock().unwrap().take(),
                    last: Instant::now(),
                    limit: Duration::from_secs(1),
                    broken: false,
                })
            };
            // Queued, the writer takes the slot at once, before this
            // thread runs again, and holds it until two keepalives have
            // reached the peer, then posts its answer.
            let mut enqueue = || {
                let held = held.clone();
                let mail = &mail;
                let (slot, peer, frames) = (&slot, &peer, frames.clone());
                sc.spawn(move || {
                    let _g = slot.lock().unwrap();
                    held.send(()).unwrap();
                    let mut two = vec![0; 2 * keepalive_frame().len()];
                    let mut peer = peer;
                    let read = peer.read_exact(&mut two);
                    mail.post(Posted::Answer);
                    read.unwrap();
                    frames.send(two).unwrap();
                });
                writer_holds.recv().unwrap();
                true
            };
            let r = queue_wait(
                &mail,
                &mut take,
                &mut enqueue,
                &|| false,
                Duration::from_millis(50),
            );
            let (o, posted) = r.ok().unwrap();
            assert_eq!(posted, Some(Posted::Answer));
            own = o;
        });
        // Every frame whole, and the answer's after them all: written
        // by this thread alone once the stream is back.
        let mut own = own.unwrap();
        assert!(!own.broken);
        let mut s = own.stream.take().unwrap();
        s.write_all(b"answer").unwrap();
        drop(s);
        let mut got = first.recv().unwrap();
        peer.read_to_end(&mut got).unwrap();
        let k = keepalive_frame();
        let (frames, answer) = got.split_at(got.len() - 6);
        assert_eq!(answer, b"answer");
        for f in frames.chunks(k.len()) {
            assert_eq!(f, &k[..]);
        }
    }

    #[test]
    fn a_posted_answer_wins_over_a_writer_gone() {
        let mail = super::super::Mail::new();
        mail.arm();
        // The writer posts, then ends, while the wait asks whether it is
        // gone: its answer is taken, not refused as lost.
        let posted = mail.wait(&mut || {
            mail.post(Posted::Short(Error::Space));
            true
        });
        assert_eq!(posted, Some(Posted::Short(Error::Space)));
        // The slot's next request has none until it is posted.
        mail.arm();
        assert_eq!(mail.wait(&mut || true), None);
    }

    #[test]
    fn a_slow_keepalive_never_holds_up_the_post() {
        use std::sync::atomic::AtomicBool;
        let mail = super::super::Mail::new();
        mail.arm();
        let asked = AtomicBool::new(false);
        let done = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !asked.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
                mail.post(Posted::Answer);
                done.store(true, Ordering::SeqCst);
            });
            // A keepalive's write to a slow reader: it ends only once the
            // post has, which a post it held up never would.
            let mut within = false;
            let posted = mail.wait(&mut || {
                asked.store(true, Ordering::SeqCst);
                let t = Instant::now();
                while !done.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(10) {
                    std::thread::yield_now();
                }
                within = done.load(Ordering::SeqCst);
                false
            });
            assert_eq!(posted, Some(Posted::Answer));
            assert!(within, "the post waited for the keepalive");
        });
    }

    #[test]
    fn a_keepalive_that_fails_ends_the_stream() {
        let (a, mut peer) = UnixStream::pair().unwrap();
        // A peer that stopped reading: its buffer full.
        a.set_nonblocking(true).unwrap();
        let mut filled = 0usize;
        let mut w = &a;
        for chunk in [4096usize, 1] {
            let b = vec![7u8; chunk];
            while let Ok(n) = w.write(&b) {
                filled += n;
            }
        }
        a.set_nonblocking(false).unwrap();
        let mut own = Own {
            stream: Some(a),
            last: Instant::now() - Duration::from_secs(60),
            limit: Duration::from_millis(50),
            broken: false,
        };
        own.keepalive(Duration::from_millis(1));
        assert!(own.broken);
        own.keepalive(Duration::from_millis(1));
        // Shut down: what was written, at most a part of the one frame,
        // then the end; no frame follows the failure.
        let mut got = Vec::new();
        peer.read_to_end(&mut got).unwrap();
        assert!(got.len() >= filled, "{} of {filled}", got.len());
        let tail = &got[filled..];
        assert!(tail.len() < keepalive_frame().len());
        assert!(keepalive_frame().starts_with(tail));
    }
}
