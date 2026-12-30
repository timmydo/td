//! The engine: the single writer's state machine over a store, the
//! shared page cache and the commit log (DESIGN.md §5–§7, §12, §19).
//!
//! Everything happens in explicit steps on the caller's thread:
//! [`Engine::run_group`] commits transactions, [`Engine::checkpoint`]
//! makes the published state the durable checkpoint, and
//! [`Engine::open`] recovers. There are no hidden threads; the server
//! calls these from its writer thread, checkpoints included (DESIGN.md
//! §6).
//!
//! The engine borrows a [`Db`]: the cache, clock, published state and
//! reader slots that readers on other threads share through
//! [`Db::snapshot`] while the writer holds the engine mutably.

use crate::blob::{self, BlobAdd, BlobChange, Run, Taken, MAX_BLOB_CHANGES, MAX_RUNS, RUN_LEN};
use crate::btree::{self, Budget, Cursor, Direction, Root, Start, Step, Writer, MAX_HEIGHT};
use crate::bytes::{put, put_u64, u64_at};
use crate::cache::{Cache, Reads};
use crate::checksum::H128;
use crate::db::{need_tag, Attached, Db, Leave, LogState, Need, Needs, Snapshot};
use crate::error::{
    Error, BUSY_CACHE, BUSY_CACHE_TABLE, BUSY_GROUP_ALLOCS, BUSY_GROUP_RETRY, BUSY_LOG_FULL,
    BUSY_RELEASES, BUSY_SPACE_WAIT, BUSY_TXN_CACHE, LOG_TOO_LARGE,
};
use crate::freeset::{FreeSet, Layout, GROUP_ALLOCS, RELEASE_RUNS};
use crate::io::{Clock, IoOp, Storage};
use crate::key::KEY_MAX;
use crate::layout::{verify, Block, Header, Kind, Pointer, BLOCK, BLOCK64};
use crate::log::{
    EntryHeader, GroupBuf, Mirror, Op, Ring, Seal, Txns, HEADER, MAX_COUNT, MAX_PAYLOAD,
    MAX_RESULT, MAX_TXN_PAYLOAD, PROBE, SECTOR64, TXN_FIXED,
};
use crate::overlay::{IdTable, Overlay};
use crate::pace::{Pace, GROW_WAIT_NS, NEEDED_PAUSE};
use crate::page::{overflow_pages, Entry, Node, INLINE_MAX, OVERFLOW_PAGES, VALUE_MAX};
use crate::receipt::{
    self, Head, Status, DAY_MS, GRACE_MS, MAINTENANCE_RECEIPTS, MAX_STATEMENTS, NO_OP_ID,
};
pub use crate::receipt::{RECEIPTS, RECEIPT_EXPIRY};
use crate::store::{Checkpoint, CreateOptions, Publish, Store};
use crate::superblock::{self, LogPos, Superblock, FLAG_ARCHIVE};
use crate::txn::{
    Access, Program, Slot, Stop, Tx, TxCursor, Write, MAX_CURSORS, MAX_READS, MAX_ROW_WRITES,
    MAX_VISITS,
};

/// Reserved tree ids (DESIGN.md §8). The directory, the blobs tree and
/// the receipt trees, [`RECEIPTS`] and [`RECEIPT_EXPIRY`], are the
/// engine's own;
/// ids 7..16 are reserved for later system relations.
pub const DIRECTORY: u32 = 0;
pub const CATALOG: u32 = 1;
pub const SCHEMA_LEDGER: u32 = 2;
pub use crate::blob::BLOBS;
pub const STATISTICS: u32 = 5;
pub const FIRST_USER_TREE: u32 = 16;
/// Trees one store may hold (DESIGN.md §18).
pub const MAX_TREES: u32 = 4096;
/// Tree operations one transaction may carry (DESIGN.md §18).
pub const MAX_TXN_OPS: usize = 32_768;
/// A checkpoint is due once this many blob bytes were linked since the
/// last (DESIGN.md §6).
pub const CHECKPOINT_BLOB_BYTES: u64 = 1 << 30;
/// A checkpoint is due this long after the last with commits pending.
pub const CHECKPOINT_INTERVAL_NS: u64 = 60_000_000_000;
/// Opens a caller tries after `LogChanged` before treating the store as
/// damaged (DESIGN.md §7).
pub const RECOVERY_RETRIES: u32 = 3;

/// The most blocks and pinned frames one put or delete takes for its
/// path, one put with its value's overflow pages, and the most release
/// runs either queues.
const OP_BLOCKS: u64 = btree::OP_BLOCKS;
const PUT_BLOCKS: u64 = btree::PUT_BLOCKS;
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
    /// Of `pages`, those holding overflow values (DESIGN.md §8): a
    /// drop reads the tree's leaves for them only when there are any.
    pub overflow: u64,
}

const DIR_VALUE: usize = 58;

impl TreeInfo {
    pub const fn empty(kind: u8) -> Self {
        Self {
            root: Root::EMPTY,
            kind,
            rows: 0,
            pages: 0,
            bytes: 0,
            overflow: 0,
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
        let _ = put_u64(&mut v, 50, self.overflow);
        v
    }

    pub(crate) fn decode(v: &[u8]) -> Result<Self, Error> {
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
            overflow: u64_at(v, 50).ok_or(bad)?,
        })
    }
}

pub(crate) fn dir_key(tree: u32) -> [u8; 4] {
    tree.to_be_bytes()
}

/// The state readers see: the last commit of the last published group.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Published {
    pub commit_seq: u64,
    pub directory: Root,
    pub now_ms: i64,
    /// Trees that exist in it.
    pub trees: u32,
}

/// A client transaction (DESIGN.md §12): its identity and a program the
/// writer runs. Statements and roles are the caller's persistent ids;
/// the engine stores and compares them.
#[derive(Clone, Copy)]
pub struct TxnRequest<'a> {
    /// Nonzero.
    pub role: u16,
    /// All zero: no receipt, for operations idempotent by construction.
    pub op_id: [u8; 16],
    /// The store epoch the client read; another aborts it.
    pub epoch: [u8; 16],
    /// At most 24 h ahead of the store clock.
    pub expires_ms: u64,
    pub schema_version: u64,
    /// The statements called, one a call, at most 520.
    pub statements: &'a [u32],
    /// The canonical calls and parameters; the request digest is
    /// SHA-256 over the role, the epoch and these bytes.
    pub request: &'a [u8],
    /// The monotonic time past which it is not run, or aborts
    /// `Deadline` while it runs; `u64::MAX` for none.
    pub deadline_ns: u64,
    /// What it does; the precomputed operations of [`Ops`](crate::txn::Ops)
    /// are a program too.
    pub program: &'a dyn Program,
}

/// `Resolve` (DESIGN.md §12): what became of (`role`, `op_id`).
#[derive(Clone, Copy)]
pub struct ResolveRequest<'a> {
    pub role: u16,
    pub op_id: [u8; 16],
    /// The epoch and expiry the original `Txn` carried.
    pub epoch: [u8; 16],
    pub expires_ms: u64,
    /// Whether the role still holds every statement a receipt lists;
    /// its result is answered only then.
    pub holds: &'a dyn Fn(&[u32]) -> bool,
}

/// One request of a [`Engine::run_group`] call.
#[derive(Clone, Copy)]
pub enum Request<'a> {
    Txn(TxnRequest<'a>),
    Resolve(ResolveRequest<'a>),
}

/// Why a request was definitely not applied, by the receipt rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abort {
    /// The request named another store epoch.
    EpochChanged,
    /// Past its expiry, with no receipt.
    Expired,
    /// A live receipt for its `op_id` is another operation's: another
    /// digest, or another expiry than the one asked about. Definite
    /// about that receipt only: for a `Resolve` it neither proves nor
    /// fences the asked operation, which can still commit once the other
    /// receipt is deleted (client misuse, as reusing the `op_id` is).
    Mismatch,
    /// A `Resolve` fenced its `op_id`.
    Abandoned,
    /// The program aborted at call `call` with a constraint: the
    /// schema's declared abort `code`, or 0 for an undeclared one.
    Constraint { call: u16, code: u16 },
    /// A fixed transaction bound (DESIGN.md §12) stopped call `call`.
    Budget { call: u16 },
    /// The storage reads for one send ran out. A bounded retry can
    /// use pages the send left cached.
    ReadBudget { call: u16 },
    /// The program exceeded its page allowance at `call` or the
    /// transaction alone exceeded a writer limit during application
    /// (call 0). Do not resend it unchanged (DESIGN.md §12).
    Footprint { call: u16 },
    /// The program was compiled for another schema than the store's
    /// (DESIGN.md §15): an activation committed since its caller
    /// bound it.
    SchemaChanged,
    /// The transaction's deadline passed: in the queue (`call` 0, never
    /// run) or while call `call` ran.
    Deadline { call: u16 },
}

/// The engine's answer to one request (DESIGN.md §12, "Outcomes").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Durable at this commit sequence: committed now, or earlier as a
    /// receipt says.
    Committed(u64),
    /// Definitely not applied, by the receipt rules.
    Aborted(Abort),
    /// Refused by the engine with nothing applied: `Invalid`, `Space`,
    /// `Busy` and the like.
    Rejected(Error),
    /// `Resolve`: never applied, and now fenced.
    Absent,
    /// `Resolve`: no proof either way.
    Forgotten,
}

/// What [`Engine::run_group`] did with each transaction, in order.
#[derive(Clone, Copy, Debug)]
pub struct GroupOutcome {
    results: [Outcome; GROUP_MAX],
    len: usize,
    /// Log entries (commit groups) written.
    pub groups: u32,
    /// Transactions and fences committed by this call.
    pub committed: u32,
}

impl GroupOutcome {
    fn new(len: usize) -> Self {
        Self {
            results: [Outcome::Rejected(Error::Busy("not run")); GROUP_MAX],
            len,
            groups: 0,
            committed: 0,
        }
    }

    pub fn results(&self) -> &[Outcome] {
        self.results.get(..self.len).unwrap_or_default()
    }

    fn set(&mut self, i: usize, outcome: Outcome) {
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
    /// Writer groups the entries were replayed in.
    pub groups_replayed: u64,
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

/// One commit of a group, by index into the call's requests.
#[derive(Clone, Copy, Debug)]
enum Member {
    Txn(usize),
    /// A `Resolve`'s `Abandoned` receipt.
    Fence(usize),
    /// A maintenance step's deletions.
    Maintenance,
}

/// What [`Engine::admit`] decided for a request.
enum Admit {
    Answer(Outcome),
    /// An answer no group state decided, which an abandoned group keeps.
    Fixed(Outcome),
    Apply(Member),
}

/// The commits of the group being built, in commit order.
struct Members {
    first_seq: u64,
    list: [Member; GROUP_MAX],
    /// Where each member's record ends in the group's payload.
    ends: [usize; GROUP_MAX],
    len: usize,
}

impl Members {
    fn new(first_seq: u64) -> Self {
        Self {
            first_seq,
            list: [Member::Maintenance; GROUP_MAX],
            ends: [0; GROUP_MAX],
            len: 0,
        }
    }
}

/// A receipt one maintenance step deletes.
#[derive(Clone, Copy, Debug)]
struct Victim {
    role: u16,
    op_id: [u8; 16],
    expires_ms: u64,
    parts: u8,
    /// Its role is dead: it does not move the horizon.
    dead: bool,
}

/// What one [`Engine::maintain`] step did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Maintenance {
    /// Receipts deleted.
    pub deleted: u32,
    /// The receipt horizon after the step.
    pub horizon: u64,
    /// More receipts are due now: run another step.
    pub more: bool,
    /// The step's commit, if it deleted anything.
    pub commit_seq: Option<u64>,
}

/// A replayed op or sealing refused as invalid: the log names what the
/// store does not hold, damage no crash explains.
fn not_applicable(e: Error) -> Error {
    match e {
        Error::Invalid(_) => Error::corrupt("log entry does not apply", 0),
        e => e,
    }
}

/// Where pass two is (DESIGN.md §7): the next entry's LSN, and which
/// of pass one's entries it is.
#[derive(Clone, Copy, Debug)]
struct At {
    lsn: u64,
    entry: usize,
}

/// An error after which the engine stops (DESIGN.md §7): any write or
/// sync failure. A read failure only fails its operation.
pub(crate) fn fatal(e: &Error) -> bool {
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
    ((CATALOG..=STATISTICS).contains(&tree) && !engine_tree(tree)) || tree >= FIRST_USER_TREE
}

/// The trees the engine creates itself, in a transaction that first
/// needs one, and replay after it.
fn engine_tree(tree: u32) -> bool {
    tree == BLOBS || tree == RECEIPTS || tree == RECEIPT_EXPIRY
}

fn check_kv(key: &[u8], value: Option<&[u8]>) -> Result<(), Error> {
    if key.len() > KEY_MAX {
        return Err(Error::Invalid("key too long"));
    }
    if value.is_some_and(|v| v.len() > VALUE_MAX) {
        return Err(Error::Invalid("value too large"));
    }
    Ok(())
}

/// A request's log bytes, refusing what could never commit: a fence's
/// exactly, a transaction's least before its program ran.
fn request_size(req: &Request<'_>) -> Result<usize, Error> {
    match req {
        Request::Txn(t) => {
            if t.role == 0 {
                return Err(Error::Invalid("role 0"));
            }
            if t.statements.len() > MAX_STATEMENTS {
                return Err(Error::Invalid("more than 520 statements"));
            }
            Ok(TXN_FIXED)
        }
        Request::Resolve(r) => {
            if r.role == 0 || r.op_id == NO_OP_ID {
                return Err(Error::Invalid("resolve needs a role and an op_id"));
            }
            Ok(fence_size(r.role, &r.op_id))
        }
    }
}

/// The refusal of an expiry over 24 h ahead, which no state decides.
const FAR_EXPIRY: Error = Error::Invalid("expiry more than 24 h ahead");

/// A re-applied transaction wrote or answered otherwise than its first
/// pass: its program is not deterministic (DESIGN.md §12).
const REAPPLY_DIFFERS: Error = Error::Invalid("a re-applied transaction decided otherwise");

/// Log bytes of the blobs tree's creation.
const BLOBS_TREE_LEN: usize = 6;

/// Log bytes of a fence receipt's record, its trees' creation included.
fn fence_size(role: u16, op_id: &[u8; 16]) -> usize {
    let rows = Head::new(Status::Abandoned, [0; 32], 0, 0, 0, &[], 0)
        .and_then(|head| receipt::Rows::new(role, op_id, &head, &[]).map(|r| r.encoded_len()));
    TXN_FIXED + receipt::TREES_LEN + rows.unwrap_or(0)
}

/// The receipt trees a maintenance step changes.
const MAINTENANCE_TREES: u64 = 2;

/// The least space reserve (DESIGN.md §6): what a one-receipt maintenance
/// step needs beyond the floor the last insert left. Its last op owes a
/// directory update for each receipt tree beyond an insert's one tree,
/// and before it the step has copied a path in each.
pub const RESERVE_MIN: u64 = 2 * MAINTENANCE_TREES * OP_BLOCKS;

/// The largest space reserve (DESIGN.md §6): 2% of a grid of
/// 16,777,200 blocks, 2.56 GiB, which no store of 128 GiB reaches.
pub const RESERVE_MAX: u64 = 335_544;

/// Blocks withheld from ordinary transactions in a grid of `grid`
/// blocks (DESIGN.md §6): 2% of it, but at least 1,024 blocks or, in a
/// grid too small for that to leave room, a sixteenth of it; never
/// under [`RESERVE_MIN`] unless that is over a quarter of the grid; and
/// never over [`RESERVE_MAX`].
pub fn space_reserve(grid: u64) -> u64 {
    (grid / 50)
        .max((grid / 16).min(1024))
        .max(RESERVE_MIN.min(grid / 4))
        .min(RESERVE_MAX)
}

/// Whether a transaction reclaims space: it changes something, and only
/// deletes rows, drops trees and loses blob references (DESIGN.md §6),
/// until commands can declare it.
fn reclaims(ov: &Overlay, blobs: &[BlobChange]) -> bool {
    let changes = ov.rows().next().is_some() || !ov.trees().is_empty() || !blobs.is_empty();
    changes
        && ov.rows().all(|r| r.value.is_none())
        && ov.trees().iter().all(|t| !t.exists)
        && blobs.iter().all(|b| matches!(b, BlobChange::Remove(_)))
}

/// What one run of a transaction's program has spent and holds.
struct RunState {
    now_ms: u64,
    /// The sequence the transaction commits at if it commits.
    commit_seq: u64,
    deadline_ns: u64,
    call: u16,
    visits: u64,
    row_writes: u64,
    ops: u64,
    /// Log bytes the program's writes and blob changes took.
    payload: usize,
    reads: Reads,
    /// The first stop: every later call returns it.
    stop: Option<Stop>,
    /// The request whose answer buffer takes the result.
    answer: usize,
    result_len: usize,
    /// Trees after the transaction's creations and drops so far.
    trees: u32,
    next_cursor: u64,
}

impl RunState {
    fn new() -> Self {
        Self {
            now_ms: 0,
            commit_seq: 0,
            deadline_ns: u64::MAX,
            call: 0,
            visits: 0,
            row_writes: 0,
            ops: 0,
            payload: TXN_FIXED,
            reads: Reads::unlimited(),
            stop: None,
            answer: 0,
            result_len: 0,
            trees: 0,
            next_cursor: 0,
        }
    }
}

/// One more row visit, or `Budget`.
fn visit(run: &mut RunState) -> Result<(), Error> {
    visits(run, 1)
}

/// `n` more row visits, or `Budget`.
fn visits(run: &mut RunState, n: u64) -> Result<(), Error> {
    let v = run.visits.saturating_add(n);
    if v > MAX_VISITS {
        return Err(Error::Budget);
    }
    run.visits = v;
    Ok(())
}

/// Blocks filled and unpublished at which an offline growth publishes,
/// by default: 1 GiB, so that a long growth cut short keeps all but
/// one step of what it filled (DESIGN.md §3).
pub const PUBLISH_STEP: u64 = 131_072;

/// The least growth a checkpoint publishes, `MIN_GROW`, for a store
/// whose maximum is `capacity` blocks: the checkpoint's floor at that
/// maximum, `need`, in whole slices of `slice` blocks (DESIGN.md §6).
pub const fn min_grow(layout: Layout, capacity: u64, slice: u64) -> u64 {
    layout.need(capacity).div_ceil(slice).saturating_mul(slice)
}

/// How many checkpoints at the end of [`Engine::grow_blocking`] try to
/// publish a filled target: the first may find the release queue short
/// of the floor and reclaim, the next publishes (DESIGN.md §6), and one
/// more stands for a reclaim that a hold delayed.
const FINAL_CHECKPOINTS: u32 = 3;

/// How [`Engine::grow_blocking`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grown {
    /// The target is filled and published.
    Published,
    /// The target is filled and not published: what is filled past the
    /// published count was under the least growth (a target at or
    /// under what an earlier call filled), or each of the last
    /// checkpoints found the release queue without room for the floor,
    /// which holds and snapshots that pin releases cause. A checkpoint
    /// after they end publishes it; a restart first leaves it a tail.
    Unpublished,
    /// The filesystem refused a slice for space: the store serves at
    /// what is published, the rest of the slice past its size.
    NoSpace,
}

/// The first wait after a slice the filesystem refused for space,
/// doubling with each refusal to [`BACKOFF_MAX_NS`] and reset by a
/// slice that succeeds (DESIGN.md §16, "Growth").
pub const BACKOFF_MIN_NS: u64 = 1_000_000_000;
pub const BACKOFF_MAX_NS: u64 = 60_000_000_000;
/// How long automatic growth waits after an open that found a tail.
pub const TAIL_WAIT_NS: u64 = 60_000_000_000;

/// What started a growth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The room ordinary writes can take fell under the threshold.
    Threshold,
    /// A request refused for space, or the free blocks under which a
    /// hold is revoked, was still short.
    Need,
    /// An upload found its free blocks in more than 64 runs.
    Scattered,
    /// [`Engine::grow_to`].
    Admin,
}

/// What a need that started a growth lacked: the free blocks it had
/// to find past those it found, and whether it had waited for a
/// checkpoint that did not free them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lacked {
    pub blocks: u64,
    pub waited: bool,
}

/// What one [`Engine::grow_step`] or [`Engine::grow_to`] did: at most
/// one transition or one slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grow {
    /// Nothing to do now.
    Idle,
    /// A growth from the published count `from` toward `target` began.
    Started { from: u64, target: u64, why: Why },
    /// One slice filled, more to go.
    Slice,
    /// The target is filled; a checkpoint publishes it.
    Filled,
    /// The filesystem refused a slice for space: the store serves at
    /// what is published, `filled` blocks are filled, and the growth
    /// waits `retry_ns` before it fills toward `target` again.
    NoSpace {
        filled: u64,
        target: u64,
        retry_ns: u64,
    },
    /// A wait ended: the growth fills toward its target again.
    Resumed,
}

/// The engine's growth (DESIGN.md §16, "Growth").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrowState {
    Idle,
    /// Filling toward `target` blocks.
    Filling {
        target: u64,
    },
    /// Waiting until `until_ns` on the engine's monotonic clock, after
    /// a slice refused for space or an open that found a tail, then
    /// filling toward `target`, or idle if there is none.
    Waiting {
        target: Option<u64>,
        until_ns: u64,
    },
}

/// What space pressure under a hold does (DESIGN.md §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpaceHold {
    /// Revoke the holds.
    Revoke,
    /// Take a checkpoint first.
    Checkpoint,
    /// Nothing: the store is growing.
    Keep,
}

/// The ops a transaction's write set applies at most: its blob
/// changes, a link at most a manifest row per run and six more, a
/// lost reference `remove` (its guards as a last reference, made
/// exact once its manifest is read), a drop and a creation per tree
/// and its directory update, its rows, and its receipt's, with the
/// receipt trees' creation.
fn txn_ops(
    ov: &Overlay,
    blobs: &[BlobChange],
    remove: u64,
    receipt: bool,
    result_len: usize,
) -> u64 {
    let links = blobs
        .iter()
        .map(|b| match b {
            BlobChange::Add(_) => MAX_RUNS as u64 + 6,
            BlobChange::Remove(_) => remove,
        })
        .fold(0u64, u64::saturating_add);
    let trees = (ov.trees().len() as u64).saturating_mul(3);
    let rows = ov.rows().count() as u64;
    let receipt = if receipt {
        4 + (result_len as u64).div_ceil(1024)
    } else {
        0
    };
    links
        .saturating_add(trees)
        .saturating_add(rows)
        .saturating_add(receipt)
}

/// The guards a blob's last reference makes at most at `blob_max`:
/// one before its manifest's deletes, one each, and one after.
fn remove_ops(blob_max: u64) -> u64 {
    (blob::parts(blob_max, MAX_RUNS) as u64).saturating_add(2)
}

/// A need the engine holds, and the checkpoint sequence it was noted
/// at: a checkpoint has completed since once the sequence passes it.
#[derive(Clone, Copy, Debug)]
struct Wanted {
    need: Need,
    at: u64,
}

/// The single writer of one store.
pub struct Engine<'d, S: Storage + Copy, C: Clock> {
    store: Store<S>,
    db: &'d Db<S, C>,
    cache: &'d Cache<S>,
    writer: Writer<'d, S>,
    _attached: Attached<'d, S, C>,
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
    /// The running transaction's write set (DESIGN.md §12), its blob
    /// changes, its cursors and what it has spent.
    ov: Overlay,
    txn_blobs: Vec<BlobChange>,
    /// [`Self::validate_blobs`]'s scratch: a position per blob change.
    blob_order: Vec<u16>,
    cursors: Vec<Slot>,
    /// A value of [`VALUE_MAX`] for each cursor's row read ahead, and
    /// one for a get's: a value in overflow pages is read whole.
    values: Vec<u8>,
    run: RunState,
    /// The distinct pages the last first run reached.
    pages: u32,
    /// What each member of a discarded group wrote and answered, to
    /// hold its re-application to.
    reapplied: [H128; GROUP_MAX],
    /// The current transaction changed something the group must undo.
    txn_changed: bool,
    /// The part of the space reserve the current transaction must
    /// leave (DESIGN.md §6): a reclaiming one may take it all without a
    /// receipt; with one, whose puts may take up to 17 KiB, it leaves
    /// half, and never less than [`RESERVE_MIN`], what one maintenance
    /// step needs, so that maintenance and receipt-less deletes always
    /// can run.
    txn_leave: Leave,
    /// Releases pending when the current transaction began: only those
    /// can a checkpoint free, the transaction's own going if it fails.
    txn_pending: usize,
    /// Bulk generations count as pending but take no release queue slots.
    txn_queue_empty: bool,
    /// Ops being applied are the engine's own or replayed: the engine's
    /// trees may be created.
    engine_ops: bool,
    /// Request digests of the current call, by index.
    digests: [[u8; 32]; GROUP_MAX],
    /// Stored results answered by the current call: 16 KiB per request.
    answers: Vec<u8>,
    answers_len: [Option<u16>; GROUP_MAX],
    /// The receipts the current maintenance step deletes, and the
    /// horizon it records if it moves.
    victims: Vec<Victim>,
    new_horizon: Option<u64>,
    /// Blocks withheld from ordinary transactions: the published
    /// grid's, derived again after a checkpoint that grew it.
    reserve: u64,
    /// A ticket's chunk hashes, copied for its link: `blob_max`'s worth.
    link_hashes: Vec<u8>,
    /// Blob bytes linked since the last checkpoint.
    linked_bytes: u64,
    /// Blocks the last checkpoint reclaimed.
    reclaimed: u64,
    /// Of `linked_bytes`, what the open group linked: taken back when
    /// it is discarded.
    group_linked: u64,
    /// The monotonic time the open group began: its members judge
    /// tickets' deadlines by it, the first time and when re-applied.
    group_ns: u64,
    /// Unsealed frames at which sealing seals the directory between its
    /// updates, so that a group changing many trees never pins the
    /// cache full: a quarter of the frames.
    dir_seal_pins: usize,
    /// Groups discarded and applied again.
    #[cfg(test)]
    discards: u64,
    /// Called with a count before each guarded operation's check, to
    /// act at that point of a group.
    #[cfg(test)]
    hook: Option<&'d (dyn Fn(u64) + Sync)>,
    #[cfg(test)]
    guards: u64,
    /// Fail the next sealing once its trees are sealed, their pages
    /// written out as evictions would.
    #[cfg(test)]
    seal_fault: bool,
    /// Blocks a checkpoint needs, and the release-queue room every
    /// writer leaves: every bitmap page, every index page and the root
    /// at `capacity`, which no checkpoint at a size it reaches exceeds.
    /// Fixed at open (DESIGN.md §6).
    checkpoint_need: u64,
    /// The least growth a checkpoint publishes: `checkpoint_need` in
    /// whole slices, so that the growth pays for its own pages.
    least_growth: u64,
    /// Checkpoints that found a growth of at least the least growth
    /// filled and did not publish it for want of release-queue room.
    withheld: u64,
    /// The largest block count the free set has room for.
    capacity: u64,
    /// The growth (DESIGN.md §16, "Growth"): its state,
    /// [`DbConfig::grow_step`](crate::db::DbConfig::grow_step) and
    /// `grow_below`, the need it holds, when the next slice may run,
    /// and the next wait after a refusal.
    grow: GrowState,
    grow_step: u64,
    grow_below: u64,
    wanted: Option<Wanted>,
    /// What refused requests wait for, until one of them can go on: the
    /// smallest need noted, and the count that publishes new blocks for
    /// an upload found scattered. Neither is ever dropped without
    /// `turned`, which tells them all to ask again.
    least: Option<Need>,
    pieces: Option<u64>,
    turned: bool,
    /// What the need that last started a growth lacked.
    lacked: Option<Lacked>,
    next_slice_ns: u64,
    /// When it is, earlier, while a request waits for the room.
    needed_slice_ns: u64,
    /// The slices' size.
    pace: Pace,
    backoff_ns: u64,
    /// When the growth last started, resumed or filled a slice: holds
    /// are spared for space while it fills only as long as it moves.
    grow_moved_ns: u64,
    /// The current transaction's ops at most, those its guard has
    /// judged, what its group held when it began, and its tag
    /// (DESIGN.md §16, "Growth").
    txn_ops: u64,
    txn_guarded: u64,
    txn_held: u64,
    txn_tag: u64,
    /// The guards a lost reference makes at most, as a blob's last at
    /// `blob_max` in [`MAX_RUNS`] extents: [`txn_ops`]'s count of one
    /// not yet applied.
    remove_ops: u64,
    scratch: Vec<Block>,
    failed: bool,
    last_checkpoint_ns: u64,
    /// A write was refused `Busy("log full")` since the last checkpoint.
    ring_refused: bool,
}

impl<'d, S: Storage + Copy, C: Clock> Engine<'d, S, C> {
    /// Create a store on the empty storage of `db`'s cache. Snapshots
    /// may begin once it returns.
    pub fn create(db: &'d Db<S, C>, opts: &CreateOptions) -> Result<Self, Error> {
        failing(db, || {
            let attached = Self::attach(db)?;
            let cache = db.cache();
            let (store, mut free) = Store::prepare_creation(
                cache.admission(),
                *cache.storage(),
                opts,
                db.layout(),
                db.max_blocks(),
            )?;
            let mut engine = Self::assemble(db, attached, store, free.capacity())?;
            db.synced(|| engine.store.publish_creation(&mut free))?;
            db.install_free(free)?;
            engine.publish_log_start()?;
            engine.db.publish(engine.published)?;
            engine.serve()?;
            Ok(engine)
        })
    }

    /// Open a store and recover it (DESIGN.md §7). The cache must be
    /// as large as the one that wrote the log, or replay may be `Busy`.
    /// Snapshots of an engine that held `db` before are revoked, and
    /// new ones begin once recovery's checkpoint is durable.
    ///
    /// `LogChanged` means the log read differently in the two passes;
    /// the caller opens again, on a new `Db` if this one failed, at most
    /// [`RECOVERY_RETRIES`] times, then treats the store as damaged.
    pub fn open(db: &'d Db<S, C>) -> Result<(Self, RecoveryReport), Error> {
        failing(db, || {
            let attached = Self::attach(db)?;
            let cache = db.cache();
            let (store, free, slot) = db.synced(|| {
                Store::prepare_open(
                    cache.admission(),
                    *cache.storage(),
                    db.layout(),
                    db.max_blocks(),
                    db.expect_blocks(),
                )
            })?;
            let mut engine = Self::assemble(db, attached, store, free.capacity())?;
            let mut sums = engine.log_sums()?;
            let repaired = db.synced(|| engine.store.repair(slot))?;
            db.install_free(free)?;
            engine.publish_log_start()?;
            let report = engine.recover(repaired, &mut sums)?;
            engine.serve()?;
            Ok((engine, report))
        })
    }

    /// [`open`](Self::open), again after each `LogChanged`, at most
    /// [`RECOVERY_RETRIES`] times; a log still changing is then
    /// damage, `Corrupt`.
    ///
    /// An abandoned attempt leaves the `Db` only clean frames, each
    /// holding what its block holds: its engine detaching drops the
    /// rest unwritten (DESIGN.md §6).
    pub fn open_retrying(db: &'d Db<S, C>) -> Result<(Self, RecoveryReport), Error> {
        retry_open(|| Self::open(db))
    }

    /// Claim `db`, refused before anything changes.
    fn attach(db: &'d Db<S, C>) -> Result<Attached<'d, S, C>, Error> {
        if db.cache().frames() < MIN_ENGINE_FRAMES {
            return Err(Error::Invalid("cache too small for the engine"));
        }
        db.attach()
    }

    /// Everything allocated at open, for a store that may reach
    /// `capacity` blocks: the checkpoint's floor is that size's
    /// (DESIGN.md §6).
    fn assemble(
        db: &'d Db<S, C>,
        attached: Attached<'d, S, C>,
        store: Store<S>,
        capacity: u64,
    ) -> Result<Self, Error> {
        let cache = db.cache();
        let sb = *store.superblock();
        let ring = Ring::new(sb.log_first, sb.log_blocks)?;
        let admission = cache.admission();
        let now = db.clock().monotonic_ns();
        let least_growth = min_grow(db.layout(), capacity, db.slice());
        let (grow_step, grow_below, tail) = db.growth_config();
        let blob_max = db.blob_max()?;
        // A tail says a growth did not finish, perhaps of a failure that
        // would recur at once: automatic growth waits, unless it cannot
        // grow at all (DESIGN.md §16, "Growth").
        let grow =
            if tail && grow_step != 0 && sb.block_count.saturating_add(least_growth) <= capacity {
                GrowState::Waiting {
                    target: None,
                    until_ns: now.saturating_add(TAIL_WAIT_NS),
                }
            } else {
                GrowState::Idle
            };
        Ok(Self {
            writer: Writer::new(cache, DIRECTORY)?,
            db,
            cache,
            _attached: attached,
            ring,
            group: GroupBuf::new(admission)?,
            next_lsn: sb.log_lsn,
            chain: sb.log_chain,
            published: Published {
                commit_seq: sb.commit_seq,
                directory: Root::EMPTY,
                now_ms: sb.now_ms,
                trees: 0,
            },
            trees: 0,
            trees_start: 0,
            touched: td_alloc::with_capacity_in(admission, GROUP_TREES)?,
            touched_ix: IdTable::new(admission, GROUP_TREES)?,
            changed_trees: 0,
            ov: Overlay::new(admission, MAX_TXN_OPS, MAX_TXN_PAYLOAD, TXN_TREE_OPS)?,
            txn_blobs: td_alloc::with_capacity_in(admission, MAX_BLOB_CHANGES)?,
            blob_order: td_alloc::filled_vec(admission, MAX_BLOB_CHANGES, 0)?,
            cursors: {
                let mut v = td_alloc::with_capacity_in(admission, MAX_CURSORS)?;
                for _ in 0..MAX_CURSORS {
                    td_alloc::push_in(admission, &mut v, Slot::new()?)?;
                }
                v
            },
            values: td_alloc::filled_vec(admission, (MAX_CURSORS + 1) * VALUE_MAX, 0)?,
            run: RunState::new(),
            pages: 0,
            reapplied: [H128::ZERO; GROUP_MAX],
            txn_changed: false,
            txn_leave: Leave::None,
            txn_pending: 0,
            txn_queue_empty: true,
            engine_ops: false,
            digests: [[0; 32]; GROUP_MAX],
            answers: td_alloc::filled_vec(admission, GROUP_MAX * MAX_RESULT, 0)?,
            answers_len: [None; GROUP_MAX],
            victims: td_alloc::with_capacity_in(admission, MAINTENANCE_RECEIPTS)?,
            new_horizon: None,
            reserve: space_reserve(sb.block_count.saturating_sub(store.grid_first())),
            link_hashes: td_alloc::filled_vec(
                admission,
                usize::try_from(blob::chunks(blob_max).saturating_mul(16))
                    .map_err(|_| Error::Invalid("blob_max"))?,
                0,
            )?,
            linked_bytes: 0,
            reclaimed: 0,
            group_ns: 0,
            group_linked: 0,
            dir_seal_pins: (cache.frames() / 4).max(1),
            #[cfg(test)]
            discards: 0,
            #[cfg(test)]
            hook: None,
            #[cfg(test)]
            guards: 0,
            #[cfg(test)]
            seal_fault: false,
            checkpoint_need: db.layout().need(capacity),
            least_growth,
            withheld: 0,
            capacity,
            grow,
            grow_step,
            grow_below,
            wanted: None,
            least: None,
            pieces: None,
            turned: false,
            lacked: None,
            next_slice_ns: now,
            needed_slice_ns: now,
            pace: Pace::new(db.slice()),
            backoff_ns: BACKOFF_MIN_NS,
            grow_moved_ns: now,
            txn_ops: 0,
            txn_guarded: 0,
            txn_held: 0,
            txn_tag: 0,
            remove_ops: remove_ops(blob_max),
            scratch: td_alloc::filled_vec(admission, 1, [0; BLOCK])?,
            failed: false,
            last_checkpoint_ns: now,
            ring_refused: false,
            store,
        })
    }

    /// Publish the log's places as the durable superblock has them, for
    /// a new engine's life (DESIGN.md §17): where its log ends, and
    /// what the archive had copied when the superblock was written.
    fn publish_log_start(&self) -> Result<(), Error> {
        let sb = *self.store.superblock();
        self.db.update_log(|s| {
            s.life = s.life.wrapping_add(1);
            s.store_id = sb.store_id;
            s.store_epoch = sb.store_epoch;
            s.log_first = sb.log_first;
            s.log_blocks = sb.log_blocks;
            s.end = LogPos {
                lsn: sb.log_lsn,
                seq: sb.commit_seq,
                chain: sb.log_chain,
            };
            s.end_now_ms = sb.now_ms;
            s.archived_lsn = if sb.flags & FLAG_ARCHIVE != 0 {
                sb.archived_lsn
            } else {
                sb.log_lsn
            };
        })
    }

    /// Where the log ends: the next entry's LSN, the last commit and the
    /// chain value there.
    pub fn log_end(&self) -> LogPos {
        LogPos {
            lsn: self.next_lsn,
            seq: self.published.commit_seq,
            chain: self.chain,
        }
    }

    fn publish_end(&self) -> Result<(), Error> {
        let end = self.log_end();
        let now = self.published.now_ms;
        self.db.update_log(|s| {
            s.end = end;
            s.end_now_ms = now;
        })
    }

    /// The store's log is archived (DESIGN.md §17).
    fn archiving(&self) -> bool {
        self.store.superblock().flags & FLAG_ARCHIVE != 0
    }

    /// What the archive has copied now, as its thread published it,
    /// never past the log's end.
    fn archived_now(&self) -> u64 {
        let a = self
            .db
            .log_state()
            .map_or(self.store.superblock().archived_lsn, |s| s.archived_lsn);
        a.min(self.next_lsn)
    }

    /// Call `hook` with a count before each guarded operation's check.
    #[cfg(test)]
    pub(crate) fn set_hook(&mut self, hook: &'d (dyn Fn(u64) + Sync)) {
        self.hook = Some(hook);
        self.guards = 0;
    }

    /// Let snapshots and uploads begin.
    fn serve(&self) -> Result<(), Error> {
        self.db.uploads_open(self.uploads_floor(), self.reserve)?;
        self.db.serve()
    }

    /// What an upload must leave: what a checkpoint, the space reserve
    /// and one insert need.
    fn uploads_floor(&self) -> u64 {
        self.checkpoint_need
            .saturating_add(self.reserve)
            .saturating_add(2 * OP_BLOCKS)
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

    pub fn cache(&self) -> &'d Cache<S> {
        self.cache
    }

    /// The distinct pages the last program's first run reached, up to
    /// its stop (DESIGN.md §12): what a client measures a shape's
    /// footprint by, against [`Cache::txn_pages`].
    pub fn pages(&self) -> u32 {
        self.pages
    }

    /// What readers share; snapshots taken from it outlive no borrow of
    /// the engine.
    pub fn db(&self) -> &'d Db<S, C> {
        self.db
    }

    /// A snapshot of the published state (DESIGN.md §10).
    pub fn snapshot(&self) -> Result<Snapshot<'d, S, C>, Error> {
        self.db.snapshot()
    }

    pub fn failed(&self) -> bool {
        self.failed || self.db.failed()
    }

    /// The free set, locked: for tests, held one statement at a time.
    #[cfg(test)]
    pub(crate) fn free_set(
        &self,
    ) -> Result<std::sync::MutexGuard<'d, crate::freeset::FreeSet>, Error> {
        self.db.free_set()
    }

    /// Blocks withheld from ordinary transactions (DESIGN.md §6).
    pub fn space_reserve(&self) -> u64 {
        self.reserve
    }

    /// Trees that exist in the published state.
    pub fn tree_count(&self) -> u32 {
        self.trees
    }

    /// Log bytes in use: from the durable checkpoint's `log_lsn` on, or,
    /// under the archive, from the archived LSN that checkpoint recorded
    /// if that is older (DESIGN.md §5, §17).
    pub fn log_used(&self) -> u64 {
        self.next_lsn.saturating_sub(self.log_kept_from())
    }

    /// The oldest LSN the ring keeps.
    fn log_kept_from(&self) -> u64 {
        superblock::kept_from(self.store.superblock())
    }

    pub fn log_capacity(&self) -> u64 {
        self.ring.bytes()
    }

    /// How far the wall clock is behind the store clock, if it is.
    pub fn clock_gap_ms(&self) -> u64 {
        let gap = self
            .published
            .now_ms
            .saturating_sub(self.db.clock().wall_ms());
        u64::try_from(gap).unwrap_or(0)
    }

    fn live(&self) -> Result<(), Error> {
        if self.failed || self.store.failed() || self.db.failed() {
            return Err(Error::Failed);
        }
        Ok(())
    }

    fn fail(&mut self, e: Error) -> Error {
        self.failed = true;
        self.db.fail();
        e
    }

    /// Whether a checkpoint is due (DESIGN.md §6): the ring a quarter
    /// used, half the cache dirty, the releases a checkpoint could
    /// reclaim now half the queue, or any of them while free blocks are
    /// short or once a write or an upload was refused for room, or 60 s
    /// with commits pending. Releases a snapshot or a hold pins count
    /// for none of these, so that a hold never makes one due again at
    /// once; a need told to wait for a checkpoint makes one due though
    /// all is pinned, and once, for the growth to judge it after. Under
    /// space pressure while releases wait
    /// that a hold pins, the holds are revoked (DESIGN.md §17), and a
    /// checkpoint is then due to reclaim what they kept.
    pub fn needs_checkpoint(&mut self) -> bool {
        // A poisoned lock surfaces at the checkpoint.
        // The pins first: the free set is not held while the slots are.
        let (Ok(pins), Ok(free)) = (self.db.pins_now(), self.db.free_set()) else {
            return true;
        };
        // Queued runs, against the queue's cap.
        let queued = free.release_cap().saturating_sub(free.release_room());
        let next = self.store.superblock().sequence.saturating_add(1);
        let now = free.reclaimable(self.published.commit_seq, next, pins);
        let reclaimable = now.ready as u64;
        let grid = free.blocks().saturating_sub(free.grid_first());
        let available = free.available();
        let release_room = free.release_room() as u64;
        // Pinned releases near the queue's cap, or the reserve a write
        // must leave soon met.
        let (pressed, queue_pressed) = self.db.take_presses();
        let queue_pressure =
            queue_pressed || queued.saturating_mul(4) >= free.release_cap().saturating_mul(3);
        let space_pressure = pressed || available < self.reserve.saturating_mul(2);
        let held = pins.checkpoint != u64::MAX && now.pinned;
        drop(free);
        if held && (queue_pressure || space_pressure) {
            // Short of space, a store that can grow first takes a
            // checkpoint, then grows by what is still short, and
            // revokes nothing while it fills or its fill awaits its
            // publish (DESIGN.md §6).
            let revoke = queue_pressure
                || match self.space_hold(release_room) {
                    SpaceHold::Revoke => true,
                    SpaceHold::Checkpoint => return true,
                    SpaceHold::Keep => false,
                };
            if revoke && self.db.revoke_holds().unwrap_or(0) > 0 {
                return true;
            }
        }
        let since = self
            .db
            .clock()
            .monotonic_ns()
            .saturating_sub(self.last_checkpoint_ns);
        let behind = self.published.commit_seq > self.store.superblock().commit_seq;
        // What a checkpoint now would free of the ring: all of it but
        // what the archive has yet to copy.
        let used = self.log_used();
        let kept = if self.archiving() {
            self.archived_now()
        } else {
            self.next_lsn
        };
        let freeable = kept.saturating_sub(self.log_kept_from());
        // A write refused for the ring waits for any of it a checkpoint
        // frees: the archive's small step past a full ring is enough.
        (used.saturating_mul(4) >= self.ring.bytes()
            && freeable.saturating_mul(16) >= self.ring.bytes())
            || (self.ring_refused && freeable > 0)
            || self.cache.dirty().saturating_mul(2) >= self.cache.frames()
            || reclaimable.saturating_mul(2) >= RELEASE_RUNS as u64
            || (reclaimable > 0 && (pressed || available.saturating_mul(4) < grid))
            || (behind && since >= CHECKPOINT_INTERVAL_NS)
            || self.linked_bytes >= CHECKPOINT_BLOB_BYTES
            || self.publish_due(release_room)
            || (self.grow == GrowState::Idle
                && self.can_grow()
                && self.wanted.is_some_and(|w| !self.judged(&w)))
    }

    /// Whether a checkpoint that is due may wait until most of its pages
    /// are written ([`Db::write_part`]): there are more than one part of
    /// them, and the ring has room for commits meanwhile.
    pub fn may_write_first(&self) -> bool {
        self.db.behind() && self.log_used().saturating_mul(2) < self.ring.bytes()
    }

    /// Data blocks the last checkpoint reclaimed, the free set's own
    /// replaced pages not counted: none means that another at once
    /// would reclaim none either, while what pins them stays.
    pub fn reclaimed(&self) -> u64 {
        self.reclaimed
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

    /// Run `f` on the value of `key` in `tree`, as published. Scans go
    /// through a [`Snapshot`], whose cursors survive checkpoints.
    pub fn get<R>(
        &self,
        tree: u32,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        let root = self.root_for(tree)?;
        btree::get(self.cache, root, key, f)
    }

    // ---- commits ----

    /// Run `reqs` in order, in one or more groups (DESIGN.md §5, §12):
    /// transactions commit with their receipts or are answered from
    /// one, and `Resolve`s answer from receipts or commit a fence. Each
    /// request gets a definite outcome; a group's commits are answered
    /// only after its entry is synced. An I/O failure is fatal: the
    /// engine enters `Failed` and returns the error alone. Groups of
    /// this call closed before the failure are durable, but the error
    /// replaces their outcomes too, so every transaction of the call is
    /// `Unknown` to its client and resolves later through its receipt
    /// (DESIGN.md §12). A group whose re-applied members are refused
    /// again is abandoned instead: its requests and the call's later
    /// ones are `Busy` to retry, the engine stays live, and groups the
    /// call closed before keep their outcomes.
    pub fn run_group(&mut self, reqs: &[Request<'_>]) -> Result<GroupOutcome, Error> {
        self.live()?;
        if reqs.len() > GROUP_MAX {
            return Err(Error::Invalid("more than 64 transactions"));
        }
        self.answers_len = [None; GROUP_MAX];
        // Between groups: no rollback can return what this gives back.
        if let Err(e) = self.db.uploads_sweep() {
            return Err(if fatal(&e) { self.fail(e) } else { e });
        }
        let mut out = GroupOutcome::new(reqs.len());
        let mut g = Members::new(0);
        let mut now = 0;
        let mut open = false;
        // The first request the open group's outcomes may depend on.
        let mut group_from = 0;
        // Answers no group state decided: an abandoned group keeps them.
        let mut fixed = [false; GROUP_MAX];
        let mut i = 0;
        while let Some(req) = reqs.get(i) {
            let n = match request_size(req) {
                Ok(n) => n,
                Err(e) => {
                    out.set(i, Outcome::Rejected(e));
                    if let Some(f) = fixed.get_mut(i) {
                        *f = true;
                    }
                    i += 1;
                    continue;
                }
            };
            // Close the group first when it is full or pins a quarter of
            // the cache, or when this request's bytes would not fit the
            // ring behind it.
            let ring = self.ring.bytes();
            let fits_log = |e: &Self, n: usize| {
                e.log_used()
                    .saturating_add(e.group.entry_size_with(n) as u64)
                    <= ring
            };
            if g.len > 0
                && (g.len >= GROUP_MAX
                    || self.group.payload_len().saturating_add(n) > MAX_PAYLOAD
                    || self.cache.unsealed().saturating_mul(4) > self.cache.frames()
                    || !fits_log(self, n))
            {
                self.close(&mut g, now, &mut out)?;
                open = false;
            }
            // A request the log has no room for is still answered from
            // its receipt; it is refused only where it would apply.
            let mut no_room = None;
            if g.len == 0 {
                if self.group.entry_size_with(n) as u64 > ring {
                    no_room = Some(Error::Invalid(LOG_TOO_LARGE));
                } else if !fits_log(self, n) {
                    self.ring_refused = true;
                    no_room = Some(Error::Busy(BUSY_LOG_FULL));
                }
            }
            if !open {
                g.first_seq = self.published.commit_seq + 1;
                now = self.db.clock().wall_ms().max(self.published.now_ms);
                if let Err(e) = self.begin_group(g.first_seq) {
                    return Err(self.fail(e));
                }
                open = true;
                group_from = i;
            }
            let now_ms = u64::try_from(now).unwrap_or(0);
            let seq = g.first_seq + g.len as u64;
            let member = match self.admit(req, i, now_ms, no_room) {
                Ok(Admit::Answer(o)) => {
                    out.set(i, o);
                    i += 1;
                    continue;
                }
                Ok(Admit::Fixed(o)) => {
                    out.set(i, o);
                    if let Some(f) = fixed.get_mut(i) {
                        *f = true;
                    }
                    i += 1;
                    continue;
                }
                Ok(Admit::Apply(m)) => m,
                Err(e) if fatal(&e) => return Err(self.fail(e)),
                Err(e) => {
                    out.set(i, Outcome::Rejected(e));
                    i += 1;
                    continue;
                }
            };
            if let (Member::Txn(_), Request::Txn(t)) = (member, req) {
                // The program runs first; its record's size is known after.
                let refused = match self.prepare(t, i, seq, now_ms) {
                    Ok(size) => {
                        if g.len > 0
                            && (self.group.payload_len().saturating_add(size) > MAX_PAYLOAD
                                || !fits_log(self, size))
                        {
                            // Room only in a new group, whose clock its
                            // program must see: it runs again there.
                            self.close(&mut g, now, &mut out)?;
                            open = false;
                            continue;
                        }
                        if self.group.entry_size_with(size) as u64 > ring {
                            Some(Outcome::Rejected(Error::Invalid(LOG_TOO_LARGE)))
                        } else if !fits_log(self, size) {
                            self.ring_refused = true;
                            Some(Outcome::Rejected(Error::Busy(BUSY_LOG_FULL)))
                        } else {
                            None
                        }
                    }
                    Err(Stop::Abort(a)) => Some(Outcome::Aborted(a)),
                    Err(Stop::Error(e)) if fatal(&e) => return Err(self.fail(e)),
                    Err(Stop::Error(e)) => Some(Outcome::Rejected(e)),
                };
                if let Some(o) = refused {
                    // Nothing of it applied: the group goes on.
                    out.set(i, o);
                    i += 1;
                    continue;
                }
            }
            match self.apply_member(reqs, member, seq, now_ms, true, false) {
                Ok(()) => {
                    if let Some(slot) = g.list.get_mut(g.len) {
                        *slot = member;
                    }
                    if let Some(end) = g.ends.get_mut(g.len) {
                        *end = self.group.payload_len();
                    }
                    g.len += 1;
                    let o = match member {
                        Member::Fence(_) => Outcome::Absent,
                        Member::Txn(_) => {
                            if let Some(a) = self.answers_len.get_mut(i) {
                                *a = u16::try_from(self.run.result_len).ok();
                            }
                            Outcome::Committed(seq)
                        }
                        Member::Maintenance => Outcome::Committed(seq),
                    };
                    out.set(i, o);
                }
                Err(e) if fatal(&e) => return Err(self.fail(e)),
                Err(e) => {
                    // A fresh group and an empty queue give this
                    // transaction the entire respective allowance.
                    let full = match e {
                        Error::Busy(BUSY_TXN_CACHE | BUSY_GROUP_ALLOCS) => true,
                        Error::Busy(BUSY_RELEASES) => self.txn_queue_empty,
                        _ => false,
                    };
                    let refusal = if full && g.len == 0 && matches!(member, Member::Txn(_)) {
                        Outcome::Aborted(Abort::Footprint { call: 0 })
                    } else {
                        Outcome::Rejected(e)
                    };
                    out.set(i, refusal);
                    // A refusal before the request changed anything
                    // leaves the group as it was.
                    if self.txn_changed || self.writer.must_discard() {
                        match self.discard_and_reapply(&mut g, reqs, now_ms) {
                            Ok(()) => {}
                            Err(Error::Busy(_) | Error::Space) => {
                                // A second refusal, for room, of what
                                // applied once: something outside the group
                                // took it, as readers pinning the cache.
                                // Nothing of the group is durable or
                                // published, so it goes whole and its
                                // requests may be sent again.
                                if let Err(e) = self.abandon_group(&mut g) {
                                    return Err(self.fail(e));
                                }
                                self.retry_from(group_from, &fixed, &mut out);
                                return Ok(out);
                            }
                            // Anything else means a re-apply decided
                            // otherwise than the first pass: stop rather
                            // than have the client retry for ever.
                            Err(e) => return Err(self.fail(e)),
                        }
                    }
                }
            }
            i += 1;
        }
        if g.len > 0 {
            self.close(&mut g, now, &mut out)?;
        } else if open {
            // Nothing committed: nothing to undo but the mark.
            let discarded = self.discard_writer().and_then(|()| self.group_ended());
            if let Err(e) = discarded {
                return Err(self.fail(e));
            }
        }
        Ok(out)
    }

    /// The result of request `i` of the last [`run_group`] call: its
    /// program's when it committed, or a receipt's when it was answered
    /// from one, a resend's or a `Resolve`'s whose role holds every
    /// statement the receipt lists. Valid until the next call.
    ///
    /// [`run_group`]: Self::run_group
    pub fn answer_result(&self, i: usize) -> Option<&[u8]> {
        let len = usize::from((*self.answers_len.get(i)?)?);
        let at = i.checked_mul(MAX_RESULT)?;
        self.answers.get(at..at.checked_add(len)?)
    }

    /// Decide a request against the group's state before applying any
    /// of it: answered here, or a member to apply. An error refuses it
    /// with nothing changed.
    fn admit(
        &mut self,
        req: &Request<'_>,
        i: usize,
        now: u64,
        no_room: Option<Error>,
    ) -> Result<Admit, Error> {
        let epoch = self.store.superblock().store_epoch;
        match req {
            Request::Txn(t) => {
                if t.epoch != epoch {
                    return Ok(Admit::Fixed(Outcome::Aborted(Abort::EpochChanged)));
                }
                if t.expires_ms > now.saturating_add(DAY_MS) {
                    return Ok(Admit::Fixed(Outcome::Rejected(FAR_EXPIRY)));
                }
                // Looked up before the expiry is checked: a resend of a
                // committed operation is answered even past it.
                if t.op_id != NO_OP_ID {
                    let d = receipt::digest(t.role, &t.epoch, t.expires_ms, t.request);
                    if let Some(slot) = self.digests.get_mut(i) {
                        *slot = d;
                    }
                    if let Some(head) = self.receipt_head(t.role, &t.op_id)? {
                        // The digest covers the expiry; a fence's holds
                        // the one it fenced.
                        let o = match head.status {
                            Status::Abandoned if head.operation_expiry() != t.expires_ms => {
                                Outcome::Aborted(Abort::Mismatch)
                            }
                            Status::Abandoned => Outcome::Aborted(Abort::Abandoned),
                            Status::Committed if head.digest == d => {
                                self.copy_result(i, t.role, &t.op_id, &head)?;
                                Outcome::Committed(head.commit_seq)
                            }
                            Status::Committed => Outcome::Aborted(Abort::Mismatch),
                        };
                        return Ok(Admit::Answer(o));
                    }
                }
                if t.expires_ms < now {
                    return Ok(Admit::Answer(Outcome::Aborted(Abort::Expired)));
                }
                // Dropped unapplied: its program never runs. No deadline
                // reads no clock, as in `enter`.
                if t.deadline_ns != u64::MAX && self.db.clock().monotonic_ns() >= t.deadline_ns {
                    return Ok(Admit::Answer(Outcome::Aborted(Abort::Deadline { call: 0 })));
                }
                // No room for even its fixed record: refused unrun.
                if let Some(e) = no_room {
                    return Err(e);
                }
                Ok(Admit::Apply(Member::Txn(i)))
            }
            Request::Resolve(r) => {
                if r.epoch != epoch {
                    return Ok(Admit::Fixed(Outcome::Forgotten));
                }
                if r.expires_ms > now.saturating_add(DAY_MS) {
                    return Ok(Admit::Fixed(Outcome::Rejected(FAR_EXPIRY)));
                }
                if let Some(head) = self.receipt_head(r.role, &r.op_id)? {
                    // Another expiry is another operation's receipt: the
                    // asked one's was deleted, or the caller is wrong.
                    if head.operation_expiry() != r.expires_ms {
                        return Ok(Admit::Answer(if r.expires_ms > self.horizon_now()? {
                            Outcome::Aborted(Abort::Mismatch)
                        } else {
                            Outcome::Forgotten
                        }));
                    }
                    let o = match head.status {
                        Status::Abandoned => Outcome::Aborted(Abort::Abandoned),
                        Status::Committed => {
                            if (r.holds)(head.statements()) {
                                self.copy_result(i, r.role, &r.op_id, &head)?;
                            }
                            Outcome::Committed(head.commit_seq)
                        }
                    };
                    return Ok(Admit::Answer(o));
                }
                if r.expires_ms > self.horizon_now()? {
                    if let Some(e) = no_room {
                        return Err(e);
                    }
                    Ok(Admit::Apply(Member::Fence(i)))
                } else {
                    Ok(Admit::Answer(Outcome::Forgotten))
                }
            }
        }
    }

    /// Apply one member at `seq` and append its record to the group.
    /// On an error `txn_changed` says whether anything of it reached
    /// the trees or the free set.
    /// A transaction applies the write set its program left; `rerun`
    /// runs the program again first, as a re-applied group does.
    fn apply_member(
        &mut self,
        reqs: &[Request<'_>],
        member: Member,
        seq: u64,
        now: u64,
        guard: bool,
        rerun: bool,
    ) -> Result<(), Error> {
        if let (true, Member::Txn(i)) = (rerun, member) {
            let Some(Request::Txn(t)) = reqs.get(i) else {
                return Err(Error::Invalid("group member"));
            };
            // It passed once against this state: anything else now is a
            // program that is not deterministic.
            self.run_program(t, i, seq, now, false)
                .map_err(|s| match s {
                    Stop::Error(e) => e,
                    Stop::Abort(_) => REAPPLY_DIFFERS,
                })?;
        }
        self.txn_changed = false;
        {
            let free = self.db.free_set()?;
            self.txn_pending = free.pending_releases();
            self.txn_queue_empty = free.release_room() == free.release_cap();
        }
        self.group.begin_txn()?;
        let r = self.apply_member_ops(reqs, member, seq, now, guard);
        self.engine_ops = false;
        match r {
            Ok(()) => self.group.end_txn(),
            Err(e) => {
                self.group.abort_txn();
                Err(e)
            }
        }
    }

    fn apply_member_ops(
        &mut self,
        reqs: &[Request<'_>],
        member: Member,
        seq: u64,
        now: u64,
        guard: bool,
    ) -> Result<(), Error> {
        match member {
            Member::Txn(i) => {
                let Some(Request::Txn(t)) = reqs.get(i) else {
                    return Err(Error::Invalid("group member"));
                };
                // Lent out while the engine changes: an empty `Vec` or
                // overlay takes each place, allocating nothing.
                let ov = std::mem::take(&mut self.ov);
                let blobs = std::mem::take(&mut self.txn_blobs);
                let answers = std::mem::take(&mut self.answers);
                let r = self.apply_txn(t, i, seq, guard, &ov, &blobs, &answers);
                self.ov = ov;
                self.txn_blobs = blobs;
                self.answers = answers;
                r
            }
            Member::Fence(i) => {
                let Some(Request::Resolve(r)) = reqs.get(i) else {
                    return Err(Error::Invalid("group member"));
                };
                self.txn_leave = Leave::Full;
                // Later than any original could expire.
                let expires = now.saturating_add(DAY_MS);
                let fenced = receipt::fence_digest(r.expires_ms);
                let head = Head::new(Status::Abandoned, fenced, seq, expires, 0, &[], 0)?;
                self.write_receipt(r.role, &r.op_id, &head, &[], guard)
            }
            Member::Maintenance => self.apply_maintenance(guard),
        }
    }

    /// Apply a transaction's write set: blob changes, gains first, then
    /// tree drops, creations and rows in key order, then its receipt.
    #[allow(clippy::too_many_arguments)]
    fn apply_txn(
        &mut self,
        t: &TxnRequest<'_>,
        i: usize,
        seq: u64,
        guard: bool,
        ov: &Overlay,
        blobs: &[BlobChange],
        answers: &[u8],
    ) -> Result<(), Error> {
        let receipt = t.op_id != NO_OP_ID;
        self.txn_leave = Leave::of_txn(reclaims(ov, blobs), receipt);
        self.txn_tag = if receipt { need_tag(&t.op_id) } else { 0 };
        self.txn_guarded = 0;
        self.txn_ops = txn_ops(ov, blobs, self.remove_ops, receipt, self.run.result_len);
        self.txn_held = self.db.free_set()?.group_held();
        self.apply_blobs(blobs, seq, guard)?;
        for st in ov.trees() {
            if self.tree_now(st.tree)?.is_some() {
                self.apply_logged(Op::TreeDrop { tree: st.tree }, guard)?;
            }
        }
        for st in ov.trees() {
            if st.exists {
                let op = Op::TreeNew {
                    tree: st.tree,
                    kind: st.kind,
                };
                self.apply_logged(op, guard)?;
            }
        }
        for row in ov.rows() {
            let fresh = ov.tree(row.tree).is_some();
            let op = match row.value {
                Some(value) => Op::Put {
                    tree: row.tree,
                    key: row.key,
                    value,
                },
                // A tree new in this transaction holds no row to delete.
                None if fresh => continue,
                None => Op::Delete {
                    tree: row.tree,
                    key: row.key,
                },
            };
            self.apply_logged(op, guard)?;
        }
        if !receipt {
            return Ok(());
        }
        let len = self.run.result_len;
        let result = i
            .checked_mul(MAX_RESULT)
            .and_then(|at| answers.get(at..at.checked_add(len)?))
            .ok_or(Error::Invalid("answer"))?;
        let d = self.digests.get(i).copied().unwrap_or_default();
        let head = Head::new(
            Status::Committed,
            d,
            seq,
            t.expires_ms,
            t.schema_version,
            t.statements,
            len,
        )?;
        self.write_receipt(t.role, &t.op_id, &head, result, guard)?;
        // A need this request was refused for is served.
        if self.txn_tag != 0 {
            self.served(self.txn_tag);
        }
        Ok(())
    }

    /// Run request `i`'s program against the group's state on its first
    /// pass and check what it left: the record's size, within the
    /// transaction's payload, and its blob changes.
    fn prepare(&mut self, t: &TxnRequest<'_>, i: usize, seq: u64, now: u64) -> Result<usize, Stop> {
        self.run_program(t, i, seq, now, true)?;
        let size = self.record_size(t)?;
        let blobs = std::mem::take(&mut self.txn_blobs);
        let r = self.validate_blobs(&blobs, seq);
        self.txn_blobs = blobs;
        r?;
        Ok(size)
    }

    /// Run `t`'s program from scratch into the write set. On the first
    /// pass the deadline, the storage reads and the distinct pages bind,
    /// those pages pinned while it runs; a re-run, of what passed once,
    /// is held to the deterministic bounds alone.
    fn run_program(
        &mut self,
        t: &TxnRequest<'_>,
        i: usize,
        seq: u64,
        now: u64,
        first: bool,
    ) -> Result<(), Stop> {
        self.ov.clear();
        self.txn_blobs.clear();
        for c in self.cursors.iter_mut() {
            c.id = 0;
        }
        // Dropped on every way the run ends, unwinding included: its
        // frames are evictable again once it returns.
        let pin = first.then(|| self.cache.pin());
        let reads = match &pin {
            Some(pin) => Reads::pinned(MAX_READS, pin, self.cache.txn_pages()),
            None => Reads::unlimited(),
        };
        self.run = RunState {
            now_ms: now,
            commit_seq: seq,
            deadline_ns: if first { t.deadline_ns } else { u64::MAX },
            reads,
            answer: i,
            trees: self.trees,
            next_cursor: self.run.next_cursor,
            ..RunState::new()
        };
        let program = t.program;
        let r = program.run(&mut Tx { access: self });
        for c in self.cursors.iter_mut() {
            c.id = 0;
        }
        if first {
            self.pages = self.run.reads.pages();
        }
        // Directory loads outside the program are the engine's own.
        self.run.reads = Reads::unlimited();
        drop(pin);
        match self.run.stop.or(r.err()) {
            None => Ok(()),
            Some(s) => Err(self.halt(s)),
        }
    }

    /// The log bytes of the record the write set makes, as
    /// [`Self::apply_txn`] writes it, and at most its receipt's and blob
    /// links': within the transaction payload or `Budget`.
    fn record_size(&mut self, t: &TxnRequest<'_>) -> Result<usize, Stop> {
        let budget = Stop::Abort(Abort::Budget {
            call: self.run.call,
        });
        let mut n = TXN_FIXED;
        let mut k = 0;
        while let Some(st) = self.ov.trees().get(k).copied() {
            k += 1;
            if self.tree_now(st.tree)?.is_some() {
                n += 5;
            }
            if st.exists {
                n += 6;
            }
        }
        for row in self.ov.rows() {
            let op = match row.value {
                Some(value) => Op::Put {
                    tree: row.tree,
                    key: row.key,
                    value,
                },
                None if self.ov.tree(row.tree).is_some() => continue,
                None => Op::Delete {
                    tree: row.tree,
                    key: row.key,
                },
            };
            n = n.saturating_add(op.encoded_len().ok_or(budget)?);
        }
        if !self.txn_blobs.is_empty() {
            n = n.saturating_add(BLOBS_TREE_LEN);
        }
        for change in &self.txn_blobs {
            n = n.saturating_add(match change {
                BlobChange::Add(add) => add.log_len(),
                BlobChange::Remove(_) => blob::REF_LEN,
            });
        }
        if t.op_id != NO_OP_ID {
            let len = self.run.result_len;
            let result = self
                .run
                .answer
                .checked_mul(MAX_RESULT)
                .and_then(|at| self.answers.get(at..at.checked_add(len)?))
                .unwrap_or_default();
            let head = Head::new(
                Status::Committed,
                [0; 32],
                0,
                t.expires_ms,
                t.schema_version,
                t.statements,
                len,
            )?;
            let rows = receipt::Rows::new(t.role, &t.op_id, &head, result)?;
            n = n
                .saturating_add(receipt::TREES_LEN)
                .saturating_add(rows.encoded_len());
        }
        if n > MAX_TXN_PAYLOAD {
            return Err(budget);
        }
        Ok(n)
    }

    /// Apply one op and append it to the open record.
    fn apply_logged(&mut self, op: Op<'_>, guard: bool) -> Result<(), Error> {
        self.apply_op(op, guard)?;
        self.txn_changed = true;
        self.group.push_op(&op)
    }

    /// Put a receipt's rows, creating the receipt trees first if this
    /// is the store's first receipt.
    fn write_receipt(
        &mut self,
        role: u16,
        op_id: &[u8; 16],
        head: &Head,
        result: &[u8],
        guard: bool,
    ) -> Result<(), Error> {
        self.engine_ops = true;
        for tree in [RECEIPTS, RECEIPT_EXPIRY] {
            if self.tree_now(tree)?.is_none() {
                self.apply_logged(Op::TreeNew { tree, kind: 0 }, guard)?;
            }
        }
        let rows = receipt::Rows::new(role, op_id, head, result)?;
        rows.each(|op| self.apply_logged(op, guard))
    }

    /// Apply a transaction's blob references: gains, each a link of a
    /// new blob or a give-back of a duplicate's extents and a reference,
    /// then losses (DESIGN.md §11).
    fn apply_blobs(&mut self, blobs: &[BlobChange], seq: u64, guard: bool) -> Result<(), Error> {
        let gains = blobs.iter().any(|b| matches!(b, BlobChange::Add(_)));
        if gains && self.tree_now(BLOBS)?.is_none() {
            self.engine_ops = true;
            self.apply_logged(
                Op::TreeNew {
                    tree: BLOBS,
                    kind: 0,
                },
                guard,
            )?;
        }
        for change in blobs {
            if let BlobChange::Add(add) = change {
                self.add_blob(add, seq, guard)?;
            }
        }
        for change in blobs {
            if let BlobChange::Remove(id) = change {
                self.apply_logged(Op::BlobRef { id, delta: -1 }, guard)?;
            }
        }
        Ok(())
    }

    fn add_blob(&mut self, add: &BlobAdd, seq: u64, guard: bool) -> Result<(), Error> {
        let mut runs = [0u8; MAX_RUNS * RUN_LEN];
        let mut hashes = std::mem::take(&mut self.link_hashes);
        let r = match self
            .db
            .uploads_take(add, seq, self.group_ns, &mut runs, &mut hashes)
        {
            Ok((taken, nr, nh)) => {
                // Taken: a discard must hand the ticket back.
                self.txn_changed = true;
                match (runs.get(..nr), hashes.get(..nh)) {
                    (Some(runs), Some(h)) => self.link_taken(add, taken, runs, h, guard),
                    _ => Err(Error::Invalid("blob link buffer")),
                }
            }
            Err(e) => Err(e),
        };
        self.link_hashes = hashes;
        r
    }

    fn link_taken(
        &mut self,
        add: &BlobAdd,
        taken: Taken,
        runs: &[u8],
        hashes: &[u8],
        guard: bool,
    ) -> Result<(), Error> {
        let id = add.id();
        if taken == Taken::Fresh {
            if self.blob_head(id)?.is_some() {
                // Already stored: the upload's extents go back, unseen by
                // the client, which cannot tell the two cases apart.
                let mut free = self.db.free_set()?;
                for r in runs.chunks(RUN_LEN) {
                    let run = Run::decode(r).ok_or(Error::Invalid("blob extents"))?;
                    free.give_back(run.start, run.blocks)?;
                }
            } else {
                let length = add.length();
                self.apply_logged(
                    Op::BlobLink {
                        id,
                        length,
                        runs,
                        hashes,
                    },
                    guard,
                )?;
                self.linked_bytes = self.linked_bytes.saturating_add(length);
                self.group_linked = self.group_linked.saturating_add(length);
            }
        }
        self.apply_logged(Op::BlobRef { id, delta: 1 }, guard)
    }

    /// The manifest head of blob `id` in the group's state.
    fn blob_head(&mut self, id: &[u8; 32]) -> Result<Option<blob::Head>, Error> {
        let Some(root) = self.tree_now(BLOBS)? else {
            return Ok(None);
        };
        self.writer
            .get(root, &blob::key(id, 0), blob::Head::decode)?
            .transpose()
    }

    /// The root of `tree` in the group's state, `None` if it does not
    /// exist.
    fn tree_now(&mut self, tree: u32) -> Result<Option<Root>, Error> {
        Ok(match self.touch(tree)? {
            Some(i) => self
                .touched
                .get(i)
                .filter(|t| t.exists)
                .map(|t| t.info.root),
            None => None,
        })
    }

    /// The head of the receipt for (`role`, `op_id`) in the group's
    /// state.
    fn receipt_head(&mut self, role: u16, op_id: &[u8; 16]) -> Result<Option<Head>, Error> {
        let Some(root) = self.tree_now(RECEIPTS)? else {
            return Ok(None);
        };
        self.writer
            .get(root, &receipt::key(role, op_id, 0), Head::decode)?
            .transpose()
    }

    /// The receipt horizon in the group's state: 0 before maintenance
    /// deleted anything.
    fn horizon_now(&mut self) -> Result<u64, Error> {
        let Some(root) = self.tree_now(RECEIPTS)? else {
            return Ok(0);
        };
        Ok(self
            .writer
            .get(root, &receipt::HORIZON_KEY, receipt::decode_horizon)?
            .transpose()?
            .unwrap_or(0))
    }

    /// Copy a receipt's result into request `i`'s answer.
    fn copy_result(
        &mut self,
        i: usize,
        role: u16,
        op_id: &[u8; 16],
        head: &Head,
    ) -> Result<(), Error> {
        let root = self.tree_now(RECEIPTS)?.ok_or(Error::Invalid("receipts"))?;
        let base = i.checked_mul(MAX_RESULT).ok_or(Error::Invalid("answer"))?;
        let len = usize::from(head.result_len);
        let bad = Error::corrupt("receipt result", crate::error::Corrupt::NO_BLOCK);
        for (p, at) in (1u8..).zip((0..len).step_by(receipt::CHUNK)) {
            let want = receipt::CHUNK.min(len - at);
            let dst = self
                .answers
                .get_mut(base + at..base + at + want)
                .ok_or(Error::Invalid("answer"))?;
            let k = receipt::key(role, op_id, p);
            let copied = self.writer.get(root, &k, |v| {
                if v.len() == want {
                    dst.copy_from_slice(v);
                    true
                } else {
                    false
                }
            })?;
            if copied != Some(true) {
                return Err(bad);
            }
        }
        if let Some(slot) = self.answers_len.get_mut(i) {
            *slot = Some(head.result_len);
        }
        Ok(())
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
        {
            // In the same hold: no upload sees the claim of a group that
            // can no longer be discarded.
            let mut free = self.db.free_set()?;
            self.writer.end_group(&mut free)?;
            free.clear_claim();
        }
        let seal = Seal {
            lsn: self.next_lsn,
            prev: self.chain,
            store_epoch: self.store.superblock().store_epoch,
            first_seq: g.first_seq,
            now_ms: now,
        };
        let (entry, header) = self.group.seal(&seal)?;
        // The end is a `u64` before anything is written (DESIGN.md §3).
        let end = self
            .next_lsn
            .checked_add(header.size64())
            .ok_or(Error::Invalid("log position"))?;
        self.ring
            .write(self.store.storage(), self.next_lsn, entry)?;
        self.db.sync_all()?;
        self.next_lsn = end;
        self.chain = header.checksum;
        self.publish(header.last_seq(), directory, now)?;
        self.publish_end()?;
        self.group_ended()
    }

    /// The open group committed or was discarded: uploads need no
    /// longer leave it room, and its tickets are spent or free again.
    fn group_ended(&mut self) -> Result<(), Error> {
        self.db.free_set()?.clear_claim();
        self.db.uploads_group_end()
    }

    /// Make the group's state the one new snapshots see: one swap under
    /// the shared mutex, after the group is durable.
    fn publish(&mut self, commit_seq: u64, directory: Root, now_ms: i64) -> Result<(), Error> {
        self.published = Published {
            commit_seq,
            directory,
            now_ms,
            trees: self.trees,
        };
        self.db.publish(self.published)?;
        self.clear_touched();
        self.changed_trees = 0;
        self.trees_start = self.trees;
        self.group.clear();
        Ok(())
    }

    fn clear_touched(&mut self) {
        self.touched.clear();
        self.touched_ix.clear();
    }

    /// Discard the writer's group, its free-set changes included.
    fn discard_writer(&mut self) -> Result<(), Error> {
        self.linked_bytes = self.linked_bytes.saturating_sub(self.group_linked);
        self.group_linked = 0;
        {
            let mut free = self.db.free_set()?;
            self.writer.discard_group(&mut free)?;
        }
        // After the free set rolled back its links and give-backs.
        self.db.uploads_rollback()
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
        self.group_ns = self.db.clock().monotonic_ns();
        self.group_linked = 0;
        let mut free = self.db.free_set()?;
        free.clear_claim();
        self.writer.begin(&mut free, first_seq)
    }

    /// Discard the open group whole: the trees, the free set, the
    /// claim and the tickets are as they were when it began.
    fn abandon_group(&mut self, g: &mut Members) -> Result<(), Error> {
        self.discard_writer()?;
        self.restart_trees();
        g.len = 0;
        self.group_ended()
    }

    /// Answer every request from `from` on retryably: each outcome was
    /// judged against the abandoned group's state, or not given yet.
    /// Answers no state decided stand: refusals of a request's own size,
    /// another epoch and an expiry over 24 h ahead.
    fn retry_from(&mut self, from: usize, fixed: &[bool], out: &mut GroupOutcome) {
        let retry = Outcome::Rejected(Error::Busy(BUSY_GROUP_RETRY));
        for k in from..out.len {
            if fixed.get(k) != Some(&true) {
                out.set(k, retry);
                if let Some(a) = self.answers_len.get_mut(k) {
                    *a = None;
                }
            }
        }
    }

    /// The touched trees, the tree count and the open record as at the
    /// group's start, its writer state discarded.
    fn restart_trees(&mut self) {
        for t in self.touched.iter_mut() {
            t.info = t.start;
            t.exists = t.start_exists;
            t.changed = false;
        }
        self.changed_trees = 0;
        self.trees = self.trees_start;
        self.group.clear();
    }

    /// Discard the group's changes, then apply its other members again,
    /// their programs run again from scratch. Each must write and answer
    /// what it did the first time.
    fn discard_and_reapply(
        &mut self,
        g: &mut Members,
        reqs: &[Request<'_>],
        now: u64,
    ) -> Result<(), Error> {
        #[cfg(test)]
        {
            self.discards += 1;
        }
        for k in 0..g.len {
            let len = match g.list.get(k) {
                Some(Member::Txn(i)) => {
                    self.answers_len.get(*i).copied().flatten().map(usize::from)
                }
                _ => None,
            };
            let d = self.member_digest(g, k, len);
            if let Some(slot) = self.reapplied.get_mut(k) {
                *slot = d;
            }
        }
        self.discard_writer()?;
        self.restart_trees();
        self.writer.begin(&mut *self.db.free_set()?, g.first_seq)?;
        for k in 0..g.len {
            let member = *g.list.get(k).ok_or(Error::Invalid("group member"))?;
            // They applied once against the same state, and nothing an
            // upload does meanwhile decides them (DESIGN.md §11); a
            // refusal now came from outside, as readers pinning the
            // cache, and the caller abandons the group.
            self.apply_member(reqs, member, g.first_seq + k as u64, now, true, true)?;
            if let Some(end) = g.ends.get_mut(k) {
                *end = self.group.payload_len();
            }
            let len = matches!(member, Member::Txn(_)).then_some(self.run.result_len);
            if Some(&self.member_digest(g, k, len)) != self.reapplied.get(k) {
                return Err(REAPPLY_DIFFERS);
            }
        }
        Ok(())
    }

    /// What member `k` of `g` wrote to the group's record and, for a
    /// transaction whose result is `len` bytes, answered.
    fn member_digest(&self, g: &Members, k: usize, len: Option<usize>) -> H128 {
        let start = k
            .checked_sub(1)
            .and_then(|j| g.ends.get(j).copied())
            .unwrap_or(0);
        let end = g.ends.get(k).copied().unwrap_or(start);
        let record = self
            .group
            .bytes()
            .get(HEADER + start..HEADER + end)
            .unwrap_or_default();
        let result = match (g.list.get(k), len) {
            (Some(Member::Txn(i)), Some(len)) => i
                .checked_mul(MAX_RESULT)
                .and_then(|at| self.answers.get(at..at.checked_add(len)?))
                .unwrap_or_default(),
            _ => &[],
        };
        H128::of_parts(&[record, result])
    }

    /// Check a transaction's blob references before applying any of it:
    /// every ticket usable by it, every blob it loses a reference to
    /// present with that many to lose.
    fn validate_blobs(&mut self, blobs: &[BlobChange], seq: u64) -> Result<(), Error> {
        for change in blobs {
            if let BlobChange::Add(add) = change {
                self.db.uploads_check(add, seq, self.group_ns)?;
            }
        }
        let mut order = std::mem::take(&mut self.blob_order);
        let r = self.balance_blobs(blobs, &mut order);
        self.blob_order = order;
        r
    }

    /// Each id's balance once: the changes' positions sorted by id, so
    /// 1,024 changes take some 10,000 comparisons, and the manifests
    /// are read in key order.
    fn balance_blobs(&mut self, blobs: &[BlobChange], order: &mut [u16]) -> Result<(), Error> {
        let order = order
            .get_mut(..blobs.len())
            .ok_or(Error::Invalid("blob changes"))?;
        for (i, o) in order.iter_mut().enumerate() {
            *o = u16::try_from(i).map_err(|_| Error::Invalid("blob changes"))?;
        }
        let at = |i: &u16| blobs.get(usize::from(*i)).map(BlobChange::id);
        order.sort_unstable_by(|a, b| at(a).cmp(&at(b)));
        let mut changes = order.iter().filter_map(|i| blobs.get(usize::from(*i)));
        let mut next = changes.next();
        while let Some(first) = next {
            let id = first.id();
            let (mut gained, mut lost) = (0u64, 0u64);
            while let Some(change) = next.filter(|c| c.id() == id) {
                match change {
                    BlobChange::Add(_) => gained += 1,
                    BlobChange::Remove(_) => lost += 1,
                }
                next = changes.next();
            }
            if lost == 0 {
                continue;
            }
            let refs = self.blob_head(id)?.map_or(0, |h| h.refs);
            if refs.saturating_add(gained) < lost {
                return Err(Error::Invalid("blob reference not held"));
            }
        }
        Ok(())
    }

    /// A tree a transaction's program may read or write: a client's,
    /// existing after the transaction's creations and drops so far.
    /// `true` with an empty root for one the transaction created, whose
    /// rows are all in the write set.
    fn txn_tree(&mut self, tree: u32) -> Result<(bool, Root), Error> {
        if tree == DIRECTORY {
            return Err(Error::Invalid("the directory is the engine's"));
        }
        if tree == RECEIPTS || tree == RECEIPT_EXPIRY {
            return Err(Error::Invalid("the receipts are the engine's"));
        }
        if tree == BLOBS {
            return Err(Error::Invalid("the blobs tree is the engine's"));
        }
        if let Some(st) = self.ov.tree(tree) {
            if !st.exists {
                return Err(Error::Invalid("unknown tree"));
            }
            return Ok((true, Root::EMPTY));
        }
        match self.tree_now(tree)? {
            Some(root) => Ok((false, root)),
            None => Err(Error::Invalid("unknown tree")),
        }
    }

    /// Whether `tree` exists after the running transaction's creations
    /// and drops so far.
    fn exists_now(&mut self, tree: u32) -> Result<bool, Error> {
        if let Some(st) = self.ov.tree(tree) {
            return Ok(st.exists);
        }
        Ok(self.tree_now(tree)?.is_some())
    }

    /// The group's entry for `tree`, loaded from the published
    /// directory on first touch; `None` if it has none and the directory
    /// does not hold it.
    fn touch(&mut self, tree: u32) -> Result<Option<usize>, Error> {
        if let Some(i) = self.touched_ix.get(tree) {
            return Ok(Some(i as usize));
        }
        // A running program's storage reads include the directory's.
        let found = btree::get_within(
            self.cache,
            self.published.directory,
            &dir_key(tree),
            Some(&self.run.reads),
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
        td_alloc::push_in(
            &td_alloc::Alloc::new(0),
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

    /// Refuse an op that could leave too little: half the cache pinned
    /// by the group's pages, or not enough blocks and release-queue room
    /// for the op, the directory updates the group owes, and a
    /// checkpoint after it, and, unless the transaction only deletes and
    /// drops, the space reserve beyond them (DESIGN.md §6).
    fn guard(&mut self, blocks: u64, releases: u64) -> Result<(), Error> {
        #[cfg(test)]
        {
            if let Some(hook) = self.hook {
                hook(self.guards);
            }
            self.guards += 1;
        }
        self.txn_guarded = self.txn_guarded.saturating_add(1);
        let pinned = self.cache.unsealed() as u64;
        if pinned.saturating_add(blocks) > self.cache.frames() as u64 / 2 {
            return Err(Error::Busy(BUSY_TXN_CACHE));
        }
        let mut free = self.db.free_set()?;
        // One directory put per changed tree, this op's included.
        let owed = self.changed_trees + 1;
        let need_blocks = self
            .checkpoint_need
            .saturating_add(owed.saturating_mul(OP_BLOCKS))
            .saturating_add(blocks)
            .saturating_add(self.txn_leave.of(self.reserve));
        let need_releases = self
            .checkpoint_need
            .saturating_add(owed.saturating_mul(OP_RELEASES))
            .saturating_add(releases);
        if let Err(e) = self.keep_room(&free, need_blocks, need_releases, !self.txn_queue_empty) {
            // What the group holds comes back with the refusal: the
            // need is of free blocks before it, as a request sent again
            // finds them (DESIGN.md §16, "Growth").
            let held = free.group_held();
            drop(free);
            // A refusal for space asks for a growth of what it lacked,
            // and of what the ops after this one may take: as much as
            // each before it took, rounded up, at most an op's bound,
            // so that the request passes when sent again.
            if matches!(e, Error::Space | Error::Busy(BUSY_SPACE_WAIT)) {
                let leave = self.txn_leave;
                let before = self.txn_guarded.saturating_sub(1);
                let per_op = match before {
                    0 => 0,
                    n => held
                        .saturating_sub(self.txn_held)
                        .div_ceil(n)
                        .clamp(1, PUT_BLOCKS),
                };
                let rest = self
                    .txn_ops
                    .saturating_sub(self.txn_guarded)
                    .saturating_mul(per_op);
                let need = Need {
                    base: need_blocks
                        .saturating_sub(leave.of(self.reserve))
                        .saturating_add(held)
                        .saturating_add(rest),
                    leave,
                    waiting: e != Error::Space,
                    from: self.txn_tag,
                };
                self.note_refused(Needs {
                    all: need,
                    least: need,
                });
            }
            return Err(e);
        }
        let allocs = owed.saturating_mul(OP_BLOCKS).saturating_add(blocks);
        if (free.group_alloc_room() as u64) < allocs {
            return Err(Error::Busy(BUSY_GROUP_ALLOCS));
        }
        // Counted on under this lock: uploads leave it, so the op still
        // finds it when it allocates, and so does a re-applied group.
        free.raise_claim(need_blocks);
        Ok(())
    }

    /// Refuse unless `free` has `blocks` available and room for
    /// `releases`, each counting a checkpoint's own need: what every
    /// write keeps so that a checkpoint can always run.
    fn keep_room(
        &mut self,
        free: &FreeSet,
        blocks: u64,
        releases: u64,
        press_queue: bool,
    ) -> Result<(), Error> {
        if free.available() < blocks {
            if self.txn_pending > 0 {
                self.db.press();
            }
            return Err(if self.txn_pending > 0 {
                Error::Busy(BUSY_SPACE_WAIT)
            } else {
                Error::Space
            });
        }
        if (free.release_room() as u64) < releases {
            // A transaction that filled an empty queue cannot benefit
            // from a checkpoint. Do not revoke a hold for it.
            if press_queue {
                self.db.press_queue();
            }
            return Err(Error::Busy(BUSY_RELEASES));
        }
        Ok(())
    }

    /// What a checkpoint needs of the free set, blocks and releases.
    pub(crate) fn checkpoint_need(&self) -> u64 {
        self.checkpoint_need
    }

    /// Hold every write to a checkpoint needing `n`, for a test to reach
    /// a reserve real groups keep well clear of.
    #[cfg(test)]
    pub(crate) fn set_checkpoint_need(&mut self, n: u64) {
        self.checkpoint_need = n;
    }

    fn touched_mut(&mut self, i: usize) -> Result<&mut Touched, Error> {
        self.touched
            .get_mut(i)
            .ok_or(Error::Invalid("touched tree"))
    }

    /// Mark tree `i` changed by the group, and the running member as
    /// having changed it: an op nested in another (a manifest's rows
    /// under a `BlobRef`) changes the trees before its outer op is
    /// logged, and a refusal after it must discard the group.
    fn mark_changed(&mut self, i: usize) -> Result<(), Error> {
        self.txn_changed = true;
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
                    self.guard(btree::put_blocks(key.len(), value.len()), OP_RELEASES)?;
                }
                self.writer.set_tree(tree);
                let old = self.writer.value_len(t.info.root, key)?;
                let used = self.db.free_set()?.used();
                let root = self
                    .writer
                    .put(&mut *self.db.free_set()?, t.info.root, key, value)?;
                let delta = self.db.free_set()?.used().wrapping_sub(used);
                let gained = (key.len() + value.len()) as u64;
                let pages = overflow_pages(key.len(), value.len()) as u64;
                let entry = self.touched_mut(i)?;
                entry.info.root = root;
                entry.info.pages = entry.info.pages.wrapping_add(delta);
                match old {
                    Some(old) => {
                        let lost = (key.len() + old) as u64;
                        entry.info.bytes = entry.info.bytes.saturating_sub(lost) + gained;
                        let gone = overflow_pages(key.len(), old) as u64;
                        entry.info.overflow = entry.info.overflow.saturating_sub(gone) + pages;
                    }
                    None => {
                        entry.info.rows += 1;
                        entry.info.bytes += gained;
                        entry.info.overflow += pages;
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
                let old = self.writer.value_len(t.info.root, key)?;
                let used = self.db.free_set()?.used();
                let (root, existed) =
                    self.writer
                        .delete(&mut *self.db.free_set()?, t.info.root, key)?;
                let delta = self.db.free_set()?.used().wrapping_sub(used);
                let entry = self.touched_mut(i)?;
                entry.info.root = root;
                entry.info.pages = entry.info.pages.wrapping_add(delta);
                if let (true, Some(old)) = (existed, old) {
                    entry.info.rows = entry.info.rows.saturating_sub(1);
                    entry.info.bytes = entry.info.bytes.saturating_sub((key.len() + old) as u64);
                    let gone = overflow_pages(key.len(), old) as u64;
                    entry.info.overflow = entry.info.overflow.saturating_sub(gone);
                }
                self.mark_changed(i)
            }
            Op::TreeNew { tree, kind } => {
                // The engine creates its own trees, and replay them; no
                // other reserved id is ever created.
                if !creatable(tree) && !(self.engine_ops && engine_tree(tree)) {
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
            Op::BlobLink {
                id,
                length,
                runs,
                hashes,
            } => {
                blob::check_link(length, runs, hashes)?;
                let (_, t) = self.existing(BLOBS)?;
                if self
                    .writer
                    .get(t.info.root, &blob::key(id, 0), |_| ())?
                    .is_some()
                {
                    return Err(Error::Invalid("blob exists"));
                }
                self.txn_changed = true;
                {
                    let mut free = self.db.free_set()?;
                    for r in runs.chunks(RUN_LEN) {
                        let run = Run::decode(r).ok_or(Error::Invalid("blob extents"))?;
                        free.link(run.start, run.blocks)?;
                    }
                }
                blob::each_row(id, length, 0, runs, hashes, |key, value| {
                    self.apply_op(
                        Op::Put {
                            tree: BLOBS,
                            key,
                            value,
                        },
                        guard,
                    )
                })
            }
            Op::BlobRef { id, delta } => {
                let (_, t) = self.existing(BLOBS)?;
                let mut v = [0u8; INLINE_MAX];
                let key = blob::key(id, 0);
                let len = self
                    .writer
                    .get(t.info.root, &key, |x| {
                        v.get_mut(..x.len()).map(|d| {
                            d.copy_from_slice(x);
                            x.len()
                        })
                    })?
                    .flatten()
                    .ok_or(Error::Invalid("blob not stored"))?;
                let old = v.get(..len).ok_or(Error::Invalid("blob manifest"))?;
                let head = blob::Head::decode(old)?;
                let refs = head
                    .refs
                    .checked_add_signed(i64::from(delta))
                    .ok_or(Error::Invalid("blob reference not held"))?;
                if guard && delta < 0 {
                    // A transaction's lost reference: its estimate in
                    // `txn_ops` becomes the guards it makes, a put's or
                    // a last reference's, one a manifest row and two.
                    let will = if refs > 0 {
                        1
                    } else {
                        (head.parts() as u64).saturating_add(2)
                    };
                    self.txn_ops = self
                        .txn_ops
                        .saturating_sub(self.remove_ops)
                        .saturating_add(will);
                }
                if refs > 0 {
                    let mut out = [0u8; INLINE_MAX];
                    let n = blob::with_refs(old, refs, &mut out)?;
                    let value = out.get(..n).ok_or(Error::Invalid("blob manifest"))?;
                    return self.apply_op(
                        Op::Put {
                            tree: BLOBS,
                            key: &key,
                            value,
                        },
                        guard,
                    );
                }
                // The last reference: the rows go, and the extents are
                // released at this commit.
                if guard {
                    self.guard(0, head.n as u64)?;
                }
                for p in 0..head.parts() {
                    let part = u8::try_from(p).map_err(|_| Error::Invalid("blob manifest"))?;
                    let key = blob::key(id, part);
                    self.apply_op(
                        Op::Delete {
                            tree: BLOBS,
                            key: &key,
                        },
                        guard,
                    )?;
                }
                // The deletes may have released pages into the room
                // checked above: check the extents' again.
                if guard {
                    self.guard(0, head.n as u64)?;
                }
                let commit = self.writer.commit();
                let mut free = self.db.free_set()?;
                for r in head.runs() {
                    free.release(r.start, r.blocks, commit, 0)?;
                }
                Ok(())
            }
            Op::TreeDrop { tree } => {
                let (i, t) = self.existing(tree)?;
                // Its pages go to the bulk release, not the queue.
                if guard {
                    self.guard(0, 0)?;
                }
                self.txn_changed = true;
                self.drop_pages(t.info.root, t.info.overflow > 0)?;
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
    /// can be dropped. Only internal pages are read, and the leaves of
    /// a tree holding `overflow` values, for their pages; post-order,
    /// so a parent is read before it is retired.
    fn drop_pages(&mut self, root: Root, overflow: bool) -> Result<(), Error> {
        if root.is_empty() {
            return Ok(());
        }
        let commit = self.writer.commit();
        let mut stack = [(Pointer::NULL, 0usize, 0usize); MAX_HEIGHT];
        let mut depth: usize = 0;
        let top = usize::from(root.height) - 1;
        if top == 0 {
            return self.retire_leaf(root.ptr, commit, overflow);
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
                        self.retire_leaf(c, commit, overflow)?;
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

    /// [`retire`](Self::retire) a leaf, and with `overflow` the overflow
    /// pages its cells name: the group's own, unsealed, freed at once,
    /// sealed ones released as the leaf is.
    fn retire_leaf(&mut self, ptr: Pointer, commit: u64, overflow: bool) -> Result<(), Error> {
        if overflow {
            let leaf = self.scratch.first_mut().ok_or(Error::Invalid("scratch"))?;
            if unsealed_ptr(ptr) {
                self.cache.read_unsealed(ptr.address, |b| *leaf = *b)?;
            } else {
                self.cache.read(ptr, Kind::Leaf, |b| *leaf = *b)?;
            }
            let n = Node::decode(leaf)?;
            if !n.is_leaf() {
                return Err(Error::corrupt("tree level", n.address()));
            }
            // A page of the group is freed unwritten, a sealed one
            // released as the leaf is.
            for i in 0..n.count() {
                let mut ptrs = [Pointer::NULL; OVERFLOW_PAGES];
                let pages = {
                    let leaf = self.scratch.first().ok_or(Error::Invalid("scratch"))?;
                    match Node::decode(leaf)?.entry(i)? {
                        Entry::Inline(_) => 0,
                        Entry::Overflow(o) => {
                            for (j, p) in ptrs.iter_mut().enumerate().take(o.pages()) {
                                *p = o
                                    .page(j)
                                    .ok_or(Error::corrupt("overflow pointer", ptr.address))?;
                            }
                            o.pages()
                        }
                    }
                };
                for &p in ptrs.iter().take(pages) {
                    self.retire(p, commit)?;
                }
            }
        }
        self.retire(ptr, commit)
    }

    fn retire(&mut self, ptr: Pointer, commit: u64) -> Result<(), Error> {
        if unsealed_ptr(ptr) {
            self.cache.discard(ptr.address)?;
            self.db.free_set()?.free_unreferenced(ptr.address, 1)
        } else {
            self.db.free_set()?.release_bulk(ptr.address, commit)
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
        #[cfg(test)]
        if std::mem::take(&mut self.seal_fault) {
            self.cache.flush_dirty()?;
            return Err(Error::Busy(BUSY_CACHE));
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
                    .put(&mut *self.db.free_set()?, dir, &key, &t.info.encode())?;
            } else if t.in_dir {
                dir = self.writer.delete(&mut *self.db.free_set()?, dir, &key)?.0;
            }
            // Sealed frames can be evicted; the next update copies them,
            // which the guard's blocks and releases per owed update cover.
            if self.cache.unsealed() >= self.dir_seal_pins {
                dir = self.writer.seal_group(dir)?;
            }
        }
        self.writer.seal_group(dir)
    }

    // ---- receipt maintenance ----

    /// The head of the receipt for (`role`, `op_id`) in the published
    /// state, so that the server can answer a resend before it runs the
    /// statements again. [`run_group`](Self::run_group) decides again
    /// against the newest state. A fence's `expires_ms` is its own; the
    /// operation it fences is [`Head::operation_expiry`]'s.
    pub fn receipt(&self, role: u16, op_id: &[u8; 16]) -> Result<Option<Head>, Error> {
        self.live()?;
        if role == 0 {
            return Err(Error::Invalid("role 0"));
        }
        let Some(info) = self.tree_info(RECEIPTS)? else {
            return Ok(None);
        };
        btree::get(
            self.cache,
            info.root,
            &receipt::key(role, op_id, 0),
            Head::decode,
        )?
        .transpose()
    }

    /// The receipt horizon of the published state (DESIGN.md §12).
    pub fn receipt_horizon(&self) -> Result<u64, Error> {
        let Some(info) = self.tree_info(RECEIPTS)? else {
            return Ok(0);
        };
        Ok(btree::get(
            self.cache,
            info.root,
            &receipt::HORIZON_KEY,
            receipt::decode_horizon,
        )?
        .transpose()?
        .unwrap_or(0))
    }

    /// Whether a receipt is an hour past its expiry, so that
    /// [`maintain`](Self::maintain) would delete it. Dead roles'
    /// receipts are the caller's to know about.
    pub fn needs_maintenance(&self) -> Result<bool, Error> {
        self.live()?;
        let Some(info) = self.tree_info(RECEIPT_EXPIRY)? else {
            return Ok(false);
        };
        let now = self.store_now();
        let mut due = Ok(false);
        let mut c = Cursor::new(info.root, Direction::Forward, Start::Edge)?;
        let mut b = Budget { rows: 1, pages: 8 };
        c.next(self.cache, &mut b, |k, _| {
            due = receipt::parse_expiry_key(k).map(|(e, ..)| e.saturating_add(GRACE_MS) <= now);
            false
        })?;
        due
    }

    /// The store clock now, as group commits read it.
    fn store_now(&self) -> u64 {
        let now = self.db.clock().wall_ms().max(self.published.now_ms);
        u64::try_from(now).unwrap_or(0)
    }

    /// One bounded maintenance step (DESIGN.md §12), run between client
    /// groups as a group of its own: delete, in expiry order, at most
    /// 1,024 receipts an hour past their expiry, recording the horizon
    /// in the same commit, then, within the same bound, receipts of the
    /// `dead_roles`. Refusals change nothing; an I/O failure is fatal.
    ///
    /// A dead role's receipts go whatever their expiry and do not move
    /// the horizon, so a `Resolve` under that role could answer `Absent`
    /// for an operation that committed. That is safe only because the
    /// server never admits a dead role again: role ids are not reused
    /// (DESIGN.md §12), and the caller must pass only such ids.
    pub fn maintain(&mut self, dead_roles: &[u16]) -> Result<Maintenance, Error> {
        self.live()?;
        if dead_roles.contains(&0) {
            return Err(Error::Invalid("role 0"));
        }
        let now_ms = self.db.clock().wall_ms().max(self.published.now_ms);
        let now = u64::try_from(now_ms).unwrap_or(0);
        let more = match self.collect_victims(now, dead_roles) {
            Ok(more) => more,
            Err(e) if fatal(&e) => return Err(self.fail(e)),
            Err(e) => return Err(e),
        };
        let horizon = self.receipt_horizon()?;
        if self.victims.is_empty() {
            return Ok(Maintenance {
                horizon,
                ..Maintenance::default()
            });
        }
        let mut more = more;
        let mut g = Members::new(self.published.commit_seq + 1);
        loop {
            let n = self.maintenance_size();
            if self
                .log_used()
                .saturating_add(self.group.entry_size_with(n) as u64)
                > self.ring.bytes()
            {
                self.ring_refused = true;
                return Err(Error::Busy(BUSY_LOG_FULL));
            }
            if let Err(e) = self.begin_group(g.first_seq) {
                return Err(self.fail(e));
            }
            match self.apply_member(&[], Member::Maintenance, g.first_seq, now, true, false) {
                Ok(()) => break,
                Err(e) if fatal(&e) => return Err(self.fail(e)),
                Err(e) => {
                    let discarded = self.discard_writer().and_then(|()| self.group_ended());
                    if let Err(e) = discarded {
                        return Err(self.fail(e));
                    }
                    // A step too large for the cache, the release queue,
                    // the group's allocation log or the free blocks is
                    // halved; the rest waits for the next. Blocks a
                    // checkpoint would free are its to fix: that returns at
                    // once.
                    if !halves(&e) || self.victims.len() < 2 {
                        return Err(e);
                    }
                    self.victims.truncate(self.victims.len() / 2);
                    self.new_horizon = self.horizon_after(horizon);
                    more = true;
                }
            }
        }
        g.len = 1;
        let deleted = u32::try_from(self.victims.len()).unwrap_or(u32::MAX);
        let commit_seq = g.first_seq;
        self.close(&mut g, now_ms, &mut GroupOutcome::new(0))?;
        Ok(Maintenance {
            deleted,
            horizon: self.new_horizon.unwrap_or(horizon),
            more,
            commit_seq: Some(commit_seq),
        })
    }

    /// Find this step's receipts in the published trees, which are
    /// sealed between groups. Returns whether more are due.
    fn collect_victims(&mut self, now: u64, dead_roles: &[u16]) -> Result<bool, Error> {
        self.victims.clear();
        self.new_horizon = None;
        let Some(receipts) = self.tree_info(RECEIPTS)?.map(|i| i.root) else {
            return Ok(false);
        };
        let mut more = false;
        if let Some(info) = self.tree_info(RECEIPT_EXPIRY)? {
            let mut c = Cursor::new(info.root, Direction::Forward, Start::Edge)?;
            let victims = &mut self.victims;
            let mut bad = None;
            let mut done = false;
            while !done {
                let mut b = Budget {
                    rows: 256,
                    pages: 64,
                };
                let step = c.next(self.cache, &mut b, |k, _| {
                    let (expires_ms, role, op_id) = match receipt::parse_expiry_key(k) {
                        Ok(v) => v,
                        Err(e) => {
                            bad = Some(e);
                            return false;
                        }
                    };
                    if expires_ms.saturating_add(GRACE_MS) > now {
                        done = true;
                        return false;
                    }
                    if victims.len() >= MAINTENANCE_RECEIPTS {
                        more = true;
                        done = true;
                        return false;
                    }
                    let v = Victim {
                        role,
                        op_id,
                        expires_ms,
                        parts: 0,
                        dead: false,
                    };
                    if let Err(e) = td_alloc::push_in(&td_alloc::Alloc::new(0), victims, v) {
                        bad = Some(e.into());
                        return false;
                    }
                    true
                })?;
                if let Some(e) = bad {
                    return Err(e);
                }
                done |= step == Step::Done;
            }
        }
        for i in 0..self.victims.len() {
            let Some(v) = self.victims.get(i).copied() else {
                break;
            };
            let k = receipt::key(v.role, &v.op_id, 0);
            let head = btree::get(self.cache, receipts, &k, Head::decode)?
                .transpose()?
                .ok_or(Error::corrupt("expiry entry without its receipt", 0))?;
            if let Some(slot) = self.victims.get_mut(i) {
                slot.parts = u8::try_from(head.parts()).unwrap_or(u8::MAX);
            }
        }
        for &role in dead_roles {
            if more {
                break;
            }
            more = self.collect_role(receipts, role)?;
        }
        let old = self.receipt_horizon()?;
        self.new_horizon = self.horizon_after(old);
        Ok(more)
    }

    /// The horizon this step records: the largest expiry it deletes
    /// for being past it, if above `old`.
    fn horizon_after(&self, old: u64) -> Option<u64> {
        self.victims
            .iter()
            .filter(|v| !v.dead)
            .map(|v| v.expires_ms)
            .max()
            .filter(|&h| h > old)
    }

    /// Add `role`'s receipts to this step's, within its bound; whether
    /// some are left.
    fn collect_role(&mut self, receipts: Root, role: u16) -> Result<bool, Error> {
        let prefix = role.to_be_bytes();
        let mut c = Cursor::new(receipts, Direction::Forward, Start::Included(&prefix))?;
        let victims = &mut self.victims;
        let mut bad = None;
        let mut more = false;
        let mut done = false;
        while !done {
            let mut b = Budget {
                rows: 256,
                pages: 64,
            };
            let step = c.next(self.cache, &mut b, |k, v| {
                let (r, op_id, part) = match receipt::parse_key(k) {
                    Ok(x) => x,
                    Err(e) => {
                        bad = Some(e);
                        return false;
                    }
                };
                if r != role {
                    done = true;
                    return false;
                }
                if part != 0 {
                    return true;
                }
                if victims.iter().any(|x| x.role == role && x.op_id == op_id) {
                    return true;
                }
                if victims.len() >= MAINTENANCE_RECEIPTS {
                    more = true;
                    done = true;
                    return false;
                }
                let head = match Head::decode(v) {
                    Ok(h) => h,
                    Err(e) => {
                        bad = Some(e);
                        return false;
                    }
                };
                let victim = Victim {
                    role,
                    op_id,
                    expires_ms: head.expires_ms,
                    parts: u8::try_from(head.parts()).unwrap_or(u8::MAX),
                    dead: true,
                };
                if let Err(e) = td_alloc::push_in(&td_alloc::Alloc::new(0), victims, victim) {
                    bad = Some(e.into());
                    return false;
                }
                true
            })?;
            if let Some(e) = bad {
                return Err(e);
            }
            done |= step == Step::Done;
        }
        Ok(more)
    }

    /// Log bytes of this step's record.
    fn maintenance_size(&self) -> usize {
        let key = 1 + 4 + 2 + receipt::KEY;
        let expiry = 1 + 4 + 2 + receipt::EXPIRY_KEY;
        let rows: usize = self
            .victims
            .iter()
            .map(|v| (1 + usize::from(v.parts)) * key + expiry)
            .sum();
        TXN_FIXED + rows + 1 + 4 + 2 + 4 + receipt::KEY + 8
    }

    /// Delete this step's receipts and record the horizon.
    fn apply_maintenance(&mut self, guard: bool) -> Result<(), Error> {
        self.engine_ops = true;
        // Maintenance frees space: it may use all of the reserve.
        self.txn_leave = Leave::None;
        for i in 0..self.victims.len() {
            let Some(v) = self.victims.get(i).copied() else {
                break;
            };
            for part in 0..=v.parts {
                let key = receipt::key(v.role, &v.op_id, part);
                self.apply_logged(
                    Op::Delete {
                        tree: RECEIPTS,
                        key: &key,
                    },
                    guard,
                )?;
            }
            let key = receipt::expiry_key(v.expires_ms, v.role, &v.op_id);
            self.apply_logged(
                Op::Delete {
                    tree: RECEIPT_EXPIRY,
                    key: &key,
                },
                guard,
            )?;
        }
        if let Some(h) = self.new_horizon {
            let value = h.to_le_bytes();
            self.apply_logged(
                Op::Put {
                    tree: RECEIPTS,
                    key: &receipt::HORIZON_KEY,
                    value: &value,
                },
                guard,
            )?;
        }
        Ok(())
    }

    // ---- checkpoints ----

    /// Make the published state the durable checkpoint (DESIGN.md §6):
    /// write every dirty page, then the free set and the next
    /// superblock pair, each behind a sync. An I/O failure is fatal.
    pub fn checkpoint(&mut self) -> Result<(), Error> {
        let flags = self.store.superblock().flags;
        self.checkpoint_flags(flags)
    }

    /// A checkpoint whose superblock carries `flags` (DESIGN.md §3):
    /// how the barrier is set or cleared durably.
    /// The archive flag is the store's and stays as it is: only
    /// [`Self::set_archive`] changes it.
    pub fn checkpoint_flags(&mut self, flags: u64) -> Result<(), Error> {
        let archive = self.archiving();
        self.checkpoint_archive(flags, archive, None)
    }

    /// Set or clear the archive flag (DESIGN.md §17), by a checkpoint
    /// that records the archive copied to the log's end: the offline
    /// `archive-enable` and `archive-disable`. The archive of a store
    /// that takes it up starts at that end; one taken up already is
    /// refused, since moving its place would drop what it has not
    /// copied. What the archiver reads changes only once the checkpoint
    /// is durable.
    pub fn set_archive(&mut self, on: bool) -> Result<(), Error> {
        self.live()?;
        if on && self.archiving() {
            return Err(Error::Invalid("the store's log is archived already"));
        }
        let end = self.next_lsn;
        let flags = self.store.superblock().flags;
        self.checkpoint_archive(flags, on, Some(end))?;
        self.db.update_log(|s| s.archived_lsn = end)
    }

    /// A checkpoint with `flags`, the archive flag as `archive` says,
    /// recording `archived` as copied, or what the archiver published.
    fn checkpoint_archive(
        &mut self,
        flags: u64,
        archive: bool,
        archived: Option<u64>,
    ) -> Result<(), Error> {
        self.live()?;
        let flags = if archive {
            flags | FLAG_ARCHIVE
        } else {
            flags & !FLAG_ARCHIVE
        };
        match self.checkpoint_inner(flags, archived) {
            Ok(()) => Ok(()),
            Err(e) if fatal(&e) => Err(self.fail(e)),
            Err(e) => Err(e),
        }
    }

    /// Checkpoint, then hold the checkpointed state for up to `max_ms`
    /// (DESIGN.md §17): a snapshot of it with that age limit, which
    /// also keeps the checkpoint's free-set pages from reuse, so every
    /// block the checkpoint's bitmap marks keeps its bytes while the
    /// hold is valid. Returns the hold and the checkpoint's superblock.
    /// The writer goes on; past `max_ms` the next checkpoint revokes
    /// the hold and reclaims what it kept.
    pub fn hold(&mut self, max_ms: u64) -> Result<(Snapshot<'d, S, C>, Superblock), Error> {
        self.checkpoint()?;
        let sb = *self.store.superblock();
        // On the writer's thread between groups: the published state is
        // the checkpoint's.
        let snap = self
            .db
            .hold(max_ms.saturating_mul(1_000_000), sb.sequence)?;
        if snap.commit_seq() != sb.commit_seq {
            return Err(Error::Invalid("a hold of another state"));
        }
        Ok((snap, sb))
    }

    fn checkpoint_inner(&mut self, flags: u64, archived: Option<u64>) -> Result<(), Error> {
        // Needs recorded so far are judged after this checkpoint.
        self.take_needs()?;
        self.cache.flush_dirty()?;
        let kept_from = self.log_kept_from();
        let next = Checkpoint {
            commit_seq: self.published.commit_seq,
            log_lsn: self.next_lsn,
            log_chain: self.chain,
            now_ms: self.published.now_ms,
            directory_root: self.published.directory.ptr,
            flags,
            // What the archive has copied: never past the log's end.
            archived_lsn: if flags & FLAG_ARCHIVE != 0 {
                archived.map_or_else(|| self.archived_now(), |a| a.min(self.next_lsn))
            } else {
                0
            },
        };
        // Taken now, on the writer thread between groups: a snapshot
        // that begins later pins the published sequence, which is this
        // checkpoint's, and every release it reclaims came at or before
        // it, so nothing such a snapshot reaches is reclaimed.
        let pins = self.db.oldest_pin()?;
        // Mid-fill, or waiting to fill, at most what leaves the least
        // growth to publish at the fill's end (DESIGN.md §16, "Growth").
        let publish = Publish {
            filled: self.publishable()?,
            least: self.least_growth,
            room: self.checkpoint_need,
        };
        let before = self.store.superblock().block_count;
        let ripe = publish.filled >= before.saturating_add(publish.least);
        let db = self.db;
        let store = &mut self.store;
        // The free set is held, under the gate, until the store has
        // failed on an error after a growth's length change (DESIGN.md
        // §6): no upload reserves in a free set its superblock does not
        // count.
        let mut late = 0;
        self.reclaimed = db.synced_free(|free| {
            let r = store.checkpoint_publishing(free, &next, pins, publish);
            if store.superblock().block_count != before {
                // Uploads refused until now had none of the new blocks.
                late = db.take_scattered();
            }
            (r, store.failed())
        })?;
        // A transaction's need is an estimate, which fewer blocks may do
        // for, and any may join a scattered upload's pieces.
        let gave = self.reclaimed > 0 || self.store.superblock().block_count != before;
        self.turned |= late > 0 || (gave && self.holds_need());
        if ripe && self.store.superblock().block_count == before {
            self.withheld = self.withheld.saturating_add(1);
        }
        if self.store.superblock().block_count != before {
            // The reserve and the uploads' floor are the published
            // grid's; the checkpoint's floor is fixed.
            let grid = self
                .store
                .superblock()
                .block_count
                .saturating_sub(self.store.grid_first());
            self.reserve = space_reserve(grid);
            self.db
                .set_uploads_floor(self.uploads_floor(), self.reserve)?;
        }
        // A refused write waits for a checkpoint that frees ring: one
        // that frees none leaves it waiting (DESIGN.md §6).
        if self.log_kept_from() > kept_from {
            self.ring_refused = false;
        }
        self.last_checkpoint_ns = self.db.clock().monotonic_ns();
        self.linked_bytes = 0;
        Ok(())
    }

    // ---- growth ----

    /// The storage's size in blocks: what is filled, published or not.
    fn filled(&self) -> Result<u64, Error> {
        Ok(self.store.storage().size()? / BLOCK64)
    }

    /// Fail the next publishing checkpoint once its free set is
    /// persisted, as an error of no I/O.
    #[cfg(test)]
    pub(crate) fn fail_next_publish(&mut self) {
        self.store.fail_next_publish();
    }

    /// The largest block count this engine may grow the store to.
    pub fn max_blocks(&self) -> u64 {
        self.capacity
    }

    /// The least growth a checkpoint publishes, in blocks: the
    /// checkpoint's floor in whole slices (DESIGN.md §6).
    pub fn least_growth(&self) -> u64 {
        self.least_growth
    }

    /// Checkpoints that withheld a growth of at least the least growth
    /// for want of release-queue room (DESIGN.md §6), since open.
    pub fn withheld(&self) -> u64 {
        self.withheld
    }

    /// Blocks filled past the published count.
    pub fn unpublished(&self) -> Result<u64, Error> {
        Ok(self
            .filled()?
            .saturating_sub(self.store.superblock().block_count))
    }

    /// Grow the store to `target` blocks in one call, on the writer's
    /// thread between groups: the offline growth (DESIGN.md §3). It
    /// fills slices of zeros past the storage's size, each written and
    /// synced under the sync gate, and checkpoints whenever `step`
    /// blocks are filled and unpublished (at least the least growth;
    /// 0 for 1 GiB) and at the end, each checkpoint publishing what is
    /// filled. A step's checkpoint runs only when what remains after it
    /// is at least the least growth, so that no remainder is left under
    /// it. A target past the maximum the engine was opened for,
    /// or under the published count plus the least growth while past
    /// what is filled, is `Invalid`; one at or under what is filled
    /// only publishes it. A slice the filesystem refuses for space ends
    /// it [`Grown::NoSpace`], the store live and what was filled before
    /// it published when it amounts to the least growth, after up to
    /// [`FINAL_CHECKPOINTS`] checkpoints. The end tries as many before
    /// it reports [`Grown::Unpublished`]. It ends an online growth
    /// filling or waiting to (DESIGN.md §16, "Growth").
    pub fn grow_blocking(&mut self, target: u64, step: u64) -> Result<Grown, Error> {
        self.live()?;
        let published = self.store.superblock().block_count;
        let mut filled = self.filled()?;
        if target > self.capacity {
            return Err(Error::Invalid("a growth past the store's maximum"));
        }
        if target > filled && target < published.saturating_add(self.least_growth) {
            return Err(Error::Invalid("a growth of less than the least increment"));
        }
        // It supersedes an online growth, filling or waiting to: what
        // that left to fill, its checkpoints would strand.
        if matches!(
            self.grow,
            GrowState::Filling { .. }
                | GrowState::Waiting {
                    target: Some(_),
                    ..
                }
        ) {
            self.grow = GrowState::Idle;
        }
        let step = if step == 0 { PUBLISH_STEP } else { step }.max(self.least_growth);
        let slice = self.db.slice();
        while filled < target {
            let to = filled.saturating_add(slice).min(target);
            if self.fill(to, false)?.is_none() {
                // As at the end: what was filled publishes if a few
                // checkpoints find the release queue room for it.
                for _ in 0..FINAL_CHECKPOINTS {
                    self.checkpoint()?;
                    if self.unpublished()? < self.least_growth {
                        break;
                    }
                }
                return Ok(Grown::NoSpace);
            }
            filled = to;
            // The end publishes the last step; one here would leave a
            // remainder under the least growth.
            let rest = target.saturating_sub(filled);
            if filled.saturating_sub(self.store.superblock().block_count) >= step
                && rest >= self.least_growth
            {
                self.checkpoint()?;
            }
        }
        for _ in 0..FINAL_CHECKPOINTS {
            self.checkpoint()?;
            if self.store.superblock().block_count >= filled {
                return Ok(Grown::Published);
            }
        }
        Ok(Grown::Unpublished)
    }

    /// Fill the storage to `blocks` with one extension under the sync
    /// gate: the time it took, or `None` when the filesystem refused it
    /// for space, the soft failure (DESIGN.md §3). Any other error fails
    /// the store. `alone` first syncs what others wrote, which the
    /// extension's sync would else write and the time count.
    fn fill(&mut self, blocks: u64, alone: bool) -> Result<Option<u64>, Error> {
        self.live()?;
        let bytes = blocks
            .checked_mul(BLOCK64)
            .ok_or(Error::Invalid("store size"))?;
        let storage = self.store.storage();
        let clock = self.db.clock();
        let r = self.db.synced(|| {
            if alone {
                self.db.sync_written()?;
            }
            let began = clock.monotonic_ns();
            match storage.extend_to(bytes) {
                Ok(()) => Ok(Some(clock.monotonic_ns().saturating_sub(began))),
                Err(e) if e.soft() => Ok(None),
                Err(e) => Err(Error::Io(e)),
            }
        });
        match r {
            Err(e) if fatal(&e) => Err(self.fail(e)),
            r => r,
        }
    }

    /// The growth's state.
    pub fn grow_state(&self) -> GrowState {
        self.grow
    }

    /// What the need that last started a growth ([`Why::Need`]) lacked,
    /// for the caller's log line.
    pub fn lacked(&self) -> Option<Lacked> {
        self.lacked
    }

    /// The need the engine holds, if any: its free blocks with the
    /// reserve now, whether it waits for a checkpoint, and whether one
    /// has completed since it was noted. For the simulator's oracles.
    pub(crate) fn held_need(&self) -> Option<(u64, bool, bool)> {
        self.wanted.map(|w| {
            (
                w.need.blocks(self.reserve),
                w.need.waiting,
                self.checkpointed_since(&w),
            )
        })
    }

    /// Whether automatic growth may start now.
    pub(crate) fn may_grow(&self) -> bool {
        self.can_grow()
    }

    /// Whether a request refused for want of blocks may yet find them
    /// through a growth: one fills, or filled what awaits its publish, or
    /// may start. Not while one waits for the filesystem.
    pub fn gives_room(&self) -> bool {
        match self.grow {
            GrowState::Filling { .. } => true,
            GrowState::Waiting { .. } => false,
            GrowState::Idle => {
                let published = self.store.superblock().block_count;
                self.can_grow()
                    || self
                        .filled()
                        .is_ok_and(|f| f >= published.saturating_add(self.least_growth))
            }
        }
    }

    /// Whether a refused request waits for blocks: a growth that fills
    /// pauses less for it, publishes as soon as that may serve it, and
    /// tells it then.
    pub fn holds_need(&self) -> bool {
        self.least.is_some() || self.pieces.is_some()
    }

    /// Whether the requests refused for want of blocks should ask again,
    /// told once: a checkpoint gave blocks, the free ones met the smallest
    /// of their needs, or what they wait for was dropped and nothing works
    /// toward it. Until then asking again gives the same refusal, however
    /// often the engine is stepped. Asked between groups (DESIGN.md §16,
    /// "Growth").
    pub fn take_turn(&mut self) -> Result<bool, Error> {
        self.settle()?;
        Ok(std::mem::take(&mut self.turned))
    }

    /// Drop what refused requests wait for once it came, or once nothing
    /// brings it, and say so. With no growth that may give room none of
    /// them waits: each has its refusal.
    fn settle(&mut self) -> Result<(), Error> {
        if !self.holds_need() {
            return Ok(());
        }
        if !self.gives_room() {
            self.least = None;
            self.pieces = None;
            return Ok(());
        }
        let available = self.db.free_set()?.available();
        let published = self.store.superblock().block_count;
        // No growth runs, awaits its publish or is asked for.
        let nothing = self.grow == GrowState::Idle
            && self.filled()? < published.saturating_add(self.least_growth);
        if self.least.is_some_and(|n| {
            available >= n.blocks(self.reserve) || (nothing && self.wanted.is_none())
        }) {
            self.least = None;
            self.turned = true;
        }
        if self.pieces.is_some_and(|p| published >= p || nothing) {
            self.pieces = None;
            self.turned = true;
        }
        Ok(())
    }

    /// Whether automatic growth may start: a step is configured, the
    /// store is at least the least growth under its maximum, and no
    /// wait is running.
    fn can_grow(&self) -> bool {
        self.grow_step != 0
            && self
                .store
                .superblock()
                .block_count
                .saturating_add(self.least_growth)
                <= self.capacity
            && !matches!(self.grow, GrowState::Waiting { .. })
    }

    /// One step of the growth (DESIGN.md §16, "Growth"), by the
    /// engine's own clock, on the writer's thread between groups: at
    /// most one transition or one slice. From idle it starts a growth
    /// when the room ordinary writes can take is under the threshold, or
    /// an upload found its free blocks in too many runs since the last
    /// step, or a need recorded by a refusal for space is still unmet
    /// (one told to wait for a checkpoint, once a checkpoint has
    /// completed since); filling, it raises the target for a larger need,
    /// then fills one slice once the last slice's own duration, at most
    /// [`GROW_WAIT_NS`], has passed since it ended, an eighth of that
    /// while a need is held; a slice refused for space waits, 1 s doubling
    /// to 60 s, then fills toward the same target again. A caller that
    /// never calls it leaves the engine idle.
    pub fn grow_step(&mut self) -> Result<Grow, Error> {
        self.live()?;
        self.take_needs()?;
        let now = self.db.clock().monotonic_ns();
        // A need noted since the last step waits for the growth that a wait
        // which is over now resumes.
        if !matches!(self.grow, GrowState::Waiting { until_ns, .. } if now >= until_ns) {
            self.settle()?;
        }
        let scattered = self.db.take_scattered();
        let g = match self.grow {
            GrowState::Waiting { until_ns, .. } if now < until_ns => Grow::Idle,
            GrowState::Waiting {
                target: Some(target),
                ..
            } => {
                self.grow = GrowState::Filling { target };
                self.grow_moved_ns = now;
                self.pace = Pace::new(self.db.slice());
                Grow::Resumed
            }
            GrowState::Waiting { target: None, .. } => {
                self.grow = GrowState::Idle;
                self.trigger(scattered, now)?
            }
            GrowState::Filling { target } => self.fill_step(target, now)?,
            GrowState::Idle => self.trigger(scattered, now)?,
        };
        if scattered > 0 {
            self.note_pieces(scattered)?;
        }
        Ok(g)
    }

    /// An upload of `blocks`, found scattered, waits for the growth there
    /// is now: for as many new blocks as hold it, or, where they are more
    /// than it gives, for all of them.
    fn note_pieces(&mut self, blocks: u64) -> Result<(), Error> {
        let published = self.store.superblock().block_count;
        let count = match self.grow {
            GrowState::Filling { target } => self.need_target(Need::whole(blocks), 0).min(target),
            GrowState::Idle if self.filled()? >= published.saturating_add(self.least_growth) => {
                published.saturating_add(1)
            }
            // No growth: it is refused.
            GrowState::Idle | GrowState::Waiting { .. } => return Ok(()),
        };
        self.pieces = Some(self.pieces.map_or(count, |p| p.min(count)));
        Ok(())
    }

    /// When the next [`grow_step`](Self::grow_step) can do something,
    /// on the engine's monotonic clock: the next slice, or the end of a
    /// wait; `None` when idle, where only a write or a refusal starts
    /// anything.
    pub fn grow_due_ns(&self) -> Option<u64> {
        match self.grow {
            GrowState::Idle => None,
            GrowState::Filling { .. } => Some(self.slice_due_ns()),
            GrowState::Waiting { until_ns, .. } => Some(until_ns),
        }
    }

    /// The admin's growth: fill toward `blocks`, whatever the
    /// threshold, the step or a wait, which it ends. A target past the
    /// maximum, or under the published count plus the least growth
    /// while past what is filled, is `Invalid`; one at or under what is
    /// filled ends the growth there, for a checkpoint to publish
    /// (DESIGN.md §16, "Growth").
    pub fn grow_to(&mut self, blocks: u64) -> Result<Grow, Error> {
        self.live()?;
        if blocks > self.capacity {
            return Err(Error::Invalid("a growth past the store's maximum"));
        }
        if blocks <= self.filled()? {
            self.grow = GrowState::Idle;
            return Ok(Grow::Filled);
        }
        let published = self.store.superblock().block_count;
        if blocks < published.saturating_add(self.least_growth) {
            return Err(Error::Invalid("a growth of less than the least increment"));
        }
        self.backoff_ns = BACKOFF_MIN_NS;
        Ok(self.start(blocks, Why::Admin, self.db.clock().monotonic_ns()))
    }

    /// Start filling toward `target`. The next slice still waits for the
    /// last growth's; its size starts anew, as the disk may be slower by
    /// now.
    fn start(&mut self, target: u64, why: Why, now: u64) -> Grow {
        self.grow = GrowState::Filling { target };
        self.grow_moved_ns = now;
        self.pace = Pace::new(self.db.slice());
        Grow::Started {
            from: self.store.superblock().block_count,
            target,
            why,
        }
    }

    /// From idle: start a growth if a trigger holds, one of them an upload
    /// of `scattered` blocks that found them in too many runs.
    fn trigger(&mut self, scattered: u64, now: u64) -> Result<Grow, Error> {
        let (available, room) = {
            let free = self.db.free_set()?;
            // Blocks awaiting a checkpoint or a pin count as free: they
            // come back without growing.
            let room = free
                .blocks()
                .saturating_sub(free.used())
                .saturating_sub(free.reserved())
                .saturating_sub(self.reserve)
                .saturating_sub(self.checkpoint_need);
            (free.available(), room)
        };
        self.drop_met(available);
        let published = self.store.superblock().block_count;
        // A growth filled and not yet published waits for the
        // checkpoint that publishes it, which is due.
        if !self.can_grow() || self.filled()? >= published.saturating_add(self.least_growth) {
            return Ok(Grow::Idle);
        }
        if let Some(w) = self.wanted.filter(|w| self.judged(w)) {
            let mut target = self.need_target(w.need, available);
            if !w.need.waiting {
                target = target.max(self.threshold_target());
            }
            self.lacked = Some(Lacked {
                blocks: w.need.blocks(self.reserve).saturating_sub(available),
                waited: w.need.waiting,
            });
            self.wanted = None;
            return Ok(self.start(target, Why::Need, now));
        }
        if scattered > 0 {
            let target = self.need_target(Need::whole(scattered), 0);
            return Ok(self.start(target, Why::Scattered, now));
        }
        let below = self.grow_below.min(published / 4);
        if room < below.max(self.reserve) {
            let target = self.threshold_target();
            return Ok(self.start(target, Why::Threshold, now));
        }
        Ok(Grow::Idle)
    }

    /// Filling toward `target`: raise it for a larger need, then fill
    /// one slice if the pacing lets it.
    fn fill_step(&mut self, mut target: u64, now: u64) -> Result<Grow, Error> {
        let available = self.db.free_set()?.available();
        self.drop_met(available);
        // Counted from a count published mid-slice, a need the target
        // meets may ask for part of a slice more.
        if let Some(w) = self
            .wanted
            .filter(|w| self.judged(w) && !self.fits(w.need, available, target))
        {
            let wanted = self.need_target(w.need, available);
            if wanted > target {
                target = wanted;
                self.grow = GrowState::Filling { target };
                self.wanted = None;
            }
        }
        let filled = self.filled()?;
        if filled >= target {
            self.grow = GrowState::Idle;
            return Ok(Grow::Filled);
        }
        if now < self.slice_due_ns() {
            return Ok(Grow::Idle);
        }
        let to = filled.saturating_add(self.pace.slice()).min(target);
        let took = self.fill(to, true)?;
        let end = self.db.clock().monotonic_ns();
        let Some(took) = took else {
            let retry_ns = self.backoff_ns;
            self.backoff_ns = retry_ns.saturating_mul(2).min(BACKOFF_MAX_NS);
            self.grow = GrowState::Waiting {
                target: Some(target),
                until_ns: end.saturating_add(retry_ns),
            };
            return Ok(Grow::NoSpace {
                filled: self.filled()?,
                target,
                retry_ns,
            });
        };
        self.backoff_ns = BACKOFF_MIN_NS;
        self.grow_moved_ns = end;
        // The next slice after as long as this one took: half the
        // writer's time is the groups'. After a stall those held up need
        // no longer than the wait.
        let pause = took.min(GROW_WAIT_NS);
        self.next_slice_ns = end.saturating_add(pause);
        self.needed_slice_ns = end.saturating_add(pause / NEEDED_PAUSE);
        self.pace.filled(to.saturating_sub(filled), took);
        if to >= target {
            self.grow = GrowState::Idle;
            return Ok(Grow::Filled);
        }
        Ok(Grow::Slice)
    }

    /// When the next slice is due: past the last one's pause, a shorter
    /// one while a request waits for the room, or for a checkpoint that
    /// may not give it.
    fn slice_due_ns(&self) -> u64 {
        if self.holds_need() {
            self.needed_slice_ns
        } else {
            self.next_slice_ns
        }
    }

    /// Forget a need the free blocks now meet.
    fn drop_met(&mut self, available: u64) {
        if self
            .wanted
            .is_some_and(|w| available >= w.need.blocks(self.reserve))
        {
            self.wanted = None;
        }
    }

    /// Whether a checkpoint has completed since `w` was noted.
    fn checkpointed_since(&self, w: &Wanted) -> bool {
        self.store.superblock().sequence > w.at
    }

    /// Whether growth acts on `w` now: at once, or, for a need told to
    /// wait for a checkpoint, once one has completed.
    fn judged(&self, w: &Wanted) -> bool {
        !w.need.waiting || self.checkpointed_since(w)
    }

    /// Note an unmet need: the larger of it and the one held (DESIGN.md
    /// §16, "Growth"). A larger one is noted anew, for a checkpoint of
    /// its own.
    fn note_need(&mut self, need: Need) {
        let at = self.store.superblock().sequence;
        self.wanted = Some(match self.wanted {
            Some(w) => {
                let merged = w.need.merge(need, self.reserve);
                let kept = merged.base == w.need.base && merged.leave == w.need.leave;
                Wanted {
                    need: merged,
                    at: if kept { w.at } else { at },
                }
            }
            None => Wanted { need, at },
        });
    }

    /// Note what refused requests of these needs wait for.
    fn note_refused(&mut self, needs: Needs) {
        self.note_need(needs.all);
        self.least = Some(match self.least {
            Some(n) => n.lesser(needs.least, self.reserve),
            None => needs.least,
        });
    }

    /// The request tagged `tag` was granted: what was noted for it alone
    /// is served.
    fn served(&mut self, tag: u64) {
        if self.wanted.is_some_and(|w| w.need.from == tag) {
            self.wanted = None;
        }
        if self.least.is_some_and(|n| n.from == tag) {
            self.least = None;
            self.turned = true;
        }
    }

    /// Take the uploads' needs from the `Db`'s cell.
    fn take_needs(&mut self) -> Result<(), Error> {
        let served = self.db.take_served();
        if served != 0 {
            self.served(served);
        }
        self.turned |= self.db.take_forgot();
        if let Some(needs) = self.db.take_need()? {
            self.note_refused(needs);
        }
        Ok(())
    }

    /// Take the uploads' need and what they were granted, as the step
    /// does first: for the simulator, before it reads the need held.
    pub(crate) fn take_uploads_needs(&mut self) -> Result<(), Error> {
        self.take_needs()
    }

    /// The threshold's target: the published count plus the step, at
    /// most the store's size and at least the least growth, in whole
    /// slices, at most the maximum.
    fn threshold_target(&self) -> u64 {
        let published = self.store.superblock().block_count;
        let slice = self.db.slice();
        let add = self.grow_step.min(published).max(self.least_growth);
        let add = add.div_ceil(slice).saturating_mul(slice);
        published.saturating_add(add).min(self.capacity)
    }

    /// The smallest count, the published one plus at least the least
    /// growth in whole slices and at most the maximum, at which `need`
    /// finds its blocks among the `available` free now, with the
    /// reserve as it will be there, once the publishing checkpoint has
    /// taken its own pages: at most every free-set page at that count,
    /// each given a new block, the one it replaces held until the next
    /// checkpoint. The maximum when none does.
    fn need_target(&self, need: Need, available: u64) -> u64 {
        let published = self.store.superblock().block_count;
        let slice = self.db.slice();
        let capacity = self.capacity;
        let at = |k: u64| {
            published
                .saturating_add(k.saturating_mul(slice))
                .min(capacity)
        };
        let mut lo = self.least_growth / slice;
        let mut hi = capacity.saturating_sub(published).div_ceil(slice);
        if !self.fits(need, available, at(hi)) {
            return capacity;
        }
        // A slice adds more blocks than the reserve and the pages rise
        // by, so the counts that fit are those from one on: bisect.
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.fits(need, available, at(mid)) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        at(lo)
    }

    /// Whether `need` finds its blocks at the count `t`, as
    /// [`need_target`](Self::need_target) says.
    fn fits(&self, need: Need, available: u64, t: u64) -> bool {
        let published = self.store.superblock().block_count;
        let reserve = space_reserve(t.saturating_sub(self.store.grid_first()));
        available.saturating_add(t.saturating_sub(published))
            >= need
                .blocks(reserve)
                .saturating_add(self.db.layout().need(t))
    }

    /// Whether a checkpoint is due to publish a growth: one would
    /// publish at least the least growth ([`publishable`](Self::publishable),
    /// `release_room` being the queue's room), and the fill has ended
    /// or waits on the filesystem, or, filling, has a step of it to
    /// publish or holds a request's need.
    fn publish_due(&self, release_room: u64) -> bool {
        let Ok(count) = self.publishable() else {
            return false;
        };
        let published = self.store.superblock().block_count;
        let unpublished = count.saturating_sub(published);
        if unpublished < self.least_growth || release_room < self.checkpoint_need {
            return false;
        }
        if !matches!(self.grow, GrowState::Filling { .. }) {
            return true;
        }
        let step = if self.grow_step == 0 {
            PUBLISH_STEP
        } else {
            self.grow_step
        }
        .max(self.least_growth);
        self.least.is_some() || self.pieces.is_some_and(|p| count >= p) || unpublished >= step
    }

    /// The count a checkpoint may publish now: what is filled, but
    /// while a growth fills or waits to fill short of its target, at
    /// most its target less the least growth, so that its end has the
    /// least growth to publish and no remainder under it is stranded
    /// (DESIGN.md §16, "Growth"). The storage past it is filled and
    /// not counted, as during any fill.
    fn publishable(&self) -> Result<u64, Error> {
        let filled = self.filled()?;
        Ok(match self.grow {
            GrowState::Filling { target }
            | GrowState::Waiting {
                target: Some(target),
                ..
            } if filled < target => filled.min(target.saturating_sub(self.least_growth)),
            _ => filled,
        })
    }

    /// Whether a filled growth awaits the checkpoint that publishes
    /// it, which is due: the least growth filled past the published
    /// count, and room in the release queue (`release_room`).
    fn awaits_publish(&self, release_room: u64) -> bool {
        let published = self.store.superblock().block_count;
        release_room >= self.checkpoint_need
            && self
                .filled()
                .is_ok_and(|f| f >= published.saturating_add(self.least_growth))
    }

    /// What space pressure under a hold does (DESIGN.md §6): nothing
    /// while the growth fills and has moved within the longest wait,
    /// or while a filled growth awaits its publish; for a store that
    /// can grow, a checkpoint, until one has completed since its need
    /// was noted, noting one if none is; otherwise, waiting, unable to
    /// grow, filling without moving, or with a need checkpointed and
    /// still no growth, as when nothing calls the step, a revocation.
    fn space_hold(&mut self, release_room: u64) -> SpaceHold {
        let now = self.db.clock().monotonic_ns();
        match self.grow {
            GrowState::Filling { .. }
                if now.saturating_sub(self.grow_moved_ns) <= BACKOFF_MAX_NS =>
            {
                SpaceHold::Keep
            }
            GrowState::Filling { .. } | GrowState::Waiting { .. } => SpaceHold::Revoke,
            GrowState::Idle => {
                if self.awaits_publish(release_room) {
                    return SpaceHold::Keep;
                }
                if !self.can_grow() || self.take_needs().is_err() {
                    return SpaceHold::Revoke;
                }
                match self.wanted {
                    None => {
                        self.note_need(Need {
                            base: 0,
                            leave: Leave::Twice,
                            waiting: true,
                            from: 0,
                        });
                        SpaceHold::Checkpoint
                    }
                    Some(w) if self.checkpointed_since(&w) => SpaceHold::Revoke,
                    Some(_) => SpaceHold::Checkpoint,
                }
            }
        }
    }

    // ---- recovery ----

    /// Recovery (DESIGN.md §7). Nothing durable is rewritten in place
    /// except the selected superblock pair, one copy per sync; replayed
    /// state goes to free blocks and a new checkpoint in the other pair.
    fn recover(&mut self, repaired: bool, sums: &mut Vec<H128>) -> Result<RecoveryReport, Error> {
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
        self.published.trees = self.trees;
        // Pass one: how far the log is valid, and each entry's checksum.
        self.scan_log(&sb, sums, &mut report)?;
        // Pass two: pass one's entries through the commit path.
        self.replay_log(sb.log_lsn, sums, &mut report)?;
        self.db.publish(self.published)?;
        self.publish_end()?;
        // Writes the replayed pages, syncs, then the next pair, syncs.
        self.checkpoint()?;
        report.commit_seq = self.published.commit_seq;
        Ok(report)
    }

    /// Room for pass one's checksums (DESIGN.md §7), one an entry, an
    /// entry taking a sector at least.
    fn log_sums(&self) -> Result<Vec<H128>, Error> {
        let entries = usize::try_from(self.ring.bytes() / SECTOR64)
            .map_err(|_| Error::Invalid("log size"))?;
        Ok(td_alloc::with_capacity_in(self.cache.admission(), entries)?)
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
            self.db.sync_all()?;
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

    /// The entry at `lsn` read into the group buffer, as [`read_entry`]
    /// reads it.
    fn read_entry(&mut self, lsn: u64, room: u64, probe: bool) -> Result<Found, Error> {
        let storage = *self.store.storage();
        let epoch = self.store.superblock().store_epoch;
        read_entry(
            &storage,
            self.ring,
            epoch,
            lsn,
            room,
            probe,
            self.group.bytes_mut(),
        )
    }

    /// Pass one (DESIGN.md §7), [`scan_log`] in the group buffer: where
    /// the valid log ends, each entry's checksum in `sums`, and every
    /// extent the log links reserved in the checkpoint's free set.
    fn scan_log(
        &mut self,
        sb: &Superblock,
        sums: &mut Vec<H128>,
        report: &mut RecoveryReport,
    ) -> Result<(), Error> {
        let storage = *self.store.storage();
        let db = self.db;
        let mut buf = self.group.take();
        let r = scan_log(&storage, self.ring, sb, &mut buf, &mut |h, payload| {
            td_alloc::push_in(db.cache().admission(), sums, h.checksum)?;
            // Before replay allocates anything: every extent the log
            // links, free in the checkpoint (DESIGN.md §7 step 3).
            let mut txns = Txns::new(payload, h.count);
            while let Some(t) = txns.next_txn()? {
                let mut ops = t.ops();
                while let Some(op) = ops.next_op()? {
                    if let Op::BlobLink { runs, .. } = op {
                        let mut free = db.free_set()?;
                        for r in runs.chunks(RUN_LEN) {
                            let run = Run::decode(r).ok_or(Error::corrupt("blob link", 0))?;
                            free.reserve_run(run.start, run.blocks)
                                .map_err(|_| Error::corrupt("blob extent not free", run.start))?;
                        }
                    }
                }
            }
            Ok(())
        });
        self.group.restore(buf);
        report.torn_tail |= r?.torn;
        Ok(())
    }

    /// Pass two (DESIGN.md §7): from `lsn`, the entries pass one read,
    /// `sums` their checksums, consecutive entries in one writer group
    /// until it fills. A group of several that fails before it seals
    /// anything, other than `LogChanged`, is applied again an entry a
    /// group, as its entries were committed, so a log this replays is
    /// any log one group an entry replays.
    fn replay_log(
        &mut self,
        lsn: u64,
        sums: &[H128],
        report: &mut RecoveryReport,
    ) -> Result<(), Error> {
        let mut at = At { lsn, entry: 0 };
        while at.entry < sums.len() {
            at = match self.replay_group(at, usize::MAX, sums, report) {
                Ok(next) => next,
                Err((e, alone)) if alone > 1 && e != Error::LogChanged && !fatal(&e) => {
                    for _ in 0..alone {
                        at = self.replay_group(at, 1, sums, report).map_err(|(e, _)| e)?;
                    }
                    at
                }
                Err((e, _)) => return Err(e),
            };
        }
        Ok(())
    }

    /// One writer group of pass two: from `at`, apply entries until
    /// `limit` of them, pass one's last or
    /// [`replay_full`](Self::replay_full), then seal and publish it. An
    /// entry applies only when its checksum is the one pass one read
    /// there; else the log changed under recovery, `LogChanged`. On any
    /// error the group is discarded, no page left unsealed, and the
    /// error returned with the entries to apply again alone: those the
    /// group held, the failing one counted, or none once it began to
    /// seal, since a sealed page may have been written out early and no
    /// block is written twice between syncs (DESIGN.md §7). A discard
    /// that fails fails the store.
    fn replay_group(
        &mut self,
        mut at: At,
        limit: usize,
        sums: &[H128],
        report: &mut RecoveryReport,
    ) -> Result<At, (Error, usize)> {
        let (mut held, mut txns, mut sealing) = (0, 0, false);
        let r = (|| {
            let first = self.published.commit_seq.checked_add(1);
            self.begin_group(first.ok_or(Error::corrupt("commit sequence", 0))?)?;
            let mut last = None;
            while let Some(&sum) = sums.get(at.entry) {
                if held == limit || (held > 0 && self.replay_full()?) {
                    break;
                }
                held += 1;
                let h = match self.read_entry(at.lsn, self.ring.bytes(), false)? {
                    Found::Valid(h) if h.checksum == sum => h,
                    _ => return Err(Error::LogChanged),
                };
                self.replay(&h)?;
                txns += u64::from(h.count);
                at = At {
                    lsn: entry_end(&h)?,
                    entry: at.entry + 1,
                };
                last = Some(h);
            }
            let last = last.ok_or(Error::Invalid("an empty replay group"))?;
            self.seal_room()?;
            sealing = true;
            let directory = self.seal_trees().map_err(not_applicable)?;
            self.writer.end_group(&mut *self.db.free_set()?)?;
            self.next_lsn = at.lsn;
            self.chain = last.checksum;
            self.publish(last.last_seq(), directory, last.now_ms)
        })();
        let Err(e) = r else {
            report.entries_replayed += held as u64;
            report.transactions_replayed += txns;
            report.groups_replayed += 1;
            return Ok(at);
        };
        self.engine_ops = false;
        let alone = if sealing { 0 } else { held };
        if fatal(&e) {
            return Err((self.fail(e), alone));
        }
        if self.writer.in_group() {
            #[cfg(test)]
            {
                self.discards += 1;
            }
            let undone = self
                .discard_writer()
                .and_then(|()| self.group_ended())
                .map(|()| self.restart_trees());
            if let Err(u) = undone {
                return Err((self.fail(u), alone));
            }
        }
        Err((e, alone))
    }

    /// Refuse, before the open replay group seals anything, unless the
    /// free set holds what its directory updates take, as a writer
    /// group's guard keeps for them: once sealing begins, a failure
    /// fails the open.
    fn seal_room(&mut self) -> Result<(), Error> {
        let free = self.db.free_set()?;
        let blocks = self.changed_trees.saturating_mul(OP_BLOCKS);
        if (free.group_alloc_room() as u64) < blocks {
            return Err(Error::Busy(BUSY_GROUP_ALLOCS));
        }
        if free.available() < blocks {
            return Err(Error::Space);
        }
        if (free.release_room() as u64) < self.changed_trees.saturating_mul(OP_RELEASES) {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        Ok(())
    }

    /// Whether the open replay group ends before its next entry: once a
    /// quarter of the cache is pinned unsealed, as a writer group
    /// closes (DESIGN.md §12), or half the trees, allocations or blob
    /// runs a group may take are taken. Past that a bound the next
    /// entry meets, or [`seal_room`](Self::seal_room), fails the group
    /// before it seals, and its entries are applied again one a group.
    fn replay_full(&mut self) -> Result<bool, Error> {
        Ok(self.cache.unsealed() >= self.dir_seal_pins
            || self.touched.len() >= GROUP_TREES / 2
            || self.db.free_set()?.group_half_taken())
    }

    /// Apply the ops of the entry `h` held in the group buffer to the
    /// open group.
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
        let mut txns = Txns::new(payload, h.count);
        // The log is trusted to create the engine's trees.
        self.engine_ops = true;
        let applied = (|| {
            while let Some(t) = txns.next_txn()? {
                let mut ops = t.ops();
                while let Some(op) = ops.next_op()? {
                    self.apply_op(op, false).map_err(not_applicable)?;
                }
            }
            Ok::<(), Error>(())
        })();
        self.engine_ops = false;
        applied
    }

    /// Point-in-time recovery's replay (DESIGN.md §17): apply `entry`,
    /// a whole log entry of an archive, through recovery's replay path,
    /// unguarded, as the store that wrote it admitted it. It must follow
    /// this store's log end: its LSN, its chain, the next commit and a
    /// clock not behind; its epoch is the archived store's. Each blob it
    /// links is uploaded first, `blob` writing the bytes of the blob of
    /// that id and length through the sink it is given, and linked in
    /// this store's own extents, its chunk hashes the entry's. Nothing
    /// is synced and nothing written to this store's log: the next
    /// checkpoint makes the entry durable, and the log end it records is
    /// the entry's. A refusal undoes the whole entry; `Space` and `Busy`
    /// may pass once a checkpoint has reclaimed what replay released,
    /// and `Busy("cache")` in a larger cache, [`REPLAY_FRAMES_MAX`] at
    /// most. A store whose own log is archived replays none: its ring
    /// would not hold what its archive had yet to copy.
    pub fn replay_archived(
        &mut self,
        entry: &[u8],
        blob: &mut BlobSource<'_>,
    ) -> Result<(), Error> {
        self.live()?;
        if self.archiving() {
            return Err(Error::Invalid("an archived store replays no archive"));
        }
        let h = crate::log::verify(entry).ok_or(Error::corrupt("log entry", 0))?;
        let payload = entry
            .get(HEADER..HEADER + h.payload_len())
            .filter(|_| entry.len() == h.size())
            .ok_or(Error::corrupt("log entry length", 0))?;
        crate::log::validate(payload, h.count)?;
        if h.lsn != self.next_lsn
            || h.prev != self.chain
            || self.published.commit_seq.checked_add(1) != Some(h.first_seq)
            || h.now_ms < self.published.now_ms
        {
            return Err(Error::Invalid("an entry that does not follow the log"));
        }
        match self.replay_linking(payload, &h, blob) {
            Ok(()) => self.publish_end(),
            Err(e) if fatal(&e) => Err(self.fail(e)),
            Err(e) => {
                // Nothing of it stays: the group goes whole, and so do
                // the uploads it took.
                self.engine_ops = false;
                let undone = self
                    .discard_writer()
                    .and_then(|()| self.group_ended())
                    .map(|()| self.restart_trees());
                match undone {
                    Ok(()) => Err(e),
                    Err(u) => Err(self.fail(u)),
                }
            }
        }
    }

    fn replay_linking(
        &mut self,
        payload: &[u8],
        h: &EntryHeader,
        blob: &mut BlobSource<'_>,
    ) -> Result<(), Error> {
        self.begin_group(h.first_seq)?;
        let now_ns = self.db.clock().monotonic_ns();
        let mut txns = Txns::new(payload, h.count);
        // The log is trusted to create the engine's trees.
        self.engine_ops = true;
        let applied = (|| {
            let mut seq = h.first_seq;
            while let Some(t) = txns.next_txn()? {
                let mut ops = t.ops();
                while let Some(op) = ops.next_op()? {
                    match op {
                        Op::BlobLink {
                            id, length, hashes, ..
                        } => self.replay_link(id, length, hashes, seq, now_ns, blob)?,
                        op => self.apply_op(op, false)?,
                    }
                }
                seq += 1;
            }
            Ok::<(), Error>(())
        })();
        self.engine_ops = false;
        applied?;
        let directory = self.seal_trees()?;
        // Unguarded, the group still leaves a checkpoint's room, as the
        // primary's did when it ended: across the primary's checkpoints
        // a replay's releases wait on its own, and a group that would
        // take that room is undone whole for the caller to checkpoint
        // and replay again.
        let mut free = self.db.free_set()?;
        let need = self.checkpoint_need;
        self.keep_room(&free, need, need, true)?;
        self.writer.end_group(&mut free)?;
        drop(free);
        self.next_lsn = entry_end(h)?;
        self.chain = h.checksum;
        self.publish(h.last_seq(), directory, h.now_ms)?;
        self.group_ended()
    }

    /// Upload the blob `id` of `length` from `blob`, unsynced, and link
    /// it for the transaction at `seq` in its own extents, its chunk
    /// hashes `hashes`.
    fn replay_link(
        &mut self,
        id: &[u8; 32],
        length: u64,
        hashes: &[u8],
        seq: u64,
        now_ns: u64,
        blob: &mut BlobSource<'_>,
    ) -> Result<(), Error> {
        let db = self.db;
        // Its store admitted it: it leaves only a checkpoint's room.
        let mut u =
            db.begin_upload_leaving(length, id, blob::MAX_UPLOAD_MS, Some(self.checkpoint_need))?;
        blob(id, length, &mut |d| u.write_unsynced(d))?;
        let t = u.end_unsynced()?;
        let mut runs = [0u8; MAX_RUNS * RUN_LEN];
        let mut got = std::mem::take(&mut self.link_hashes);
        // Taken, the ticket is the group's: spent when it ends, given
        // back when it is undone.
        let r = db
            .uploads_take(&t.add(), seq, now_ns, &mut runs, &mut got)
            .and_then(|(_, nr, nh)| {
                if got.get(..nh) != Some(hashes) {
                    return Err(Error::corrupt("blob bytes other than the entry's", 0));
                }
                let runs = runs.get(..nr).ok_or(Error::Invalid("blob link buffer"))?;
                self.linked_bytes = self.linked_bytes.saturating_add(length);
                self.group_linked = self.group_linked.saturating_add(length);
                self.apply_op(
                    Op::BlobLink {
                        id,
                        length,
                        runs,
                        hashes,
                    },
                    false,
                )
            });
        self.link_hashes = got;
        r
    }
}

/// What supplies an archived entry's blob to [`Engine::replay_archived`]:
/// called with its id and length, it writes the blob's bytes in order,
/// 64 KiB at most a call, through the sink it is given.
pub type BlobSource<'f> =
    dyn FnMut(&[u8; 32], u64, &mut dyn FnMut(&[u8]) -> Result<(), Error>) -> Result<(), Error> + 'f;

/// The cache an offline replay of any entry fits (DESIGN.md §17): every
/// page a group pins unsealed is one it allocated, and a group allocates
/// at most [`GROUP_ALLOCS`] blocks whatever its store's cache, beside
/// the default cache for the pages it reads. A replay starts smaller and
/// grows to this as an entry needs.
pub const REPLAY_FRAMES_MAX: usize = crate::cache::DEFAULT_FRAMES + GROUP_ALLOCS;

/// Read the entry at `lsn` of the ring `state` describes into `buf`, at
/// least [`crate::log::MAX_ENTRY`] bytes, as recovery reads one: either
/// copy that verifies at that position in the state's epoch. `None` when
/// none does there now: never written, overwritten by a later lap, or
/// torn. The archiver reads the ring so, beside the writer: an entry it
/// gets verified and is the one at `lsn`. It reads nothing at or past
/// the state's durable end, where the writer may be writing, and an
/// entry that would end past it is not one.
pub fn read_logged(
    storage: &dyn Storage,
    state: &LogState,
    lsn: u64,
    buf: &mut [u8],
) -> Result<Option<EntryHeader>, Error> {
    let ring = Ring::new(state.log_first, state.log_blocks)?;
    let room = state.end.lsn.saturating_sub(lsn).min(ring.bytes());
    if room < SECTOR64 {
        return Ok(None);
    }
    match read_entry(storage, ring, state.store_epoch, lsn, room, false, buf) {
        Ok(Found::Valid(h)) => Ok(Some(h)),
        Ok(Found::Claimed | Found::Nothing) | Err(Error::LogChanged) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Cursor slot `slot`'s value buffer of [`VALUE_MAX`] in `values`.
fn slot_value(values: &mut [u8], slot: usize) -> Result<&mut [u8], Error> {
    let at = slot
        .checked_mul(VALUE_MAX)
        .ok_or(Error::Invalid("cursor"))?;
    values
        .get_mut(at..at.saturating_add(VALUE_MAX))
        .ok_or(Error::Invalid("cursor"))
}

/// A running transaction's calls (DESIGN.md §12). Each checks the stop
/// and the deadline first; a failure stops the transaction for good.
impl<S: Storage + Copy, C: Clock> Engine<'_, S, C> {
    fn enter(&mut self) -> Result<(), Stop> {
        if let Some(s) = self.run.stop {
            return Err(s);
        }
        // No deadline (the writer's own programs, a re-run): no clock
        // read, which costs a system call on some clock sources.
        if self.run.deadline_ns != u64::MAX
            && self.db.clock().monotonic_ns() >= self.run.deadline_ns
        {
            return Err(self.halt(Stop::Abort(Abort::Deadline {
                call: self.run.call,
            })));
        }
        Ok(())
    }

    /// A cache miss past this send's allowance aborts `ReadBudget`,
    /// a page past its pin limit `Footprint`, a fixed bound `Budget`.
    fn halt(&mut self, s: Stop) -> Stop {
        let s = match s {
            Stop::Error(Error::ReadBudget) => Stop::Abort(Abort::ReadBudget {
                call: self.run.call,
            }),
            Stop::Error(Error::Budget) => Stop::Abort(Abort::Budget {
                call: self.run.call,
            }),
            Stop::Error(Error::Footprint) => Stop::Abort(Abort::Footprint {
                call: self.run.call,
            }),
            s => s,
        };
        self.run.stop = Some(s);
        s
    }

    /// Count one write of `bytes` log bytes, a table row's or not.
    fn spend(&mut self, row: bool, bytes: usize) -> Result<(), Error> {
        let r = &mut self.run;
        if r.ops >= MAX_TXN_OPS as u64
            || (row && r.row_writes >= MAX_ROW_WRITES)
            || r.payload.saturating_add(bytes) > MAX_TXN_PAYLOAD
        {
            return Err(Error::Budget);
        }
        r.ops += 1;
        r.row_writes += u64::from(row);
        r.payload += bytes;
        Ok(())
    }

    fn txn_get(&mut self, tree: u32, key: &[u8], f: &mut dyn FnMut(&[u8])) -> Result<bool, Error> {
        check_kv(key, None)?;
        let (fresh, root) = self.txn_tree(tree)?;
        visit(&mut self.run)?;
        if let Some(row) = self.ov.find(tree, key) {
            return Ok(row.map(f).is_some());
        }
        if fresh {
            return Ok(false);
        }
        let out = self
            .values
            .get_mut(MAX_CURSORS * VALUE_MAX..)
            .ok_or(Error::Invalid("value buffer"))?;
        let found = self
            .writer
            .get_into(root, key, Some(&self.run.reads), out)?;
        if let Some(n) = found {
            f(out.get(..n).unwrap_or_default());
        }
        Ok(found.is_some())
    }

    fn txn_open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<TxCursor, Error> {
        let (fresh, root) = self.txn_tree(tree)?;
        let epoch = self.ov.tree(tree).map_or(0, |t| t.epoch);
        let k = self
            .cursors
            .iter()
            .position(|c| c.id == 0)
            .ok_or(Error::Budget)?;
        self.run.next_cursor += 1;
        let id = self.run.next_cursor;
        let c = self.cursors.get_mut(k).ok_or(Error::Invalid("cursor"))?;
        let fwd = dir == Direction::Forward;
        c.from.set(if fwd { lo } else { hi })?;
        c.to.set(if fwd { hi } else { lo })?;
        c.base_done = fresh || root.is_empty();
        if !c.base_done {
            c.base = Cursor::writer(root, dir, c.from.start())?;
        }
        c.tree = tree;
        c.epoch = epoch;
        c.dir = dir;
        c.peek = None;
        c.last = None;
        c.done = false;
        c.id = id;
        Ok(TxCursor { slot: k, id })
    }

    /// The cursor's next row: the tree's next and the write set's
    /// next merged, the write set's winning a tie, a delete hiding a
    /// row. A visit is each row of the tree it reads ahead, each entry
    /// of the write set it passes or yields (a delete, a dropped tree's
    /// stale row, a row only the write set holds), and its end. Once
    /// ended, as when its tree is created or dropped, it stays ended.
    fn txn_next(&mut self, tc: &TxCursor, f: &mut dyn FnMut(&[u8], &[u8])) -> Result<bool, Error> {
        let c = self
            .cursors
            .get_mut(tc.slot)
            .filter(|c| c.id == tc.id && tc.id != 0)
            .ok_or(Error::Invalid("cursor closed"))?;
        if self.ov.tree(c.tree).map_or(0, |t| t.epoch) != c.epoch {
            c.done = true;
        }
        if c.done {
            visit(&mut self.run)?;
            return Ok(false);
        }
        let fwd = c.dir == Direction::Forward;
        loop {
            if !c.base_done && c.peek.is_none() {
                let mut budget = Budget {
                    rows: 1,
                    pages: u64::MAX,
                };
                let pk = &mut c.peek_key;
                let pv = slot_value(&mut self.values, tc.slot)?;
                let mut got = None;
                // Stopped after the row: the next leaf is read when
                // asked for, not ahead.
                c.base.next_into(
                    self.cache,
                    &mut budget,
                    Some(&self.run.reads),
                    pv,
                    |k, v| {
                        if let Some(dk) = pk.get_mut(..k.len()) {
                            dk.copy_from_slice(k);
                            got = Some((k.len(), v.len()));
                        }
                        false
                    },
                )?;
                match got {
                    Some((kl, vl))
                        if c.to.admits(c.peek_key.get(..kl).unwrap_or_default(), c.dir) =>
                    {
                        visit(&mut self.run)?;
                        c.peek = Some((kl, vl));
                    }
                    _ => c.base_done = true,
                }
            }
            let mut passed = 0;
            let next = self
                .ov
                .seek(c.tree, c.resume(), c.dir, &mut passed)
                .filter(|r| c.to.admits(r.key, c.dir));
            visits(&mut self.run, passed)?;
            let peek_key = c.peek.and_then(|(kl, _)| c.peek_key.get(..kl));
            let from_tree = match (peek_key, &next) {
                (None, None) => {
                    c.done = true;
                    visit(&mut self.run)?;
                    return Ok(false);
                }
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some(pk), Some(r)) => match pk.cmp(r.key) {
                    std::cmp::Ordering::Equal => {
                        // The write set's row replaces the tree's.
                        c.peek = None;
                        false
                    }
                    std::cmp::Ordering::Less => fwd,
                    std::cmp::Ordering::Greater => !fwd,
                },
            };
            if from_tree {
                let (kl, vl) = c.peek.take().ok_or(Error::Invalid("cursor"))?;
                let key = c.peek_key.get(..kl).unwrap_or_default();
                let value = slot_value(&mut self.values, tc.slot)?
                    .get(..vl)
                    .unwrap_or_default();
                f(key, value);
                if let Some(d) = c.last_key.get_mut(..kl) {
                    d.copy_from_slice(key);
                    c.last = Some(kl);
                }
                return Ok(true);
            }
            let Some(row) = next else {
                c.done = true;
                visit(&mut self.run)?;
                return Ok(false);
            };
            let replaced = c.peek.is_none() && peek_key.is_some();
            if let Some(d) = c.last_key.get_mut(..row.key.len()) {
                d.copy_from_slice(row.key);
                c.last = Some(row.key.len());
            }
            if let Some(value) = row.value {
                if !replaced {
                    visit(&mut self.run)?;
                }
                f(row.key, value);
                return Ok(true);
            }
            // A delete passed.
            visit(&mut self.run)?;
        }
    }

    fn txn_write(
        &mut self,
        w: Write,
        tree: u32,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(), Error> {
        check_kv(key, value)?;
        self.txn_tree(tree)?;
        let op = match value {
            Some(value) => Op::Put { tree, key, value },
            None => Op::Delete { tree, key },
        };
        let n = op
            .encoded_len()
            .ok_or(Error::Invalid("transaction field too long"))?;
        self.spend(w == Write::Row, n)?;
        self.ov.write(tree, key, value)
    }

    fn txn_tree_change(&mut self, tree: u32, kind: Option<u8>) -> Result<(), Error> {
        match kind {
            Some(_) => {
                if !creatable(tree) {
                    return Err(Error::Invalid("reserved tree id"));
                }
                if self.exists_now(tree)? {
                    return Err(Error::Invalid("tree exists"));
                }
                // Room is kept for the engine's trees until they exist,
                // so that a full tree table never refuses a receipt or a
                // link part way.
                let mut max = MAX_TREES;
                for t in [BLOBS, RECEIPTS, RECEIPT_EXPIRY] {
                    if self.tree_now(t)?.is_none() {
                        max -= 1;
                    }
                }
                if self.run.trees >= max {
                    return Err(Error::Invalid("too many trees"));
                }
                self.spend(false, 6)?;
                self.run.trees += 1;
            }
            None => {
                self.txn_tree(tree)?;
                self.spend(false, 5)?;
                self.run.trees = self.run.trees.saturating_sub(1);
            }
        }
        self.ov.change_tree(tree, kind)
    }

    fn txn_blob(&mut self, change: BlobChange) -> Result<(), Error> {
        if self.txn_blobs.len() >= MAX_BLOB_CHANGES {
            return Err(Error::Budget);
        }
        let mut n = match change {
            BlobChange::Add(add) => add.log_len(),
            BlobChange::Remove(_) => blob::REF_LEN,
        };
        if self.txn_blobs.is_empty() {
            n += BLOBS_TREE_LEN;
        }
        let r = &mut self.run;
        if r.payload.saturating_add(n) > MAX_TXN_PAYLOAD {
            return Err(Error::Budget);
        }
        r.payload += n;
        // Within the capacity checked above, so nothing grows.
        td_alloc::push_in(&td_alloc::Alloc::new(0), &mut self.txn_blobs, change)?;
        Ok(())
    }

    fn txn_result(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let len = self.run.result_len;
        let end = len.saturating_add(bytes.len());
        if end > MAX_RESULT {
            return Err(Error::Budget);
        }
        let at = self
            .run
            .answer
            .checked_mul(MAX_RESULT)
            .ok_or(Error::Invalid("answer"))?;
        self.answers
            .get_mut(at + len..at + end)
            .ok_or(Error::Invalid("answer"))?
            .copy_from_slice(bytes);
        self.run.result_len = end;
        Ok(())
    }
}

impl<S: Storage + Copy, C: Clock> Access for Engine<'_, S, C> {
    fn now_ms(&self) -> u64 {
        self.run.now_ms
    }

    fn commit_seq(&self) -> u64 {
        self.run.commit_seq
    }

    fn store_epoch(&self) -> [u8; 16] {
        // A transaction runs only once its epoch is the store's.
        self.store.superblock().store_epoch
    }

    fn set_call(&mut self, call: u16) {
        self.run.call = call;
    }

    fn get(&mut self, tree: u32, key: &[u8], f: &mut dyn FnMut(&[u8])) -> Result<bool, Stop> {
        self.enter()?;
        self.txn_get(tree, key, f)
            .map_err(|e| self.halt(Stop::Error(e)))
    }

    fn open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<TxCursor, Stop> {
        self.enter()?;
        self.txn_open(tree, dir, lo, hi)
            .map_err(|e| self.halt(Stop::Error(e)))
    }

    fn next(&mut self, c: &TxCursor, f: &mut dyn FnMut(&[u8], &[u8])) -> Result<bool, Stop> {
        self.enter()?;
        self.txn_next(c, f).map_err(|e| self.halt(Stop::Error(e)))
    }

    fn close(&mut self, c: TxCursor) {
        if let Some(slot) = self.cursors.get_mut(c.slot).filter(|s| s.id == c.id) {
            slot.id = 0;
        }
    }

    fn write(&mut self, w: Write, tree: u32, key: &[u8], value: Option<&[u8]>) -> Result<(), Stop> {
        self.enter()?;
        self.txn_write(w, tree, key, value)
            .map_err(|e| self.halt(Stop::Error(e)))
    }

    fn tree_change(&mut self, tree: u32, kind: Option<u8>) -> Result<(), Stop> {
        self.enter()?;
        self.txn_tree_change(tree, kind)
            .map_err(|e| self.halt(Stop::Error(e)))
    }

    fn blob(&mut self, change: BlobChange) -> Result<(), Stop> {
        self.enter()?;
        self.txn_blob(change).map_err(|e| self.halt(Stop::Error(e)))
    }

    fn result(&mut self, bytes: &[u8]) -> Result<(), Stop> {
        self.enter()?;
        self.txn_result(bytes)
            .map_err(|e| self.halt(Stop::Error(e)))
    }
}

/// Whether a refused maintenance step is retried at half its size: the
/// refusals that bound how much one transaction may change, and `Space`,
/// since a smaller step needs fewer blocks and maintenance is what frees
/// receipt space. `Busy("space awaits a checkpoint")` waits for the
/// checkpoint instead.
fn halves(e: &Error) -> bool {
    matches!(
        e,
        Error::Space
            | Error::Busy(
                BUSY_TXN_CACHE | BUSY_CACHE | BUSY_CACHE_TABLE | BUSY_RELEASES | BUSY_GROUP_ALLOCS
            )
    )
}

/// Run an open, failing `db` when it ends in a fatal error, so a failed
/// open never leaves a reusable store behind.
fn failing<S: Storage, C: Clock, T>(
    db: &Db<S, C>,
    f: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    let r = f();
    if let Err(e) = &r {
        if fatal(e) {
            db.fail();
        }
    }
    r
}

/// Call `open` again after each `LogChanged`, at most
/// [`RECOVERY_RETRIES`] times.
fn retry_open<T>(mut open: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    for _ in 0..RECOVERY_RETRIES {
        match open() {
            Err(Error::LogChanged) => continue,
            r => return r,
        }
    }
    match open() {
        Err(Error::LogChanged) => Err(Error::corrupt("log keeps changing during recovery", 0)),
        r => r,
    }
}

enum Found {
    Valid(EntryHeader),
    /// A header claims this position but the entry does not verify.
    Claimed,
    Nothing,
}

/// What pass one found (DESIGN.md §7): where the valid log ends, the
/// entries before it, and whether a torn entry ended it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Scanned {
    pub end: u64,
    pub entries: u64,
    pub torn: bool,
}

/// Read the entry at `lsn` into `buf`, at least a largest entry
/// ([`crate::log::MAX_ENTRY`] bytes), if a copy of it claims that position
/// in epoch `epoch`, fits `room` and verifies (DESIGN.md §7). Copy B is
/// read first, so that when A verifies the buffer holds it; B is read
/// again only when it alone verifies. Two verified copies that differ
/// are damage. A read error in one copy counts only when the other does
/// not verify, and in the `probe` only when the other copy cannot be
/// read either: idle log space with one bad sector must not leave the
/// store unopenable (DESIGN.md §7 step 4).
fn read_entry(
    storage: &dyn Storage,
    ring: Ring,
    epoch: [u8; 16],
    lsn: u64,
    room: u64,
    probe: bool,
    buf: &mut [u8],
) -> Result<Found, Error> {
    let b = read_copy(storage, ring, epoch, Mirror::B, lsn, room, buf);
    let a = read_copy(storage, ring, epoch, Mirror::A, lsn, room, buf);
    match (a, b) {
        (Ok(Found::Valid(ha)), Ok(Found::Valid(hb))) if ha.checksum != hb.checksum => {
            Err(Error::corrupt("log copies disagree", 0))
        }
        (Ok(Found::Valid(h)), _) => Ok(Found::Valid(h)),
        (_, Ok(Found::Valid(hb))) => {
            match read_copy(storage, ring, epoch, Mirror::B, lsn, room, buf)? {
                Found::Valid(h) if h == hb => Ok(Found::Valid(h)),
                _ => Err(Error::LogChanged),
            }
        }
        (Err(_), Ok(_)) | (Ok(_), Err(_)) if probe => Ok(Found::Nothing),
        (Err(e), _) | (_, Err(e)) => Err(e),
        (Ok(Found::Claimed), _) | (_, Ok(Found::Claimed)) => Ok(Found::Claimed),
        (Ok(Found::Nothing), Ok(Found::Nothing)) => Ok(Found::Nothing),
    }
}

/// Read one copy's entry at `lsn` into `buf`.
fn read_copy(
    storage: &dyn Storage,
    ring: Ring,
    epoch: [u8; 16],
    copy: Mirror,
    lsn: u64,
    room: u64,
    buf: &mut [u8],
) -> Result<Found, Error> {
    let head = buf
        .get_mut(..SECTOR64 as usize)
        .ok_or(Error::Invalid("group buffer"))?;
    ring.read(storage, copy, lsn, head)?;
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
        let after = lsn
            .checked_add(SECTOR64)
            .ok_or(Error::corrupt("log position", 0))?;
        ring.read(storage, copy, after, rest)?;
    }
    Ok(match buf.get(..size).and_then(crate::log::verify) {
        Some(v) if v == h => Found::Valid(h),
        _ => Found::Claimed,
    })
}

/// Where the entry `h` ends: a `u64`, as its parse holds, checked here
/// so that no caller relies on that.
fn entry_end(h: &EntryHeader) -> Result<u64, Error> {
    h.lsn
        .checked_add(h.size64())
        .ok_or(Error::corrupt("log position", 0))
}

/// What [`scan_log`] calls with each entry's header and payload.
pub(crate) type EntryFn<'f> = dyn FnMut(&EntryHeader, &[u8]) -> Result<(), Error> + 'f;

/// Pass one (DESIGN.md §7), reading only: from `sb`'s checkpoint, each
/// entry that verifies and chains, its payload validated and handed to
/// `each` with its header, to where the valid log ends; then the
/// probe, which finds a damaged durable entry before that end. Recovery
/// runs it, and so does an offline verify, which so judges the log as
/// an open would without writing. `buf` holds an entry.
pub(crate) fn scan_log(
    storage: &dyn Storage,
    ring: Ring,
    sb: &Superblock,
    buf: &mut [u8],
    each: &mut EntryFn<'_>,
) -> Result<Scanned, Error> {
    let bytes = ring.bytes();
    let epoch = sb.store_epoch;
    // The ring holds live log from here: under the archive, what it has
    // not copied lies before `log_lsn` (DESIGN.md §5), and neither the
    // read nor the probe comes round to it.
    let kept = superblock::kept_from(sb);
    let (mut lsn, mut chain, mut seq, mut now) =
        (sb.log_lsn, sb.log_chain, sb.commit_seq, sb.now_ms);
    let (mut entries, mut torn) = (0u64, false);
    // Every LSN below is checked, not only bounded by the superblock's
    // decode (`superblock::lsn_fits`): a superblock given here directly
    // cannot make it wrap or panic.
    let past = || Error::corrupt("log position", 0);
    loop {
        let room = bytes.saturating_sub(lsn.saturating_sub(kept));
        // A full ring ends the log: the next position is the oldest
        // live entry's.
        if room < SECTOR64 {
            break;
        }
        let h = match read_entry(storage, ring, epoch, lsn, room, false, buf)? {
            Found::Valid(h)
                if h.prev == chain
                    && seq.checked_add(1) == Some(h.first_seq)
                    && h.now_ms >= now =>
            {
                h
            }
            // An entry that verifies at its own position in this
            // store's epoch was written in this lap after its
            // predecessor was synced, so it chains unless damaged.
            Found::Valid(_) => return Err(Error::corrupt("log entry out of sequence", 0)),
            Found::Claimed => {
                torn = true;
                break;
            }
            Found::Nothing => break,
        };
        // A durable, checksummed entry that does not decode is damage
        // no crash explains.
        let payload = buf
            .get(HEADER..HEADER + h.payload_len())
            .ok_or(Error::Invalid("group buffer"))?;
        crate::log::validate(payload, h.count)?;
        each(&h, payload)?;
        entries += 1;
        lsn = lsn.checked_add(h.size64()).ok_or_else(past)?;
        chain = h.checksum;
        seq = h.last_seq();
        now = h.now_ms;
    }
    // Probe: a valid entry after the failure means the failure is a
    // damaged durable entry, not a torn tail. The next entry starts at
    // most one largest entry on, and before the ring comes round to the
    // entries already read.
    let last = lsn
        .saturating_add(PROBE)
        .min(kept.saturating_add(bytes).saturating_sub(SECTOR64));
    let mut p = lsn.checked_add(SECTOR64);
    while let Some(at) = p.filter(|&at| at <= last) {
        let room = bytes.saturating_sub(at.saturating_sub(kept));
        if let Found::Valid(_) = read_entry(storage, ring, epoch, at, room, true, buf)? {
            return Err(Error::corrupt("log entry damaged before the tail", 0));
        }
        p = at.checked_add(SECTOR64);
    }
    Ok(Scanned {
        end: lsn,
        entries,
        torn,
    })
}

/// Rows of a sealed tree, by a full scan; for the directory at open.
pub(crate) fn count_rows<S: Storage>(cache: &Cache<S>, root: Root) -> Result<u32, Error> {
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
    use crate::db::{DbConfig, Reader, DEFAULT_SNAPSHOT_MAX_MS};
    use crate::layout::LOG_FIRST;
    use crate::log::TxnRecord;

    /// The log's scan, given a superblock no decode admits, at the end
    /// of the LSNs or off a sector, neither wraps nor panics: its probe
    /// stops short of 2^64.
    #[test]
    fn scan_log_never_panics_at_the_end_of_the_lsns() {
        let s = SimStorage::new(1 << 20, 1 << 20, 1).unwrap();
        let ring = Ring::new(LOG_FIRST, 16).unwrap();
        let mut buf = vec![0u8; crate::log::MAX_ENTRY];
        for log_lsn in [
            u64::MAX - SECTOR64 + 1,
            u64::MAX - 2 * SECTOR64 + 1,
            u64::MAX - ring.bytes(),
            u64::MAX - 10,
        ] {
            let sb = Superblock {
                store_id: [1; 16],
                store_epoch: [2; 16],
                sequence: 1,
                parent: H128::default(),
                block_count: 256,
                log_first: LOG_FIRST,
                log_blocks: 16,
                commit_seq: 1,
                log_lsn,
                log_chain: H128::default(),
                now_ms: 0,
                directory_root: Default::default(),
                free_set_root: Default::default(),
                blocks_used: 0,
                flags: 0,
                archived_lsn: 0,
            };
            if let Ok(sc) = scan_log(&s, ring, &sb, &mut buf, &mut |_, _| Ok(())) {
                assert_eq!((sc.end, sc.entries), (log_lsn, 0), "{log_lsn:#x}");
            }
        }
    }

    fn kind_at(level: usize) -> Kind {
        if level == 0 {
            Kind::Leaf
        } else {
            Kind::Internal
        }
    }
    use crate::layout::SECTOR;
    use crate::log::ops_len;
    use crate::sim::{Fate, Rng, SimClock, SimStorage, WriteFault};
    use crate::simulate::{Batch, Model, Shape, SimOp, Workload};
    use crate::txn::Ops;
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};

    type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
    type Sim<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;
    type SimDb<'a> = Db<&'a SimStorage, &'a SimClock>;
    type Snap<'a> = Snapshot<'a, &'a SimStorage, &'a SimClock>;

    const FRAMES: usize = 256;

    fn new_db<S: Storage>(s: S, frames: usize, clock: &SimClock) -> Db<S, &SimClock> {
        let memory = td_alloc::Budget::new(usize::MAX).unwrap();
        new_db_in(&memory, s, frames, clock)
    }

    fn new_db_in<'a, S: Storage>(
        memory: &td_alloc::Budget,
        s: S,
        frames: usize,
        clock: &'a SimClock,
    ) -> Db<S, &'a SimClock> {
        Db::new(
            Cache::with_frames(memory, s, frames).unwrap(),
            clock,
            &DbConfig::default(),
        )
        .unwrap()
    }

    #[derive(Clone, Debug)]
    enum O {
        Put(u32, Vec<u8>, Vec<u8>),
        Del(u32, Vec<u8>),
        New(u32, u8),
        Drop(u32),
        /// Upload these bytes and reference the blob.
        BlobAdd(Vec<u8>),
        /// Drop a reference to the blob of these bytes.
        BlobDel(Vec<u8>),
    }

    fn blob_id(data: &[u8]) -> [u8; 32] {
        crate::checksum::sha256(data)
    }

    /// Upload `data` whole through `db`.
    fn upload<'d>(
        db: &'d SimDb<'d>,
        data: &[u8],
    ) -> Result<crate::blob::Ticket<'d, &'d SimStorage, &'d SimClock>, Error> {
        let mut u = db.begin_upload(data.len() as u64, &blob_id(data), 60_000)?;
        for frame in data.chunks(crate::blob::MAX_FRAME) {
            u.write(frame)?;
        }
        u.end()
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
        run_with(e, txns, false)
    }

    /// The op id of a workload transaction's receipt.
    fn tag_id(tag: u8) -> [u8; 16] {
        let mut id = [0; 16];
        id[0] = tag;
        id[15] = 1;
        id
    }

    /// Run `txns` as transactions of role 1, each with a receipt when
    /// `receipts`, its op id from its tag and its request its tag.
    fn run_with(e: &mut Sim<'_>, txns: &[T], receipts: bool) -> Result<GroupOutcome, Error> {
        let ops: Vec<Vec<Op<'_>>> = txns.iter().map(|t| tree_ops(&t.ops)).collect();
        // Uploads first, as a client does before it sends the calls.
        let db = e.db();
        let mut tickets = Vec::new();
        let mut blobs: Vec<Vec<BlobChange>> = Vec::new();
        for t in txns {
            let mut changes = Vec::new();
            for o in &t.ops {
                match o {
                    O::BlobAdd(data) => {
                        let ticket = upload(db, data)?;
                        changes.push(BlobChange::Add(ticket.add()));
                        tickets.push(ticket);
                    }
                    O::BlobDel(data) => changes.push(BlobChange::Remove(blob_id(data))),
                    _ => {}
                }
            }
            blobs.push(changes);
        }
        let base = plain(e);
        let progs: Vec<Ops<'_>> = ops
            .iter()
            .zip(&blobs)
            .map(|(ops, blobs)| Ops {
                ops,
                blobs,
                result: &[],
            })
            .collect();
        let recs: Vec<Request<'_>> = progs
            .iter()
            .zip(txns)
            .map(|(program, t)| {
                Request::Txn(TxnRequest {
                    program,
                    op_id: if receipts { tag_id(t.tag) } else { NO_OP_ID },
                    request: std::slice::from_ref(&t.tag),
                    ..base
                })
            })
            .collect();
        let o = e.run_group(&recs);
        drop(tickets);
        o
    }

    /// The tree ops of a test transaction; its blob changes go apart.
    fn tree_ops(ops: &[O]) -> Vec<Op<'_>> {
        ops.iter()
            .filter_map(|o| match o {
                O::Put(t, k, v) => Some(Op::Put {
                    tree: *t,
                    key: k,
                    value: v,
                }),
                O::Del(t, k) => Some(Op::Delete { tree: *t, key: k }),
                O::New(t, kind) => Some(Op::TreeNew {
                    tree: *t,
                    kind: *kind,
                }),
                O::Drop(t) => Some(Op::TreeDrop { tree: *t }),
                O::BlobAdd(_) | O::BlobDel(_) => None,
            })
            .collect()
    }

    /// A transaction with no receipt, valid now.
    fn plain<'a, S: Storage + Copy, C: Clock>(e: &Engine<'_, S, C>) -> TxnRequest<'a> {
        TxnRequest {
            role: 1,
            op_id: NO_OP_ID,
            epoch: e.superblock().store_epoch,
            expires_ms: e.store_now() + 3_600_000,
            schema_version: 0,
            statements: &[],
            request: &[],
            deadline_ns: u64::MAX,
            program: &Ops::EMPTY,
        }
    }

    /// The memory a test's model takes from.
    fn budget() -> td_alloc::Budget {
        td_alloc::Budget::with_reservation_limit(1 << 30, usize::MAX).unwrap()
    }

    /// An empty reference model (`simulate::Model`).
    fn new_model() -> Model {
        Model::new(&budget()).unwrap()
    }

    /// A copy of a model.
    fn copy(m: &Model) -> Model {
        m.try_copy().unwrap()
    }

    /// The rows of `tree` in a model, empty for a tree it lacks.
    fn tree_rows(m: &Model, tree: u32) -> Rows {
        m.tree(tree)
            .map(|t| t.rows().map(|(k, v)| (k.to_vec(), v.to_vec())).collect())
            .unwrap_or_default()
    }

    /// Apply a transaction the engine committed to the model.
    fn apply(model: &mut Model, t: &T) {
        for o in &t.ops {
            match o {
                O::BlobAdd(data) => model.apply(&Op::BlobRef {
                    id: &blob_id(data),
                    delta: 1,
                }),
                O::BlobDel(data) => model.apply(&Op::BlobRef {
                    id: &blob_id(data),
                    delta: -1,
                }),
                o => tree_ops(std::slice::from_ref(o))
                    .iter()
                    .try_for_each(|op| model.apply(op)),
            }
            .unwrap();
        }
    }

    /// Every row of `tree` in the snapshot, by a cursor in small steps.
    fn try_rows_at(snap: &Snap<'_>, tree: u32) -> Result<Rows, Error> {
        let mut c = snap.cursor(tree, Direction::Forward, Start::Edge)?;
        let mut out = Rows::new();
        let mut value = vec![0u8; VALUE_MAX];
        loop {
            let mut b = Budget { rows: 37, pages: 5 };
            let step = c.next_into(&mut b, &mut value, |k, v| {
                out.insert(k.to_vec(), v.to_vec());
                true
            })?;
            if step == Step::Done {
                return Ok(out);
            }
        }
    }

    fn rows_at(snap: &Snap<'_>, tree: u32) -> Rows {
        try_rows_at(snap, tree).unwrap()
    }

    fn rows(e: &Sim<'_>, tree: u32) -> Rows {
        rows_at(&e.snapshot().unwrap(), tree)
    }

    /// A snapshot's whole state, as a model: every tree but the
    /// engine's, and each blob's references, its bytes read whole.
    fn try_dump_at(snap: &Snap<'_>) -> Result<Model, Error> {
        Model::of(snap, &budget())
    }

    /// The engine's whole published state, as a model.
    fn dump(e: &Sim<'_>) -> Model {
        let snap = e.snapshot().unwrap();
        assert_eq!(snap.published(), e.published());
        assert_eq!(e.tree_count(), snap.published().trees);
        try_dump_at(&snap).unwrap()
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
                continue;
            }
            for i in 0..node.count() {
                if let Entry::Overflow(o) = node.entry(i).unwrap() {
                    for j in 0..o.pages() {
                        let p = o.page(j).unwrap();
                        let page = cache.read(p, Kind::Overflow, |b| *b).unwrap();
                        verify(&page, p, Kind::Overflow).unwrap();
                        let bytes = crate::page::overflow_bytes(&page).unwrap();
                        assert_eq!(bytes.len(), o.page_len(j));
                        pages.push(p.address);
                    }
                }
            }
        }
        pages
    }

    /// The overflow pages of the rows of `rows` under keys of their
    /// lengths.
    fn overflow_of(rows: &Rows) -> u64 {
        rows.iter()
            .map(|(k, v)| overflow_pages(k.len(), v.len()) as u64)
            .sum()
    }

    /// The structural oracle: every page verifies, the directory's
    /// counts are exact, and the live blocks are exactly the reachable
    /// ones (superblocks, log, free set, tree pages).
    fn check_structure(e: &Sim<'_>) {
        let cache = e.cache();
        let free = e.free_set().unwrap();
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
            assert_eq!(overflow_of(&r), info.overflow, "tree {tree} overflow");
            for a in pages {
                mark(a);
            }
            if tree == BLOBS {
                for (k, v) in r.iter().filter(|(k, _)| k[32] == 0) {
                    let head = crate::blob::Head::decode(v).unwrap();
                    assert_eq!(
                        head.parts(),
                        r.keys().filter(|x| x[..32] == k[..32]).count()
                    );
                    for run in head.runs() {
                        for a in run.start..run.start + u64::from(run.blocks) {
                            mark(a);
                        }
                    }
                }
            }
        }
        free.own_blocks(&mut mark);
        for b in 0..free.blocks() {
            assert_eq!(free.is_live(b), reach[b as usize], "block {b}");
            assert!(!(free.is_live(b) && free.is_reserved(b)), "block {b}");
        }
        assert_eq!(cache.unsealed(), 0);
    }

    /// A test transaction of a generated one's operations.
    fn owned(op: SimOp<'_>) -> O {
        match op {
            SimOp::Tree(Op::Put { tree, key, value }) => O::Put(tree, key.to_vec(), value.to_vec()),
            SimOp::Tree(Op::Delete { tree, key }) => O::Del(tree, key.to_vec()),
            SimOp::Tree(Op::TreeNew { tree, kind }) => O::New(tree, kind),
            SimOp::Tree(Op::TreeDrop { tree }) => O::Drop(tree),
            SimOp::BlobAdd(spec) => {
                let mut data = vec![0; spec.len as usize];
                spec.fill(0, &mut data);
                O::BlobAdd(data)
            }
            SimOp::BlobRemove(id) => panic!("a removal of {id:?} the test cannot name by bytes"),
            SimOp::Tree(op) => panic!("not a workload operation: {op:?}"),
        }
    }

    /// A group of transactions valid against `model`, from the shared
    /// workload generator (`simulate::Workload`) in its small shape.
    fn random_group(rng: &mut Rng, model: &Model, tag: &mut u8) -> Vec<T> {
        let b = budget();
        let mut w = Workload::new(Shape::SMALL, &b).unwrap();
        let mut batch = Batch::new(&b).unwrap();
        w.group(rng, model, &mut batch).unwrap();
        (0..batch.txns())
            .map(|i| {
                *tag = tag.wrapping_add(1);
                T {
                    tag: *tag,
                    ops: batch.ops(i).map(|(_, op)| owned(op)).collect(),
                }
            })
            .collect()
    }

    fn committed(o: &GroupOutcome) -> Vec<u64> {
        o.results()
            .iter()
            .map(|r| match r {
                Outcome::Committed(s) => *s,
                other => panic!("not committed: {other:?}"),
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
            overflow: 2,
        };
        assert_eq!(TreeInfo::decode(&info.encode()), Ok(info));
        let mut bad = info.encode();
        bad[24] = 0;
        assert!(TreeInfo::decode(&bad).is_err());
        bad[24] = 9;
        assert!(TreeInfo::decode(&bad).is_err());
        assert!(TreeInfo::decode(&bad[..57]).is_err());
    }

    #[test]
    fn groups_commit_and_survive_reopen() {
        let s = sim(1);
        let clock = SimClock::new(5_000);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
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
                Outcome::Committed(1),
                Outcome::Rejected(Error::Invalid("unknown tree")),
                Outcome::Committed(2),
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
            vec![O::Put(16, b"k".to_vec(), vec![0; VALUE_MAX + 1])],
            vec![O::Drop(16), O::Put(16, b"k".to_vec(), b"v".to_vec())],
        ];
        for ops in bad {
            let o = run(&mut e, &[T { tag: 9, ops }]).unwrap();
            assert!(matches!(
                o.results()[0],
                Outcome::Rejected(Error::Invalid(_))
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
        let db = new_db(&s, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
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
        let (_, report) = Engine::open(&db).unwrap();
        assert_eq!(report.entries_replayed, 0);
    }

    #[test]
    fn failed_engine_refuses_everything() {
        let s = sim(2);
        let clock = SimClock::new(0);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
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

    /// The model oracle through checkpoints, reopens and crashes, as the
    /// simulation soak drives it (`simulate::run`, DESIGN.md §19): a
    /// fixed seed whose run crashes and reopens often, its content
    /// digest checked against the model after every group and every
    /// recovery, and the structure verified after every recovery.
    #[test]
    fn model_with_checkpoints_reopens_and_crashes() {
        let config = crate::simulate::Config {
            seed: 78,
            steps: 300,
        };
        let s = crate::simulate::run(&config, &budget()).unwrap_or_else(|f| panic!("{f}"));
        assert!(
            s.restarts >= 8 && s.crashes >= 8 && s.recovery_cuts > 0,
            "{s}"
        );
        assert!(s.checkpoints > 10 && s.commits > 150, "{s}");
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
        // Blobs: two linked beside a row, then a duplicate of one while
        // the other loses its last reference; later the first goes too,
        // and a new upload follows a checkpoint.
        let (b1, b2) = (blob_bytes(70_000, 11), blob_bytes(20_000, 12));
        let mut txn = |ops: Vec<O>| {
            tag += 1;
            T { tag, ops }
        };
        acts.push(Act::Group(vec![
            txn(vec![
                O::BlobAdd(b1.clone()),
                O::Put(16, b"b1".to_vec(), b1[..32].to_vec()),
            ]),
            txn(vec![O::BlobAdd(b2.clone())]),
        ]));
        acts.push(Act::Group(vec![
            txn(vec![O::BlobAdd(b1.clone())]),
            txn(vec![O::BlobDel(b2.clone())]),
        ]));
        let late = vec![
            Act::Group(vec![txn(vec![
                O::BlobDel(b1.clone()),
                O::BlobDel(b1.clone()),
            ])]),
            Act::Checkpoint,
            Act::Group(vec![txn(vec![O::BlobAdd(blob_bytes(30_000, 13))])]),
        ];
        let mut ops: Vec<O> = (0..70)
            .filter(|k| k % 3 != 0)
            .map(|k| O::Del(16, row_key(k)))
            .collect();
        ops.extend(puts(16, 100..106, 900, 6));
        acts.push(group_of(ops, 16, &mut tag));
        // One rewrite per transaction: a transaction's own rewrites of
        // a key are one put in its record.
        acts.push(group_of(
            puts(17, std::iter::repeat_n(0, 60), 3900, 7),
            1,
            &mut tag,
        ));
        acts.push(Act::Checkpoint);
        acts.extend(late);
        acts.push(group_of(puts(16, 200..230, 3900, 8), 10, &mut tag));
        for (key, fill) in [(0, 9), (1, 10)] {
            acts.push(group_of(
                puts(17, std::iter::repeat_n(key, 60), 3900, fill),
                1,
                &mut tag,
            ));
        }
        acts
    }

    /// The model after every transaction of `acts`: log groups close at
    /// transaction boundaries, possibly inside one act.
    fn states_of(acts: &[Act]) -> Vec<(u64, Model)> {
        let mut states = vec![(0u64, new_model())];
        for a in acts {
            if let Act::Group(g) = a {
                for t in g {
                    let (seq, last) = states.last().unwrap();
                    let (seq, mut m) = (*seq, copy(last));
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
        /// A snapshot's read met the cut by evicting a dirty frame.
        reader_failed: bool,
    }

    /// Run `acts` on a new store with the power off after `cut` more
    /// writes, syncs or extensions. Readers are present: each act runs
    /// with the snapshots taken before it and the one before that
    /// pinned, and each is checked against the model as it is let go.
    /// Run `acts`, whose model states are `states` (`states_of`), with
    /// the power cut after `cut` writes and syncs.
    fn run_acts(
        s: &SimStorage,
        clock: &SimClock,
        acts: &[Act],
        states: &[(u64, Model)],
        cut: u64,
    ) -> Ran {
        let db = new_db(s, ENUM_FRAMES, clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        s.power_off_after(cut).unwrap();
        let mut ran = Ran {
            ring: e.log_capacity(),
            ..Ran::default()
        };
        let mut snaps: VecDeque<Snap<'_>> = VecDeque::new();
        for a in acts {
            snaps.push_back(db.snapshot().unwrap());
            if snaps.len() > 2 {
                let old = snaps.pop_front().unwrap();
                match try_dump_at(&old) {
                    Ok(m) => assert_eq!(user_trees(m), states[old.commit_seq() as usize].1),
                    // A read that evicted a dirty frame met the cut.
                    Err(err) => {
                        assert!(e.failed() && fatal(&err), "{err}");
                        ran.reader_failed = true;
                        break;
                    }
                }
            }
            let writes = s.stats().unwrap().writes;
            let ok = match a {
                Act::Group(g) => run_with(&mut e, g, true).map(|o| {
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
        drop(snaps);
        drop(e);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        ran
    }

    /// The log copy holding storage unit `unit`, if any, for a ring of
    /// `ring` bytes per copy.
    fn log_copy(unit: u64, ring: u64) -> Option<Mirror> {
        let at = (unit * SECTOR64).checked_sub(LOG_FIRST * BLOCK64)?;
        match at / ring {
            0 => Some(Mirror::A),
            1 => Some(Mirror::B),
            _ => None,
        }
    }

    /// Crash under fate 0 keep, 1 drop, 2 garbage, 3 random, or 5 and 6
    /// keep everything but copy A's or copy B's unsynced log units.
    fn crash(s: &SimStorage, fate: u64, ring: u64) {
        match fate {
            0 => s.crash_with(|_| Fate::Keep),
            1 => s.crash_with(|_| Fate::Drop),
            2 => s.crash_with(|_| Fate::Garbage),
            5 | 6 => {
                let lose = if fate == 5 { Mirror::A } else { Mirror::B };
                s.crash_with(|u| {
                    if log_copy(u.unit, ring) == Some(lose) {
                        Fate::Drop
                    } else {
                        Fate::Keep
                    }
                })
            }
            _ => s.crash_random(),
        }
        .unwrap();
    }

    /// Recover and hold the oracle: the state is the model at a
    /// transaction boundary at or after `acked`, the structure verifies,
    /// and nothing was rewritten between syncs.
    fn recovered(s: &SimStorage, clock: &SimClock, states: &[(u64, Model)], acked: u64, at: &str) {
        let db = new_db(s, ENUM_FRAMES, clock);
        let (e, _) = Engine::open(&db).unwrap_or_else(|err| panic!("{at}: {err}"));
        let seq = e.commit_seq();
        assert!(seq >= acked, "{at}: {seq} < {acked}");
        let (_, want) = states
            .iter()
            .find(|(s, _)| *s == seq)
            .unwrap_or_else(|| panic!("{at}: {seq} is no transaction boundary"));
        assert_eq!(&user_trees(dump(&e)), want, "{at}");
        // Every transaction through the recovered one has its receipt,
        // acknowledged or not, and none after it.
        let epoch = e.superblock().store_epoch;
        let receipts = receipts_of(&e);
        let mut seqs: Vec<u64> = receipts.iter().map(|(_, _, h)| h.commit_seq).collect();
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=seq).collect::<Vec<_>>(), "{at}");
        for (role, op_id, h) in &receipts {
            assert_eq!((*role, h.status), (1, Status::Committed), "{at}");
            let d = receipt::digest(1, &epoch, h.expires_ms, &op_id[..1]);
            assert_eq!(h.digest, d, "{at}");
        }
        if !receipts.is_empty() {
            assert_eq!(rows(&e, RECEIPT_EXPIRY).len(), receipts.len(), "{at}");
        }
        check_structure(&e);
        assert_eq!(e.free_set().unwrap().reserved(), 0, "{at}");
        drop(e);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0, "{at}");
    }

    /// Every receipt head of the published state: role, op id, head.
    fn receipts_of(e: &Sim<'_>) -> Vec<(u16, [u8; 16], Head)> {
        if e.tree_info(RECEIPTS).unwrap().is_none() {
            return Vec::new();
        }
        rows(e, RECEIPTS)
            .into_iter()
            .filter(|(k, _)| k[..] != receipt::HORIZON_KEY)
            .filter_map(|(k, v)| {
                let (role, op_id, part) = receipt::parse_key(&k).unwrap();
                (part == 0).then(|| (role, op_id, Head::decode(&v).unwrap()))
            })
            .collect()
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
                let ran = run_acts(&s, &clock, acts, states, cut);
                crash(&s, fate, ran.ring);
                s.power_off_after(rc).unwrap();
                let db = new_db(&s, ENUM_FRAMES, &clock);
                let opened = Engine::open(&db).is_ok();
                drop(db);
                assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
                let at = format!("cut {cut} fate {fate} recovery cut {rc} fate {rfate}");
                if opened {
                    // Nothing is left unsynced; this restores the power.
                    s.crash_with(|_| Fate::Garbage).unwrap();
                    done = true;
                } else {
                    crash(&s, rfate, ran.ring);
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
        let mut one_copy = [0u64; 2];
        let mut reader_failures = 0;
        let full = loop {
            let mut ran = Ran::default();
            let mut log_units = [false; 2];
            for fate in [0, 1, 2, 3, 5, 6] {
                // Losing one copy's units is new only where some are.
                if fate >= 5 && !log_units[fate as usize - 5] {
                    continue;
                }
                let s = sim(cut * 8 + fate);
                ran = run_acts(&s, &clock, &acts, &states, cut);
                reader_failures += u64::from(ran.reader_failed);
                let mut units = Vec::new();
                s.each_unsynced(|u| units.push(u.unit)).unwrap();
                for &u in &units {
                    match log_copy(u, ran.ring) {
                        Some(Mirror::A) => log_units[0] = true,
                        Some(Mirror::B) => log_units[1] = true,
                        None => {}
                    }
                }
                if fate >= 5 {
                    one_copy[fate as usize - 5] += 1;
                }
                crash(&s, fate, ran.ring);
                let at = format!("cut {cut} fate {fate}");
                recovered(&s, &clock, &states, ran.acked, &at);
                if fate == 0 && !units.is_empty() {
                    let step = units.len().div_ceil(TORN);
                    for &torn in units.iter().step_by(step) {
                        let s = sim(cut * 8 + 4);
                        let r = run_acts(&s, &clock, &acts, &states, cut);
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
        assert!(one_copy.iter().all(|&n| n >= 5), "{one_copy:?}");
        assert!(reader_failures > 0, "no reader met a cut");
    }

    fn big_groups(e: &mut Sim<'_>, n: u8, model: &mut Model) {
        for i in 0..n {
            let mut ops = vec![];
            if model.tree(16).is_none() {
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        big_groups(&mut e, 4, &mut model);
        let ring = e.log_capacity();
        drop(e);
        // The first entry, at LSN 0, is followed by durable ones. One
        // damaged copy is read from its twin.
        let a = LOG_FIRST * BLOCK64 + 1000;
        s.rot(a, 1).unwrap();
        let db = new_db(&s, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.torn_tail), (4, false));
        assert_eq!(dump(&e), model);
        drop(e);
        // The recovery checkpoint covers it; damage both copies of an
        // entry of a store that has not checkpointed past it.
        let s = sim(6);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        big_groups(&mut e, 4, &mut new_model());
        drop(e);
        s.rot(a, 1).unwrap();
        s.rot(a + ring, 1).unwrap();
        let db = new_db(&s, FRAMES, &clock);
        assert!(matches!(
            Engine::open(&db),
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
            let db = new_db(&s, FRAMES, &clock);
            let size = 4 << 20;
            let mut e = Engine::create(&db, &options(size)).unwrap();
            let mut model = new_model();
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
            let db = new_db(&s, FRAMES, &clock);
            let (e, report) = Engine::open(&db).unwrap();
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
        let db = new_db(&s, FRAMES, &clock);
        let opts = CreateOptions {
            log_bytes: 1 << 20,
            ..options(64 << 20)
        };
        let mut e = Engine::create(&db, &opts).unwrap();
        let mut model = new_model();
        big_groups(&mut e, 128, &mut model);
        assert_eq!(e.log_used(), e.log_capacity());
        drop(e);
        s.fail_reads(LOG_FIRST * BLOCK64, SECTOR).unwrap();
        let db = new_db(&s, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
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
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            big_groups(&mut e, 3, &mut model);
            let ring = e.log_capacity();
            let p = LOG_FIRST * BLOCK64 + (e.next_lsn + 2 * SECTOR64) % ring;
            drop(e);
            s.fail_reads(p, SECTOR).unwrap();
            if both {
                s.fail_reads(p + ring, SECTOR).unwrap();
            }
            let db = new_db(&s, FRAMES, &clock);
            let opened = Engine::open(&db);
            match opened {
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

    /// A torn entry X of several sectors, its first and some later units
    /// kept, then a shorter Y committed at its position with one copy
    /// lost or damaged: Y is read from its other copy, and X's remnant,
    /// past Y's end in the probed space, never verifies.
    #[test]
    fn a_shorter_entry_over_a_torn_one_survives_a_bad_copy() {
        // Storage units of 512 bytes from X's start: its third sector.
        const KEPT: std::ops::RangeInclusive<u64> = 16..=23;
        const UNIT: u64 = 512;
        for rot in [false, true] {
            let s = sim(32);
            let clock = SimClock::new(1);
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            big_groups(&mut e, 2, &mut model);
            let ring = e.log_capacity();
            let x_lsn = e.next_lsn;
            let a = LOG_FIRST * BLOCK64 + x_lsn % ring;
            // X reaches both copies; its sync never happens.
            s.power_off_after(2).unwrap();
            let x = T {
                tag: 8,
                ops: (0..5u8)
                    .map(|i| O::Put(16, vec![b'x', i], vec![8; 3000]))
                    .collect(),
            };
            assert!(run(&mut e, &[x]).is_err());
            drop(e);
            let (ua, ub) = (a / UNIT, (a + ring) / UNIT);
            let mut x_units = 0;
            s.each_unsynced(|u| x_units += u64::from((ua..ua + 64).contains(&u.unit)))
                .unwrap();
            assert!(x_units > *KEPT.end(), "X spans {x_units} units");
            let kept =
                |unit: u64, first: u64| unit == first || KEPT.contains(&unit.wrapping_sub(first));
            s.crash_with(|u| {
                if kept(u.unit, ua) || kept(u.unit, ub) {
                    Fate::Keep
                } else {
                    Fate::Drop
                }
            })
            .unwrap();
            let db = new_db(&s, FRAMES, &clock);
            let (mut e, report) = Engine::open(&db).unwrap();
            assert!(report.torn_tail);
            assert_eq!((e.commit_seq(), e.next_lsn), (2, x_lsn));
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
            assert!(
                e.next_lsn - x_lsn <= KEPT.start() * UNIT,
                "Y ends before X's remnant"
            );
            apply(&mut model, &y);
            drop(e);
            for start in [a, a + ring] {
                let mut unit = [0u8; 512];
                s.read_at(&mut unit, start + KEPT.start() * UNIT).unwrap();
                assert!(
                    unit.iter().filter(|&&b| b == 8).count() > 400,
                    "X's remnant"
                );
            }
            if rot {
                s.rot(a + 100, 1).unwrap();
            }
            let db = new_db(&s, FRAMES, &clock);
            let (e, report) = Engine::open(&db).unwrap_or_else(|err| panic!("rot {rot}: {err}"));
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        big_groups(&mut e, 3, &mut model);
        let before = copy(&model);
        let ring = e.log_capacity();
        let a = LOG_FIRST * BLOCK64 + e.next_lsn % ring;
        big_groups(&mut e, 1, &mut model);
        drop(e);
        s.rot(a + 100, 1).unwrap();
        s.rot(a + ring + 100, 1).unwrap();
        let db = new_db(&s, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        big_groups(&mut e, 2, &mut new_model());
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
            let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
            g.encode(&TxnRecord { ops: &ops }).unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            s.write_at(entry, copy).unwrap();
        }
        s.sync().unwrap();
        drop(e);
        let db = new_db(&s, FRAMES, &clock);
        assert!(matches!(
            Engine::open(&db),
            Err(Error::Corrupt(c)) if c.what == "log copies disagree"
        ));
    }

    #[test]
    fn torn_tail_is_dropped_and_logging_resumes() {
        let s = sim(7);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        big_groups(&mut e, 3, &mut model);
        let before = copy(&model);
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
        let db = new_db(&s, FRAMES, &clock);
        let (mut e, report) = Engine::open(&db).unwrap();
        assert!(report.torn_tail);
        assert_eq!(report.entries_replayed, 3);
        assert_eq!(dump(&e), before);
        check_structure(&e);
        // Logging continues over the torn entry's sectors.
        big_groups(&mut e, 2, &mut model);
        drop(e);
        let (e, report) = Engine::open(&db).unwrap();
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
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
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
            let db = new_db(&s, FRAMES, &clock);
            let (mut e, report) = Engine::open(&db).unwrap();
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
            let db = new_db(&s, FRAMES, &clock);
            let (e, _) = Engine::open(&db).unwrap();
            assert_eq!(dump(&e), model, "{doomed_fate:?}");
            check_structure(&e);
        }
    }

    #[test]
    fn store_clock_never_goes_back() {
        let s = sim(9);
        let clock = SimClock::new(50_000);
        let db = new_db(&s, FRAMES, &clock);
        let mut o = options(4 << 20);
        o.now_ms = 60_000;
        let mut e = Engine::create(&db, &o).unwrap();
        let t = |tag, ops| T { tag, ops };
        run(&mut e, &[t(1, vec![O::New(16, 0)])]).unwrap();
        // The superblock's floor holds against a wall clock behind it.
        assert_eq!(e.published().now_ms, 60_000);
        assert_eq!(db.store_now_ms().unwrap(), 60_000);
        assert_eq!(e.clock_gap_ms(), 10_000);
        clock.set_wall_ms(70_000);
        run(&mut e, &[t(2, vec![O::Put(16, b"a".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        clock.set_wall_ms(65_000);
        run(&mut e, &[t(3, vec![O::Put(16, b"b".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        // `Now` answers the floor a snapshot reads, not the wall.
        assert_eq!(db.store_now_ms().unwrap(), 70_000);
        drop(e);
        // Replay restores the floor from the log.
        let (mut e, _) = Engine::open(&db).unwrap();
        assert_eq!(e.published().now_ms, 70_000);
        assert_eq!(e.superblock().now_ms, 70_000);
        clock.set_wall_ms(80_000);
        assert_eq!(db.store_now_ms().unwrap(), 80_000);
        run(&mut e, &[t(4, vec![O::Put(16, b"c".to_vec(), vec![])])]).unwrap();
        assert_eq!(e.published().now_ms, 80_000);
        assert_eq!(e.clock_gap_ms(), 0);
    }

    #[test]
    fn full_log_refuses_before_applying() {
        let s = sim(10);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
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
                Outcome::Committed(_) => n += 1,
                Outcome::Rejected(err) => break err,
                other => panic!("{other:?}"),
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
        assert_eq!(o.results()[0], Outcome::Rejected(Error::Busy("log full")));
        assert_eq!((e.commit_seq(), s.stats().unwrap().writes), (seq, writes));
        // Not even its fixed record fits: its program does not run.
        let runs = AtomicU64::new(0);
        let p = Prog(|_: &mut Tx<'_>| {
            runs.fetch_add(1, SeqCst);
            Ok(())
        });
        assert_eq!(once(&mut e, &p), Outcome::Rejected(Error::Busy("log full")));
        assert_eq!(runs.load(SeqCst), 0);
        e.checkpoint().unwrap();
        assert_eq!(e.log_used(), 0);
        let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
        assert_eq!(committed(&o), vec![seq + 1]);
        // The ring wrapped: recovery reads across its end.
        drop(e);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!(report.entries_replayed, 1);
        assert_eq!(e.get(16, b"k", <[u8]>::len).unwrap(), Some(3900));
        check_structure(&e);
    }

    #[test]
    fn dropping_a_tall_tree_releases_every_page() {
        let s = sim(11);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        run(
            &mut e,
            &[T {
                tag: 0,
                ops: vec![O::New(16, 0), O::New(17, 0)],
            }],
        )
        .unwrap();
        let used = e.free_set().unwrap().used();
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
        assert_eq!(e.free_set().unwrap().used(), used + 1);
    }

    #[test]
    fn request_paths_do_not_allocate() {
        let s = SimStorage::with_admission(0, 16 << 20, 12, td_alloc::Alloc::new(8)).unwrap();
        let clock = SimClock::new(1);
        let memory = crate::cache::tests::setup_budget();
        let db = new_db_in(&memory, &s, FRAMES, &clock);
        Engine::create(&db, &options(4 << 20)).unwrap();
        let (mut e, _) = Engine::open(&db).unwrap();
        let mut rng = Rng::new(3);
        let mut model = new_model();
        let mut tag = 0;
        let groups: Vec<Vec<T>> = (0..20)
            .map(|_| {
                let g = random_group(&mut rng, &model, &mut tag);
                g.iter().for_each(|t| apply(&mut model, t));
                g
            })
            .collect();
        let ops: Vec<Vec<Vec<Op<'_>>>> = groups
            .iter()
            .map(|g| g.iter().map(|t| tree_ops(&t.ops)).collect())
            .collect();
        // Every transaction writes a receipt; each group also resends
        // one and resolves one, and maintenance runs.
        let base = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &[],
                result: b"ok",
            },
            schema_version: 7,
            statements: &[3, 4],
            request: b"calls",
            ..plain(&e)
        };
        let ids: Vec<Vec<[u8; 16]>> = (0..ops.len())
            .map(|i| {
                (0..ops[i].len())
                    .map(|j| {
                        [
                            i as u8 + 1,
                            j as u8 + 1,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            1,
                        ]
                    })
                    .collect()
            })
            .collect();
        let holds = |_: &[u32]| true;
        let progs: Vec<Vec<Ops<'_>>> = ops
            .iter()
            .map(|g| {
                g.iter()
                    .map(|ops| Ops {
                        ops,
                        result: b"ok",
                        ..Ops::EMPTY
                    })
                    .collect()
            })
            .collect();
        let recs: Vec<Vec<Request<'_>>> = progs
            .iter()
            .zip(&ids)
            .map(|(g, ids)| {
                let mut reqs: Vec<Request<'_>> = g
                    .iter()
                    .zip(ids)
                    .map(|(program, id)| {
                        Request::Txn(TxnRequest {
                            program,
                            op_id: *id,
                            ..base
                        })
                    })
                    .collect();
                reqs.push(Request::Txn(TxnRequest {
                    program: &g[0],
                    op_id: ids[0],
                    ..base
                }));
                reqs.push(Request::Resolve(ResolveRequest {
                    role: 1,
                    op_id: [9; 16],
                    epoch: base.epoch,
                    expires_ms: base.expires_ms,
                    holds: &holds,
                }));
                reqs
            })
            .collect();
        let mut value = vec![0u8; VALUE_MAX];
        crate::cache::tests::exhaust_setup(&memory);
        let held = memory.used();
        for (i, g) in recs.iter().enumerate() {
            // A snapshot and its cursor, held across a group and a
            // checkpoint, allocate nothing either.
            let snap = e.snapshot().unwrap();
            let mut cursor = snap.cursor(17, Direction::Reverse, Start::Edge).ok();
            let o = e.run_group(g).unwrap();
            // The resend is answered from its receipt; the first
            // Resolve fences, later ones find the fence.
            assert_eq!(o.committed as usize, g.len() - 2 + usize::from(i == 0));
            assert_eq!(e.answer_result(g.len() - 2), Some(&b"ok"[..]));
            e.get(16, b"ka", <[u8]>::len).ok();
            e.maintain(&[5]).unwrap();
            let _ = e.needs_maintenance();
            if i % 6 == 5 {
                e.checkpoint().unwrap();
            }
            let _ = e.needs_checkpoint();
            snap.get(16, b"ka", <[u8]>::len).ok();
            snap.tree_info(17).unwrap();
            if let Some(c) = cursor.as_mut() {
                let mut b = Budget { rows: 10, pages: 4 };
                c.next_into(&mut b, &mut value, |_, _| true).unwrap();
            }
        }
        assert_eq!(memory.used(), held);
        assert_eq!(user_trees(dump(&e)), model);
    }

    /// The trees a client created at or past the first user tree.
    fn user_trees(mut m: Model) -> Model {
        let low: Vec<u32> = m
            .trees()
            .map(|(id, _)| id)
            .filter(|&id| id < FIRST_USER_TREE)
            .collect();
        for id in low {
            m.remove_tree(id);
        }
        m
    }

    #[test]
    fn invalid_engine_cache_is_refused_before_reservation_or_io() {
        let disk = sim(13);
        let clock = SimClock::new(1);
        for (frames, error) in [
            (MIN_ENGINE_FRAMES - 1, "cache too small for the engine"),
            (MIN_ENGINE_FRAMES, "cache holds unwritten pages"),
            (MIN_ENGINE_FRAMES + 1, "cache holds unwritten pages"),
        ] {
            let budget = td_alloc::Budget::with_reservation_limit(usize::MAX, 2048).unwrap();
            let cache = Cache::with_frames(&budget, &disk, frames).unwrap();
            let db = Db::new(cache, &clock, &DbConfig::default()).unwrap();
            // An unsealed frame, or a dirty one.
            if frames >= MIN_ENGINE_FRAMES {
                let mut block = [0; BLOCK];
                Header::new(Kind::Bitmap, 1, 2).encode(&mut block);
                db.cache().install(1, &block).unwrap();
                if frames > MIN_ENGINE_FRAMES {
                    db.cache().seal(1).unwrap();
                }
            }
            while td_alloc::Reservations::admit_allocation(&budget).is_ok() {}
            let before = disk.stats().unwrap();
            assert_eq!(
                Engine::create(&db, &options(4 << 20)).err(),
                Some(Error::Invalid(error))
            );
            // Refused before anything changed.
            let unwritten = (db.cache().unsealed(), db.cache().dirty());
            assert_eq!(
                unwritten,
                (
                    usize::from(frames == MIN_ENGINE_FRAMES),
                    usize::from(frames > MIN_ENGINE_FRAMES)
                )
            );
            assert_eq!(Engine::open(&db).err(), Some(Error::Invalid(error)));
            assert_eq!(disk.stats().unwrap(), before);
        }
    }

    #[test]
    fn create_and_reopen_step_through_caller_admission() {
        let disk = sim(13);
        let clock = SimClock::new(1);
        let opts = options(4 << 20);
        for creating in [true, false] {
            if !creating {
                let selected = superblock::select_read_only(&disk).unwrap();
                let [_, twin] = superblock::pair_slots(selected.superblock.sequence);
                disk.write_at(&[0; 4096], u64::from(twin) * BLOCK64)
                    .unwrap();
                disk.sync().unwrap();
            }
            let before = disk.stats().unwrap();
            let mut refused_engine = false;
            let mut finished = false;
            for attempts in 0..512 {
                let budget =
                    td_alloc::Budget::with_reservation_limit(usize::MAX, attempts).unwrap();
                let result = (|| -> Result<(), Error> {
                    let cache = Cache::with_frames(&budget, &disk, MIN_ENGINE_FRAMES)?;
                    let config = DbConfig {
                        readers: 4,
                        blob_max: 1 << 20,
                        ..DbConfig::default()
                    };
                    let db = Db::new(cache, &clock, &config)?;
                    let engine = if creating {
                        Engine::create(&db, &opts)
                    } else {
                        Engine::open(&db).map(|(engine, report)| {
                            assert!(report.superblock_repaired);
                            engine
                        })
                    };
                    if matches!(engine, Err(Error::Alloc)) {
                        assert_eq!(db.available().unwrap(), 0);
                        refused_engine = true;
                    }
                    let mut engine = engine?;
                    if creating {
                        run(
                            &mut engine,
                            &[T {
                                tag: 0,
                                ops: vec![O::New(16, 0)],
                            }],
                        )?;
                    } else {
                        assert!(engine.commit_seq() > 0);
                    }
                    Ok(())
                })();
                if result.is_ok() {
                    finished = true;
                    break;
                }
                assert_eq!(result, Err(Error::Alloc), "limit {attempts}");
                let after = disk.stats().unwrap();
                assert_eq!((after.writes, after.syncs), (before.writes, before.syncs));
                if creating {
                    assert_eq!(disk.size().unwrap(), 0);
                }
            }
            assert!(refused_engine && finished);
        }
    }

    /// A transaction that would pin more than half the cache aborts
    /// alone: the group is discarded and its other members applied
    /// again, so they still commit, with dense sequences.
    #[test]
    fn oversized_transaction_aborts_alone() {
        let s = sim(14);
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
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
                Outcome::Committed(2),
                Outcome::Rejected(Error::Busy("transaction exceeds the cache")),
                Outcome::Committed(3),
            ]
        );
        assert!(!e.failed());
        let mut model = new_model();
        model.apply(&Op::TreeNew { tree: 16, kind: 0 }).unwrap();
        apply(&mut model, &small(1, b"a"));
        apply(&mut model, &small(3, b"c"));
        assert_eq!(dump(&e), model);
        check_structure(&e);
        drop(e);
        let (e, _) = Engine::open(&db).unwrap();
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
                Outcome::Committed(_) => {
                    apply(model, &t);
                    k += 1;
                }
                Outcome::Rejected(Error::Busy("space awaits a checkpoint")) => {
                    e.checkpoint().unwrap()
                }
                Outcome::Rejected(Error::Space) => return k,
                Outcome::Aborted(_) | Outcome::Absent | Outcome::Forgotten => panic!(),
                Outcome::Rejected(err) => panic!("{err}"),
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        fill(&mut e, &mut model, 16, 0);
        for n in [3u32, 4000] {
            let t = T {
                tag: 2,
                ops: (0..n).map(|i| O::New(100 + i, 0)).collect(),
            };
            let o = run(&mut e, &[t]).unwrap();
            assert!(
                matches!(o.results()[0], Outcome::Rejected(Error::Space)),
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
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(48 << 20)).unwrap();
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        for tree in 16..19 {
            new_tree(&mut e, &mut model, tree);
        }
        e.checkpoint().unwrap();
        // Each op needs release room for the directory updates its
        // group owes: 66 runs with one changed tree, 98 with two, 130
        // with three. Room for one: the second tree is refused at once.
        let pending = e.free_set().unwrap().pending_releases();
        e.free_set().unwrap().cap_release_queue(pending + 80);
        let put = |tag, tree: u32| T {
            tag,
            ops: vec![O::Put(tree, vec![tag], vec![tag; 10])],
        };
        let o = run(&mut e, &[put(1, 16), put(2, 17), put(3, 16)]).unwrap();
        let full = Outcome::Rejected(Error::Busy("release queue full"));
        assert_eq!(o.results(), &[Outcome::Committed(4), full, full]);
        assert_eq!(e.discards, 0);
        apply(&mut model, &put(1, 16));
        // Room for two: the third is refused part way through `both`.
        let pending = e.free_set().unwrap().pending_releases();
        e.free_set().unwrap().cap_release_queue(pending + 110);
        let both = T {
            tag: 4,
            ops: vec![O::Put(17, vec![4], vec![4]), O::Put(18, vec![4], vec![4])],
        };
        let o = run(&mut e, &[put(5, 16), both]).unwrap();
        assert_eq!(o.results(), &[Outcome::Committed(5), full]);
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
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        new_tree(&mut e, &mut model, 17);
        e.checkpoint().unwrap();
        let used = e.free_set().unwrap().used();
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
        let pending = e.free_set().unwrap().pending_releases();
        e.free_set().unwrap().cap_release_queue(pending + 60);
        let drop16 = T {
            tag: 2,
            ops: vec![O::Drop(16)],
        };
        assert_eq!(
            committed(&run(&mut e, std::slice::from_ref(&drop16)).unwrap()).len(),
            1
        );
        apply(&mut model, &drop16);
        assert_eq!(e.free_set().unwrap().bulk_pending(), pages);
        e.checkpoint().unwrap();
        assert_eq!(e.free_set().unwrap().bulk_pending(), 0);
        assert_eq!(e.free_set().unwrap().used(), used);
        check_structure(&e);
        // In a group discarded after it, the drop is undone and redone.
        e.free_set().unwrap().cap_release_queue(RELEASE_RUNS);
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
        assert!(matches!(o.results()[0], Outcome::Committed(_)));
        assert_eq!(
            o.results()[1],
            Outcome::Rejected(Error::Busy("transaction exceeds the cache"))
        );
        assert_eq!(e.discards, 1);
        apply(&mut model, &drop18);
        assert_eq!(e.free_set().unwrap().bulk_pending(), pages);
        assert_eq!(dump(&e), model);
        check_structure(&e);
        drop(e);
        let (e, _) = Engine::open(&db).unwrap();
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Sealing seals the directory between its updates when they pin a
    /// quarter of the cache; later updates copy what it sealed.
    #[test]
    fn many_changed_trees_seal_the_directory_in_batches() {
        let s = sim(24);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        e.dir_seal_pins = 2;
        let mut model = new_model();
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
        let (e, _) = Engine::open(&db).unwrap();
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
        // Two transactions of a thousand leaves each pin under a quarter.
        let db = new_db(&s, 9000, &clock);
        // A ring of 9 MiB: the largest entry and a few more.
        let opts = CreateOptions {
            log_bytes: 18 << 20,
            ..options(72 << 20)
        };
        let mut e = Engine::create(&db, &opts).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        // Distinct keys: a transaction's rewrites of one key log once.
        let value = vec![5u8; 3988];
        let keys: Vec<[u8; 2]> = (0..1049u16).map(u16::to_be_bytes).collect();
        let ops: Vec<Op<'_>> = keys[..1048]
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let last = vec![5u8; 1239];
        let mut ops = ops;
        ops.push(Op::Put {
            tree: 16,
            key: &keys[1048],
            value: &last,
        });
        assert_eq!(ops_len(&ops), Some(MAX_TXN_PAYLOAD));
        let txn = Request::Txn(TxnRequest {
            program: &Ops {
                ops: &ops,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        });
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
        let db = new_db(&s, FRAMES, &clock);
        assert!(matches!(
            Engine::open(&db),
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
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            big_groups(&mut e, 2, &mut model);
            let ops = [Op::TreeNew { tree: 20, kind: 0 }];
            let txn = TxnRecord { ops: &ops };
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
            let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
            g.encode(&txn).unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            e.ring.write(e.store().storage(), seal.lsn, entry).unwrap();
            s.sync().unwrap();
            drop(e);
            let db = new_db(&s, FRAMES, &clock);
            assert!(matches!(
                Engine::open(&db),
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
                let db = new_db(&s, FRAMES, &clock);
                let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
                let mut model = new_model();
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
                let db = new_db(&s, FRAMES, &clock);
                let opened = Engine::open(&db).is_ok();
                drop(db);
                if opened {
                    done = true;
                }
                let lose = if garbage { Fate::Garbage } else { Fate::Drop };
                s.crash_with(|u| if u.doomed { Fate::Drop } else { lose })
                    .unwrap();
                let db = new_db(&s, FRAMES, &clock);
                let (e, _) =
                    Engine::open(&db).unwrap_or_else(|err| panic!("recovery cut {rc}: {err}"));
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

    fn commit_one(e: &mut Sim<'_>, model: &mut Model, ops: Vec<O>) {
        let t = T { tag: 9, ops };
        let o = run(e, std::slice::from_ref(&t)).unwrap();
        committed(&o);
        apply(model, &t);
    }

    type States = std::sync::Mutex<BTreeMap<u64, Model>>;

    /// The model the writer recorded for `seq`, which it does just after
    /// publishing it; `None` once the writer is done without it.
    fn state_at(states: &States, seq: u64, done: &AtomicBool) -> Option<Model> {
        loop {
            let finished = done.load(SeqCst);
            if let Some(m) = states.lock().unwrap().get(&seq) {
                return Some(copy(m));
            }
            if finished {
                return None;
            }
            std::thread::yield_now();
        }
    }

    /// Sets the flag when dropped, so readers stop however the writer
    /// leaves.
    struct DoneOnDrop<'a>(&'a AtomicBool);

    impl Drop for DoneOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }

    /// Readers on several threads hold snapshots across many groups and
    /// checkpoints; each matches the model at its sequence before and
    /// after two checkpoints, which reclaim everything not pinned, and a
    /// cursor opened before them finishes after.
    #[test]
    fn snapshots_on_many_threads_match_the_model() {
        const READERS: usize = 4;
        const GROUPS: usize = 300;
        // A quarter of the store, far more than one group takes.
        const ROOM: u64 = 512;
        let s = sim(41);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let states: States = std::sync::Mutex::new(BTreeMap::from([(0u64, new_model())]));
        let checkpoints = AtomicU64::new(0);
        let done = AtomicBool::new(false);
        let reader = || {
            let mut held = 0;
            while !done.load(SeqCst) {
                let snap = db.snapshot().unwrap();
                let seq = snap.commit_seq();
                let Some(want) = state_at(&states, seq, &done) else {
                    break;
                };
                assert_eq!(try_dump_at(&snap).unwrap(), want, "at {seq}");
                let tree = want.trees().next().map_or(16, |(id, _)| id);
                let mut part = Rows::new();
                let mut cursor = snap.cursor(tree, Direction::Forward, Start::Edge).ok();
                let mut value = vec![0u8; VALUE_MAX];
                if let Some(c) = cursor.as_mut() {
                    let mut b = Budget { rows: 3, pages: 2 };
                    c.next_into(&mut b, &mut value, |k, v| {
                        part.insert(k.to_vec(), v.to_vec());
                        true
                    })
                    .unwrap();
                }
                let c0 = checkpoints.load(SeqCst);
                while checkpoints.load(SeqCst) < c0 + 2 && !done.load(SeqCst) {
                    std::thread::yield_now();
                }
                if checkpoints.load(SeqCst) >= c0 + 2 {
                    held += 1;
                }
                assert_eq!(try_dump_at(&snap).unwrap(), want, "at {seq}");
                if let Some(c) = cursor.as_mut() {
                    loop {
                        let mut b = Budget { rows: 7, pages: 3 };
                        let step = c
                            .next_into(&mut b, &mut value, |k, v| {
                                part.insert(k.to_vec(), v.to_vec());
                                true
                            })
                            .unwrap();
                        if step == Step::Done {
                            break;
                        }
                    }
                    assert_eq!(part, tree_rows(&want, tree), "cursor at {seq}");
                }
            }
            held
        };
        let held: usize = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS).map(|_| scope.spawn(reader)).collect();
            let finish = DoneOnDrop(&done);
            let mut rng = Rng::new(17);
            let mut model = new_model();
            let mut tag = 0;
            for i in 0..GROUPS {
                // A reader that the machine lets wait pins what each
                // group releases. It lets go two checkpoints later. Not on
                // a refusal, which could take one transaction out of a
                // group whose later ones build on it.
                let since = std::time::Instant::now();
                while space_of(&e).usable() < ROOM {
                    assert!(
                        since.elapsed() < std::time::Duration::from_secs(60),
                        "no reader let go: {:?}",
                        space_of(&e)
                    );
                    e.checkpoint().unwrap();
                    checkpoints.fetch_add(1, SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                let g = random_group(&mut rng, &model, &mut tag);
                let o = run(&mut e, &g).unwrap();
                // One publication per call, each recorded below.
                assert_eq!(o.groups, 1);
                committed(&o);
                g.iter().for_each(|t| apply(&mut model, t));
                states.lock().unwrap().insert(e.commit_seq(), copy(&model));
                if i % 4 == 3 || e.needs_checkpoint() {
                    e.checkpoint().unwrap();
                    checkpoints.fetch_add(1, SeqCst);
                }
            }
            drop(finish);
            readers.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert!(held >= READERS, "{held} snapshots held across checkpoints");
        assert_eq!(db.snapshots(), 0);
        e.checkpoint().unwrap();
        assert_eq!(e.free_set().unwrap().pending_releases(), 0);
        check_structure(&e);
    }

    /// Readers on several threads read snapshots again and again while
    /// the writer rewrites every row, moves the clock past the age limit
    /// and checkpoints, which revokes them and lets their blocks be
    /// reused under them: every read gives the model's rows at its
    /// sequence or `SnapshotExpired`, and some expire.
    #[test]
    fn revocation_under_real_threads_never_reads_wrong_data() {
        const READERS: usize = 4;
        const ROUNDS: u8 = 48;
        let s = sim(45);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        let mut ops = vec![O::New(16, 0)];
        ops.extend(puts(16, 0..40, 3000, 0));
        commit_one(&mut e, &mut model, ops);
        let states: States =
            std::sync::Mutex::new(BTreeMap::from([(e.commit_seq(), copy(&model))]));
        let done = AtomicBool::new(false);
        let (correct, expired) = (AtomicU64::new(0), AtomicU64::new(0));
        let reader = || {
            while !done.load(SeqCst) {
                let snap = match db.snapshot() {
                    Ok(snap) => snap,
                    Err(Error::Busy(_)) => continue,
                    Err(err) => panic!("{err}"),
                };
                let Some(want) = state_at(&states, snap.commit_seq(), &done) else {
                    break;
                };
                for _ in 0..4 {
                    match try_dump_at(&snap) {
                        Ok(m) => {
                            assert_eq!(m, want, "at {}", snap.commit_seq());
                            correct.fetch_add(1, SeqCst);
                        }
                        Err(Error::SnapshotExpired) => {
                            expired.fetch_add(1, SeqCst);
                            break;
                        }
                        // Every frame locked or pinned for a moment:
                        // retryable, and it says nothing of the data.
                        Err(Error::Busy("cache")) => break,
                        Err(err) => panic!("{err}"),
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS).map(|_| scope.spawn(reader)).collect();
            let finish = DoneOnDrop(&done);
            for round in 1..=ROUNDS {
                for k in (0..40).step_by(10) {
                    commit_one(&mut e, &mut model, puts(16, k..k + 10, 3000, round));
                    states.lock().unwrap().insert(e.commit_seq(), copy(&model));
                }
                if round % 3 == 0 {
                    // Expire whatever is held now, then reclaim under it.
                    while db.snapshots() == 0 && !readers.iter().all(|h| h.is_finished()) {
                        std::thread::yield_now();
                    }
                    clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
                }
                e.checkpoint().unwrap();
            }
            drop(finish);
            readers.into_iter().for_each(|h| h.join().unwrap());
        });
        let (correct, expired) = (correct.into_inner(), expired.into_inner());
        assert!(
            correct > 0 && expired > 0,
            "{correct} correct, {expired} expired"
        );
        assert!(!db.failed() && !e.failed());
        assert_eq!(db.snapshots(), 0);
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Tree 16 read through `w`, a reader `within`, by a cursor in
    /// small steps and a get of each row it gave, as a model.
    fn try_within_at(w: &Reader<'_, '_, &SimStorage, &SimClock>) -> Result<Model, Error> {
        let t = w.tree(16)?.ok_or(Error::Invalid("no tree 16"))?;
        let mut m = new_model();
        m.apply(&Op::TreeNew { tree: 16, kind: 0 })?;
        let mut rows = Rows::new();
        let mut c = w.cursor(&t, Direction::Forward, Start::Edge)?;
        loop {
            let mut pace = btree::Budget { rows: 3, pages: 2 };
            let step = c.next(&mut pace, |k, v| {
                rows.insert(k.to_vec(), v.to_vec());
                true
            })?;
            if step == Step::Done {
                break;
            }
        }
        for (k, v) in &rows {
            let got = w.get(&t, k, |g| g == v.as_slice())?;
            if got != Some(true) {
                return Err(Error::Invalid("a get unlike the cursor's row"));
            }
            m.apply(&Op::Put {
                tree: 16,
                key: k,
                value: v,
            })?;
        }
        Ok(m)
    }

    /// [`revocation_under_real_threads_never_reads_wrong_data`] with
    /// readers `within` (DESIGN.md §10), each holding its snapshot for
    /// many reads: past the age limit they read on, by the word alone,
    /// until the checkpoint revokes the slot and reuses its blocks;
    /// every read gives the model's rows at its sequence or
    /// `SnapshotExpired`, and once a snapshot answered that, every later
    /// read through it does.
    #[test]
    fn within_readers_past_the_age_never_read_wrong_data() {
        const READERS: usize = 4;
        const ROUNDS: u8 = 48;
        let s = sim(46);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        let mut ops = vec![O::New(16, 0)];
        ops.extend(puts(16, 0..40, 3000, 0));
        commit_one(&mut e, &mut model, ops);
        let states: States =
            std::sync::Mutex::new(BTreeMap::from([(e.commit_seq(), copy(&model))]));
        let done = AtomicBool::new(false);
        let (correct, expired, past) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let max_ns = DEFAULT_SNAPSHOT_MAX_MS * 1_000_000;
        let reader = || {
            while !done.load(SeqCst) {
                let snap = match db.snapshot() {
                    Ok(snap) => snap,
                    Err(Error::Busy(_)) => continue,
                    Err(err) => panic!("{err}"),
                };
                let Some(want) = state_at(&states, snap.commit_seq(), &done) else {
                    break;
                };
                // Judged once, here; read through it past the age.
                let w = match snap.within() {
                    Ok(w) => w,
                    Err(Error::SnapshotExpired) => continue,
                    Err(err) => panic!("{err}"),
                };
                let mut gone = false;
                for _ in 0..64 {
                    let old = snap.age_ns() > max_ns;
                    match try_within_at(&w) {
                        Ok(m) => {
                            assert!(!gone, "a read after SnapshotExpired");
                            assert_eq!(m, want, "at {}", snap.commit_seq());
                            correct.fetch_add(1, SeqCst);
                            if old {
                                past.fetch_add(1, SeqCst);
                            }
                        }
                        Err(Error::SnapshotExpired) => {
                            gone = true;
                            expired.fetch_add(1, SeqCst);
                        }
                        Err(Error::Busy("cache")) => break,
                        Err(err) => panic!("{err}"),
                    }
                    if done.load(SeqCst) {
                        break;
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS).map(|_| scope.spawn(reader)).collect();
            let finish = DoneOnDrop(&done);
            for round in 1..=ROUNDS {
                for k in (0..40).step_by(10) {
                    commit_one(&mut e, &mut model, puts(16, k..k + 10, 3000, round));
                    states.lock().unwrap().insert(e.commit_seq(), copy(&model));
                }
                if round % 3 == 0 {
                    while db.snapshots() == 0 && !readers.iter().all(|h| h.is_finished()) {
                        std::thread::yield_now();
                    }
                    clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
                    // Let a reader read past the age before the
                    // checkpoint revokes it, for a while at most.
                    let before = past.load(SeqCst);
                    let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
                    while past.load(SeqCst) == before
                        && std::time::Instant::now() < until
                        && !readers.iter().all(|h| h.is_finished())
                    {
                        std::thread::yield_now();
                    }
                }
                e.checkpoint().unwrap();
            }
            drop(finish);
            readers.into_iter().for_each(|h| h.join().unwrap());
        });
        let (correct, expired, past) = (
            correct.into_inner(),
            expired.into_inner(),
            past.into_inner(),
        );
        assert!(
            correct > 0 && expired > 0 && past > 0,
            "{correct} correct, {expired} expired, {past} past the age"
        );
        assert!(!db.failed() && !e.failed());
        assert_eq!(db.snapshots(), 0);
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    #[test]
    fn reader_slots_run_out_and_come_back() {
        let s = sim(42);
        let clock = SimClock::new(1);
        let config = DbConfig {
            readers: 3,
            ..DbConfig::default()
        };
        let db = Db::new(Cache::small(&s, FRAMES).unwrap(), &clock, &config).unwrap();
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let mut held = Vec::new();
        for i in 0..3u8 {
            held.push((e.snapshot().unwrap(), copy(&model)));
            commit_one(&mut e, &mut model, vec![O::Put(16, vec![i], vec![i; 100])]);
        }
        assert_eq!(e.snapshot().err(), Some(Error::Busy("readers")));
        assert_eq!(db.snapshot().err(), Some(Error::Busy("readers")));
        assert_eq!(db.oldest_pin().unwrap().commit, 1);
        e.checkpoint().unwrap();
        for (snap, want) in &held {
            assert_eq!(&try_dump_at(snap).unwrap(), want);
        }
        held.remove(0);
        assert_eq!(db.oldest_pin().unwrap().commit, 2);
        let fresh = e.snapshot().unwrap();
        assert_eq!(try_dump_at(&fresh).unwrap(), model);
        drop(fresh);
        held.clear();
        assert_eq!(
            (db.snapshots(), db.oldest_pin().unwrap().commit),
            (0, u64::MAX)
        );
        // A failed store gives no snapshot.
        s.fail_next_sync().unwrap();
        assert!(run(
            &mut e,
            &[T {
                tag: 1,
                ops: vec![O::Del(16, vec![0])]
            }]
        )
        .is_err());
        assert_eq!(db.snapshot().err(), Some(Error::Failed));
    }

    /// Every row under a sealed root, by a cursor in small steps.
    fn scan_root(cache: &Cache<&SimStorage>, root: Root) -> Result<Rows, Error> {
        let mut c = Cursor::new(root, Direction::Forward, Start::Edge)?;
        let mut out = Rows::new();
        loop {
            let mut b = Budget { rows: 7, pages: 3 };
            let step = c.next(cache, &mut b, |k, v| {
                out.insert(k.to_vec(), v.to_vec());
                true
            })?;
            if step == Step::Done {
                return Ok(out);
            }
        }
    }

    /// A snapshot past the age limit: its reads fail, its pin stops
    /// holding back reclaim, and once its pages are reused, reads that
    /// passed the check before the revocation still never return wrong
    /// data.
    #[test]
    fn an_expired_snapshot_never_reads_reused_blocks() {
        let s = sim(43);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        let mut ops = vec![O::New(16, 0)];
        ops.extend(puts(16, 0..40, 3000, 1));
        commit_one(&mut e, &mut model, ops);
        let want = copy(&model);
        let old = e.snapshot().unwrap();
        let root = old.tree_info(16).unwrap().unwrap().root;
        let mut pages = walk(e.cache(), root);
        pages.extend(walk(e.cache(), old.published().directory));
        let rewrite = |e: &mut Sim<'_>, model: &mut Model, fill: u8| {
            for k in (0..40).step_by(10) {
                commit_one(e, model, puts(16, k..k + 10, 3000, fill));
            }
            e.checkpoint().unwrap();
        };
        {
            let mut c = old.cursor(16, Direction::Forward, Start::Edge).unwrap();
            let mut b = Budget { rows: 5, pages: 3 };
            assert_eq!(c.next(&mut b, |_, _| true).unwrap(), Step::Paused);
            // Pinned: every page it reads stays busy, however often the
            // rows are rewritten and checkpointed.
            for fill in 2..5 {
                rewrite(&mut e, &mut model, fill);
            }
            assert!(pages.iter().all(|&a| e.free_set().unwrap().is_busy(a)));
            assert_eq!(try_dump_at(&old).unwrap(), want);
            clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS - 1);
            assert!(old.valid());
            clock.advance_ms(2);
            assert!(!old.valid());
            assert_eq!(c.next(&mut b, |_, _| true), Err(Error::SnapshotExpired));
        }
        assert_eq!(old.tree_info(16), Err(Error::SnapshotExpired));
        assert_eq!(
            old.get(16, &row_key(0), <[u8]>::len),
            Err(Error::SnapshotExpired)
        );
        // The checkpoint revokes it and ignores its pin.
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        assert_eq!(db.oldest_pin().unwrap().commit, u64::MAX);
        assert!(pages.iter().all(|&a| !e.free_set().unwrap().is_busy(a)));
        assert_eq!(db.snapshots(), 1, "the revoked slot is held until dropped");
        // Reuse its blocks: allocation takes the lowest free ones.
        for fill in 5..8 {
            rewrite(&mut e, &mut model, fill);
        }
        let reused = pages
            .iter()
            .filter(|&&a| e.free_set().unwrap().is_live(a))
            .count();
        assert!(
            reused * 2 > pages.len(),
            "{reused} of {} reused",
            pages.len()
        );
        // Reads that passed the check just before the revocation: the
        // same reads through the old roots, answered as `Snapshot`'s are
        // once they ran.
        let cache = e.cache();
        let dir = old.published().directory;
        let dumped = old.settle_with(
            true,
            btree::get(cache, dir, &dir_key(16), TreeInfo::decode).and_then(|info| {
                scan_root(cache, info.ok_or(Error::Invalid("unknown tree"))??.root)
            }),
        );
        assert_eq!(dumped, Err(Error::SnapshotExpired));
        let mut expired = 0;
        for (k, v) in want.tree(16).unwrap().rows() {
            match old.settle_with(true, btree::get(cache, root, k, <[u8]>::to_vec)) {
                Ok(got) => assert_eq!(got.as_deref(), Some(v)),
                Err(err) => {
                    assert_eq!(err, Error::SnapshotExpired);
                    expired += 1;
                }
            }
        }
        assert!(expired > 0);
        assert!(!e.failed());
        drop(old);
        assert_eq!(db.snapshots(), 0);
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// The space reserve: inserts into a full store are refused with
    /// `Space` while deletes and checkpoints still run, and once those
    /// free blocks inserts succeed again.
    #[test]
    fn a_full_store_still_deletes_and_checkpoints() {
        let s = sim(44);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let mut ops = vec![O::New(17, 0)];
        ops.extend(puts(17, 0..10, 3000, 2));
        commit_one(&mut e, &mut model, ops);
        let put = |k: u32| T {
            tag: 1,
            ops: puts(16, k..k + 1, 3000, 3),
        };
        let mut keys = 0;
        let mut checkpoints = 0;
        loop {
            let t = put(keys);
            let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
            match &o.results()[0] {
                Outcome::Committed(_) => {
                    apply(&mut model, &t);
                    keys += 1;
                }
                Outcome::Rejected(Error::Busy("space awaits a checkpoint")) => {
                    e.checkpoint().unwrap();
                    checkpoints += 1;
                }
                Outcome::Rejected(Error::Space) => break,
                Outcome::Aborted(_) | Outcome::Absent | Outcome::Forgotten => panic!(),
                Outcome::Rejected(err) => panic!("{err}"),
            }
        }
        assert!(keys > 200 && checkpoints > 0, "{keys} rows, {checkpoints}");
        let available = e.free_set().unwrap().available();
        assert!(available >= e.space_reserve(), "{available}");
        // Refused just short of the floor plus the reserve.
        let floor = e.checkpoint_need + 2 * OP_BLOCKS;
        assert!(available < floor + e.space_reserve());
        // A transaction that also inserts may not use the reserve.
        let mixed = T {
            tag: 2,
            ops: vec![O::Del(16, row_key(0)), O::Put(16, row_key(0), vec![1; 10])],
        };
        let o = run(&mut e, std::slice::from_ref(&mixed)).unwrap();
        assert_eq!(o.results()[0], Outcome::Rejected(Error::Space));
        // Deletes may, at once and after any checkpoint they need. Once
        // they leave too little for a tree creation, which needs no
        // blocks of its own but may not use the reserve, a drop, which
        // may, still commits.
        let create = T {
            tag: 2,
            ops: vec![O::New(18, 0)],
        };
        let mut dropped = false;
        for k in 0..keys / 2 {
            let free = e.free_set().unwrap().available();
            if !dropped && free < e.checkpoint_need + OP_BLOCKS + e.space_reserve() {
                let o = run(&mut e, std::slice::from_ref(&create)).unwrap();
                assert!(matches!(o.results()[0], Outcome::Rejected(_)));
                commit_one(&mut e, &mut model, vec![O::Drop(17)]);
                dropped = true;
            }
            let t = T {
                tag: 3,
                ops: vec![O::Del(16, row_key(k))],
            };
            loop {
                let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
                match &o.results()[0] {
                    Outcome::Committed(_) => break,
                    Outcome::Rejected(Error::Busy("space awaits a checkpoint")) => {
                        assert!(k > 0, "the first delete needs no checkpoint");
                        e.checkpoint().unwrap();
                    }
                    other => panic!("delete {k}: {other:?}"),
                }
            }
            apply(&mut model, &t);
        }
        assert!(dropped);
        e.checkpoint().unwrap();
        for k in keys..keys + 20 {
            commit_one(&mut e, &mut model, puts(16, k..k + 1, 3000, 4));
        }
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    #[test]
    fn space_reserve_breakpoints() {
        assert_eq!(RESERVE_MIN, 68);
        for (grid, reserve) in [
            (0, 0),
            (15, 3),
            (16, 4),
            (271, 67),
            (272, 68),
            (1_000, 68),
            (1_088, 68),
            (1_104, 69),
            (16_383, 1_023),
            (16_384, 1_024),
            (51_200, 1_024),
            (51_250, 1_025),
            (1_000_000, 20_000),
            // The cap: 2% up to a grid of 16,777,200 blocks, then fixed.
            (16_777_149, 335_542),
            (16_777_199, 335_543),
            (16_777_200, RESERVE_MAX),
            (16_777_249, RESERVE_MAX),
            (16_777_250, RESERVE_MAX),
            (100_000_000, RESERVE_MAX),
            (u64::MAX, RESERVE_MAX),
        ] {
            assert_eq!(space_reserve(grid), reserve, "grid {grid}");
        }
        assert_eq!(RESERVE_MAX * BLOCK64, 2_748_776_448);
        // No store of 128 GiB reaches the cap, even with the least log:
        // its reserve is 2% as before. A 1 TiB store's is the cap.
        let prefix = crate::layout::LOG_FIRST + crate::layout::MIN_LOG / BLOCK64;
        let grid = |bytes: u64| bytes / BLOCK64 - prefix;
        assert_eq!(space_reserve(grid(128 << 30)), grid(128 << 30) / 50);
        assert!(space_reserve(grid(128 << 30)) < RESERVE_MAX);
        assert_eq!(space_reserve(grid(crate::layout::MAX_STORE)), RESERVE_MAX);
    }

    /// The growth's target search bisects on the premise that a slice
    /// adds more blocks than what a request must find rises by: the
    /// reserve, twice it at most, and the free set's pages, from the
    /// smallest grid to the ceiling's, the cap's edge among them.
    #[test]
    fn what_a_request_needs_rises_slower_than_a_slice() {
        let layout = Layout::REAL;
        let top = crate::store::ceiling(layout);
        let needs = |t: u64| 2 * space_reserve(t) + layout.need(t);
        for slice in [crate::db::SLICE_BLOCKS, 3 * crate::db::SLICE_BLOCKS] {
            let mut t = 0;
            while t < top {
                let next = (t + slice).min(top);
                assert!(needs(next) - needs(t) < next - t, "{t} {slice}");
                t = next;
            }
        }
        let edge = 16_777_200;
        for t in edge - 2048..edge + 2048 {
            assert!(needs(t + 64) - needs(t) < 64, "{t}");
        }
    }

    /// `Db::space`, checked against the bitmaps block by block: every
    /// grid block is in exactly one of its states, and they add up to
    /// the store.
    fn space_of(e: &Sim<'_>) -> crate::freeset::Space {
        let s = e.db().space().unwrap();
        assert_eq!(
            s.size,
            s.prefix + s.used + s.pending + s.upload + s.free,
            "{s:?}"
        );
        let free = e.free_set().unwrap();
        let mut counts = [0u64; 4];
        for b in 0..free.blocks() {
            let state = (free.is_busy(b), free.is_live(b), free.is_reserved(b));
            if b < free.grid_first() {
                assert_eq!(state, (true, true, false), "prefix block {b}");
                continue;
            }
            let i = match state {
                (true, true, false) => 0,
                (true, false, false) => 1,
                (true, false, true) => 2,
                (false, false, false) => 3,
                other => panic!("block {b}: {other:?}"),
            };
            counts[i] += 1;
        }
        assert_eq!(free.grid_first(), s.prefix);
        assert_eq!(counts, [s.used, s.pending, s.upload, s.free], "{s:?}");
        assert!(free.bulk_pending() <= s.pending);
        s
    }

    /// The figures `Stats` reports add up across commits, deletes,
    /// checkpoints, an upload in progress and a hold that keeps
    /// releases; the reserve is the floor the engine admits writes by.
    #[test]
    fn the_space_adds_up_through_writes_uploads_and_holds() {
        let s = sim(45);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        let first = space_of(&e);
        assert_eq!(first.size * BLOCK64, 4 << 20);
        assert_eq!(
            first.reserve,
            e.checkpoint_need + e.space_reserve() + 2 * OP_BLOCKS
        );
        assert_eq!(first.upload, 0);
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        commit_one(&mut e, &mut model, puts(16, 0..40, 1000, 1));
        let written = space_of(&e);
        assert!(written.used > first.used, "{written:?}");
        // Deletes release pages a checkpoint has yet to make durable.
        commit_one(
            &mut e,
            &mut model,
            (0..20).map(|k| O::Del(16, row_key(k))).collect(),
        );
        let deleted = space_of(&e);
        assert!(deleted.pending > 0, "{deleted:?}");
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let reclaimed = space_of(&e);
        assert!(reclaimed.pending < deleted.pending, "{reclaimed:?}");
        // An upload in progress holds its blocks reserved; given back,
        // they are free again.
        let up = db.begin_upload(100 * BLOCK64, &[3; 32], 60_000).unwrap();
        let uploading = space_of(&e);
        assert_eq!(uploading.upload, 100);
        assert_eq!(uploading.free, reclaimed.free - 100);
        // Commits beside it.
        commit_one(&mut e, &mut model, puts(16, 40..60, 1000, 2));
        assert_eq!(space_of(&e).upload, 100);
        drop(up);
        assert_eq!(space_of(&e).upload, 0);
        // A hold keeps what is released after its checkpoint, however
        // many checkpoints follow, and lets it go when it ends.
        let (hold, _) = e.hold(60_000).unwrap();
        commit_one(
            &mut e,
            &mut model,
            (20..60).map(|k| O::Del(16, row_key(k))).collect(),
        );
        let released = space_of(&e).pending;
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let held = space_of(&e);
        assert!(held.pending >= released, "{held:?}, {released}");
        drop(hold);
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let after = space_of(&e);
        assert!(after.pending < released, "{after:?}, {released}");
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// The reserve is the floor a group's first insert is admitted by:
    /// a one-put transaction with no receipt, alone in its group, is
    /// admitted while the free blocks are at least the reserve and
    /// refused, the refusal a checkpoint answers and the final `Space`
    /// alike, once they are under it, where `usable` reads 0. At the
    /// boundary, free equal to the reserve, `usable` reads 0 and one
    /// insert is still admitted. A later insert of a group is refused
    /// sooner (the next test).
    #[test]
    fn usable_is_zero_when_an_insert_is_first_refused() {
        let s = sim(46);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let mut keys = 0;
        let mut waits = 0;
        loop {
            let t = T {
                tag: 1,
                ops: puts(16, keys..keys + 1, 3000, 3),
            };
            let before = space_of(&e);
            let o = run(&mut e, std::slice::from_ref(&t)).unwrap();
            match &o.results()[0] {
                Outcome::Committed(_) => {
                    assert!(before.free >= before.reserve, "{before:?}");
                    apply(&mut model, &t);
                    keys += 1;
                }
                Outcome::Rejected(Error::Busy("space awaits a checkpoint")) => {
                    assert!(before.free < before.reserve, "{before:?}");
                    assert_eq!(before.usable(), 0, "{before:?}");
                    assert!(before.pending > 0, "{before:?}");
                    e.checkpoint().unwrap();
                    waits += 1;
                }
                Outcome::Rejected(Error::Space) => {
                    assert!(before.free < before.reserve, "{before:?}");
                    assert_eq!(before.usable(), 0, "{before:?}");
                    assert_eq!(space_of(&e), before);
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(keys > 200 && waits > 0, "{keys} rows, {waits} waits");
        assert_eq!(dump(&e), model);
    }

    /// In groups of two one-put transactions on one tree, the first is
    /// admitted exactly while the free blocks are at least the reserve;
    /// the second owes the directory update of the tree the first
    /// changed, so it is admitted exactly while the free blocks it
    /// finds, the first's allocations gone, are at least the reserve
    /// plus 17. `Stats`, read before the group, can show it refused
    /// with `usable` above 0, under 17 plus what the first allocated;
    /// free under the reserve is always a refusal.
    #[test]
    fn a_later_insert_of_a_group_is_refused_sooner() {
        let s = sim(46);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        // The free blocks each guarded operation's check finds.
        let checks = std::sync::Mutex::new(Vec::new());
        let hook = |_: u64| {
            let free = db.free_set().unwrap().available();
            checks.lock().unwrap().push(free);
        };
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        e.set_hook(&hook);
        let refused = |o: &Outcome| {
            matches!(
                o,
                Outcome::Rejected(Error::Space | Error::Busy("space awaits a checkpoint"))
            )
        };
        let mut keys = 0;
        let (mut groups, mut early) = (0, 0);
        loop {
            let ts: Vec<T> = (0..2)
                .map(|i| T {
                    tag: 1 + i as u8,
                    ops: puts(16, keys + i..keys + i + 1, 3000, 3),
                })
                .collect();
            let before = space_of(&e);
            checks.lock().unwrap().clear();
            let o = run(&mut e, &ts).unwrap();
            let seen = checks.lock().unwrap().clone();
            let [first, second] = seen[..] else {
                panic!("{seen:?}");
            };
            let r = o.results();
            assert_eq!(first, before.free);
            assert_eq!(first >= before.reserve, !refused(&r[0]), "{before:?} {r:?}");
            if refused(&r[0]) {
                // Alone in its group again: the first's rule.
                assert!(second < before.reserve && refused(&r[1]), "{r:?}");
                assert_eq!(r[0], Outcome::Rejected(Error::Space));
                break;
            }
            apply(&mut model, &ts[0]);
            let floor = before.reserve + OP_BLOCKS;
            assert_eq!(
                second >= floor,
                !refused(&r[1]),
                "{before:?} {seen:?} {r:?}"
            );
            if refused(&r[1]) {
                assert!(before.usable() < OP_BLOCKS + (first - second), "{before:?}");
                if before.usable() > 0 {
                    early += 1;
                }
                e.checkpoint().unwrap();
            } else {
                apply(&mut model, &ts[1]);
            }
            keys += 2;
            groups += 1;
        }
        // Some second inserts were refused with `usable` above 0.
        assert!(groups > 100 && early > 0, "{groups} groups, {early}");
        assert_eq!(dump(&e), model);
    }

    /// A reader's miss that evicts a dirty frame and fails to write it
    /// fails the whole store, and nothing is written after: a
    /// snapshot's, and the writer's own point reads.
    #[test]
    fn a_readers_failed_eviction_fails_the_store() {
        failed_eviction(false);
        failed_eviction(true);
    }

    fn failed_eviction(by_engine: bool) {
        let s = sim(46);
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        // Rewritten without a checkpoint: more dirty pages than frames.
        for fill in 1..4 {
            for k in (0..70).step_by(10) {
                commit_one(&mut e, &mut model, puts(16, k..k + 10, 3900, fill));
            }
        }
        let dirty = e.cache().dirty();
        // The failed write is the reader's: nothing else runs.
        let snap = e.snapshot().unwrap();
        let other = e.snapshot().unwrap();
        assert!(dirty > 0);
        s.fail_next_write(WriteFault::Error).unwrap();
        let err = if by_engine {
            (0..70)
                .find_map(|k| e.get(16, &row_key(k), <[u8]>::len).err())
                .unwrap()
        } else {
            try_dump_at(&snap).unwrap_err()
        };
        assert!(
            matches!(err, Error::Io(io) if io.op == IoOp::Write),
            "{err}"
        );
        let stats = s.stats().unwrap();
        assert!(db.failed() && e.failed());
        assert_eq!(other.get(16, &row_key(0), <[u8]>::len), Err(Error::Failed));
        assert_eq!(db.snapshot().err(), Some(Error::Failed));
        assert_eq!(e.tree_info(16).err(), Some(Error::Failed));
        assert_eq!(e.checkpoint(), Err(Error::Failed));
        let t = T {
            tag: 1,
            ops: vec![O::Put(16, b"x".to_vec(), b"y".to_vec())],
        };
        assert_eq!(run(&mut e, &[t]).err(), Some(Error::Failed));
        assert_eq!(e.cache().flush_dirty(), Err(Error::Failed));
        let after = s.stats().unwrap();
        assert_eq!((after.writes, after.syncs), (stats.writes, stats.syncs));
    }

    /// An op id from a number.
    fn rid(n: u32) -> [u8; 16] {
        let mut id = [0; 16];
        id[..4].copy_from_slice(&n.to_be_bytes());
        id[15] = 1;
        id
    }

    /// A program that lives as long as the test needs: a few bytes each.
    fn leak<'a>(p: Ops<'a>) -> &'a Ops<'a> {
        Box::leak(Box::new(p))
    }

    /// A receipted transaction of `role`, valid now.
    fn rtxn<'a>(
        e: &Sim<'_>,
        role: u16,
        op_id: [u8; 16],
        request: &'a [u8],
        ops: &'a [Op<'a>],
    ) -> TxnRequest<'a> {
        TxnRequest {
            program: leak(Ops {
                ops,
                result: b"r",
                ..Ops::EMPTY
            }),
            role,
            op_id,
            request,
            statements: &[11, 12],
            schema_version: 2,
            ..plain(e)
        }
    }

    fn resolve_of<'a>(t: &TxnRequest<'_>, holds: &'a dyn Fn(&[u32]) -> bool) -> ResolveRequest<'a> {
        ResolveRequest {
            role: t.role,
            op_id: t.op_id,
            epoch: t.epoch,
            expires_ms: t.expires_ms,
            holds,
        }
    }

    fn one(e: &mut Sim<'_>, req: Request<'_>) -> Outcome {
        e.run_group(&[req]).unwrap().results()[0]
    }

    fn head_of(e: &Sim<'_>, role: u16, op_id: &[u8; 16]) -> Option<Head> {
        receipts_of(e)
            .into_iter()
            .find(|(r, o, _)| (*r, o) == (role, op_id))
            .map(|(_, _, h)| h)
    }

    /// A store of the previous format, which may lack what this build
    /// writes (format 3's overflow pages and directory count), is
    /// refused `Format` at open, as that build refuses a store of this
    /// one (DESIGN.md §3).
    #[test]
    fn a_store_of_the_previous_format_is_refused_at_open() {
        let s = sim(51);
        let clock = SimClock::new(1);
        {
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            e.checkpoint().unwrap();
        }
        let mut rewritten = 0;
        for slot in 0..4u64 {
            let mut buf = [0u8; superblock::LEN];
            s.read_at(&mut buf, slot * BLOCK64).unwrap();
            if Superblock::decode(&buf, slot as u32).unwrap().is_none() {
                continue;
            }
            buf[24..28].copy_from_slice(&(superblock::FORMAT - 1).to_le_bytes());
            let checksum = H128::of(&buf[16..]);
            buf[..16].copy_from_slice(&checksum.0);
            s.write_at(&buf, slot * BLOCK64).unwrap();
            rewritten += 1;
        }
        assert_eq!(rewritten, 4);
        let db = new_db(&s, FRAMES, &clock);
        assert_eq!(
            Engine::open(&db).err(),
            Some(Error::Format("superblock format"))
        );
    }

    /// A receipt lists each call's statement, a transaction's most
    /// included: its head is one row of 2,141 bytes.
    #[test]
    fn a_receipt_lists_every_call_s_statement() {
        let s = sim(50);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let put = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let ids: Vec<u32> = (1..=MAX_STATEMENTS as u32).collect();
        let full = TxnRequest {
            statements: &ids,
            ..rtxn(&e, 1, rid(1), b"req", &put)
        };
        let Outcome::Committed(seq) = one(&mut e, Request::Txn(full)) else {
            panic!()
        };
        let h = head_of(&e, 1, &rid(1)).unwrap();
        assert_eq!((h.commit_seq, h.statements()), (seq, &ids[..]));
        assert_eq!(receipt::HEAD_MAX, 2_141);
        let held = |l: &[u32]| l == &ids[..];
        let r = resolve_of(&full, &held);
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Committed(seq));
        assert_eq!(e.answer_result(0), Some(&b"r"[..]));
        check_structure(&e);
    }

    #[test]
    fn receipt_rules_hold() {
        let s = sim(50);
        let clock = SimClock::new(1);
        let mut db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let put = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let a = rtxn(&e, 1, rid(1), b"req-a", &put);
        let Outcome::Committed(seq) = one(&mut e, Request::Txn(a)) else {
            panic!()
        };
        // A fresh commit answers its program's result.
        assert_eq!(e.answer_result(0), Some(&b"r"[..]));
        let h = head_of(&e, 1, &rid(1)).unwrap();
        assert_eq!((h.status, h.commit_seq), (Status::Committed, seq));
        assert_eq!((h.expires_ms, h.schema_version), (a.expires_ms, 2));
        assert_eq!(h.statements(), &[11, 12]);
        assert_eq!(
            h.digest,
            receipt::digest(1, &a.epoch, a.expires_ms, b"req-a")
        );
        // A resend: the stored outcome, nothing applied.
        let rows_before = rows(&e, 16);
        assert_eq!(one(&mut e, Request::Txn(a)), Outcome::Committed(seq));
        assert_eq!(e.answer_result(0), Some(&b"r"[..]));
        assert_eq!(e.commit_seq(), seq);
        assert_eq!(rows(&e, 16), rows_before);
        // Another request under the op id; the op id under another role.
        let b = rtxn(&e, 1, rid(1), b"req-b", &put);
        assert_eq!(
            one(&mut e, Request::Txn(b)),
            Outcome::Aborted(Abort::Mismatch)
        );
        // The expiry is part of the operation: another one is another
        // request.
        let later = TxnRequest {
            expires_ms: a.expires_ms + 1,
            ..a
        };
        assert_eq!(
            one(&mut e, Request::Txn(later)),
            Outcome::Aborted(Abort::Mismatch)
        );
        let c = rtxn(&e, 2, rid(1), b"req-a", &put);
        assert_eq!(one(&mut e, Request::Txn(c)), Outcome::Committed(seq + 1));
        // Another epoch, an expiry too far ahead, one already past.
        let other = TxnRequest {
            epoch: [1; 16],
            ..rtxn(&e, 1, rid(2), b"x", &put)
        };
        assert_eq!(
            one(&mut e, Request::Txn(other)),
            Outcome::Aborted(Abort::EpochChanged)
        );
        let now = e.store_now();
        let far = TxnRequest {
            expires_ms: now + DAY_MS + 1,
            ..rtxn(&e, 1, rid(2), b"x", &put)
        };
        assert_eq!(
            one(&mut e, Request::Txn(far)),
            Outcome::Rejected(Error::Invalid("expiry more than 24 h ahead"))
        );
        let late = TxnRequest {
            expires_ms: now - 1,
            ..rtxn(&e, 1, rid(2), b"x", &put)
        };
        assert_eq!(
            one(&mut e, Request::Txn(late)),
            Outcome::Aborted(Abort::Expired)
        );
        let edge = TxnRequest {
            expires_ms: now + DAY_MS,
            ..rtxn(&e, 1, rid(2), b"x", &put)
        };
        assert_eq!(one(&mut e, Request::Txn(edge)), Outcome::Committed(seq + 2));
        // Refused before anything: role 0, the engine's trees, limits.
        let engine_tree = [Op::Put {
            tree: RECEIPTS,
            key: b"a",
            value: b"1",
        }];
        let make = [Op::TreeNew {
            tree: RECEIPT_EXPIRY,
            kind: 0,
        }];
        let many = [1u32; MAX_STATEMENTS + 1];
        let huge = vec![0u8; MAX_RESULT + 1];
        for bad in [
            TxnRequest {
                role: 0,
                ..rtxn(&e, 1, rid(3), b"x", &put)
            },
            rtxn(&e, 1, rid(3), b"x", &engine_tree),
            rtxn(&e, 1, rid(3), b"x", &make),
            TxnRequest {
                statements: &many,
                ..rtxn(&e, 1, rid(3), b"x", &put)
            },
        ] {
            assert!(matches!(
                one(&mut e, Request::Txn(bad)),
                Outcome::Rejected(Error::Invalid(_))
            ));
        }
        // A result over 16 KiB is the program's bound.
        let over = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &[],
                result: &huge,
            },
            ..rtxn(&e, 1, rid(3), b"x", &put)
        };
        assert_eq!(
            one(&mut e, Request::Txn(over)),
            Outcome::Aborted(Abort::Budget { call: 0 })
        );
        assert_eq!(e.commit_seq(), seq + 2);
        // One op id twice in a call commits once.
        let d = rtxn(&e, 1, rid(4), b"d", &put);
        let o = e.run_group(&[Request::Txn(d), Request::Txn(d)]).unwrap();
        let s4 = seq + 3;
        assert_eq!(
            o.results(),
            &[Outcome::Committed(s4), Outcome::Committed(s4)]
        );
        assert_eq!((o.committed, e.answer_result(1)), (1, Some(&b"r"[..])));
        // A result of 16 KiB comes back whole.
        let big: Vec<u8> = (0..MAX_RESULT).map(|i| (i * 7) as u8).collect();
        let f = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &[],
                result: &big,
            },
            ..rtxn(&e, 1, rid(5), b"f", &put)
        };
        assert_eq!(one(&mut e, Request::Txn(f)), Outcome::Committed(s4 + 1));
        assert_eq!(one(&mut e, Request::Txn(f)), Outcome::Committed(s4 + 1));
        assert_eq!(e.answer_result(0), Some(&big[..]));
        // Past its expiry a committed op's resend is still answered.
        clock.advance_ms(2 * 3_600_000);
        assert!(e.store_now() > a.expires_ms);
        assert_eq!(one(&mut e, Request::Txn(a)), Outcome::Committed(seq));
        let g = TxnRequest {
            expires_ms: a.expires_ms,
            ..rtxn(&e, 1, rid(6), b"g", &put)
        };
        assert_eq!(
            one(&mut e, Request::Txn(g)),
            Outcome::Aborted(Abort::Expired)
        );
        // Receipts replay from the log and survive a checkpoint.
        for checkpoint in [false, true] {
            if checkpoint {
                e.checkpoint().unwrap();
            }
            drop(e);
            db = new_db(&s, FRAMES, &clock);
            e = Engine::open(&db).unwrap().0;
            assert_eq!(one(&mut e, Request::Txn(a)), Outcome::Committed(seq));
            assert_eq!(one(&mut e, Request::Txn(f)), Outcome::Committed(s4 + 1));
            assert_eq!(e.answer_result(0), Some(&big[..]));
        }
        check_structure(&e);
    }

    #[test]
    fn resolve_answers_every_branch() {
        let s = sim(51);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let put = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let yes = |ids: &[u32]| ids == [11, 12];
        let no = |_: &[u32]| false;
        let a = rtxn(&e, 1, rid(1), b"a", &put);
        let Outcome::Committed(seq) = one(&mut e, Request::Txn(a)) else {
            panic!()
        };
        // A receipt: its outcome, its result only while the role holds
        // every statement it lists.
        let r = resolve_of(&a, &yes);
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Committed(seq));
        assert_eq!(e.answer_result(0), Some(&b"r"[..]));
        let r = resolve_of(&a, &no);
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Committed(seq));
        assert_eq!(e.answer_result(0), None);
        // Another epoch proves nothing.
        let r = ResolveRequest {
            epoch: [1; 16],
            ..resolve_of(&a, &yes)
        };
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Forgotten);
        // No receipt above the horizon: fenced, and proven absent.
        let b = rtxn(&e, 1, rid(2), b"b", &put);
        let r = resolve_of(&b, &yes);
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Absent);
        assert_eq!(e.commit_seq(), seq + 1);
        let fence = head_of(&e, 1, &rid(2)).unwrap();
        assert_eq!(fence.status, Status::Abandoned);
        assert_eq!(fence.expires_ms, e.store_now() + DAY_MS);
        // A second Resolve agrees; the original, arriving late, aborts.
        assert_eq!(
            one(&mut e, Request::Resolve(r)),
            Outcome::Aborted(Abort::Abandoned)
        );
        assert_eq!(
            one(&mut e, Request::Txn(b)),
            Outcome::Aborted(Abort::Abandoned)
        );
        // In one call: a fence, then the original, then the fence again.
        let c = rtxn(&e, 1, rid(3), b"c", &put);
        let rc = resolve_of(&c, &yes);
        let o = e
            .run_group(&[Request::Resolve(rc), Request::Txn(c), Request::Resolve(rc)])
            .unwrap();
        let abandoned = Outcome::Aborted(Abort::Abandoned);
        assert_eq!(o.results(), &[Outcome::Absent, abandoned, abandoned]);
        assert_eq!((o.committed, e.commit_seq()), (1, seq + 2));
        assert_eq!(rows(&e, 16).len(), 1, "only the first transaction applied");
        // Another role's op id is its own.
        let r = ResolveRequest {
            role: 2,
            ..resolve_of(&a, &yes)
        };
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Absent);
        // Refusals.
        let far = ResolveRequest {
            expires_ms: e.store_now() + DAY_MS + 1,
            ..resolve_of(&a, &yes)
        };
        let zero_role = ResolveRequest {
            role: 0,
            ..resolve_of(&a, &yes)
        };
        let zero_op = ResolveRequest {
            op_id: NO_OP_ID,
            ..resolve_of(&a, &yes)
        };
        for bad in [far, zero_role, zero_op] {
            assert!(matches!(
                one(&mut e, Request::Resolve(bad)),
                Outcome::Rejected(Error::Invalid(_))
            ));
        }
        check_structure(&e);
    }

    /// A receipt under another expiry is another operation's. After
    /// maintenance deleted A's receipt, B reuses its op id under a later
    /// expiry, by a fence or by committing; a `Resolve` of A then proves
    /// nothing (`Forgotten`), where it used to answer B's outcome, and
    /// A resent is `Mismatch`. Above the horizon, another expiry is the
    /// caller's error, `Mismatch`.
    #[test]
    fn a_reused_op_id_does_not_answer_for_the_deleted_receipt() {
        for b_commits in [false, true] {
            let s = sim(83);
            let clock = SimClock::new(1);
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            let put = [Op::Put {
                tree: 16,
                key: b"a",
                value: b"1",
            }];
            let yes = |_: &[u32]| true;
            let a = TxnRequest {
                expires_ms: e.store_now() + 1000,
                ..rtxn(&e, 1, rid(1), b"a", &put)
            };
            assert!(matches!(
                one(&mut e, Request::Txn(a)),
                Outcome::Committed(_)
            ));
            clock.set_wall_ms((a.expires_ms + GRACE_MS) as i64);
            assert_eq!(e.maintain(&[]).unwrap().deleted, 1);
            assert_eq!(e.receipt_horizon().unwrap(), a.expires_ms);
            let b = TxnRequest {
                expires_ms: e.store_now() + 5000,
                ..rtxn(&e, 1, rid(1), b"b", &put)
            };
            let first = if b_commits {
                one(&mut e, Request::Txn(b))
            } else {
                one(&mut e, Request::Resolve(resolve_of(&b, &yes)))
            };
            assert!(
                matches!(first, Outcome::Committed(_) | Outcome::Absent),
                "{first:?}"
            );
            let stored = head_of(&e, 1, &rid(1)).unwrap();
            assert_eq!(stored.operation_expiry(), b.expires_ms);
            // A, asked with its own expiry: its receipt is gone.
            assert_eq!(
                one(&mut e, Request::Resolve(resolve_of(&a, &yes))),
                Outcome::Forgotten
            );
            assert_eq!(e.answer_result(0), None);
            assert_eq!(
                one(&mut e, Request::Txn(a)),
                Outcome::Aborted(Abort::Mismatch)
            );
            // B is answered as before.
            let again = one(&mut e, Request::Resolve(resolve_of(&b, &yes)));
            if b_commits {
                assert_eq!(again, first);
            } else {
                assert_eq!(again, Outcome::Aborted(Abort::Abandoned));
                assert_eq!(
                    one(&mut e, Request::Txn(b)),
                    Outcome::Aborted(Abort::Abandoned)
                );
            }
            // Above the horizon, another expiry for a live receipt.
            let c = TxnRequest {
                expires_ms: b.expires_ms + 1,
                ..b
            };
            assert_eq!(
                one(&mut e, Request::Resolve(resolve_of(&c, &yes))),
                Outcome::Aborted(Abort::Mismatch)
            );
            assert_eq!(
                one(&mut e, Request::Txn(c)),
                Outcome::Aborted(Abort::Mismatch)
            );
            // At and below the horizon, against B's receipt, never
            // deleted: `Forgotten` for a `Resolve`, `Mismatch` for a send.
            let horizon = e.receipt_horizon().unwrap();
            for expires_ms in [horizon, horizon - 1] {
                let d = TxnRequest { expires_ms, ..b };
                assert_eq!(
                    one(&mut e, Request::Resolve(resolve_of(&d, &yes))),
                    Outcome::Forgotten
                );
                assert_eq!(
                    one(&mut e, Request::Txn(d)),
                    Outcome::Aborted(Abort::Mismatch)
                );
            }
            assert_eq!(head_of(&e, 1, &rid(1)).unwrap(), stored);
            check_structure(&e);
        }
    }

    /// Maintenance deletes receipts an hour past their expiry, in expiry
    /// order and at most 1,024 a step, moves the horizon only forward,
    /// and `Resolve` answers `Forgotten` exactly at and below it; dead
    /// roles' receipts go in the same slices without moving it.
    #[test]
    fn maintenance_deletes_in_expiry_order() {
        const N: u32 = 1600;
        let s = SimStorage::with_admission(0, 16 << 20, 52, td_alloc::Alloc::new(8)).unwrap();
        let clock = SimClock::new(1);
        let memory = crate::cache::tests::setup_budget();
        let db = new_db_in(&memory, &s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut rng = Rng::new(5);
        let start = e.store_now();
        let expiry: Vec<u64> = (0..N)
            .map(|_| start + 1 + rng.below(4 * 3_600_000))
            .collect();
        let role = |n: u32| if n.is_multiple_of(40) { 2 } else { 1 };
        for chunk in (0..N).collect::<Vec<_>>().chunks(64) {
            let reqs: Vec<Request<'_>> = chunk
                .iter()
                .map(|&n| {
                    Request::Txn(TxnRequest {
                        expires_ms: expiry[n as usize],
                        ..rtxn(&e, role(n), rid(n), b"q", &[])
                    })
                })
                .collect();
            let o = e.run_group(&reqs).unwrap();
            assert_eq!(o.committed as usize, chunk.len());
        }
        assert!(!e.needs_maintenance().unwrap());
        clock.advance_ms(4 * 3_600_000);
        let now = e.store_now();
        let due = |n: u32| expiry[n as usize] + GRACE_MS <= now;
        let due_count = (0..N).filter(|&n| due(n)).count();
        assert!(due_count > 1024, "{due_count} due");
        assert!(e.needs_maintenance().unwrap());
        let mut horizon = 0;
        let mut steps = 0;
        crate::cache::tests::exhaust_setup(&memory);
        let held = memory.used();
        loop {
            let m = e.maintain(&[]).unwrap();
            assert!(m.deleted as usize <= MAINTENANCE_RECEIPTS);
            assert!(m.horizon >= horizon);
            assert_eq!(m.horizon, e.receipt_horizon().unwrap());
            horizon = m.horizon;
            // Everything below the horizon is gone, everything above it
            // present: deletion follows expiry order.
            let left: BTreeMap<u32, Head> = receipts_of(&e)
                .into_iter()
                .map(|(_, op, h)| (u32::from_be_bytes(op[..4].try_into().unwrap()), h))
                .collect();
            for n in 0..N {
                let x = expiry[n as usize];
                if x < horizon {
                    assert!(!left.contains_key(&n), "{n} below the horizon");
                } else if x > horizon {
                    assert!(left.contains_key(&n), "{n} above the horizon");
                }
            }
            steps += 1;
            if steps == 1 {
                assert!(m.more && m.deleted > 0);
            }
            if !m.more {
                break;
            }
        }
        assert_eq!(memory.used(), held);
        assert!(steps >= 2);
        assert!(!e.needs_maintenance().unwrap());
        let left: Vec<u32> = receipts_of(&e)
            .iter()
            .map(|(_, op, _)| u32::from_be_bytes(op[..4].try_into().unwrap()))
            .collect();
        let want: Vec<u32> = (0..N).filter(|&n| !due(n)).collect();
        let mut got = left.clone();
        got.sort_unstable();
        assert_eq!(got, want);
        assert_eq!(
            horizon,
            (0..N)
                .filter(|&n| due(n))
                .map(|n| expiry[n as usize])
                .max()
                .unwrap()
        );
        assert_eq!(rows(&e, RECEIPT_EXPIRY).len(), want.len());
        // Resolve: a deleted op is forgotten; a never-seen one at the
        // horizon too, and above it absent.
        let yes = |_: &[u32]| true;
        let gone = (0..N).find(|&n| due(n) && role(n) == 1).unwrap();
        let t = TxnRequest {
            expires_ms: expiry[gone as usize],
            ..rtxn(&e, 1, rid(gone), b"q", &[])
        };
        assert_eq!(
            one(&mut e, Request::Resolve(resolve_of(&t, &yes))),
            Outcome::Forgotten
        );
        let at = TxnRequest {
            expires_ms: horizon,
            ..rtxn(&e, 1, rid(N), b"q", &[])
        };
        assert_eq!(
            one(&mut e, Request::Resolve(resolve_of(&at, &yes))),
            Outcome::Forgotten
        );
        let above = TxnRequest {
            expires_ms: horizon + 1,
            ..at
        };
        assert_eq!(
            one(&mut e, Request::Resolve(resolve_of(&above, &yes))),
            Outcome::Absent
        );
        // A dead role's receipts, due or not, without the horizon.
        let m = e.maintain(&[2]).unwrap();
        assert!(m.deleted > 0 && !m.more);
        assert_eq!(e.receipt_horizon().unwrap(), horizon);
        assert!(receipts_of(&e).iter().all(|(r, _, _)| *r == 1));
        let expiries = rows(&e, RECEIPT_EXPIRY);
        assert!(expiries
            .keys()
            .all(|k| receipt::parse_expiry_key(k).unwrap().1 == 1));
        assert_eq!(expiries.len(), receipts_of(&e).len());
        assert_eq!(e.maintain(&[2]).unwrap().deleted, 0);
        assert_eq!(e.maintain(&[0]), Err(Error::Invalid("role 0")));
        check_structure(&e);
    }

    /// Random transactions, resends, mismatches and `Resolve`s of two
    /// roles, an op sometimes twice in a call, with maintenance, a dead
    /// role, clock steps both ways, reopens and crashes. Every send of
    /// an op writes a row of its own, so a second application would show
    /// as a second row: no op ever applies twice, an unexpired first send
    /// commits, `Absent` is never the answer for a committed op, and
    /// every receipt agrees with the rows its transaction wrote. Sends
    /// and `Resolve`s sometimes carry another expiry, above, at or below
    /// the horizon, against a fence or a commit.
    #[test]
    fn receipts_never_apply_twice_or_prove_a_committed_op_absent() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum St {
            None,
            Committed(u64),
            /// Fenced under this expiry.
            Fenced(u64),
            /// Deleted by maintenance; whether it had committed.
            Gone(bool),
        }
        const OPS: u32 = 32;
        const ALL: usize = 2 * OPS as usize;
        let role_of = |ix: usize| if ix < OPS as usize { 1u16 } else { 2 };
        let n_of = |ix: usize| (ix % OPS as usize) as u32;
        let row_key = |ix: usize, send: u32| {
            let mut k = Vec::new();
            k.extend_from_slice(&role_of(ix).to_be_bytes());
            k.extend_from_slice(&n_of(ix).to_be_bytes());
            k.extend_from_slice(&send.to_be_bytes());
            k
        };
        let s = sim(53);
        let clock = SimClock::new(1);
        let mut db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let mut rng = Rng::new(9);
        let epoch = e.superblock().store_epoch;
        let start = e.store_now();
        let expiry: Vec<u64> = (0..ALL)
            .map(|_| start + 60_000 + rng.below(3 * 3_600_000))
            .collect();
        let mut st = vec![St::None; ALL];
        let mut sends = vec![0u32; ALL];
        let mut dead = false;
        let mut last_seq = e.commit_seq();
        let mut seen = std::collections::BTreeSet::new();
        let yes = |_: &[u32]| true;
        let (mut absents, mut forgotten, mut replays, mut dups) = (0, 0, 0, 0);
        // (a send, a fence, the same expiry, against the horizon) met.
        let mut covered = std::collections::BTreeSet::new();
        // At most one row per op, and receipts agree with rows.
        let reconcile = |e: &Sim<'_>, st: &mut Vec<St>| {
            let rs = rows(e, 16);
            for (ix, s) in st.iter_mut().enumerate() {
                let prefix = &row_key(ix, 0)[..6];
                let count = rs.keys().filter(|k| k.starts_with(prefix)).count();
                assert!(count <= 1, "op {ix} applied {count} times");
                let row = count == 1;
                match head_of(e, role_of(ix), &rid(n_of(ix))) {
                    Some(h) if h.status == Status::Committed => {
                        assert!(row, "{ix}: receipt without its row");
                        assert!(
                            matches!(*s, St::Committed(q) if q == h.commit_seq) || *s == St::None,
                            "{ix}: {s:?}"
                        );
                        *s = St::Committed(h.commit_seq);
                    }
                    Some(h) => {
                        assert!(!row, "{ix}: a fenced op applied");
                        let y = h.operation_expiry();
                        assert!(matches!(*s, St::Fenced(f) if f == y) || *s == St::None);
                        *s = St::Fenced(y);
                    }
                    None => match *s {
                        St::None => assert!(!row, "{ix}: row without receipt"),
                        St::Gone(c) => assert_eq!(row, c),
                        other => panic!("{ix}: receipt lost while {other:?}"),
                    },
                }
            }
        };
        for round in 0..400 {
            if round == 300 {
                // Role 2 is removed: its receipts go, and it never sends
                // again.
                dead = true;
                while e.maintain(&[2]).unwrap().more {}
                for (ix, s) in st.iter_mut().enumerate().skip(OPS as usize) {
                    if let St::Committed(_) | St::Fenced(_) = *s {
                        assert!(head_of(&e, 2, &rid(n_of(ix))).is_none());
                        *s = St::Gone(matches!(*s, St::Committed(_)));
                    }
                }
            }
            let roles = if dead { OPS } else { 2 * OPS };
            // (op, kind, which expiry, a distance from the horizon)
            let picks: Vec<(usize, u64, u64, u64)> = (0..1 + rng.below(6))
                .map(|_| {
                    (
                        rng.below(u64::from(roles)) as usize,
                        rng.below(10),
                        rng.below(8),
                        1 + rng.below(60_000),
                    )
                })
                .collect();
            for (i, p) in picks.iter().enumerate() {
                dups += usize::from(picks[..i].iter().any(|q| q.0 == p.0));
            }
            let keys: Vec<Vec<u8>> = picks
                .iter()
                .map(|&(ix, ..)| {
                    sends[ix] += 1;
                    row_key(ix, sends[ix])
                })
                .collect();
            let ops: Vec<[Op<'_>; 1]> = keys
                .iter()
                .map(|k| {
                    [Op::Put {
                        tree: 16,
                        key: k,
                        value: b"v",
                    }]
                })
                .collect();
            let horizon = e.receipt_horizon().unwrap();
            let start_st = st.clone();
            // Another expiry than the op's: a send only where a receipt
            // decides it, a `Resolve` anywhere but where it could fence
            // an op whose receipt maintenance deleted.
            let asked = |&(ix, kind, which, d): &(usize, u64, u64, u64)| {
                let q = match which {
                    5 => horizon + d,
                    6 => horizon,
                    7 => horizon.saturating_sub(d),
                    _ => return expiry[ix],
                };
                let receipt = matches!(start_st[ix], St::Committed(_) | St::Fenced(_));
                let gone = matches!(start_st[ix], St::Gone(_));
                if (kind < 8 && !receipt) || (gone && q > horizon) {
                    expiry[ix]
                } else {
                    q
                }
            };
            let progs: Vec<Ops<'_>> = ops.iter().map(|ops| Ops { ops, ..Ops::EMPTY }).collect();
            let reqs: Vec<Request<'_>> = picks
                .iter()
                .zip(&progs)
                .map(|(pick, program)| {
                    let (ix, kind) = (pick.0, pick.1);
                    let t = TxnRequest {
                        program,
                        deadline_ns: u64::MAX,
                        role: role_of(ix),
                        op_id: rid(n_of(ix)),
                        epoch,
                        expires_ms: asked(pick),
                        schema_version: 0,
                        statements: &[1],
                        // A mismatch only where a receipt decides it.
                        request: if kind == 7 && matches!(start_st[ix], St::Committed(_)) {
                            b"other"
                        } else {
                            b"same"
                        },
                    };
                    if kind < 8 {
                        Request::Txn(t)
                    } else {
                        Request::Resolve(resolve_of(&t, &yes))
                    }
                })
                .collect();
            let crash = round % 37 == 36;
            if crash {
                s.power_off_after(rng.below(6)).unwrap();
            }
            let result = e.run_group(&reqs);
            let now = e.store_now();
            match result {
                Ok(o) => {
                    for (pick, (req, got)) in picks.iter().zip(reqs.iter().zip(o.results())) {
                        let (ix, kind) = (pick.0, pick.1);
                        let x = expiry[ix];
                        let q = asked(pick);
                        // Against a receipt for another expiry: `Mismatch`,
                        // or for `Resolve` `Forgotten` at or below the
                        // horizon.
                        let other = |r: &Request<'_>| match r {
                            Request::Resolve(_) if q <= horizon => Outcome::Forgotten,
                            _ => Outcome::Aborted(Abort::Mismatch),
                        };
                        let txn = matches!(req, Request::Txn(_));
                        let receipt = match st[ix] {
                            St::Committed(_) => Some((false, x)),
                            St::Fenced(y) => Some((true, y)),
                            _ => None,
                        };
                        if let Some((fence, y)) = receipt {
                            covered.insert((txn, fence, q == y, q.cmp(&horizon)));
                        }
                        let want = match (st[ix], req) {
                            (St::Committed(_), _) if q != x => other(req),
                            (St::Fenced(y), _) if q != y => other(req),
                            (St::Committed(_), Request::Txn(t)) if t.request == b"other" => {
                                Outcome::Aborted(Abort::Mismatch)
                            }
                            (St::Committed(q), _) => Outcome::Committed(q),
                            (St::Fenced(_), _) => Outcome::Aborted(Abort::Abandoned),
                            (St::Gone(_), Request::Txn(_)) => Outcome::Aborted(Abort::Expired),
                            (St::Gone(_), Request::Resolve(_)) => Outcome::Forgotten,
                            (St::None, Request::Txn(_)) if x < now => {
                                Outcome::Aborted(Abort::Expired)
                            }
                            (St::None, Request::Txn(_)) => match *got {
                                Outcome::Committed(q) => {
                                    assert!(q > last_seq && seen.insert(q), "{q} reused");
                                    *got
                                }
                                other => panic!("round {round}: first send {other:?}"),
                            },
                            (St::None, Request::Resolve(_)) if q > horizon => Outcome::Absent,
                            (St::None, Request::Resolve(_)) => Outcome::Forgotten,
                        };
                        assert_eq!(*got, want, "round {round} op {ix} kind {kind} {:?}", st[ix]);
                        match (*got, st[ix]) {
                            (Outcome::Committed(q), St::None) => st[ix] = St::Committed(q),
                            (Outcome::Committed(_), _) => replays += 1,
                            (Outcome::Absent, _) => {
                                absents += 1;
                                st[ix] = St::Fenced(q);
                            }
                            (Outcome::Forgotten, _) => forgotten += 1,
                            _ => {}
                        }
                    }
                    last_seq = e.commit_seq();
                }
                Err(_) => assert!(crash),
            }
            if crash || round % 29 == 28 {
                drop(e);
                if crash {
                    s.crash_random().unwrap();
                }
                db = new_db(&s, FRAMES, &clock);
                e = Engine::open(&db).unwrap().0;
                // Unacknowledged calls resolve to what recovery kept.
                reconcile(&e, &mut st);
                for h in receipts_of(&e) {
                    seen.insert(h.2.commit_seq);
                }
                last_seq = e.commit_seq();
            }
            if round % 10 == 9 {
                if rng.below(4) == 0 {
                    // The wall clock steps back; the store clock holds.
                    let wall = e.db().clock().wall_ms();
                    clock.set_wall_ms(wall - rng.below(30 * 60_000) as i64);
                } else {
                    clock.advance_ms(rng.below(40 * 60_000));
                }
                let dead_roles: &[u16] = if dead { &[2] } else { &[] };
                while e.maintain(dead_roles).unwrap().more {}
                let now = e.store_now();
                let horizon = e.receipt_horizon().unwrap();
                for (ix, s) in st.iter_mut().enumerate() {
                    if matches!(*s, St::Committed(_) | St::Fenced(_))
                        && head_of(&e, role_of(ix), &rid(n_of(ix))).is_none()
                    {
                        assert!(expiry[ix] + GRACE_MS <= now && expiry[ix] <= horizon);
                        *s = St::Gone(matches!(*s, St::Committed(_)));
                    }
                }
                last_seq = e.commit_seq();
                reconcile(&e, &mut st);
            }
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        reconcile(&e, &mut st);
        assert!(
            absents > 3 && forgotten > 3 && replays > 10 && dups > 10,
            "{absents} {forgotten} {replays} {dups}"
        );
        assert!(st.iter().filter(|s| matches!(s, St::Gone(true))).count() > 3);
        // A committed receipt's own expiry is above the horizon, so the
        // same expiry meets it only there; a fence outlives the expiry
        // it fenced, which the horizon can then reach or pass.
        use std::cmp::Ordering::{Equal, Greater, Less};
        for txn in [false, true] {
            assert!(covered.contains(&(txn, true, true, Less)));
            for fence in [false, true] {
                assert!(covered.contains(&(txn, fence, true, Greater)));
                for at in [Less, Equal, Greater] {
                    assert!(
                        covered.contains(&(txn, fence, false, at)),
                        "{txn} {fence} {at:?} {covered:?}"
                    );
                }
            }
        }
        check_structure(&e);
    }

    /// On a full store receipted transactions cannot take the whole
    /// space reserve: one with no ops is ordinary, and receipted deletes,
    /// here of absent keys so that their receipts only consume, leave
    /// half of it. Maintenance then deletes every due receipt in one
    /// step, and receipt-less deletes run, without a checkpoint.
    #[test]
    fn a_full_store_still_deletes_and_maintains_with_receipts() {
        let s = SimStorage::new(0, 32 << 20, 55).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(32 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let big: Vec<u8> = vec![7; MAX_RESULT];
        // Receipts that will be due once the clock moves.
        for n in 0..8 {
            let t = TxnRequest {
                program: &Ops {
                    ops: &[],
                    blobs: &[],
                    result: &big,
                },
                expires_ms: e.store_now() + 60_000,
                ..rtxn(&e, 1, rid(n), b"early", &[])
            };
            assert!(matches!(
                one(&mut e, Request::Txn(t)),
                Outcome::Committed(_)
            ));
        }
        fill(&mut e, &mut model, 16, 0);
        let refused = |o: Outcome| {
            matches!(
                o,
                Outcome::Rejected(Error::Space | Error::Busy("space awaits a checkpoint"))
            )
        };
        // A receipted transaction with no ops is ordinary.
        let noop = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &[],
                result: &big,
            },
            ..rtxn(&e, 1, rid(100), b"noop", &[])
        };
        assert!(refused(one(&mut e, Request::Txn(noop))));
        // Receipted deletes take at most half the reserve: these delete
        // nothing, so their receipts only consume it.
        let absent: Vec<[u8; 4]> = (0..4096u32).map(u32::to_be_bytes).collect();
        let mut k = 0;
        let mut waited = false;
        loop {
            let del = [Op::Delete {
                tree: 16,
                key: &absent[k],
            }];
            let t = TxnRequest {
                program: &Ops {
                    ops: &del,
                    blobs: &[],
                    result: &big,
                },
                ..rtxn(&e, 1, rid(200 + k as u32), b"del", &del)
            };
            let o = one(&mut e, Request::Txn(t));
            if refused(o) {
                if waited {
                    break;
                }
                e.checkpoint().unwrap();
                waited = true;
                continue;
            }
            waited = false;
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            k += 1;
        }
        assert!(k > 0, "receipted deletes may use the reserve");
        // With no group open the floor is the checkpoint's; above it the
        // receipted ones left at least half the reserve.
        let reserve = e.space_reserve();
        let left = e.free_set().unwrap().available() - e.checkpoint_need;
        assert!(left >= reserve.div_ceil(2), "{left} of {reserve}");
        // Maintenance runs at once, in one step, and so do receipt-less
        // deletes.
        clock.advance_ms(3 * 3_600_000);
        let m = e.maintain(&[]).unwrap();
        assert_eq!((m.deleted, m.more), (8 + k as u32, false));
        assert!(receipts_of(&e).is_empty());
        for r in 0..3 {
            let key = row_key(r);
            let del = [Op::Delete {
                tree: 16,
                key: &key,
            }];
            let t = TxnRequest {
                program: &Ops {
                    ops: &del,
                    blobs: &[],
                    result: &[],
                },
                ..plain(&e)
            };
            assert!(matches!(
                one(&mut e, Request::Txn(t)),
                Outcome::Committed(_)
            ));
            model
                .apply(&Op::Delete {
                    tree: 16,
                    key: &key,
                })
                .unwrap();
        }
        e.checkpoint().unwrap();
        assert_eq!(user_trees(dump(&e)), model);
        check_structure(&e);
    }

    /// A group whose oversized member is discarded and the ones before
    /// it applied again: a receipt, which created the receipt trees in
    /// that same group, and a fence; then a member and a resend after.
    #[test]
    fn discard_and_reapply_keeps_receipts_and_fences() {
        let s = sim(56);
        let clock = SimClock::new(1);
        let mut db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        assert!(e.tree_info(RECEIPTS).unwrap().is_none());
        let small_a = [Op::Put {
            tree: 16,
            key: b"a",
            value: &[1; 50],
        }];
        let small_c = [Op::Put {
            tree: 16,
            key: b"c",
            value: &[3; 50],
        }];
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let a = rtxn(&e, 1, rid(1), b"a", &small_a);
        let b = rtxn(&e, 1, rid(2), b"b", &huge);
        let c = rtxn(&e, 1, rid(3), b"c", &small_c);
        let d = rtxn(&e, 1, rid(4), b"d", &small_c);
        let yes = |_: &[u32]| true;
        let discards = e.discards;
        let o = e
            .run_group(&[
                Request::Txn(a),
                Request::Resolve(resolve_of(&d, &yes)),
                Request::Txn(b),
                Request::Txn(c),
                Request::Txn(a),
            ])
            .unwrap();
        assert_eq!(
            o.results(),
            &[
                Outcome::Committed(2),
                Outcome::Absent,
                Outcome::Rejected(Error::Busy("transaction exceeds the cache")),
                Outcome::Committed(4),
                Outcome::Committed(2),
            ]
        );
        assert_eq!((o.groups, o.committed, e.discards - discards), (1, 3, 1));
        assert_eq!(e.answer_result(4), Some(&b"r"[..]));
        let check = |e: &Sim<'_>| {
            let heads: Vec<(u16, [u8; 16], Status, u64)> = receipts_of(e)
                .into_iter()
                .map(|(r, op, h)| (r, op, h.status, h.commit_seq))
                .collect();
            assert_eq!(
                heads,
                vec![
                    (1, rid(1), Status::Committed, 2),
                    (1, rid(3), Status::Committed, 4),
                    (1, rid(4), Status::Abandoned, 3),
                ]
            );
            let rs = rows(e, 16);
            assert_eq!(
                rs.keys().cloned().collect::<Vec<_>>(),
                vec![b"a".to_vec(), b"c".to_vec()]
            );
        };
        check(&e);
        check_structure(&e);
        drop(e);
        db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::open(&db).unwrap().0;
        check(&e);
        assert_eq!(one(&mut e, Request::Txn(a)), Outcome::Committed(2));
        assert_eq!(
            one(&mut e, Request::Txn(d)),
            Outcome::Aborted(Abort::Abandoned)
        );
        assert_eq!(
            one(&mut e, Request::Txn(b)),
            Outcome::Aborted(Abort::Footprint { call: 0 })
        );
        check(&e);
    }

    /// Replay creates the receipt trees but no other reserved tree.
    #[test]
    fn replay_creates_only_the_receipt_trees() {
        for (tree, ok) in [
            (RECEIPTS, true),
            (RECEIPT_EXPIRY, true),
            (7, false),
            (CATALOG, true),
        ] {
            let s = sim(57);
            let clock = SimClock::new(1);
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            big_groups(&mut e, 2, &mut model);
            let ops = [Op::TreeNew { tree, kind: 0 }];
            let seal = Seal {
                lsn: e.next_lsn,
                prev: e.chain,
                store_epoch: e.superblock().store_epoch,
                first_seq: e.commit_seq() + 1,
                now_ms: e.published().now_ms,
            };
            let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
            g.encode(&TxnRecord { ops: &ops }).unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            e.ring.write(e.store().storage(), seal.lsn, entry).unwrap();
            s.sync().unwrap();
            drop(e);
            let db = new_db(&s, FRAMES, &clock);
            let opened = Engine::open(&db);
            if ok {
                let (e, _) = opened.unwrap();
                assert!(e.tree_info(tree).unwrap().is_some());
            } else {
                assert!(matches!(
                    opened,
                    Err(Error::Corrupt(c)) if c.what == "log entry does not apply"
                ));
            }
        }
    }

    /// The tree table keeps room for the engine's trees: a full table
    /// refuses the client's tree, never a receipt or a link part way
    /// through. A client has 4,093 trees.
    #[test]
    fn a_full_tree_table_keeps_room_for_the_engine_trees() {
        let s = SimStorage::new(0, 20 << 20, 58).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(20 << 20)).unwrap();
        let mut model = new_model();
        let client = MAX_TREES - 3;
        for from in (0..client).step_by(64) {
            let batch = (from..client.min(from + 64))
                .map(|i| O::New(FIRST_USER_TREE + i, 0))
                .collect();
            commit_one(&mut e, &mut model, batch);
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        assert_eq!(e.tree_count(), client);
        let more = [Op::TreeNew {
            tree: FIRST_USER_TREE + client,
            kind: 0,
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &more,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("too many trees"))
        );
        let discards = e.discards;
        let put = [Op::Put {
            tree: FIRST_USER_TREE,
            key: b"k",
            value: b"v",
        }];
        let r = rtxn(&e, 1, rid(1), b"r", &put);
        assert!(matches!(
            one(&mut e, Request::Txn(r)),
            Outcome::Committed(_)
        ));
        assert_eq!((e.tree_count(), e.discards), (MAX_TREES - 1, discards));
        let data = blob_bytes(9000, 1);
        let ticket = upload(&db, &data).unwrap();
        let add = adds(std::slice::from_ref(&ticket));
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &add,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!((e.tree_count(), e.discards), (MAX_TREES, discards));
        let t = TxnRequest {
            program: &Ops {
                ops: &more,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("too many trees"))
        );
        let r = rtxn(&e, 1, rid(2), b"r2", &put);
        assert!(matches!(
            one(&mut e, Request::Txn(r)),
            Outcome::Committed(_)
        ));
    }

    /// With the log full, a resend is still answered from its receipt
    /// and a `Resolve` from a receipt; only what would apply is refused.
    /// The published state answers receipt lookups without ops.
    #[test]
    fn a_resend_is_answered_when_the_log_is_full() {
        let s = sim(59);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let put = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let a = rtxn(&e, 1, rid(1), b"a", &put);
        let Outcome::Committed(seq) = one(&mut e, Request::Txn(a)) else {
            panic!()
        };
        // Fill the log with ever smaller transactions until even the
        // smallest does not fit.
        let value = vec![1u8; 3000];
        let mut n = 0u32;
        for (count, len) in [(60, 3000), (1, 3000), (1, 300), (1, 1)] {
            loop {
                let keys: Vec<[u8; 4]> = (n..n + count).map(u32::to_be_bytes).collect();
                n += count;
                let ops: Vec<Op<'_>> = keys
                    .iter()
                    .map(|k| Op::Put {
                        tree: 16,
                        key: k,
                        value: &value[..len],
                    })
                    .collect();
                let t = TxnRequest {
                    program: &Ops {
                        ops: &ops,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                };
                match one(&mut e, Request::Txn(t)) {
                    Outcome::Committed(_) => {}
                    Outcome::Rejected(Error::Busy("log full")) => break,
                    other => panic!("{other:?}"),
                }
            }
        }
        let before = e.commit_seq();
        assert_eq!(one(&mut e, Request::Txn(a)), Outcome::Committed(seq));
        assert_eq!(e.answer_result(0), Some(&b"r"[..]));
        let yes = |_: &[u32]| true;
        let r = resolve_of(&a, &yes);
        assert_eq!(one(&mut e, Request::Resolve(r)), Outcome::Committed(seq));
        let b = rtxn(&e, 1, rid(2), b"b", &put);
        assert_eq!(
            one(&mut e, Request::Txn(b)),
            Outcome::Rejected(Error::Busy("log full"))
        );
        assert_eq!(
            one(&mut e, Request::Resolve(resolve_of(&b, &yes))),
            Outcome::Rejected(Error::Busy("log full"))
        );
        assert_eq!(e.commit_seq(), before);
        let h = e.receipt(1, &rid(1)).unwrap().unwrap();
        assert_eq!((h.status, h.commit_seq), (Status::Committed, seq));
        assert_eq!(e.receipt(1, &rid(2)).unwrap(), None);
        let snap = e.snapshot().unwrap();
        assert_eq!(snap.receipt(1, &rid(1)).unwrap(), Some(h));
        assert_eq!(snap.receipt(2, &rid(1)).unwrap(), None);
        // Before any receipt the lookups answer none.
        let s2 = sim(60);
        let db2 = new_db(&s2, FRAMES, &clock);
        let e2 = Engine::create(&db2, &options(4 << 20)).unwrap();
        assert_eq!(e2.receipt(1, &rid(1)).unwrap(), None);
        // Role 0 holds the horizon, not receipts.
        assert_eq!(e.receipt(0, &rid(1)), Err(Error::Invalid("role 0")));
        assert_eq!(
            e.snapshot().unwrap().receipt(0, &rid(1)),
            Err(Error::Invalid("role 0"))
        );
        assert_eq!(e2.snapshot().unwrap().receipt(1, &rid(1)).unwrap(), None);
    }

    /// On the smallest grid the reserve still holds a one-receipt
    /// maintenance step: inserts filled to `Space`, the next step makes
    /// progress.
    #[test]
    fn a_tiny_full_store_still_maintains() {
        let s = sim(63);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        assert!(e.space_reserve() >= RESERVE_MIN, "{}", e.space_reserve());
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        for n in 0..8 {
            let t = TxnRequest {
                expires_ms: e.store_now() + 60_000,
                ..rtxn(&e, 1, rid(n), b"x", &[])
            };
            assert!(matches!(
                one(&mut e, Request::Txn(t)),
                Outcome::Committed(_)
            ));
        }
        fill(&mut e, &mut model, 16, 0);
        e.checkpoint().unwrap();
        let put = [Op::Put {
            tree: 16,
            key: b"more",
            value: &[1; 1900],
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Space)
        );
        clock.advance_ms(2 * 3_600_000);
        let m = e.maintain(&[]).unwrap();
        assert!(m.deleted > 0, "{m:?}");
        check_structure(&e);
    }

    /// A maintenance step the free blocks cannot hold, with nothing a
    /// checkpoint could free, is halved until one fits: on a full store
    /// maintenance still makes progress. Due receipts alternate in key
    /// order with ones not due, so a step copies every leaf it touches.
    #[test]
    fn a_maintenance_step_short_of_space_is_halved() {
        let s = sim(62);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let due = MAINTENANCE_RECEIPTS as u32;
        let ids: Vec<[u8; 16]> = (0..2 * due).map(rid).collect();
        let result = [5u8; 1000];
        let prog = Ops {
            result: &result,
            ..Ops::EMPTY
        };
        for (c, chunk) in ids.chunks(GROUP_MAX).enumerate() {
            let reqs: Vec<Request<'_>> = chunk
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    let n = c * GROUP_MAX + i;
                    let ahead = if n.is_multiple_of(2) {
                        60_000
                    } else {
                        20 * 3_600_000
                    };
                    Request::Txn(TxnRequest {
                        program: &prog,
                        expires_ms: e.store_now() + ahead,
                        ..rtxn(&e, 1, *id, b"x", &[])
                    })
                })
                .collect();
            let o = e.run_group(&reqs).unwrap();
            for r in o.results() {
                assert!(matches!(r, Outcome::Committed(_)), "{r:?}");
            }
            e.checkpoint().unwrap();
        }
        fill(&mut e, &mut model, 16, 0);
        e.checkpoint().unwrap();
        clock.advance_ms(2 * 3_600_000);
        let m = e.maintain(&[]).unwrap();
        assert!(m.deleted > 0 && m.deleted < due && m.more, "{m:?}");
        let mut deleted = m.deleted;
        loop {
            match e.maintain(&[]) {
                Ok(m) => {
                    deleted += m.deleted;
                    if !m.more {
                        break;
                    }
                }
                Err(Error::Busy("space awaits a checkpoint")) => e.checkpoint().unwrap(),
                Err(other) => panic!("{other:?}"),
            }
        }
        assert_eq!(deleted, due);
        let left = receipts_of(&e);
        assert_eq!(left.len(), due as usize);
        assert!(left.iter().all(|(_, _, h)| h.expires_ms > e.store_now()));
        check_structure(&e);
    }

    /// A request's own refusals are its role and statement count, the
    /// rest its program's at run time; only the refusals that bound one
    /// transaction, or `Space`, halve a maintenance step.
    #[test]
    fn request_refusals_and_halving_rules() {
        let s = sim(61);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let e = Engine::create(&db, &options(4 << 20)).unwrap();
        let t = plain(&e);
        assert_eq!(request_size(&Request::Txn(t)), Ok(TXN_FIXED));
        let ids = [7u32; MAX_STATEMENTS + 1];
        let many = TxnRequest {
            statements: &ids,
            ..t
        };
        assert_eq!(
            request_size(&Request::Txn(many)),
            Err(Error::Invalid("more than 520 statements"))
        );
        let at = TxnRequest {
            statements: &ids[1..],
            ..t
        };
        assert!(request_size(&Request::Txn(at)).is_ok());
        let role0 = TxnRequest { role: 0, ..t };
        assert_eq!(
            request_size(&Request::Txn(role0)),
            Err(Error::Invalid("role 0"))
        );
        for e in [
            "transaction exceeds the cache",
            "cache",
            "release queue full",
            "group allocations",
        ] {
            assert!(halves(&Error::Busy(e)), "{e}");
        }
        assert!(!halves(&Error::Busy("space awaits a checkpoint")));
        assert!(halves(&Error::Space));
    }

    // ---- blobs ----

    /// Bytes that differ along a blob, so a misplaced block shows.
    fn blob_bytes(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31) ^ ((i >> 8) as u8).wrapping_add(seed))
            .collect()
    }

    /// The whole blob `id` through `snap`, every chunk verified.
    fn read_blob(snap: &Snap<'_>, id: &[u8; 32]) -> Result<Vec<u8>, Error> {
        let b = snap.blob(id)?.unwrap();
        let mut out = vec![0u8; b.len() as usize];
        let mut at = 0;
        while at < out.len() {
            let end = (at + crate::blob::MAX_READ).min(out.len());
            assert_eq!(b.read(at as u64, &mut out[at..end])?, end - at);
            at = end;
        }
        Ok(out)
    }

    /// Blob `id`'s manifest head in the published state.
    fn blob_head_of(e: &Sim<'_>, id: &[u8; 32]) -> Option<crate::blob::Head> {
        e.tree_info(BLOBS).unwrap()?;
        e.get(BLOBS, &crate::blob::key(id, 0), |v| {
            crate::blob::Head::decode(v).unwrap()
        })
        .unwrap()
    }

    /// With no pin and nothing waiting, every block is live, reserved
    /// or free: nothing leaked busy.
    fn assert_nothing_leaked(e: &mut Sim<'_>) {
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let free = e.free_set().unwrap();
        assert_eq!(free.pending_releases(), 0);
        assert_eq!(
            free.available(),
            free.blocks() - free.used() - free.reserved()
        );
    }

    fn adds<S: Storage, C: Clock>(tickets: &[crate::blob::Ticket<'_, S, C>]) -> Vec<BlobChange> {
        tickets.iter().map(|t| BlobChange::Add(t.add())).collect()
    }

    /// Uploads of every shape, linked in one transaction beside rows
    /// that name them, read back whole and in pieces through a
    /// snapshot and after a reopen: one byte, a block, a chunk, chunks
    /// and a partial one, and one whose hashes overflow the manifest's
    /// first row.
    #[test]
    fn blobs_upload_link_and_read_back() {
        // Small enough for the suite's shared memory ceiling.
        let s = SimStorage::new(0, 24 << 20, 60).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(24 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let sizes = [0, 1, 8192, 65_536, 70_000, 300_000, 16_100_000];
        // Made again when needed, so one copy is held at a time.
        let data = |i: usize| blob_bytes(sizes[i], i as u8);
        assert!(crate::blob::parts(16_100_000, 1) == 2);
        let mut ids = Vec::new();
        let tickets: Vec<_> = (0..sizes.len())
            .map(|i| {
                let d = data(i);
                ids.push(blob_id(&d));
                upload(&db, &d).unwrap()
            })
            .collect();
        assert_eq!(db.uploads_in_progress().unwrap(), sizes.len());
        let puts: Vec<Op<'_>> = ids
            .iter()
            .map(|id| Op::Put {
                tree: 16,
                key: &id[..8],
                value: id,
            })
            .collect();
        let changes = adds(&tickets);
        let t = TxnRequest {
            program: &Ops {
                ops: &puts,
                blobs: &changes,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        // Linked: the tickets are spent and hold nothing.
        assert_eq!(db.uploads_in_progress().unwrap(), 0);
        assert_eq!(e.free_set().unwrap().reserved(), 0);
        drop(tickets);
        let check = |e: &Sim<'_>| {
            let snap = e.snapshot().unwrap();
            let mut buf = vec![0u8; crate::blob::MAX_READ];
            for (i, id) in ids.iter().enumerate() {
                let d = &data(i);
                let b = snap.blob(id).unwrap().unwrap();
                assert_eq!((b.len(), b.refs()), (d.len() as u64, 1));
                for (i, want) in d.chunks(crate::blob::MAX_READ).enumerate() {
                    let at = (i * crate::blob::MAX_READ) as u64;
                    assert_eq!(b.read(at, &mut buf).unwrap(), want.len());
                    assert_eq!(&buf[..want.len()], want);
                }
                let n = d.len() as u64;
                for (off, len) in [
                    (1, 10),
                    (65_530, 20),
                    (n.saturating_sub(5), 9),
                    (7, 200_000),
                ] {
                    if off > n {
                        continue;
                    }
                    let mut buf = vec![0u8; len];
                    let got = b.read(off, &mut buf).unwrap();
                    let want = &d[off as usize..(off as usize + len).min(d.len())];
                    assert_eq!(&buf[..got], want);
                }
                let mut big = vec![0u8; crate::blob::MAX_READ + 1];
                assert_eq!(
                    b.read(0, &mut big),
                    Err(Error::Invalid("read over 256 KiB"))
                );
                assert_eq!(
                    b.read(n + 1, &mut big[..1]),
                    Err(Error::Invalid("read past the blob"))
                );
            }
            assert!(snap.blob(&[7; 32]).unwrap().is_none());
        };
        check(&e);
        check_structure(&e);
        // The blobs tree is the engine's: a client neither writes it nor
        // creates it.
        let put = [Op::Put {
            tree: BLOBS,
            key: &[1; 33],
            value: b"x",
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("the blobs tree is the engine's"))
        );
        let link = [Op::BlobRef {
            id: &ids[0],
            delta: 1,
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &link,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("blob operations are the engine's"))
        );
        drop(e);
        let db = new_db(&s, FRAMES, &clock);
        let (e, _) = Engine::open(&db).unwrap();
        check(&e);
        check_structure(&e);
        // Before the blobs tree exists, it is no client's to create.
        let s2 = sim(69);
        let db2 = new_db(&s2, FRAMES, &clock);
        let mut e2 = Engine::create(&db2, &options(4 << 20)).unwrap();
        let new = [Op::TreeNew {
            tree: BLOBS,
            kind: 0,
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &new,
                blobs: &[],
                result: &[],
            },
            ..plain(&e2)
        };
        assert_eq!(
            one(&mut e2, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("reserved tree id"))
        );
    }

    /// A chunk whose bytes rotted is refused, naming the blob and the
    /// chunk, while the others still read.
    #[test]
    fn a_damaged_chunk_is_corrupt_naming_the_blob() {
        let s = sim(61);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let data = blob_bytes(200_000, 3);
        let id = blob_id(&data);
        let ticket = upload(&db, &data).unwrap();
        let changes = adds(std::slice::from_ref(&ticket));
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &changes,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        e.checkpoint().unwrap();
        // Byte 70,000 lies in chunk 1.
        let head = blob_head_of(&e, &id).unwrap();
        let mut at = 70_000u64;
        let mut device = None;
        for r in head.runs() {
            let len = u64::from(r.blocks) * BLOCK64;
            if at < len {
                device = Some(r.start * BLOCK64 + at);
                break;
            }
            at -= len;
        }
        s.rot(device.unwrap(), 1).unwrap();
        let snap = e.snapshot().unwrap();
        let b = snap.blob(&id).unwrap().unwrap();
        let mut buf = vec![0u8; 1000];
        assert_eq!(b.read(0, &mut buf).unwrap(), 1000);
        assert_eq!(&buf[..], &data[..1000]);
        let damaged = Error::BlobCorrupt(crate::error::BlobDamage { id, chunk: 1 });
        assert_eq!(b.read(66_000, &mut buf), Err(damaged));
        let mut wide = vec![7u8; 200_000];
        assert_eq!(b.read(0, &mut wide), Err(damaged));
        assert!(wide.iter().all(|&x| x == 0), "nothing unverified kept");
        assert_eq!(b.read(140_000, &mut buf).unwrap(), 1000);
        let text = damaged.to_string();
        assert!(text.contains(&format!("{:02x}{:02x}", id[0], id[1])) && text.ends_with("chunk 1"));
        assert!(!fatal(&damaged));
    }

    /// The same bytes uploaded twice, in one transaction or two, and
    /// one ticket named twice: one stored copy with a reference each,
    /// the duplicates' extents free once their group ends; a spent
    /// ticket is refused.
    #[test]
    fn a_duplicate_upload_is_stored_once() {
        let s = sim(62);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let data = blob_bytes(100_000, 9);
        let id = blob_id(&data);
        let both = [upload(&db, &data).unwrap(), upload(&db, &data).unwrap()];
        let changes = adds(&both);
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &changes,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!(blob_head_of(&e, &id).unwrap().refs, 2);
        assert_eq!(e.free_set().unwrap().reserved(), 0);
        let third = upload(&db, &data).unwrap();
        let changes = adds(std::slice::from_ref(&third));
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &changes,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!(blob_head_of(&e, &id).unwrap().refs, 3);
        // One ticket, two references: linked once.
        let other = blob_bytes(30_000, 1);
        let ticket = upload(&db, &other).unwrap();
        let twice = [BlobChange::Add(ticket.add()), BlobChange::Add(ticket.add())];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &twice,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!(blob_head_of(&e, &blob_id(&other)).unwrap().refs, 2);
        let again = [BlobChange::Add(ticket.add())];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &again,
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("blob ticket spent or released"))
        );
        let rows = rows(&e, BLOBS);
        assert_eq!(rows.len(), 2, "one manifest row each");
        assert_eq!(read_blob(&e.snapshot().unwrap(), &id).unwrap(), data);
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// A gain of a new blob and two losses of it are refused before
    /// anything applies, alone: the earlier gain does not hide the
    /// losses' balance, its group is not discarded, and the ticket can
    /// still link.
    #[test]
    fn an_over_removal_after_a_gain_is_refused_alone() {
        let s = sim(82);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let data = blob_bytes(20_000, 6);
        let id = blob_id(&data);
        let ticket = upload(&db, &data).unwrap();
        let over = [
            BlobChange::Add(ticket.add()),
            BlobChange::Remove(id),
            BlobChange::Remove(id),
        ];
        let a = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let b = [Op::Put {
            tree: 16,
            key: b"b",
            value: b"2",
        }];
        let (discards, trees) = (e.discards, e.tree_count());
        let o = e
            .run_group(&[
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &a,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &[],
                        blobs: &over,
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &b,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
            ])
            .unwrap();
        let r = o.results();
        assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
        assert_eq!(
            r[1],
            Outcome::Rejected(Error::Invalid("blob reference not held"))
        );
        assert!(matches!(r[2], Outcome::Committed(_)), "{r:?}");
        assert_eq!((o.groups, o.committed), (1, 2));
        assert_eq!((e.discards, e.tree_count()), (discards, trees));
        assert!(e.snapshot().unwrap().blob(&id).unwrap().is_none());
        // The ticket was never taken: it links now.
        let add = [BlobChange::Add(ticket.add())];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &add,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!(read_blob(&e.snapshot().unwrap(), &id).unwrap(), data);
        drop(ticket);
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// References dropped to zero release the extents at that commit:
    /// new snapshots no longer see the blob, a snapshot pinned before
    /// still reads it through checkpoints and new uploads, and the
    /// extents are reused only after a durable checkpoint with no pin.
    #[test]
    fn a_released_blob_stays_readable_under_its_pin() {
        let s = sim(63);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let data = blob_bytes(150_000, 5);
        let id = blob_id(&data);
        let ticket = upload(&db, &data).unwrap();
        let both = [BlobChange::Add(ticket.add()), BlobChange::Add(ticket.add())];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &both,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        let runs: Vec<(u64, u32)> = blob_head_of(&e, &id)
            .unwrap()
            .runs()
            .iter()
            .map(|r| (r.start, r.blocks))
            .collect();
        let extent = |e: &Sim<'_>, busy: bool| {
            let free = e.free_set().unwrap();
            runs.iter().all(|&(s, n)| {
                (s..s + u64::from(n)).all(|b| free.is_busy(b) == busy && !free.is_live(b))
            })
        };
        let pinned = e.snapshot().unwrap();
        // More references than held are refused before anything changes.
        let three = [BlobChange::Remove(id); 3];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &three,
                result: &[],
            },
            ..plain(&e)
        };
        let discards = e.discards;
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("blob reference not held"))
        );
        assert_eq!(e.discards, discards);
        let one_less = [BlobChange::Remove(id)];
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &one_less,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert_eq!(blob_head_of(&e, &id).unwrap().refs, 1);
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &one_less,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        assert!(e.snapshot().unwrap().blob(&id).unwrap().is_none());
        assert!(rows(&e, BLOBS).is_empty());
        assert!(extent(&e, true), "released, still held");
        // Checkpoints, and new uploads filling the grid from the top,
        // leave the pinned snapshot's extents alone.
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        assert!(extent(&e, true));
        let mut later = Vec::new();
        for i in 0..4 {
            later.push(upload(&db, &blob_bytes(150_000, 40 + i)).unwrap());
        }
        assert_eq!(read_blob(&pinned, &id).unwrap(), data);
        drop(later);
        drop(pinned);
        // No pin: the next durable checkpoint frees them, not before.
        assert!(extent(&e, true));
        e.checkpoint().unwrap();
        assert!(extent(&e, false));
        let reuse = upload(&db, &blob_bytes(150_000, 99)).unwrap();
        {
            let free = e.free_set().unwrap();
            let taken = runs
                .iter()
                .any(|&(s, n)| (s..s + u64::from(n)).any(|b| free.is_reserved(b)));
            assert!(taken, "the top of the grid is reused");
        }
        drop(reuse);
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// An upload short of room is `Busy` while other uploads'
    /// reservations or releases awaiting a checkpoint would cover it, as
    /// a transaction's is, and `Space` only when nothing held would.
    #[test]
    fn an_upload_short_of_room_is_busy_while_room_comes_back() {
        use crate::error::{BUSY_SPACE_WAIT, BUSY_UPLOAD_ROOM};
        let s = sim(65);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        // The longest upload the store takes now.
        let largest = |db: &Db<_, _>| {
            let (mut lo, mut hi) = (0u64, 8 << 20);
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if db.begin_upload(mid, &[7; 32], 60_000).is_ok() {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        };
        let most = largest(&db);
        // Another upload's reservation holds the room until it ends.
        let held = db.begin_upload(most, &[1; 32], 60_000).unwrap();
        assert_eq!(
            db.begin_upload(most, &[2; 32], 60_000).err(),
            Some(Error::Busy(BUSY_UPLOAD_ROOM))
        );
        drop(held);
        drop(db.begin_upload(most, &[2; 32], 60_000).unwrap());
        // Deletes' releases hold it until a checkpoint reclaims them.
        let data = blob_bytes(2 << 20, 3);
        let t = |tag, ops| T { tag, ops };
        run(&mut e, &[t(1, vec![O::BlobAdd(data.clone())])]).unwrap();
        run(&mut e, &[t(2, vec![O::BlobDel(data.clone())])]).unwrap();
        let want = largest(&db) + (1 << 20);
        // The search's own refusals pressed: take that, and nothing else
        // makes a checkpoint due here.
        e.needs_checkpoint();
        assert!(!e.needs_checkpoint());
        assert_eq!(
            db.begin_upload(want, &[3; 32], 60_000).err(),
            Some(Error::Busy(BUSY_SPACE_WAIT))
        );
        // The refusal makes one due, as a transaction's does.
        assert!(e.needs_checkpoint());
        e.checkpoint().unwrap();
        drop(db.begin_upload(want, &[3; 32], 60_000).unwrap());
        // Past what anything would free: `Space`, and again after each
        // checkpoint: one reclaims what it releases of its own at its
        // end, so no retry waits on room a checkpoint only moves.
        let most = largest(&db);
        for _ in 0..3 {
            assert_eq!(
                db.begin_upload(most + BLOCK64, &[4; 32], 60_000).err(),
                Some(Error::Space)
            );
            e.checkpoint().unwrap();
        }
    }

    /// An upload short only of what the open group's checks counted on
    /// is `Busy`, never `Space`, and presses for no checkpoint: the room
    /// is back once the group ends. Short of the claim and of room an
    /// upload holds, it is the uploads' `Busy`; too large even without
    /// the claim, `Space`.
    #[test]
    fn an_upload_short_of_a_groups_claim_is_busy() {
        use crate::error::{BUSY_GROUP_ROOM, BUSY_UPLOAD_ROOM};
        use std::sync::atomic::{AtomicU64, Ordering};
        type Seen = (Result<(), Error>, Option<Result<(), Error>>);
        let s = sim(66);
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let (ask, big) = (AtomicU64::new(0), AtomicU64::new(0));
        let seen: std::sync::Mutex<Vec<Seen>> = std::sync::Mutex::new(Vec::new());
        // At every guarded operation: `ask`, and `big` when set.
        let hook = |_| {
            let a = db.begin_upload(ask.load(Ordering::SeqCst), &[8; 32], 60_000);
            let b = match big.load(Ordering::SeqCst) {
                0 => None,
                n => Some(db.begin_upload(n, &[9; 32], 60_000).map(drop)),
            };
            seen.lock().unwrap().push((a.map(drop), b));
        };
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, (16..40).map(|t| O::New(t, 0)).collect());
        // The most an upload takes outside a group, in blocks.
        let largest = || {
            let (mut lo, mut hi) = (0, db.free_set().unwrap().available());
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if db.begin_upload(mid * BLOCK64, &[7; 32], 60_000).is_ok() {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            lo
        };
        e.set_hook(&hook);
        // A row in each of 24 trees: the directory updates the group owes
        // make its claim pass an upload's own floor.
        let group = |e: &mut Sim<'_>, key: &'static [u8]| {
            let ops: Vec<Op<'_>> = (16..40)
                .map(|tree| Op::Put {
                    tree,
                    key,
                    value: b"1",
                })
                .collect();
            let t = TxnRequest {
                program: &Ops {
                    ops: &ops,
                    blobs: &[],
                    result: &[],
                },
                ..plain(e)
            };
            assert!(matches!(one(e, Request::Txn(t)), Outcome::Committed(_)));
            std::mem::take(&mut *seen.lock().unwrap())
        };
        let lo = largest();
        // Less what the group itself takes, which fits once it ends; and
        // past what fits even without the claim.
        ask.store((lo - 128) * BLOCK64, Ordering::SeqCst);
        big.store((lo + 64) * BLOCK64, Ordering::SeqCst);
        db.take_pressed();
        let one_group = group(&mut e, b"a");
        let group_busy = Err(Error::Busy(BUSY_GROUP_ROOM));
        assert!(
            one_group.iter().any(|(a, _)| *a == group_busy),
            "{one_group:?}"
        );
        assert!(
            one_group.iter().all(
                |(a, b)| matches!(a, Ok(()) | Err(Error::Busy(BUSY_GROUP_ROOM)))
                    && *b == Some(Err(Error::Space))
            ),
            "{one_group:?}"
        );
        assert!(!db.take_pressed());
        drop(
            db.begin_upload(ask.load(Ordering::SeqCst), &[8; 32], 60_000)
                .unwrap(),
        );
        // An upload held open takes part of the room: short of it and the
        // claim, `Busy` throughout, never `Space`.
        big.store(0, Ordering::SeqCst);
        let lo = largest();
        let held = db.begin_upload(160 * BLOCK64, &[6; 32], 60_000).unwrap();
        ask.store((lo - 96) * BLOCK64, Ordering::SeqCst);
        let upload_busy = Err(Error::Busy(BUSY_UPLOAD_ROOM));
        assert_eq!(
            db.begin_upload(ask.load(Ordering::SeqCst), &[8; 32], 60_000)
                .map(drop),
            upload_busy
        );
        db.take_pressed();
        let two = group(&mut e, b"b");
        assert!(
            !two.is_empty()
                && two
                    .iter()
                    .all(|(a, _)| *a == upload_busy || *a == group_busy),
            "{two:?}"
        );
        assert!(!db.take_pressed());
        drop(held);
        drop(
            db.begin_upload(ask.load(Ordering::SeqCst), &[8; 32], 60_000)
                .unwrap(),
        );
    }

    /// A press outlives no engine: the next starts unpressed.
    #[test]
    fn a_press_ends_with_its_engine() {
        let s = sim(67);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let e = Engine::create(&db, &options(4 << 20)).unwrap();
        db.press();
        drop(e);
        assert!(!db.take_pressed());
    }

    /// Bounds on uploads: so many at once, the reserved total, `blob_max`,
    /// space, lengths and digests; and deadlines: an expired upload or
    /// ticket is refused and its extents go back, as dropped ones do.
    #[test]
    fn upload_bounds_and_deadlines() {
        let s = sim(64);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        assert_eq!(
            db.begin_upload(1, &[0; 32], 1000).err(),
            Some(Error::Invalid("store not open"))
        );
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let small: Vec<_> = (0..crate::blob::MAX_UPLOADS)
            .map(|i| db.begin_upload(1, &[i as u8; 32], 60_000).unwrap())
            .collect();
        assert_eq!(
            db.begin_upload(1, &[99; 32], 60_000).err(),
            Some(Error::Busy("uploads"))
        );
        drop(small);
        assert_eq!(db.uploads_in_progress().unwrap(), 0);
        assert_eq!(e.free_set().unwrap().reserved(), 0);
        db.cap_upload_reservations(3 * BLOCK64);
        let a = db.begin_upload(2 * BLOCK64, &[1; 32], 60_000).unwrap();
        assert_eq!(
            db.begin_upload(2 * BLOCK64, &[2; 32], 60_000).err(),
            Some(Error::Busy("upload reservations"))
        );
        drop(a);
        db.cap_upload_reservations(crate::blob::MAX_RESERVED);
        let max = db.blob_max().unwrap();
        assert_eq!(
            db.begin_upload(max + 1, &[1; 32], 60_000).err(),
            Some(Error::Invalid("blob over blob_max"))
        );
        assert_eq!(
            db.begin_upload(5 << 20, &[1; 32], 60_000).err(),
            Some(Error::Space)
        );
        for ms in [0, crate::blob::MAX_UPLOAD_MS + 1] {
            assert_eq!(
                db.begin_upload(1, &[1; 32], ms).err(),
                Some(Error::Invalid("upload timeout"))
            );
        }
        // Lengths and the digest.
        let data = blob_bytes(20_000, 1);
        let mut u = db.begin_upload(10, &blob_id(&data), 60_000).unwrap();
        assert_eq!(
            u.write(&data[..11]),
            Err(Error::Invalid("blob longer than declared"))
        );
        let big = vec![0u8; crate::blob::MAX_FRAME + 1];
        assert_eq!(u.write(&big), Err(Error::Invalid("data frame over 64 KiB")));
        u.write(&data[..5]).unwrap();
        assert_eq!(
            u.end().err(),
            Some(Error::Invalid("blob shorter than declared"))
        );
        let mut u = db.begin_upload(20_000, &[0; 32], 60_000).unwrap();
        u.write(&data).unwrap();
        assert_eq!(u.end().err(), Some(Error::Invalid("blob digest mismatch")));
        assert_eq!(db.uploads_in_progress().unwrap(), 0);
        // An upload past its deadline.
        let mut u = db.begin_upload(20_000, &blob_id(&data), 1000).unwrap();
        u.write(&data[..100]).unwrap();
        clock.advance_ms(1001);
        assert_eq!(
            u.write(&data[100..200]),
            Err(Error::Invalid("blob upload expired"))
        );
        drop(u);
        // A ticket past its deadline: refused, and given back by the
        // writer's sweep even while its handle lives.
        let mut u = db.begin_upload(20_000, &blob_id(&data), 1000).unwrap();
        u.write(&data).unwrap();
        let ticket = u.end().unwrap();
        assert!(e.free_set().unwrap().reserved() > 0);
        clock.advance_ms(1001);
        let changes = adds(std::slice::from_ref(&ticket));
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &changes,
                result: &[],
            },
            ..plain(&e)
        };
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Rejected(Error::Invalid("blob ticket spent or released"))
        );
        assert_eq!(db.uploads_in_progress().unwrap(), 0);
        assert_eq!(e.free_set().unwrap().reserved(), 0);
        // The same, found expired by the link before any sweep.
        let mut u = db.begin_upload(20_000, &blob_id(&data), 1000).unwrap();
        u.write(&data).unwrap();
        let ticket2 = u.end().unwrap();
        let changes = adds(std::slice::from_ref(&ticket2));
        clock.advance_ms(1001);
        assert_eq!(
            e.db()
                .uploads_check(&ticket2.add(), 1, clock.monotonic_ns()),
            Err(Error::Invalid("blob ticket expired"))
        );
        drop((ticket, ticket2, changes));
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// A group whose member linked a blob and then failed is discarded
    /// and its other members applied again: the failed member's extents
    /// are reserved again for its ticket, which links later; the
    /// others' links stand.
    #[test]
    fn a_discarded_group_returns_linked_extents_to_reserved() {
        let s = sim(65);
        let clock = SimClock::new(1);
        let mut db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let (xd, yd) = (blob_bytes(70_000, 1), blob_bytes(40_000, 2));
        let (x, y) = (upload(&db, &xd).unwrap(), upload(&db, &yd).unwrap());
        let y_blocks = crate::blob::blocks_for(40_000);
        let small = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let (xs, ys) = (
            adds(std::slice::from_ref(&x)),
            adds(std::slice::from_ref(&y)),
        );
        let discards = e.discards;
        let o = e
            .run_group(&[
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &small,
                        blobs: &xs,
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &huge,
                        blobs: &ys,
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &small,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
            ])
            .unwrap();
        assert_eq!(
            o.results(),
            &[
                Outcome::Committed(2),
                Outcome::Rejected(Error::Busy("transaction exceeds the cache")),
                Outcome::Committed(3),
            ]
        );
        assert_eq!(e.discards - discards, 1);
        assert_eq!(e.free_set().unwrap().reserved(), y_blocks);
        assert_eq!(db.uploads_in_progress().unwrap(), 1);
        // Alone, the same: linked, failed, reserved again.
        let o = e
            .run_group(&[Request::Txn(TxnRequest {
                program: &Ops {
                    ops: &huge,
                    blobs: &ys,
                    result: &[],
                },
                ..plain(&e)
            })])
            .unwrap();
        assert_eq!(
            o.results()[0],
            Outcome::Aborted(Abort::Footprint { call: 0 })
        );
        assert_eq!(e.free_set().unwrap().reserved(), y_blocks);
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &ys,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        drop((x, y));
        let check = |e: &Sim<'_>| {
            let snap = e.snapshot().unwrap();
            assert_eq!(read_blob(&snap, &blob_id(&xd)).unwrap(), xd);
            assert_eq!(read_blob(&snap, &blob_id(&yd)).unwrap(), yd);
            assert_eq!(e.free_set().unwrap().reserved(), 0);
        };
        check(&e);
        check_structure(&e);
        drop(e);
        db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let e = Engine::open(&db).unwrap().0;
        check(&e);
        check_structure(&e);
    }

    /// An upload whose sync fails fails the store and yields no ticket,
    /// so nothing names bytes that may never have reached the device. A
    /// restart reads whatever the page cache kept, links nothing, and
    /// recovers through any crash after.
    #[test]
    fn a_failed_upload_sync_fails_the_store() {
        let s = sim(66);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let data = blob_bytes(50_000, 4);
        let mut u = db.begin_upload(50_000, &blob_id(&data), 60_000).unwrap();
        u.write(&data).unwrap();
        s.fail_next_sync().unwrap();
        assert!(matches!(u.end(), Err(Error::Io(_))));
        assert!(db.failed() && e.failed());
        assert_eq!(e.run_group(&[]).err(), Some(Error::Failed));
        assert_eq!(
            db.begin_upload(1, &[1; 32], 1000).err(),
            Some(Error::Failed)
        );
        drop(e);
        for fate in [None, Some(Fate::Garbage)] {
            if let Some(f) = fate {
                s.crash_with(|_| f).unwrap();
            }
            let db = new_db(&s, FRAMES, &clock);
            let (e, _) = Engine::open(&db).unwrap();
            assert!(e.tree_info(BLOBS).unwrap().is_none());
            assert_eq!(user_trees(dump(&e)), model);
            check_structure(&e);
            assert_eq!(e.free_set().unwrap().reserved(), 0);
        }
    }

    /// Recovery reserves every extent the log links before replay
    /// allocates: an extent the checkpoint holds live is damage.
    #[test]
    fn recovery_reserves_linked_extents() {
        for live in [false, true] {
            let s = sim(67);
            let clock = SimClock::new(1);
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
            let mut model = new_model();
            big_groups(&mut e, 2, &mut model);
            e.checkpoint().unwrap();
            let start = if live {
                e.published().directory.ptr.address
            } else {
                e.free_set().unwrap().blocks() - 1
            };
            let run = crate::blob::Run { start, blocks: 1 }.encode();
            let ops = [
                Op::TreeNew {
                    tree: BLOBS,
                    kind: 0,
                },
                Op::BlobLink {
                    id: &[5; 32],
                    length: 100,
                    runs: &run,
                    hashes: &[0; 16],
                },
                Op::BlobRef {
                    id: &[5; 32],
                    delta: 1,
                },
            ];
            let seal = Seal {
                lsn: e.next_lsn,
                prev: e.chain,
                store_epoch: e.superblock().store_epoch,
                first_seq: e.commit_seq() + 1,
                now_ms: e.published().now_ms,
            };
            let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
            g.encode(&TxnRecord { ops: &ops }).unwrap();
            let (entry, _) = g.seal(&seal).unwrap();
            e.ring.write(e.store().storage(), seal.lsn, entry).unwrap();
            s.sync().unwrap();
            drop(e);
            let db = new_db(&s, FRAMES, &clock);
            let opened = Engine::open(&db);
            if live {
                assert!(matches!(
                    opened,
                    Err(Error::Corrupt(c)) if c.what == "blob extent not free"
                ));
            } else {
                let (e, _) = opened.unwrap();
                let b = blob_head_of(&e, &[5; 32]).unwrap();
                assert_eq!((b.refs, b.runs()[0].start), (1, start));
                check_structure(&e);
                assert_eq!(e.free_set().unwrap().reserved(), 0);
            }
        }
    }

    /// A checkpointed store whose log then holds three entries. With
    /// `rows`, the store holds that many rows of 1,200 bytes, six a leaf,
    /// and the first entry rewrites a row in each of 100 leaves, more
    /// than a quarter of [`FRAMES`] unsealed, so that the next entries
    /// replay in a group of their own.
    struct Logged {
        s: SimStorage,
        model: Model,
        ring: crate::log::Ring,
        /// Where copy A of each entry starts, and its seal.
        entries: Vec<(u64, Seal)>,
        blocks: u64,
    }

    fn logged(seed: u64, rows: u32) -> Logged {
        let s = sim(seed);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        for i in 0..rows / 60 {
            let ops = (i * 60..(i + 1) * 60)
                .map(|k| O::Put(16, k.to_be_bytes().to_vec(), vec![9; 1_200]))
                .collect();
            commit_one(&mut e, &mut model, ops);
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        e.checkpoint().unwrap();
        let first: Vec<O> = if rows == 0 {
            vec![O::Put(16, b"a".to_vec(), vec![1; 99])]
        } else {
            let k = |i: u32| (6 * i).to_be_bytes().to_vec();
            (0..100).map(|i| O::Put(16, k(i), vec![8; 1_200])).collect()
        };
        let ring = e.ring;
        let mut entries = vec![];
        let row = |k: &[u8]| vec![O::Put(16, k.to_vec(), vec![2; 99])];
        for ops in [first, row(b"b"), row(b"c")] {
            let seal = Seal {
                lsn: e.next_lsn,
                prev: e.chain,
                store_epoch: e.superblock().store_epoch,
                first_seq: e.commit_seq() + 1,
                now_ms: e.published().now_ms,
            };
            let at = e.superblock().log_first * BLOCK64 + seal.lsn % ring.bytes();
            entries.push((at, seal));
            commit_one(&mut e, &mut model, ops);
        }
        let blocks = e.free_set().unwrap().blocks();
        drop(e);
        Logged {
            s,
            model,
            ring,
            entries,
            blocks,
        }
    }

    /// `ops` as the entry `seal` seals.
    fn sealed_as(seal: &Seal, ops: &[Op<'_>]) -> Vec<u8> {
        let mut g = GroupBuf::new(&td_alloc::Alloc::new(usize::MAX)).unwrap();
        g.encode(&TxnRecord { ops }).unwrap();
        g.seal(seal).unwrap().0.to_vec()
    }

    /// A valid entry of `seal`'s that is not the one logged there.
    fn other_than(seal: &Seal) -> Vec<u8> {
        let ops = [Op::Put {
            tree: 16,
            key: b"z",
            value: &[3; 99],
        }];
        sealed_as(seal, &ops)
    }

    /// What [`Twisted`] reads in place of an entry.
    enum Twist {
        /// Neither copy reads.
        Fail,
        /// Both copies read as this other entry.
        Other(Vec<u8>),
    }

    /// Storage whose log entry at copy A's `at` reads as `twist` in the
    /// first open's pass two only: from the second read of copy B's
    /// first sector, pass one's being the first, to the third.
    struct Twisted<'a> {
        s: &'a SimStorage,
        at: u64,
        ring: u64,
        b_reads: AtomicU64,
        twist: Twist,
    }

    impl Storage for Twisted<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), crate::io::IoError> {
            let b = self.at + self.ring;
            if offset == b {
                self.b_reads.fetch_add(1, SeqCst);
            }
            if self.b_reads.load(SeqCst) != 2 {
                return self.s.read_at(buf, offset);
            }
            match &self.twist {
                Twist::Fail if offset == b || offset == self.at => {
                    let injected = crate::io::IoKind::Injected;
                    Err(crate::io::IoError::new(IoOp::Read, injected))
                }
                Twist::Fail => self.s.read_at(buf, offset),
                Twist::Other(t) => {
                    self.s.read_at(buf, offset)?;
                    for (i, x) in buf.iter_mut().enumerate() {
                        let p = offset + i as u64;
                        for base in [self.at, b] {
                            if let Some(&y) = p.checked_sub(base).and_then(|d| t.get(d as usize)) {
                                *x = y;
                            }
                        }
                    }
                    Ok(())
                }
            }
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.s.write_at(buf, offset)
        }
        fn sync(&self) -> Result<(), crate::io::IoError> {
            self.s.sync()
        }
        fn size(&self) -> Result<u64, crate::io::IoError> {
            self.s.size()
        }
        fn extend_to(&self, n: u64) -> Result<(), crate::io::IoError> {
            self.s.extend_to(n)
        }
    }

    fn twisted(l: &Logged, entry: usize, twist: Twist) -> Twisted<'_> {
        Twisted {
            s: &l.s,
            at: l.entries[entry].0,
            ring: l.ring.bytes(),
            b_reads: AtomicU64::new(0),
            twist,
        }
    }

    /// Open `l`'s store afresh: what it holds is `l`'s model, with no
    /// log left to replay.
    fn reopens(l: &Logged) {
        let clock = SimClock::new(1);
        let db = new_db(&l.s, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!(report.entries_replayed, 0);
        assert_eq!(dump(&e), l.model);
        check_structure(&e);
    }

    /// Pass two applies only the entries pass one read, by their
    /// checksums: a valid entry in the place of the first, a middle or
    /// the last between the passes is a changed log, and nothing of it
    /// applies; the open again on the same `Db` replays the log as it
    /// is, in one group.
    #[test]
    fn an_entry_other_than_pass_ones_is_a_changed_log() {
        for i in 0..3 {
            let l = logged(85 + i as u64, 0);
            let t = twisted(&l, i, Twist::Other(other_than(&l.entries[i].1)));
            let clock = SimClock::new(1);
            let db = new_db(&t, FRAMES, &clock);
            assert_eq!(Engine::open(&db).err(), Some(Error::LogChanged), "{i}");
            let (e, report) = Engine::open(&db).unwrap();
            assert_eq!((report.entries_replayed, report.groups_replayed), (3, 1));
            drop(e);
            reopens(&l);
        }
    }

    /// Consecutive entries replay as one writer group. A group of
    /// several that fails, for a read here, is discarded and its entries
    /// replayed one a group, then grouping goes on.
    #[test]
    fn a_failed_replay_group_replays_its_entries_alone() {
        let l = logged(88, 0);
        let t = twisted(&l, 1, Twist::Fail);
        let clock = SimClock::new(1);
        let db = new_db(&t, FRAMES, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.groups_replayed), (3, 3));
        drop(e);
        reopens(&l);
    }

    /// One group holds entries that pin no more than a writer group
    /// would; an entry that then does not fit beside the group fails it,
    /// and its entries replay again one a group, as their writer, with a
    /// larger cache, committed them.
    #[test]
    fn replay_groups_entries_and_takes_them_alone_when_they_do_not_fit() {
        let clock = SimClock::new(1);
        // Keys six apart are in leaves of their own.
        let written = || {
            let mut l = logged(69, 3_200);
            let db = new_db(&l.s, 2_048, &clock);
            let (mut e, _) = Engine::open(&db).unwrap();
            e.checkpoint().unwrap();
            // One transaction rewrites 100 leaves, the next 425: each
            // pins its leaves and their parents unsealed.
            for keys in [0..100u32, 100..525] {
                let k = |i: u32| (6 * i).to_be_bytes().to_vec();
                let ops = keys.map(|i| O::Put(16, k(i), vec![i as u8; 1_200]));
                commit_one(&mut e, &mut l.model, ops.collect());
            }
            drop(e);
            l
        };
        // A cache that holds them both: one group.
        let l = written();
        let db = new_db(&l.s, 2_048, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.groups_replayed), (2, 1));
        assert_eq!(dump(&e), l.model);
        drop(e);
        reopens(&l);
        // 480 frames: the first leaves the group open, under a quarter
        // pinned, and the second does not fit beside it, only alone.
        let l = written();
        let db = new_db(&l.s, 480, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.groups_replayed), (2, 2));
        assert_eq!(dump(&e), l.model);
        drop(e);
        reopens(&l);
    }

    /// Replay pins an entry's overflow pages until its group seals: a
    /// group whose next entry does not fit, and so presses the cache
    /// before it fails, never wrote them, and its entries replayed one
    /// a group write each block once between syncs.
    #[test]
    fn a_failed_replay_group_never_wrote_its_overflow_pages() {
        let clock = SimClock::new(1);
        let mut l = logged(72, 3_200);
        let db = new_db(&l.s, 2_048, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        e.checkpoint().unwrap();
        // The first rewrites 70 leaves and puts four values in overflow
        // pages, under a quarter of 480 frames; the next rewrites 410
        // leaves, which fit alone but not beside it.
        let k = |i: u32| (6 * i).to_be_bytes().to_vec();
        let mut first: Vec<O> = (0..70u32)
            .map(|i| O::Put(16, k(i), vec![i as u8; 1_200]))
            .collect();
        for b in 0..4u8 {
            first.push(O::Put(16, vec![0xff, b, 0, 0, 1], blob_bytes(VALUE_MAX, b)));
        }
        commit_one(&mut e, &mut l.model, first);
        let ops = (70..480u32).map(|i| O::Put(16, k(i), vec![i as u8; 1_200]));
        commit_one(&mut e, &mut l.model, ops.collect());
        drop(e);
        let rewrites = l.s.stats().unwrap().unsynced_rewrites;
        let db = new_db(&l.s, 480, &clock);
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.groups_replayed), (2, 2));
        // The group of both failed before it sealed, once.
        assert_eq!(e.discards, 1);
        assert_eq!(l.s.stats().unwrap().unsynced_rewrites, rewrites);
        assert_eq!(dump(&e), l.model);
        drop(e);
        reopens(&l);
    }

    /// Entries whose blob links together pass a group's blob runs, which
    /// the free set refuses as `Invalid` and replay reads as damage,
    /// replay in groups that hold them: 600 links end a group before the
    /// next entry, and 500 do not, so the next entry's links fail the
    /// group part way, its runs go back to reserved, and both entries
    /// replay alone.
    #[test]
    fn replay_groups_end_before_blob_runs_they_cannot_link() {
        for (seed, first) in [(70, 600), (71, 500)] {
            let s = sim(seed);
            let clock = SimClock::new(1);
            let db = new_db(&s, FRAMES, &clock);
            let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
            e.checkpoint().unwrap();
            let top = e.free_set().unwrap().blocks();
            let links = first + 600;
            let ids: Vec<[u8; 32]> = (0..links as u32)
                .map(|i| {
                    let mut id = [0; 32];
                    id[..4].copy_from_slice(&i.to_be_bytes());
                    id
                })
                .collect();
            let runs: Vec<[u8; RUN_LEN]> = (0..links as u64)
                .map(|i| {
                    let start = top - 1 - i;
                    crate::blob::Run { start, blocks: 1 }.encode()
                })
                .collect();
            let (mut lsn, mut prev, mut seq) = (e.next_lsn, e.chain, e.commit_seq());
            // Two entries, each within a group's 1,024 runs.
            for range in [0..first, first..links] {
                let mut ops = vec![];
                if range.start == 0 {
                    ops.push(Op::TreeNew {
                        tree: BLOBS,
                        kind: 0,
                    });
                }
                for i in range {
                    ops.push(Op::BlobLink {
                        id: &ids[i],
                        length: 100,
                        runs: &runs[i],
                        hashes: &[0; 16],
                    });
                    ops.push(Op::BlobRef {
                        id: &ids[i],
                        delta: 1,
                    });
                }
                let seal = Seal {
                    lsn,
                    prev,
                    store_epoch: e.superblock().store_epoch,
                    first_seq: seq + 1,
                    now_ms: e.published().now_ms,
                };
                let entry = sealed_as(&seal, &ops);
                let h = crate::log::verify(&entry).unwrap();
                e.ring.write(e.store().storage(), lsn, &entry).unwrap();
                (lsn, prev, seq) = (entry_end(&h).unwrap(), h.checksum, h.last_seq());
            }
            s.sync().unwrap();
            drop(e);
            let db = new_db(&s, FRAMES, &clock);
            let (e, report) = Engine::open(&db).unwrap();
            assert_eq!((report.entries_replayed, report.groups_replayed), (2, 2));
            for (i, id) in ids.iter().enumerate() {
                let b = blob_head_of(&e, id).unwrap();
                assert_eq!((b.refs, b.runs()[0].start), (1, top - 1 - i as u64));
            }
            assert_eq!(e.free_set().unwrap().reserved(), 0);
            check_structure(&e);
        }
    }

    /// [`Engine::open`]'s steps over `db` to its recovery, its engine kept
    /// until then and its sealing failed once when `seal_fault`: what
    /// recovery answered, and the blocks of the store's `blocks` the
    /// cache then held dirty.
    fn recovery<S: Storage + Copy, C: Clock>(
        db: &Db<S, C>,
        blocks: u64,
        seal_fault: bool,
    ) -> (Result<RecoveryReport, Error>, Vec<u64>) {
        let attached = db.attach().unwrap();
        let cache = db.cache();
        let (store, free, slot) = Store::prepare_open(
            cache.admission(),
            *cache.storage(),
            db.layout(),
            db.max_blocks(),
            db.expect_blocks(),
        )
        .unwrap();
        let mut engine = Engine::assemble(db, attached, store, free.capacity()).unwrap();
        let mut sums = engine.log_sums().unwrap();
        let repaired = engine.store.repair(slot).unwrap();
        db.install_free(free).unwrap();
        engine.publish_log_start().unwrap();
        engine.seal_fault = seal_fault;
        let r = engine.recover(repaired, &mut sums);
        let dirty = (0..blocks).filter(|&b| cache.unwritten_at(b)).collect();
        drop(engine);
        assert_eq!((cache.dirty(), cache.unsealed()), (0, 0));
        (r, dirty)
    }

    /// A replay group of several entries that fails once it has begun to
    /// seal, its sealed pages written out early as evictions write them,
    /// fails the open: its entries applied again alone would write those
    /// blocks again before a sync. The next open syncs before it writes.
    #[test]
    fn a_replay_group_failing_as_it_seals_fails_the_open() {
        let l = logged(89, 0);
        let clock = SimClock::new(1);
        let db = new_db(&l.s, FRAMES, &clock);
        let rewrites = || l.s.stats().unwrap().unsynced_rewrites;
        let before = rewrites();
        let (r, _) = recovery(&db, l.blocks, true);
        assert_eq!(
            (r.err(), rewrites()),
            (Some(Error::Busy(BUSY_CACHE)), before)
        );
        let (e, report) = Engine::open(&db).unwrap();
        assert_eq!((report.entries_replayed, report.groups_replayed), (3, 1));
        assert_eq!(rewrites(), before);
        drop(e);
        reopens(&l);
    }

    /// Write `fill` over each of `blocks`.
    fn mark(s: &SimStorage, blocks: &[u64], fill: u8) {
        for &b in blocks {
            s.write_at(&[fill; BLOCK], b * BLOCK64).unwrap();
        }
        s.sync().unwrap();
    }

    /// Those of `blocks` that no longer hold only `fill`.
    fn unmarked(s: &SimStorage, blocks: &[u64], fill: u8) -> Vec<u64> {
        let mut got = [0u8; BLOCK];
        let mut read = |b: u64| s.read_at(&mut got, b * BLOCK64).map(|()| got);
        let changed = |b: &u64| read(*b).unwrap().iter().any(|&x| x != fill);
        blocks.iter().copied().filter(changed).collect()
    }

    /// An open that fails `LogChanged` after sealing a replay group
    /// leaves no dirty page once its engine is gone: an open again
    /// whose log, read otherwise, links one of that group's blocks as a
    /// blob extent writes nothing over the blob.
    #[test]
    fn a_failed_opens_pages_never_land_on_a_blob_the_next_open_links() {
        let l = logged(81, 600);
        let seal = l.entries[2].1;
        let t = twisted(&l, 2, Twist::Other(other_than(&seal)));
        let clock = SimClock::new(1);
        let db = new_db(&t, FRAMES, &clock);
        let (r, dirty) = recovery(&db, l.blocks, false);
        assert_eq!(r.err(), Some(Error::LogChanged));
        // A page of the group the failed open sealed; the third entry
        // now links its block, which the blob's upload wrote.
        let x = dirty[0];
        mark(&l.s, &[x], 0x5a);
        let id = [7; 32];
        let run = crate::blob::Run {
            start: x,
            blocks: 1,
        }
        .encode();
        let ops = [
            Op::TreeNew {
                tree: BLOBS,
                kind: 0,
            },
            Op::BlobLink {
                id: &id,
                length: 100,
                runs: &run,
                hashes: &[0; 16],
            },
            Op::BlobRef { id: &id, delta: 1 },
        ];
        l.ring
            .write(&l.s, seal.lsn, &sealed_as(&seal, &ops))
            .unwrap();
        l.s.sync().unwrap();
        drop(Engine::open(&db).unwrap());
        assert_eq!(unmarked(&l.s, &[x], 0x5a), Vec::<u64>::new());
    }

    /// A view of the checkpoint after an open that failed having sealed
    /// a replay group, reading more than the cache holds, writes none of
    /// that group's pages.
    #[test]
    fn a_view_after_a_failed_open_writes_none_of_its_pages() {
        let l = logged(82, 3_000);
        let t = twisted(&l, 2, Twist::Other(other_than(&l.entries[2].1)));
        let clock = SimClock::new(1);
        let db = new_db(&t, FRAMES, &clock);
        let (r, dirty) = recovery(&db, l.blocks, false);
        assert_eq!(r.err(), Some(Error::LogChanged));
        assert!(dirty.len() > 100, "{}", dirty.len());
        mark(&l.s, &dirty, 0x5a);
        let sb = crate::superblock::select(&l.s).unwrap().superblock;
        let snap = db.view(&sb).unwrap();
        Model::of(&snap, &budget()).unwrap();
        drop(snap);
        assert_eq!(unmarked(&l.s, &dirty, 0x5a), Vec::<u64>::new());
    }

    /// Storage that reads and writes `a` until `reset`, then `b`.
    struct Switch<'a> {
        a: &'a SimStorage,
        b: &'a SimStorage,
        reset: AtomicBool,
    }

    impl Switch<'_> {
        fn now(&self) -> &SimStorage {
            if self.reset.load(SeqCst) {
                self.b
            } else {
                self.a
            }
        }
    }

    impl Storage for Switch<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.now().read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.now().write_at(buf, offset)
        }
        fn sync(&self) -> Result<(), crate::io::IoError> {
            self.now().sync()
        }
        fn size(&self) -> Result<u64, crate::io::IoError> {
            self.now().size()
        }
        fn extend_to(&self, n: u64) -> Result<(), crate::io::IoError> {
            self.now().extend_to(n)
        }
    }

    /// Commit `ops` as one transaction of its own group, on any storage.
    fn commit_plain<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, ops: &[O]) {
        let ops = tree_ops(ops);
        let program = Ops {
            ops: &ops,
            blobs: &[],
            result: &[],
        };
        let t = Request::Txn(TxnRequest {
            program: &program,
            request: &[9],
            ..plain(e)
        });
        committed(&e.run_group(&[t]).unwrap());
    }

    /// An engine dropped with groups no checkpoint wrote leaves no dirty
    /// page: an engine created on its `Db` over storage reset to empty
    /// writes none of them.
    #[test]
    fn an_engine_dropped_unwritten_leaves_nothing_for_the_next_to_write() {
        let (a, b) = (sim(83), SimStorage::new(0, 64 << 20, 84).unwrap());
        let sw = Switch {
            a: &a,
            b: &b,
            reset: AtomicBool::new(false),
        };
        let clock = SimClock::new(1);
        let db = new_db(&sw, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        commit_plain(&mut e, &[O::New(16, 0)]);
        e.checkpoint().unwrap();
        for i in 0..4u32 {
            let ops: Vec<O> = (i * 60..(i + 1) * 60)
                .map(|k| O::Put(16, k.to_be_bytes().to_vec(), vec![9; 1_200]))
                .collect();
            commit_plain(&mut e, &ops);
        }
        let blocks = e.free_set().unwrap().blocks();
        let dirty: Vec<u64> = (0..blocks)
            .filter(|&b| db.cache().unwritten_at(b))
            .collect();
        assert!(dirty.len() > 10, "{}", dirty.len());
        drop(e);
        sw.reset.store(true, SeqCst);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        mark(&b, &dirty, 0x5a);
        e.checkpoint().unwrap();
        let free = e.free_set().unwrap();
        let unused: Vec<u64> = dirty
            .iter()
            .copied()
            .filter(|&x| !free.is_live(x))
            .collect();
        drop(free);
        assert!(!unused.is_empty());
        assert_eq!(unmarked(&b, &unused, 0x5a), Vec::<u64>::new());
    }

    /// Uploading, linking, reading, unlinking and their checkpoints
    /// allocate nothing after open.
    #[test]
    fn blob_paths_do_not_allocate() {
        let s = SimStorage::with_admission(0, 16 << 20, 68, td_alloc::Alloc::new(8)).unwrap();
        let clock = SimClock::new(1);
        let memory = crate::cache::tests::setup_budget();
        let db = new_db_in(&memory, &s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let datas: Vec<Vec<u8>> = (0..6)
            .map(|i| blob_bytes(90_000 + i * 7_000, i as u8))
            .collect();
        let ids: Vec<[u8; 32]> = datas.iter().map(|d| blob_id(d)).collect();
        let mut buf = vec![0u8; crate::blob::MAX_READ];
        let removes: Vec<[BlobChange; 1]> =
            ids.iter().map(|id| [BlobChange::Remove(*id)]).collect();
        let base = plain(&e);
        crate::cache::tests::exhaust_setup(&memory);
        let held = memory.used();
        for (i, d) in datas.iter().enumerate() {
            let mut u = db.begin_upload(d.len() as u64, &ids[i], 60_000).unwrap();
            for f in d.chunks(crate::blob::MAX_FRAME) {
                u.write(f).unwrap();
            }
            let ticket = u.end().unwrap();
            let add = [BlobChange::Add(ticket.add())];
            let t = TxnRequest {
                program: &Ops {
                    ops: &[],
                    blobs: &add,
                    result: &[],
                },
                ..base
            };
            let o = e.run_group(&[Request::Txn(t)]).unwrap();
            assert_eq!(o.committed, 1);
            let snap = e.snapshot().unwrap();
            let b = snap.blob(&ids[i]).unwrap().unwrap();
            assert_eq!(b.read(1000, &mut buf).unwrap(), d.len() - 1000);
            drop(snap);
            if i % 2 == 1 {
                let t = TxnRequest {
                    program: &Ops {
                        ops: &[],
                        blobs: &removes[i - 1],
                        result: &[],
                    },
                    ..base
                };
                assert_eq!(e.run_group(&[Request::Txn(t)]).unwrap().committed, 1);
                e.checkpoint().unwrap();
            }
            let _ = e.needs_checkpoint();
        }
        assert_eq!(memory.used(), held);
        check_structure(&e);
    }

    // ---- uploads beside the writer ----

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MidGroup {
        /// The ticket's deadline passes.
        Expire,
        /// The ticket is dropped.
        Drop,
        /// Another upload reserves all the space it may.
        Reserve,
    }

    type SimUpload<'a> = crate::blob::Upload<'a, &'a SimStorage, &'a SimClock>;

    /// The largest upload `db` admits now, held.
    fn reserve_all<'a>(db: &'a SimDb<'a>) -> Option<SimUpload<'a>> {
        let (mut lo, mut hi) = (0, db.free_set().unwrap().available());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            match db.begin_upload(mid * BLOCK64, &[0xEE; 32], 60_000) {
                Ok(u) => {
                    drop(u);
                    lo = mid;
                }
                Err(Error::Space | Error::Busy(_)) => hi = mid - 1,
                Err(e) => panic!("{e:?}"),
            }
        }
        (lo > 0).then(|| db.begin_upload(lo * BLOCK64, &[0xEE; 32], 60_000).unwrap())
    }

    /// One group of a member linking a ticket beside a row, one that
    /// changes trees and then is refused (`Busy`: it outgrows the
    /// cache), so the group is discarded and re-applied, and one more
    /// row; `act` happens at guarded operation `at`. The store never
    /// fails. Returns the group's guarded operations.
    fn group_with(act: MidGroup, at: u64) -> u64 {
        let s = sim(70);
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let held = std::sync::Mutex::new(None);
        let other: std::sync::Mutex<Option<SimUpload<'_>>> = std::sync::Mutex::new(None);
        let hook = |n: u64| {
            if n != at {
                return;
            }
            match act {
                MidGroup::Expire => clock.advance_ms(2000),
                MidGroup::Drop => drop(held.lock().unwrap().take()),
                MidGroup::Reserve => *other.lock().unwrap() = reserve_all(&db),
            }
        };
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, (16..28).map(|t| O::New(t, 0)).collect());
        let data = blob_bytes(70_000, 3);
        let id = blob_id(&data);
        let ticket = {
            let mut u = db.begin_upload(70_000, &id, 1000).unwrap();
            for f in data.chunks(crate::blob::MAX_FRAME) {
                u.write(f).unwrap();
            }
            u.end().unwrap()
        };
        let add = [BlobChange::Add(ticket.add())];
        *held.lock().unwrap() = Some(ticket);
        e.set_hook(&hook);
        // Rows in twelve trees: the directory updates it owes make its
        // last checks count on more than an upload's own floor.
        let a: Vec<Op<'_>> = (16..28)
            .map(|tree| Op::Put {
                tree,
                key: b"a",
                value: b"1",
            })
            .collect();
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let c = [Op::Put {
            tree: 16,
            key: b"c",
            value: b"3",
        }];
        let discards = e.discards;
        let o = e
            .run_group(&[
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &a,
                        blobs: &add,
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &huge,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &c,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
            ])
            .unwrap_or_else(|err| panic!("{act:?} at {at}: {err:?}"));
        let guards = e.guards;
        assert!(!e.failed && !db.failed(), "{act:?} at {at}");
        let r = o.results();
        // Space an upload took may refuse the later members instead.
        let space = Outcome::Rejected(Error::Space);
        let cache = if matches!(r[0], Outcome::Committed(_)) {
            Outcome::Rejected(Error::Busy(BUSY_TXN_CACHE))
        } else {
            Outcome::Aborted(Abort::Footprint { call: 0 })
        };
        assert!(
            r[1] == cache || (act == MidGroup::Reserve && r[1] == space),
            "{act:?} at {at}: {r:?}"
        );
        assert!(
            matches!(r[2], Outcome::Committed(_)) || (act == MidGroup::Reserve && r[2] == space),
            "{act:?} at {at}: {r:?}"
        );
        assert!(e.discards > discards || r[1] == space, "{act:?} at {at}");
        let linked = matches!(r[0], Outcome::Committed(_));
        if !linked {
            // Only before the first pass took the ticket.
            let want = match act {
                MidGroup::Drop => Error::Invalid("blob ticket spent or released"),
                MidGroup::Reserve => Error::Space,
                MidGroup::Expire => panic!("expired at {at}: {:?}", r[0]),
            };
            assert_eq!(r[0], Outcome::Rejected(want), "{act:?} at {at}");
        }
        let snap = e.snapshot().unwrap();
        match snap.blob(&id).unwrap() {
            Some(b) => {
                assert!(linked);
                assert_eq!(b.refs(), 1);
                assert_eq!(read_blob(&snap, &id).unwrap(), data);
            }
            None => assert!(!linked),
        }
        drop(snap);
        // A ticket dropped mid-group goes when the group ends.
        if act == MidGroup::Drop && at < guards {
            assert_eq!(db.uploads_in_progress().unwrap(), 0, "at {at}");
        }
        drop(other.lock().unwrap().take());
        drop(held.lock().unwrap().take());
        assert_eq!(db.uploads_in_progress().unwrap(), 0);
        check_structure(&e);
        assert_nothing_leaked(&mut e);
        guards
    }

    /// `act` at every guarded operation of the linking member's first
    /// pass, the refused member's last ones, and the re-applied group.
    fn mid_group(act: MidGroup) {
        let total = group_with(act, u64::MAX);
        assert!(total > 100, "{total}");
        for at in (0..30).chain(total - 30..total) {
            group_with(act, at);
        }
    }

    /// A ticket whose deadline passes while its group runs is judged at
    /// the group's time, the first time and when re-applied.
    #[test]
    fn a_ticket_expiring_mid_group_does_not_fail_the_store() {
        mid_group(MidGroup::Expire);
    }

    /// A ticket dropped while its group runs is held until the group
    /// ends, so a re-applied member finds it.
    #[test]
    fn a_ticket_dropped_mid_group_does_not_fail_the_store() {
        mid_group(MidGroup::Drop);
    }

    /// An upload that reserves all it may while a group runs leaves
    /// what the group's checks counted on, so the re-applied group
    /// fits.
    #[test]
    fn an_upload_reserving_mid_group_does_not_fail_the_store() {
        mid_group(MidGroup::Reserve);
    }

    /// The largest upload a store admits can still be linked beside a
    /// row: an upload leaves what its manifest and the row need.
    #[test]
    fn the_largest_upload_admitted_can_be_linked() {
        let s = sim(76);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let blocks = reserve_all(&db)
            .unwrap()
            .extents()
            .iter()
            .map(|r| u64::from(r.blocks))
            .sum::<u64>();
        let data = blob_bytes((blocks * BLOCK64) as usize, 5);
        let ticket = upload(&db, &data).unwrap();
        let add = adds(std::slice::from_ref(&ticket));
        let put = [Op::Put {
            tree: 16,
            key: b"k",
            value: b"v",
        }];
        let t = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &add,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        drop(ticket);
        check_structure(&e);
    }

    /// An upload no longer writes once its engine is gone: not after
    /// the store reopened and another blob took its extents, which
    /// stay intact.
    #[test]
    fn an_upload_does_not_outlive_its_engine() {
        let s = sim(72);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let e = Engine::create(&db, &options(4 << 20)).unwrap();
        let a = blob_bytes(40_000, 1);
        let mut u = db.begin_upload(40_000, &blob_id(&a), 60_000).unwrap();
        let runs: Vec<(u64, u32)> = u.extents().iter().map(|r| (r.start, r.blocks)).collect();
        u.write(&a[..8192]).unwrap();
        drop(e);
        let expired = Err(Error::Invalid("blob upload expired"));
        assert_eq!(u.write(&a[8192..16_384]), expired);
        assert_eq!(
            db.begin_upload(1, &[1; 32], 1000).err(),
            Some(Error::Invalid("store not open"))
        );
        let (mut e, _) = Engine::open(&db).unwrap();
        let g = blob_bytes(40_000, 2);
        let ticket = upload(&db, &g).unwrap();
        let add = adds(std::slice::from_ref(&ticket));
        let t = TxnRequest {
            program: &Ops {
                ops: &[],
                blobs: &add,
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        let head = blob_head_of(&e, &blob_id(&g)).unwrap();
        let got: Vec<(u64, u32)> = head.runs().iter().map(|r| (r.start, r.blocks)).collect();
        assert_eq!(got, runs, "the same extents");
        assert_eq!(u.write(&a[16_384..24_576]), expired);
        assert_eq!(u.end().err(), Some(Error::Invalid("blob upload expired")));
        assert_eq!(read_blob(&e.snapshot().unwrap(), &blob_id(&g)).unwrap(), g);
        drop(ticket);
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// An upload writing keeps its extents: a sweep past its deadline
    /// passes it by, so no other upload is given them, and an engine
    /// that detaches waits for the write to end.
    #[test]
    fn a_write_in_flight_keeps_its_extents() {
        let s = sim(73);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut u = db.begin_upload(40_000, &[3; 32], 1000).unwrap();
        u.hold_in_flight().unwrap();
        clock.advance_ms(2000);
        // Its deadline passed: this upload's sweep would give it back.
        let v = db.begin_upload(40_000, &[4; 32], 60_000).unwrap();
        let blocks = |x: &SimUpload<'_>| -> Vec<u64> {
            x.extents()
                .iter()
                .flat_map(|r| r.start..r.start + u64::from(r.blocks))
                .collect()
        };
        let (ub, vb) = (blocks(&u), blocks(&v));
        assert!(ub.iter().all(|b| !vb.contains(b)), "{ub:?} {vb:?}");
        {
            let free = e.free_set().unwrap();
            assert!(ub.iter().all(|&b| free.is_reserved(b)));
        }
        drop(v);
        let done = AtomicBool::new(false);
        std::thread::scope(|sc| {
            let h = sc.spawn(|| {
                db.uploads_reset().unwrap();
                done.store(true, SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!done.load(SeqCst), "the reset waits for the write");
            u.end_in_flight();
            h.join().unwrap();
        });
        assert!(done.load(SeqCst));
        assert_eq!(
            u.write(&[0; 10]),
            Err(Error::Invalid("blob upload expired"))
        );
        drop(u);
        // Reset forgot the reservations; the engine's free set still
        // holds them until it is replaced.
        drop(e);
        let (mut e, _) = Engine::open(&db).unwrap();
        check_structure(&e);
        assert_nothing_leaked(&mut e);
    }

    /// Storage that pauses the first write after it is armed, handing
    /// control to another thread until that thread hands it back.
    struct Pause<'a> {
        s: &'a SimStorage,
        armed: AtomicBool,
        go: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        back: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Storage for Pause<'_> {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), crate::io::IoError> {
            self.s.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), crate::io::IoError> {
            if self.armed.swap(false, SeqCst) {
                self.go.lock().unwrap().send(()).unwrap();
                self.back.lock().unwrap().recv().unwrap();
            }
            self.s.write_at(buf, offset)
        }
        fn sync(&self) -> Result<(), crate::io::IoError> {
            self.s.sync()
        }
        fn size(&self) -> Result<u64, crate::io::IoError> {
            self.s.size()
        }
        fn extend_to(&self, new_size: u64) -> Result<(), crate::io::IoError> {
            self.s.extend_to(new_size)
        }
    }

    /// Every thread syncs one file description, and a writeback error
    /// is reported to the first sync after it. An upload's sync that
    /// fails while a group is being written takes that report, and the
    /// writer's own sync then succeeds: the group must still not be
    /// acknowledged. The other way round, after the writer's sync
    /// failed, an upload yields no ticket.
    #[test]
    fn a_sync_failure_on_any_thread_fails_every_syncer() {
        let s = sim(74);
        let clock = SimClock::new(1);
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let (back_tx, back_rx) = std::sync::mpsc::channel();
        let p = Pause {
            s: &s,
            armed: AtomicBool::new(false),
            go: std::sync::Mutex::new(go_tx),
            back: std::sync::Mutex::new(back_rx),
        };
        let db = Db::new(
            Cache::small(&p, FRAMES).unwrap(),
            &clock,
            &DbConfig::default(),
        )
        .unwrap();
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let new = [Op::TreeNew { tree: 16, kind: 0 }];
        let t = TxnRequest {
            program: &Ops {
                ops: &new,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(
            e.run_group(&[Request::Txn(t)]).unwrap().results()[0],
            Outcome::Committed(_)
        ));
        let data = blob_bytes(50_000, 1);
        let mut u = db.begin_upload(50_000, &blob_id(&data), 60_000).unwrap();
        u.write(&data).unwrap();
        let before = e.commit_seq();
        let put = [Op::Put {
            tree: 16,
            key: b"k",
            value: b"v",
        }];
        std::thread::scope(|sc| {
            let s = &s;
            sc.spawn(move || {
                go_rx.recv().unwrap();
                s.fail_next_sync().unwrap();
                assert!(matches!(u.end(), Err(Error::Io(_))));
                back_tx.send(()).unwrap();
            });
            // The group's first write is its log entry.
            p.armed.store(true, SeqCst);
            let t = TxnRequest {
                program: &Ops {
                    ops: &put,
                    blobs: &[],
                    result: &[],
                },
                ..plain(&e)
            };
            assert_eq!(e.run_group(&[Request::Txn(t)]).err(), Some(Error::Failed));
        });
        assert_eq!(e.commit_seq(), before);
        assert!(e.failed() && db.failed());
        drop(e);
        // The writer's sync fails; an upload after it yields nothing.
        let db = new_db(&s, FRAMES, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        let mut u = db.begin_upload(50_000, &blob_id(&data), 60_000).unwrap();
        u.write(&data).unwrap();
        s.fail_next_sync().unwrap();
        let t = TxnRequest {
            program: &Ops {
                ops: &put,
                blobs: &[],
                result: &[],
            },
            ..plain(&e)
        };
        assert!(matches!(e.run_group(&[Request::Txn(t)]), Err(Error::Io(_))));
        assert_eq!(u.end().err(), Some(Error::Failed));
    }

    /// Uploads on three threads, links, duplicates, unlinks, discarded
    /// groups and checkpoints on the writer's, and verified reads on two
    /// more: the store never fails, nothing is both live and reserved,
    /// the free set equals reachability, and every linked blob reads
    /// back verified, through a reopen.
    #[test]
    fn uploads_links_and_reads_on_many_threads() {
        let s = SimStorage::new(0, 16 << 20, 75).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let linked: std::sync::Mutex<Vec<[u8; 32]>> = std::sync::Mutex::new(Vec::new());
        let stop = AtomicBool::new(false);
        let reads = AtomicU64::new(0);
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let mut refs: BTreeMap<[u8; 32], u64> = BTreeMap::new();
        let (tx, rx) = std::sync::mpsc::channel();
        // Stops the readers however the scope ends, a writer's panic
        // included.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        std::thread::scope(|sc| {
            // Moved in, so a writer's panic drops it, and the tickets
            // it holds, before the scope waits on the uploaders.
            let rx = rx;
            let _stop = Stop(&stop);
            for t in 0..3u8 {
                let (tx, db) = (tx.clone(), &db);
                sc.spawn(move || {
                    let mut rng = Rng::new(100 + u64::from(t));
                    for i in 0..24u8 {
                        let data = if i % 6 == 5 {
                            blob_bytes(30_000, 200)
                        } else {
                            blob_bytes(rng.below(150_000) as usize, t * 40 + i)
                        };
                        // Every upload slot is held by a ticket the
                        // writer has yet to link, which it will: wait,
                        // so that how many link is not the scheduler's.
                        let r = loop {
                            match upload(db, &data) {
                                Err(Error::Busy("uploads")) => {
                                    std::thread::sleep(std::time::Duration::from_micros(100))
                                }
                                r => break r,
                            }
                        };
                        match r {
                            Ok(ticket) => tx.send(ticket).unwrap(),
                            Err(Error::Space | Error::Busy(_)) => std::thread::yield_now(),
                            Err(e) => panic!("{e:?}"),
                        }
                    }
                });
            }
            drop(tx);
            for _ in 0..2 {
                let (db, linked, stop, reads) = (&db, &linked, &stop, &reads);
                sc.spawn(move || {
                    use td_primitives::sha::{Digest, Sha256};
                    let mut buf = vec![0u8; crate::blob::MAX_READ];
                    while !stop.load(SeqCst) {
                        let ids = linked.lock().unwrap().clone();
                        let Ok(snap) = db.snapshot() else { continue };
                        for id in ids.iter().rev().take(6) {
                            let Some(b) = snap.blob(id).unwrap() else {
                                continue;
                            };
                            let mut h = Sha256::new();
                            let mut at = 0;
                            while at < b.len() {
                                let n = b.read(at, &mut buf).unwrap();
                                h.update(&buf[..n]);
                                at += n as u64;
                            }
                            assert_eq!(h.finalize()[..], id[..]);
                            reads.fetch_add(1, SeqCst);
                        }
                    }
                });
            }
            let mut groups = 0u32;
            let mut rng = Rng::new(9);
            while let Ok(first) = rx.recv() {
                let mut batch = vec![first];
                while batch.len() < 4 {
                    match rx.try_recv() {
                        Ok(t) => batch.push(t),
                        Err(_) => break,
                    }
                }
                groups += 1;
                let adds: Vec<[BlobChange; 1]> =
                    batch.iter().map(|t| [BlobChange::Add(t.add())]).collect();
                let held: Vec<[u8; 32]> = refs.keys().copied().collect();
                let remove = (groups.is_multiple_of(3) && !held.is_empty()).then(|| {
                    [BlobChange::Remove(
                        held[rng.below(held.len() as u64) as usize],
                    )]
                });
                let base = plain(&e);
                let mut progs: Vec<Ops<'_>> = adds
                    .iter()
                    .map(|a| Ops {
                        blobs: a,
                        ..Ops::EMPTY
                    })
                    .collect();
                if groups % 4 == 1 {
                    let p = Ops {
                        ops: &huge,
                        ..Ops::EMPTY
                    };
                    progs.insert(1.min(progs.len()), p);
                }
                if let Some(r) = &remove {
                    progs.push(Ops {
                        blobs: r,
                        ..Ops::EMPTY
                    });
                }
                let reqs: Vec<Request<'_>> = progs
                    .iter()
                    .map(|program| Request::Txn(TxnRequest { program, ..base }))
                    .collect();
                let o = e.run_group(&reqs).unwrap();
                for (p, out) in progs.iter().zip(o.results()) {
                    let Outcome::Committed(_) = out else { continue };
                    for b in p.blobs {
                        match b {
                            BlobChange::Add(a) => {
                                *refs.entry(*a.id()).or_insert(0) += 1;
                                linked.lock().unwrap().push(*a.id());
                            }
                            BlobChange::Remove(id) => {
                                let r = refs.get_mut(id).unwrap();
                                *r -= 1;
                                if *r == 0 {
                                    refs.remove(id);
                                }
                            }
                        }
                    }
                }
                drop(batch);
                if groups.is_multiple_of(4) {
                    e.checkpoint().unwrap();
                }
            }
        });
        assert!(!e.failed && !db.failed());
        assert!(refs.len() > 10, "{} blobs", refs.len());
        assert!(reads.load(SeqCst) > 0);
        let check = |e: &Sim<'_>| {
            let snap = e.snapshot().unwrap();
            for (id, n) in &refs {
                let b = snap.blob(id).unwrap().unwrap();
                assert_eq!(b.refs(), *n);
                assert_eq!(blob_id(&read_blob(&snap, id).unwrap()), *id);
            }
            check_structure(e);
        };
        check(&e);
        assert_nothing_leaked(&mut e);
        drop(e);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let (e, _) = Engine::open(&db).unwrap();
        check(&e);
    }

    /// Every page of the sealed tree at `root`, with its kind.
    fn pages_of(cache: &Cache<&SimStorage>, root: Root) -> Vec<(Pointer, Kind)> {
        let mut pages = Vec::new();
        let mut stack = vec![(root.ptr, usize::from(root.height) - 1)];
        while let Some((ptr, level)) = stack.pop() {
            let children = cache
                .read(ptr, kind_at(level), |b| {
                    let n = Node::decode(b).unwrap();
                    let inner = if level > 0 { n.count() } else { 0 };
                    (0..inner).map(|i| n.child(i).unwrap()).collect::<Vec<_>>()
                })
                .unwrap();
            pages.push((ptr, kind_at(level)));
            if level > 0 {
                stack.extend(children.into_iter().map(|c| (c, level - 1)));
            }
        }
        pages
    }

    /// Hold a reader's lock on the frame of each page in turn, one
    /// inside the other, until the cache refuses one or all are held;
    /// then say how many and wait to be released.
    fn pin_frames(
        cache: &Cache<&SimStorage>,
        pages: &[(Pointer, Kind)],
        held: usize,
        ready: &std::sync::mpsc::Sender<usize>,
        release: &std::sync::mpsc::Receiver<()>,
    ) {
        if let Some(((ptr, kind), rest)) = pages.split_first() {
            let inner = cache.read(*ptr, *kind, |_| {
                pin_frames(cache, rest, held + 1, ready, release)
            });
            if inner.is_ok() {
                return;
            }
        }
        ready.send(held).unwrap();
        release.recv().unwrap();
    }

    /// One call: a group the call closes (it pins a quarter of the
    /// cache), then a receipted member linking a ticket, a member that
    /// changes trees and outgrows the cache, so the group is discarded
    /// and applied again, and a receipted row. With `pin_at`, readers
    /// take every frame at that guarded operation. Returns the writer's
    /// pinned frames at each guarded operation.
    fn pinned_call(pin_at: Option<u64>) -> Vec<usize> {
        let s = SimStorage::new(0, 16 << 20, 77).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<bool>();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ready_rx = std::sync::Mutex::new(ready_rx);
        let seen = std::sync::Mutex::new(Vec::new());
        let hook = |n: u64| {
            seen.lock().unwrap().push(db.cache().unsealed());
            if Some(n) == pin_at {
                go_tx.send(true).unwrap();
                assert!(ready_rx.lock().unwrap().recv().unwrap() > 0);
            }
        };
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0), O::New(17, 0)]);
        // A tree of more pages than frames, for readers to hold.
        for k in 0..10u32 {
            commit_one(&mut e, &mut model, puts(17, k * 40..k * 40 + 40, 3000, 9));
            e.checkpoint().unwrap();
        }
        let pages = pages_of(e.cache(), e.tree_info(17).unwrap().unwrap().root);
        assert!(pages.len() > MIN_ENGINE_FRAMES, "{}", pages.len());
        let data = blob_bytes(70_000, 4);
        let id = blob_id(&data);
        let ticket = upload(&db, &data).unwrap();
        let reserved = e.free_set().unwrap().reserved();
        assert!(reserved > 0);
        let keys: Vec<Vec<u8>> = (0..400).step_by(12).map(row_key).collect();
        let first: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 17,
                key: k,
                value: b"x",
            })
            .collect();
        let add = adds(std::slice::from_ref(&ticket));
        let a = [Op::Put {
            tree: 16,
            key: b"a",
            value: b"1",
        }];
        let big: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = big
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let c = [Op::Put {
            tree: 16,
            key: b"c",
            value: b"3",
        }];
        let too_many = [7u32; MAX_STATEMENTS + 1];
        let exists = [Op::TreeNew { tree: 16, kind: 0 }];
        let size = Outcome::Rejected(Error::Invalid("more than 520 statements"));
        let tree_exists = Outcome::Rejected(Error::Invalid("tree exists"));
        let epoch = Outcome::Aborted(Abort::EpochChanged);
        let far = Outcome::Rejected(FAR_EXPIRY);
        let p_first = Ops {
            ops: &first,
            ..Ops::EMPTY
        };
        let p_add = Ops {
            ops: &a,
            blobs: &add,
            result: b"r",
        };
        let p_exists = Ops {
            ops: &exists,
            ..Ops::EMPTY
        };
        let p_huge = Ops {
            ops: &huge,
            ..Ops::EMPTY
        };
        let call = |e: &Sim<'_>, with_first: bool| {
            let mut v = Vec::new();
            if with_first {
                v.push(Request::Txn(TxnRequest {
                    program: &p_first,
                    ..plain(e)
                }));
            }
            v.push(Request::Txn(TxnRequest {
                program: &p_add,
                ..rtxn(e, 1, rid(1), b"a", &a)
            }));
            // Refused for its own size, answered for another epoch and
            // refused for an expiry too far, which no state decides; then
            // refused for the group's state.
            v.push(Request::Txn(TxnRequest {
                statements: &too_many,
                ..plain(e)
            }));
            v.push(Request::Txn(TxnRequest {
                epoch: [9; 16],
                ..plain(e)
            }));
            v.push(Request::Txn(TxnRequest {
                expires_ms: e.store_now() + DAY_MS + 1,
                ..plain(e)
            }));
            v.push(Request::Txn(TxnRequest {
                program: &p_exists,
                ..plain(e)
            }));
            v.push(Request::Txn(TxnRequest {
                program: &p_huge,
                ..plain(e)
            }));
            v.push(Request::Txn(rtxn(e, 1, rid(3), b"c", &c)));
            v
        };
        e.set_hook(&hook);
        let busy = Outcome::Rejected(Error::Busy(BUSY_TXN_CACHE));
        let retry = Outcome::Rejected(Error::Busy(BUSY_GROUP_RETRY));
        std::thread::scope(|sc| {
            let cache = e.cache();
            let pages = &pages;
            let ready_tx = &ready_tx;
            sc.spawn(move || {
                if go_rx.recv().unwrap() {
                    pin_frames(cache, pages, 0, ready_tx, &release_rx);
                }
            });
            // However this scope ends, the readers let go.
            struct LetGo<'a>(
                &'a std::sync::mpsc::Sender<bool>,
                &'a std::sync::mpsc::Sender<()>,
            );
            impl Drop for LetGo<'_> {
                fn drop(&mut self) {
                    let _ = self.0.send(false);
                    let _ = self.1.send(());
                }
            }
            let _let_go = LetGo(&go_tx, &release_tx);
            let (trees, linked) = (e.tree_count(), e.linked_bytes);
            let reqs = call(&e, true);
            let o = e.run_group(&reqs).unwrap();
            assert!(!e.failed && !db.failed());
            if pin_at.is_none() {
                let r = o.results();
                assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
                assert!(matches!(r[1], Outcome::Committed(_)));
                assert_eq!(&r[2..7], &[size, epoch, far, tree_exists, busy]);
                assert!(matches!(r[7], Outcome::Committed(_)));
                assert_eq!(o.groups, 2);
                // Linked once, though applied twice.
                assert_eq!(e.linked_bytes, linked + 70_000);
                return;
            }
            // The first group stands; the abandoned one is retried.
            let r = o.results();
            assert!(matches!(r[0], Outcome::Committed(1..)), "{r:?}");
            // Only the answers no state decided stand.
            assert_eq!(&r[1..], &[retry, size, epoch, far, retry, retry, retry]);
            assert_eq!((o.groups, o.committed), (1, 1));
            assert!(e.answer_result(1).is_none());
            // Everything as at the group's start.
            assert_eq!((e.tree_count(), e.linked_bytes), (trees, linked));
            {
                let free = e.free_set().unwrap();
                assert_eq!((free.claim(), free.reserved()), (0, reserved));
            }
            assert_eq!(db.uploads_in_progress().unwrap(), 1);
        });
        let seen = seen.lock().unwrap().clone();
        if pin_at.is_some() {
            assert_eq!(e.receipt(1, &rid(1)).unwrap(), None);
            assert_eq!(e.receipt(1, &rid(3)).unwrap(), None);
            assert!(e.snapshot().unwrap().blob(&id).unwrap().is_none());
            check_structure(&e);
            // Sent again, the call commits what it can.
            let reqs = call(&e, false);
            let o = e.run_group(&reqs).unwrap();
            let r = o.results();
            assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
            assert_eq!(&r[1..6], &[size, epoch, far, tree_exists, busy]);
            assert!(matches!(r[6], Outcome::Committed(_)), "{r:?}");
            assert_eq!(read_blob(&e.snapshot().unwrap(), &id).unwrap(), data);
            assert!(e.receipt(1, &rid(1)).unwrap().is_some());
            drop(ticket);
            check_structure(&e);
            assert_nothing_leaked(&mut e);
        }
        seen
    }

    /// Readers holding every frame while a discarded group is applied
    /// again refuse its re-applied member `Busy("cache")`. That fails no
    /// store: the group is abandoned whole, its requests and the later
    /// ones answered `Busy` to retry, the group the call closed before
    /// kept; the ticket, the claim, the receipts and the free set are as
    /// at its start; the call sent again commits.
    #[test]
    fn readers_pinning_the_cache_abandon_a_group_not_the_store() {
        let seen = pinned_call(None);
        // The re-applied group begins where the discard dropped the
        // writer's pinned frames, the last such drop.
        let at = (1..seen.len())
            .rev()
            .find(|&n| seen[n] + 10 < seen[n - 1])
            .unwrap();
        pinned_call(Some(at as u64));
    }

    /// Where a discarded group's re-application begins, from the
    /// writer's pinned frames at each guarded operation: after the last
    /// drop, the discard's.
    fn reapply_start(seen: &[usize]) -> u64 {
        (1..seen.len())
            .rev()
            .find(|&n| seen[n] + 10 < seen[n - 1])
            .unwrap() as u64
    }

    /// A group re-applied after a discard that decides otherwise than
    /// its first pass, here because its ticket vanished (a reset no
    /// engine would do mid-group), fails the store rather than ask the
    /// client to retry for ever.
    #[test]
    fn a_reapply_deciding_otherwise_fails_the_store() {
        let run = |reset_at: Option<u64>| -> (Vec<usize>, Result<GroupOutcome, Error>) {
            let s = sim(79);
            let clock = SimClock::new(1);
            let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
            let seen = std::sync::Mutex::new(Vec::new());
            let hook = |n: u64| {
                seen.lock().unwrap().push(db.cache().unsealed());
                if Some(n) == reset_at {
                    db.uploads_reset().unwrap();
                }
            };
            let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            let ticket = upload(&db, &blob_bytes(30_000, 1)).unwrap();
            let add = adds(std::slice::from_ref(&ticket));
            let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
            let value = [2u8; 900];
            let huge: Vec<Op<'_>> = keys
                .iter()
                .map(|k| Op::Put {
                    tree: 16,
                    key: k,
                    value: &value,
                })
                .collect();
            e.set_hook(&hook);
            let o = e.run_group(&[
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &[],
                        blobs: &add,
                        result: &[],
                    },
                    ..plain(&e)
                }),
                Request::Txn(TxnRequest {
                    program: &Ops {
                        ops: &huge,
                        blobs: &[],
                        result: &[],
                    },
                    ..plain(&e)
                }),
            ]);
            if o.is_err() {
                assert!(e.failed && db.failed());
            }
            drop(e);
            let seen = seen.lock().unwrap().clone();
            (seen, o)
        };
        let (seen, o) = run(None);
        assert!(o.is_ok());
        let (_, o) = run(Some(reapply_start(&seen)));
        assert_eq!(
            o.err(),
            Some(Error::Invalid("blob ticket spent or released"))
        );
    }

    /// The claim counts the blocks the group held at each check: a
    /// member that frees pages its group allocated, here a tree it
    /// created and dropped, does not let an upload take the blocks its
    /// re-application needs again at that member's peak.
    #[test]
    fn the_claim_holds_through_pages_a_group_freed() {
        let run = |reserve_at: Option<u64>| -> Vec<usize> {
            let s = sim(80);
            let clock = SimClock::new(1);
            let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
            let seen = std::sync::Mutex::new(Vec::new());
            let other: std::sync::Mutex<Option<SimUpload<'_>>> = std::sync::Mutex::new(None);
            let hook = |n: u64| {
                seen.lock().unwrap().push(db.cache().unsealed());
                if Some(n) == reserve_at {
                    *other.lock().unwrap() = reserve_all(&db);
                }
            };
            let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, (16..28).map(|t| O::New(t, 0)).collect());
            // Rows in twelve trees, so the checks count on more than an
            // upload's own floor; then a tree of some fifteen pages,
            // filled and dropped.
            let rows: Vec<[u8; 4]> = (0..100u32).map(u32::to_be_bytes).collect();
            let value = [3u8; 1000];
            let mut a: Vec<Op<'_>> = (16..28)
                .map(|tree| Op::Put {
                    tree,
                    key: b"a",
                    value: b"1",
                })
                .collect();
            a.push(Op::TreeNew { tree: 30, kind: 0 });
            a.extend(rows.iter().map(|k| Op::Put {
                tree: 30,
                key: k,
                value: &value,
            }));
            a.push(Op::TreeDrop { tree: 30 });
            a.push(Op::Put {
                tree: 16,
                key: b"b",
                value: b"2",
            });
            let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
            let big = [2u8; 900];
            let huge: Vec<Op<'_>> = keys
                .iter()
                .map(|k| Op::Put {
                    tree: 16,
                    key: k,
                    value: &big,
                })
                .collect();
            e.set_hook(&hook);
            let discards = e.discards;
            let o = e
                .run_group(&[
                    Request::Txn(TxnRequest {
                        program: &Ops {
                            ops: &a,
                            blobs: &[],
                            result: &[],
                        },
                        ..plain(&e)
                    }),
                    Request::Txn(TxnRequest {
                        program: &Ops {
                            ops: &huge,
                            blobs: &[],
                            result: &[],
                        },
                        ..plain(&e)
                    }),
                ])
                .unwrap();
            assert!(!e.failed);
            assert!(e.discards > discards);
            // The first member commits: re-applied, it found its blocks.
            let r = o.results();
            assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
            assert_eq!(e.free_set().unwrap().claim(), 0);
            if reserve_at.is_some() {
                assert!(other.lock().unwrap().is_some());
            }
            drop(other.lock().unwrap().take());
            check_structure(&e);
            let seen = seen.lock().unwrap().clone();
            seen
        };
        let seen = run(None);
        // The first check after the dropped tree's pages were freed.
        let peak = (0..seen.len()).max_by_key(|&n| seen[n]).unwrap();
        let freed = (peak..seen.len())
            .find(|&n| seen[n] + 10 < seen[peak])
            .unwrap();
        run(Some(freed as u64));
    }

    /// A maintenance step refused (readers hold the cache) ends its
    /// group as every discard does: the claim is cleared.
    #[test]
    fn a_refused_maintenance_step_ends_its_group() {
        let s = SimStorage::new(0, 16 << 20, 81).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<bool>();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let ready_rx = std::sync::Mutex::new(ready_rx);
        let pin = AtomicBool::new(false);
        let hook = |_: u64| {
            if pin.swap(false, SeqCst) {
                go_tx.send(true).unwrap();
                assert!(ready_rx.lock().unwrap().recv().unwrap() > 0);
            }
        };
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0), O::New(17, 0)]);
        for k in 0..10u32 {
            commit_one(&mut e, &mut model, puts(17, k * 40..k * 40 + 40, 3000, 9));
            e.checkpoint().unwrap();
        }
        let put = [Op::Put {
            tree: 16,
            key: b"k",
            value: b"v",
        }];
        let t = rtxn(&e, 2, rid(1), b"x", &put);
        assert!(matches!(
            one(&mut e, Request::Txn(t)),
            Outcome::Committed(_)
        ));
        e.checkpoint().unwrap();
        let pages = pages_of(e.cache(), e.tree_info(17).unwrap().unwrap().root);
        e.set_hook(&hook);
        std::thread::scope(|sc| {
            let (cache, pages, ready_tx) = (e.cache(), &pages, &ready_tx);
            sc.spawn(move || {
                if go_rx.recv().unwrap() {
                    pin_frames(cache, pages, 0, ready_tx, &release_rx);
                }
            });
            struct LetGo<'a>(
                &'a std::sync::mpsc::Sender<bool>,
                &'a std::sync::mpsc::Sender<()>,
            );
            impl Drop for LetGo<'_> {
                fn drop(&mut self) {
                    let _ = self.0.send(false);
                    let _ = self.1.send(());
                }
            }
            let _let_go = LetGo(&go_tx, &release_tx);
            pin.store(true, SeqCst);
            // The dead role's one receipt: a step of one, not halved.
            assert_eq!(e.maintain(&[2]).err(), Some(Error::Busy(BUSY_CACHE)));
            assert!(!e.failed);
            assert_eq!(e.free_set().unwrap().claim(), 0);
        });
        assert_eq!(e.maintain(&[2]).unwrap().deleted, 1);
        check_structure(&e);
    }

    /// A test program from a closure.
    struct Prog<F>(F);

    impl<F: Fn(&mut Tx<'_>) -> Result<(), Stop>> Program for Prog<F> {
        fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
            (self.0)(tx)
        }
    }

    /// Run `program` alone in a group.
    fn once(e: &mut Sim<'_>, program: &dyn Program) -> Outcome {
        let t = with(e, program);
        one(e, Request::Txn(t))
    }

    fn with<'a>(e: &Sim<'_>, program: &'a dyn Program) -> TxnRequest<'a> {
        TxnRequest {
            program,
            ..plain(e)
        }
    }

    /// The keys a cursor yields from `lo` to `hi`, and checks each
    /// value against `values`.
    fn keys_of(
        tx: &mut Tx<'_>,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<Vec<Vec<u8>>, Stop> {
        let mut c = tx.cursor(tree, dir, lo, hi)?;
        let mut out = Vec::new();
        while let Some(k) = tx.next(&mut c, |k, _| k.to_vec())? {
            out.push(k);
        }
        tx.close(c);
        Ok(out)
    }

    fn strs(keys: &[&str]) -> Vec<Vec<u8>> {
        keys.iter().map(|k| k.as_bytes().to_vec()).collect()
    }

    /// A program reads the sequence it commits at, dense across a group
    /// whose member between aborts, and its epoch, as a ledger row
    /// records them.
    #[test]
    fn a_program_knows_its_commit_sequence() {
        let s = sim(85);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let base = e.commit_seq();
        let tell = Prog(|tx: &mut Tx<'_>| {
            assert_eq!(tx.store_epoch(), [8; 16]);
            tx.result(&tx.commit_seq().to_le_bytes())
        });
        // The member after the first would commit at the next one.
        let abort = Prog(|tx: &mut Tx<'_>| {
            assert_eq!(tx.commit_seq(), base + 2);
            Err(Stop::Abort(Abort::Constraint { call: 0, code: 1 }))
        });
        let reqs = [
            Request::Txn(with(&e, &tell)),
            Request::Txn(with(&e, &abort)),
            Request::Txn(with(&e, &tell)),
        ];
        let o = e.run_group(&reqs).unwrap();
        let r = o.results().to_vec();
        assert_eq!(r[0], Outcome::Committed(base + 1));
        assert!(matches!(r[1], Outcome::Aborted(_)));
        assert_eq!(r[2], Outcome::Committed(base + 2));
        for (i, want) in [(0, base + 1), (2, base + 2)] {
            let got = e.answer_result(i).unwrap();
            assert_eq!(u64::from_le_bytes(got.try_into().unwrap()), want);
        }
    }

    /// Reads see the transaction's own writes: a put replaces, a second
    /// put replaces the first, a delete hides the tree's row, and cursors
    /// merge the write set with the tree in both directions and over
    /// ranges, stepping across keys only the write set holds and seeing
    /// a write ahead of them but not behind. A tree dropped and created
    /// again holds only its new rows. What commits is what was read.
    #[test]
    fn a_transaction_reads_its_own_writes() {
        let s = sim(84);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        let row =
            |t: u32, k: &str, v: &str| O::Put(t, k.as_bytes().to_vec(), v.as_bytes().to_vec());
        commit_one(
            &mut e,
            &mut model,
            vec![
                O::New(16, 0),
                O::New(17, 0),
                row(16, "b", "tree-b"),
                row(16, "d", "tree-d"),
                row(16, "f", "tree-f"),
                row(17, "x", "x"),
            ],
        );
        use Direction::{Forward, Reverse};
        use Start::{Edge, Excluded, Included};
        let p = Prog(|tx: &mut Tx<'_>| {
            let get = |tx: &mut Tx<'_>, t: u32, k: &str| tx.get(t, k.as_bytes(), <[u8]>::to_vec);
            assert_eq!(get(tx, 16, "b")?, Some(b"tree-b".to_vec()));
            tx.put(Write::Row, 16, b"b", b"one")?;
            tx.put(Write::Row, 16, b"b", b"two")?;
            assert_eq!(get(tx, 16, "b")?, Some(b"two".to_vec()));
            tx.delete(Write::Row, 16, b"d")?;
            assert_eq!(get(tx, 16, "d")?, None);
            for k in ["a", "c", "e", "g"] {
                tx.put(Write::Row, 16, k.as_bytes(), k.as_bytes())?;
            }
            tx.delete(Write::Row, 16, b"e")?;
            tx.delete(Write::Row, 16, b"zz")?;
            let all = strs(&["a", "b", "c", "f", "g"]);
            assert_eq!(keys_of(tx, 16, Forward, Edge, Edge)?, all);
            let rev: Vec<_> = all.iter().rev().cloned().collect();
            assert_eq!(keys_of(tx, 16, Reverse, Edge, Edge)?, rev);
            assert_eq!(
                keys_of(tx, 16, Forward, Included(b"b"), Excluded(b"f"))?,
                strs(&["b", "c"])
            );
            assert_eq!(
                keys_of(tx, 16, Forward, Excluded(b"a"), Included(b"f"))?,
                strs(&["b", "c", "f"])
            );
            assert_eq!(
                keys_of(tx, 16, Reverse, Included(b"c"), Excluded(b"g"))?,
                strs(&["f", "c"])
            );
            assert_eq!(
                keys_of(tx, 16, Reverse, Excluded(b"a"), Included(b"bb"))?,
                strs(&["b"])
            );
            // The overlay's value wins a tie.
            let mut c = tx.cursor(16, Forward, Included(b"b"), Edge)?;
            assert_eq!(
                tx.next(&mut c, |k, v| (k.to_vec(), v.to_vec()))?,
                Some((b"b".to_vec(), b"two".to_vec()))
            );
            // Written ahead of the cursor: seen; behind it: not.
            tx.put(Write::Row, 16, b"bb", b"ahead")?;
            tx.put(Write::Row, 16, b"0", b"behind")?;
            tx.delete(Write::Row, 16, b"c")?;
            let mut rest = Vec::new();
            while let Some(k) = tx.next(&mut c, |k, _| k.to_vec())? {
                rest.push(k);
            }
            assert_eq!(rest, strs(&["bb", "f", "g"]));
            let mut r = tx.cursor(16, Reverse, Edge, Edge)?;
            assert_eq!(tx.next(&mut r, |k, _| k.to_vec())?, Some(b"g".to_vec()));
            tx.put(Write::Row, 16, b"ff", b"ahead")?;
            tx.put(Write::Row, 16, b"h", b"behind")?;
            assert_eq!(tx.next(&mut r, |k, _| k.to_vec())?, Some(b"ff".to_vec()));
            tx.close(r);
            // A tree dropped and created again holds only its new rows.
            tx.tree_drop(17)?;
            tx.tree_new(17, 3)?;
            assert_eq!(get(tx, 17, "x")?, None);
            tx.put(Write::Row, 17, b"y", b"y")?;
            tx.delete(Write::Row, 17, b"x")?;
            assert_eq!(keys_of(tx, 17, Forward, Edge, Edge)?, strs(&["y"]));
            tx.tree_new(18, 1)?;
            for k in ["q", "p"] {
                tx.put(Write::Entry, 18, k.as_bytes(), b"1")?;
            }
            assert_eq!(keys_of(tx, 18, Reverse, Edge, Edge)?, strs(&["q", "p"]));
            tx.result(b"done")
        });
        let o = e.run_group(&[Request::Txn(with(&e, &p))]).unwrap();
        assert!(
            matches!(o.results()[0], Outcome::Committed(_)),
            "{:?}",
            o.results()
        );
        assert_eq!(e.answer_result(0), Some(&b"done"[..]));
        let got = |t| -> Vec<(String, String)> {
            rows(&e, t)
                .into_iter()
                .map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap()))
                .collect()
        };
        let want = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        assert_eq!(
            got(16),
            want(&[
                ("0", "behind"),
                ("a", "a"),
                ("b", "two"),
                ("bb", "ahead"),
                ("f", "tree-f"),
                ("ff", "ahead"),
                ("g", "g"),
                ("h", "behind"),
            ])
        );
        assert_eq!(got(17), want(&[("y", "y")]));
        assert_eq!(got(18), want(&[("p", "1"), ("q", "1")]));
        assert_eq!(e.tree_info(17).unwrap().unwrap().kind, 3);
        check_structure(&e);
    }

    /// Seeded gets, writes and up to four cursors open at once over two
    /// trees, both ways over random ranges, interleaved with writes and
    /// with a drop and re-creation of one tree, which ends its cursors,
    /// agree with a map of the trees under the writes. The program runs
    /// second in its group, its reads crossing the first member's
    /// unsealed pages; what commits is the map, through a reopen.
    #[test]
    fn program_reads_match_a_model() {
        struct Open {
            c: TxCursor,
            tree: u32,
            dir: Direction,
            lo: (u64, Vec<u8>),
            hi: (u64, Vec<u8>),
            last: Option<Vec<u8>>,
            done: bool,
        }
        struct St {
            rng: Rng,
            m: [Rows; 2],
            open: Vec<Open>,
            nexts: u32,
            ended_by_drop: u32,
            most_open: usize,
        }
        fn start(b: &(u64, Vec<u8>)) -> Start<'_> {
            match b.0 {
                0 => Start::Edge,
                1 => Start::Included(&b.1),
                _ => Start::Excluded(&b.1),
            }
        }
        fn expect(m: &Rows, o: &Open) -> Option<(Vec<u8>, Vec<u8>)> {
            if o.done {
                return None;
            }
            let inside = |k: &[u8]| {
                let above = match o.lo.0 {
                    0 => true,
                    1 => k >= o.lo.1.as_slice(),
                    _ => k > o.lo.1.as_slice(),
                };
                let below = match o.hi.0 {
                    0 => true,
                    1 => k <= o.hi.1.as_slice(),
                    _ => k < o.hi.1.as_slice(),
                };
                above && below
            };
            let past = |k: &Vec<u8>| match (&o.last, o.dir) {
                (None, _) => true,
                (Some(l), Direction::Forward) => k > l,
                (Some(l), Direction::Reverse) => k < l,
            };
            let mut it: Box<dyn Iterator<Item = (&Vec<u8>, &Vec<u8>)>> = match o.dir {
                Direction::Forward => Box::new(m.iter()),
                Direction::Reverse => Box::new(m.iter().rev()),
            };
            it.find(|(k, _)| past(k) && inside(k))
                .map(|(k, v)| (k.clone(), v.clone()))
        }
        let s = sim(85);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0), O::New(17, 0)]);
        let mut rng = Rng::new(21);
        let key = |rng: &mut Rng| -> Vec<u8> {
            (0..1 + rng.below(3))
                .map(|_| b'a' + rng.below(12) as u8)
                .collect()
        };
        for _ in 0..6 {
            let ops: Vec<O> = (0..40)
                .map(|_| {
                    let t = 16 + rng.below(2) as u32;
                    O::Put(t, key(&mut rng), vec![1; 1 + rng.below(300) as usize])
                })
                .collect();
            commit_one(&mut e, &mut model, ops);
        }
        // The group's first member: its pages are unsealed when the
        // program reads them.
        let firsts: Vec<(u32, Vec<u8>, Vec<u8>)> = (0..60)
            .map(|_| {
                let t = 16 + rng.below(2) as u32;
                (t, key(&mut rng), vec![2; 200 + rng.below(1500) as usize])
            })
            .collect();
        let first_ops: Vec<Op<'_>> = firsts
            .iter()
            .map(|(tree, key, value)| Op::Put {
                tree: *tree,
                key,
                value,
            })
            .collect();
        let first = Ops {
            ops: &first_ops,
            ..Ops::EMPTY
        };
        let mut base = [rows(&e, 16), rows(&e, 17)];
        for (t, k, v) in &firsts {
            base[(*t - 16) as usize].insert(k.clone(), v.clone());
        }
        let state: std::cell::RefCell<Option<St>> = std::cell::RefCell::new(None);
        let p = Prog(|tx: &mut Tx<'_>| {
            let mut guard = state.borrow_mut();
            let st = guard.insert(St {
                rng: Rng::new(22),
                m: base.clone(),
                open: Vec::new(),
                nexts: 0,
                ended_by_drop: 0,
                most_open: 0,
            });
            for n in 0..1500 {
                if n == 700 {
                    tx.tree_drop(17)?;
                    tx.tree_new(17, 0)?;
                    st.m[1].clear();
                    for o in st.open.iter_mut().filter(|o| o.tree == 17 && !o.done) {
                        o.done = true;
                        st.ended_by_drop += 1;
                    }
                }
                let tree = 16 + st.rng.below(2) as u32;
                let t = (tree - 16) as usize;
                let k = key(&mut st.rng);
                match st.rng.below(12) {
                    0..=2 => {
                        let v = vec![st.rng.below(250) as u8; st.rng.below(100) as usize];
                        tx.put(Write::Entry, tree, &k, &v)?;
                        st.m[t].insert(k, v);
                    }
                    3 => {
                        tx.delete(Write::Entry, tree, &k)?;
                        st.m[t].remove(&k);
                    }
                    4..=6 => {
                        let got = tx.get(tree, &k, <[u8]>::to_vec)?;
                        assert_eq!(got, st.m[t].get(&k).cloned());
                    }
                    7 | 8 if st.open.len() < 4 => {
                        let dir = if st.rng.below(2) == 0 {
                            Direction::Forward
                        } else {
                            Direction::Reverse
                        };
                        let (a, b) = (key(&mut st.rng), key(&mut st.rng));
                        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                        let lo = (st.rng.below(3), lo);
                        let hi = (st.rng.below(3), hi);
                        let c = tx.cursor(tree, dir, start(&lo), start(&hi))?;
                        st.open.push(Open {
                            c,
                            tree,
                            dir,
                            lo,
                            hi,
                            last: None,
                            done: false,
                        });
                        st.most_open = st.most_open.max(st.open.len());
                    }
                    9 if !st.open.is_empty() => {
                        let i = st.rng.below(st.open.len() as u64) as usize;
                        let o = st.open.swap_remove(i);
                        tx.close(o.c);
                    }
                    _ if !st.open.is_empty() => {
                        let i = st.rng.below(st.open.len() as u64) as usize;
                        for _ in 0..1 + st.rng.below(6) {
                            let o = &mut st.open[i];
                            let want = expect(&st.m[(o.tree - 16) as usize], o);
                            let got = tx.next(&mut o.c, |k, v| (k.to_vec(), v.to_vec()))?;
                            assert_eq!(got, want);
                            st.nexts += 1;
                            match got {
                                Some((k, _)) => o.last = Some(k),
                                None => o.done = true,
                            }
                        }
                    }
                    _ => {}
                }
            }
            for o in st.open.drain(..) {
                tx.close(o.c);
            }
            Ok(())
        });
        let o = e
            .run_group(&[Request::Txn(with(&e, &first)), Request::Txn(with(&e, &p))])
            .unwrap();
        let r = o.results();
        assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
        assert!(matches!(r[1], Outcome::Committed(_)), "{r:?}");
        assert_eq!(o.groups, 1);
        let st = state.borrow_mut().take().unwrap();
        assert!(st.nexts > 700, "{} steps", st.nexts);
        assert!(st.ended_by_drop > 0 && st.most_open == 4);
        let check = |e: &Sim<'_>| {
            assert_eq!(rows(e, 16), st.m[0]);
            assert_eq!(rows(e, 17), st.m[1]);
            check_structure(e);
        };
        check(&e);
        drop(e);
        let db = new_db(&s, FRAMES, &clock);
        let (e, _) = Engine::open(&db).unwrap();
        check(&e);
    }

    /// A cursor that returned its end stays there, whatever is written
    /// before or beyond where it stood, and a cursor whose tree is
    /// dropped or created again ends; a new one sees the new tree.
    #[test]
    fn a_finished_cursor_stays_finished() {
        let s = sim(92);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(
            &mut e,
            &mut model,
            vec![
                O::New(16, 0),
                O::New(17, 0),
                O::Put(16, b"b".to_vec(), b"1".to_vec()),
                O::Put(16, b"d".to_vec(), b"1".to_vec()),
                O::Put(17, b"x".to_vec(), b"1".to_vec()),
                O::Put(17, b"y".to_vec(), b"1".to_vec()),
            ],
        );
        let p = Prog(|tx: &mut Tx<'_>| {
            let key = |k: &[u8], _: &[u8]| k.to_vec();
            for (dir, before, beyond) in [
                (Direction::Forward, b"a", b"e"),
                (Direction::Reverse, b"e", b"a"),
            ] {
                let mut c = tx.cursor(16, dir, Start::Edge, Start::Edge)?;
                while tx.next(&mut c, key)?.is_some() {}
                tx.put(Write::Row, 16, before, b"2")?;
                tx.put(Write::Row, 16, beyond, b"2")?;
                assert_eq!(tx.next(&mut c, key)?, None);
                assert_eq!(tx.next(&mut c, key)?, None);
                tx.close(c);
                tx.delete(Write::Row, 16, before)?;
                tx.delete(Write::Row, 16, beyond)?;
            }
            // Its tree dropped under it: the cursor ends, and stays so
            // when the tree is created again.
            let mut c = tx.cursor(17, Direction::Forward, Start::Edge, Start::Edge)?;
            assert_eq!(tx.next(&mut c, key)?, Some(b"x".to_vec()));
            tx.tree_drop(17)?;
            assert_eq!(tx.next(&mut c, key)?, None);
            tx.tree_new(17, 2)?;
            tx.put(Write::Row, 17, b"z", b"3")?;
            assert_eq!(tx.next(&mut c, key)?, None);
            tx.close(c);
            let mut fresh = tx.cursor(17, Direction::Reverse, Start::Edge, Start::Edge)?;
            assert_eq!(tx.next(&mut fresh, key)?, Some(b"z".to_vec()));
            // Created again under it: it ends too.
            tx.put(Write::Row, 17, b"w", b"3")?;
            tx.tree_drop(17)?;
            tx.tree_new(17, 2)?;
            tx.put(Write::Row, 17, b"v", b"3")?;
            assert_eq!(tx.next(&mut fresh, key)?, None);
            tx.close(fresh);
            Ok(())
        });
        let o = once(&mut e, &p);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        let keys = |t| rows(&e, t).into_keys().collect::<Vec<_>>();
        assert_eq!(keys(16), strs(&["b", "d"]));
        assert_eq!(keys(17), strs(&["v"]));
        check_structure(&e);
    }

    /// Every entry of the write set a cursor passes is a visit, a delete
    /// or a dropped tree's stale row alike, and so is a cursor's end: a
    /// program stepping cursors over thousands of deletes, or opening
    /// empty cursors without end, meets the bound.
    #[test]
    fn cursor_steps_over_the_write_set_are_visits() {
        let s = sim(93);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(
            &mut e,
            &mut model,
            vec![O::New(16, 0), O::Put(16, b"a".to_vec(), b"1".to_vec())],
        );
        let done = Outcome::Aborted(Abort::Constraint { call: 4, code: 1 });
        let budget = Outcome::Aborted(Abort::Budget { call: 4 });
        let keys: Vec<[u8; 5]> = (0..30_000u32)
            .map(|k| {
                let b = k.to_be_bytes();
                [b'd', b[0], b[1], b[2], b[3]]
            })
            .collect();
        // Each pass: 30,000 deletes and the end.
        for (passes, want) in [(2, &done), (3, &budget)] {
            let p = Prog(|tx: &mut Tx<'_>| {
                tx.set_call(4);
                for k in &keys {
                    tx.delete(Write::Entry, 16, k)?;
                }
                for _ in 0..passes {
                    let mut c = tx.cursor(
                        16,
                        Direction::Forward,
                        Start::Included(b"d"),
                        Start::Excluded(b"e"),
                    )?;
                    while tx.next(&mut c, |_, _| ())?.is_some() {}
                    tx.close(c);
                }
                Err(Stop::Abort(Abort::Constraint { call: 4, code: 1 }))
            });
            assert_eq!(&once(&mut e, &p), want, "{passes} passes");
        }
        // A dropped tree's 30,000 rows, passed by a cursor over the new
        // one.
        for (passes, want) in [(2, &done), (3, &budget)] {
            let p = Prog(|tx: &mut Tx<'_>| {
                tx.set_call(4);
                tx.tree_new(17, 0)?;
                for k in &keys {
                    tx.put(Write::Entry, 17, k, b"")?;
                }
                tx.tree_drop(17)?;
                tx.tree_new(17, 0)?;
                for _ in 0..passes {
                    let mut c = tx.cursor(17, Direction::Reverse, Start::Edge, Start::Edge)?;
                    while tx.next(&mut c, |_, _| ())?.is_some() {}
                    tx.close(c);
                }
                Err(Stop::Abort(Abort::Constraint { call: 4, code: 1 }))
            });
            assert_eq!(&once(&mut e, &p), want, "{passes} stale passes");
        }
        // Empty cursors opened and stepped to their end, and a step
        // after it.
        for (n, want) in [(MAX_VISITS / 2, &done), (MAX_VISITS / 2 + 1, &budget)] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(4);
                for _ in 0..n {
                    let mut c =
                        tx.cursor(16, Direction::Forward, Start::Excluded(b"z"), Start::Edge)?;
                    tx.next(&mut c, |_, _| ())?;
                    tx.next(&mut c, |_, _| ())?;
                    tx.close(c);
                }
                Err(Stop::Abort(Abort::Constraint { call: 4, code: 1 }))
            });
            assert_eq!(&once(&mut e, &p), want, "{n} cursors");
        }
    }

    /// A cursor reads the tree's next leaf when it is asked for its row,
    /// not ahead: its first row costs the storage reads a get of that
    /// key costs, whichever row of its leaf it is.
    #[test]
    fn a_cursor_reads_no_leaf_ahead() {
        let s = SimStorage::new(0, 32 << 20, 94).unwrap();
        let clock = SimClock::new(1);
        {
            let db = new_db(&s, 2048, &clock);
            let mut e = Engine::create(&db, &options(32 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            commit_one(&mut e, &mut model, puts(16, 0..40, 3900, 1));
            e.checkpoint().unwrap();
        }
        let reads = || s.stats().unwrap().reads;
        let cold = |p: &dyn Program| {
            let db = new_db(&s, 2048, &clock);
            let (mut e, _) = Engine::open(&db).unwrap();
            let t = with(&e, p);
            let before = reads();
            assert!(matches!(
                one(&mut e, Request::Txn(t)),
                Outcome::Committed(_)
            ));
            reads() - before
        };
        for k in [10, 11] {
            let key = row_key(k);
            let get = Prog(|tx: &mut Tx<'_>| {
                assert!(tx.get(16, &key, |_| ())?.is_some());
                Ok(())
            });
            for dir in [Direction::Forward, Direction::Reverse] {
                let step = Prog(|tx: &mut Tx<'_>| {
                    let mut c = tx.cursor(16, dir, Start::Included(&key), Start::Included(&key))?;
                    assert!(tx.next(&mut c, |_, _| ())?.is_some());
                    tx.close(c);
                    Ok(())
                });
                assert_eq!(cold(&step), cold(&get), "key {k} {dir:?}");
            }
        }
    }

    /// A program that aborts part way, or meets an engine refusal it
    /// then ignores, leaves no trace, and its group goes on.
    #[test]
    fn an_aborting_program_leaves_no_trace() {
        let s = sim(86);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let a = Prog(|tx: &mut Tx<'_>| tx.put(Write::Row, 16, b"a", b"1"));
        let b = Prog(|tx: &mut Tx<'_>| {
            tx.put(Write::Row, 16, b"b", b"2")?;
            tx.tree_new(20, 0)?;
            tx.result(b"partial")?;
            Err(Stop::Abort(Abort::Constraint { call: 2, code: 7 }))
        });
        let swallow = Prog(|tx: &mut Tx<'_>| {
            tx.put(Write::Row, 16, b"s", b"3")?;
            let _ = tx.get(99, b"k", |_| ());
            let _ = tx.put(Write::Row, 16, b"t", b"4");
            Ok(())
        });
        let c = Prog(|tx: &mut Tx<'_>| tx.put(Write::Row, 16, b"c", b"3"));
        let (discards, trees) = (e.discards, e.tree_count());
        let o = e
            .run_group(&[
                Request::Txn(with(&e, &a)),
                Request::Txn(with(&e, &b)),
                Request::Txn(with(&e, &swallow)),
                Request::Txn(with(&e, &c)),
            ])
            .unwrap();
        let r = o.results();
        assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
        assert_eq!(
            r[1],
            Outcome::Aborted(Abort::Constraint { call: 2, code: 7 })
        );
        assert_eq!(r[2], Outcome::Rejected(Error::Invalid("unknown tree")));
        assert!(matches!(r[3], Outcome::Committed(_)), "{r:?}");
        assert_eq!((o.groups, o.committed), (1, 2));
        assert_eq!((e.answer_result(1), e.answer_result(2)), (None, None));
        assert_eq!((e.discards, e.tree_count()), (discards, trees));
        let keys: Vec<Vec<u8>> = rows(&e, 16).into_keys().collect();
        assert_eq!(keys, strs(&["a", "c"]));
        assert_eq!(e.tree_info(20).unwrap(), None);
        // A program returning the engine's `Budget` itself is aborted
        // as one, never refused.
        let own = Prog(|tx: &mut Tx<'_>| {
            tx.set_call(6);
            tx.put(Write::Row, 16, b"o", b"1")?;
            Err(Stop::Error(Error::Budget))
        });
        assert_eq!(
            once(&mut e, &own),
            Outcome::Aborted(Abort::Budget { call: 6 })
        );
        assert_eq!(rows(&e, 16).len(), 2);
        check_structure(&e);
    }

    /// Each run-time bound holds at its limit and stops one past it with
    /// `Budget`, naming the call the program set, nothing applied; a
    /// deadline passed in the queue drops a transaction unrun, and one
    /// that passes while it runs aborts it `Deadline`.
    #[test]
    fn every_program_bound_holds_at_and_one_past() {
        let s = sim(87);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(
            &mut e,
            &mut model,
            vec![O::New(16, 0), O::Put(16, b"a".to_vec(), b"1".to_vec())],
        );
        let budget = Outcome::Aborted(Abort::Budget { call: 3 });
        let run = |e: &mut Sim<'_>, p: &dyn Program| {
            let before = e.commit_seq();
            let o = one(e, Request::Txn(with(e, p)));
            if !matches!(o, Outcome::Committed(_)) {
                assert_eq!(e.commit_seq(), before, "nothing applied");
            }
            o
        };
        // Visits: a cursor's row, its end and a get one each.
        for (n, want) in [(MAX_VISITS, None), (MAX_VISITS + 1, Some(budget))] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                let mut c = tx.cursor(16, Direction::Forward, Start::Edge, Start::Edge)?;
                while tx.next(&mut c, |_, _| ())?.is_some() {}
                for _ in 2..n {
                    tx.get(16, b"a", |_| ())?;
                }
                Ok(())
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "visits {n}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        // Row writes, and tree operations of any kind. A transaction's
        // rows are those of one email replaced whole (DESIGN.md §12).
        assert_eq!(MAX_ROW_WRITES, 8_192);
        for (n, row, want) in [
            (MAX_ROW_WRITES, Write::Row, None),
            (MAX_ROW_WRITES + 1, Write::Row, Some(budget)),
            (MAX_TXN_OPS as u64, Write::Entry, None),
            (MAX_TXN_OPS as u64 + 1, Write::Entry, Some(budget)),
        ] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                for k in 0..n {
                    let k = (k % MAX_ROW_WRITES) as u32;
                    tx.put(row, 16, &k.to_be_bytes(), b"v")?;
                }
                Ok(())
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "{n} {row:?}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        // Log payload: rewrites of one key count whole, the record only
        // the last.
        let full = vec![1u8; 3000];
        for (last, want) in [(1584, None), (1585, Some(budget))] {
            let tail = vec![2u8; last];
            let (full, tail) = (&full, &tail);
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                for _ in 0..1392 {
                    tx.put(Write::Entry, 16, b"k", full)?;
                }
                tx.put(Write::Entry, 16, b"k", tail)
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "payload {last}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        assert_eq!(TXN_FIXED + 1392 * 3012 + 1596, MAX_TXN_PAYLOAD);
        // Cursors open at once.
        for (n, want) in [(MAX_CURSORS, None), (MAX_CURSORS + 1, Some(budget))] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                let mut open = Vec::new();
                for _ in 0..n {
                    open.push(tx.cursor(16, Direction::Reverse, Start::Edge, Start::Edge)?);
                }
                for c in open {
                    tx.close(c);
                }
                // A closed cursor's slot is free again.
                let c = tx.cursor(16, Direction::Forward, Start::Edge, Start::Edge)?;
                tx.close(c);
                Ok(())
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "cursors {n}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        // Distinct trees created or dropped.
        for (n, want) in [(TXN_TREE_OPS, None), (TXN_TREE_OPS + 1, Some(budget))] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                for t in 0..n as u32 {
                    tx.tree_new(1000 + t, 0)?;
                    tx.tree_drop(1000 + t)?;
                }
                Ok(())
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "trees {n}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        // Blob changes: 1,024 references of a 0-byte blob, linked 16 at a
        // time, then lost at once; one change more is the bound.
        let id = blob_id(&[]);
        for _ in 0..MAX_BLOB_CHANGES / 16 {
            let tickets: Vec<_> = (0..16)
                .map(|_| db.begin_upload(0, &id, 60_000).unwrap().end().unwrap())
                .collect();
            let p = Prog(|tx: &mut Tx<'_>| {
                for t in &tickets {
                    tx.blob(BlobChange::Add(t.add()))?;
                }
                Ok(())
            });
            assert!(matches!(run(&mut e, &p), Outcome::Committed(_)));
        }
        for (n, want) in [
            (MAX_BLOB_CHANGES + 1, Some(budget)),
            (MAX_BLOB_CHANGES, None),
        ] {
            let p = Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(3);
                for _ in 0..n {
                    tx.blob(BlobChange::Remove(id))?;
                }
                Ok(())
            });
            let o = run(&mut e, &p);
            assert_eq!(want.unwrap_or(o), o, "blob changes {n}");
            assert!(
                want.is_some() || matches!(o, Outcome::Committed(_)),
                "{o:?}"
            );
        }
        assert!(e.snapshot().unwrap().blob(&id).unwrap().is_none());
        // A deadline passed in the queue: never run.
        let runs = AtomicU64::new(0);
        let counted = Prog(|tx: &mut Tx<'_>| {
            runs.fetch_add(1, SeqCst);
            tx.put(Write::Row, 16, b"d", b"1")
        });
        let now = clock.monotonic_ns();
        let late = TxnRequest {
            deadline_ns: now,
            ..with(&e, &counted)
        };
        assert_eq!(
            one(&mut e, Request::Txn(late)),
            Outcome::Aborted(Abort::Deadline { call: 0 })
        );
        assert_eq!(runs.load(SeqCst), 0);
        let in_time = TxnRequest {
            deadline_ns: now + 1,
            ..with(&e, &counted)
        };
        assert!(matches!(
            one(&mut e, Request::Txn(in_time)),
            Outcome::Committed(_)
        ));
        // One passing while it runs.
        let slow = Prog(|tx: &mut Tx<'_>| {
            tx.set_call(5);
            tx.put(Write::Row, 16, b"slow", b"1")?;
            clock.advance_ms(1);
            tx.get(16, b"a", |_| ())?;
            Ok(())
        });
        let t = TxnRequest {
            deadline_ns: clock.monotonic_ns() + 500_000,
            ..with(&e, &slow)
        };
        let before = e.commit_seq();
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Aborted(Abort::Deadline { call: 5 })
        );
        assert_eq!(e.commit_seq(), before);
        assert_eq!(rows(&e, 16).get(&b"slow"[..]), None);
        check_structure(&e);
    }

    /// td-mta's largest destroy is one transaction (DESIGN.md §12): 256
    /// bodies each retiring with three derived blobs lose 1,024
    /// references at once. Here each is a distinct blob's last, so the
    /// transaction deletes 1,024 manifests and releases 1,024 extents;
    /// one change more is `Budget` with nothing applied.
    #[test]
    fn a_txn_loses_td_mta_s_largest_destroy() {
        assert_eq!(MAX_BLOB_CHANGES, 4 * 256);
        let s = SimStorage::new(0, 64 << 20, 90).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(32 << 20)).unwrap();
        let data: Vec<[u8; 4]> = (0..MAX_BLOB_CHANGES as u32).map(u32::to_le_bytes).collect();
        let ids: Vec<[u8; 32]> = data.iter().map(|d| blob_id(d)).collect();
        for chunk in data.chunks(crate::blob::MAX_UPLOADS) {
            let tickets: Vec<_> = chunk.iter().map(|d| upload(&db, d).unwrap()).collect();
            let p = Prog(|tx: &mut Tx<'_>| {
                for t in &tickets {
                    tx.blob(BlobChange::Add(t.add()))?;
                }
                Ok(())
            });
            assert!(matches!(once(&mut e, &p), Outcome::Committed(_)));
        }
        e.checkpoint().unwrap();
        let used = e.free_set().unwrap().used();
        let losing = |n: usize| {
            let ids = &ids;
            Prog(move |tx: &mut Tx<'_>| {
                tx.set_call(7);
                for id in ids.iter().cycle().take(n) {
                    tx.blob(BlobChange::Remove(*id))?;
                }
                Ok(())
            })
        };
        let before = e.commit_seq();
        // An id's changes apart are still one balance: two losses of a
        // blob holding one reference, another's between them.
        let apart = Prog(|tx: &mut Tx<'_>| {
            for id in [ids[0], ids[1], ids[0]] {
                tx.blob(BlobChange::Remove(id))?;
            }
            Ok(())
        });
        assert_eq!(
            once(&mut e, &apart),
            Outcome::Rejected(Error::Invalid("blob reference not held"))
        );
        assert_eq!(
            once(&mut e, &losing(MAX_BLOB_CHANGES + 1)),
            Outcome::Aborted(Abort::Budget { call: 7 })
        );
        assert_eq!(e.commit_seq(), before);
        assert!(ids.iter().all(|id| blob_head_of(&e, id).is_some()));
        assert!(matches!(
            once(&mut e, &losing(MAX_BLOB_CHANGES)),
            Outcome::Committed(_)
        ));
        assert!(ids.iter().all(|id| blob_head_of(&e, id).is_none()));
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        // Each blob's one block is free again.
        let freed = used - e.free_set().unwrap().used();
        assert!(freed >= MAX_BLOB_CHANGES as u64, "{freed}");
        // Every ticket is checked before any balance: a spent ticket
        // beside a reference never held is refused as the ticket alone.
        let (a, b) = (blob_bytes(100, 1), blob_bytes(100, 2));
        let (ida, idb) = (blob_id(&a), blob_id(&b));
        let tb = upload(&db, &b).unwrap();
        let changes = |cs: Vec<BlobChange>| {
            Prog(move |tx: &mut Tx<'_>| {
                for c in &cs {
                    tx.blob(*c)?;
                }
                Ok(())
            })
        };
        let link_b = changes(vec![BlobChange::Add(tb.add())]);
        assert!(matches!(once(&mut e, &link_b), Outcome::Committed(_)));
        let spent = once(&mut e, &link_b);
        assert!(
            matches!(spent, Outcome::Rejected(Error::Invalid(_))),
            "{spent:?}"
        );
        assert_ne!(
            spent,
            Outcome::Rejected(Error::Invalid("blob reference not held"))
        );
        let both = changes(vec![
            BlobChange::Remove([0xEE; 32]),
            BlobChange::Add(tb.add()),
        ]);
        assert_eq!(once(&mut e, &both), spent);
        // One id's gains and losses apart are one balance: a gained,
        // b's loss between, a lost once commits, and twice is refused.
        let ta = upload(&db, &a).unwrap();
        let twice = changes(vec![
            BlobChange::Remove(ida),
            BlobChange::Remove(idb),
            BlobChange::Add(ta.add()),
            BlobChange::Remove(ida),
        ]);
        assert_eq!(
            once(&mut e, &twice),
            Outcome::Rejected(Error::Invalid("blob reference not held"))
        );
        let once_each = changes(vec![
            BlobChange::Remove(ida),
            BlobChange::Remove(idb),
            BlobChange::Add(ta.add()),
        ]);
        assert!(matches!(once(&mut e, &once_each), Outcome::Committed(_)));
        assert!(blob_head_of(&e, &ida).is_none() && blob_head_of(&e, &idb).is_none());
        check_structure(&e);
    }

    /// A destroy beside row writes asks growth for what it needs when
    /// refused at its rows (DESIGN.md §16, "Growth"). Each lost
    /// reference is estimated as a last one of a `blob_max` blob in
    /// `MAX_RUNS` extents until its manifest is read, and then as what
    /// it guards: a shared one once, a last one before and after its
    /// manifest's deletes and at each. So at a row the estimate holds
    /// exactly the rows after it, neither cut to none by the removes
    /// guarded first nor holding what they did not guard. A store kept
    /// near full by the checkpoint's need refuses the destroy at every
    /// op in turn: grown by what each refusal at a row lacked, it
    /// commits, and by not much more than the rows left could take.
    #[test]
    fn a_destroy_beside_rows_asks_growth_for_what_it_needs() {
        const ROWS: u64 = 96;
        // A last reference of one part guards three times, of two four,
        // a shared one once.
        const REMOVE_GUARDS: u64 = 64 * 3 + 4 + 2;
        let s = SimStorage::new(0, 96 << 20, 92).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(64 << 20)).unwrap();
        // 64 MiB in 64 extents: five manifest rows and two guards more.
        assert_eq!(db.blob_max().unwrap(), crate::blob::DEFAULT_BLOB_MAX);
        assert_eq!(e.remove_ops, 7);
        let new16 = Prog(|tx: &mut Tx<'_>| tx.tree_new(16, 0));
        assert!(matches!(once(&mut e, &new16), Outcome::Committed(_)));
        let link = |e: &mut Sim<'_>, data: &[Vec<u8>]| {
            let tickets: Vec<_> = data.iter().map(|d| upload(&db, d).unwrap()).collect();
            let p = Prog(|tx: &mut Tx<'_>| {
                for t in &tickets {
                    tx.blob(BlobChange::Add(t.add()))?;
                }
                Ok(())
            });
            assert!(matches!(once(e, &p), Outcome::Committed(_)));
        };
        let lone: Vec<Vec<u8>> = (0..64u32).map(|k| k.to_le_bytes().to_vec()).collect();
        for chunk in lone.chunks(crate::blob::MAX_UPLOADS) {
            link(&mut e, chunk);
        }
        let shared: Vec<Vec<u8>> = (1..=2).map(|k| blob_bytes(100, 20 + k)).collect();
        link(&mut e, &shared);
        link(&mut e, &shared);
        // 16 MiB in one extent: a manifest of two parts.
        let big = vec![blob_bytes(16 << 20, 8)];
        link(&mut e, &big);
        let ids: Vec<[u8; 32]> = lone
            .iter()
            .chain(&shared)
            .chain(&big)
            .map(|d| blob_id(d))
            .collect();
        for (k, id) in ids.iter().enumerate() {
            let head = blob_head_of(&e, id).unwrap();
            let want = match k {
                0..64 => (1, 1),
                64..66 => (2, 1),
                _ => (1, 2),
            };
            assert_eq!((head.refs, head.parts()), want, "{k}");
        }
        let value = [7u8; 3900];
        let destroy = Prog(|tx: &mut Tx<'_>| {
            for id in &ids {
                tx.blob(BlobChange::Remove(*id))?;
            }
            for k in 0..ROWS {
                tx.put(Write::Row, 16, &k.to_be_bytes(), &value)?;
            }
            Ok(())
        });
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let checkpoint = e.checkpoint_need();
        let free = e.free_set().unwrap().available();
        // From refused at its first op to committed, a block a run.
        let mut at_rows = vec![];
        let mut c = free;
        let fits = loop {
            e.set_checkpoint_need(c);
            e.wanted = None;
            match once(&mut e, &destroy) {
                Outcome::Committed(_) => break c,
                Outcome::Rejected(Error::Space | Error::Busy(BUSY_SPACE_WAIT)) => {}
                o => panic!("{c}: {o:?}"),
            }
            assert!(e.txn_ops >= e.txn_guarded, "{c}");
            if e.txn_guarded > REMOVE_GUARDS {
                let row = e.txn_guarded - REMOVE_GUARDS;
                assert_eq!(e.txn_ops - e.txn_guarded, ROWS - row, "{c}");
                at_rows.push((c, row, e.held_need().unwrap().0));
            }
            c -= 1;
        };
        e.set_checkpoint_need(checkpoint);
        for (k, id) in ids.iter().enumerate() {
            let refs = blob_head_of(&e, id).map(|h| h.refs);
            assert_eq!(refs, (64..66).contains(&k).then_some(1), "{k}");
        }
        assert_eq!(e.txn_guarded, REMOVE_GUARDS + ROWS);
        assert_eq!(e.txn_ops, e.txn_guarded);
        assert!(at_rows.len() >= 16, "{}", at_rows.len());
        for &(c, row, need) in &at_rows {
            // Growth of what it lacked frees the need's blocks: as a
            // checkpoint needing less by as much.
            let grown = c - (need - free);
            assert!(grown <= fits, "short: {c} {row} {need} {fits}");
            assert!(
                fits - grown <= ROWS - row + OP_BLOCKS,
                "over: {c} {row} {need} {fits}"
            );
        }
        check_structure(&e);
    }

    #[test]
    fn writer_limits_distinguish_solo_from_shared_pressure() {
        let s = sim(23);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let create = Prog(|tx: &mut Tx<'_>| tx.tree_new(16, 0));
        assert!(matches!(once(&mut e, &create), Outcome::Committed(_)));
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let put = Prog(|tx: &mut Tx<'_>| tx.put(Write::Row, 16, b"k", b"v"));
        let alone = Outcome::Aborted(Abort::Footprint { call: 0 });
        // A bulk release takes no slots. A refusal must not press for
        // a checkpoint or for revocation of a hold pinning it.
        {
            let mut free = e.free_set().unwrap();
            let block = free.alloc_low().unwrap();
            free.release_bulk(block, 1).unwrap();
            assert_eq!(free.bulk_pending(), 1);
            assert_eq!(free.release_room(), free.release_cap());
            free.cap_release_queue(1);
        }
        assert_eq!(db.take_presses(), (false, false));
        assert_eq!(once(&mut e, &put), alone);
        assert_eq!(db.take_presses(), (false, false));

        // A queued release can make room. Refuse transiently and
        // ask for the checkpoint that could free it.
        {
            let mut free = e.free_set().unwrap();
            let block = free.alloc_low().unwrap();
            free.release(block, 1, 1, 0).unwrap();
        }
        assert_eq!(
            once(&mut e, &put),
            Outcome::Rejected(Error::Busy(BUSY_RELEASES))
        );
        assert_eq!(db.take_presses(), (true, true));

        // Room for one put and its directory update in a fresh group.
        let need = (OP_BLOCKS + btree::put_blocks(1, 1)) as usize;
        {
            let mut free = e.free_set().unwrap();
            free.cap_release_queue(RELEASE_RUNS);
            free.cap_group_allocs(need - 1);
        }
        assert_eq!(once(&mut e, &put), alone);
        e.free_set().unwrap().cap_group_allocs(need);
        let next = Prog(|tx: &mut Tx<'_>| tx.put(Write::Row, 16, b"n", b"v"));
        let group = [Request::Txn(with(&e, &put)), Request::Txn(with(&e, &next))];
        let out = e.run_group(&group).unwrap();
        assert!(matches!(out.results()[0], Outcome::Committed(_)));
        assert_eq!(
            out.results()[1],
            Outcome::Rejected(Error::Busy(BUSY_GROUP_ALLOCS))
        );
        assert!(matches!(once(&mut e, &next), Outcome::Committed(_)));
        e.checkpoint().unwrap();
        check_structure(&e);
    }

    /// A last reference's extents never take the release-queue room a
    /// checkpoint and the owed directory updates need: its manifest
    /// delete releases a sealed page first, so with room for exactly
    /// the extents beside those needs the loss is refused. The
    /// extents are checked again after the delete, which like every
    /// guard counts its tree's directory update once more, so the loss
    /// commits only with room for that update and the delete's
    /// releases besides. A loss refused after its manifest's deletes,
    /// at that check or at a later part's delete, discards the group:
    /// a member committing beside it, before or after, leaves the
    /// manifest whole.
    #[test]
    fn a_last_reference_leaves_the_release_room_it_owes() {
        let s = SimStorage::new(0, 96 << 20, 91).unwrap();
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(64 << 20)).unwrap();
        let new16 = Prog(|tx: &mut Tx<'_>| tx.tree_new(16, 0));
        assert!(matches!(once(&mut e, &new16), Outcome::Committed(_)));
        // 16 MiB in one extent: a manifest of two parts.
        let big = blob_bytes(16 << 20, 8);
        let big_ticket = upload(&db, &big).unwrap();
        // Every other free block reserved: an upload of 40 blocks takes
        // 40 extents of one.
        let blockers: Vec<u64> = {
            let mut free = e.free_set().unwrap();
            let holes: Vec<u64> = (0..free.blocks()).filter(|&b| !free.is_busy(b)).collect();
            let blockers: Vec<u64> = holes.iter().copied().skip(1).step_by(2).collect();
            for &b in &blockers {
                free.reserve_run(b, 1).unwrap();
            }
            blockers
        };
        let data: Vec<Vec<u8>> = (9..12)
            .map(|s| blob_bytes(40 * BLOCK64 as usize, s))
            .collect();
        let tickets: Vec<_> = data.iter().map(|d| upload(&db, d).unwrap()).collect();
        {
            let mut free = e.free_set().unwrap();
            for &b in &blockers {
                free.unreserve(b, 1).unwrap();
            }
        }
        let link = Prog(|tx: &mut Tx<'_>| {
            tx.blob(BlobChange::Add(big_ticket.add()))?;
            for t in &tickets {
                tx.blob(BlobChange::Add(t.add()))?;
            }
            Ok(())
        });
        assert!(matches!(once(&mut e, &link), Outcome::Committed(_)));
        let big_id = blob_id(&big);
        assert_eq!(blob_head_of(&e, &big_id).unwrap().parts(), 2);
        let ids: Vec<[u8; 32]> = data.iter().map(|d| blob_id(d)).collect();
        for id in &ids {
            assert_eq!(blob_head_of(&e, id).unwrap().n, 40);
        }
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let queued = |e: &Sim<'_>| {
            let free = e.free_set().unwrap();
            free.release_cap() - free.release_room()
        };
        // In one group with a put that commits, the loss is refused at
        // every room short of what it needs, and the manifest stays.
        let mut key = 0u32;
        for (id, lose_first) in [(ids[0], false), (ids[1], true), (big_id, false)] {
            let lose = Prog(move |tx: &mut Tx<'_>| tx.blob(BlobChange::Remove(id)));
            let mut beside = 0;
            for room in 0.. {
                assert!(room < 400, "never committed");
                key += 1;
                let k = key.to_be_bytes();
                let put = Prog(move |tx: &mut Tx<'_>| tx.put(Write::Row, 16, &k, b"v"));
                let q = queued(&e);
                e.free_set().unwrap().cap_release_queue(q + room);
                let lose_req = Request::Txn(with(&e, &lose));
                let put_req = Request::Txn(with(&e, &put));
                let reqs = if lose_first {
                    [lose_req, put_req]
                } else {
                    [put_req, lose_req]
                };
                let out = e.run_group(&reqs).unwrap();
                let (l, p) = if lose_first {
                    (out.results()[0], out.results()[1])
                } else {
                    (out.results()[1], out.results()[0])
                };
                if matches!(l, Outcome::Committed(_)) {
                    break;
                }
                let alone = q == 0 && (lose_first || !matches!(p, Outcome::Committed(_)));
                let want = if alone {
                    Outcome::Aborted(Abort::Footprint { call: 0 })
                } else {
                    Outcome::Rejected(Error::Busy(BUSY_RELEASES))
                };
                assert_eq!(l, want, "{room}");
                assert!(blob_head_of(&e, &id).is_some(), "{room}");
                if matches!(p, Outcome::Committed(_)) {
                    beside += 1;
                }
                check_structure(&e);
            }
            assert!(beside > 0);
            assert!(blob_head_of(&e, &id).is_none());
        }
        // Alone, with room for exactly the extents and what it owes.
        let id = ids[2];
        let runs = 40;
        e.free_set().unwrap().cap_release_queue(RELEASE_RUNS);
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        // One changed tree's directory update owed, and the checkpoint.
        let owes = e.checkpoint_need() as usize + OP_RELEASES as usize;
        let lose = Prog(|tx: &mut Tx<'_>| tx.blob(BlobChange::Remove(id)));
        let mut more = 0;
        loop {
            let q = queued(&e);
            e.free_set()
                .unwrap()
                .cap_release_queue(q + owes + runs + more);
            match once(&mut e, &lose) {
                Outcome::Committed(_) => break,
                o => assert_eq!(o, Outcome::Aborted(Abort::Footprint { call: 0 }), "{more}"),
            }
            assert!(blob_head_of(&e, &id).is_some());
            more += 1;
            assert!(more < 2 * OP_RELEASES as usize, "never committed");
        }
        assert!(more > OP_RELEASES as usize, "{more}");
        assert!(blob_head_of(&e, &id).is_none());
        e.free_set().unwrap().cap_release_queue(RELEASE_RUNS);
        e.checkpoint().unwrap();
        check_structure(&e);
    }

    /// A clock that counts its monotonic reads.
    struct Counted<'c> {
        clock: &'c SimClock,
        reads: AtomicU64,
    }

    impl Clock for Counted<'_> {
        fn wall_ms(&self) -> i64 {
            self.clock.wall_ms()
        }

        fn monotonic_ns(&self) -> u64 {
            self.reads.fetch_add(1, SeqCst);
            self.clock.monotonic_ns()
        }
    }

    /// A transaction with a deadline reads the clock at each call; one
    /// without, as the writer's own merge and vacuum steps run, reads
    /// it at none.
    #[test]
    fn only_a_deadline_reads_the_clock_per_call() {
        let s = sim(89);
        let sc = SimClock::new(1);
        let clock = Counted {
            clock: &sc,
            reads: AtomicU64::new(0),
        };
        let db = Db::new(
            Cache::small(&s, FRAMES).unwrap(),
            &clock,
            &DbConfig::default(),
        )
        .unwrap();
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let new = Ops {
            ops: &[Op::TreeNew { tree: 16, kind: 0 }],
            ..Ops::EMPTY
        };
        let one = |e: &mut Engine<'_, &SimStorage, &Counted<'_>>, deadline_ns: u64| {
            let gets = Prog(|tx: &mut Tx<'_>| {
                for _ in 0..1_000 {
                    tx.get(16, b"a", |_| ())?;
                }
                tx.put(Write::Row, 16, b"a", b"1")
            });
            let t = TxnRequest {
                deadline_ns,
                program: &gets,
                ..plain(e)
            };
            let before = clock.reads.load(SeqCst);
            let o = e.run_group(&[Request::Txn(t)]).unwrap().results()[0];
            (o, clock.reads.load(SeqCst) - before)
        };
        let t = TxnRequest {
            program: &new,
            ..plain(&e)
        };
        e.run_group(&[Request::Txn(t)]).unwrap();
        let (o, reads) = one(&mut e, u64::MAX);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(reads < 8, "{reads} clock reads without a deadline");
        let (o, reads) = one(&mut e, sc.monotonic_ns() + 1_000_000_000);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(reads > 1_000, "{reads} clock reads under a deadline");
    }

    /// A discarded group's member runs again without its deadline: it
    /// commits though the clock passed its deadline meanwhile, and its
    /// second pass reads no clock per call.
    #[test]
    fn a_rerun_member_drops_its_deadline() {
        let s = sim(90);
        let sc = SimClock::new(1);
        let clock = Counted {
            clock: &sc,
            reads: AtomicU64::new(0),
        };
        let db = Db::new(
            Cache::small(&s, MIN_ENGINE_FRAMES).unwrap(),
            &clock,
            &DbConfig::default(),
        )
        .unwrap();
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let new = Ops {
            ops: &[Op::TreeNew { tree: 16, kind: 0 }],
            ..Ops::EMPTY
        };
        let t = TxnRequest {
            program: &new,
            ..plain(&e)
        };
        e.run_group(&[Request::Txn(t)]).unwrap();
        let gets = Prog(|tx: &mut Tx<'_>| {
            for _ in 0..1_000 {
                tx.get(16, b"a", |_| ())?;
            }
            tx.put(Write::Row, 16, b"a", b"1")
        });
        // Passes the first member's deadline, then outgrows the cache:
        // the group is discarded and its members run again.
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge = Prog(|tx: &mut Tx<'_>| {
            sc.advance_ms(1_000);
            for k in &keys {
                tx.put(Write::Row, 16, k, &value)?;
            }
            Ok(())
        });
        let a = TxnRequest {
            deadline_ns: sc.monotonic_ns() + 1_000_000,
            program: &gets,
            ..plain(&e)
        };
        let b = TxnRequest {
            program: &huge,
            ..plain(&e)
        };
        let discards = e.discards;
        let before = clock.reads.load(SeqCst);
        let o = e.run_group(&[Request::Txn(a), Request::Txn(b)]).unwrap();
        let reads = clock.reads.load(SeqCst) - before;
        assert_eq!(e.discards - discards, 1);
        let r = o.results();
        assert!(matches!(r[0], Outcome::Committed(_)), "{:?}", r[0]);
        assert!(matches!(r[1], Outcome::Rejected(_)), "{:?}", r[1]);
        // The first pass's 1,001 calls; none again on the second.
        assert!((1_000..1_100).contains(&reads), "{reads} clock reads");
    }

    /// The 257th cache miss of a transaction aborts it `ReadBudget` unread;
    /// the 256 pages it read stay cached, so the retry reads the rest and
    /// commits.
    #[test]
    fn storage_reads_stop_at_256_and_stay_cached() {
        let s = SimStorage::new(0, 32 << 20, 88).unwrap();
        let clock = SimClock::new(1);
        {
            let db = new_db(&s, 2048, &clock);
            let mut e = Engine::create(&db, &options(32 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            // A leaf a row: 400 leaves.
            for k in (0..400u32).step_by(20) {
                commit_one(&mut e, &mut model, puts(16, k..k + 20, 3900, 1));
                if e.needs_checkpoint() {
                    e.checkpoint().unwrap();
                }
            }
            e.checkpoint().unwrap();
        }
        // A cold cache: every leaf is a miss, and the directory's pages
        // the program loads count too.
        let db = new_db(&s, 2048, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        let keys: Vec<Vec<u8>> = (0..400).map(row_key).collect();
        let p = Prog(|tx: &mut Tx<'_>| {
            tx.set_call(1);
            for k in &keys {
                tx.get(16, k, |_| ())?;
            }
            Ok(())
        });
        let reads = || s.stats().unwrap().reads;
        let t = with(&e, &p);
        let before = reads();
        assert_eq!(
            one(&mut e, Request::Txn(t)),
            Outcome::Aborted(Abort::ReadBudget { call: 1 })
        );
        assert_eq!(reads() - before, MAX_READS);
        let before = reads();
        let o = one(&mut e, Request::Txn(t));
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        let rest = reads() - before;
        assert!(rest > 0 && rest < MAX_READS, "{rest}");
        assert_eq!(e.cache().pinned(), 0);
        // Past half the frames the same scan is refused `Footprint` at
        // its 69th page, before its 256 reads; sent again it reads
        // nothing, the pages it reached still cached, and is refused at
        // the same page.
        drop(e);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        assert_eq!(rows(&e, 16).len(), 400);
        let half = (MIN_ENGINE_FRAMES / 2) as u32;
        for send in 0..2 {
            let t = with(&e, &p);
            let before = reads();
            assert_eq!(
                one(&mut e, Request::Txn(t)),
                Outcome::Aborted(Abort::Footprint { call: 1 })
            );
            assert_eq!(e.pages(), half);
            let read = reads() - before;
            if send == 0 {
                assert!(read > 0 && read <= u64::from(half), "{read}");
            } else {
                assert_eq!(read, 0);
            }
            assert_eq!(e.cache().pinned(), 0);
        }
    }

    /// Rows of a leaf each, `leaves` of them in tree 16, written through
    /// a cache of 2,048 frames and checkpointed.
    fn leaf_rows(s: &SimStorage, clock: &SimClock, leaves: u32, size: u64) {
        let db = new_db(s, 2048, clock);
        let mut e = Engine::create(&db, &options(size)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        for k in (0..leaves).step_by(20) {
            commit_one(
                &mut e,
                &mut model,
                puts(16, k..(k + 20).min(leaves), 3900, 1),
            );
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        e.checkpoint().unwrap();
    }

    /// The resend contract (DESIGN.md §12) past the frames: a program
    /// reading 1,400 leaves through 1,024 frames, which once aborted
    /// `Budget` at every send, each send's last reads evicting its
    /// first, is refused `Footprint` as soon as a send reaches its
    /// 513th page, and at every send after; it is never sent for ever.
    #[test]
    fn a_program_past_the_frames_is_refused_not_resent_for_ever() {
        let s = SimStorage::new(0, 48 << 20, 91).unwrap();
        let clock = SimClock::new(1);
        leaf_rows(&s, &clock, 1_400, 40 << 20);
        let db = new_db(&s, 1_024, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        assert_eq!(e.cache().txn_pages(), 512);
        let keys: Vec<Vec<u8>> = (0..1_400).map(row_key).collect();
        let p = Prog(|tx: &mut Tx<'_>| {
            tx.set_call(1);
            for k in &keys {
                tx.get(16, k, |_| ())?;
            }
            Ok(())
        });
        let mut sends = Vec::new();
        let mut pages = Vec::new();
        for _ in 0..6 {
            let t = with(&e, &p);
            sends.push(one(&mut e, Request::Txn(t)));
            pages.push(e.pages());
            assert_eq!(e.cache().pinned(), 0);
        }
        let budget = Outcome::Aborted(Abort::ReadBudget { call: 1 });
        let refused = Outcome::Aborted(Abort::Footprint { call: 1 });
        // The first send's 256 reads, beside the directory's pages open
        // left cached; the second reads past them and stops at the
        // 513th page.
        assert_eq!(sends, [budget, refused, refused, refused, refused, refused]);
        assert!((257..512).contains(&pages[0]), "{pages:?}");
        assert!(pages[1..].iter().all(|&p| p == 512), "{pages:?}");
    }

    /// The bound's edge: a program reaching exactly half the frames runs
    /// to its end, and with one frame fewer is refused `Footprint` at
    /// that page, before reading it, the same at each send.
    #[test]
    fn the_footprint_bound_admits_half_the_frames_and_not_a_page_more() {
        let s = SimStorage::new(0, 16 << 20, 92).unwrap();
        let clock = SimClock::new(1);
        leaf_rows(&s, &clock, 200, 12 << 20);
        let keys: Vec<Vec<u8>> = (0..200).map(row_key).collect();
        // It reads every row, then aborts: nothing applied, so each open
        // finds the same pages.
        let p = Prog(|tx: &mut Tx<'_>| {
            tx.set_call(1);
            for k in &keys {
                tx.get(16, k, |_| ())?;
            }
            tx.set_call(2);
            Err(Stop::Abort(Abort::Constraint { call: 2, code: 7 }))
        });
        let done = Outcome::Aborted(Abort::Constraint { call: 2, code: 7 });
        let pages = {
            let db = new_db(&s, 2048, &clock);
            let (mut e, _) = Engine::open(&db).unwrap();
            assert_eq!(once(&mut e, &p), done);
            e.pages()
        };
        // The leaves, their tree's root and inner pages, and the
        // directory's: fewer than a send's reads.
        assert!(pages > 200 && u64::from(pages) < MAX_READS, "{pages}");
        let reads = || s.stats().unwrap().reads;
        let at = 2 * pages as usize;
        for (frames, end, reached) in [
            (at, done, pages),
            (
                at - 1,
                Outcome::Aborted(Abort::Footprint { call: 1 }),
                pages - 1,
            ),
        ] {
            let db = new_db(&s, frames, &clock);
            let (mut e, _) = Engine::open(&db).unwrap();
            assert_eq!(e.cache().txn_pages(), (frames / 2) as u32);
            for send in 0..2 {
                let before = reads();
                assert_eq!(once(&mut e, &p), end, "{frames} frames, send {send}");
                assert_eq!(e.pages(), reached, "{frames} frames, send {send}");
                assert!(reads() - before <= u64::from(reached));
                assert_eq!(e.cache().pinned(), 0);
            }
        }
    }

    /// A program must be deterministic: a group re-applied after a
    /// discard runs it again, and one that then writes or answers
    /// otherwise, here branching on a counter outside the group's
    /// state, fails the store rather than commit what its first pass,
    /// and the requests judged after it, did not see.
    #[test]
    fn a_program_deciding_otherwise_on_re_apply_fails_the_store() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Mode {
            Deterministic,
            Writes,
            Answers,
            Aborts,
        }
        for mode in [
            Mode::Deterministic,
            Mode::Writes,
            Mode::Answers,
            Mode::Aborts,
        ] {
            let s = sim(89);
            let clock = SimClock::new(1);
            let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
            let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
            let mut model = new_model();
            commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
            let runs = AtomicU64::new(0);
            let p = Prog(|tx: &mut Tx<'_>| {
                let again = runs.fetch_add(1, SeqCst) > 0;
                if again && mode == Mode::Aborts {
                    return Err(Stop::Abort(Abort::Constraint { call: 0, code: 9 }));
                }
                let key: &[u8] = if again && mode == Mode::Writes {
                    b"again"
                } else {
                    b"first"
                };
                tx.put(Write::Row, 16, key, b"1")?;
                tx.result(if again && mode == Mode::Answers {
                    b"2"
                } else {
                    b"1"
                })
            });
            let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
            let value = [2u8; 900];
            let huge: Vec<Op<'_>> = keys
                .iter()
                .map(|k| Op::Put {
                    tree: 16,
                    key: k,
                    value: &value,
                })
                .collect();
            let h = Ops {
                ops: &huge,
                ..Ops::EMPTY
            };
            let r = e.run_group(&[Request::Txn(with(&e, &p)), Request::Txn(with(&e, &h))]);
            assert_eq!(runs.load(SeqCst), 2, "{mode:?}");
            if mode == Mode::Deterministic {
                let o = r.unwrap();
                assert!(matches!(o.results()[0], Outcome::Committed(_)));
                assert_eq!(
                    o.results()[1],
                    Outcome::Rejected(Error::Busy(BUSY_TXN_CACHE))
                );
                assert_eq!(e.answer_result(0), Some(&b"1"[..]));
                assert!(rows(&e, 16).contains_key(&b"first"[..]));
                // The preceding member might have taken the room.
                // The same refusal in a fresh group is final.
                for _ in 0..2 {
                    let out = e.run_group(&[Request::Txn(with(&e, &h))]).unwrap();
                    assert_eq!(
                        out.results(),
                        [Outcome::Aborted(Abort::Footprint { call: 0 })]
                    );
                }
                assert_eq!(rows(&e, 16).len(), 1);
            } else {
                assert_eq!(r.err(), Some(REAPPLY_DIFFERS), "{mode:?}");
                assert!(e.failed() && db.failed());
            }
        }
    }

    /// A receipted program's result is what its receipt stores and what
    /// a resend and a `Resolve` are answered, through a reopen; a resend
    /// does not run the program.
    #[test]
    fn a_receipt_holds_the_programs_result() {
        let s = sim(90);
        let clock = SimClock::new(1);
        let mut db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        let runs = AtomicU64::new(0);
        let p = Prog(|tx: &mut Tx<'_>| {
            runs.fetch_add(1, SeqCst);
            tx.put(Write::Row, 16, b"k", b"vv")?;
            let n = tx.get(16, b"k", <[u8]>::len)?.unwrap_or(0);
            tx.result(b"made ")?;
            tx.result(&[n as u8])
        });
        let t = TxnRequest {
            program: &p,
            ..rtxn(&e, 1, rid(1), b"req", &[])
        };
        let Outcome::Committed(seq) = one(&mut e, Request::Txn(t)) else {
            panic!()
        };
        let want = &b"made \x02"[..];
        assert_eq!(e.answer_result(0), Some(want));
        assert_eq!(head_of(&e, 1, &rid(1)).unwrap().result_len, 6);
        for round in 0..2 {
            assert_eq!(one(&mut e, Request::Txn(t)), Outcome::Committed(seq));
            assert_eq!(e.answer_result(0), Some(want));
            let yes = |_: &[u32]| true;
            assert_eq!(
                one(&mut e, Request::Resolve(resolve_of(&t, &yes))),
                Outcome::Committed(seq)
            );
            assert_eq!(e.answer_result(0), Some(want));
            assert_eq!(runs.load(SeqCst), 1, "round {round}");
            if round == 0 {
                drop(e);
                db = new_db(&s, FRAMES, &clock);
                e = Engine::open(&db).unwrap().0;
            }
        }
    }

    /// The program path allocates nothing after open: gets, cursors,
    /// writes, trees created and dropped, results, aborts, bounds, and a
    /// group discarded and re-applied, its programs run again.
    #[test]
    fn programs_allocate_nothing() {
        let s = SimStorage::with_admission(0, 16 << 20, 91, td_alloc::Alloc::new(8)).unwrap();
        let clock = SimClock::new(1);
        let memory = crate::cache::tests::setup_budget();
        let db = new_db_in(&memory, &s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0), O::New(17, 0)]);
        commit_one(&mut e, &mut model, puts(17, 0..40, 100, 1));
        let work = Prog(|tx: &mut Tx<'_>| {
            let mut c = tx.cursor(
                17,
                Direction::Reverse,
                Start::Edge,
                Start::Excluded(b"k0030"),
            )?;
            let mut n = 0u8;
            while tx.next(&mut c, |_, v| v.len())?.is_some() {
                n = n.wrapping_add(1);
                tx.put(Write::Row, 16, &[n], b"row")?;
            }
            tx.close(c);
            tx.delete(Write::Row, 16, &[1])?;
            tx.get(16, &[2], |_| ())?;
            tx.tree_new(30, 1)?;
            tx.put(Write::Entry, 30, b"x", b"y")?;
            tx.tree_drop(30)?;
            tx.result(&[n])
        });
        let abort = Prog(|tx: &mut Tx<'_>| {
            tx.put(Write::Row, 16, b"z", b"1")?;
            Err(Stop::Abort(Abort::Constraint { call: 0, code: 1 }))
        });
        let over = Prog(|tx: &mut Tx<'_>| loop {
            tx.get(16, b"z", |_| ())?;
        });
        let keys: Vec<[u8; 4]> = (0..600u32).map(u32::to_be_bytes).collect();
        let value = [2u8; 900];
        let huge: Vec<Op<'_>> = keys
            .iter()
            .map(|k| Op::Put {
                tree: 16,
                key: k,
                value: &value,
            })
            .collect();
        let h = Ops {
            ops: &huge,
            ..Ops::EMPTY
        };
        let reqs = [
            Request::Txn(with(&e, &work)),
            Request::Txn(with(&e, &abort)),
            Request::Txn(with(&e, &over)),
            Request::Txn(with(&e, &h)),
        ];
        let discards = e.discards;
        crate::cache::tests::exhaust_setup(&memory);
        let held = memory.used();
        for _ in 0..3 {
            let o = e.run_group(&reqs).unwrap();
            let r = o.results();
            assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
            assert_eq!(
                r[1],
                Outcome::Aborted(Abort::Constraint { call: 0, code: 1 })
            );
            assert_eq!(r[2], Outcome::Aborted(Abort::Budget { call: 0 }));
            assert_eq!(r[3], Outcome::Rejected(Error::Busy(BUSY_TXN_CACHE)));
        }
        assert_eq!(e.discards, discards + 3);
        assert_eq!(memory.used(), held);
        check_structure(&e);
    }

    #[test]
    fn open_retries_a_changing_log_a_bounded_number_of_times() {
        for changes in 0..=RECOVERY_RETRIES + 1 {
            let mut calls = 0;
            let r = retry_open(|| {
                calls += 1;
                if calls <= changes {
                    Err(Error::LogChanged)
                } else {
                    Ok(calls)
                }
            });
            if changes <= RECOVERY_RETRIES {
                assert_eq!(r, Ok(changes + 1));
            } else {
                assert!(matches!(r, Err(Error::Corrupt(_))));
                assert_eq!(calls, RECOVERY_RETRIES + 1);
            }
        }
    }

    /// An open that fails fatally fails its `Db`, which no engine can
    /// then take.
    #[test]
    fn a_fatal_open_fails_the_db() {
        let s = sim(54);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(4 << 20)).unwrap();
        let mut model = new_model();
        commit_one(&mut e, &mut model, vec![O::New(16, 0)]);
        drop(e);
        s.fail_next_sync().unwrap();
        assert!(matches!(Engine::open(&db), Err(Error::Io(_))));
        assert!(db.failed());
        assert_eq!(Engine::open(&db).err(), Some(Error::Failed));
        let db = new_db(&s, FRAMES, &clock);
        let (e, _) = Engine::open(&db).unwrap();
        assert_eq!(user_trees(dump(&e)), model);
    }

    // ---- overflow values (DESIGN.md §8) ----

    /// The value of `key` in `tree` as published, read whole.
    fn value_of(e: &Sim<'_>, tree: u32, key: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![0u8; VALUE_MAX];
        let snap = e.snapshot().unwrap();
        let n = snap.get_into(tree, key, &mut out).unwrap();
        n.map(|n| out[..n].to_vec())
    }

    /// The blocks the store holds live, settled: two checkpoints free
    /// what the commits before them released.
    fn settled_used(e: &mut Sim<'_>) -> u64 {
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        e.free_set().unwrap().used()
    }

    /// A value past the inline limit is stored, a head in its cell and
    /// the rest in overflow pages, up to 64 KiB; one byte more is
    /// refused. Key plus value at the inline limit stays inline.
    #[test]
    fn values_up_to_64_kib_are_stored_past_the_inline_limit() {
        let s = sim(91);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        let long_key = vec![b'q'; KEY_MAX];
        let rows: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b"a".to_vec(), blob_bytes(INLINE_MAX - 1, 1)),
            (b"b".to_vec(), blob_bytes(INLINE_MAX, 2)),
            (b"c".to_vec(), blob_bytes(4000, 3)),
            (b"d".to_vec(), blob_bytes(4001, 4)),
            (b"e".to_vec(), blob_bytes(VALUE_MAX, 5)),
            (long_key.clone(), blob_bytes(VALUE_MAX, 6)),
            (
                long_key[..KEY_MAX - 1].to_vec(),
                blob_bytes(INLINE_MAX - KEY_MAX + 2, 7),
            ),
        ];
        for (k, v) in &rows {
            commit_one(&mut e, &mut model, vec![O::Put(16, k.clone(), v.clone())]);
        }
        let pages: Vec<usize> = rows
            .iter()
            .map(|(k, v)| overflow_pages(k.len(), v.len()))
            .collect();
        assert_eq!(pages, [0, 1, 1, 1, 8, 8, 1]);
        for (k, v) in &rows {
            assert_eq!(value_of(&e, 16, k).as_ref(), Some(v));
        }
        // The inline get refuses every value in overflow pages, as a
        // cursor without a buffer does: 64 KiB, and 2,882 bytes under a
        // 1,119-byte key, short enough for its buffer. One inline reads
        // as ever.
        let no_buffer = Err(Error::Invalid("an overflow value without a buffer"));
        let snap = e.snapshot().unwrap();
        assert_eq!(snap.get(16, b"e", <[u8]>::len), no_buffer);
        assert_eq!(
            snap.get(16, &long_key[..KEY_MAX - 1], <[u8]>::len),
            no_buffer
        );
        drop(snap);
        assert_eq!(
            e.snapshot().unwrap().get(16, b"a", <[u8]>::len),
            Ok(Some(INLINE_MAX - 1))
        );
        let info = e.tree_info(16).unwrap().unwrap();
        assert_eq!(info.overflow, 20);
        assert_eq!(info.rows, rows.len() as u64);
        // One byte past 64 KiB is refused before anything changes.
        let over = T {
            tag: 9,
            ops: vec![O::Put(16, b"f".to_vec(), vec![0; VALUE_MAX + 1])],
        };
        let o = run(&mut e, &[over]).unwrap();
        assert_eq!(
            o.results(),
            &[Outcome::Rejected(Error::Invalid("value too large"))]
        );
        assert_eq!(dump(&e), model);
        check_structure(&e);
        // Reopened, every page is read back from storage.
        e.checkpoint().unwrap();
        drop(e);
        let db = new_db(&s, FRAMES, &clock);
        let (e, _) = Engine::open(&db).unwrap();
        for (k, v) in &rows {
            assert_eq!(value_of(&e, 16, k).as_ref(), Some(v));
        }
        assert_eq!(dump(&e), model);
        check_structure(&e);
    }

    /// Replacing a value in overflow pages by a small one, a small one
    /// by one in overflow pages, and deleting it each give its pages
    /// back: the store settles at the blocks it held before.
    #[test]
    fn replaced_and_deleted_overflow_values_free_their_pages() {
        let s = sim(92);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"x".to_vec(), vec![1; 10])],
        );
        let base = settled_used(&mut e);
        let base_info = e.tree_info(16).unwrap().unwrap();
        let space = e.db().space().unwrap();
        // Small to large: eight pages more.
        let big = blob_bytes(VALUE_MAX, 9);
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"x".to_vec(), big.clone())],
        );
        assert_eq!(settled_used(&mut e), base + 8);
        let info = e.tree_info(16).unwrap().unwrap();
        assert_eq!((info.pages, info.overflow), (base_info.pages + 8, 8));
        assert_eq!(value_of(&e, 16, b"x"), Some(big));
        check_structure(&e);
        // Large to another large in fewer pages, then to small.
        let mid = blob_bytes(20_000, 10);
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"x".to_vec(), mid.clone())],
        );
        assert_eq!(settled_used(&mut e), base + 2);
        assert_eq!(value_of(&e, 16, b"x"), Some(mid));
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"x".to_vec(), vec![2; 10])],
        );
        assert_eq!(settled_used(&mut e), base);
        assert_eq!(
            e.tree_info(16).unwrap().unwrap(),
            TreeInfo {
                root: e.tree_info(16).unwrap().unwrap().root,
                ..base_info
            }
        );
        check_structure(&e);
        // Large again, then deleted: the leaf goes and its pages too.
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"x".to_vec(), blob_bytes(30_000, 11))],
        );
        commit_one(
            &mut e,
            &mut model,
            vec![O::Put(16, b"y".to_vec(), blob_bytes(5_000, 12))],
        );
        assert_eq!(settled_used(&mut e), base + 4 + 1);
        commit_one(
            &mut e,
            &mut model,
            vec![O::Del(16, b"x".to_vec()), O::Del(16, b"y".to_vec())],
        );
        let info = e.tree_info(16).unwrap().unwrap();
        assert_eq!(
            (info.rows, info.pages, info.bytes, info.overflow),
            (0, 0, 0, 0)
        );
        assert_eq!(settled_used(&mut e), base - base_info.pages);
        check_structure(&e);
        assert_eq!(dump(&e), model);
        // What the space stats count as used came back with them.
        let now = e.db().space().unwrap();
        assert_eq!(now.used, space.used - base_info.pages);
    }

    /// A dropped tree gives back its values' overflow pages with its
    /// own, and a discarded group gives back what it wrote.
    #[test]
    fn a_dropped_tree_frees_its_overflow_pages() {
        let s = sim(93);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 17);
        let base = settled_used(&mut e);
        new_tree(&mut e, &mut model, 16);
        let ops: Vec<O> = (0..30u32)
            .map(|k| {
                O::Put(
                    16,
                    row_key(k),
                    blob_bytes(4_500 + 2_000 * k as usize, k as u8),
                )
            })
            .collect();
        for chunk in ops.chunks(5) {
            commit_one(&mut e, &mut model, chunk.to_vec());
        }
        let info = e.tree_info(16).unwrap().unwrap();
        assert!(info.overflow > 60 && info.root.height >= 2, "{info:?}");
        check_structure(&e);
        commit_one(&mut e, &mut model, vec![O::Drop(16)]);
        assert_eq!(settled_used(&mut e), base);
        check_structure(&e);
        assert_eq!(dump(&e), model);
    }

    /// Rows of every size side by side: a scan either way, in steps of
    /// one page, yields each whole, and pauses before a value whose
    /// pages it has no budget for.
    #[test]
    fn a_scan_reads_rows_of_mixed_sizes() {
        let s = sim(94);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        let sizes = [
            0, 7, 3_990, 3_995, 3_996, 8_000, 16_384, 40_000, VALUE_MAX, 100,
        ];
        let mut ops = Vec::new();
        for i in 0..60u32 {
            let n = sizes[i as usize % sizes.len()];
            ops.push(O::Put(16, row_key(i), blob_bytes(n, i as u8)));
        }
        for chunk in ops.chunks(6) {
            commit_one(&mut e, &mut model, chunk.to_vec());
        }
        let want = tree_rows(&model, 16);
        assert_eq!(rows(&e, 16), want);
        let snap = e.snapshot().unwrap();
        let mut value = vec![0u8; VALUE_MAX];
        for dir in [Direction::Forward, Direction::Reverse] {
            let mut c = snap.cursor(16, dir, Start::Edge).unwrap();
            let mut got = Vec::new();
            let mut pauses = 0;
            loop {
                let mut b = Budget { rows: 3, pages: 1 };
                let step = c
                    .next_into(&mut b, &mut value, |k, v| {
                        got.push((k.to_vec(), v.to_vec()));
                        true
                    })
                    .unwrap();
                match step {
                    Step::Done => break,
                    Step::Paused => pauses += 1,
                    Step::Stopped => panic!("{dir:?} stopped"),
                }
            }
            let mut w: Vec<_> = want.clone().into_iter().collect();
            if dir == Direction::Reverse {
                w.reverse();
            }
            assert_eq!(got, w, "{dir:?}");
            assert!(pauses >= 29, "{dir:?} {pauses}");
        }
        // Without a buffer, a value in overflow pages is refused, and the
        // refusal moves nothing.
        let mut c = snap.cursor(16, Direction::Forward, Start::Edge).unwrap();
        let mut b = Budget {
            rows: 10,
            pages: 50,
        };
        let mut seen = 0;
        let r = c.next(&mut b, |_, _| {
            seen += 1;
            true
        });
        assert_eq!(r, Err(Error::Invalid("an overflow value without a buffer")));
        assert_eq!(seen, 4);
        // A buffer that holds the head but not the value is refused
        // before any of its pages is read or charged.
        let mut short = vec![0u8; 3_900];
        let mut b = Budget { rows: 1, pages: 50 };
        let r = c.next_into(&mut b, &mut short, |_, _| true);
        assert_eq!(r, Err(Error::Invalid("a value past its buffer")));
        assert_eq!(b, Budget { rows: 1, pages: 50 });
        let mut first = None;
        let mut b = Budget { rows: 1, pages: 50 };
        c.next_into(&mut b, &mut value, |k, v| {
            first = Some((k.to_vec(), v.len()));
            true
        })
        .unwrap();
        assert_eq!(first, Some((row_key(4), 3_996)));
    }

    /// A program reads values in overflow pages through its gets and a
    /// cursor, under its own writes, and writes them back.
    #[test]
    fn programs_read_and_write_overflow_values() {
        let s = sim(95);
        let clock = SimClock::new(1);
        let db = new_db(&s, FRAMES, &clock);
        let mut e = Engine::create(&db, &options(8 << 20)).unwrap();
        let mut model = new_model();
        new_tree(&mut e, &mut model, 16);
        let a = blob_bytes(VALUE_MAX, 1);
        let b = blob_bytes(9_000, 2);
        commit_one(
            &mut e,
            &mut model,
            vec![
                O::Put(16, b"a".to_vec(), a.clone()),
                O::Put(16, b"b".to_vec(), b.clone()),
                O::Put(16, b"c".to_vec(), vec![3; 5]),
            ],
        );
        let copy = Prog(|tx: &mut Tx<'_>| {
            let got = tx.get(16, b"a", <[u8]>::to_vec)?.unwrap();
            assert_eq!(got, a);
            tx.put(Write::Row, 16, b"d", &got)?;
            tx.put(Write::Row, 16, b"b", &got[..20_000])?;
            let mut c = tx.cursor(16, Direction::Forward, Start::Edge, Start::Edge)?;
            let mut seen = Vec::new();
            while let Some(r) = tx.next(&mut c, |k, v| (k.to_vec(), v.to_vec()))? {
                seen.push(r);
            }
            tx.close(c);
            let want: Vec<(Vec<u8>, Vec<u8>)> = vec![
                (b"a".to_vec(), a.clone()),
                (b"b".to_vec(), a[..20_000].to_vec()),
                (b"c".to_vec(), vec![3; 5]),
                (b"d".to_vec(), a.clone()),
            ];
            assert_eq!(seen, want);
            Ok(())
        });
        assert!(matches!(once(&mut e, &copy), Outcome::Committed(_)));
        assert_eq!(value_of(&e, 16, b"d"), Some(a.clone()));
        assert_eq!(value_of(&e, 16, b"b"), Some(a[..20_000].to_vec()));
        check_structure(&e);
    }

    /// Overflow pages a group writes stay pinned until it seals. A
    /// member that reads past the cache would otherwise write them out
    /// early; a later member refused part way then discards the group,
    /// and the re-applied members, allocating the same blocks and
    /// pressing the cache again, would write them a second time before
    /// the group's sync.
    #[test]
    fn a_discarded_group_never_wrote_its_overflow_pages() {
        let s = sim(96);
        let clock = SimClock::new(1);
        let db = new_db(&s, MIN_ENGINE_FRAMES, &clock);
        let mut e = Engine::create(&db, &options(16 << 20)).unwrap();
        let mut model = new_model();
        for tree in 16..19 {
            new_tree(&mut e, &mut model, tree);
        }
        // Tree 18: 240 leaves, nearly twice what the cache holds.
        for chunk in (0..480u32).collect::<Vec<_>>().chunks(20) {
            commit_one(&mut e, &mut model, puts(18, chunk.iter().copied(), 3900, 1));
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
        }
        e.checkpoint().unwrap();
        e.checkpoint().unwrap();
        let big = Prog(|tx: &mut Tx<'_>| {
            for k in 0..3u32 {
                tx.put(Write::Row, 16, &row_key(k), &blob_bytes(VALUE_MAX, k as u8))?;
            }
            Ok(())
        });
        // Four members read its 240 leaves, 60 each: one program may
        // reach at most half the cache's pages (`Footprint`).
        let quarter = |q: u32| {
            Prog(move |tx: &mut Tx<'_>| {
                for k in (q * 120..(q + 1) * 120).step_by(2) {
                    tx.get(18, &row_key(k), |_| ())?;
                }
                Ok(())
            })
        };
        let reads = [quarter(0), quarter(1), quarter(2), quarter(3)];
        // Puts that would pin past half the cache: refused part way.
        let pin = Prog(|tx: &mut Tx<'_>| {
            for k in 0..400u32 {
                tx.put(Write::Row, 17, &row_key(k), &[3; 1900])?;
            }
            Ok(())
        });
        let syncs = s.stats().unwrap().syncs;
        let o = e
            .run_group(&[
                Request::Txn(with(&e, &big)),
                Request::Txn(with(&e, &reads[0])),
                Request::Txn(with(&e, &reads[1])),
                Request::Txn(with(&e, &reads[2])),
                Request::Txn(with(&e, &reads[3])),
                Request::Txn(with(&e, &pin)),
            ])
            .unwrap();
        let r = o.results().to_vec();
        assert!(
            r[..5].iter().all(|o| matches!(o, Outcome::Committed(_))),
            "{r:?}"
        );
        assert!(!matches!(r[5], Outcome::Committed(_)), "{r:?}");
        assert_eq!(e.discards, 1);
        // One group, one sync, and no block written twice before it.
        assert_eq!(s.stats().unwrap().syncs, syncs + 1);
        assert_eq!(s.stats().unwrap().unsynced_rewrites, 0);
        for k in 0..3u32 {
            assert_eq!(
                value_of(&e, 16, &row_key(k)),
                Some(blob_bytes(VALUE_MAX, k as u8))
            );
        }
        check_structure(&e);
    }

    /// Values in overflow pages survive a power cut at every write and
    /// sync under every fate: recovery replays their puts, replacements,
    /// deletes and the drop of their tree into pages of its own, and the
    /// structure, each page reached once, verifies.
    #[test]
    fn overflow_values_survive_a_cut_at_every_write() {
        let mut tag = 0;
        let big = |k: u32, n: usize| O::Put(16, row_key(k), blob_bytes(n, k as u8 ^ n as u8));
        let acts = vec![
            group_of(
                vec![O::New(16, 1), big(0, 4_001), big(1, VALUE_MAX), big(2, 100)],
                2,
                &mut tag,
            ),
            Act::Checkpoint,
            group_of(
                vec![
                    big(0, 100),
                    big(2, 30_000),
                    O::Del(16, row_key(1)),
                    big(3, 16_384),
                ],
                1,
                &mut tag,
            ),
            group_of(vec![big(1, 9_000), big(3, 20), big(4, 50_000)], 3, &mut tag),
            Act::Checkpoint,
            group_of(vec![big(5, 12_000), O::Drop(16)], 1, &mut tag),
        ];
        let states = states_of(&acts);
        let clock = SimClock::new(1);
        let mut cut = 0;
        loop {
            let mut done = false;
            for fate in [0, 1, 2, 3] {
                let s = sim(cut * 8 + fate + 1_000);
                let ran = run_acts(&s, &clock, &acts, &states, cut);
                done |= ran.completed;
                crash(&s, fate, ran.ring);
                recovered(
                    &s,
                    &clock,
                    &states,
                    ran.acked,
                    &format!("cut {cut} fate {fate}"),
                );
            }
            if done {
                break;
            }
            cut += 1;
        }
        assert!(cut > 40, "{cut} cuts");
    }
}
