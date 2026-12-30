//! The part of an open store every thread shares (DESIGN.md §10): the
//! page cache, the clock, the published state and the reader slots.
//! Readers on any thread take [`Snapshot`]s from a [`Db`] while one
//! [`Engine`](crate::engine::Engine), borrowing it, writes on its own.
//!
//! A snapshot claims a reader slot and pins the published commit
//! sequence there; the writer's checkpoint reclaims only blocks no
//! pinned snapshot can reach. A snapshot older than the age limit is
//! revoked: the checkpoint ignores its pin, and every read through it
//! that starts afterwards answers [`Error::SnapshotExpired`].
//!
//! Revocation is race-free without the reader acknowledging it, because
//! every page a reader accepts is checked against the checksum in the
//! pointer that led to it (DESIGN.md §3): a hit only when the frame's
//! sealed checksum and kind equal the pointer's, a miss only when the
//! bytes read hash to it. A block reused after the reclaim that ignored
//! a revoked pin holds another page, or a page being written, so a read
//! through the revoked snapshot either gets exactly the page it named,
//! which is correct data for its state, or an error. Every error of a
//! read through a snapshot found invalid afterwards is reported as
//! `SnapshotExpired`, never as `Corrupt` and never as data.

use crate::blob::{self, BlobReader, Uploads, BLOBS, DEFAULT_BLOB_MAX};
use crate::btree::{self, Budget, Cursor, Direction, Root, Start, Step};
use crate::cache::Cache;
use crate::engine::{dir_key, fatal, Published, TreeInfo, DIRECTORY, RESERVE_MIN};
use crate::error::{Error, BUSY_HOLDS};
use crate::freeset::{FreeSet, Layout, Space};
use crate::io::{Clock, Storage};
use crate::layout::{Header, Kind, BLOCK, BLOCK64};
use crate::pace::{Parts, GROW_WAIT_NS, NEEDED_PAUSE};
use crate::receipt::{self, Head, RECEIPTS};
use crate::superblock::{LogPos, Superblock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// Reader slots: one per connection by default (DESIGN.md §16, §18).
pub const DEFAULT_READERS: usize = 128;
pub const MAX_READERS: usize = 1024;
/// The snapshot age limit (DESIGN.md §10, §18).
pub const DEFAULT_SNAPSHOT_MAX_MS: u64 = 30_000;
pub const MAX_SNAPSHOT_MAX_MS: u64 = 300_000;

/// The log's places, as the writer and the archiver publish them for
/// every thread (DESIGN.md §5, §17): where the durable log ends and
/// what the archive has copied and synced, with the ring's geometry
/// and the store's identity, which a reader of the ring needs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogState {
    pub end: LogPos,
    /// The `now_ms` of the entry that ends at `end`.
    pub end_now_ms: i64,
    /// The archive has copied and synced the log before this LSN; the
    /// next checkpoint records it. Without an archive, unused.
    pub archived_lsn: u64,
    pub store_id: [u8; 16],
    pub store_epoch: [u8; 16],
    pub log_first: u64,
    pub log_blocks: u64,
    /// Bumped whenever an engine attaches: positions of another
    /// engine's life are not compared with this one's.
    pub life: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DbConfig {
    /// Reader slots, 1 to [`MAX_READERS`]: snapshots open at once.
    pub readers: usize,
    /// Snapshot age limit, 1 ms to [`MAX_SNAPSHOT_MAX_MS`].
    pub snapshot_max_ms: u64,
    /// The largest blob, 1 byte to
    /// [`BLOB_MAX_CEILING`](crate::blob::BLOB_MAX_CEILING); its chunk
    /// hashes are preallocated for each of the 24 upload slots.
    pub blob_max: u64,
    /// The largest block count the store may reach while this engine
    /// serves it; 0 for its own size (DESIGN.md §10). The free set's
    /// memory and the checkpoint's floor are those of the larger of it
    /// and the store's size, fixed at open.
    pub max_blocks: u64,
    /// The block count the caller made its storage for, from the
    /// superblock it selected: an engine that selects another refuses
    /// the open `Invalid` (`SUPERBLOCK_CHANGED`) before anything else.
    /// Every file-backed open states it (DESIGN.md §3).
    pub expect_blocks: Option<u64>,
    /// Blocks one automatic growth adds, at most the store's size and
    /// at least the least growth (DESIGN.md §16, "Growth"); 0, the
    /// default, grows nothing by itself: only
    /// [`Engine::grow_to`](crate::engine::Engine::grow_to) does.
    pub grow_step: u64,
    /// Automatic growth starts when the room ordinary writes can take
    /// falls under this, at most a quarter of the store's size, or
    /// under the space reserve.
    pub grow_below: u64,
    /// The caller found bytes past the selected superblock's count: a
    /// growth did not finish, and automatic growth waits 60 s.
    pub tail: bool,
}

impl Default for DbConfig {
    fn default() -> Self {
        Self {
            readers: DEFAULT_READERS,
            snapshot_max_ms: DEFAULT_SNAPSHOT_MAX_MS,
            blob_max: DEFAULT_BLOB_MAX,
            max_blocks: 0,
            expect_blocks: None,
            grow_step: 0,
            grow_below: 0,
            tail: false,
        }
    }
}

/// The part of the space reserve a request must leave besides the
/// blocks it needs (DESIGN.md §6): judged with the reserve at the size
/// a growth would reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leave {
    /// None of it: maintenance, and a receipt-less reclaiming
    /// transaction.
    None,
    /// Half, at least [`RESERVE_MIN`], all of a smaller one: a
    /// reclaiming transaction with a receipt.
    Half,
    /// All of it: an ordinary write or an upload.
    Full,
    /// Twice it: the free blocks under which a hold is revoked.
    Twice,
}

impl Leave {
    /// Of a transaction that reclaims or not, with a receipt or not.
    pub(crate) fn of_txn(reclaiming: bool, receipt: bool) -> Leave {
        match (reclaiming, receipt) {
            (false, _) => Leave::Full,
            (true, true) => Leave::Half,
            (true, false) => Leave::None,
        }
    }

    /// Its blocks, of the reserve `reserve`.
    pub(crate) fn of(self, reserve: u64) -> u64 {
        match self {
            Leave::None => 0,
            Leave::Half => reserve.div_ceil(2).max(RESERVE_MIN).min(reserve),
            Leave::Full => reserve,
            Leave::Twice => reserve.saturating_mul(2),
        }
    }
}

/// The free blocks a request refused for space had to find, as
/// `base` and the part of the reserve it leaves, and whether it was
/// told to wait for a checkpoint (DESIGN.md §16, "Growth").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Need {
    pub base: u64,
    pub leave: Leave,
    pub waiting: bool,
    /// The request it is of, when one can be told again: an upload's
    /// blob or a transaction's op id, as [`need_tag`] makes it; 0 for
    /// none, or for needs of more than one.
    pub from: u64,
}

/// A request's tag for its need: never 0.
pub(crate) fn need_tag(id: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    for (d, s) in b.iter_mut().zip(id) {
        *d = *s;
    }
    u64::from_le_bytes(b) | 1
}

impl Need {
    /// Its free blocks, with the reserve `reserve`.
    pub(crate) fn blocks(&self, reserve: u64) -> u64 {
        self.base.saturating_add(self.leave.of(reserve))
    }

    /// The larger of two needs, with the reserve `reserve`: waiting for
    /// a checkpoint only when both are, since a refusal no checkpoint
    /// helps says the store is short now.
    pub(crate) fn merge(self, other: Need, reserve: u64) -> Need {
        let waiting = self.waiting && other.waiting;
        let from = if self.from == other.from {
            self.from
        } else {
            0
        };
        let larger = if other.blocks(reserve) > self.blocks(reserve) {
            other
        } else {
            self
        };
        Need {
            waiting,
            from,
            ..larger
        }
    }

    /// The need of `blocks` in new ones: those free now meet the reserve.
    pub(crate) fn whole(blocks: u64) -> Self {
        Self {
            base: blocks,
            leave: Leave::None,
            waiting: false,
            from: 0,
        }
    }

    /// The smaller of two needs, with the reserve `reserve`.
    pub(crate) fn lesser(self, other: Need, reserve: u64) -> Need {
        if other.blocks(reserve) < self.blocks(reserve) {
            other
        } else {
            self
        }
    }
}

/// The unmet needs noted since they were last taken.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Needs {
    /// All of them, merged: what a growth is for.
    pub all: Need,
    /// The smallest: what the first request refused may go on with.
    pub least: Need,
}

/// Blocks a growth appends at a time at most, written and synced under
/// the sync gate: 8 MiB (DESIGN.md §3). td-db-bench's `grow` group sets
/// it: a slice costs a sync, so smaller slices fill slowly and hold
/// commits behind more syncs, and larger ones hold a commit longer. On
/// a slow disk an online growth takes less (`pace.rs`).
pub const SLICE_BLOCKS: u64 = 1024;

/// How far [`Db::write_part`] has come through the cache.
#[derive(Debug, Default)]
pub struct Sweep {
    /// The frame to go on from.
    at: usize,
    /// The dirty frames there were when this pass began.
    dirty: usize,
    parts: u64,
}

impl Sweep {
    /// How many parts were synced.
    pub fn parts(&self) -> u64 {
        self.parts
    }
}

/// A slot's word is its generation, shifted, and its state.
const FREE: u64 = 0;
const ACTIVE: u64 = 1;
const REVOKED: u64 = 2;
const STATE: u64 = 3;
const NO_PIN: u64 = u64::MAX;

fn next_free(word: u64) -> u64 {
    ((word >> 2).wrapping_add(1) << 2) | FREE
}

/// One reader's slot. Only its owner moves it out of `ACTIVE` or
/// `REVOKED`, and the writer moves it only from `ACTIVE` to `REVOKED`;
/// the owner sets `pin` and `start_ns` only under the shared mutex.
struct Slot {
    word: AtomicU64,
    pin: AtomicU64,
    start_ns: AtomicU64,
    /// Its holder's age limit: the store's, or a hold's longer one.
    max_ns: AtomicU64,
    /// A hold's checkpoint sequence, whose free-set pages it keeps
    /// from reuse; `NO_PIN` for an ordinary snapshot.
    checkpoint: AtomicU64,
    /// Set before the writer revokes a hold for space (DESIGN.md §17).
    space: AtomicBool,
}

/// Holds a store keeps at once (DESIGN.md §17): every hold's checkpoint
/// rides in [`Pins`], so their number is fixed. A further one is
/// refused `Busy("holds")`.
pub const MAX_HOLDS: usize = 8;

/// What the checkpoint reclaims against (DESIGN.md §6, §17): the oldest
/// commit sequence a snapshot pins and the oldest checkpoint sequence a
/// hold keeps, `u64::MAX` each for none, and every hold's checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pins {
    pub commit: u64,
    pub checkpoint: u64,
    /// The newest hold's checkpoint, 0 for none.
    newest: u64,
    /// The first [`MAX_HOLDS`] holds' checkpoints, in the order added.
    held: [u64; MAX_HOLDS],
    /// Holds added, past [`MAX_HOLDS`] if more were found than may be.
    holds: usize,
}

impl Pins {
    pub const NONE: Pins = Pins {
        commit: u64::MAX,
        checkpoint: u64::MAX,
        newest: 0,
        held: [0; MAX_HOLDS],
        holds: 0,
    };

    /// No hold, and a snapshot at `commit`.
    pub const fn snapshot(commit: u64) -> Pins {
        Pins {
            commit,
            ..Pins::NONE
        }
    }

    /// Add a hold of checkpoint `checkpoint`.
    pub fn hold(&mut self, checkpoint: u64) {
        self.checkpoint = self.checkpoint.min(checkpoint);
        self.newest = self.newest.max(checkpoint);
        if let Some(h) = self.held.get_mut(self.holds) {
            *h = checkpoint;
        }
        self.holds = self.holds.saturating_add(1);
    }

    /// The holds' checkpoints.
    pub fn held(&self) -> &[u64] {
        self.held.get(..self.holds).unwrap_or(&self.held)
    }

    /// Whether a hold names a free-set page written at checkpoint
    /// `born` and replaced at `replaced`: the page is in the images of
    /// checkpoints `born..replaced` alone. Past [`MAX_HOLDS`], which
    /// `Db::hold` never lets happen, every checkpoint from the oldest
    /// hold's to the newest's counts as held.
    pub fn names(&self, born: u64, replaced: u64) -> bool {
        if self.holds > MAX_HOLDS {
            return born <= self.newest && self.checkpoint < replaced;
        }
        self.held().iter().any(|&h| born <= h && h < replaced)
    }
}

struct Shared {
    published: Published,
    /// A store is open and recovered: snapshots may begin.
    open: bool,
}

/// What every thread of an open store shares. It owns the page cache
/// and is `Sync` when its storage and clock are.
pub struct Db<S: Storage, C: Clock> {
    cache: Cache<S>,
    clock: C,
    shared: Mutex<Shared>,
    /// The open store's free set: the writer's allocations and the
    /// uploads' reservations (DESIGN.md §6, §11). Lock order: the
    /// uploads' table first, then this; nothing is locked under it.
    free: Mutex<FreeSet>,
    /// Uploads in progress and unlinked tickets (DESIGN.md §11).
    uploads: Mutex<Uploads>,
    /// Signalled when an upload's write in flight ends.
    uploads_idle: Condvar,
    /// Held across every sync of the store file and the failure it
    /// reports (DESIGN.md §7).
    sync_gate: Mutex<()>,
    /// The size of the parts that are synced apart from any commit. A
    /// leaf: nothing is locked under it.
    parts: Mutex<Parts>,
    slots: Vec<Slot>,
    snapshot_max_ns: u64,
    attached: AtomicBool,
    /// A write or an upload was refused for room while releases waited:
    /// the writer's next `needs_checkpoint` revokes any hold and, when a
    /// checkpoint would reclaim any, checkpoints.
    pressed: AtomicBool,
    /// Of those refusals, one for release-queue room: what revokes a
    /// hold whether or not the store can grow.
    queue_pressed: AtomicBool,
    /// The unmet needs of free blocks uploads were refused for since the
    /// engine last took them (DESIGN.md §16, "Growth"). A leaf: nothing
    /// is locked under it.
    need: Mutex<Option<Needs>>,
    /// The blocks of the largest upload whose free blocks lay in more
    /// than 64 runs, since the engine's last step (DESIGN.md §16,
    /// "Growth"); 0 for none.
    scattered: AtomicU64,
    /// The tag of the last upload granted, for the engine to forget a
    /// need it served (DESIGN.md §16, "Growth"); 0 for none. One slot:
    /// a second grant before the engine takes it hides the first, a
    /// need recorded after its own grant may be forgotten, and tags of
    /// blobs and op ids may collide; a request refused again records
    /// its need anew.
    served: AtomicU64,
    /// A need recorded and not yet taken was forgotten so: another of the
    /// same blob may still wait for it, and must ask again.
    forgot: AtomicBool,
    /// The log's places (DESIGN.md §17), and its signal that they moved.
    log: Mutex<LogState>,
    log_moved: Condvar,
    /// This `Db` among the process's, which a [`Tree`] carries.
    id: u64,
    /// The free-set layout its stores take: [`Layout::REAL`] but in
    /// the simulator and tests.
    layout: Layout,
    /// [`DbConfig::max_blocks`] and [`DbConfig::expect_blocks`].
    max_blocks: u64,
    expect_blocks: Option<u64>,
    /// A growth's slice: [`SLICE_BLOCKS`] but in the simulator and
    /// tests.
    slice: u64,
    /// [`DbConfig::grow_step`], [`DbConfig::grow_below`] and
    /// [`DbConfig::tail`].
    grow_step: u64,
    grow_below: u64,
    tail: bool,
}

/// The next [`Db`]'s id: a slot and word alone repeat across stores.
static NEXT_DB: AtomicU64 = AtomicU64::new(0);

impl<S: Storage, C: Clock> Db<S, C> {
    /// Everything readers share, allocated now.
    pub fn new(cache: Cache<S>, clock: C, config: &DbConfig) -> Result<Self, Error> {
        if !(1..=MAX_READERS).contains(&config.readers) {
            return Err(Error::Invalid("reader slots"));
        }
        if !(1..=MAX_SNAPSHOT_MAX_MS).contains(&config.snapshot_max_ms) {
            return Err(Error::Invalid("snapshot age limit"));
        }
        let admission = cache.admission();
        let uploads = Uploads::new(admission, config.blob_max)?;
        let mut slots = td_alloc::with_capacity_in(admission, config.readers)?;
        for _ in 0..config.readers {
            td_alloc::push_in(
                admission,
                &mut slots,
                Slot {
                    word: AtomicU64::new(FREE),
                    pin: AtomicU64::new(NO_PIN),
                    start_ns: AtomicU64::new(0),
                    max_ns: AtomicU64::new(0),
                    checkpoint: AtomicU64::new(NO_PIN),
                    space: AtomicBool::new(false),
                },
            )?;
        }
        Ok(Self {
            cache,
            clock,
            shared: Mutex::new(Shared {
                published: Published::default(),
                open: false,
            }),
            free: Mutex::new(FreeSet::detached()?),
            uploads: Mutex::new(uploads),
            uploads_idle: Condvar::new(),
            sync_gate: Mutex::new(()),
            parts: Mutex::new(Parts::new(SLICE_BLOCKS)),
            slots,
            snapshot_max_ns: config.snapshot_max_ms.saturating_mul(1_000_000),
            attached: AtomicBool::new(false),
            pressed: AtomicBool::new(false),
            queue_pressed: AtomicBool::new(false),
            need: Mutex::new(None),
            scattered: AtomicU64::new(0),
            served: AtomicU64::new(0),
            forgot: AtomicBool::new(false),
            log: Mutex::new(LogState::default()),
            log_moved: Condvar::new(),
            id: NEXT_DB.fetch_add(1, Ordering::Relaxed),
            layout: Layout::REAL,
            max_blocks: config.max_blocks,
            expect_blocks: config.expect_blocks,
            slice: SLICE_BLOCKS,
            grow_step: config.grow_step,
            grow_below: config.grow_below,
            tail: config.tail,
        })
    }

    /// Create and open stores in free-set layout `layout`: the
    /// simulator's scaled one.
    pub(crate) fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self
    }

    /// The free-set layout of the stores it creates and opens.
    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    /// Grow in slices of `blocks` in place of [`SLICE_BLOCKS`]: the
    /// simulator's smaller ones, and the benchmark's of each size.
    pub fn with_slice(mut self, blocks: u64) -> Self {
        self.slice = blocks.max(1);
        self.parts = Mutex::new(Parts::new(self.slice));
        self
    }

    /// A growth's largest slice, in blocks.
    pub(crate) fn slice(&self) -> u64 {
        self.slice
    }

    /// The largest block count its engines may grow a store to; 0 for
    /// the store's own size.
    pub(crate) fn max_blocks(&self) -> u64 {
        self.max_blocks
    }

    /// The block count its storage was made for, if stated.
    pub(crate) fn expect_blocks(&self) -> Option<u64> {
        self.expect_blocks
    }

    /// [`DbConfig::grow_step`], [`DbConfig::grow_below`] and
    /// [`DbConfig::tail`].
    pub(crate) fn growth_config(&self) -> (u64, u64, bool) {
        (self.grow_step, self.grow_below, self.tail)
    }

    /// Record an upload's unmet need beside those held, all judged with
    /// the space reserve `reserve`.
    pub(crate) fn record_need(&self, need: Need, reserve: u64) -> Result<(), Error> {
        let mut cell = self.need.lock().map_err(|_| Error::Poisoned)?;
        *cell = Some(match *cell {
            Some(held) => Needs {
                all: held.all.merge(need, reserve),
                least: held.least.lesser(need, reserve),
            },
            None => Needs {
                all: need,
                least: need,
            },
        });
        Ok(())
    }

    /// The needs recorded since the last call, taken.
    pub(crate) fn take_need(&self) -> Result<Option<Needs>, Error> {
        Ok(self.need.lock().map_err(|_| Error::Poisoned)?.take())
    }

    /// An upload of `blocks` found its free blocks in too many runs.
    pub(crate) fn record_scattered(&self, blocks: u64) {
        self.scattered.fetch_max(blocks, Ordering::SeqCst);
    }

    /// The largest such upload's blocks since the last call, taken; 0
    /// for none.
    pub(crate) fn take_scattered(&self) -> u64 {
        self.scattered.swap(0, Ordering::SeqCst)
    }

    /// An upload tagged `tag` was granted: a need recorded for it is
    /// served, here and, when the engine next takes the cell, there.
    pub(crate) fn serve_need(&self, tag: u64) -> Result<(), Error> {
        let mut cell = self.need.lock().map_err(|_| Error::Poisoned)?;
        if cell.is_some_and(|n| n.all.from == tag) {
            *cell = None;
            self.forgot.store(true, Ordering::SeqCst);
        }
        self.served.store(tag, Ordering::SeqCst);
        Ok(())
    }

    /// The tag of the upload last granted since the last call, taken.
    pub(crate) fn take_served(&self) -> u64 {
        self.served.swap(0, Ordering::SeqCst)
    }

    /// Whether a need was forgotten untaken since the last call.
    pub(crate) fn take_forgot(&self) -> bool {
        self.forgot.swap(false, Ordering::SeqCst)
    }

    /// Whether an upload's need is recorded and not yet taken: for the
    /// simulator's oracles.
    pub(crate) fn need_recorded(&self) -> bool {
        self.need.lock().is_ok_and(|n| n.is_some())
    }

    /// Whether such an upload is recorded and not yet taken: for the
    /// simulator's oracles.
    pub(crate) fn scattered_recorded(&self) -> bool {
        self.scattered.load(Ordering::SeqCst) != 0
    }

    /// The log's places as last published.
    pub fn log_state(&self) -> Result<LogState, Error> {
        Ok(*self.log.lock().map_err(|_| Error::Poisoned)?)
    }

    /// The store clock (DESIGN.md §16): the wall clock, never behind
    /// the published `now_ms`, so never behind a `now()` a snapshot can
    /// read.
    pub fn store_now_ms(&self) -> Result<i64, Error> {
        let floor = self.lock()?.published.now_ms;
        Ok(self.clock.wall_ms().max(floor))
    }

    /// A write or an upload was refused for room while releases waited.
    pub(crate) fn press(&self) {
        self.pressed.store(true, Ordering::SeqCst);
    }

    /// A write was refused for release-queue room while releases
    /// waited.
    pub(crate) fn press_queue(&self) {
        self.queue_pressed.store(true, Ordering::SeqCst);
        self.press();
    }

    /// Whether a refusal pressed since the last call.
    #[cfg(test)]
    pub(crate) fn take_pressed(&self) -> bool {
        self.take_presses().0
    }

    /// Whether a refusal pressed since the last call, and whether one
    /// of them was for queue room.
    pub(crate) fn take_presses(&self) -> (bool, bool) {
        let queue = self.queue_pressed.swap(false, Ordering::SeqCst);
        (self.pressed.swap(false, Ordering::SeqCst) || queue, queue)
    }

    /// Change the log's places and tell whoever waits.
    pub(crate) fn update_log(&self, f: impl FnOnce(&mut LogState)) -> Result<(), Error> {
        f(&mut *self.log.lock().map_err(|_| Error::Poisoned)?);
        self.log_moved.notify_all();
        Ok(())
    }

    /// The log's places once the durable end passes `lsn` of this
    /// engine's `life`, or once `wait` passes, whichever is first: a
    /// wakeup for anything else, or for nothing, waits on.
    pub fn wait_log(&self, life: u64, lsn: u64, wait: Duration) -> Result<LogState, Error> {
        let g = self.log.lock().map_err(|_| Error::Poisoned)?;
        let (g, _) = self
            .log_moved
            .wait_timeout_while(g, wait, |s| s.life == life && s.end.lsn <= lsn)
            .map_err(|_| Error::Poisoned)?;
        Ok(*g)
    }

    /// The archive has copied and synced the log before `lsn` of the
    /// engine's `life` (DESIGN.md §17): it moves forward, never back,
    /// and never past the durable end. The next checkpoint records it.
    /// An LSN off a sector is no entry's end, and is refused.
    pub fn archived_to(&self, life: u64, lsn: u64) -> Result<bool, Error> {
        if !lsn.is_multiple_of(crate::log::SECTOR64) {
            return Err(Error::Invalid("an archived LSN off a sector"));
        }
        let mut moved = false;
        self.update_log(|s| {
            if s.life == life && lsn > s.archived_lsn && lsn <= s.end.lsn {
                s.archived_lsn = lsn;
                moved = true;
            }
        })?;
        Ok(moved)
    }

    pub fn cache(&self) -> &Cache<S> {
        &self.cache
    }

    pub fn clock(&self) -> &C {
        &self.clock
    }

    /// The store failed after an I/O error (DESIGN.md §7).
    pub fn failed(&self) -> bool {
        // The cache's stop is the one failure state: a frame write that
        // failed on any thread set it (DESIGN.md §7).
        self.cache.stopped()
    }

    pub fn reader_slots(&self) -> usize {
        self.slots.len()
    }

    /// Slots a snapshot holds, revoked ones included.
    pub fn snapshots(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.word.load(Ordering::SeqCst) & STATE != FREE)
            .count()
    }

    fn lock(&self) -> Result<MutexGuard<'_, Shared>, Error> {
        self.shared.lock().map_err(|_| Error::Poisoned)
    }

    /// The free set, locked. Hold it for one statement: nothing that
    /// takes it again, or the uploads' table, may run under it.
    pub(crate) fn free_set(&self) -> Result<MutexGuard<'_, FreeSet>, Error> {
        self.free.lock().map_err(|_| Error::Poisoned)
    }

    pub(crate) fn uploads_table(&self) -> &Mutex<Uploads> {
        &self.uploads
    }

    pub(crate) fn uploads_idle(&self) -> &Condvar {
        &self.uploads_idle
    }

    /// Run `f`, which syncs the store file, under the sync gate
    /// (DESIGN.md §7). Every thread shares one open file description,
    /// and Linux reports a writeback error to the first sync on it
    /// after the error, whoever wrote the lost pages. So the syncer that
    /// sees it fails the store before the gate opens, and one that
    /// syncs after finds the store failed and succeeds at nothing.
    pub(crate) fn synced<T>(&self, f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
        let gate = self.sync_gate.lock().map_err(|_| Error::Poisoned)?;
        if self.failed() {
            return Err(Error::Failed);
        }
        let r = f();
        match &r {
            Err(e) if fatal(e) => self.fail(),
            Ok(_) if self.failed() => return Err(Error::Failed),
            _ => {}
        }
        drop(gate);
        r
    }

    /// Sync all that was written, under the sync gate.
    pub(crate) fn sync_all(&self) -> Result<(), Error> {
        self.synced(|| self.sync_written())
    }

    /// The sync itself, for [`Self::synced`]'s `f`.
    pub(crate) fn sync_written(&self) -> Result<(), Error> {
        let written = self.cache.written();
        self.cache.storage().sync().map_err(Error::Io)?;
        self.cache.synced_to(written);
        Ok(())
    }

    /// The largest part to sync now, in bytes.
    fn part(&self) -> Result<u64, Error> {
        let mut parts = self.parts.lock().map_err(|_| Error::Poisoned)?;
        Ok(parts
            .most(self.clock.monotonic_ns())
            .saturating_mul(BLOCK64))
    }

    /// Sync what was written unless that and `more` bytes are at most one
    /// part (DESIGN.md §7, "Written in parts"): what it took, in ns, if it
    /// did.
    pub(crate) fn sync_part(&self, more: u64) -> Result<Option<u64>, Error> {
        let small = |part: u64| self.cache.unsynced().saturating_add(more) <= part;
        if small(self.part()?) {
            return Ok(None);
        }
        self.synced(|| {
            // Another's sync may have covered it while this waited.
            let bytes = self.cache.unsynced();
            if bytes == 0 || small(self.part()?) {
                return Ok(None);
            }
            let began = self.clock.monotonic_ns();
            self.sync_written()?;
            let now = self.clock.monotonic_ns();
            let took = now.saturating_sub(began);
            let mut parts = self.parts.lock().map_err(|_| Error::Poisoned)?;
            parts.synced(bytes.div_ceil(BLOCK64), took, now);
            Ok(Some(took))
        })
    }

    /// Whether a checkpoint now would hold the sync gate for more than one
    /// part: the dirty pages and what was written and not synced.
    pub fn behind(&self) -> bool {
        let dirty = (self.cache.dirty() as u64).saturating_mul(BLOCK64);
        self.part()
            .is_ok_and(|part| dirty.saturating_add(self.cache.unsynced()) > part)
    }

    /// Write some of the dirty pages and sync them, one part of what the
    /// next checkpoint would else write at once; on any thread, beside the
    /// writer (DESIGN.md §6, "Written first"). The time to wait before the
    /// next part, in ns, or `None` once no more parts are worth it: the
    /// checkpoint's own is at most one, or commits dirty pages about as
    /// fast as these are written.
    pub fn write_part(&self, sweep: &mut Sweep) -> Result<Option<u64>, Error> {
        if sweep.at == 0 {
            sweep.dirty = self.cache.dirty();
        }
        let room = self.part()?.saturating_sub(self.cache.unsynced());
        let most = usize::try_from(room / BLOCK64).unwrap_or(usize::MAX);
        (sweep.at, _) = self.cache.flush_some(sweep.at, most)?;
        // As soon as one more page would not fit.
        let took = self.sync_part(BLOCK64)?;
        sweep.parts = sweep.parts.saturating_add(u64::from(took.is_some()));
        if sweep.at >= self.cache.frames() {
            sweep.at = 0;
            if !self.behind() || self.cache.dirty() > sweep.dirty / 2 {
                return Ok(None);
            }
        }
        Ok(Some(took.unwrap_or(0).min(GROW_WAIT_NS) / NEEDED_PAUSE))
    }

    /// Run `f` on the free set under the sync gate, both taken here,
    /// gate first, as every checkpoint's nesting is (DESIGN.md §6, §7).
    /// `f` returns its result and whether it must fail the store: a
    /// publishing checkpoint's error after its length change, of any
    /// kind. That, or a fatal error, fails the store before the free set
    /// and then the gate are released, so that no upload waiting on the
    /// free set reserves in one longer than its superblock.
    pub(crate) fn synced_free<T>(
        &self,
        f: impl FnOnce(&mut FreeSet) -> (Result<T, Error>, bool),
    ) -> Result<T, Error> {
        let gate = self.sync_gate.lock().map_err(|_| Error::Poisoned)?;
        if self.failed() {
            return Err(Error::Failed);
        }
        let mut free = self.free_set()?;
        let written = self.cache.written();
        let (r, fail) = f(&mut free);
        let r = match r {
            Err(e) if fail || fatal(&e) => {
                self.fail();
                Err(e)
            }
            Ok(_) if self.failed() => Err(Error::Failed),
            r => r,
        };
        if r.is_ok() {
            self.cache.synced_to(written);
        }
        drop(free);
        drop(gate);
        r
    }

    /// Make `free` the open store's free set.
    pub(crate) fn install_free(&self, free: FreeSet) -> Result<(), Error> {
        *self.free_set()? = free;
        Ok(())
    }

    fn slot(&self, i: usize) -> Result<&Slot, Error> {
        self.slots.get(i).ok_or(Error::Invalid("reader slot"))
    }

    /// Pin the published state in a free slot. `Busy("readers")` when
    /// every slot is held; `Invalid` while no recovered store is open.
    pub fn snapshot(&self) -> Result<Snapshot<'_, S, C>, Error> {
        self.pin(self.snapshot_max_ns, NO_PIN)
    }

    /// Blocks an allocation could take now.
    pub fn available(&self) -> Result<u64, Error> {
        Ok(self.free_set()?.available())
    }

    /// Where the store's blocks are (DESIGN.md §16, `Stats`): one reading
    /// of the free set under its mutex. Its reserve is the floor the
    /// serving engine set for uploads, under which an ordinary insert is
    /// refused too: a checkpoint's own need, the space reserve and one
    /// insert's; all the store while no engine serves.
    pub fn space(&self) -> Result<Space, Error> {
        let reserve = self.uploads_floor()?;
        Ok(self.free_set()?.space(reserve))
    }

    /// Holds in force: snapshots with their own age limit, not revoked
    /// (a revoked one keeps nothing, though its owner has yet to drop it).
    pub fn holds(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| {
                s.word.load(Ordering::SeqCst) & STATE == ACTIVE
                    && s.checkpoint.load(Ordering::SeqCst) != NO_PIN
            })
            .count()
    }

    /// A hold (DESIGN.md §17): a snapshot of the published state whose
    /// age limit is `max_ns`, not the store's, that also keeps the
    /// free-set pages of checkpoint `checkpoint` from reuse. Taken on
    /// the writer's thread right after that checkpoint, so it pins
    /// exactly the checkpointed state.
    pub(crate) fn hold(&self, max_ns: u64, checkpoint: u64) -> Result<Snapshot<'_, S, C>, Error> {
        if checkpoint == NO_PIN {
            return Err(Error::Invalid("hold checkpoint"));
        }
        // Only the writer takes holds, so none begins meanwhile.
        if self.holds() >= MAX_HOLDS {
            return Err(Error::Busy(BUSY_HOLDS));
        }
        self.pin(max_ns, checkpoint)
    }

    fn pin(&self, max_ns: u64, checkpoint: u64) -> Result<Snapshot<'_, S, C>, Error> {
        if self.failed() {
            return Err(Error::Failed);
        }
        let mut claimed = None;
        for (i, slot) in self.slots.iter().enumerate() {
            let w = slot.word.load(Ordering::SeqCst);
            if w & STATE == FREE
                && slot
                    .word
                    .compare_exchange(w, w | ACTIVE, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                claimed = Some((i, w | ACTIVE));
                break;
            }
        }
        let (slot, word) = claimed.ok_or(Error::Busy("readers"))?;
        // From here the slot is released by the snapshot's drop.
        let mut snap = Snapshot {
            db: self,
            slot,
            word,
            state: Published::default(),
            start_ns: 0,
            max_ns,
        };
        let shared = self.lock()?;
        if !shared.open {
            return Err(Error::Invalid("store not open"));
        }
        // Under the mutex the checkpoint's scan of the slots takes: it
        // either sees this pin or runs after it on a state no older.
        snap.state = shared.published;
        snap.start_ns = self.clock.monotonic_ns();
        let s = self.slot(slot)?;
        s.start_ns.store(snap.start_ns, Ordering::SeqCst);
        s.max_ns.store(max_ns, Ordering::SeqCst);
        s.checkpoint.store(checkpoint, Ordering::SeqCst);
        s.space.store(false, Ordering::SeqCst);
        s.pin.store(snap.state.commit_seq, Ordering::SeqCst);
        drop(shared);
        Ok(snap)
    }

    /// A read-only view of the checkpoint `sb` (DESIGN.md §17's offline
    /// verify): its state published and held, with no age limit, and
    /// nothing written, so no recovery runs. Refused while an engine is
    /// attached; one that attaches later revokes it.
    pub fn view(&self, sb: &Superblock) -> Result<Snapshot<'_, S, C>, Error> {
        if self.attached.load(Ordering::SeqCst) {
            return Err(Error::Invalid("store already open"));
        }
        let directory = if sb.directory_root.is_null() {
            Root::EMPTY
        } else {
            let mut block = [0u8; BLOCK];
            let offset = sb
                .directory_root
                .address
                .checked_mul(BLOCK64)
                .ok_or(Error::corrupt("block address", sb.directory_root.address))?;
            self.cache.storage().read_at(&mut block, offset)?;
            let h = Header::decode(&block)
                .filter(|h| matches!(h.kind, Kind::Leaf | Kind::Internal))
                .ok_or(Error::corrupt("directory root", sb.directory_root.address))?;
            Root {
                ptr: sb.directory_root,
                height: h.level.saturating_add(1),
            }
        };
        let trees = crate::engine::count_rows(&self.cache, directory)?;
        let mut shared = self.lock()?;
        shared.published = Published {
            commit_seq: sb.commit_seq,
            directory,
            now_ms: sb.now_ms,
            trees,
        };
        shared.open = true;
        drop(shared);
        self.pin(u64::MAX, sb.sequence)
    }

    /// Claim the store for one engine: refused while another holds it,
    /// after a failure, or while the cache holds a dirty or unsealed
    /// frame, which no engine attached may (DESIGN.md §6); a refusal
    /// changes nothing. Snapshots held are revoked, as recovery may
    /// reuse their blocks, and none begins until the engine serves.
    pub(crate) fn attach(&self) -> Result<Attached<'_, S, C>, Error> {
        if self.failed() {
            return Err(Error::Failed);
        }
        if self.attached.swap(true, Ordering::SeqCst) {
            return Err(Error::Invalid("store already open"));
        }
        if self.cache.dirty() != 0 || self.cache.unsealed() != 0 {
            self.attached.store(false, Ordering::SeqCst);
            return Err(Error::Invalid("cache holds unwritten pages"));
        }
        let attached = Attached { db: self };
        // The new engine loads its own free set: no reservation carries,
        // and no need (DESIGN.md §16, "Growth").
        self.uploads_reset()?;
        self.take_need()?;
        self.take_scattered();
        let mut shared = self.lock()?;
        shared.open = false;
        self.revoke_active();
        drop(shared);
        Ok(attached)
    }

    /// Revoke every snapshot held; called under the shared lock.
    fn revoke_active(&self) {
        for slot in &self.slots {
            let w = slot.word.load(Ordering::SeqCst);
            if w & STATE == ACTIVE {
                // A failed exchange means the owner released it.
                let _ = slot.word.compare_exchange(
                    w,
                    (w & !STATE) | REVOKED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
            }
        }
    }

    /// Replace the published state; readers see it once the store
    /// serves.
    pub(crate) fn publish(&self, state: Published) -> Result<(), Error> {
        self.lock()?.published = state;
        Ok(())
    }

    /// Let snapshots begin.
    pub(crate) fn serve(&self) -> Result<(), Error> {
        self.lock()?.open = true;
        Ok(())
    }

    /// Fail the store: no new operation and no frame write follows.
    pub(crate) fn fail(&self) {
        self.cache.stop();
    }

    /// The oldest pinned commit sequence, and every hold's checkpoint,
    /// for the checkpoint to reclaim against. Slots past their age
    /// limit are revoked first, and their pins ignored.
    pub(crate) fn oldest_pin(&self) -> Result<Pins, Error> {
        self.pins(true)
    }

    /// The pins `oldest_pin` would find, revoking nothing: a slot past
    /// its age limit is not counted, as the checkpoint would revoke it.
    pub(crate) fn pins_now(&self) -> Result<Pins, Error> {
        self.pins(false)
    }

    fn pins(&self, revoke: bool) -> Result<Pins, Error> {
        let shared = self.lock()?;
        let now = self.clock.monotonic_ns();
        let mut oldest = Pins::NONE;
        for slot in &self.slots {
            let w = slot.word.load(Ordering::SeqCst);
            if w & STATE != ACTIVE {
                continue;
            }
            // Set under the mutex, so they are this owner's or, if it
            // has released the slot since, `NO_PIN`.
            let pin = slot.pin.load(Ordering::SeqCst);
            if pin == NO_PIN {
                continue;
            }
            let start = slot.start_ns.load(Ordering::SeqCst);
            if now.saturating_sub(start) > slot.max_ns.load(Ordering::SeqCst) {
                if !revoke {
                    continue;
                }
                // Revoked, or released meanwhile: either way not a pin.
                let _ = slot.word.compare_exchange(
                    w,
                    (w & !STATE) | REVOKED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                continue;
            }
            oldest.commit = oldest.commit.min(pin);
            let held = slot.checkpoint.load(Ordering::SeqCst);
            if held != NO_PIN {
                oldest.hold(held);
            }
        }
        drop(shared);
        Ok(oldest)
    }

    /// Revoke every hold (DESIGN.md §17): space is short and what they
    /// keep is what the writer needs. Each one's owner finds it revoked
    /// for space. Returns how many were revoked.
    pub(crate) fn revoke_holds(&self) -> Result<usize, Error> {
        let shared = self.lock()?;
        let mut revoked = 0;
        for slot in &self.slots {
            let w = slot.word.load(Ordering::SeqCst);
            if w & STATE != ACTIVE || slot.checkpoint.load(Ordering::SeqCst) == NO_PIN {
                continue;
            }
            // Before the revocation, so that its owner, finding the slot
            // revoked, finds why.
            slot.space.store(true, Ordering::SeqCst);
            if slot
                .word
                .compare_exchange(
                    w,
                    (w & !STATE) | REVOKED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                revoked += 1;
            }
        }
        drop(shared);
        Ok(revoked)
    }

    fn detach(&self) {
        let mut shared = match self.shared.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        shared.open = false;
        // Its snapshots end with it: what they read may be frames
        // dropped next.
        self.revoke_active();
        drop(shared);
        // No engine attached, no dirty or unsealed frame (DESIGN.md §6):
        // what its engine sealed and no checkpoint wrote, its log holds,
        // and no one after it may write it. Failing to drop them stops
        // the cache, which then writes nothing.
        if self.cache.discard_unwritten().is_err() {
            self.fail();
        }
        // No upload begins, and none in progress writes again, until an
        // engine attaches; it loads its own free set.
        let _ = self.uploads_reset();
        // A press is its writer's: the next engine starts unpressed, and
        // no upload presses after this. So is a need (DESIGN.md §16).
        self.take_presses();
        let _ = self.take_need();
        self.take_scattered();
        self.attached.store(false, Ordering::SeqCst);
    }
}

/// An engine's hold on its [`Db`], released when the engine drops.
pub(crate) struct Attached<'d, S: Storage, C: Clock> {
    db: &'d Db<S, C>,
}

impl<S: Storage, C: Clock> Drop for Attached<'_, S, C> {
    fn drop(&mut self) {
        self.db.detach();
    }
}

/// A pinned, immutable view of the store at one commit sequence. Reads
/// through it see exactly that state for as long as it is valid; it
/// holds a reader slot until dropped.
pub struct Snapshot<'d, S: Storage, C: Clock> {
    db: &'d Db<S, C>,
    slot: usize,
    /// The slot's word while this snapshot holds it, active.
    word: u64,
    state: Published,
    start_ns: u64,
    /// Its age limit.
    max_ns: u64,
}

impl<'d, S: Storage, C: Clock> Snapshot<'d, S, C> {
    pub fn published(&self) -> Published {
        self.state
    }

    pub fn commit_seq(&self) -> u64 {
        self.state.commit_seq
    }

    pub fn now_ms(&self) -> i64 {
        self.state.now_ms
    }

    pub fn age_ns(&self) -> u64 {
        self.db.clock.monotonic_ns().saturating_sub(self.start_ns)
    }

    /// Revoked because the writer needed the space it kept (DESIGN.md
    /// §17), not for its age.
    pub fn revoked_for_space(&self) -> bool {
        !self.valid()
            && self
                .db
                .slots
                .get(self.slot)
                .is_some_and(|s| s.space.load(Ordering::SeqCst))
    }

    /// Not revoked and within the age limit.
    pub fn valid(&self) -> bool {
        self.held() && self.age_ns() <= self.max_ns
    }

    /// Not revoked: the slot still holds this snapshot's word.
    fn held(&self) -> bool {
        self.db
            .slots
            .get(self.slot)
            .is_some_and(|s| s.word.load(Ordering::SeqCst) == self.word)
    }

    /// Run a read: refused before it starts when the snapshot is not
    /// valid, and any error it ends in reported as `SnapshotExpired`
    /// when the snapshot is not valid afterwards.
    pub(crate) fn read<R>(
        &self,
        op: impl FnOnce(&Cache<S>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        self.read_with(true, op)
    }

    /// [`read`](Self::read), its age judged before and after it only
    /// with `age`; without, only its word and the store's failure.
    fn read_with<R>(
        &self,
        age: bool,
        op: impl FnOnce(&Cache<S>) -> Result<R, Error>,
    ) -> Result<R, Error> {
        self.admit(age)?;
        self.settle_with(age, op(&self.db.cache))
    }

    /// Whether a read may start: the store not failed, and the snapshot
    /// held, and within its age with `age`.
    fn admit(&self, age: bool) -> Result<(), Error> {
        if self.db.failed() {
            return Err(Error::Failed);
        }
        let ok = if age { self.valid() } else { self.held() };
        if ok {
            Ok(())
        } else {
            Err(Error::SnapshotExpired)
        }
    }

    /// Reads checking this snapshot whole, word and age, once, now, and
    /// at each read after only its word and the store's failure, so
    /// that they read no clock (DESIGN.md §10): for a caller that bounds
    /// its own run, a query's page (section 13).
    pub fn within(&self) -> Result<Reader<'_, 'd, S, C>, Error> {
        if self.db.failed() {
            return Err(Error::Failed);
        }
        if !self.valid() {
            return Err(Error::SnapshotExpired);
        }
        Ok(Reader {
            snap: self,
            age: false,
        })
    }

    /// Reads each checking this snapshot whole, as its own methods do.
    pub fn reader(&self) -> Reader<'_, 'd, S, C> {
        Reader {
            snap: self,
            age: true,
        }
    }

    /// How a read's result is answered once it ran: a fatal error fails
    /// the store, and any error of a snapshot no longer valid is
    /// `SnapshotExpired`, judged as the read was admitted. Without
    /// `age`, by its word alone, so an error of a read past the age but
    /// still pinned is its own, and no clock is read.
    pub(crate) fn settle_with<R>(&self, age: bool, r: Result<R, Error>) -> Result<R, Error> {
        match r {
            Ok(v) => Ok(v),
            Err(e) => {
                if fatal(&e) {
                    self.db.fail();
                }
                let ok = if age { self.valid() } else { self.held() };
                if ok {
                    Err(e)
                } else {
                    Err(Error::SnapshotExpired)
                }
            }
        }
    }

    fn info(&self, cache: &Cache<S>, tree: u32) -> Result<Option<TreeInfo>, Error> {
        if tree == DIRECTORY {
            return Ok(Some(TreeInfo {
                root: self.state.directory,
                rows: u64::from(self.state.trees),
                ..TreeInfo::empty(0)
            }));
        }
        btree::get(
            cache,
            self.state.directory,
            &dir_key(tree),
            TreeInfo::decode,
        )?
        .transpose()
    }

    /// The root and counts of `tree`, `None` if it does not exist.
    pub fn tree_info(&self, tree: u32) -> Result<Option<TreeInfo>, Error> {
        self.read(|cache| self.info(cache, tree))
    }

    /// Run `f` on the value of `key` in `tree`; `f` runs with no lock
    /// held. Its cell must hold the value inline, key plus value at most
    /// [`INLINE_MAX`] bytes: [`get_into`](Self::get_into) reads any.
    ///
    /// [`INLINE_MAX`]: crate::page::INLINE_MAX
    pub fn get<R>(
        &self,
        tree: u32,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        self.read(|cache| {
            let info = self
                .info(cache, tree)?
                .ok_or(Error::Invalid("unknown tree"))?;
            btree::get(cache, info.root, key, f)
        })
    }

    /// Copy the value of `key` in `tree` into `out`, its overflow pages
    /// included (DESIGN.md §8): its length, `None` if absent.
    pub fn get_into(&self, tree: u32, key: &[u8], out: &mut [u8]) -> Result<Option<usize>, Error> {
        self.read(|cache| {
            let info = self
                .info(cache, tree)?
                .ok_or(Error::Invalid("unknown tree"))?;
            btree::get_into(cache, info.root, key, None, out)
        })
    }

    /// The blob `id` as this snapshot sees it, `None` if it holds no
    /// such blob (DESIGN.md §11).
    pub fn blob(&self, id: &[u8; 32]) -> Result<Option<BlobReader<'_, 'd, S, C>>, Error> {
        let found = self.read(|cache| {
            let Some(info) = self.info(cache, BLOBS)? else {
                return Ok(None);
            };
            let head =
                btree::get(cache, info.root, &blob::key(id, 0), blob::Head::decode)?.transpose()?;
            Ok(head.map(|h| (h, info.root)))
        })?;
        Ok(found.map(|(head, root)| BlobReader {
            snap: self,
            id: *id,
            head,
            root,
        }))
    }

    /// The head of the receipt for (`role`, `op_id`) in this snapshot
    /// (DESIGN.md §12), `None` if it has none. A fence's `expires_ms` is
    /// its own; the operation it fences is
    /// [`Head::operation_expiry`]'s.
    pub fn receipt(&self, role: u16, op_id: &[u8; 16]) -> Result<Option<Head>, Error> {
        if role == 0 {
            return Err(Error::Invalid("role 0"));
        }
        self.read(|cache| {
            let Some(info) = self.info(cache, RECEIPTS)? else {
                return Ok(None);
            };
            btree::get(
                cache,
                info.root,
                &receipt::key(role, op_id, 0),
                Head::decode,
            )?
            .transpose()
        })
    }

    /// A cursor over `tree`, valid for as long as this snapshot is,
    /// across any number of the writer's groups and checkpoints.
    pub fn cursor(
        &self,
        tree: u32,
        dir: Direction,
        start: Start<'_>,
    ) -> Result<SnapshotCursor<'_, 'd, S, C>, Error> {
        let info = self.read(|cache| self.info(cache, tree))?;
        let root = info.ok_or(Error::Invalid("unknown tree"))?.root;
        Ok(SnapshotCursor {
            snap: self,
            cursor: Cursor::new(root, dir, start)?,
            age: true,
        })
    }
}

/// A tree of one snapshot, its root read once from the directory: a
/// get or cursor through it descends the tree alone (DESIGN.md §10).
#[derive(Clone, Copy, Debug)]
pub struct Tree {
    root: Root,
    db: u64,
    slot: usize,
    word: u64,
}

impl Tree {
    /// Its height: the pages a get in it reads.
    pub fn height(&self) -> u8 {
        self.root.height
    }
}

/// Reads through a snapshot by [`Tree`]: from [`Snapshot::reader`],
/// each checking it whole; from [`Snapshot::within`], each its word.
pub struct Reader<'s, 'd, S: Storage, C: Clock> {
    snap: &'s Snapshot<'d, S, C>,
    age: bool,
}

impl<S: Storage, C: Clock> Clone for Reader<'_, '_, S, C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: Storage, C: Clock> Copy for Reader<'_, '_, S, C> {}

impl<'s, 'd, S: Storage, C: Clock> Reader<'s, 'd, S, C> {
    pub fn snapshot(&self) -> &'s Snapshot<'d, S, C> {
        self.snap
    }

    /// `tree`, its root as this snapshot holds it; `None` if it has no
    /// such tree.
    pub fn tree(&self, tree: u32) -> Result<Option<Tree>, Error> {
        let snap = self.snap;
        let info = snap.read_with(self.age, |cache| snap.info(cache, tree))?;
        Ok(info.map(|i| Tree {
            root: i.root,
            db: snap.db.id,
            slot: snap.slot,
            word: snap.word,
        }))
    }

    /// The root of `t`, refused unless this snapshot read it.
    fn root(&self, t: &Tree) -> Result<Root, Error> {
        let snap = self.snap;
        if t.db == snap.db.id && t.slot == snap.slot && t.word == snap.word {
            Ok(t.root)
        } else {
            Err(Error::Invalid("a tree of another snapshot"))
        }
    }

    /// Run `f` on the value of `key` in `t`; `f` runs with no lock
    /// held. Its cell must hold the value inline, key plus value at most
    /// [`INLINE_MAX`] bytes: [`get_into`](Self::get_into) reads any.
    ///
    /// [`INLINE_MAX`]: crate::page::INLINE_MAX
    pub fn get<R>(
        &self,
        t: &Tree,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        // The tree judged after the snapshot and outside the settling:
        // a foreign tree is `Invalid`, never `SnapshotExpired`.
        self.snap.admit(self.age)?;
        let root = self.root(t)?;
        let snap = self.snap;
        snap.settle_with(self.age, btree::get(&snap.db.cache, root, key, f))
    }

    /// Copy the value of `key` in `t` into `out`, its overflow pages
    /// included (DESIGN.md §8): its length, `None` if absent. A value
    /// longer than `out` is `Invalid`.
    pub fn get_into(&self, t: &Tree, key: &[u8], out: &mut [u8]) -> Result<Option<usize>, Error> {
        self.snap.admit(self.age)?;
        let root = self.root(t)?;
        let snap = self.snap;
        let got = btree::get_into(&snap.db.cache, root, key, None, out);
        snap.settle_with(self.age, got)
    }

    /// A cursor over `t`, checking as this reader does.
    pub fn cursor(
        &self,
        t: &Tree,
        dir: Direction,
        start: Start<'_>,
    ) -> Result<SnapshotCursor<'s, 'd, S, C>, Error> {
        // Opened as a read would be, though it reads nothing yet.
        self.snap.admit(self.age)?;
        let root = self.root(t)?;
        Ok(SnapshotCursor {
            snap: self.snap,
            cursor: Cursor::new(root, dir, start)?,
            age: self.age,
        })
    }
}

impl<S: Storage, C: Clock> Drop for Snapshot<'_, S, C> {
    fn drop(&mut self) {
        if let Some(slot) = self.db.slots.get(self.slot) {
            // The pin first, so that a new owner's pin is never undone.
            slot.pin.store(NO_PIN, Ordering::SeqCst);
            slot.checkpoint.store(NO_PIN, Ordering::SeqCst);
            slot.word.store(next_free(self.word), Ordering::SeqCst);
        }
    }
}

/// A resumable scan bound to its snapshot.
pub struct SnapshotCursor<'s, 'd, S: Storage, C: Clock> {
    snap: &'s Snapshot<'d, S, C>,
    cursor: Cursor,
    /// Each step judges the snapshot's age, as [`Reader`]'s `age`.
    age: bool,
}

impl<S: Storage, C: Clock> SnapshotCursor<'_, '_, S, C> {
    /// Call `f(key, value)` for following rows within `budget`, as
    /// [`Cursor::next`]; a failed call moves no position.
    pub fn next(
        &mut self,
        budget: &mut Budget,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        let cursor = &mut self.cursor;
        self.snap
            .read_with(self.age, |cache| cursor.next(cache, budget, f))
    }

    /// [`next`](Self::next), each value copied into `value` first, one
    /// in overflow pages included, as [`Cursor::next_into`].
    pub fn next_into(
        &mut self,
        budget: &mut Budget,
        value: &mut [u8],
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        let cursor = &mut self.cursor;
        self.snap.read_with(self.age, |cache| {
            cursor.next_into(cache, budget, None, value, f)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::sim::{SimClock, SimStorage};

    fn db<'a>(
        s: &'a SimStorage,
        clock: &'a SimClock,
        readers: usize,
    ) -> Db<&'a SimStorage, &'a SimClock> {
        let cache = Cache::small(s, 16).unwrap();
        let config = DbConfig {
            readers,
            ..DbConfig::default()
        };
        Db::new(cache, clock, &config).unwrap()
    }

    /// A wait for the log's end is not cut short by a change to anything
    /// else, as the archive's place moving notifies, and ends at once
    /// for the end passing or another life.
    #[test]
    fn wait_log_waits_through_other_changes() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 1);
        let life = d.log_state().unwrap().life;
        let wait = Duration::from_millis(300);
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    d.update_log(|st| st.archived_lsn = st.archived_lsn.wrapping_add(1))
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let t = std::time::Instant::now();
            let r = d.wait_log(life, 0, wait);
            let waited = t.elapsed();
            // Stopped before anything is judged: a failure ends the test.
            stop.store(true, Ordering::SeqCst);
            r.unwrap();
            assert!(waited >= wait, "{waited:?}");
        });
        d.update_log(|st| st.end.lsn = 4096).unwrap();
        let t = std::time::Instant::now();
        assert_eq!(d.wait_log(life, 0, wait).unwrap().end.lsn, 4096);
        assert_eq!(d.wait_log(life + 1, 4096, wait).unwrap().end.lsn, 4096);
        assert!(t.elapsed() < wait);
    }

    /// Revoke every active slot, as the checkpoint's scan does past the
    /// age limit.
    fn revoke_all<S: Storage, C: Clock>(d: &Db<S, C>) {
        for slot in &d.slots {
            let w = slot.word.load(Ordering::SeqCst);
            if w & STATE == ACTIVE {
                let to = (w & !STATE) | REVOKED;
                let _ = slot
                    .word
                    .compare_exchange(w, to, Ordering::SeqCst, Ordering::SeqCst);
            }
        }
    }

    /// A slot claimed but not yet pinned, as between `snapshot`'s
    /// compare-and-swap and its mutex, holds back nothing and is not
    /// revoked however old its stale start time; the claim completes
    /// after the scan on a state no older than the scan's.
    #[test]
    fn a_claimed_slot_not_yet_pinned_is_skipped() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 2);
        let _held = d.attach().unwrap();
        d.publish(Published {
            commit_seq: 4,
            ..Published::default()
        })
        .unwrap();
        d.serve().unwrap();
        let pinned = d.snapshot().unwrap();
        let mid = &d.slots[1];
        mid.word.store(ACTIVE, Ordering::SeqCst);
        clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
        // The pinned one is revoked; the claimed one is left alone.
        assert_eq!(d.oldest_pin().unwrap(), Pins::NONE);
        assert_eq!(mid.word.load(Ordering::SeqCst), ACTIVE);
        assert!(!pinned.valid());
        assert_eq!(d.snapshot().err(), Some(Error::Busy("readers")));
        mid.word.store(FREE, Ordering::SeqCst);
        let fresh = d.snapshot().unwrap();
        assert_eq!(d.oldest_pin().unwrap().commit, 4);
        assert!(fresh.valid());
    }

    /// The pins name the oldest snapshot's commit, the oldest hold's
    /// checkpoint and every hold's; a plain snapshot holds no
    /// checkpoint.
    #[test]
    fn pins_name_every_hold() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 4);
        let _held = d.attach().unwrap();
        let state = |seq| Published {
            commit_seq: seq,
            ..Published::default()
        };
        d.publish(state(4)).unwrap();
        d.serve().unwrap();
        let plain = d.snapshot().unwrap();
        assert_eq!(d.pins_now().unwrap(), Pins::snapshot(4));
        let max = 1 << 40;
        let a = d.hold(max, 3).unwrap();
        d.publish(state(6)).unwrap();
        let b = d.hold(max, 5).unwrap();
        d.publish(state(9)).unwrap();
        let c = d.hold(max, 8).unwrap();
        let pins = |p: Pins| {
            let mut held = p.held().to_vec();
            held.sort_unstable();
            (p.commit, p.checkpoint, held)
        };
        assert_eq!(pins(d.oldest_pin().unwrap()), (4, 3, vec![3, 5, 8]));
        drop(b);
        assert_eq!(pins(d.pins_now().unwrap()), (4, 3, vec![3, 8]));
        drop(a);
        assert_eq!(pins(d.pins_now().unwrap()), (4, 8, vec![8]));
        drop(c);
        assert_eq!(d.pins_now().unwrap(), Pins::snapshot(4));
        drop(plain);
        assert_eq!(d.pins_now().unwrap(), Pins::NONE);
    }

    /// At most [`MAX_HOLDS`] holds at once: one more is refused until
    /// one ends.
    #[test]
    fn holds_are_bounded() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, MAX_HOLDS + 2);
        let _held = d.attach().unwrap();
        d.publish(Published::default()).unwrap();
        d.serve().unwrap();
        let _plain = d.snapshot().unwrap();
        let mut holds: Vec<_> = (0..MAX_HOLDS as u64)
            .map(|c| d.hold(1 << 40, c).unwrap())
            .collect();
        assert_eq!(d.hold(1 << 40, 9).err(), Some(Error::Busy(BUSY_HOLDS)));
        assert_eq!(d.pins_now().unwrap().held().len(), MAX_HOLDS);
        holds.pop();
        let _again = d.hold(1 << 40, 9).unwrap();
    }

    /// A page is named by a hold at `H` exactly when `born <= H <
    /// replaced`; past [`MAX_HOLDS`] every checkpoint between the
    /// oldest hold's and the newest's counts as held.
    #[test]
    fn pins_name_a_page_from_its_birth_to_its_replacement() {
        let mut p = Pins::NONE;
        for h in [3, 6, 9] {
            p.hold(h);
        }
        for born in 0..12 {
            for replaced in born + 1..12 {
                let named = [3, 6, 9].iter().any(|&h| born <= h && h < replaced);
                assert_eq!(p.names(born, replaced), named, "{born} {replaced}");
            }
        }
        let mut over = Pins::NONE;
        for h in (0..=MAX_HOLDS as u64).map(|i| 10 * i) {
            over.hold(h);
        }
        assert_eq!(over.held().len(), MAX_HOLDS);
        // Between holds 0 and 10, but past the bound: kept.
        assert!(over.names(4, 6));
        assert!(!over.names(81, 90));
    }

    /// A tree is its own store's: another `Db`'s snapshot with the
    /// same slot and word, as every store's first snapshot has,
    /// refuses it.
    #[test]
    fn a_tree_is_refused_by_another_store() {
        let (sa, sb) = (
            SimStorage::new(0, 1 << 20, 1).unwrap(),
            SimStorage::new(0, 1 << 20, 1).unwrap(),
        );
        let clock = SimClock::new(0);
        let (a, b) = (db(&sa, &clock, 1), db(&sb, &clock, 1));
        let _ha = a.attach().unwrap();
        let _hb = b.attach().unwrap();
        for d in [&a, &b] {
            d.publish(Published::default()).unwrap();
            d.serve().unwrap();
        }
        let (pa, pb) = (a.snapshot().unwrap(), b.snapshot().unwrap());
        assert_eq!((pa.slot, pa.word), (pb.slot, pb.word));
        let t = pa.within().unwrap().tree(DIRECTORY).unwrap().unwrap();
        let theirs = Err(Error::Invalid("a tree of another snapshot"));
        for r in [pb.within().unwrap(), pb.reader()] {
            assert_eq!(r.get(&t, b"k", |_| ()), theirs);
            assert_eq!(
                r.cursor(&t, Direction::Forward, Start::Edge).err(),
                theirs.err()
            );
        }
    }

    /// A cursor through a reader is refused when opened as its reads
    /// would be: on a failed store, a revoked snapshot, and, judging the
    /// age, an expired one; one from `within` takes no clock reading.
    #[test]
    fn a_reader_cursor_is_refused_when_opened() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 2);
        let _held = d.attach().unwrap();
        d.publish(Published::default()).unwrap();
        d.serve().unwrap();
        let open =
            |r: &Reader<'_, '_, _, _>, t: &Tree| r.cursor(t, Direction::Forward, Start::Edge).err();
        let snap = d.snapshot().unwrap();
        let w = snap.within().unwrap();
        let t = w.tree(DIRECTORY).unwrap().unwrap();
        let before = clock.readings();
        assert_eq!(open(&w, &t), None);
        assert_eq!(clock.readings(), before);
        // Expired: a judging reader refuses, a judged one opens.
        clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
        assert_eq!(open(&snap.reader(), &t), Some(Error::SnapshotExpired));
        assert_eq!(open(&w, &t), None);
        // Revoked: both refuse.
        revoke_all(&d);
        assert_eq!(open(&w, &t), Some(Error::SnapshotExpired));
        drop(snap);
        // A failed store refuses before anything else.
        let fresh = d.snapshot().unwrap();
        let w = fresh.within().unwrap();
        let t = w.tree(DIRECTORY).unwrap().unwrap();
        d.fail();
        assert_eq!(open(&w, &t), Some(Error::Failed));
        assert_eq!(open(&fresh.reader(), &t), Some(Error::Failed));
    }

    /// A reader from `within` judges the age once, when it is made,
    /// then each read by the slot's word alone: no clock reading, and a
    /// revocation still refuses its next read. A reader from `reader`
    /// judges it at every read; a tree is its own snapshot's.
    #[test]
    fn within_judges_the_age_once() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 2);
        let _held = d.attach().unwrap();
        d.publish(Published::default()).unwrap();
        d.serve().unwrap();
        let snap = d.snapshot().unwrap();
        let before = clock.readings();
        let w = snap.within().unwrap();
        let t = w.tree(DIRECTORY).unwrap().unwrap();
        for _ in 0..100 {
            assert_eq!(w.get(&t, b"k", |_| ()).unwrap(), None);
        }
        let mut c = w.cursor(&t, Direction::Forward, Start::Edge).unwrap();
        let mut budget = Budget { rows: 1, pages: 1 };
        assert_eq!(c.next(&mut budget, |_, _| true).unwrap(), Step::Done);
        assert_eq!(clock.readings() - before, 1);
        let r = snap.reader();
        let before = clock.readings();
        for _ in 0..10 {
            assert_eq!(r.get(&t, b"k", |_| ()).unwrap(), None);
        }
        assert_eq!(clock.readings() - before, 10);
        // Past the age: the judged reader reads on, a new one is refused
        // and so is every read that judges.
        clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
        assert_eq!(w.get(&t, b"k", |_| ()).unwrap(), None);
        assert_eq!(snap.within().err(), Some(Error::SnapshotExpired));
        assert_eq!(r.get(&t, b"k", |_| ()).err(), Some(Error::SnapshotExpired));
        // Past the age but still held, its pages still pinned: an error
        // of the judged reader's read is its own, settled by the word
        // alone, and a foreign tree stays `Invalid`; a reader that
        // judges the age answers `SnapshotExpired`.
        let bad = Error::Invalid("its own error");
        assert_eq!(snap.settle_with::<()>(false, Err(bad)).err(), Some(bad));
        assert_eq!(
            snap.settle_with::<()>(true, Err(bad)).err(),
            Some(Error::SnapshotExpired)
        );
        let foreign = Tree {
            word: t.word.wrapping_add(1),
            ..t
        };
        let invalid = Some(Error::Invalid("a tree of another snapshot"));
        assert_eq!(w.get(&foreign, b"k", |_| ()).err(), invalid);
        assert_eq!(
            w.cursor(&foreign, Direction::Forward, Start::Edge).err(),
            invalid
        );
        // Revoked, as the checkpoint's scan does: refused at its next read.
        revoke_all(&d);
        assert_eq!(w.get(&t, b"k", |_| ()).err(), Some(Error::SnapshotExpired));
        assert_eq!(
            c.next(&mut budget, |_, _| true).err(),
            Some(Error::SnapshotExpired)
        );
        drop(snap);
        let other = d.snapshot().unwrap();
        let o = other.within().unwrap();
        assert_eq!(
            o.get(&t, b"k", |_| ()).err(),
            Some(Error::Invalid("a tree of another snapshot"))
        );
    }

    #[test]
    fn config_is_bounded() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        for (readers, ms) in [
            (0, 1),
            (MAX_READERS + 1, 1),
            (1, 0),
            (1, MAX_SNAPSHOT_MAX_MS + 1),
        ] {
            let cache = Cache::small(&s, 16).unwrap();
            let config = DbConfig {
                readers,
                snapshot_max_ms: ms,
                ..DbConfig::default()
            };
            assert!(matches!(
                Db::new(cache, &clock, &config),
                Err(Error::Invalid(_))
            ));
        }
    }

    #[test]
    fn slots_pin_expire_and_revoke() {
        let s = SimStorage::new(0, 1 << 20, 1).unwrap();
        let clock = SimClock::new(0);
        let d = db(&s, &clock, 2);
        assert_eq!(d.snapshot().err(), Some(Error::Invalid("store not open")));
        assert_eq!(d.snapshots(), 0);
        let held = d.attach().unwrap();
        assert_eq!(d.attach().err(), Some(Error::Invalid("store already open")));
        let state = |seq| Published {
            commit_seq: seq,
            ..Published::default()
        };
        d.publish(state(5)).unwrap();
        d.serve().unwrap();
        let a = d.snapshot().unwrap();
        d.publish(state(7)).unwrap();
        let b = d.snapshot().unwrap();
        assert_eq!((a.commit_seq(), b.commit_seq()), (5, 7));
        assert_eq!(d.snapshot().err(), Some(Error::Busy("readers")));
        assert_eq!(d.oldest_pin().unwrap().commit, 5);
        drop(a);
        assert_eq!(d.oldest_pin().unwrap().commit, 7);
        let c = d.snapshot().unwrap();
        assert_eq!(c.commit_seq(), 7);
        // Past the age limit: invalid at once, revoked by the scan.
        clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
        assert!(!b.valid());
        assert_eq!(d.oldest_pin().unwrap(), Pins::NONE);
        assert_eq!(d.snapshots(), 2, "revoked slots stay held");
        let e = Error::corrupt("block checksum", 9);
        assert_eq!(
            b.settle_with::<()>(true, Err(e)),
            Err(Error::SnapshotExpired)
        );
        drop(b);
        drop(c);
        let fresh = d.snapshot().unwrap();
        assert!(fresh.valid());
        // A read error through a valid snapshot is reported as itself.
        assert_eq!(fresh.settle_with::<()>(true, Err(e)), Err(e));
        revoke_all(&d);
        assert!(!fresh.valid());
        assert_eq!(
            fresh.settle_with::<()>(true, Err(e)),
            Err(Error::SnapshotExpired)
        );
        // A new engine revokes its predecessor's snapshots.
        drop(held);
        let again = d.snapshot();
        assert_eq!(again.err(), Some(Error::Invalid("store not open")));
        let _held = d.attach().unwrap();
        d.serve().unwrap();
        let g = d.snapshot().unwrap();
        drop(_held);
        let _held = d.attach().unwrap();
        assert!(!g.valid());
        drop(fresh);
        drop(g);
        assert_eq!(d.snapshots(), 0);
    }
}
