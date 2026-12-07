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
mod conn;
mod hold;
mod log;
mod serve;
mod tset;
mod wake;
mod writer;

#[cfg(test)]
pub(crate) use archiver::FAIL_SEGMENT_SYNC;
#[cfg(test)]
pub(crate) use archiver::{ARCHIVER_BYTES, PAUSE};
#[cfg(test)]
pub(crate) use conn::{PAUSED_FLAGS, PAUSE_FLAGS};
pub(crate) use serve::budget_limit;
pub use serve::{serve, Exit, Fail, Options, Where};
#[cfg(test)]
pub(crate) use serve::{serve_with_budget, upload_sets, AUDIT_BYTES};
#[cfg(test)]
pub(crate) use tset::SET_BYTES;
// td-db-bench measures an upload's trigram extraction (DESIGN.md §20).
pub(crate) use tset::Sets;
pub(crate) use writer::EXEC_BYTES;
#[cfg(test)]
pub(crate) use writer::{FAIL_BUILDER, FAIL_GENERATION};

use crate::catalog::Catalog;
use crate::config::{Config, Role, ADMIN_SLOTS, ROLES_MAX};
use crate::exec::Executor;
use log::Log;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use td_alloc::{Budget, BudgetVec};
use td_db::blob::{Ticket, Upload, MAX_UPLOADS};
use td_db::db::{Db, Snapshot};
use td_db::engine::Engine;
use td_db::io::{FileStorage, SystemClock};
use td_db_client::schema::{Schema, SOURCE_MAX};
use td_db_client::wire::{Answer, BUF, CALLS_MAX, CONTINUATION_MAX, HEAD};
use tset::Set;
use wake::Wake;

pub(crate) type SDb<'d> = Db<&'d FileStorage, SystemClock>;
pub(crate) type SEngine<'d> = Engine<'d, &'d FileStorage, SystemClock>;
pub(crate) type SSnap<'d> = Snapshot<'d, &'d FileStorage, SystemClock>;
pub(crate) type SUpload<'d> = Upload<'d, &'d FileStorage, SystemClock>;
pub(crate) type STicket<'d> = Ticket<'d, &'d FileStorage, SystemClock>;

/// How often a blocked thread looks at the server's state.
pub(crate) const TICK: Duration = Duration::from_millis(100);
/// A connection idle inside a snapshot past this is closed.
pub(crate) const SNAPSHOT_IDLE: Duration = Duration::from_secs(10);
/// Blob handles a connection's snapshot remembers for `BlobRead`.
pub(crate) const HANDLES: usize = 1024;
/// What one slot's buffers take: a request, an answer and a scratch of
/// a frame each, and its blob handles.
pub(crate) const SLOT_BYTES: usize = 2 * (BUF + 4096) + SCRATCH + HANDLES * 32;
/// Where in a slot's scratch a query's `Done` is encoded, past its
/// rows, while its executor is held; the scratch's length.
pub(crate) const DONE_AT: usize = BUF + 4096;
pub(crate) const SCRATCH: usize = DONE_AT + HEAD + 64 + CONTINUATION_MAX;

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

    /// Open or close it; a closed queue takes nothing more.
    pub(crate) fn set_open(&self, open: bool) {
        lock(&self.inner).open = open;
    }
}

/// A slot's answer is ready.
pub(crate) struct Mail {
    done: Mutex<bool>,
    posted: Condvar,
}

impl Mail {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            posted: Condvar::new(),
        }
    }

    pub(crate) fn arm(&self) {
        *lock(&self.done) = false;
    }

    pub(crate) fn post(&self) {
        *lock(&self.done) = true;
        self.posted.notify_all();
    }

    /// Wait for the answer: true once posted, false if `gone` says no
    /// writer will post it, so that a lost post cannot hold a thread.
    /// `gone` is asked each tick with nothing locked: a keepalive it
    /// writes never holds up the post. A posted answer always wins: a
    /// writer that posts and then ends while `gone` runs is seen posted.
    pub(crate) fn wait(&self, gone: &mut dyn FnMut() -> bool) -> bool {
        loop {
            if *lock(&self.done) {
                return true;
            }
            let ended = gone();
            let g = lock(&self.done);
            if *g {
                return true;
            }
            if ended {
                return false;
            }
            let g = match self.posted.wait_timeout(g, TICK) {
                Ok((g, _)) => g,
                Err(p) => p.into_inner().0,
            };
            if *g {
                return true;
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
    pub groups: AtomicU64,
    pub log_used: AtomicU64,
    pub log_capacity: AtomicU64,
    pub clock_gap_ms: AtomicU64,
    pub maintenance: AtomicU64,
    /// Bytes the server's budget holds, once a generation started.
    pub memory: AtomicU64,
    /// 0 none, 1 prepared, 2 begun, 3 ready to activate, 4 failed.
    pub migration: AtomicU8,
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
    pub queue: Queue,
    pub mail: Vec<Mail>,
    pub wake: Wake,
    roles_in: Handoff,
    admin_in: Handoff,
    quota: Mutex<Quota>,
    pub obs: Vec<Obs>,
    pub engine: EngineObs,
    pub log: Log,
    pub start: Instant,
    /// Uploads and unlinked tickets each role's connections hold.
    pub uploads: [AtomicU32; ROLES_MAX],
    /// Pooled executors each role's queries hold.
    pub execs: Mutex<[u32; ROLES_MAX]>,
    /// The generation's writer has returned: nothing queued is answered.
    pub writer_done: AtomicBool,
    pub archive: ArchiveObs,
    /// The uploads' trigram sets' buffers (DESIGN.md §14).
    pub sets: &'d Sets,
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
            },
        })
    }
}

/// Whether role `r` may take one more of a `pool` of executors, `held`
/// each role's (DESIGN.md §16): under its cap, and within its reserve or
/// among the executors no role's reserve holds.
pub(crate) fn exec_admit(held: &[u32], roles: &[Role], pool: u32, r: usize) -> bool {
    let (Some(role), Some(&mine)) = (roles.get(r), held.get(r)) else {
        return false;
    };
    if mine >= role.executors {
        return false;
    }
    if mine < role.executor_reserve {
        return true;
    }
    let taken: u32 = roles
        .iter()
        .zip(held)
        .map(|(x, &n)| n.max(x.executor_reserve))
        .sum();
    taken < pool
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
    /// The executors the connections' queries share.
    pub pool: &'s [Mutex<Executor<'s>>],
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
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn slot_tables_share_the_connections_reservation_budget() {
        let cfg = Config::parse("connections 2\nrole app group 1\n").unwrap();
        let b = Budget::with_reservation_limit(16 << 20, usize::MAX).unwrap();
        td_alloc::with_reservation_limit(0, || {
            let (conns, mail, obs) = hub_parts(&cfg, &b).unwrap();
            assert_eq!(
                (conns.len(), mail.len(), obs.len()),
                (cfg.slots(), cfg.slots(), cfg.slots())
            );
        });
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
        td_alloc::with_reservation_limit(0, || {
            Queue::new(&b, 8).unwrap();
            Handoff::new(&b, 8).unwrap();
            assert!(Handoff::new(&b, 2).is_err());
            assert!(Queue::new(&b, 8).is_err());
            Queue::new(&b, 0).unwrap();
            Handoff::new(&b, 0).unwrap();
        });
    }

    #[test]
    fn a_role_takes_its_reserve_and_only_executors_no_reserve_holds() {
        let c = Config::parse(
            "executors 4\nrole a group 1 executor-reserve 2\n\
             role b group 1\nrole c group 1 executor-reserve 0 executors 1\n",
        )
        .unwrap();
        let r = c.roles();
        // b: its reserve of one, then the one no reserve holds.
        assert!(exec_admit(&[0, 0, 0], r, 4, 1));
        assert!(exec_admit(&[0, 1, 0], r, 4, 1));
        // Not a's two, however many b wants.
        assert!(!exec_admit(&[0, 2, 0], r, 4, 1));
        // a takes its reserve though b holds the shared one.
        assert!(exec_admit(&[1, 2, 0], r, 4, 0));
        assert!(!exec_admit(&[2, 2, 0], r, 4, 0));
        // c has no reserve: only the shared one, while free, and its cap.
        assert!(exec_admit(&[0, 1, 0], r, 4, 2));
        assert!(!exec_admit(&[0, 1, 1], r, 4, 2));
        assert!(!exec_admit(&[0, 2, 0], r, 4, 2));
        // No role past the configuration's.
        assert!(!exec_admit(&[0, 0, 0], r, 4, 3));
    }
}
