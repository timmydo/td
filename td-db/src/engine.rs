//! The engine: the single writer's state machine over a store, the
//! shared page cache and the commit log (DESIGN.md §5–§7, §12, §19).
//!
//! Everything happens in explicit steps on the caller's thread:
//! [`Engine::run_group`] commits transactions, [`Engine::checkpoint`]
//! makes the published state the durable checkpoint, and
//! [`Engine::open`] recovers. There are no hidden threads; the server
//! calls these from its writer and checkpoint threads.
//!
//! The cache is borrowed, not owned: readers on other threads share it
//! with the writer, which holds the engine mutably.

use crate::btree::{self, Budget, Cursor, Direction, Root, Start, Step, Writer, MAX_HEIGHT};
use crate::bytes::{put, put_u64, u64_at};
use crate::cache::Cache;
use crate::checksum::H128;
use crate::error::Error;
use crate::freeset::{BITS_PER_PAGE, RELEASE_RUNS};
use crate::io::{Clock, IoOp, Storage};
use crate::key::KEY_MAX;
use crate::layout::{verify, Block, Header, Kind, Pointer, BLOCK, BLOCK64};
use crate::log::{
    EntryHeader, GroupBuf, Mirror, Op, Ring, Seal, TxnRecord, Txns, HEADER, MAX_COUNT, MAX_PAYLOAD,
    MAX_RESULT, MAX_TXN_PAYLOAD, PROBE, SECTOR64,
};
use crate::page::{Node, INLINE_MAX};
use crate::store::{Checkpoint, CreateOptions, Store};
use crate::superblock::{self, Superblock};

/// Reserved tree ids (DESIGN.md §8). The directory is the engine's own;
/// ids 6..16 are reserved for later system relations.
pub const DIRECTORY: u32 = 0;
pub const CATALOG: u32 = 1;
pub const SCHEMA_LEDGER: u32 = 2;
pub const RECEIPTS: u32 = 3;
pub const BLOBS: u32 = 4;
pub const STATISTICS: u32 = 5;
pub const FIRST_USER_TREE: u32 = 16;
/// Trees one store may hold (DESIGN.md §18).
pub const MAX_TREES: u32 = 4096;
/// Tree operations one transaction may carry (DESIGN.md §18).
pub const MAX_TXN_OPS: usize = 32_768;
/// A checkpoint is due this long after the last with commits pending.
pub const CHECKPOINT_INTERVAL_NS: u64 = 60_000_000_000;

/// The most blocks and pinned frames one put or delete takes, and the
/// most release runs it queues.
const OP_BLOCKS: u64 = btree::OP_BLOCKS;
const OP_RELEASES: u64 = btree::OP_RELEASES as u64;
/// Distinct trees one group may touch, created and dropped included.
const GROUP_TREES: usize = 2 * MAX_TREES as usize;
/// `tree_new` and `tree_drop` ops one transaction may carry.
const TXN_TREE_OPS: usize = 2 * MAX_TREES as usize;
/// The fewest cache frames an engine accepts: a group closes at a
/// quarter of them pinned and a transaction stops at half.
pub const MIN_ENGINE_FRAMES: usize = 8 * OP_BLOCKS as usize;
const GROUP_MAX: usize = MAX_COUNT as usize;

/// A tree's directory entry: its root and what it holds.
///
/// ```text
/// 0   24  root pointer     null for the empty tree
/// 24  1   height           0 for the empty tree
/// 25  1   kind             the creator's tag, opaque to the engine
/// 26  8   rows
/// 34  8   pages
/// 42  8   bytes            key plus value bytes of every row
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeInfo {
    pub root: Root,
    pub kind: u8,
    pub rows: u64,
    pub pages: u64,
    pub bytes: u64,
}

const DIR_VALUE: usize = 50;

impl TreeInfo {
    pub const fn empty(kind: u8) -> Self {
        Self {
            root: Root::EMPTY,
            kind,
            rows: 0,
            pages: 0,
            bytes: 0,
        }
    }

    fn encode(&self) -> [u8; DIR_VALUE] {
        let mut v = [0u8; DIR_VALUE];
        // Every field lies inside DIR_VALUE bytes.
        let _ = self.root.ptr.encode(&mut v, 0);
        let _ = put(&mut v, 24, &[self.root.height, self.kind]);
        let _ = put_u64(&mut v, 26, self.rows);
        let _ = put_u64(&mut v, 34, self.pages);
        let _ = put_u64(&mut v, 42, self.bytes);
        v
    }

    fn decode(v: &[u8]) -> Result<Self, Error> {
        let bad = Error::corrupt("directory entry", crate::error::Corrupt::NO_BLOCK);
        if v.len() != DIR_VALUE {
            return Err(bad);
        }
        let ptr = Pointer::decode(v, 0).ok_or(bad)?;
        let (&height, &kind) = (v.get(24).ok_or(bad)?, v.get(25).ok_or(bad)?);
        if (height == 0) != ptr.is_null() || usize::from(height) > MAX_HEIGHT {
            return Err(bad);
        }
        Ok(Self {
            root: Root { ptr, height },
            kind,
            rows: u64_at(v, 26).ok_or(bad)?,
            pages: u64_at(v, 34).ok_or(bad)?,
            bytes: u64_at(v, 42).ok_or(bad)?,
        })
    }
}

fn dir_key(tree: u32) -> [u8; 4] {
    tree.to_be_bytes()
}

/// The state readers see: the last commit of the last published group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    pub commit_seq: u64,
    pub directory: Root,
    pub now_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnOutcome {
    /// Durable at this commit sequence.
    Committed(u64),
    /// Definitely not applied.
    Rejected(Error),
}

/// What [`Engine::run_group`] did with each transaction, in order.
#[derive(Clone, Copy, Debug)]
pub struct GroupOutcome {
    results: [TxnOutcome; GROUP_MAX],
    len: usize,
    /// Log entries (commit groups) written.
    pub groups: u32,
    pub committed: u32,
}

impl GroupOutcome {
    fn new(len: usize) -> Self {
        Self {
            results: [TxnOutcome::Rejected(Error::Busy("not run")); GROUP_MAX],
            len,
            groups: 0,
            committed: 0,
        }
    }

    pub fn results(&self) -> &[TxnOutcome] {
        self.results.get(..self.len).unwrap_or_default()
    }

    fn set(&mut self, i: usize, outcome: TxnOutcome) {
        if let Some(r) = self.results.get_mut(i) {
            *r = outcome;
        }
    }
}

/// What recovery found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub superblock_repaired: bool,
    pub entries_replayed: u64,
    pub transactions_replayed: u64,
    /// The log ended in an entry that claimed its position but did not
    /// verify: an unacknowledged group torn by the crash.
    pub torn_tail: bool,
    /// Bytes rewritten with their own contents: the selected
    /// superblock pair (DESIGN.md §7 step 2).
    pub bytes_rewritten: u64,
    pub commit_seq: u64,
}

/// A tree the current group touched: its state at the group's start,
/// to return to on discard, and now.
#[derive(Clone, Copy, Debug)]
struct Touched {
    id: u32,
    start: TreeInfo,
    start_exists: bool,
    info: TreeInfo,
    exists: bool,
    /// The directory held it at the group's start.
    in_dir: bool,
    changed: bool,
}

/// The transactions of the group being built, by index into the call's
/// slice, in commit order.
struct Members {
    first_seq: u64,
    idx: [usize; GROUP_MAX],
    len: usize,
}

impl Members {
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.idx.iter().copied().take(self.len)
    }
}

const NO_ID: u64 = u64::MAX;

/// A fixed map from tree id to a small value, for the trees one group
/// or transaction touches, so that each op finds its tree in constant
/// expected time: Fibonacci hashing and linear probing in at least
/// twice as many slots as entries, cleared through the slots it filled.
struct IdTable {
    keys: Vec<u64>,
    vals: Vec<u32>,
    filled: Vec<usize>,
    cap: usize,
    mask: usize,
}

impl IdTable {
    fn new(entries: usize) -> Result<Self, Error> {
        let slots = entries
            .checked_mul(2)
            .and_then(usize::checked_next_power_of_two)
            .ok_or(Error::Invalid("id table"))?;
        Ok(Self {
            keys: td_alloc::filled(slots, NO_ID)?,
            vals: td_alloc::filled(slots, 0)?,
            filled: td_alloc::with_capacity(entries)?,
            cap: entries,
            mask: slots - 1,
        })
    }

    /// The slot holding `id`, or the empty slot where it would go.
    fn slot(&self, id: u32) -> usize {
        let mut i = (u64::from(id).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize & self.mask;
        // At most half the slots are filled, so an empty one is near.
        for _ in 0..=self.mask {
            match self.keys.get(i) {
                Some(&k) if k != NO_ID && k != u64::from(id) => i = (i + 1) & self.mask,
                _ => break,
            }
        }
        i
    }

    fn get(&self, id: u32) -> Option<u32> {
        let i = self.slot(id);
        if self.keys.get(i) == Some(&u64::from(id)) {
            self.vals.get(i).copied()
        } else {
            None
        }
    }

    /// Set `id` to `val`; `Busy` when the table holds its capacity.
    fn set(&mut self, id: u32, val: u32) -> Result<(), Error> {
        let i = self.slot(id);
        let key = self.keys.get_mut(i).ok_or(Error::Invalid("id table"))?;
        if *key != u64::from(id) {
            if self.filled.len() >= self.cap {
                return Err(Error::Busy("too many trees"));
            }
            *key = u64::from(id);
            td_alloc::push(&mut self.filled, i)?;
        }
        if let Some(v) = self.vals.get_mut(i) {
            *v = val;
        }
        Ok(())
    }

    fn len(&self) -> usize {
        self.filled.len()
    }

    fn clear(&mut self) {
        for &i in &self.filled {
            if let Some(k) = self.keys.get_mut(i) {
                *k = NO_ID;
            }
        }
        self.filled.clear();
    }
}

/// An error after which the engine stops (DESIGN.md §7): any write or
/// sync failure. A read failure only fails its operation.
fn fatal(e: &Error) -> bool {
    match e {
        Error::Io(io) => io.op != IoOp::Read,
        Error::Poisoned | Error::Failed => true,
        _ => false,
    }
}

fn unsealed_ptr(ptr: Pointer) -> bool {
    !ptr.is_null() && ptr.checksum == H128::ZERO
}

/// Whether a transaction may create tree `tree`.
fn creatable(tree: u32) -> bool {
    (CATALOG..=STATISTICS).contains(&tree) || tree >= FIRST_USER_TREE
}

fn check_kv(key: &[u8], value: Option<&[u8]>) -> Result<(), Error> {
    if key.len() > KEY_MAX {
        return Err(Error::Invalid("key too long"));
    }
    if value.is_some_and(|v| key.len().saturating_add(v.len()) > INLINE_MAX) {
        return Err(Error::Invalid("value too large"));
    }
    Ok(())
}

/// A transaction's log bytes, refusing what could never commit.
fn txn_size(txn: &TxnRecord<'_>) -> Result<usize, Error> {
    let n = txn
        .encoded_len()
        .ok_or(Error::Invalid("transaction field too long"))?;
    if n > MAX_TXN_PAYLOAD || txn.result.len() > MAX_RESULT || txn.ops.len() > MAX_TXN_OPS {
        return Err(Error::Invalid("transaction too large"));
    }
    Ok(n)
}

/// The single writer of one store.
pub struct Engine<'c, S: Storage + Copy, C: Clock> {
    store: Store<S>,
    cache: &'c Cache<S>,
    writer: Writer<'c, S>,
    clock: C,
    ring: Ring,
    group: GroupBuf,
    /// LSN of the next entry, and the checksum of the last.
    next_lsn: u64,
    chain: H128,
    published: Published,
    /// Trees that exist now, and at the current group's start.
    trees: u32,
    trees_start: u32,
    touched: Vec<Touched>,
    /// Tree id to its index in `touched`.
    touched_ix: IdTable,
    changed_trees: u64,
    /// Whether each tree exists after the current transaction's tree
    /// creations and drops so far, and how many of those it carries.
    overlay: IdTable,
    overlay_ops: usize,
    /// The current transaction changed something the group must undo.
    txn_changed: bool,
    /// Unsealed frames at which sealing seals the directory between its
    /// updates, so that a group changing many trees never pins the
    /// cache full: a quarter of the frames.
    dir_seal_pins: usize,
    /// Groups discarded and applied again.
    #[cfg(test)]
    discards: u64,
    /// Blocks a checkpoint needs: every bitmap page and the index.
    checkpoint_need: u64,
    scratch: Vec<Block>,
    failed: bool,
    last_checkpoint_ns: u64,
}

impl<'c, S: Storage + Copy, C: Clock> Engine<'c, S, C> {
    /// Create a store on the cache's empty storage.
    pub fn create(cache: &'c Cache<S>, clock: C, opts: &CreateOptions) -> Result<Self, Error> {
        let store = Store::create(*cache.storage(), opts)?;
        Self::assemble(cache, clock, store)
    }

    /// Open a store and recover it (DESIGN.md §7). The cache must be
    /// as large as the one that wrote the log, or replay may be `Busy`.
    pub fn open(cache: &'c Cache<S>, clock: C) -> Result<(Self, RecoveryReport), Error> {
        let (store, repaired) = Store::open(*cache.storage())?;
        let mut engine = Self::assemble(cache, clock, store)?;
        let report = engine.recover(repaired)?;
        Ok((engine, report))
    }

    /// Everything allocated at open.
    fn assemble(cache: &'c Cache<S>, clock: C, store: Store<S>) -> Result<Self, Error> {
        if cache.frames() < MIN_ENGINE_FRAMES {
            return Err(Error::Invalid("cache too small for the engine"));
        }
        if cache.unsealed() != 0 {
            return Err(Error::Invalid("cache holds unsealed pages"));
        }
        let sb = *store.superblock();
        let ring = Ring::new(sb.log_first, sb.log_blocks)?;
        let now = clock.monotonic_ns();
        Ok(Self {
            writer: Writer::new(cache, DIRECTORY)?,
            cache,
            clock,
            ring,
            group: GroupBuf::new()?,
            next_lsn: sb.log_lsn,
            chain: sb.log_chain,
            published: Published {
                commit_seq: sb.commit_seq,
                directory: Root::EMPTY,
                now_ms: sb.now_ms,
            },
            trees: 0,
            trees_start: 0,
            touched: td_alloc::with_capacity(GROUP_TREES)?,
            touched_ix: IdTable::new(GROUP_TREES)?,
            changed_trees: 0,
            overlay: IdTable::new(TXN_TREE_OPS)?,
            overlay_ops: 0,
            txn_changed: false,
            dir_seal_pins: (cache.frames() / 4).max(1),
            #[cfg(test)]
            discards: 0,
            checkpoint_need: sb.block_count.div_ceil(BITS_PER_PAGE) + 1,
            scratch: td_alloc::filled(1, [0; BLOCK])?,
            failed: false,
            last_checkpoint_ns: now,
            store,
        })
    }

    pub fn published(&self) -> Published {
        self.published
    }

    pub fn commit_seq(&self) -> u64 {
        self.published.commit_seq
    }

    pub fn superblock(&self) -> &Superblock {
        self.store.superblock()
    }

    pub fn store(&self) -> &Store<S> {
        &self.store
    }

    pub fn cache(&self) -> &'c Cache<S> {
        self.cache
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Trees that exist in the published state.
    pub fn tree_count(&self) -> u32 {
        self.trees
    }

    /// Log bytes in use: from the durable checkpoint's `log_lsn` on.
    pub fn log_used(&self) -> u64 {
        self.next_lsn
            .saturating_sub(self.store.superblock().log_lsn)
    }

    pub fn log_capacity(&self) -> u64 {
        self.ring.bytes()
    }

    /// How far the wall clock is behind the store clock, if it is.
    pub fn clock_gap_ms(&self) -> u64 {
        let gap = self.published.now_ms.saturating_sub(self.clock.wall_ms());
        u64::try_from(gap).unwrap_or(0)
    }

    fn live(&self) -> Result<(), Error> {
        if self.failed || self.store.failed() {
            return Err(Error::Failed);
        }
        Ok(())
    }

    fn fail(&mut self, e: Error) -> Error {
        self.failed = true;
        e
    }

    /// Whether a checkpoint is due (DESIGN.md §6): the ring a quarter
    /// used, half the cache dirty, the release queue half full, free
    /// blocks short while releases wait, or 60 s with commits pending.
    pub fn needs_checkpoint(&self) -> bool {
        let free = self.store.free();
        let pending = free.pending_releases() as u64;
        let grid = free.blocks().saturating_sub(free.grid_first());
        let since = self
            .clock
            .monotonic_ns()
            .saturating_sub(self.last_checkpoint_ns);
        let behind = self.published.commit_seq > self.store.superblock().commit_seq;
        self.log_used().saturating_mul(4) >= self.ring.bytes()
            || self.cache.dirty().saturating_mul(2) >= self.cache.frames()
            || pending.saturating_mul(2) >= RELEASE_RUNS as u64
            || (pending > 0 && free.available().saturating_mul(4) < grid)
            || (behind && since >= CHECKPOINT_INTERVAL_NS)
    }

    // ---- reads ----

    /// The root and counts of `tree` in the published state.
    pub fn tree_info(&self, tree: u32) -> Result<Option<TreeInfo>, Error> {
        self.live()?;
        if tree == DIRECTORY {
            return Ok(Some(TreeInfo {
                root: self.published.directory,
                rows: u64::from(self.trees),
                ..TreeInfo::empty(0)
            }));
        }
        btree::get(
            self.cache,
            self.published.directory,
            &dir_key(tree),
            TreeInfo::decode,
        )?
        .transpose()
    }

    fn root_for(&self, tree: u32) -> Result<Root, Error> {
        Ok(self
            .tree_info(tree)?
            .ok_or(Error::Invalid("unknown tree"))?
            .root)
    }

    /// Run `f` on the value of `key` in `tree`, as published.
    pub fn get<R>(
        &self,
        tree: u32,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        let root = self.root_for(tree)?;
        btree::get(self.cache, root, key, f)
    }

    /// A cursor over `tree` as published. Until snapshots are pinned it
    /// stays valid only until the next checkpoint.
    pub fn cursor(&self, tree: u32, dir: Direction, start: Start<'_>) -> Result<Cursor, Error> {
        Cursor::new(self.root_for(tree)?, dir, start)
    }

    /// Advance `cursor` within `budget`.
    pub fn scan(
        &self,
        cursor: &mut Cursor,
        budget: &mut Budget,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        self.live()?;
        cursor.next(self.cache, budget, f)
    }

    // ---- commits ----

    /// Commit `txns` in order, in one or more groups (DESIGN.md §5,
    /// §12). Each gets a definite outcome; a group's transactions are
    /// answered only after its entry is synced. An I/O failure is fatal:
    /// the engine enters `Failed` and returns the error alone. Groups of
    /// this call closed before the failure are durable, but the error
    /// replaces their outcomes too, so every transaction of the call is
    /// `Unknown` to its client and resolves later through its receipt
    /// (DESIGN.md §12).
    pub fn run_group(&mut self, txns: &[TxnRecord<'_>]) -> Result<GroupOutcome, Error> {
        self.live()?;
        if txns.len() > GROUP_MAX {
            return Err(Error::Invalid("more than 64 transactions"));
        }
        let mut out = GroupOutcome::new(txns.len());
        let mut g = Members {
            first_seq: 0,
            idx: [0; GROUP_MAX],
            len: 0,
        };
        let mut now = 0;
        let mut open = false;
        for (i, txn) in txns.iter().enumerate() {
            let n = match txn_size(txn) {
                Ok(n) => n,
                Err(e) => {
                    out.set(i, TxnOutcome::Rejected(e));
                    continue;
                }
            };
            // Close the group first when it is full or pins a quarter of
            // the cache, or when this transaction's bytes would not fit
            // the ring behind it.
            let ring = self.ring.bytes();
            let fits_log = |e: &Self| {
                e.log_used()
                    .saturating_add(e.group.entry_size_with(n) as u64)
                    <= ring
            };
            if g.len > 0
                && (g.len >= GROUP_MAX
                    || self.group.payload_len().saturating_add(n) > MAX_PAYLOAD
                    || self.cache.unsealed().saturating_mul(4) > self.cache.frames()
                    || !fits_log(self))
            {
                self.close(&mut g, now, &mut out)?;
                open = false;
            }
            if g.len == 0 {
                if self.group.entry_size_with(n) as u64 > ring {
                    let e = Error::Invalid("transaction too large for the log");
                    out.set(i, TxnOutcome::Rejected(e));
                    continue;
                }
                if !fits_log(self) {
                    out.set(i, TxnOutcome::Rejected(Error::Busy("log full")));
                    continue;
                }
            }
            if !open {
                g.first_seq = self.published.commit_seq + 1;
                now = self.clock.wall_ms().max(self.published.now_ms);
                if let Err(e) = self.begin_group(g.first_seq) {
                    return Err(self.fail(e));
                }
                open = true;
            }
            if let Err(e) = self.validate(txn) {
                if fatal(&e) {
                    return Err(self.fail(e));
                }
                out.set(i, TxnOutcome::Rejected(e));
                continue;
            }
            match self.apply_txn(txn, true) {
                Ok(()) => {
                    if let Err(e) = self.group.encode(txn) {
                        return Err(self.fail(e));
                    }
                    if let Some(slot) = g.idx.get_mut(g.len) {
                        *slot = i;
                    }
                    g.len += 1;
                    out.set(i, TxnOutcome::Committed(g.first_seq + g.len as u64 - 1));
                }
                Err(e) if fatal(&e) => return Err(self.fail(e)),
                Err(e) => {
                    out.set(i, TxnOutcome::Rejected(e));
                    // A refusal before the transaction changed anything
                    // leaves the group as it was.
                    if self.txn_changed || self.writer.must_discard() {
                        if let Err(e) = self.discard_and_reapply(&g, txns) {
                            return Err(self.fail(e));
                        }
                    }
                }
            }
        }
        if g.len > 0 {
            self.close(&mut g, now, &mut out)?;
        } else if open {
            // Every transaction was refused: nothing to undo but the mark.
            if let Err(e) = self.writer.discard_group(self.store.free_mut()) {
                return Err(self.fail(e));
            }
        }
        Ok(out)
    }

    /// Seal, log, sync and publish the group; any failure is fatal.
    fn close(&mut self, g: &mut Members, now: i64, out: &mut GroupOutcome) -> Result<(), Error> {
        if let Err(e) = self.close_inner(g, now) {
            return Err(self.fail(e));
        }
        out.groups += 1;
        out.committed += g.len as u32;
        g.len = 0;
        Ok(())
    }

    fn close_inner(&mut self, g: &Members, now: i64) -> Result<(), Error> {
        let directory = self.seal_trees()?;
        self.writer.end_group(self.store.free_mut())?;
        let seal = Seal {
            lsn: self.next_lsn,
            prev: self.chain,
            store_epoch: self.store.superblock().store_epoch,
            first_seq: g.first_seq,
            now_ms: now,
        };
        let (entry, header) = self.group.seal(&seal)?;
        self.ring
            .write(self.store.storage(), self.next_lsn, entry)?;
        self.store.storage().sync()?;
        self.next_lsn += header.size64();
        self.chain = header.checksum;
        self.publish(header.last_seq(), directory, now);
        Ok(())
    }

    fn publish(&mut self, commit_seq: u64, directory: Root, now_ms: i64) {
        self.published = Published {
            commit_seq,
            directory,
            now_ms,
        };
        self.clear_touched();
        self.changed_trees = 0;
        self.trees_start = self.trees;
        self.group.clear();
    }

    fn clear_touched(&mut self) {
        self.touched.clear();
        self.touched_ix.clear();
    }

    /// Start a group whose first commit is `first_seq`. Its pages are
    /// born at, and the pages it supersedes released after, that
    /// sequence: every snapshot and checkpoint is a group boundary, so
    /// any sequence of the group is equivalent there to its last.
    fn begin_group(&mut self, first_seq: u64) -> Result<(), Error> {
        self.clear_touched();
        self.changed_trees = 0;
        self.trees_start = self.trees;
        self.group.clear();
        self.writer.begin(self.store.free_mut(), first_seq)
    }

    /// Discard the group's changes, then apply its other members again.
    fn discard_and_reapply(&mut self, g: &Members, txns: &[TxnRecord<'_>]) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.discards += 1;
        }
        self.writer.discard_group(self.store.free_mut())?;
        for t in self.touched.iter_mut() {
            t.info = t.start;
            t.exists = t.start_exists;
            t.changed = false;
        }
        self.changed_trees = 0;
        self.trees = self.trees_start;
        self.group.clear();
        self.writer.begin(self.store.free_mut(), g.first_seq)?;
        for i in g.iter() {
            let txn = txns.get(i).ok_or(Error::Invalid("group member"))?;
            // They applied once against the same state, so they do again;
            // a failure now is a second failure.
            self.apply_txn(txn, true)?;
            self.group.encode(txn)?;
        }
        Ok(())
    }

    /// Check a transaction against the group's state before applying
    /// any of it: limits, reserved ids, and which trees exist.
    fn validate(&mut self, txn: &TxnRecord<'_>) -> Result<(), Error> {
        self.overlay.clear();
        self.overlay_ops = 0;
        let mut trees = self.trees;
        for op in txn.ops {
            match *op {
                Op::Put { tree, key, value } => {
                    check_kv(key, Some(value))?;
                    self.require(tree)?;
                }
                Op::Delete { tree, key } => {
                    check_kv(key, None)?;
                    self.require(tree)?;
                }
                Op::TreeNew { tree, .. } => {
                    if !creatable(tree) {
                        return Err(Error::Invalid("reserved tree id"));
                    }
                    if self.exists_now(tree)? {
                        return Err(Error::Invalid("tree exists"));
                    }
                    if trees >= MAX_TREES {
                        return Err(Error::Invalid("too many trees"));
                    }
                    trees += 1;
                    self.plan(tree, true)?;
                }
                Op::TreeDrop { tree } => {
                    self.require(tree)?;
                    trees -= 1;
                    self.plan(tree, false)?;
                }
            }
        }
        Ok(())
    }

    fn plan(&mut self, tree: u32, exists: bool) -> Result<(), Error> {
        if self.overlay_ops >= TXN_TREE_OPS || self.overlay.len() >= TXN_TREE_OPS {
            return Err(Error::Invalid("too many tree operations"));
        }
        self.overlay_ops += 1;
        self.overlay.set(tree, u32::from(exists))
    }

    fn require(&mut self, tree: u32) -> Result<(), Error> {
        if tree == DIRECTORY {
            return Err(Error::Invalid("the directory is the engine's"));
        }
        if !self.exists_now(tree)? {
            return Err(Error::Invalid("unknown tree"));
        }
        Ok(())
    }

    /// Whether `tree` exists after the current transaction's ops so far.
    fn exists_now(&mut self, tree: u32) -> Result<bool, Error> {
        if let Some(e) = self.overlay.get(tree) {
            return Ok(e != 0);
        }
        Ok(match self.touch(tree)? {
            Some(i) => self.touched.get(i).is_some_and(|t| t.exists),
            None => false,
        })
    }

    /// The group's entry for `tree`, loaded from the published
    /// directory on first touch; `None` if it has none and the directory
    /// does not hold it.
    fn touch(&mut self, tree: u32) -> Result<Option<usize>, Error> {
        if let Some(i) = self.touched_ix.get(tree) {
            return Ok(Some(i as usize));
        }
        let found = btree::get(
            self.cache,
            self.published.directory,
            &dir_key(tree),
            TreeInfo::decode,
        )?
        .transpose()?;
        match found {
            Some(info) => self.add_touched(tree, info, true).map(Some),
            None => Ok(None),
        }
    }

    fn add_touched(&mut self, id: u32, info: TreeInfo, exists: bool) -> Result<usize, Error> {
        if self.touched.len() >= self.touched.capacity() {
            return Err(Error::Busy("group touches too many trees"));
        }
        let index = u32::try_from(self.touched.len()).map_err(|_| Error::Invalid("touched"))?;
        self.touched_ix.set(id, index)?;
        td_alloc::push(
            &mut self.touched,
            Touched {
                id,
                start: info,
                start_exists: exists,
                info,
                exists,
                in_dir: exists,
                changed: false,
            },
        )?;
        Ok(self.touched.len() - 1)
    }

    /// Apply a transaction's ops in order. On an error `txn_changed`
    /// says whether anything of it reached the trees or the free set:
    /// an op that fails refuses before changing anything unless it is a
    /// drop part way through its pages or the writer must discard.
    fn apply_txn(&mut self, txn: &TxnRecord<'_>, guard: bool) -> Result<(), Error> {
        self.txn_changed = false;
        for op in txn.ops {
            self.apply_op(*op, guard)?;
            self.txn_changed = true;
        }
        Ok(())
    }

    /// Refuse an op that could leave too little: half the cache pinned
    /// by the group's pages, or not enough blocks and release-queue room
    /// for the op, the directory updates the group owes, and a
    /// checkpoint after it.
    fn guard(&self, blocks: u64, releases: u64) -> Result<(), Error> {
        let pinned = self.cache.unsealed() as u64;
        if pinned.saturating_add(blocks) > self.cache.frames() as u64 / 2 {
            return Err(Error::Busy("transaction exceeds the cache"));
        }
        let free = self.store.free();
        // One directory put per changed tree, this op's included.
        let owed = self.changed_trees + 1;
        let need_blocks = self
            .checkpoint_need
            .saturating_add(owed.saturating_mul(OP_BLOCKS))
            .saturating_add(blocks);
        let need_releases = self
            .checkpoint_need
            .saturating_add(owed.saturating_mul(OP_RELEASES))
            .saturating_add(releases);
        let pending = free.pending_releases() as u64;
        if free.available() < need_blocks {
            return Err(if pending > 0 {
                Error::Busy("space awaits a checkpoint")
            } else {
                Error::Space
            });
        }
        if (free.release_room() as u64) < need_releases {
            return Err(Error::Busy("release queue full"));
        }
        let allocs = owed.saturating_mul(OP_BLOCKS).saturating_add(blocks);
        if (free.group_alloc_room() as u64) < allocs {
            return Err(Error::Busy("group allocations"));
        }
        Ok(())
    }

    fn touched_mut(&mut self, i: usize) -> Result<&mut Touched, Error> {
        self.touched
            .get_mut(i)
            .ok_or(Error::Invalid("touched tree"))
    }

    fn mark_changed(&mut self, i: usize) -> Result<(), Error> {
        let t = self.touched_mut(i)?;
        if !t.changed {
            t.changed = true;
            self.changed_trees += 1;
        }
        Ok(())
    }

    /// An existing tree's entry, or `Invalid`.
    fn existing(&mut self, tree: u32) -> Result<(usize, Touched), Error> {
        if tree == DIRECTORY {
            return Err(Error::Invalid("the directory is the engine's"));
        }
        let i = self.touch(tree)?.ok_or(Error::Invalid("unknown tree"))?;
        let t = *self.touched_mut(i)?;
        if !t.exists {
            return Err(Error::Invalid("unknown tree"));
        }
        Ok((i, t))
    }

    /// Apply one op to the trees. The same path serves commits and
    /// replay; argument and tree checks come before any change.
    fn apply_op(&mut self, op: Op<'_>, guard: bool) -> Result<(), Error> {
        match op {
            Op::Put { tree, key, value } => {
                check_kv(key, Some(value))?;
                let (i, t) = self.existing(tree)?;
                if guard {
                    self.guard(OP_BLOCKS, OP_RELEASES)?;
                }
                self.writer.set_tree(tree);
                let old = self.writer.get(t.info.root, key, <[u8]>::len)?;
                let used = self.store.free().used();
                let root = self
                    .writer
                    .put(self.store.free_mut(), t.info.root, key, value)?;
                let delta = self.store.free().used().wrapping_sub(used);
                let gained = (key.len() + value.len()) as u64;
                let entry = self.touched_mut(i)?;
                entry.info.root = root;
                entry.info.pages = entry.info.pages.wrapping_add(delta);
                match old {
                    Some(old) => {
                        let lost = (key.len() + old) as u64;
                        entry.info.bytes = entry.info.bytes.saturating_sub(lost) + gained;
                    }
                    None => {
                        entry.info.rows += 1;
                        entry.info.bytes += gained;
                    }
                }
                self.mark_changed(i)
            }
            Op::Delete { tree, key } => {
                check_kv(key, None)?;
                let (i, t) = self.existing(tree)?;
                if guard {
                    self.guard(OP_BLOCKS, OP_RELEASES)?;
                }
                self.writer.set_tree(tree);
                let old = self.writer.get(t.info.root, key, <[u8]>::len)?;
                let used = self.store.free().used();
                let (root, existed) =
                    self.writer
                        .delete(self.store.free_mut(), t.info.root, key)?;
                let delta = self.store.free().used().wrapping_sub(used);
                let entry = self.touched_mut(i)?;
                entry.info.root = root;
                entry.info.pages = entry.info.pages.wrapping_add(delta);
                if let (true, Some(old)) = (existed, old) {
                    entry.info.rows = entry.info.rows.saturating_sub(1);
                    entry.info.bytes = entry.info.bytes.saturating_sub((key.len() + old) as u64);
                }
                self.mark_changed(i)
            }
            Op::TreeNew { tree, kind } => {
                if !creatable(tree) {
                    return Err(Error::Invalid("reserved tree id"));
                }
                if self.trees >= MAX_TREES {
                    return Err(Error::Invalid("too many trees"));
                }
                // The directory update this tree adds is owed at sealing.
                if guard {
                    self.guard(0, 0)?;
                }
                let i = match self.touch(tree)? {
                    Some(i) => i,
                    None => self.add_touched(tree, TreeInfo::empty(kind), false)?,
                };
                let entry = self.touched_mut(i)?;
                if entry.exists {
                    return Err(Error::Invalid("tree exists"));
                }
                entry.exists = true;
                entry.info = TreeInfo::empty(kind);
                self.trees += 1;
                self.mark_changed(i)
            }
            Op::TreeDrop { tree } => {
                let (i, t) = self.existing(tree)?;
                // Its pages go to the bulk release, not the queue.
                if guard {
                    self.guard(0, 0)?;
                }
                self.txn_changed = true;
                self.drop_pages(t.info.root)?;
                let entry = self.touched_mut(i)?;
                entry.exists = false;
                entry.info = TreeInfo::empty(t.info.kind);
                self.trees -= 1;
                self.mark_changed(i)
            }
        }
    }

    /// Give up every page of a tree: the group's own are freed at once,
    /// sealed ones bulk-released after the group, so a tree of any size
    /// can be dropped. Only internal pages are read; post-order, so a
    /// parent is read before it is retired.
    fn drop_pages(&mut self, root: Root) -> Result<(), Error> {
        if root.is_empty() {
            return Ok(());
        }
        let commit = self.writer.commit();
        let mut stack = [(Pointer::NULL, 0usize, 0usize); MAX_HEIGHT];
        let mut depth: usize = 0;
        let top = usize::from(root.height) - 1;
        if top == 0 {
            return self.retire(root.ptr, commit);
        }
        *stack.get_mut(0).ok_or(Error::Invalid("tree height"))? = (root.ptr, top, 0);
        depth += 1;
        while let Some(d) = depth.checked_sub(1) {
            let (ptr, level, idx) = *stack.get(d).ok_or(Error::Invalid("tree height"))?;
            let child = self.child(ptr, level, idx)?;
            match child {
                None => {
                    self.retire(ptr, commit)?;
                    depth = d;
                }
                Some(c) => {
                    if let Some(s) = stack.get_mut(d) {
                        s.2 += 1;
                    }
                    if level == 1 {
                        self.retire(c, commit)?;
                    } else {
                        *stack
                            .get_mut(depth)
                            .ok_or(Error::corrupt("tree height", c.address))? = (c, level - 1, 0);
                        depth += 1;
                    }
                }
            }
        }
        Ok(())
    }

    /// Child `idx` of the internal page `ptr` at `level`, sealed or the
    /// writer's own; `None` past the last.
    fn child(&self, ptr: Pointer, level: usize, idx: usize) -> Result<Option<Pointer>, Error> {
        let run = |b: &Block| -> Result<Option<Pointer>, Error> {
            let n = Node::decode(b)?;
            if usize::from(n.level()) != level {
                return Err(Error::corrupt("tree level", n.address()));
            }
            if idx < n.count() {
                n.child(idx).map(Some)
            } else {
                Ok(None)
            }
        };
        if unsealed_ptr(ptr) {
            self.cache.read_unsealed(ptr.address, run)?
        } else {
            self.cache.read(ptr, Kind::Internal, run)?
        }
    }

    fn retire(&mut self, ptr: Pointer, commit: u64) -> Result<(), Error> {
        if unsealed_ptr(ptr) {
            self.cache.discard(ptr.address)?;
            self.store.free_mut().free_unreferenced(ptr.address, 1)
        } else {
            self.store.free_mut().release_bulk(ptr.address, commit)
        }
    }

    /// Seal every changed tree, then write their entries into the
    /// directory and seal it; returns the new directory root.
    fn seal_trees(&mut self) -> Result<Root, Error> {
        for i in 0..self.touched.len() {
            let t = *self.touched_mut(i)?;
            if t.changed && t.exists {
                let root = self.writer.seal_group(t.info.root)?;
                self.touched_mut(i)?.info.root = root;
            }
        }
        self.writer.set_tree(DIRECTORY);
        let mut dir = self.published.directory;
        for i in 0..self.touched.len() {
            let t = *self.touched_mut(i)?;
            if !t.changed {
                continue;
            }
            let key = dir_key(t.id);
            if t.exists {
                dir = self
                    .writer
                    .put(self.store.free_mut(), dir, &key, &t.info.encode())?;
            } else if t.in_dir {
                dir = self.writer.delete(self.store.free_mut(), dir, &key)?.0;
            }
            // Sealed frames can be evicted; the next update copies them,
            // which the guard's blocks and releases per owed update cover.
            if self.cache.unsealed() >= self.dir_seal_pins {
                dir = self.writer.seal_group(dir)?;
            }
        }
        self.writer.seal_group(dir)
    }

    // ---- checkpoints ----

    /// Make the published state the durable checkpoint (DESIGN.md §6):
    /// write every dirty page, then the free set and the next
    /// superblock pair, each behind a sync. An I/O failure is fatal.
    pub fn checkpoint(&mut self) -> Result<(), Error> {
        self.live()?;
        match self.checkpoint_inner() {
            Ok(()) => Ok(()),
            Err(e) if fatal(&e) => Err(self.fail(e)),
            Err(e) => Err(e),
        }
    }

    fn checkpoint_inner(&mut self) -> Result<(), Error> {
        self.cache.flush_dirty()?;
        let sb = *self.store.superblock();
        let next = Checkpoint {
            commit_seq: self.published.commit_seq,
            log_lsn: self.next_lsn,
            log_chain: self.chain,
            now_ms: self.published.now_ms,
            directory_root: self.published.directory.ptr,
            ..Checkpoint::of(&sb)
        };
        // No snapshot is pinned yet: readers come with the next layer.
        self.store.checkpoint(&next, u64::MAX)?;
        self.last_checkpoint_ns = self.clock.monotonic_ns();
        Ok(())
    }

    // ---- recovery ----

    /// Recovery (DESIGN.md §7). Nothing durable is rewritten in place
    /// except the selected superblock pair, one copy per sync; replayed
    /// state goes to free blocks and a new checkpoint in the other pair.
    fn recover(&mut self, repaired: bool) -> Result<RecoveryReport, Error> {
        let sb = *self.store.superblock();
        let mut report = RecoveryReport {
            superblock_repaired: repaired,
            ..RecoveryReport::default()
        };
        // Before anything is allocated: blocks the checkpoint before it
        // needs are free in its bitmap.
        report.bytes_rewritten += self.make_pair_durable(&sb)?;
        let directory = self.root_of(sb.directory_root)?;
        self.published.directory = directory;
        self.trees = count_rows(self.cache, directory)?;
        self.trees_start = self.trees;
        // Pass one: how far the log is valid.
        let end = self.scan_log(&sb, &mut report)?;
        // Pass two: replay through the commit path.
        let mut lsn = sb.log_lsn;
        while lsn < end {
            let h = match self.read_entry(lsn, self.ring.bytes(), false)? {
                Found::Valid(h) => h,
                _ => return Err(Error::corrupt("log entry changed during recovery", 0)),
            };
            report.transactions_replayed += u64::from(h.count);
            self.replay(&h)?;
            report.entries_replayed += 1;
            lsn += h.size64();
        }
        // Writes the replayed pages, syncs, then the next pair, syncs.
        self.checkpoint()?;
        report.commit_seq = self.published.commit_seq;
        Ok(report)
    }

    /// Rewrite each copy of the selected superblock's pair with its own
    /// bytes, each followed by a sync, so that a pair a restart read
    /// from the page cache after its sync failed (DESIGN.md §7) is on
    /// the device before recovery writes anything it would depend on. A
    /// crash during either write leaves the other copy. Returns the
    /// bytes written.
    fn make_pair_durable(&mut self, sb: &Superblock) -> Result<u64, Error> {
        let storage = *self.store.storage();
        let mut copy = [0u8; superblock::LEN];
        let mut bytes = 0;
        for slot in superblock::pair_slots(sb.sequence) {
            sb.encode(slot, &mut copy);
            storage.write_at(&copy, u64::from(slot) * BLOCK64)?;
            storage.sync()?;
            bytes += superblock::LEN as u64;
        }
        Ok(bytes)
    }

    /// The tree a superblock's directory pointer names: its height is
    /// its root page's level plus one.
    fn root_of(&mut self, ptr: Pointer) -> Result<Root, Error> {
        if ptr.is_null() {
            return Ok(Root::EMPTY);
        }
        let storage = *self.store.storage();
        let block = self.scratch.first_mut().ok_or(Error::Invalid("scratch"))?;
        let offset = ptr
            .address
            .checked_mul(BLOCK64)
            .ok_or(Error::corrupt("block address", ptr.address))?;
        storage.read_at(block, offset)?;
        let kind = Header::decode(block)
            .ok_or(Error::corrupt("block header", ptr.address))?
            .kind;
        if !matches!(kind, Kind::Leaf | Kind::Internal) {
            return Err(Error::corrupt("directory root kind", ptr.address));
        }
        verify(block, ptr, kind)?;
        let node = Node::decode(block)?;
        node.check()?;
        Ok(Root {
            ptr,
            height: node.level() + 1,
        })
    }

    /// Read the entry at `lsn` into the group buffer if a copy of it
    /// claims that position, fits `room` and verifies (DESIGN.md §7).
    /// Copy B is read first, so that when A verifies the buffer holds
    /// it; B is read again only when it alone verifies. Two verified
    /// copies that differ are damage. A read error in one copy counts
    /// only when the other does not verify, and in the `probe` only when
    /// the other copy cannot be read either: idle log space with one bad
    /// sector must not leave the store unopenable (DESIGN.md §7 step 4).
    fn read_entry(&mut self, lsn: u64, room: u64, probe: bool) -> Result<Found, Error> {
        let b = self.read_copy(Mirror::B, lsn, room);
        let a = self.read_copy(Mirror::A, lsn, room);
        match (a, b) {
            (Ok(Found::Valid(ha)), Ok(Found::Valid(hb))) if ha.checksum != hb.checksum => {
                Err(Error::corrupt("log copies disagree", 0))
            }
            (Ok(Found::Valid(h)), _) => Ok(Found::Valid(h)),
            (_, Ok(Found::Valid(hb))) => match self.read_copy(Mirror::B, lsn, room)? {
                Found::Valid(h) if h == hb => Ok(Found::Valid(h)),
                _ => Err(Error::corrupt("log entry changed during recovery", 0)),
            },
            (Err(_), Ok(_)) | (Ok(_), Err(_)) if probe => Ok(Found::Nothing),
            (Err(e), _) | (_, Err(e)) => Err(e),
            (Ok(Found::Claimed), _) | (_, Ok(Found::Claimed)) => Ok(Found::Claimed),
            (Ok(Found::Nothing), Ok(Found::Nothing)) => Ok(Found::Nothing),
        }
    }

    /// Read one copy's entry at `lsn` into the group buffer.
    fn read_copy(&mut self, copy: Mirror, lsn: u64, room: u64) -> Result<Found, Error> {
        let epoch = self.store.superblock().store_epoch;
        let storage = *self.store.storage();
        let ring = self.ring;
        let buf = self.group.bytes_mut();
        let head = buf
            .get_mut(..SECTOR64 as usize)
            .ok_or(Error::Invalid("group buffer"))?;
        ring.read(&storage, copy, lsn, head)?;
        let Some(h) = EntryHeader::parse(head) else {
            return Ok(Found::Nothing);
        };
        if h.lsn != lsn || h.store_epoch != epoch {
            return Ok(Found::Nothing);
        }
        if h.size64() > room {
            return Ok(Found::Claimed);
        }
        let size = h.size();
        let rest = buf
            .get_mut(SECTOR64 as usize..size)
            .ok_or(Error::Invalid("group buffer"))?;
        if !rest.is_empty() {
            ring.read(&storage, copy, lsn + SECTOR64, rest)?;
        }
        Ok(match crate::log::verify(buf) {
            Some(v) if v == h => Found::Valid(h),
            _ => Found::Claimed,
        })
    }

    /// Pass one (DESIGN.md §7): the LSN where the valid log ends.
    fn scan_log(&mut self, sb: &Superblock, report: &mut RecoveryReport) -> Result<u64, Error> {
        let ring = self.ring.bytes();
        let (mut lsn, mut chain, mut seq, mut now) =
            (sb.log_lsn, sb.log_chain, sb.commit_seq, sb.now_ms);
        loop {
            let room = ring.saturating_sub(lsn - sb.log_lsn);
            // A full ring ends the log: the next position is the oldest
            // live entry's.
            if room < SECTOR64 {
                break;
            }
            let found = self.read_entry(lsn, room, false)?;
            let h = match found {
                Found::Valid(h) if h.prev == chain && h.first_seq == seq + 1 && h.now_ms >= now => {
                    h
                }
                // An entry that verifies at its own position in this
                // store's epoch was written in this lap after its
                // predecessor was synced, so it chains unless damaged.
                Found::Valid(_) => return Err(Error::corrupt("log entry out of sequence", 0)),
                Found::Claimed => {
                    report.torn_tail = true;
                    break;
                }
                Found::Nothing => break,
            };
            // A durable, checksummed entry that does not decode is damage
            // no crash explains.
            let payload = self
                .group
                .bytes()
                .get(HEADER..HEADER + h.payload_len())
                .ok_or(Error::Invalid("group buffer"))?;
            crate::log::validate(payload, h.count)?;
            lsn += h.size64();
            chain = h.checksum;
            seq = h.last_seq();
            now = h.now_ms;
        }
        // Probe: a valid entry after the failure means the failure is a
        // damaged durable entry, not a torn tail. The next entry starts
        // at most one largest entry on, and before the ring comes round
        // to the entries already read.
        let mut p = lsn + SECTOR64;
        let last = lsn
            .saturating_add(PROBE)
            .min((sb.log_lsn + ring).saturating_sub(SECTOR64));
        while p <= last {
            let room = ring.saturating_sub(p - sb.log_lsn);
            if let Found::Valid(_) = self.read_entry(p, room, true)? {
                return Err(Error::corrupt("log entry damaged before the tail", 0));
            }
            p += SECTOR64;
        }
        Ok(lsn)
    }

    /// Pass two for one entry held in the group buffer: apply its ops
    /// through the commit path and publish it.
    fn replay(&mut self, h: &EntryHeader) -> Result<(), Error> {
        let buf = self.group.take();
        let r = self.replay_from(&buf, h);
        self.group.restore(buf);
        r
    }

    fn replay_from(&mut self, buf: &[u8], h: &EntryHeader) -> Result<(), Error> {
        let payload = buf
            .get(HEADER..HEADER + h.payload_len())
            .ok_or(Error::Invalid("group buffer"))?;
        self.begin_group(h.first_seq)?;
        let not_applicable = |e: Error| match e {
            Error::Invalid(_) => Error::corrupt("log entry does not apply", 0),
            e => e,
        };
        let mut txns = Txns::new(payload, h.count);
        while let Some(t) = txns.next_txn()? {
            let mut ops = t.ops();
            while let Some(op) = ops.next_op()? {
                self.apply_op(op, false).map_err(not_applicable)?;
            }
        }
        let directory = self.seal_trees().map_err(not_applicable)?;
        self.writer.end_group(self.store.free_mut())?;
        self.next_lsn = h.lsn + h.size64();
        self.chain = h.checksum;
        self.publish(h.last_seq(), directory, h.now_ms);
        Ok(())
    }
}

enum Found {
    Valid(EntryHeader),
    /// A header claims this position but the entry does not verify.
    Claimed,
    Nothing,
}

/// Rows of a sealed tree, by a full scan; for the directory at open.
fn count_rows<S: Storage>(cache: &Cache<S>, root: Root) -> Result<u32, Error> {
    let mut cursor = Cursor::new(root, Direction::Forward, Start::Edge)?;
    let mut rows = 0u64;
    loop {
        let mut budget = Budget {
            rows: u64::MAX,
            pages: u64::MAX,
        };
        let step = cursor.next(cache, &mut budget, |_, _| {
            rows += 1;
            true
        })?;
        if step == Step::Done {
            break;
        }
    }
    u32::try_from(rows)
        .ok()
        .filter(|&n| n <= MAX_TREES)
        .ok_or(Error::corrupt("directory size", 0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    use crate::layout::{read_block, LOG_FIRST};

    fn kind_at(level: usize) -> Kind {
        if level == 0 {
            Kind::Leaf
        } else {
            Kind::Internal
        }
    }
    use crate::layout::SECTOR;
    use crate::sim::{Fate, Rng, SimClock, SimStorage, WriteFault};
    use std::collections::BTreeMap;

    type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
    type Model = BTreeMap<u32, (u8, Rows)>;
    type Sim<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;

    const FRAMES: usize = 256;

    #[derive(Clone, Debug)]
    enum O {
        Put(u32, Vec<u8>, Vec<u8>),
        Del(u32, Vec<u8>),
        New(u32, u8),
        Drop(u32),
    }

    #[derive(Clone, Debug)]
    struct T {
        tag: u8,
        ops: Vec<O>,
    }

    /// A store of `size` bytes with a log area of a quarter of it, at
    /// most 2 MiB: a ring of at most 1 MiB.
    fn options(size: u64) -> CreateOptions {
        CreateOptions {
            size,
            log_bytes: (size / 4).min(2 << 20),
            store_id: [7; 16],
            store_epoch: [8; 16],
            now_ms: 1_000,
        }
    }

    fn sim(seed: u64) -> SimStorage {
        SimStorage::new(0, 16 << 20, seed).unwrap()
    }

    fn run(e: &mut Sim<'_>, txns: &[T]) -> Result<GroupOutcome, Error> {
        let ops: Vec<Vec<Op<'_>>> = txns
            .iter()
            .map(|t| {
                t.ops
                    .iter()
                    .map(|o| match o {
                        O::Put(t, k, v) => Op::Put {
                            tree: *t,
                            key: k,
                            value: v,
                        },
                        O::Del(t, k) => Op::Delete { tree: *t, key: k },
                        O::New(t, kind) => Op::TreeNew {
                            tree: *t,
                            kind: *kind,
                        },
                        O::Drop(t) => Op::TreeDrop { tree: *t },
                    })
                    .collect()
            })
            .collect();
        let recs: Vec<TxnRecord<'_>> = txns
            .iter()
            .zip(&ops)
            .map(|(t, ops)| TxnRecord {
                op_id: [t.tag; 16],
                digest: [t.tag; 32],
                expires_ms: 0,
                result: &[],
                ops,
            })
            .collect();
        e.run_group(&recs)
    }

    /// Apply a transaction the engine committed to the model.
    fn apply(model: &mut Model, t: &T) {
        for o in &t.ops {
            match o {
                O::Put(t, k, v) => {
                    model.get_mut(t).unwrap().1.insert(k.clone(), v.clone());
                }
                O::Del(t, k) => {
                    model.get_mut(t).unwrap().1.remove(k);
                }
                O::New(t, kind) => {
                    assert!(model.insert(*t, (*kind, Rows::new())).is_none());
                }
                O::Drop(t) => {
                    model.remove(t).unwrap();
                }
            }
        }
    }

    fn rows(e: &Sim<'_>, tree: u32) -> Rows {
        let mut c = e.cursor(tree, Direction::Forward, Start::Edge).unwrap();
        let mut out = Rows::new();
        loop {
            let mut b = Budget { rows: 37, pages: 5 };
            let step = e
                .scan(&mut c, &mut b, |k, v| {
                    out.insert(k.to_vec(), v.to_vec());
                    true
                })
                .unwrap();
            if step == Step::Done {
                return out;
            }
        }
    }

    /// The engine's whole published state, as a model.
    fn dump(e: &Sim<'_>) -> Model {
        let mut model = Model::new();
        for (k, v) in rows(e, DIRECTORY) {
            let tree = u32::from_be_bytes(k.try_into().unwrap());
            let info = TreeInfo::decode(&v).unwrap();
            assert_eq!(e.tree_info(tree).unwrap(), Some(info));
            model.insert(tree, (info.kind, rows(e, tree)));
        }
        assert_eq!(e.tree_count() as usize, model.len());
        model
    }

    /// Every page reachable from a sealed root, each verified.
    fn walk(cache: &Cache<&SimStorage>, root: Root) -> Vec<u64> {
        let mut pages = Vec::new();
        if root.is_empty() {
            return pages;
        }
        let mut stack = vec![(root.ptr, usize::from(root.height) - 1)];
        while let Some((ptr, level)) = stack.pop() {
            assert_ne!(ptr.checksum, H128::ZERO);
            let block = cache.read(ptr, kind_at(level), |b| *b).unwrap();
            verify(&block, ptr, kind_at(level)).unwrap();
            let node = Node::decode(&block).unwrap();
            node.check().unwrap();
            assert_eq!(usize::from(node.level()), level);
            pages.push(ptr.address);
            if level > 0 {
                for i in 0..node.count() {
                    stack.push((node.child(i).unwrap(), level - 1));
                }
            }
        }
        pages
    }

    /// The structural oracle: every page verifies, the directory's
    /// counts are exact, and the live blocks are exactly the reachable
    /// ones (superblocks, log, free set, tree pages).
    fn check_structure(e: &Sim<'_>) {
        let cache = e.cache();
        let free = e.store().free();
        let mut reach = vec![false; free.blocks() as usize];
        let mut mark = |a: u64| {
            assert!(!reach[a as usize], "block {a} reached twice");
            reach[a as usize] = true;
        };
        for b in 0..free.grid_first() {
            mark(b);
        }
        for a in walk(cache, e.published().directory) {
            mark(a);
        }
        for (k, v) in rows(e, DIRECTORY) {
            let tree = u32::from_be_bytes(k.try_into().unwrap());
            let info = TreeInfo::decode(&v).unwrap();
            let pages = walk(cache, info.root);
            assert_eq!(pages.len() as u64, info.pages, "tree {tree} pages");
            let r = rows(e, tree);
            assert_eq!(r.len() as u64, info.rows, "tree {tree} rows");
            let bytes: usize = r.iter().map(|(k, v)| k.len() + v.len()).sum();
            assert_eq!(bytes as u64, info.bytes, "tree {tree} bytes");
            for a in pages {
                mark(a);
            }
        }
        let index = free.index();
        let mut block = [0u8; BLOCK];
        let h = read_block(*e.store().storage(), index, Kind::BitmapIndex, &mut block).unwrap();
        mark(index.address);
        for i in 0..usize::from(h.count) {
            mark(
                Pointer::decode(&block, Header::LEN + Pointer::LEN * i)
                    .unwrap()
                    .address,
            );
        }
        for b in 0..free.blocks() {
            assert_eq!(free.is_live(b), reach[b as usize], "block {b}");
        }
        assert_eq!(cache.unsealed(), 0);
    }

    fn key(rng: &mut Rng) -> Vec<u8> {
        let mut k = b"k".to_vec();
        for _ in 0..rng.below(4) {
            k.push(b'a' + rng.below(5) as u8);
        }
        k
    }

    fn value(rng: &mut Rng) -> Vec<u8> {
        let n = if rng.chance(50_000) {
            2000 + rng.below(1500)
        } else {
            rng.below(200)
        };
        let mut v = vec![0u8; n as usize];
        rng.fill(&mut v);
        v
    }

    /// A transaction valid against `view`, which it updates.
    fn random_txn(rng: &mut Rng, view: &mut Model, tag: u8) -> T {
        let mut ops = Vec::new();
        for _ in 0..1 + rng.below(6) {
            let tree = 16 + rng.below(4) as u32;
            let op = if !view.contains_key(&tree) {
                O::New(tree, tree as u8)
            } else {
                match rng.below(100) {
                    0..=69 => O::Put(tree, key(rng), value(rng)),
                    70..=96 => O::Del(tree, key(rng)),
                    _ => O::Drop(tree),
                }
            };
            ops.push(op);
            let t = T {
                tag,
                ops: vec![ops.last().unwrap().clone()],
            };
            apply(view, &t);
        }
        T { tag, ops }
    }

    fn random_group(rng: &mut Rng, model: &Model, tag: &mut u8) -> Vec<T> {
        let mut view = model.clone();
        (0..1 + rng.below(5))
            .map(|_| {
                *tag = tag.wrapping_add(1);
                random_txn(rng, &mut view, *tag)
            })
            .collect()
    }

    fn committed(o: &GroupOutcome) -> Vec<u64> {
        o.results()
            .iter()
            .map(|r| match r {
                TxnOutcome::Committed(s) => *s,
                TxnOutcome::Rejected(e) => panic!("rejected: {e}"),
            })
            .collect()
    }

    #[test]
    fn directory_entry_round_trip() {
        let info = TreeInfo {
            root: Root {
                ptr: Pointer {
                    address: 900,
                    checksum: H128::of(b"x"),
                },
                height: 3,
            },
            kind: 9,
            rows: 5,
            pages: 6,
            bytes: 7,
        };
        assert_eq!(TreeInfo::decode(&info.encode()), Ok(info));
        let mut bad = info.encode();
        bad[24] = 0;
        assert!(TreeInfo::decode(&bad).is_err());
        bad[24] = 9;
        assert!(TreeInfo::decode(&bad).is_err());
        assert!(TreeInfo::decode(&bad[..49]).is_err());
    }

    #[test]
    fn groups_commit_and_survive_reopen() {
        let s = sim(1);
        let clock = SimClock::new(5_000);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let txns = [
            T {
                tag: 1,
                ops: vec![O::New(16, 3), O::Put(16, b"a".to_vec(), b"1".to_vec())],
            },
            // A transaction that fails validation is rejected alone.
            T {
                tag: 2,
                ops: vec![O::Put(99, b"x".to_vec(), b"y".to_vec())],
            },
            T {
                tag: 3,
                ops: vec![
                    O::Put(16, b"b".to_vec(), b"2".to_vec()),
                    O::Del(16, b"a".to_vec()),
                ],
            },
        ];
        let o = run(&mut e, &txns).unwrap();
        assert_eq!(
            o.results(),
            &[
                TxnOutcome::Committed(1),
                TxnOutcome::Rejected(Error::Invalid("unknown tree")),
                TxnOutcome::Committed(2),
            ]
        );
        assert_eq!((o.groups, o.committed, e.commit_seq()), (1, 2, 2));
        assert_eq!(e.published().now_ms, 5_000);
        assert_eq!(
            e.get(16, b"b", |v| v.to_vec()).unwrap(),
            Some(b"2".to_vec())
        );
        assert_eq!(e.get(16, b"a", |v| v.to_vec()).unwrap(), None);
        assert_eq!(e.get(17, b"a", |_| ()), Err(Error::Invalid("unknown tree")));
        check_structure(&e);
        // Refusals of reserved and impossible operations.
        let bad = [
            vec![O::New(0, 1)],
            vec![O::New(7, 1)],
            vec![O::New(16, 1)],
            vec![O::Put(DIRECTORY, b"k".to_vec(), b"v".to_vec())],
            vec![O::Drop(17)],
            vec![O::Put(16, vec![0; KEY_MAX + 1], b"v".to_vec())],
            vec![O::Put(16, b"k".to_vec(), vec![0; INLINE_MAX])],
            vec![O::Drop(16), O::Put(16, b"k".to_vec(), b"v".to_vec())],
        ];
        for ops in bad {
            let o = run(&mut e, &[T { tag: 9, ops }]).unwrap();
            assert!(matches!(
                o.results()[0],
                TxnOutcome::Rejected(Error::Invalid(_))
            ));
            assert_eq!(o.groups, 0);
        }
        assert_eq!(e.commit_seq(), 2);
        // Drop and create in one transaction, then reopen.
        let o = run(
            &mut e,
            &[T {
                tag: 4,
                ops: vec![O::Drop(16), O::New(16, 5), O::New(CATALOG, 1)],
            }],
        )
        .unwrap();
        assert_eq!(committed(&o), vec![3]);
        drop(e);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(
            (report.entries_replayed, report.transactions_replayed),
            (2, 3)
        );
        assert!(!report.torn_tail);
        assert_eq!(e.commit_seq(), 3);
        assert_eq!(e.tree_count(), 2);
        assert_eq!(e.tree_info(16).unwrap().unwrap(), TreeInfo::empty(5));
        check_structure(&e);
        // The recovery checkpoint covers the log; a second open replays
        // nothing.
        assert_eq!(e.log_used(), 0);
        drop(e);
        let (_, report) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(report.entries_replayed, 0);
    }

    #[test]
    fn failed_engine_refuses_everything() {
        let s = sim(2);
        let clock = SimClock::new(0);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let t = [T {
            tag: 1,
            ops: vec![O::New(16, 0)],
        }];
        s.fail_next_sync().unwrap();
        assert!(matches!(run(&mut e, &t), Err(Error::Io(_))));
        assert!(e.failed());
        let writes = s.stats().unwrap().writes;
        assert_eq!(run(&mut e, &t).err(), Some(Error::Failed));
        assert_eq!(e.checkpoint(), Err(Error::Failed));
        assert_eq!(e.get(16, b"", |_| ()), Err(Error::Failed));
        // Not published either.
        assert_eq!(e.commit_seq(), 0);
        assert_eq!(s.stats().unwrap().writes, writes);
    }

    #[test]
    fn model_with_checkpoints_reopens_and_crashes() {
        let s = sim(3);
        let clock = SimClock::new(10);
        let mut rng = Rng::new(77);
        let mut model = Model::new();
        let mut tag = 0u8;
        let mut cache = Cache::small(&s, 140).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut seq = 0;
        let mut reopens = 0;
        for round in 0..150 {
            let txns = random_group(&mut rng, &model, &mut tag);
            let crash = round % 17 == 16;
            if crash {
                s.power_off_after(rng.below(4)).unwrap();
            }
            match run(&mut e, &txns) {
                Ok(o) => {
                    let seqs = committed(&o);
                    assert_eq!(
                        seqs,
                        (seq + 1..=seq + txns.len() as u64).collect::<Vec<_>>()
                    );
                    seq += txns.len() as u64;
                    txns.iter().for_each(|t| apply(&mut model, t));
                }
                Err(_) => assert!(crash),
            }
            clock.advance_ms(rng.below(50));
            if round % 5 == 4 && !e.failed() && e.checkpoint().is_err() {
                assert!(crash);
            }
            if crash || round % 23 == 22 {
                drop(e);
                assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
                if crash {
                    s.crash_random().unwrap();
                }
                cache = Cache::small(&s, 140).unwrap();
                let (opened, _) = Engine::open(&cache, &clock).unwrap();
                e = opened;
                reopens += 1;
                // An unacknowledged group may have survived whole.
                let got = e.commit_seq();
                if got > seq {
                    assert!(crash);
                    for t in &txns[..(got - seq) as usize] {
                        apply(&mut model, t);
                    }
                    seq = got;
                }
                assert_eq!(got, seq);
                check_structure(&e);
            }
            assert_eq!(dump(&e), model, "round {round}");
        }
        assert!(reopens >= 8);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        // The workload outgrew the small cache.
        assert!(s.stats().unwrap().writes > 100);
    }

    enum Act {
        Group(Vec<T>),
        Checkpoint,
    }

    fn row_key(k: u32) -> Vec<u8> {
        format!("k{k:04}").into_bytes()
    }

    fn puts(tree: u32, keys: impl Iterator<Item = u32>, len: usize, fill: u8) -> Vec<O> {
        keys.map(|k| O::Put(tree, row_key(k), vec![fill; len]))
            .collect()
    }

    /// One act of transactions of at most `per` ops each.
    fn group_of(ops: Vec<O>, per: usize, tag: &mut u8) -> Act {
        Act::Group(
            ops.chunks(per)
                .map(|c| {
                    *tag = tag.wrapping_add(1);
                    T {
                        tag: *tag,
                        ops: c.to_vec(),
                    }
                })
                .collect(),
        )
    }

    /// A workload that splits and merges pages, evicts dirty frames from
    /// a minimum cache, reuses blocks two checkpoints reclaimed, and
    /// wraps the log ring; groups close early on the cache guard.
    fn workload() -> Vec<Act> {
        let mut tag = 0;
        let mut acts = Vec::new();
        let mut first = vec![O::New(16, 1), O::New(17, 2)];
        // Two rows of 3,900 bytes per leaf.
        first.extend(puts(16, 0..70, 3900, 1));
        acts.push(group_of(first, 12, &mut tag));
        // Every leaf rewritten three times: more pages than frames.
        for round in 0..3u8 {
            acts.push(group_of(
                puts(16, (0..70).step_by(2), 3900, 2 + round),
                12,
                &mut tag,
            ));
        }
        acts.push(Act::Checkpoint);
        let mut ops: Vec<O> = (0..70)
            .filter(|k| k % 3 != 0)
            .map(|k| O::Del(16, row_key(k)))
            .collect();
        ops.extend(puts(16, 100..106, 900, 6));
        acts.push(group_of(ops, 16, &mut tag));
        acts.push(group_of(
            puts(17, std::iter::repeat_n(0, 60), 3900, 7),
            30,
            &mut tag,
        ));
        acts.push(Act::Checkpoint);
        acts.push(group_of(puts(16, 200..230, 3900, 8), 10, &mut tag));
        for (key, fill) in [(0, 9), (1, 10)] {
            acts.push(group_of(
                puts(17, std::iter::repeat_n(key, 60), 3900, fill),
                30,
                &mut tag,
            ));
        }
        acts
    }

    /// The model after every transaction of `acts`: log groups close at
    /// transaction boundaries, possibly inside one act.
    fn states_of(acts: &[Act]) -> Vec<(u64, Model)> {
        let mut states = vec![(0u64, Model::new())];
        for a in acts {
            if let Act::Group(g) = a {
                for t in g {
                    let (seq, mut m) = states.last().unwrap().clone();
                    apply(&mut m, t);
                    states.push((seq + 1, m));
                }
            }
        }
        states
    }

    const ENUM_FRAMES: usize = MIN_ENGINE_FRAMES;

    /// What one run of the workload did before its power went off.
    #[derive(Default)]
    struct Ran {
        acked: u64,
        completed: bool,
        /// The most writes one group made: evictions beside its entry.
        group_writes: u64,
        lsn: u64,
        ring: u64,
    }

    /// Run `acts` on a new store with the power off after `cut` more
    /// writes, syncs or extensions.
    fn run_acts(s: &SimStorage, clock: &SimClock, acts: &[Act], cut: u64) -> Ran {
        let cache = Cache::small(s, ENUM_FRAMES).unwrap();
        let mut e = Engine::create(&cache, clock, &options(8 << 20)).unwrap();
        s.power_off_after(cut).unwrap();
        let mut ran = Ran {
            ring: e.log_capacity(),
            ..Ran::default()
        };
        for a in acts {
            let writes = s.stats().unwrap().writes;
            let ok = match a {
                Act::Group(g) => run(&mut e, g).map(|o| {
                    ran.acked = *committed(&o).last().unwrap();
                    let n = s.stats().unwrap().writes - writes;
                    ran.group_writes = ran.group_writes.max(n);
                }),
                Act::Checkpoint => e.checkpoint(),
            };
            if ok.is_err() {
                assert!(e.failed());
                break;
            }
        }
        ran.completed = !e.failed();
        ran.lsn = e.next_lsn;
        drop(e);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        ran
    }

    fn crash(s: &SimStorage, fate: u64) {
        match fate {
            0 => s.crash_with(|_| Fate::Keep),
            1 => s.crash_with(|_| Fate::Drop),
            2 => s.crash_with(|_| Fate::Garbage),
            _ => s.crash_random(),
        }
        .unwrap();
    }

    /// Recover and hold the oracle: the state is the model at a
    /// transaction boundary at or after `acked`, the structure verifies,
    /// and nothing was rewritten between syncs.
    fn recovered(s: &SimStorage, clock: &SimClock, states: &[(u64, Model)], acked: u64, at: &str) {
        let cache = Cache::small(s, ENUM_FRAMES).unwrap();
        let (e, _) = Engine::open(&cache, clock).unwrap_or_else(|err| panic!("{at}: {err}"));
        let seq = e.commit_seq();
        assert!(seq >= acked, "{at}: {seq} < {acked}");
        let (_, want) = states
            .iter()
            .find(|(s, _)| *s == seq)
            .unwrap_or_else(|| panic!("{at}: {seq} is no transaction boundary"));
        assert_eq!(&dump(&e), want, "{at}");
        check_structure(&e);
        drop(e);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0, "{at}");
    }

    /// Crash the recovery from the state that `cut` and `fate` left at
    /// each of its first `RECOVERY_ALL` writes and syncs and every
    /// fourth after, under two fates, then recover again. Returns the
    /// recovery's operation count.
    fn recovery_cuts(acts: &[Act], states: &[(u64, Model)], cut: u64, fate: u64) -> u64 {
        let clock = SimClock::new(1);
        let mut rc = 0;
        loop {
            let mut done = false;
            for rfate in [2, 3] {
                let s = sim(cut * 8 + fate);
                let ran = run_acts(&s, &clock, acts, cut);
                crash(&s, fate);
                s.power_off_after(rc).unwrap();
                let cache = Cache::small(&s, ENUM_FRAMES).unwrap();
                let opened = Engine::open(&cache, &clock).is_ok();
                drop(cache);
                assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
                let at = format!("cut {cut} fate {fate} recovery cut {rc} fate {rfate}");
                if opened {
                    // Nothing is left unsynced; this restores the power.
                    s.crash_with(|_| Fate::Garbage).unwrap();
                    done = true;
                } else {
                    crash(&s, rfate);
                }
                recovered(&s, &clock, states, ran.acked, &at);
            }
            if done {
                return rc;
            }
            rc += if rc < RECOVERY_ALL { 1 } else { 4 };
        }
    }

    const RECOVERY_ALL: u64 = 24;

    /// The crash oracle (DESIGN.md §19) over a workload that splits,
    /// merges, evicts, reuses reclaimed blocks and wraps the ring: for
    /// every cut of the write and sync trace, through checkpoints, under
    /// each fate for every unsynced unit, and with each of up to `TORN`
    /// unsynced units alone torn (the others kept), every acknowledged
    /// commit survives, the state is the model at a transaction
    /// boundary at or after the last acknowledged one, and the structure
    /// verifies. From every `RECOVERY_EVERY`th cut, and the end,
    /// recovery itself is cut (`recovery_cuts`).
    #[test]
    fn crash_point_enumeration() {
        const TORN: usize = 2;
        const RECOVERY_EVERY: u64 = 75;
        let acts = workload();
        let states = states_of(&acts);
        let clock = SimClock::new(1);
        let mut cut = 0;
        let mut recovery_ops = 0;
        let full = loop {
            let mut ran = Ran::default();
            for fate in 0..4 {
                let s = sim(cut * 8 + fate);
                ran = run_acts(&s, &clock, &acts, cut);
                let mut units = Vec::new();
                s.each_unsynced(|u| units.push(u.unit)).unwrap();
                crash(&s, fate);
                let at = format!("cut {cut} fate {fate}");
                recovered(&s, &clock, &states, ran.acked, &at);
                if fate == 0 && !units.is_empty() {
                    let step = units.len().div_ceil(TORN);
                    for &torn in units.iter().step_by(step) {
                        let s = sim(cut * 8 + 4);
                        let r = run_acts(&s, &clock, &acts, cut);
                        s.crash_with(|u| {
                            if u.unit == torn {
                                Fate::Garbage
                            } else {
                                Fate::Keep
                            }
                        })
                        .unwrap();
                        let at = format!("cut {cut} torn unit {torn}");
                        recovered(&s, &clock, &states, r.acked, &at);
                    }
                }
            }
            if ran.completed || cut % RECOVERY_EVERY == RECOVERY_EVERY - 1 {
                recovery_ops = recovery_ops.max(recovery_cuts(&acts, &states, cut, 3));
            }
            if ran.completed {
                break ran;
            }
            cut += 1;
        };
        // The workload did what it is for.
        assert!(cut > 150, "{cut} cuts");
        assert!(full.lsn > full.ring, "the ring wrapped");
        assert!(full.group_writes > 2, "a group evicted dirty pages");
        assert!(recovery_ops > 4, "{recovery_ops} recovery operations");
    }

    fn big_groups(e: &mut Sim<'_>, n: u8, model: &mut Model) {
        for i in 0..n {
            let mut ops = vec![];
            if !model.contains_key(&16) {
                ops.push(O::New(16, 0));
            }
            ops.push(O::Put(16, vec![i], vec![i; 3000]));
            let t = T { tag: i, ops };
            let o = run(e, std::slice::from_ref(&t)).unwrap();
            assert_eq!(o.committed, 1);
            apply(model, &t);
        }
    }

    #[test]
    fn damaged_mid_log_entry_is_corrupt() {
        let s = sim(6);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut model = Model::new();
        big_groups(&mut e, 4, &mut model);
        let ring = e.log_capacity();
        drop(e);
        // The first entry, at LSN 0, is followed by durable ones. One
        // damaged copy is read from its twin.
        let a = LOG_FIRST * BLOCK64 + 1000;
        s.rot(a, 1).unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert_eq!((report.entries_replayed, report.torn_tail), (4, false));
        assert_eq!(dump(&e), model);
        drop(e);
        // The recovery checkpoint covers it; damage both copies of an
        // entry of a store that has not checkpointed past it.
        let s = sim(6);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        big_groups(&mut e, 4, &mut Model::new());
        drop(e);
        s.rot(a, 1).unwrap();
        s.rot(a + ring, 1).unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        assert!(matches!(
            Engine::open(&cache, &clock),
            Err(Error::Corrupt(c)) if c.what == "log entry damaged before the tail"
        ));
    }

    /// The last acknowledged group's entry with one copy rotted, lost
    /// or misdirected is recovered from the other (DESIGN.md §7), not
    /// taken for a torn tail.
    #[test]
    fn one_bad_copy_of_the_last_entry_is_recovered() {
        for fault in 0..8 {
            let s = sim(28);
            let clock = SimClock::new(1);
            let cache = Cache::small(&s, FRAMES).unwrap();
            let size = 4 << 20;
            let mut e = Engine::create(&cache, &clock, &options(size)).unwrap();
            let mut model = Model::new();
            big_groups(&mut e, 3, &mut model);
            let ring = e.log_capacity();
            let last = e.next_lsn;
            let a = LOG_FIRST * BLOCK64 + last % ring;
            // The group's first write is copy A's: nothing is evicted. A
            // misdirected one lands on an unused block, over the first
            // live entry's copy A or the second's copy B, both still to
            // be replayed, or on its own position in copy B.
            let log = LOG_FIRST * BLOCK64;
            let misdirect = match fault {
                3 => Some(size - BLOCK64),
                5 => Some(log),
                6 => Some(log + ring + SECTOR64),
                7 => Some(a + ring),
                _ => None,
            };
            if fault == 2 {
                s.fail_next_write(WriteFault::Lost).unwrap();
            }
            if let Some(at) = misdirect {
                s.fail_next_write(WriteFault::Misdirect(at)).unwrap();
            }
            let t = T {
                tag: 9,
                ops: vec![O::Put(16, b"last".to_vec(), vec![9; 3000])],
            };
            assert_eq!(
                committed(&run(&mut e, std::slice::from_ref(&t)).unwrap()),
                vec![4]
            );
            apply(&mut model, &t);
            drop(e);
            match fault {
                0 => s.rot(a + 100, 1).unwrap(),
                1 => s.rot(a + ring + 3000, 1).unwrap(),
                4 => s.fail_reads(a, SECTOR).unwrap(),
                _ => {}
            }
            if matches!(fault, 2 | 3 | 5..=7) {
                let mut head = [0u8; SECTOR];
                s.read_at(&mut head, a).unwrap();
                assert_ne!(EntryHeader::parse(&head).map(|h| h.lsn), Some(last));
            }
            let cache = Cache::small(&s, FRAMES).unwrap();
            let (e, report) = Engine::open(&cache, &clock).unwrap();
            assert!(!report.torn_tail, "fault {fault}");
            assert_eq!(e.commit_seq(), 4, "fault {fault}");
            assert_eq!(dump(&e), model, "fault {fault}");
            check_structure(&e);
        }
    }

    /// A full ring ends the log without reading the next position,
    /// which is the oldest live entry's: one unreadable copy of it is
    /// read from its twin once, when its turn comes.
    #[test]
    fn a_full_ring_with_an_unreadable_copy_opens() {
        let s = SimStorage::new(0, 64 << 20, 31).unwrap();
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let opts = CreateOptions {
            log_bytes: 1 << 20,
            ..options(64 << 20)
        };
        let mut e = Engine::create(&cache, &clock, &opts).unwrap();
        let mut model = Model::new();
        big_groups(&mut e, 128, &mut model);
        assert_eq!(e.log_used(), e.log_capacity());
        drop(e);
        s.fail_reads(LOG_FIRST * BLOCK64, SECTOR).unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert_eq!((report.entries_replayed, report.torn_tail), (128, false));
        assert_eq!(dump(&e), model);
    }

    /// The probe past the tail takes a sector one copy cannot read, and
    /// the other reads cleanly without an entry, as no successor; one
    /// neither copy can read refuses the open.
    #[test]
    fn an_unreadable_copy_in_probed_space_opens() {
        for both in [false, true] {
            let s = sim(33);
            let clock = SimClock::new(1);
            let cache = Cache::small(&s, FRAMES).unwrap();
            let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
            let mut model = Model::new();
            big_groups(&mut e, 3, &mut model);
            let ring = e.log_capacity();
            let p = LOG_FIRST * BLOCK64 + (e.next_lsn + 2 * SECTOR64) % ring;
            drop(e);
            s.fail_reads(p, SECTOR).unwrap();
            if both {
                s.fail_reads(p + ring, SECTOR).unwrap();
            }
            let cache = Cache::small(&s, FRAMES).unwrap();
            match Engine::open(&cache, &clock) {
                Ok((e, report)) => {
                    assert!(!both);
                    assert!(!report.torn_tail);
                    assert_eq!(dump(&e), model);
                }
                Err(err) => {
                    assert!(both, "{err}");
                    assert!(matches!(err, Error::Io(io) if io.op == IoOp::Read));
                }
            }
        }
    }

    /// A torn entry X, then a shorter Y committed at its position with
    /// one copy lost or damaged: Y is read from its other copy, and X's
    /// remains never verify against it.
    #[test]
    fn a_shorter_entry_over_a_torn_one_survives_a_bad_copy() {
        for rot in [false, true] {
            let s = sim(32);
            let clock = SimClock::new(1);
            let cache = Cache::small(&s, FRAMES).unwrap();
            let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
            let mut model = Model::new();
            big_groups(&mut e, 2, &mut model);
            let ring = e.log_capacity();
            let a = LOG_FIRST * BLOCK64 + e.next_lsn % ring;
            // X reaches both copies; its sync never happens.
            s.power_off_after(2).unwrap();
            let x = T {
                tag: 8,
                ops: vec![O::Put(16, b"x".to_vec(), vec![8; 3000])],
            };
            assert!(run(&mut e, &[x]).is_err());
            drop(e);
            let (ua, ub) = (a / 512, (a + ring) / 512);
            s.crash_with(|u| {
                if u.unit == ua || u.unit == ub {
                    Fate::Keep
                } else {
                    Fate::Drop
                }
            })
            .unwrap();
            let cache = Cache::small(&s, FRAMES).unwrap();
            let (mut e, report) = Engine::open(&cache, &clock).unwrap();
            assert!(report.torn_tail);
            assert_eq!(e.commit_seq(), 2);
            let y = T {
                tag: 9,
                ops: vec![O::Put(16, b"y".to_vec(), vec![9; 100])],
            };
            if !rot {
                s.fail_next_write(WriteFault::Lost).unwrap();
            }
            assert_eq!(
                committed(&run(&mut e, std::slice::from_ref(&y)).unwrap()),
                vec![3]
            );
            apply(&mut model, &y);
            drop(e);
            if rot {
                s.rot(a + 100, 1).unwrap();
            }
            let cache = Cache::small(&s, FRAMES).unwrap();
            let (e, report) =
                Engine::open(&cache, &clock).unwrap_or_else(|err| panic!("rot {rot}: {err}"));
            assert!(!report.torn_tail);
            assert_eq!(e.commit_seq(), 3);
            assert_eq!(dump(&e), model);
        }
    }

    /// Both copies of the last acknowledged entry damaged is the
    /// residual DESIGN.md §7 states: it reads as a torn tail.
    #[test]
    fn both_bad_copies_of_the_last_entry_read_as_a_torn_tail() {
        let s = sim(29);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut model = Model::new();
        big_groups(&mut e, 3, &mut model);
        let before = model.clone();
        let ring = e.log_capacity();
        let a = LOG_FIRST * BLOCK64 + e.next_lsn % ring;
        big_groups(&mut e, 1, &mut model);
        drop(e);
        s.rot(a + 100, 1).unwrap();
        s.rot(a + ring + 100, 1).unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert!(report.torn_tail);
        assert_eq!(e.commit_seq(), 3);
        assert_eq!(dump(&e), before);
    }

    /// Two copies that both verify at one position but differ are
    /// damage.
    #[test]
    fn verified_copies_that_differ_are_corrupt() {
        let s = sim(30);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        big_groups(&mut e, 2, &mut Model::new());
        let ring = e.log_capacity();
        let a = LOG_FIRST * BLOCK64 + e.next_lsn % ring;
        let seal = Seal {
            lsn: e.next_lsn,
            prev: e.chain,
            store_epoch: e.superblock().store_epoch,
            first_seq: e.commit_seq() + 1,
            now_ms: e.published().now_ms,
        };
        for (copy, tree) in [(a, 20), (a + ring, 21)] {
            let ops = [Op::TreeNew { tree, kind: 0 }];
            let mut g = GroupBuf::new().unwrap();
            g.encode(&TxnRecord {
                op_id: [0; 16],
                digest: [0; 32],
                expires_ms: 0,
                result: &[],
                ops: &ops,
            })
            .unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            s.write_at(entry, copy).unwrap();
        }
        s.sync().unwrap();
        drop(e);
        let cache = Cache::small(&s, FRAMES).unwrap();
        assert!(matches!(
            Engine::open(&cache, &clock),
            Err(Error::Corrupt(c)) if c.what == "log copies disagree"
        ));
    }

    #[test]
    fn torn_tail_is_dropped_and_logging_resumes() {
        let s = sim(7);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut model = Model::new();
        big_groups(&mut e, 3, &mut model);
        let before = model.clone();
        let tail = e.next_lsn;
        // The fourth group's entry is written, its sync never happens.
        s.power_off_after(1).unwrap();
        let t = T {
            tag: 9,
            ops: vec![O::Put(16, b"lost".to_vec(), vec![1; 3000])],
        };
        assert!(run(&mut e, &[t]).is_err());
        drop(e);
        // Keep the header's unit, lose the rest: a torn entry.
        let header_unit = (LOG_FIRST * BLOCK64 + tail) / 512;
        s.crash_with(|u| {
            if u.unit == header_unit {
                Fate::Keep
            } else {
                Fate::Drop
            }
        })
        .unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        let (mut e, report) = Engine::open(&cache, &clock).unwrap();
        assert!(report.torn_tail);
        assert_eq!(report.entries_replayed, 3);
        assert_eq!(dump(&e), before);
        check_structure(&e);
        // Logging continues over the torn entry's sectors.
        big_groups(&mut e, 2, &mut model);
        drop(e);
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert!(!report.torn_tail);
        assert_eq!(report.entries_replayed, 2);
        assert_eq!(dump(&e), model);
        assert_eq!(e.commit_seq(), 5);
    }

    /// A failed sync, then a restart that reads the page cache's view
    /// of the doomed log entry, then a crash that loses it: the
    /// recovery checkpoint holds what replay derived from it before
    /// anything is acknowledged on top, so nothing acknowledged is lost
    /// and nothing recovery accepted turns corrupt.
    #[test]
    fn fsyncgate_recovery_checkpoint_covers_what_recovery_read() {
        for doomed_fate in [Fate::Drop, Fate::Garbage, Fate::Keep] {
            let s = sim(8);
            let clock = SimClock::new(1);
            let cache = Cache::small(&s, FRAMES).unwrap();
            let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
            let mut model = Model::new();
            big_groups(&mut e, 2, &mut model);
            e.checkpoint().unwrap();
            let t = T {
                tag: 3,
                ops: vec![O::Put(16, b"doomed".to_vec(), vec![3; 3000])],
            };
            s.fail_next_sync().unwrap();
            assert!(run(&mut e, std::slice::from_ref(&t)).is_err());
            drop(e);
            assert!(s.stats().unwrap().doomed_units > 0);
            // Restart without a crash: the doomed entry reads back whole.
            let cache = Cache::small(&s, FRAMES).unwrap();
            let (mut e, report) = Engine::open(&cache, &clock).unwrap();
            assert_eq!(report.entries_replayed, 1);
            assert!(report.bytes_rewritten > 0);
            apply(&mut model, &t);
            assert_eq!(dump(&e), model);
            // Acknowledged on top of what recovery read.
            let t2 = T {
                tag: 4,
                ops: vec![O::Put(16, b"acked".to_vec(), vec![4; 100])],
            };
            run(&mut e, std::slice::from_ref(&t2)).unwrap();
            apply(&mut model, &t2);
            drop(e);
            s.crash_with(|u| if u.doomed { doomed_fate } else { Fate::Keep })
                .unwrap();
            let cache = Cache::small(&s, FRAMES).unwrap();
            let (e, _) = Engine::open(&cache, &clock).unwrap();
            assert_eq!(dump(&e), model, "{doomed_fate:?}");
            check_structure(&e);
        }
    }

    #[test]
    fn store_clock_never_goes_back() {
        let s = sim(9);
        let clock = SimClock::new(50_000);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut o = options(4 << 20);
        o.now_ms = 60_000;
        let mut e = Engine::create(&cache, &clock, &o).unwrap();
        let t = |tag, ops| T { tag, ops };
        run(&mut e, &[t(1, vec![O::New(16, 0)])]).unwrap();
        // The superblock's floor holds against a wall clock behind it.
        assert_eq!(e.published().now_ms, 60_000);
        assert_eq!(e.clock_gap_ms(), 10_000);
        clock.set_wall_ms(70_000);
        run(&mut e, &[t(2, vec![O::Put(16, b"a".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        clock.set_wall_ms(65_000);
        run(&mut e, &[t(3, vec![O::Put(16, b"b".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        drop(e);
        // Replay restores the floor from the log.
        let (mut e, _) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        assert_eq!(e.superblock().now_ms, 70_000);
        clock.set_wall_ms(80_000);
        run(&mut e, &[t(4, vec![O::Put(16, b"c".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 80_000);
        assert_eq!(e.clock_gap_ms(), 0);
    }

    #[test]
    fn full_log_refuses_before_applying() {
        let s = sim(10);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(8 << 20)).unwrap();
        run(
            &mut e,
            &[T {
                tag: 0,
                ops: vec![O::New(16, 0)],
            }],
        )
        .unwrap();
        // Each entry is exactly one sector.
        let t = T {
            tag: 1,
            ops: vec![O::Put(16, b"k".to_vec(), vec![5; 3900])],
        };
        let mut n = 0;
        let refused = loop {
            assert!(n < 300);
            let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
            match o.results()[0] {
                TxnOutcome::Committed(_) => n += 1,
                TxnOutcome::Rejected(err) => break err,
            }
            if e.log_used() * 4 >= e.log_capacity() {
                assert!(e.needs_checkpoint());
            }
        };
        assert_eq!(refused, Error::Busy("log full"));
        assert_eq!(e.log_used(), e.log_capacity());
        let seq = e.commit_seq();
        let writes = s.stats().unwrap().writes;
        let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
        assert_eq!(
            o.results()[0],
            TxnOutcome::Rejected(Error::Busy("log full"))
        );
        assert_eq!((e.commit_seq(), s.stats().unwrap().writes), (seq, writes));
        e.checkpoint().unwrap();
        assert_eq!(e.log_used(), 0);
        let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
        assert_eq!(committed(&o), vec![seq + 1]);
        // The ring wrapped: recovery reads across its end.
        drop(e);
        let (e, report) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(report.entries_replayed, 1);
        assert_eq!(e.get(16, b"k", <[u8]>::len).unwrap(), Some(3900));
        check_structure(&e);
    }

    #[test]
    fn dropping_a_tall_tree_releases_every_page() {
        let s = sim(11);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(8 << 20)).unwrap();
        run(
            &mut e,
            &[T {
                tag: 0,
                ops: vec![O::New(16, 0), O::New(17, 0)],
            }],
        )
        .unwrap();
        let used = e.store().free().used();
        for g in 0..12u32 {
            let txns: Vec<T> = (0..4u32)
                .map(|t| T {
                    tag: 1,
                    ops: (0..5u32)
                        .map(|i| {
                            O::Put(
                                16,
                                (g * 100 + t * 10 + i).to_be_bytes().to_vec(),
                                vec![1; 900],
                            )
                        })
                        .collect(),
                })
                .collect();
            run(&mut e, &txns).unwrap();
        }
        let info = e.tree_info(16).unwrap().unwrap();
        assert!(info.root.height >= 2 && info.pages > 20, "{info:?}");
        assert_eq!(info.rows, 240);
        check_structure(&e);
        // Drop it in the same group that writes another tree.
        let o = run(
            &mut e,
            &[
                T {
                    tag: 2,
                    ops: vec![O::Put(17, b"x".to_vec(), b"y".to_vec())],
                },
                T {
                    tag: 3,
                    ops: vec![O::Drop(16)],
                },
            ],
        )
        .unwrap();
        assert_eq!(committed(&o).len(), 2);
        assert_eq!(e.tree_info(16).unwrap(), None);
        e.checkpoint().unwrap();
        check_structure(&e);
        // One leaf for tree 17 and the directory's root.
        assert_eq!(e.store().free().used(), used + 1);
    }

    #[test]
    fn request_paths_do_not_allocate() {
        let s = sim(12);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let (mut e, _) = Engine::open(&cache, &clock).unwrap();
        let mut rng = Rng::new(3);
        let mut model = Model::new();
        let mut tag = 0;
        let groups: Vec<Vec<T>> = (0..20)
            .map(|_| {
                let g = random_group(&mut rng, &model, &mut tag);
                g.iter().for_each(|t| apply(&mut model, t));
                g
            })
            .collect();
        // Build the records outside the limited scope.
        let ops: Vec<Vec<Vec<Op<'_>>>> = groups
            .iter()
            .map(|g| {
                g.iter()
                    .map(|t| {
                        t.ops
                            .iter()
                            .map(|o| match o {
                                O::Put(t, k, v) => Op::Put {
                                    tree: *t,
                                    key: k,
                                    value: v,
                                },
                                O::Del(t, k) => Op::Delete { tree: *t, key: k },
                                O::New(t, kind) => Op::TreeNew {
                                    tree: *t,
                                    kind: *kind,
                                },
                                O::Drop(t) => Op::TreeDrop { tree: *t },
                            })
                            .collect()
                    })
                    .collect()
            })
            .collect();
        let recs: Vec<Vec<TxnRecord<'_>>> = ops
            .iter()
            .map(|g| {
                g.iter()
                    .map(|ops| TxnRecord {
                        op_id: [1; 16],
                        digest: [2; 32],
                        expires_ms: 0,
                        result: b"ok",
                        ops,
                    })
                    .collect()
            })
            .collect();
        td_alloc::with_reservation_limit(0, || {
            for (i, g) in recs.iter().enumerate() {
                let o = e.run_group(g).unwrap();
                assert_eq!(o.committed as usize, g.len());
                e.get(16, b"ka", <[u8]>::len).ok();
                if let Ok(mut c) = e.cursor(17, Direction::Reverse, Start::Edge) {
                    let mut b = Budget { rows: 10, pages: 4 };
                    e.scan(&mut c, &mut b, |_, _| true).unwrap();
                }
                if i % 6 == 5 {
                    e.checkpoint().unwrap();
                }
                let _ = e.needs_checkpoint();
            }
        });
        assert_eq!(dump(&e), model);
    }

    #[test]
    fn open_steps_through_allocation_refusal() {
        let s = sim(13);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        run(
            &mut e,
            &[T {
                tag: 0,
                ops: vec![O::New(16, 0)],
            }],
        )
        .unwrap();
        drop(e);
        let mut limit = 0;
        loop {
            match td_alloc::with_reservation_limit(limit, || Engine::open(&cache, &clock)) {
                Ok(_) => break,
                Err(err) => assert_eq!(err, Error::Alloc, "limit {limit}"),
            }
            limit += 1;
        }
        assert!(limit > 0);
    }

    /// A transaction that would pin more than half the cache aborts
    /// alone: the group is discarded and its other members applied
    /// again, so they still commit, with dense sequences.
    #[test]
    fn oversized_transaction_aborts_alone() {
        let s = sim(14);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, MIN_ENGINE_FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(8 << 20)).unwrap();
        let small = |tag: u8, k: &[u8]| T {
            tag,
            ops: vec![O::Put(16, k.to_vec(), vec![tag; 50])],
        };
        run(
            &mut e,
            &[T {
                tag: 0,
                ops: vec![O::New(16, 0)],
            }],
        )
        .unwrap();
        let huge = T {
            tag: 2,
            ops: (0..600u32)
                .map(|i| O::Put(16, i.to_be_bytes().to_vec(), vec![2; 900]))
                .collect(),
        };
        let o = run(&mut e, &[small(1, b"a"), huge, small(3, b"c")]).unwrap();
        assert_eq!(
            o.results(),
            &[
                TxnOutcome::Committed(2),
                TxnOutcome::Rejected(Error::Busy("transaction exceeds the cache")),
                TxnOutcome::Committed(3),
            ]
        );
        assert!(!e.failed());
        let mut model = Model::new();
        model.insert(16, (0, Rows::new()));
        apply(&mut model, &small(1, b"a"));
        apply(&mut model, &small(3, b"c"));
        assert_eq!(dump(&e), model);
        check_structure(&e);
        drop(e);
        let (e, _) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Put rows of 1,900 bytes into `tree` from key `from` until a put
    /// is refused for space, checkpointing whenever space or the log
    /// waits on one; returns the next key.
    fn fill(e: &mut Sim<'_>, model: &mut Model, tree: u32, from: u32) -> u32 {
        let mut k = from;
        loop {
            assert!(k < from + 20_000, "the store never filled");
            let t = T {
                tag: 1,
                ops: vec![O::Put(tree, row_key(k), vec![3; 1900])],
            };
            let o = run(e, std::slice::from_ref(&t)).unwrap();
            match o.results()[0] {
                TxnOutcome::Committed(_) => {
                    apply(model, &t);
                    k += 1;
                }
                TxnOutcome::Rejected(Error::Busy("space awaits a checkpoint")) => {
                    e.checkpoint().unwrap()
                }
                TxnOutcome::Rejected(Error::Space) => return k,
                TxnOutcome::Rejected(err) => panic!("{err}"),
            }
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
    }

    fn new_tree(e: &mut Sim<'_>, model: &mut Model, tree: u32) {
        let t = T {
            tag: 0,
            ops: vec![O::New(tree, 0)],
        };
        assert_eq!(
            committed(&run(e, std::slice::from_ref(&t)).unwrap()).len(),
            1
        );
        apply(model, &t);
    }

    /// Tree creations owe directory updates at sealing; on a full store
    /// they are refused like any other operation, and no transaction a
    /// client sends can make sealing fail.
    #[test]
    fn tree_creation_on_a_full_store_is_refused_not_fatal() {
        let s = sim(20);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut model = Model::new();
        new_tree(&mut e, &mut model, 16);
        fill(&mut e, &mut model, 16, 0);
        for n in [3u32, 4000] {
            let t = T {
                tag: 2,
                ops: (0..n).map(|i| O::New(100 + i, 0)).collect(),
            };
            let o = run(&mut e, &[t]).unwrap();
            assert!(
                matches!(o.results()[0], TxnOutcome::Rejected(Error::Space)),
                "{:?}",
                o.results()
            );
            assert!(!e.failed());
        }
        e.checkpoint().unwrap();
        assert_eq!(dump(&e), model);
        check_structure(&e);
        // Many creations commit where their worst case fits.
        let s = SimStorage::new(0, 48 << 20, 21).unwrap();
        let cache = Cache::small(&s, MIN_ENGINE_FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(48 << 20)).unwrap();
        let t = T {
            tag: 2,
            ops: (0..300).map(|i| O::New(100 + i, 0)).collect(),
        };
        assert_eq!(committed(&run(&mut e, &[t]).unwrap()).len(), 1);
        assert_eq!(e.tree_count(), 300);
        check_structure(&e);
    }

    /// A transaction refused before it changed anything leaves its
    /// group alone; one refused part way discards and applies the
    /// group's others again.
    #[test]
    fn refusal_before_any_change_does_not_discard() {
        let s = sim(22);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
        let mut model = Model::new();
        for tree in 16..19 {
            new_tree(&mut e, &mut model, tree);
        }
        e.checkpoint().unwrap();
        // Each op needs release room for the directory updates its
        // group owes: 50 runs with one changed tree, 74 with two, 98
        // with three. Room for one: the second tree is refused at once.
        let pending = e.store().free().pending_releases();
        e.store.free_mut().cap_release_queue(pending + 60);
        let put = |tag, tree: u32| T {
            tag,
            ops: vec![O::Put(tree, vec![tag], vec![tag; 10])],
        };
        let o = run(&mut e, &[put(1, 16), put(2, 17), put(3, 16)]).unwrap();
        let full = TxnOutcome::Rejected(Error::Busy("release queue full"));
        assert_eq!(o.results(), &[TxnOutcome::Committed(4), full, full]);
        assert_eq!(e.discards, 0);
        apply(&mut model, &put(1, 16));
        // Room for two: the third is refused part way through `both`.
        let pending = e.store().free().pending_releases();
        e.store.free_mut().cap_release_queue(pending + 90);
        let both = T {
            tag: 4,
            ops: vec![O::Put(17, vec![4], vec![4]), O::Put(18, vec![4], vec![4])],
        };
        let o = run(&mut e, &[put(5, 16), both]).unwrap();
        assert_eq!(o.results(), &[TxnOutcome::Committed(5), full]);
        assert_eq!(e.discards, 1);
        apply(&mut model, &put(5, 16));
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// A dropped tree's pages go to the bulk release, so a tree with
    /// more pages than the release queue has room for is dropped, and a
    /// discarded group gives them back.
    #[test]
    fn a_tree_larger_than_the_release_queue_is_dropped() {
        let s = sim(23);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(8 << 20)).unwrap();
        let mut model = Model::new();
        new_tree(&mut e, &mut model, 16);
        new_tree(&mut e, &mut model, 17);
        e.checkpoint().unwrap();
        let used = e.store().free().used();
        let build = |e: &mut Sim<'_>, model: &mut Model, tree: u32, n: u32| {
            for chunk in (0..n).collect::<Vec<_>>().chunks(20) {
                let t = T {
                    tag: 1,
                    ops: puts(tree, chunk.iter().copied(), 1900, 1),
                };
                assert_eq!(
                    committed(&run(e, std::slice::from_ref(&t)).unwrap()).len(),
                    1
                );
                apply(model, &t);
                if e.needs_checkpoint() {
                    e.checkpoint().unwrap();
                }
            }
            e.checkpoint().unwrap();
        };
        build(&mut e, &mut model, 16, 400);
        let pages = e.tree_info(16).unwrap().unwrap().pages;
        assert!(pages > 100, "{pages}");
        let pending = e.store().free().pending_releases();
        e.store.free_mut().cap_release_queue(pending + 60);
        let drop16 = T {
            tag: 2,
            ops: vec![O::Drop(16)],
        };
        assert_eq!(
            committed(&run(&mut e, std::slice::from_ref(&drop16)).unwrap()).len(),
            1
        );
        apply(&mut model, &drop16);
        assert_eq!(e.store().free().bulk_pending(), pages);
        e.checkpoint().unwrap();
        assert_eq!(e.store().free().bulk_pending(), 0);
        assert_eq!(e.store().free().used(), used);
        check_structure(&e);
        // In a group discarded after it, the drop is undone and redone.
        e.store.free_mut().cap_release_queue(RELEASE_RUNS);
        new_tree(&mut e, &mut model, 18);
        build(&mut e, &mut model, 18, 120);
        let pages = e.tree_info(18).unwrap().unwrap().pages;
        let huge = T {
            tag: 3,
            ops: puts(17, 0..600, 900, 3),
        };
        let drop18 = T {
            tag: 4,
            ops: vec![O::Drop(18)],
        };
        let o = run(&mut e, &[drop18.clone(), huge]).unwrap();
        assert!(matches!(o.results()[0], TxnOutcome::Committed(_)));
        assert_eq!(
            o.results()[1],
            TxnOutcome::Rejected(Error::Busy("transaction exceeds the cache"))
        );
        assert_eq!(e.discards, 1);
        apply(&mut model, &drop18);
        assert_eq!(e.store().free().bulk_pending(), pages);
        assert_eq!(dump(&e), model);
        check_structure(&e);
        drop(e);
        let (e, _) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Sealing seals the directory between its updates when they pin a
    /// quarter of the cache; later updates copy what it sealed.
    #[test]
    fn many_changed_trees_seal_the_directory_in_batches() {
        let s = sim(24);
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        let mut e = Engine::create(&cache, &clock, &options(8 << 20)).unwrap();
        e.dir_seal_pins = 2;
        let mut model = Model::new();
        let mut ops: Vec<O> = (16..40).map(|t| O::New(t, 1)).collect();
        ops.extend((16..40).map(|t| O::Put(t, b"k".to_vec(), vec![t as u8; 3000])));
        let t = T { tag: 1, ops };
        assert_eq!(
            committed(&run(&mut e, std::slice::from_ref(&t)).unwrap()).len(),
            1
        );
        apply(&mut model, &t);
        let again: Vec<T> = (0..3u32)
            .map(|i| T {
                tag: 2,
                ops: (16 + 8 * i..24 + 8 * i)
                    .map(|t| O::Put(t, b"j".to_vec(), vec![2; 3000]))
                    .collect(),
            })
            .collect();
        assert_eq!(committed(&run(&mut e, &again).unwrap()).len(), 3);
        again.iter().for_each(|t| apply(&mut model, t));
        assert_eq!(dump(&e), model);
        check_structure(&e);
        e.checkpoint().unwrap();
        check_structure(&e);
        drop(e);
        let (e, _) = Engine::open(&cache, &clock).unwrap();
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Two transactions of exactly 4 MiB make an entry of the largest
    /// size; damage inside it, before acknowledged entries, is found by
    /// the probe, which reaches the entry after it.
    #[test]
    fn damaged_maximum_entry_is_corrupt() {
        let s = SimStorage::new(0, 72 << 20, 25).unwrap();
        let clock = SimClock::new(1);
        let cache = Cache::small(&s, FRAMES).unwrap();
        // A ring of 9 MiB: the largest entry and a few more.
        let opts = CreateOptions {
            log_bytes: 18 << 20,
            ..options(72 << 20)
        };
        let mut e = Engine::create(&cache, &clock, &opts).unwrap();
        let mut model = Model::new();
        new_tree(&mut e, &mut model, 16);
        let value = vec![5u8; 3988];
        let ops: Vec<Op<'_>> = (0..1048)
            .map(|_| Op::Put {
                tree: 16,
                key: b"k",
                value: &value,
            })
            .collect();
        let result = vec![0u8; 2242];
        let txn = TxnRecord {
            op_id: [0; 16],
            digest: [0; 32],
            expires_ms: 0,
            result: &result,
            ops: &ops,
        };
        assert_eq!(txn.encoded_len(), Some(MAX_TXN_PAYLOAD));
        let big = e.next_lsn;
        let o = e.run_group(&[txn, txn]).unwrap();
        assert_eq!((o.groups, o.committed), (1, 2));
        assert_eq!(e.next_lsn - big, crate::log::MAX_ENTRY as u64);
        big_groups(&mut e, 3, &mut model);
        let ring = e.log_capacity();
        drop(e);
        let a = LOG_FIRST * BLOCK64 + big + (5 << 20);
        s.rot(a, 1).unwrap();
        s.rot(a + ring, 1).unwrap();
        let cache = Cache::small(&s, FRAMES).unwrap();
        assert!(matches!(
            Engine::open(&cache, &clock),
            Err(Error::Corrupt(c)) if c.what == "log entry damaged before the tail"
        ));
    }

    /// An entry that verifies at its own position but does not chain is
    /// damage, not a torn tail.
    #[test]
    fn verified_entry_out_of_sequence_is_corrupt() {
        for broken in 0..3 {
            let s = sim(26);
            let clock = SimClock::new(1);
            let cache = Cache::small(&s, FRAMES).unwrap();
            let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
            let mut model = Model::new();
            big_groups(&mut e, 2, &mut model);
            let ops = [Op::TreeNew { tree: 20, kind: 0 }];
            let txn = TxnRecord {
                op_id: [0; 16],
                digest: [0; 32],
                expires_ms: 0,
                result: &[],
                ops: &ops,
            };
            let mut seal = Seal {
                lsn: e.next_lsn,
                prev: e.chain,
                store_epoch: e.superblock().store_epoch,
                first_seq: e.commit_seq() + 1,
                now_ms: e.published().now_ms,
            };
            match broken {
                0 => seal.prev = H128::ZERO,
                1 => seal.first_seq += 1,
                _ => seal.now_ms -= 1,
            }
            let mut g = GroupBuf::new().unwrap();
            g.encode(&txn).unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            e.ring.write(e.store().storage(), seal.lsn, entry).unwrap();
            s.sync().unwrap();
            drop(e);
            let cache = Cache::small(&s, FRAMES).unwrap();
            assert!(matches!(
                Engine::open(&cache, &clock),
                Err(Error::Corrupt(c)) if c.what == "log entry out of sequence"
            ));
        }
    }

    /// A checkpoint's superblock pair whose sync failed, read back from
    /// the page cache by a restart: recovery makes it durable before
    /// writing anything it depends on, so a crash at any point of that
    /// recovery, losing the doomed copies, still recovers every
    /// acknowledged commit.
    #[test]
    fn doomed_superblock_pair_is_made_durable_first() {
        let clock = SimClock::new(1);
        let mut rc = 0;
        loop {
            let mut done = false;
            for garbage in [true, false] {
                let s = sim(27);
                let cache = Cache::small(&s, FRAMES).unwrap();
                let mut e = Engine::create(&cache, &clock, &options(4 << 20)).unwrap();
                let mut model = Model::new();
                // Pair A then holds checkpoint 2, pair B checkpoint 3.
                for round in 0..3u8 {
                    big_groups(&mut e, 4 + round, &mut model);
                    e.checkpoint().unwrap();
                }
                big_groups(&mut e, 3, &mut model);
                // Checkpoint 4's pages sync; its pair's sync fails.
                s.fail_sync_after(1).unwrap();
                assert!(e.checkpoint().is_err());
                drop(e);
                assert!(s.stats().unwrap().doomed_units > 0);
                s.power_off_after(rc).unwrap();
                let cache = Cache::small(&s, FRAMES).unwrap();
                let opened = Engine::open(&cache, &clock).is_ok();
                drop(cache);
                if opened {
                    done = true;
                }
                let lose = if garbage { Fate::Garbage } else { Fate::Drop };
                s.crash_with(|u| if u.doomed { Fate::Drop } else { lose })
                    .unwrap();
                let cache = Cache::small(&s, FRAMES).unwrap();
                let (e, _) = Engine::open(&cache, &clock)
                    .unwrap_or_else(|err| panic!("recovery cut {rc}: {err}"));
                assert_eq!(dump(&e), model, "recovery cut {rc}");
                check_structure(&e);
            }
            if done {
                break;
            }
            rc += 1;
        }
        assert!(rc > 4, "{rc}");
    }

    #[test]
    fn id_table_maps_and_clears() {
        let mut t = IdTable::new(100).unwrap();
        for id in 0..100u32 {
            t.set(id * 7919, id).unwrap();
        }
        assert_eq!(t.set(5, 0), Err(Error::Busy("too many trees")));
        t.set(7919 * 3, 42).unwrap();
        for id in 0..100u32 {
            let want = if id == 3 { 42 } else { id };
            assert_eq!(t.get(id * 7919), Some(want));
        }
        assert_eq!(t.get(1), None);
        t.clear();
        assert_eq!((t.len(), t.get(7919)), (0, None));
        assert!(t.keys.iter().all(|&k| k == NO_ID));
        t.set(u32::MAX, 1).unwrap();
        assert_eq!(t.get(u32::MAX), Some(1));
    }
}
