//! The serving process (DESIGN.md §16): one store, its role sockets
//! and the admin's, one writer thread, one checkpoint thread, one
//! acceptor a socket and a connection thread a slot.
//!
//! Everything a request touches is allocated before the first is read:
//! each slot's frame buffers and blob handles when the server starts,
//! the executor pool when a schema generation starts. A generation is the
//! span one active schema serves: an activation ends it, the writer
//! drains its queue, the connection threads return between requests,
//! and the next generation reads the new catalog and starts them again
//! over the same connections, which keep their streams, snapshots,
//! uploads and partly read frames. A connection bound by `Hello` to the
//! old schema's digest is answered `SchemaChanged` from then on.

pub mod admin;
pub mod answer;
mod archiver;
mod clock;
mod conn;
mod growlog;
mod hold;
mod log;
mod room;
mod serve;
mod tset;
mod wake;
mod writer;

#[cfg(test)]
pub(crate) use archiver::FAIL_SEGMENT_SYNC;
#[cfg(test)]
pub(crate) use archiver::{ARCHIVER_BYTES, PAUSE};
#[cfg(test)]
pub(crate) use clock::AHEAD_MS;
#[cfg(test)]
pub(crate) use conn::{EXPIRE_READ, PAUSED_FLAGS, PAUSE_FLAGS};
#[cfg(test)]
pub(crate) use hold::{PAUSED_STATUS, PAUSE_STATUS};
#[cfg(test)]
pub(crate) use room::HELD;
#[cfg(test)]
pub(crate) use serve::{audit_bytes, effective_uid, serve_with_budget, upload_sets, AS_ROOT};
pub(crate) use serve::{audit_store, budget_limit};
pub use serve::{serve, Exit, Fail, Options, Where};
// td-db-bench measures an upload's trigram extraction (DESIGN.md §20),
// and an import extracts its blobs' sets (§17).
pub(crate) use tset::{on_blob, Set, Sets, SET_BYTES};
pub(crate) use writer::EXEC_BYTES;
#[cfg(test)]
pub(crate) use writer::{FAIL_BUILDER, FAIL_GENERATION, FAIL_QUEUED};

use crate::catalog::Catalog;
use crate::config::{Config, Role, ADMIN_SLOTS, ROLES_MAX};
use crate::exec::Executor;
use clock::ServerClock;
pub(crate) use growlog::{GrowLog, GROW_AT_MAX, GROW_FILLING, GROW_IDLE, GROW_OFF, GROW_WAITING};
use log::Log;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db::blob::{Ticket, Upload, MAX_UPLOADS};
use td_db::db::{Db, Snapshot, Sweep};
use td_db::engine::Engine;
use td_db::io::FileStorage;
use td_db_client::schema::{Schema, SOURCE_MAX};
use td_db_client::wire::{Answer, BODY_MAX, BUF, CALLS_MAX, CONTINUATION_MAX, HEAD};
use wake::Wake;

pub(crate) type SDb<'d> = Db<&'d FileStorage, &'d ServerClock>;
pub(crate) type SEngine<'d> = Engine<'d, &'d FileStorage, &'d ServerClock>;
pub(crate) type SSnap<'d> = Snapshot<'d, &'d FileStorage, &'d ServerClock>;
pub(crate) type SUpload<'d> = Upload<'d, &'d FileStorage, &'d ServerClock>;
pub(crate) type STicket<'d> = Ticket<'d, &'d FileStorage, &'d ServerClock>;

/// How often a blocked thread looks at the server's state.
pub(crate) const TICK: Duration = Duration::from_millis(100);
/// A connection idle inside a snapshot past this is closed.
pub(crate) const SNAPSHOT_IDLE: Duration = Duration::from_secs(30);
/// Blob handles a connection's snapshot remembers for `BlobRead`.
pub(crate) const HANDLES: usize = 1024;
/// What one slot's buffers take: a request, an answer and a scratch of
/// a frame each, and its blob handles.
pub(crate) const SLOT_BYTES: usize = 2 * (BUF + 4096) + SCRATCH + HANDLES * 32;
/// Where in a slot's scratch a query's `Done` is encoded, past its
/// rows, while its executor is held; the scratch's length.
pub(crate) const DONE_AT: usize = BUF + 4096;
pub(crate) const SCRATCH: usize = DONE_AT + HEAD + 64 + CONTINUATION_MAX;
// A `Txn`'s canonical bytes fit the scratch before `DONE_AT`: each
// call's two-byte statement becomes a four-byte id and a four-byte
// length.
const _: () = assert!(BODY_MAX + 6 * CALLS_MAX <= DONE_AT);
// A receipt lists each call's statement.
const _: () = assert!(CALLS_MAX == td_db::receipt::MAX_STATEMENTS);

/// What a generation's writer ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// An activation committed: start the next generation.
    Swap,
    Stop,
    Failed,
}

/// Where the server stands.
const RUN: u8 = 0;
const STOP: u8 = 1;
const FAILED: u8 = 2;

/// [`Hub::early`]: no checkpoint waits for its pages to be written first;
/// one does; they are, as far as is worth it.
const NONE: u8 = 0;
const ASKED: u8 = 1;
const WRITTEN: u8 = 2;

/// The writer's queue: slots whose request waits, in order. Each slot
/// has at most one, so it never holds more than the slots.
pub(crate) struct Queue {
    inner: Mutex<Ring>,
    moved: Condvar,
}

struct Ring {
    buf: Vec<u16>,
    head: usize,
    len: usize,
    open: bool,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

impl Queue {
    fn new(budget: &Budget, slots: usize) -> Result<Self, td_alloc::Error> {
        Ok(Self {
            inner: Mutex::new(Ring {
                buf: td_alloc::filled_vec(budget, slots, 0)?,
                head: 0,
                len: 0,
                open: false,
            }),
            moved: Condvar::new(),
        })
    }

    /// Queue `slot`'s request; false once the queue is closed.
    pub(crate) fn enqueue(&self, slot: u16) -> bool {
        let mut r = lock(&self.inner);
        let cap = r.buf.len();
        if !r.open || r.len >= cap || cap == 0 {
            return false;
        }
        let at = (r.head + r.len) % cap;
        if let Some(s) = r.buf.get_mut(at) {
            *s = slot;
        }
        r.len += 1;
        drop(r);
        self.moved.notify_one();
        true
    }

    /// Take up to `out.len()` slots, waiting at most `wait` for one;
    /// only those of the first one's `class` are taken, and a slot of
    /// class 1, the admin's, alone: the writer answers one at a time.
    pub(crate) fn pop(&self, out: &mut [u16], wait: Duration, class: &dyn Fn(u16) -> u8) -> usize {
        let mut r = lock(&self.inner);
        if r.len == 0 && !wait.is_zero() {
            r = match self.moved.wait_timeout(r, wait) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
        }
        let cap = r.buf.len();
        let mut n = 0;
        let mut first = None;
        while n < out.len() && r.len > 0 && cap > 0 {
            let s = r.buf.get(r.head).copied().unwrap_or(0);
            let c = class(s);
            if first.is_some_and(|f| f != c) {
                break;
            }
            first = Some(c);
            if let Some(o) = out.get_mut(n) {
                *o = s;
            }
            n += 1;
            r.head = (r.head + 1) % cap;
            r.len -= 1;
            if c == 1 {
                break;
            }
        }
        n
    }

    pub(crate) fn wake(&self) {
        self.moved.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        lock(&self.inner).len == 0
    }

    /// Open or close it; a closed queue takes nothing more.
    pub(crate) fn set_open(&self, open: bool) {
        lock(&self.inner).open = open;
    }
}

/// What the writer posts of one request, in its slot's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Posted {
    /// Its answer.
    Answer,
    /// Its answer, by which a transaction is refused for want of blocks,
    /// nothing of it applied: a growth may give them.
    Short(td_db::error::Error),
}

/// A slot's answer is ready.
pub(crate) struct Mail {
    done: Mutex<Option<Posted>>,
    posted: Condvar,
}

impl Mail {
    fn new() -> Self {
        Self {
            done: Mutex::new(None),
            posted: Condvar::new(),
        }
    }

    pub(crate) fn arm(&self) {
        *lock(&self.done) = None;
    }

    pub(crate) fn post(&self, posted: Posted) {
        *lock(&self.done) = Some(posted);
        self.posted.notify_all();
    }

    /// Wait for the answer: what was posted, or `None` if `gone` says no
    /// writer will post it, so that a lost post cannot hold a thread.
    /// `gone` is asked each tick with nothing locked: a keepalive it
    /// writes never holds up the post. A posted answer always wins: a
    /// writer that posts and then ends while `gone` runs is seen posted.
    pub(crate) fn wait(&self, gone: &mut dyn FnMut() -> bool) -> Option<Posted> {
        loop {
            let posted = *lock(&self.done);
            if posted.is_some() {
                return posted;
            }
            let ended = gone();
            let g = lock(&self.done);
            if g.is_some() || ended {
                return *g;
            }
            let g = match self.posted.wait_timeout(g, TICK) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
            if g.is_some() {
                return *g;
            }
        }
    }
}

type Handed = (Vec<Option<(UnixStream, usize)>>, usize, usize);

/// Streams admitted and waiting for a connection thread.
pub(crate) struct Handoff {
    inner: Mutex<Handed>,
    moved: Condvar,
}

impl Handoff {
    fn new(budget: &Budget, cap: usize) -> Result<Self, td_alloc::Error> {
        let mut v = td_alloc::with_capacity_in(budget, cap)?;
        for _ in 0..cap {
            td_alloc::push_in(budget, &mut v, None)?;
        }
        Ok(Self {
            inner: Mutex::new((v, 0, 0)),
            moved: Condvar::new(),
        })
    }

    /// Hand `stream` of role `role` on; it is given back when full.
    pub(crate) fn hand(&self, stream: UnixStream, role: usize) -> Result<(), UnixStream> {
        let mut g = lock(&self.inner);
        let (buf, head, len) = &mut *g;
        let cap = buf.len();
        if *len >= cap || cap == 0 {
            return Err(stream);
        }
        let at = (*head + *len) % cap;
        match buf.get_mut(at) {
            Some(s) => *s = Some((stream, role)),
            None => return Err(stream),
        }
        *len += 1;
        drop(g);
        self.moved.notify_one();
        Ok(())
    }

    /// A stream to serve, waiting at most `wait`.
    pub(crate) fn pop(&self, wait: Duration) -> Option<(UnixStream, usize)> {
        let mut g = lock(&self.inner);
        if g.2 == 0 {
            g = match self.moved.wait_timeout(g, wait) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
        }
        let (buf, head, len) = &mut *g;
        let cap = buf.len();
        if *len == 0 || cap == 0 {
            return None;
        }
        let s = buf.get_mut(*head).and_then(Option::take);
        *head = (*head + 1) % cap;
        *len -= 1;
        s
    }

    fn wake(&self) {
        self.moved.notify_all();
    }
}

/// What each slot is doing, for `Stats`.
pub(crate) struct Obs {
    /// The config role's index, the admin's past them, `u8::MAX` free.
    pub role: AtomicU8,
    /// When its snapshot began, in ms since the server started; 0 none.
    pub snap_ms: AtomicU64,
    /// The statement it runs, `u32::MAX` none.
    pub statement: AtomicU32,
    pub requests: AtomicU64,
}

impl Obs {
    fn new() -> Self {
        Self {
            role: AtomicU8::new(u8::MAX),
            snap_ms: AtomicU64::new(0),
            statement: AtomicU32::new(u32::MAX),
            requests: AtomicU64::new(0),
        }
    }
}

/// The log archive's epoch directory and what the archiver publishes
/// for `Stats` (DESIGN.md §17).
#[derive(Default)]
pub(crate) struct ArchiveObs {
    /// The store's epoch's archive directory, under an archive.
    pub dir: Option<crate::archive::At>,
    /// Where the archive's history starts.
    pub start_lsn: AtomicU64,
    /// Segments written since the server started.
    pub segments: AtomicU64,
    /// Its last step failed: it tries again each second.
    pub stalled: AtomicBool,
}

/// What the writer publishes of the engine for `Stats`.
#[derive(Default)]
pub(crate) struct EngineObs {
    pub commit_seq: AtomicU64,
    pub checkpoints: AtomicU64,
    /// Parts of pages written before a checkpoint, on other threads.
    pub parts: AtomicU64,
    pub groups: AtomicU64,
    pub log_used: AtomicU64,
    pub log_capacity: AtomicU64,
    pub clock_gap_ms: AtomicU64,
    pub maintenance: AtomicU64,
    /// Bytes the server's budget holds, once a generation started.
    pub memory: AtomicU64,
    /// 0 none, 1 prepared, 2 begun, 3 ready to activate, 4 failed,
    /// 5 prepared and refused.
    pub migration: AtomicU8,
    /// The rows the begun migration's build steps read since it began
    /// or this server took it up, and those there were then to read.
    pub migration_rows: AtomicU64,
    pub migration_rows_most: AtomicU64,
    /// The bytes the last begin refused for room lacked, 0 once one began.
    pub migration_short: AtomicU64,
    /// When a migration last began, committed a step or activated, on
    /// the server's clock ([`Hub::ms`]).
    pub migration_moved: AtomicU64,
    /// Refusals for space since start: clients' transactions answered
    /// `Aborted(Space)` and uploads answered so, by their connection;
    /// admin transactions refused "no space", by the writer.
    pub space_refusals: AtomicU64,
    /// The store's effective maximum, in bytes: the larger of
    /// `max-size` and its size, or its size under `max-size 0`.
    pub size_max: AtomicU64,
    /// The growth's state, one of `growlog`'s `GROW_*`, and its target
    /// in bytes, 0 when there is none, as one word (`growlog::pack`).
    pub growth: AtomicU64,
    /// The bytes filled, published or not: the storage's size. `Stats`
    /// reads what is past the store's size from it and its own reading
    /// of the size, so the two agree.
    pub grow_filled: AtomicU64,
    /// Publishes that raised the store's size since start: one at the
    /// end of each growth, and one at any checkpoint during its fill.
    pub grows: AtomicU64,
    /// Fills the filesystem refused for space since start.
    pub grow_failures: AtomicU64,
}

/// Admission by role (DESIGN.md §16): a role holds at most its quota,
/// and a slot past its reserve only while the slots no role reserves
/// are not all taken; the admin's two are its own.
struct Quota {
    active: [u32; ROLES_MAX + 1],
}

impl Quota {
    fn admit(&mut self, cfg: &Config, role: usize) -> bool {
        if role >= cfg.roles().len() {
            return match self.active.get_mut(ROLES_MAX) {
                Some(a) if *a < ADMIN_SLOTS => {
                    *a += 1;
                    true
                }
                _ => false,
            };
        }
        let Some(r) = cfg.roles().get(role) else {
            return false;
        };
        let mine = self.active.get(role).copied().unwrap_or(u32::MAX);
        if mine >= r.quota {
            return false;
        }
        let held: u32 = cfg
            .roles()
            .iter()
            .zip(self.active.iter())
            .map(|(r, &a)| a.max(r.reserve))
            .sum();
        if mine < r.reserve || held < cfg.connections {
            if let Some(a) = self.active.get_mut(role) {
                *a += 1;
            }
            return true;
        }
        false
    }

    fn release(&mut self, cfg: &Config, role: usize) {
        let i = role.min(cfg.roles().len());
        let i = if i == cfg.roles().len() { ROLES_MAX } else { i };
        if let Some(a) = self.active.get_mut(i) {
            *a = a.saturating_sub(1);
        }
    }
}

/// What every thread shares, across generations.
pub(crate) struct Hub<'d> {
    pub db: &'d SDb<'d>,
    pub cfg: Config,
    pub key: [u8; 32],
    pub store_id: [u8; 16],
    pub epoch: [u8; 16],
    /// The store's barrier (DESIGN.md §17): `Hello` of every role but
    /// the admin's is answered `Barrier` while it is set.
    pub barrier: AtomicBool,
    state: AtomicU8,
    ending: AtomicBool,
    /// How far the checkpoint thread is with the pages of a checkpoint
    /// that is due (DESIGN.md §6, "Written first").
    early: AtomicU8,
    pub queue: Queue,
    pub mail: Vec<Mail>,
    pub wake: Wake,
    pub room: room::Room,
    roles_in: Handoff,
    admin_in: Handoff,
    quota: Mutex<Quota>,
    pub obs: Vec<Obs>,
    pub engine: EngineObs,
    /// The writer's alone; held across generations.
    pub grow: Mutex<GrowLog>,
    pub log: Log,
    pub start: Instant,
    /// Uploads and unlinked tickets each role's connections hold.
    pub uploads: [AtomicU32; ROLES_MAX],
    /// The generation's writer has returned: nothing queued is answered.
    pub writer_done: AtomicBool,
    pub archive: ArchiveObs,
    /// The uploads' trigram sets' buffers (DESIGN.md §14).
    pub sets: &'d Sets,
    pub stoppers: &'d Stoppers,
}

impl Hub<'_> {
    pub(crate) fn running(&self) -> bool {
        self.state.load(Ordering::SeqCst) == RUN
    }

    pub(crate) fn stopping(&self) -> bool {
        self.state.load(Ordering::SeqCst) == STOP
    }

    pub(crate) fn failed(&self) -> bool {
        self.state.load(Ordering::SeqCst) == FAILED
    }

    pub(crate) fn request_stop(&self) {
        let _ = self
            .state
            .compare_exchange(RUN, STOP, Ordering::SeqCst, Ordering::SeqCst);
        self.queue.wake();
    }

    pub(crate) fn fail(&self) {
        self.state.store(FAILED, Ordering::SeqCst);
        self.queue.wake();
    }

    /// The generation is ending: threads return between requests.
    pub(crate) fn ending(&self) -> bool {
        self.ending.load(Ordering::SeqCst)
    }

    pub(crate) fn end_generation(&self) {
        self.ending.store(true, Ordering::SeqCst);
        self.queue.set_open(false);
        self.roles_in.wake();
        self.admin_in.wake();
        self.wake.poke();
        self.room.wake();
    }

    /// Whether a checkpoint waits for its pages to be written.
    pub(crate) fn checkpoint_waits(&self) -> bool {
        self.early.load(Ordering::SeqCst) != NONE
    }

    /// Have the pages of a checkpoint that is due written first: whether it
    /// may go on, since they are.
    pub(crate) fn ask_written(&self) -> bool {
        self.early
            .compare_exchange(NONE, ASKED, Ordering::SeqCst, Ordering::SeqCst)
            .is_err_and(|now| now == WRITTEN)
    }

    /// The pages of the checkpoint asked for, if any, are written.
    pub(crate) fn pages_written(&self) {
        let _ = self
            .early
            .compare_exchange(ASKED, WRITTEN, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// The checkpoint is done.
    pub(crate) fn checkpointed(&self) {
        self.early.store(NONE, Ordering::SeqCst);
    }

    /// Write the dirty pages in parts, commits between them, on a thread
    /// other than the writer's.
    pub(crate) fn write_first(&self) -> Result<(), td_db::error::Error> {
        let mut sweep = Sweep::default();
        while self.running() && !self.ending() {
            match self.db.write_part(&mut sweep)? {
                Some(pause) => {
                    self.engine.parts.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_nanos(pause));
                }
                None => break,
            }
        }
        Ok(())
    }

    /// Whether this server's archive is the one a test watches: its
    /// failure hooks act on that server alone.
    #[cfg(test)]
    pub(crate) fn watched(&self) -> bool {
        self.archive
            .dir
            .as_ref()
            .is_some_and(crate::archive::watched)
    }

    pub(crate) fn writer_done(&self) -> bool {
        self.writer_done.load(Ordering::SeqCst)
    }

    fn begin_generation(&self) {
        self.writer_done.store(false, Ordering::SeqCst);
        self.ending.store(false, Ordering::SeqCst);
        self.queue.set_open(true);
    }

    /// The admin's index among the roles: past the configured ones.
    pub(crate) fn admin_role(&self) -> usize {
        self.cfg.roles().len()
    }

    pub(crate) fn handoff(&self, admin: bool) -> &Handoff {
        if admin {
            &self.admin_in
        } else {
            &self.roles_in
        }
    }

    pub(crate) fn release(&self, role: usize) {
        lock(&self.quota).release(&self.cfg, role);
    }

    pub(crate) fn admit(&self, role: usize) -> bool {
        lock(&self.quota).admit(&self.cfg, role)
    }

    /// Milliseconds since the server started, at least 1.
    pub(crate) fn ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .max(1)
    }

    /// A migration moved on.
    pub(crate) fn moved(&self) {
        self.engine
            .migration_moved
            .store(self.ms(), Ordering::Relaxed);
    }

    /// The store's monotonic clock, as the engine reads deadlines.
    pub(crate) fn now_ns(&self) -> u64 {
        use td_db::io::Clock;
        self.db.clock().monotonic_ns()
    }
}

/// Why an upload was refused part way.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Refused {
    Invalid,
    Store(td_db::error::Error),
    /// The archive's copy of the upload failed (DESIGN.md §17).
    Archive,
}

/// A connection slot's lasting state: its stream and what it holds
/// across requests and generations, its buffers allocated at start.
/// The request being read is apart, so that what it decodes to borrows
/// it while the rest is changed.
pub(crate) struct Conn<'d> {
    /// The request being read: `have` bytes of it.
    pub inbuf: BudgetVec<u8>,
    pub have: usize,
    pub st: St<'d>,
}

pub(crate) struct St<'d> {
    pub stream: Option<UnixStream>,
    /// The config role's index; the admin's is `Hub::admin_role`.
    pub role: usize,
    /// The schema digest its `Hello` was answered `Ready` for.
    pub bound: Option<[u8; 32]>,
    pub snap: Option<SSnap<'d>>,
    /// `Begin`'s age limit, in ns.
    pub snap_limit: u64,
    pub upload: Option<Uploading<'d>>,
    /// The upload's copy into the log archive, under an archive.
    pub tee: Option<crate::archive::Tee>,
    /// A refused upload: what `BlobEnd` answers.
    pub refused: Option<Refused>,
    pub tickets: [Option<Held<'d>>; MAX_UPLOADS],
    pub tickets_next: usize,
    /// Blob ids the snapshot's query rows gave, for `BlobRead`.
    pub handles: BudgetVec<[u8; 32]>,
    pub handles_len: usize,
    pub out: BudgetVec<u8>,
    pub out_len: usize,
    /// Rows of a page, a transaction's canonical bytes, a blob read.
    pub scratch: BudgetVec<u8>,
    pub canon_len: usize,
    pub ids: [u32; CALLS_MAX],
    pub ids_len: usize,
    /// When the request was read, on the store's monotonic clock.
    pub received_ns: u64,
    /// Until when the transaction may be held for room.
    pub room_until: Instant,
    /// Uploads and tickets counted against its role.
    pub held: u32,
    /// When the upload, and each ticket, expires, on the store's
    /// monotonic clock.
    pub upload_until: u64,
    pub ticket_until: [u64; MAX_UPLOADS],
    /// A `Prepare`'s source as it arrives: the admin's slots only.
    pub source: BudgetVec<u8>,
    pub last: Instant,
    /// How long one answer frame's write may take.
    pub write_limit: Duration,
    /// A backup's or verify's hold on its checkpoint, the writer's
    /// answer to stream from (DESIGN.md §17).
    pub hold: Option<Hold<'d>>,
    /// Its orderly stop was answered: at the stop its stream is kept in
    /// [`Stoppers`], not closed.
    pub stopper: bool,
}

/// The connections that asked for the orderly stop, kept open until
/// the server has let the store and the archive go, so that their close
/// tells `td-db-server stop` the server is done (DESIGN.md §16).
#[derive(Default)]
pub(crate) struct Stoppers(Mutex<[Option<UnixStream>; ADMIN_SLOTS as usize]>);

impl Stoppers {
    /// Keep `s` while there is room; past it, `s` closes now.
    pub(crate) fn keep(&self, s: UnixStream) {
        let mut g = lock(&self.0);
        if let Some(free) = g.iter_mut().find(|x| x.is_none()) {
            *free = Some(s);
        }
    }
}

/// An upload under way: the store's, and the trigram set its bytes
/// make while the active schema has a trigram index on a blob column
/// (DESIGN.md §14).
pub(crate) struct Uploading<'d> {
    pub up: SUpload<'d>,
    pub set: Option<Set<'d>>,
}

/// A finished upload's ticket and its trigram set, held until a commit
/// links it or it is dropped.
pub(crate) struct Held<'d> {
    pub ticket: STicket<'d>,
    pub set: Option<Set<'d>>,
}

impl Held<'_> {
    /// The blob's trigram set, sorted and distinct; `None` indexes its
    /// row as `overflow`.
    pub(crate) fn trigrams(&self) -> Option<&[u32]> {
        self.set.as_ref()?.sorted()
    }
}

/// A checkpoint held for a backup, an export or a verify.
pub(crate) struct Hold<'d> {
    pub snap: SSnap<'d>,
    pub sb: td_db::superblock::Superblock,
    pub kind: HoldKind,
}

/// What a hold streams (DESIGN.md §17).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldKind {
    Verify,
    Backup,
    Export,
}

impl Conn<'_> {
    fn new(budget: &Budget, admin: bool) -> Result<Self, td_alloc::BudgetError> {
        Ok(Self {
            inbuf: BudgetVec::filled(budget, BUF, 0)?,
            have: 0,
            st: St {
                stream: None,
                role: 0,
                bound: None,
                snap: None,
                snap_limit: 0,
                upload: None,
                tee: None,
                refused: None,
                tickets: std::array::from_fn(|_| None),
                tickets_next: 0,
                handles: BudgetVec::filled(budget, HANDLES, [0; 32])?,
                handles_len: 0,
                out: BudgetVec::filled(budget, BUF, 0)?,
                out_len: 0,
                scratch: BudgetVec::filled(budget, SCRATCH, 0)?,
                canon_len: 0,
                ids: [0; CALLS_MAX],
                ids_len: 0,
                received_ns: 0,
                room_until: Instant::now(),
                held: 0,
                upload_until: 0,
                ticket_until: [0; MAX_UPLOADS],
                source: td_alloc::BudgetVec::with_capacity(
                    budget,
                    if admin { SOURCE_MAX } else { 0 },
                )?,
                last: Instant::now(),
                write_limit: Duration::ZERO,
                hold: None,
                stopper: false,
            },
        })
    }
}

/// The longest a query waits for an executor, within its deadline
/// (DESIGN.md §16): past it, it is answered `Busy`.
pub(crate) const EXEC_WAIT: Duration = Duration::from_millis(100);

/// A generation's pool of executors and the roles' shares of it
/// (DESIGN.md §16), built from the validated configuration and the
/// pool: the pool is not empty and the reserves fit in it.
///
/// Whenever `state` is unlocked: a role is sent no more wakes than it
/// has waiting queries; and a role with more waiting queries than wakes
/// sent to it is one its share does not admit, were each woken query
/// already holding an executor, a role at most its cap
/// ([`ExecGate::dispatch`]). A woken query
/// stays counted as waiting until it locks `state` again; it then takes
/// up a wake sent to its role, if one is, and with it an executor or,
/// failing that, it passes the wake on. So an executor that some
/// waiting query's share admits always has a woken query on its way to
/// it, and none waits out its time while one is free to it.
pub(crate) struct ExecGate<'p, T> {
    pool: &'p [Mutex<T>],
    size: u32,
    roles: usize,
    /// [`EXEC_WAIT`], but where a test lengthens it so that a wait ends
    /// only by what it checks.
    wait: Duration,
    /// Each role's cap and reserve.
    cap: [u32; ROLES_MAX],
    reserve: [u32; ROLES_MAX],
    state: Mutex<ExecState>,
    /// Each role's waiting queries.
    free: [Condvar; ROLES_MAX],
}

#[derive(Default)]
struct ExecState {
    held: [u32; ROLES_MAX],
    waiting: [u32; ROLES_MAX],
    /// Wakes sent to the role's waiting queries and not yet taken up.
    woken: [u32; ROLES_MAX],
}

/// Wakes [`ExecGate::dispatch`] counted, each role's, sent once `state`
/// is unlocked so that a woken query need not wait for it.
#[derive(Default)]
struct Wakes([u32; ROLES_MAX]);

impl Wakes {
    fn any(&self) -> bool {
        self.0.iter().any(|&n| n > 0)
    }

    fn send<T>(&self, gate: &ExecGate<'_, T>) {
        for (cv, &n) in gate.free.iter().zip(&self.0) {
            for _ in 0..n {
                cv.notify_one();
            }
        }
    }
}

/// An executor of the pool, counted against its role's share until
/// dropped; held only within [`ExecGate::with_executor`].
struct Lease<'a, 'p, T> {
    /// Dropped first, as declared: the executor is free before its
    /// share comes back and a waiting query is woken for it.
    exec: MutexGuard<'a, T>,
    _share: Share<'a, 'p, T>,
}

struct Share<'a, 'p, T> {
    gate: &'a ExecGate<'p, T>,
    role: usize,
}

impl<T> Drop for Share<'_, '_, T> {
    fn drop(&mut self) {
        self.gate.give_back(self.role);
    }
}

/// Each role's executor cap and reserve for a pool of `size`: refused
/// for an empty pool, more than [`ROLES_MAX`] roles, a cap below its
/// reserve or reserves past the pool, so that admission implies a free
/// executor. `Config::check` refuses these first; `serve` asks again of
/// a configuration it was handed.
pub(crate) fn exec_shares(
    roles: &[Role],
    size: u32,
) -> Result<([u32; ROLES_MAX], [u32; ROLES_MAX]), &'static str> {
    if size == 0 {
        return Err("an empty executor pool");
    }
    if roles.len() > ROLES_MAX {
        return Err("more roles than the executor pool's shares");
    }
    let mut cap = [0; ROLES_MAX];
    let mut reserve = [0; ROLES_MAX];
    let mut reserved = 0u32;
    for ((c, x), r) in cap.iter_mut().zip(&mut reserve).zip(roles) {
        if r.executors < r.executor_reserve {
            return Err("a role's executors below its executor reserve");
        }
        *c = r.executors;
        *x = r.executor_reserve;
        reserved = reserved
            .checked_add(r.executor_reserve)
            .ok_or("executor reserves past the pool")?;
    }
    if reserved > size {
        return Err("executor reserves past the pool");
    }
    Ok((cap, reserve))
}

impl<'p, T> ExecGate<'p, T> {
    /// The gate of `pool` for `roles`' shares, as [`exec_shares`] admits
    /// them.
    pub(crate) fn new(roles: &[Role], pool: &'p [Mutex<T>]) -> Result<Self, &'static str> {
        let size = u32::try_from(pool.len()).map_err(|_| "an executor pool past u32")?;
        let (cap, reserve) = exec_shares(roles, size)?;
        Ok(Self {
            pool,
            size,
            roles: roles.len(),
            wait: EXEC_WAIT,
            cap,
            reserve,
            state: Mutex::new(ExecState::default()),
            free: std::array::from_fn(|_| Condvar::new()),
        })
    }

    /// Whether role `r` may take one more executor, `held` each role's:
    /// under its cap, and within its reserve or among the executors no
    /// role's reserve holds. Admission so keeps the reserves and what is
    /// held past them within the pool, so an executor is then free.
    fn admits(&self, held: &[u32; ROLES_MAX], r: usize) -> bool {
        let (Some(&cap), Some(&reserve), Some(&mine)) =
            (self.cap.get(r), self.reserve.get(r), held.get(r))
        else {
            return false;
        };
        if mine >= cap {
            return false;
        }
        if mine < reserve {
            return true;
        }
        let taken = held
            .iter()
            .zip(&self.reserve)
            .fold(0u32, |a, (&n, &x)| a.saturating_add(n.max(x)));
        taken < self.size
    }

    /// Run `f` on an executor for role `r`'s query: one free that its
    /// share admits, else one given back before `deadline_ns` and
    /// within [`EXEC_WAIT`] of the first miss, by `now_ns`; `None`, `f`
    /// not run, past that, and at once for a role whose share is none.
    /// The executor is back in the pool before this returns, so the
    /// caller writes what `f` encoded holding none; `f` writes only
    /// what must go while it runs, a page's full frames, each bounded
    /// by its own limit.
    pub(crate) fn with_executor<R>(
        &self,
        r: usize,
        now_ns: impl Fn() -> u64,
        deadline_ns: u64,
        f: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        let mut lease = self.lease(r, now_ns, deadline_ns)?;
        Some(f(&mut lease.exec))
    }

    /// An executor for role `r`, as [`ExecGate::with_executor`] takes
    /// it: the clock read after a miss and after each wake, so that
    /// none is taken past its time.
    fn lease(
        &self,
        r: usize,
        now_ns: impl Fn() -> u64,
        deadline_ns: u64,
    ) -> Option<Lease<'_, 'p, T>> {
        let cv = self.free.get(r)?;
        if self.cap.get(r).is_none_or(|&c| c == 0) {
            return None;
        }
        let mut st = lock(&self.state);
        if let Some(l) = self.take(&mut st, r) {
            return Some(l);
        }
        // The clock is read with the lock let go: every query and every
        // executor given back takes it, and a reading is a system call
        // on some clock sources (section 20).
        drop(st);
        let cap = u64::try_from(self.wait.as_nanos()).unwrap_or(u64::MAX);
        let mut now = now_ns();
        let until = deadline_ns.min(now.saturating_add(cap));
        st = lock(&self.state);
        loop {
            if now >= until {
                return None;
            }
            if let Some(l) = self.take(&mut st, r) {
                return Some(l);
            }
            *st.waiting.get_mut(r)? += 1;
            st = match cv.wait_timeout(st, Duration::from_nanos(until.saturating_sub(now))) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
            // Still counted as waiting, any wake sent for it still
            // counted, while the clock is read.
            drop(st);
            now = now_ns();
            st = lock(&self.state);
            if let Some(w) = st.waiting.get_mut(r) {
                *w = w.saturating_sub(1);
            }
            let Some(woken) = st.woken.get_mut(r).filter(|w| **w > 0) else {
                continue;
            };
            *woken -= 1;
            // The wake taken up: an executor, or the wake passed on.
            if now < until {
                if let Some(l) = self.take(&mut st, r) {
                    return Some(l);
                }
            }
            let wakes = self.dispatch(&mut st, r);
            if wakes.any() {
                drop(st);
                wakes.send(self);
                if now >= until {
                    return None;
                }
                st = lock(&self.state);
            }
        }
    }

    /// A free executor for role `r`, if its share admits one. While it
    /// does an executor is free: only leases lock them, and `held`
    /// counts a lease until after its executor is unlocked.
    fn take(&self, st: &mut ExecState, r: usize) -> Option<Lease<'_, 'p, T>> {
        if !self.admits(&st.held, r) {
            return None;
        }
        let exec = self.pool.iter().find_map(|m| match m.try_lock() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        })?;
        *st.held.get_mut(r)? += 1;
        Some(Lease {
            exec,
            _share: Share {
                gate: self,
                role: r,
            },
        })
    }

    /// Wake waiting queries until the invariant above holds: round from
    /// role `r`, its own last, a query of each role with more waiting
    /// than woken whose share admits one more executor, the executors
    /// the queries already woken will take counted as held, until no
    /// role's does. A role is counted at most its cap: a query of its
    /// arriving may take the executor one of its woken queries was
    /// woken for, and that query then takes none.
    fn dispatch(&self, st: &mut ExecState, r: usize) -> Wakes {
        let mut wakes = Wakes::default();
        let k = self.roles;
        let mut counted = st.held;
        for ((c, &w), &cap) in counted.iter_mut().zip(&st.woken).zip(&self.cap) {
            *c = c.saturating_add(w).min(cap);
        }
        loop {
            let mut sent = false;
            for i in 1..=k {
                let Some(w) = (r + i).checked_rem(k) else {
                    return wakes;
                };
                let more = match (st.waiting.get(w), st.woken.get(w)) {
                    (Some(&waiting), Some(&woken)) => waiting > woken,
                    _ => false,
                };
                if !more || !self.admits(&counted, w) {
                    continue;
                }
                if let (Some(c), Some(x), Some(n)) =
                    (counted.get_mut(w), st.woken.get_mut(w), wakes.0.get_mut(w))
                {
                    *c += 1;
                    *x += 1;
                    *n += 1;
                    sent = true;
                }
            }
            // Each round wakes one more query or ends: at most the
            // waiting queries' count.
            if !sent {
                return wakes;
            }
        }
    }

    /// Role `r`'s query gave back an executor: wake the waiting queries
    /// it and the wakes in flight leave admitted.
    fn give_back(&self, r: usize) {
        let mut st = lock(&self.state);
        if let Some(n) = st.held.get_mut(r) {
            *n = n.saturating_sub(1);
        }
        let wakes = self.dispatch(&mut st, r);
        drop(st);
        wakes.send(self);
    }
}

/// One slot during one generation: its connection, which the slot's
/// thread and the writer take in turn.
pub(crate) struct Slot<'g, 'd> {
    pub conn: &'g mut Conn<'d>,
}

/// One generation's schema, shared by its threads.
pub(crate) struct Gen<'s> {
    pub s: &'s Schema<'s>,
    pub cat: Option<&'s Catalog>,
    /// Each config role's index in the schema, if it declares it.
    pub roles: [Option<u8>; ROLES_MAX],
    /// Whether each config role holds a statement taking a blob, so may
    /// upload.
    pub blobs: [bool; ROLES_MAX],
    /// Whether a trigram index of the schema is on a blob column: an
    /// upload begun then extracts its trigram set (DESIGN.md §14).
    pub blob_trigrams: bool,
    /// The executors the connections' queries share and the roles'
    /// shares of them, exactly when the generation has a catalog.
    pub execs: Option<&'s ExecGate<'s, Executor<'s>>>,
    /// What a backup or an online verify runs with, one at a time.
    pub audit: &'s Mutex<Audit<'s>>,
}

/// The memory of the one backup or verify that runs at a time: an
/// executor of the schema, if the store has one, and a budget for the
/// rest (DESIGN.md §17).
pub(crate) struct Audit<'s> {
    pub exec: Option<Executor<'s>>,
    pub budget: Budget,
}

impl Gen<'_> {
    pub(crate) fn version(&self) -> u64 {
        self.cat.map_or(0, Catalog::version)
    }

    /// The schema role of config role `role`.
    pub(crate) fn role(&self, role: usize) -> Option<u8> {
        self.roles.get(role).copied().flatten()
    }

    /// The active digest, none without a schema.
    pub(crate) fn digest(&self) -> Option<&[u8; 32]> {
        self.cat.map(Catalog::digest)
    }
}

/// Encode `a` into `out`; its length. An answer that does not encode is
/// a fault: the connection gets `Fatal`.
pub(crate) fn encode(out: &mut [u8], a: &Answer<'_>) -> usize {
    match a.encode(out) {
        Ok(n) => n,
        Err(_) => Answer::Fatal("an answer that does not encode")
            .encode(out)
            .unwrap_or(0),
    }
}

/// A path of `parts` joined, in a fixed buffer.
#[derive(Clone, Copy, Debug)]
pub struct FixedPath {
    buf: [u8; 256],
    len: usize,
}

impl FixedPath {
    pub fn of(parts: &[&[u8]]) -> Option<Self> {
        let mut p = Self {
            buf: [0; 256],
            len: 0,
        };
        for (i, part) in parts.iter().enumerate() {
            let sep: &[u8] = if i == 0 { b"" } else { b"/" };
            for b in [sep, part] {
                let end = p.len.checked_add(b.len())?;
                p.buf.get_mut(p.len..end)?.copy_from_slice(b);
                p.len = end;
            }
        }
        Some(p)
    }

    pub fn as_path(&self) -> &Path {
        use std::os::unix::ffi::OsStrExt;
        Path::new(std::ffi::OsStr::from_bytes(
            self.buf.get(..self.len).unwrap_or_default(),
        ))
    }
}

/// Every slot's lasting state and the hub, allocated at start.
pub(crate) fn hub_parts<'d>(
    cfg: &Config,
    budget: &Budget,
) -> io::Result<(Vec<Conn<'d>>, Vec<Mail>, Vec<Obs>)> {
    let memory = |_| io::Error::other("the slots' memory");
    let slots = cfg.slots();
    let mut conns = td_alloc::with_capacity_in(budget, slots).map_err(memory)?;
    let mut mail = td_alloc::with_capacity_in(budget, slots).map_err(memory)?;
    let mut obs = td_alloc::with_capacity_in(budget, slots).map_err(memory)?;
    for i in 0..slots {
        let admin = i >= cfg.connections as usize;
        let c = Conn::new(budget, admin).map_err(|_| io::Error::other("the slots' memory"))?;
        td_alloc::push_in(budget, &mut conns, c).map_err(memory)?;
        td_alloc::push_in(budget, &mut mail, Mail::new()).map_err(memory)?;
        td_alloc::push_in(budget, &mut obs, Obs::new()).map_err(memory)?;
    }
    Ok((conns, mail, obs))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn slot_tables_share_the_connections_reservation_budget() {
        let cfg = Config::parse("connections 2\nrole app group 1\n").unwrap();
        let b = Budget::with_reservation_limit(16 << 20, usize::MAX).unwrap();
        {
            let (conns, mail, obs) = hub_parts(&cfg, &b).unwrap();
            assert_eq!(
                (conns.len(), mail.len(), obs.len()),
                (cfg.slots(), cfg.slots(), cfg.slots())
            );
        }
        assert_eq!(b.used(), Budget::metadata_bytes());
        // Three tables, four buffers per connection and a source per admin.
        let needed = 3 + 4 * cfg.slots() + ADMIN_SLOTS as usize;
        for attempts in 0..=needed {
            let b = Budget::with_reservation_limit(16 << 20, attempts).unwrap();
            assert_eq!(hub_parts(&cfg, &b).is_ok(), attempts == needed);
            assert_eq!(b.used(), Budget::metadata_bytes());
        }
    }

    #[test]
    fn queue_and_socket_handoffs_spend_one_attempt_per_backing() {
        let b = Budget::with_reservation_limit(16 << 20, 2).unwrap();
        Queue::new(&b, 8).unwrap();
        Handoff::new(&b, 8).unwrap();
        assert!(Handoff::new(&b, 2).is_err());
        assert!(Queue::new(&b, 8).is_err());
        Queue::new(&b, 0).unwrap();
        Handoff::new(&b, 0).unwrap();
    }

    /// `h` as a gate's `held`, the roles past it none.
    fn held(h: &[u32]) -> [u32; ROLES_MAX] {
        let mut a = [0; ROLES_MAX];
        a[..h.len()].copy_from_slice(h);
        a
    }

    #[test]
    fn a_role_takes_its_reserve_and_only_executors_no_reserve_holds() {
        let c = Config::parse(
            "executors 4\nrole a group 1 executor-reserve 2\n\
             role b group 1\nrole c group 1 executor-reserve 0 executors 1\n",
        )
        .unwrap();
        let pool: Vec<Mutex<()>> = (0..4).map(|_| Mutex::new(())).collect();
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        let admits = |h: &[u32], r| gate.admits(&held(h), r);
        // b: its reserve of one, then the one no reserve holds.
        assert!(admits(&[0, 0, 0], 1));
        assert!(admits(&[0, 1, 0], 1));
        // Not a's two, however many b wants.
        assert!(!admits(&[0, 2, 0], 1));
        // a takes its reserve though b holds the shared one.
        assert!(admits(&[1, 2, 0], 0));
        assert!(!admits(&[2, 2, 0], 0));
        // c has no reserve: only the shared one, while free, and its cap.
        assert!(admits(&[0, 1, 0], 2));
        assert!(!admits(&[0, 1, 1], 2));
        assert!(!admits(&[0, 2, 0], 2));
        // No role past the configuration's.
        assert!(!admits(&[0, 0, 0], 3));
    }

    /// A gate is built only over a pool that is not empty and holds
    /// every reserve, for the roles it has shares for.
    #[test]
    fn a_gate_needs_a_pool_holding_every_reserve() {
        let c = Config::parse("executors 2\nrole a group 1\nrole b group 1\n").unwrap();
        let pool = [Mutex::new(()), Mutex::new(())];
        let empty: [Mutex<()>; 0] = [];
        assert!(ExecGate::new(c.roles(), &pool).is_ok());
        assert!(ExecGate::new(c.roles(), &empty).is_err());
        let mut r = c.roles().to_vec();
        r[1].executor_reserve = 2;
        assert!(ExecGate::new(&r, &pool).is_err());
        r[1].executor_reserve = u32::MAX;
        assert!(ExecGate::new(&r, &pool).is_err());
        let r = vec![c.roles()[0]; ROLES_MAX + 1];
        let big: Vec<Mutex<()>> = (0..2 * ROLES_MAX).map(|_| Mutex::new(())).collect();
        assert!(ExecGate::new(&r, &big).is_err());
        assert!(ExecGate::new(&r[..ROLES_MAX], &big).is_ok());
        // A cap below its reserve would hold executors no role can take.
        let mut r = c.roles().to_vec();
        r[0].executors = 0;
        assert!(ExecGate::new(&r, &pool).is_err());
        // Reserves summed past u32 are refused, not saturated, even for
        // a pool of u32::MAX.
        let mut r = c.roles().to_vec();
        for x in &mut r {
            x.executors = u32::MAX;
        }
        r[0].executor_reserve = u32::MAX;
        assert!(exec_shares(&r, u32::MAX).is_err());
        r[1].executor_reserve = 0;
        assert!(exec_shares(&r, u32::MAX).is_ok());
    }

    /// A configuration handed to `serve` that `Config::check` never saw
    /// is refused before the store is opened.
    #[test]
    fn serve_refuses_an_unchecked_configuration_before_the_store() {
        let opts = Options {
            store: std::path::Path::new("/nonexistent/td-db-store"),
            run: std::path::Path::new("/nonexistent/td-db-run"),
            config: Config::default(),
        };
        let budget = td_alloc::Budget::new(1 << 20).unwrap();
        let r = serve::serve_with_budget(&opts, budget);
        assert!(
            matches!(r, Err(Fail::Msg("an empty executor pool"))),
            "{r:?}"
        );
    }

    /// `with_executor` runs its function on an executor counted against
    /// the role, and gives it back before it returns; it runs nothing
    /// when none came.
    #[test]
    fn an_executor_is_given_back_before_its_scope_returns() {
        let c = Config::parse("executors 1\nrole a group 1\n").unwrap();
        let pool = [Mutex::new(0u32)];
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        let now = || 0;
        let ran = gate.with_executor(0, now, 0, |e| {
            *e += 1;
            assert!(pool[0].try_lock().is_err());
            assert_eq!(lock(&gate.state).held[0], 1);
            // None free and the deadline passed: nothing runs.
            gate.with_executor(0, now, 0, |e| *e += 10)
        });
        assert_eq!(ran, Some(None));
        assert_eq!(*pool[0].try_lock().unwrap(), 1);
        assert_eq!(lock(&gate.state).held[0], 0);
    }

    fn clock(start: Instant) -> impl Fn() -> u64 {
        move || u64::try_from(start.elapsed().as_nanos()).unwrap()
    }

    /// How long a test waits for a query to wait or be answered before
    /// it fails.
    const STALLED: Duration = Duration::from_secs(10);

    /// A gate whose queries wait three times `STALLED`, not `EXEC_WAIT`:
    /// a wake that never comes fails its test, where the end of a
    /// shorter wait would find the executor free and hide it, and a
    /// host holding a thread up fails none.
    fn patient<'p, T>(c: &Config, pool: &'p [Mutex<T>]) -> ExecGate<'p, T> {
        let mut gate = ExecGate::new(c.roles(), pool).unwrap();
        gate.wait = 3 * STALLED;
        gate
    }

    /// Wait until `n` of role `r`'s queries wait; fail past `STALLED`.
    fn waiting<T>(gate: &ExecGate<'_, T>, r: usize, n: u32) {
        let t = Instant::now();
        while lock(&gate.state).waiting[r] != n {
            assert!(t.elapsed() < STALLED, "role {r}: never {n} waiting");
            std::thread::yield_now();
        }
    }

    /// Sets a test's clock past every wait when dropped, however its
    /// scope ends: queries waiting by a clock that stands still are
    /// otherwise woken only by an executor given back.
    struct Expire<'a>(&'a AtomicU64);

    impl Drop for Expire<'_> {
        fn drop(&mut self) {
            self.0.store(u64::MAX / 2, Ordering::SeqCst);
        }
    }

    /// `h`'s result once it is answered; fails past `STALLED`.
    fn answered<T>(h: std::thread::ScopedJoinHandle<'_, T>) -> T {
        let t = Instant::now();
        while !h.is_finished() {
            assert!(t.elapsed() < STALLED, "never answered");
            std::thread::yield_now();
        }
        h.join().unwrap()
    }

    /// A query finding no executor free waits for one coming back and
    /// takes it; one that none reaches ends at its deadline, and at
    /// `EXEC_WAIT` before a later one.
    #[test]
    fn a_query_waits_for_an_executor_within_its_deadline_and_the_cap() {
        let c = Config::parse("executors 1\nrole a group 1\n").unwrap();
        let pool = [Mutex::new(0u32)];
        let real = clock(Instant::now());
        // A far deadline: the cap ends the wait before it.
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        std::thread::scope(|s| {
            // Given back however this ends, so a wait the cap did not end
            // cannot hold the scope.
            let _held = gate.lease(0, &real, 0).unwrap();
            let t = Instant::now();
            assert!(answered(
                s.spawn(|| gate.lease(0, &real, u64::MAX).is_none())
            ));
            assert!(t.elapsed() >= EXEC_WAIT);
        });
        let gate = patient(&c, &pool);
        let still = AtomicU64::new(0);
        let now = || still.load(Ordering::SeqCst);
        let held = gate.lease(0, now, 0).unwrap();
        // None free, the deadline passed: no wait, which by a clock
        // standing still would not end.
        std::thread::scope(|s| {
            let _expire = Expire(&still);
            assert!(answered(s.spawn(|| gate.lease(0, now, 0).is_none())));
        });
        // A deadline 50 ms on ends it then, long before the cap would.
        let t = Instant::now();
        let until = real() + 50_000_000;
        std::thread::scope(|s| {
            assert!(answered(s.spawn(|| gate.lease(0, &real, until).is_none())));
            assert!(t.elapsed() >= Duration::from_millis(50));
        });
        // Given back while one waits: it is woken for it.
        still.store(0, Ordering::SeqCst);
        std::thread::scope(|s| {
            let _expire = Expire(&still);
            let w = s.spawn(|| gate.with_executor(0, now, u64::MAX, |e| *e += 1));
            waiting(&gate, 0, 1);
            drop(held);
            assert_eq!(answered(w), Some(()));
        });
        assert_eq!(*lock(&pool[0]), 1);
        let st = lock(&gate.state);
        assert_eq!((st.held[0], st.waiting[0]), (0, 0));
    }

    /// An executor given back wakes a waiting query only of a role its
    /// share admits, and a role with room takes a free one at once
    /// beside another's waiting query.
    #[test]
    fn a_waiting_query_takes_only_what_its_share_admits() {
        let c = Config::parse("executors 2\nrole a group 1 executors 1\nrole b group 1\n").unwrap();
        let pool = [Mutex::new(()), Mutex::new(())];
        let gate = patient(&c, &pool);
        let still = AtomicU64::new(0);
        let now = || still.load(Ordering::SeqCst);
        let a = gate.lease(0, now, 0).unwrap();
        let b = gate.lease(1, now, 0).unwrap();
        std::thread::scope(|s| {
            let _expire = Expire(&still);
            let w = s.spawn(|| gate.lease(0, now, u64::MAX).map(drop));
            waiting(&gate, 0, 1);
            // b's executor back: a holds its one, so its query waits on.
            drop(b);
            std::thread::sleep(Duration::from_millis(20));
            assert!(!w.is_finished());
            drop(gate.lease(1, now, 0).unwrap());
            drop(a);
            assert_eq!(answered(w), Some(()));
        });
    }

    /// Two executors given back at once, before a query woken for the
    /// first runs, wake a query of each role they admit: the second
    /// is the reserve of a role whose query waits, which takes it.
    #[test]
    fn executors_given_back_together_wake_each_role_they_admit() {
        // Each role reserves one and may hold three of the four.
        let c = Config::parse("executors 4\nrole frontend group 1\nrole relay group 1\n").unwrap();
        let pool: Vec<Mutex<()>> = (0..4).map(|_| Mutex::new(())).collect();
        let gate = patient(&c, &pool);
        for _ in 0..5 {
            let still = AtomicU64::new(0);
            let now = || still.load(Ordering::SeqCst);
            let f = [0, 0].map(|_| gate.lease(0, now, 0).unwrap());
            let r = [1, 1].map(|_| gate.lease(1, now, 0).unwrap());
            let done = AtomicBool::new(false);
            std::thread::scope(|s| {
                let _expire = Expire(&still);
                let answer = SetOnDrop(&done);
                let front = s.spawn(|| gate.lease(0, now, u64::MAX).is_some());
                let relay = s.spawn(|| {
                    let l = gate.lease(1, now, u64::MAX);
                    // Held, its role at its cap, until the other is
                    // answered.
                    while !done.load(Ordering::SeqCst) {
                        std::thread::yield_now();
                    }
                    l.is_some()
                });
                waiting(&gate, 0, 1);
                waiting(&gate, 1, 1);
                // The give-back's wake alone, once both wait.
                drop(f);
                assert!(answered(front));
                drop(answer);
                assert!(answered(relay));
            });
            drop(r);
        }
    }

    /// A query woken after its time is up takes no executor, though
    /// one is free.
    #[test]
    fn a_query_woken_past_its_time_takes_no_executor() {
        let c = Config::parse("executors 1\nrole a group 1\n").unwrap();
        let pool = [Mutex::new(())];
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        let t = AtomicU64::new(0);
        let now = || t.load(Ordering::SeqCst);
        let held = gate.lease(0, now, 0).unwrap();
        std::thread::scope(|s| {
            let _expire = Expire(&t);
            let w = s.spawn(|| gate.lease(0, now, u64::MAX).is_some());
            waiting(&gate, 0, 1);
            // Its `EXEC_WAIT` passed by the clock it was given, and then
            // the executor comes back.
            t.store(
                2 * u64::try_from(EXEC_WAIT.as_nanos()).unwrap(),
                Ordering::SeqCst,
            );
            drop(held);
            assert!(!w.join().unwrap());
        });
    }

    /// A clock that reads `t` at once the first time and, after that,
    /// once `go` is set: a query on it, woken, stays counted as waiting
    /// until the test lets it read on.
    fn held_clock<'a>(t: &'a AtomicU64, go: &'a AtomicBool) -> impl Fn() -> u64 + 'a {
        let first = AtomicBool::new(true);
        move || {
            if !first.swap(false, Ordering::SeqCst) {
                while !go.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
            }
            t.load(Ordering::SeqCst)
        }
    }

    /// A query woken past its time takes no executor but passes its
    /// wake on: the other role's waiting query, which the give-back did
    /// not wake, is sent one and takes the executor. Each reads its
    /// clock only when let, so a wait no wake ends stays counted.
    #[test]
    fn a_query_woken_past_its_time_passes_its_wake_on() {
        let c = Config::parse("executors 1\nrole a group 1\nrole b group 1\n").unwrap();
        let pool = [Mutex::new(())];
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        let (ta, tb) = (AtomicU64::new(0), AtomicU64::new(0));
        let (go_a, go_b) = (AtomicBool::new(false), AtomicBool::new(false));
        let now_a = held_clock(&ta, &go_a);
        let now_b = held_clock(&tb, &go_b);
        // b's, so that its give-back wakes a's query, round from b.
        let h = gate.lease(1, || 0, 0).unwrap();
        std::thread::scope(|s| {
            let _end = (Expire(&ta), Expire(&tb));
            let _go = (SetOnDrop(&go_a), SetOnDrop(&go_b));
            let a = s.spawn(|| gate.lease(0, &now_a, u64::MAX).is_some());
            waiting(&gate, 0, 1);
            let b = s.spawn(|| gate.lease(1, &now_b, u64::MAX).is_some());
            waiting(&gate, 1, 1);
            ta.store(
                2 * u64::try_from(EXEC_WAIT.as_nanos()).unwrap(),
                Ordering::SeqCst,
            );
            drop(h);
            assert_eq!(lock(&gate.state).woken, held(&[1, 0]));
            go_a.store(true, Ordering::SeqCst);
            assert!(!answered(a));
            let st = lock(&gate.state);
            assert_eq!((st.waiting, st.woken), (held(&[0, 1]), held(&[0, 1])));
            drop(st);
            go_b.store(true, Ordering::SeqCst);
            assert!(answered(b));
        });
        let st = lock(&gate.state);
        assert_eq!(
            (st.held, st.waiting, st.woken),
            (held(&[]), held(&[]), held(&[]))
        );
    }

    /// A capped role's query arriving takes the executor its woken
    /// query was woken for; an executor given back then wakes the other
    /// role's waiting query itself, not through that woken query.
    #[test]
    fn a_capped_role_overtaking_its_woken_query_costs_no_other_a_wake() {
        let c = Config::parse(
            "executors 2\nrole a group 1 executors 1 executor-reserve 0\n\
             role b group 1 executor-reserve 0\n",
        )
        .unwrap();
        let pool = [Mutex::new(()), Mutex::new(())];
        let gate = ExecGate::new(c.roles(), &pool).unwrap();
        let still = AtomicU64::new(0);
        let (go_a, go_b) = (AtomicBool::new(false), AtomicBool::new(false));
        let now = || still.load(Ordering::SeqCst);
        let (now_a, now_b) = (held_clock(&still, &go_a), held_clock(&still, &go_b));
        let a = gate.lease(0, now, 0).unwrap();
        let b = gate.lease(1, now, 0).unwrap();
        std::thread::scope(|s| {
            let _end = Expire(&still);
            let _go = (SetOnDrop(&go_a), SetOnDrop(&go_b));
            let wa = s.spawn(|| gate.lease(0, &now_a, u64::MAX).is_some());
            waiting(&gate, 0, 1);
            // a's executor back wakes its query, which reads its clock
            // while one of a's arriving takes the executor first.
            drop(a);
            assert_eq!(lock(&gate.state).woken, held(&[1, 0]));
            let a = gate.lease(0, now, 0).unwrap();
            let wb = s.spawn(|| gate.lease(1, &now_b, u64::MAX).is_some());
            waiting(&gate, 1, 1);
            drop(b);
            assert_eq!(lock(&gate.state).woken, held(&[1, 1]));
            go_b.store(true, Ordering::SeqCst);
            assert!(answered(wb));
            assert_eq!(lock(&gate.state).woken, held(&[1, 0]));
            go_a.store(true, Ordering::SeqCst);
            drop(a);
            assert!(answered(wa));
        });
        let st = lock(&gate.state);
        assert_eq!(
            (st.held, st.waiting, st.woken),
            (held(&[]), held(&[]), held(&[]))
        );
    }

    /// A barrier for rounds that a failure opens for good: every thread
    /// waiting, or coming to wait, leaves together.
    struct Rounds {
        /// Arrived this round, the round, failed.
        st: Mutex<(usize, u64, bool)>,
        next: Condvar,
        n: usize,
    }

    impl Rounds {
        fn new(n: usize) -> Self {
            Self {
                st: Mutex::new((0, 0, false)),
                next: Condvar::new(),
                n,
            }
        }

        /// Wait for the round's other threads; false once one failed.
        fn wait(&self) -> bool {
            let mut st = lock(&self.st);
            if st.2 {
                return false;
            }
            let round = st.1;
            st.0 += 1;
            if st.0 == self.n {
                st.0 = 0;
                st.1 += 1;
                self.next.notify_all();
            }
            while st.1 == round && !st.2 {
                st = self.next.wait(st).unwrap();
            }
            !st.2
        }

        fn fail(&self) {
            lock(&self.st).2 = true;
            self.next.notify_all();
        }
    }

    /// Fails its rounds if dropped unwinding: a thread's failed
    /// assertion.
    struct FailOnUnwind<'a>(&'a Rounds);

    impl Drop for FailOnUnwind<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.0.fail();
            }
        }
    }

    /// Sets its flag when dropped, however its scope ends.
    struct SetOnDrop<'a>(&'a AtomicBool);

    impl Drop for SetOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Bursts of queries of several roles, more than the pool, each
    /// holding its executor to the next tick of 1 ms, so that executors
    /// come back together. Whenever the gate's lock is free its
    /// invariant holds: no role is sent more wakes than it has waiting
    /// queries, and none with more waiting than woken has a share that
    /// admits one more executor, the woken counted as holding one
    /// within their role's cap. And
    /// every query gets an executor within its wait, so each wake
    /// reaches one, and no role holds past its share.
    #[test]
    fn bursts_of_queries_never_wait_beside_a_free_executor() {
        let c = Config::parse(
            "executors 4\nrole a group 1\nrole b group 1\n\
             role c group 1 executor-reserve 0 executors 2\n",
        )
        .unwrap();
        let roles = c.roles();
        let pool: Vec<Mutex<()>> = (0..4).map(|_| Mutex::new(())).collect();
        let gate = patient(&c, &pool);
        let now = clock(Instant::now());
        const EACH: usize = 6;
        const ROUNDS: usize = 25;
        const TICK: u64 = 1_000_000;
        let start = Rounds::new(3 * EACH);
        let stop = AtomicBool::new(false);
        // The leases counted after each is taken and before it is
        // given back: at every moment some of those held.
        let counted = Mutex::new([0u32; 3]);
        let broken = std::thread::scope(|s| {
            // However the scope ends, a failure among them, the watch ends.
            let stopping = SetOnDrop(&stop);
            // The first state, read with the gate's lock held, that
            // breaks its invariant.
            let watch = s.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    let st = lock(&gate.state);
                    let woken = st.woken;
                    // Each role at most its cap: stronger than held
                    // plus woken, as admission only falls as either
                    // grows.
                    let mut counted = st.held;
                    for ((c, w), x) in counted.iter_mut().zip(woken).zip(roles) {
                        *c = (*c + w).min(x.executors);
                    }
                    for w in 0..3 {
                        if woken[w] > st.waiting[w]
                            || (st.waiting[w] > woken[w] && gate.admits(&counted, w))
                        {
                            return Some((w, st.held, st.waiting, woken));
                        }
                    }
                    drop(st);
                    std::thread::sleep(Duration::from_micros(20));
                }
                None
            });
            let queries: Vec<_> = (0..3 * EACH)
                .map(|t| {
                    let (start, counted, now, gate) = (&start, &counted, &now, &gate);
                    s.spawn(move || {
                        let r = t % 3;
                        let _fail = FailOnUnwind(start);
                        for _ in 0..ROUNDS {
                            if !start.wait() {
                                break;
                            }
                            let t0 = Instant::now();
                            let l = gate.lease(r, now, u64::MAX);
                            assert!(l.is_some(), "role {r} Busy after {:?}", t0.elapsed());
                            {
                                let mut n = lock(counted);
                                n[r] += 1;
                                assert!(n[r] <= roles[r].executors, "role {r} past its cap");
                                let taken: u32 = roles
                                    .iter()
                                    .zip(n.iter())
                                    .map(|(x, &h)| h.max(x.executor_reserve))
                                    .sum();
                                assert!(taken <= 4, "a reserve taken: {n:?}");
                            }
                            let end = (now() / TICK + 1) * TICK;
                            while now() < end {
                                std::thread::sleep(Duration::from_micros(100));
                            }
                            lock(counted)[r] -= 1;
                            drop(l);
                        }
                    })
                })
                .collect();
            for q in queries {
                q.join().unwrap();
            }
            drop(stopping);
            watch.join().unwrap()
        });
        assert!(broken.is_none(), "role, held, waiting, woken: {broken:?}");
    }
}
