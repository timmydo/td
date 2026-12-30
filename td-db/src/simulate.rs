//! The deterministic simulation soak (DESIGN.md §19, "Soak").
//!
//! One seed and a step budget determine a run: the store's geometry,
//! cache and workload shape, every operation and every fault are drawn
//! from it, and the engine runs on one thread over [`SimStorage`] and
//! [`SimClock`], so a seed replays its run exactly. A run commits
//! groups of transactions over several trees (splits, merges, drops,
//! blobs, checkpoints, a ring that wraps), injects crashes with seeded
//! unit fates, failed syncs and writes, cuts recovery itself, damages
//! what the design tolerates, and reopens after every failure. After
//! every group and every recovery it holds the oracles:
//!
//! - model: the content digest equals the [`Model`]'s, and every query
//!   (point gets, ranges both ways, blob reads, through snapshots held
//!   across groups) answers as the model does;
//! - durability: the recovered commit is at or after the last
//!   acknowledged one and at most the call in flight's, the call's
//!   transactions found by their receipts, and every receipt agrees
//!   with a transaction;
//! - structure: `verify` passes after every recovery, nothing is left
//!   reserved and nothing was rewritten between syncs;
//! - damage past tolerance, in a run's last phase, gives `Corrupt` or a
//!   refusal, or the model at a commit, never another answer.
//!
//! An engine error is excused only when it is what a fault the run
//! injected, and the storage's counts show fired, makes the engine
//! answer; any other error breaks an oracle.
//!
//! Memory is the caller's [`Budget`]: the model, the workload's batch
//! and the run's scratch charge it.

use crate::blob::{self, BlobChange, BLOBS, MAX_FRAME, MAX_READ, MAX_UPLOAD_MS};
use crate::btree::{Budget as Pace, Direction, Start, Step};
use crate::cache::Cache;
use crate::checksum::sha256_parts;
use crate::db::{Db, DbConfig, Pins, Snapshot, SnapshotCursor, Sweep, DEFAULT_SNAPSHOT_MAX_MS};
use crate::engine::{
    Abort, Engine, Grow, GrowState, Grown, Outcome, Request, TreeInfo, TxnRequest, Why,
    BACKOFF_MAX_NS, BACKOFF_MIN_NS, DIRECTORY, MIN_ENGINE_FRAMES, TAIL_WAIT_NS,
};
use crate::error::{Error, BUSY_LOG_FULL, BUSY_RELEASES, BUSY_SPACE_WAIT};
use crate::freeset::Layout;
use crate::io::{Clock, IoKind, IoOp, Storage};
use crate::key::KEY_MAX;
use crate::layout::{BLOCK64, LOG_FIRST, SECTOR};
use crate::log::Op;
use crate::pace::{GROW_WAIT_NS, NEEDED_PAUSE};
use crate::page::{INLINE_MAX, VALUE_MAX};
use crate::receipt::{self, Status, RECEIPTS, RECEIPT_EXPIRY};
use crate::sim::{ExtendFault, Fate, Faults, Rng, SimClock, SimStats, SimStorage};
use crate::store::CreateOptions;
use crate::superblock::{self, pair_slots};
use crate::txn::Ops;
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use td_alloc::{Budget, BudgetMap, BudgetVec};
use td_primitives::sha::{Digest, Sha256};

/// Steps a run takes when the caller names none.
pub const DEFAULT_STEPS: u64 = 400;
/// The memory a run of [`DEFAULT_STEPS`] is given by `td-db-sim`; a
/// run of any size stays far below it.
pub const RUN_BUDGET: usize = 512 << 20;
/// The free set's layout in every simulated store: scaled down, so a
/// store of a few MiB has several index pages (DESIGN.md §19).
const LAYOUT: Layout = Layout::SCALED;

/// The role every simulated transaction runs as.
const ROLE: u16 = 1;
/// The wall clock a run starts at.
const START_MS: i64 = 1_000_000;
/// Rows a scan reads at a time: small, so cursors resume often.
const SCAN: Pace = Pace { rows: 37, pages: 5 };
/// User trees a workload may use, from the first user tree.
pub const VIEW_TREES: usize = 8;
/// The longest key a workload makes.
const KEY_BUF: usize = 64;
/// Steps of a run's damaged phase.
const DAMAGE_STEPS: u64 = 24;
/// Opens in a row recovery may be cut at.
const RECOVERY_CUTS: u32 = 3;
/// Opens in a row that may meet a scheduled read error.
const FLAKY_OPENS: u32 = 3;
/// The largest blob a run's store takes (`DbConfig::blob_max`).
const BLOB_MAX: u64 = 4 << 20;
/// A growth's slice in the simulator: 128 KiB, so a few MiB of growth
/// is many slices.
const SLICE: u64 = 16;

fn no_memory<T>(_: T) -> Error {
    Error::Alloc
}

// ---- the reference model ----

/// Bytes the model owns, ordered as the engine orders keys.
pub struct Bytes(BudgetVec<u8>);

impl Bytes {
    pub fn copy(budget: &Budget, b: &[u8]) -> Result<Self, Error> {
        let mut v = td_alloc::BudgetVec::with_capacity(budget, b.len()).map_err(no_memory)?;
        v.try_extend_from_slice(b).map_err(no_memory)?;
        Ok(Self(v))
    }

    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl Borrow<[u8]> for Bytes {
    fn borrow(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for Bytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for Bytes {}

impl PartialOrd for Bytes {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Bytes {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = self.as_slice();
        write!(f, "{}:", b.len())?;
        for x in b.iter().take(24) {
            write!(f, "{x:02x}")?;
        }
        if b.len() > 24 {
            f.write_str("..")?;
        }
        Ok(())
    }
}

/// One tree of the model: its kind and its rows in key order.
pub struct Tree {
    kind: u8,
    rows: BudgetMap<Bytes, Bytes>,
}

impl Tree {
    pub fn kind(&self) -> u8 {
        self.kind
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.rows.get(key).map(Bytes::as_slice)
    }

    /// The row at position `i` in key order.
    pub fn row(&self, i: usize) -> Option<(&[u8], &[u8])> {
        self.rows
            .get_index(i)
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    /// Every row in key order.
    pub fn rows(&self) -> impl DoubleEndedIterator<Item = (&[u8], &[u8])> + ExactSizeIterator {
        self.rows.iter().map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    /// The position of the first row at or above `key`.
    pub fn lower_bound(&self, key: &[u8]) -> usize {
        let (mut lo, mut hi) = (0, self.rows.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.row(mid) {
                Some((k, _)) if k < key => lo = mid + 1,
                _ => hi = mid,
            }
        }
        lo
    }
}

impl PartialEq for Tree {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.rows().eq(other.rows())
    }
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "kind {} ", self.kind)?;
        f.debug_map().entries(self.rows.iter()).finish()
    }
}

/// The reference model (DESIGN.md §19, "Oracles"): one ordered map per
/// tree a client created and each blob's references, applying the same
/// logical operations the engine commits. The engine's own trees (the
/// directory, blobs and receipts) are not in it; blobs are by id and
/// reference count. A [`tracked`](Self::tracked) model keeps its
/// order-free digest up to date as operations apply, so a run can
/// record one per commit; any other computes it when asked.
pub struct Model {
    budget: Budget,
    trees: BudgetMap<u32, Tree>,
    blobs: BudgetMap<[u8; 32], u64>,
    set: Option<[u8; 32]>,
}

const UNKNOWN_TREE: Error = Error::Invalid("model: unknown tree");

fn tree_element(id: u32, kind: u8) -> [u8; 32] {
    sha256_parts(&[b"T", &id.to_be_bytes(), &[kind]])
}

fn row_element(id: u32, key: &[u8], value: &[u8]) -> [u8; 32] {
    let (k, v) = (key.len() as u64, value.len() as u64);
    sha256_parts(&[
        b"R",
        &id.to_be_bytes(),
        &k.to_be_bytes(),
        key,
        &v.to_be_bytes(),
        value,
    ])
}

fn blob_element(id: &[u8; 32], refs: u64) -> [u8; 32] {
    sha256_parts(&[b"B", id, &refs.to_be_bytes()])
}

fn mix(set: &mut [u8; 32], element: [u8; 32]) {
    for (s, e) in set.iter_mut().zip(element) {
        *s ^= e;
    }
}

/// Mix an element into a tracked digest, hashing it only then.
fn track(set: &mut Option<[u8; 32]>, element: impl FnOnce() -> [u8; 32]) {
    if let Some(set) = set {
        mix(set, element());
    }
}

impl Model {
    /// An empty model charged to `budget`.
    pub fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            budget: budget.try_clone().map_err(no_memory)?,
            trees: BudgetMap::new(budget).map_err(no_memory)?,
            blobs: BudgetMap::new(budget).map_err(no_memory)?,
            set: None,
        })
    }

    /// An empty model that keeps its order-free digest as it applies.
    pub fn tracked(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            set: Some([0; 32]),
            ..Self::new(budget)?
        })
    }

    /// A copy charged to the same budget.
    pub fn try_copy(&self) -> Result<Self, Error> {
        let mut m = Self::new(&self.budget)?;
        for (&id, t) in self.trees.iter() {
            let mut rows =
                td_alloc::BudgetMap::with_capacity(&self.budget, t.len()).map_err(no_memory)?;
            for (k, v) in t.rows() {
                rows.try_insert(Bytes::copy(&self.budget, k)?, Bytes::copy(&self.budget, v)?)
                    .map_err(no_memory)?;
            }
            m.trees
                .try_insert(id, Tree { kind: t.kind, rows })
                .map_err(no_memory)?;
        }
        for (id, &refs) in self.blobs.iter() {
            m.blobs.try_insert(*id, refs).map_err(no_memory)?;
        }
        m.set = self.set;
        Ok(m)
    }

    pub fn tree(&self, id: u32) -> Option<&Tree> {
        self.trees.get(&id)
    }

    /// Every tree, by id.
    pub fn trees(&self) -> impl DoubleEndedIterator<Item = (u32, &Tree)> + ExactSizeIterator {
        self.trees.iter().map(|(&id, t)| (id, t))
    }

    /// Every blob, by id, with its references.
    pub fn blobs(&self) -> impl DoubleEndedIterator<Item = (&[u8; 32], u64)> + ExactSizeIterator {
        self.blobs.iter().map(|(id, &refs)| (id, refs))
    }

    pub fn blob_refs(&self, id: &[u8; 32]) -> u64 {
        self.blobs.get(id).copied().unwrap_or(0)
    }

    /// Forget tree `id`, as a test that compares only some trees does;
    /// a tracked digest forgets it too.
    pub fn remove_tree(&mut self, id: u32) {
        if let Some(t) = self.trees.remove(&id) {
            track(&mut self.set, || tree_element(id, t.kind));
            for (k, v) in t.rows() {
                track(&mut self.set, || row_element(id, k, v));
            }
        }
    }

    /// The order-free digest: every tree, row and blob reference count
    /// hashed alone and the hashes combined, as a scan's
    /// [`Digests::set`] combines them.
    pub fn set_digest(&self) -> [u8; 32] {
        self.set.unwrap_or_else(|| self.computed_set_digest())
    }

    /// The order-free digest from the trees and blobs as they stand.
    fn computed_set_digest(&self) -> [u8; 32] {
        let mut set = [0; 32];
        for (&id, t) in self.trees.iter() {
            mix(&mut set, tree_element(id, t.kind));
            for (k, v) in t.rows() {
                mix(&mut set, row_element(id, k, v));
            }
        }
        for (id, &refs) in self.blobs.iter() {
            mix(&mut set, blob_element(id, refs));
        }
        set
    }

    /// The content digest, as [`digests`] computes it of a snapshot.
    pub fn digest(&self) -> [u8; 32] {
        let mut c = Content::new();
        for (&id, t) in self.trees.iter() {
            c.tree(id, t.kind);
            for (k, v) in t.rows() {
                c.row(id, k, v);
            }
            c.tree_end();
        }
        c.blobs_begin();
        for (id, &refs) in self.blobs.iter() {
            c.blob(id, refs);
        }
        c.finish().ordered
    }

    /// Apply one operation the engine committed. One the model cannot
    /// take (an unknown tree, a tree made twice, a reference below
    /// zero) is `Invalid`, naming the model. Every copy and insertion
    /// that can fail comes before the tracked digest changes, so a
    /// failed apply leaves the model as it was.
    pub fn apply(&mut self, op: &Op<'_>) -> Result<(), Error> {
        let Model {
            budget,
            trees,
            blobs,
            set,
        } = self;
        match *op {
            Op::Put { tree, key, value } => {
                let t = trees.get_mut(&tree).ok_or(UNKNOWN_TREE)?;
                let new = Bytes::copy(budget, value)?;
                if let Some(old) = t.rows.get_mut(key) {
                    let old = std::mem::replace(old, new);
                    track(set, || row_element(tree, key, old.as_slice()));
                } else {
                    let k = Bytes::copy(budget, key)?;
                    t.rows.try_insert(k, new).map_err(no_memory)?;
                }
                track(set, || row_element(tree, key, value));
            }
            Op::Delete { tree, key } => {
                let t = trees.get_mut(&tree).ok_or(UNKNOWN_TREE)?;
                if let Some(old) = t.rows.remove(key) {
                    track(set, || row_element(tree, key, old.as_slice()));
                }
            }
            Op::TreeNew { tree, kind } => {
                if trees.contains_key(&tree) {
                    return Err(Error::Invalid("model: tree exists"));
                }
                let rows = BudgetMap::new(budget).map_err(no_memory)?;
                trees
                    .try_insert(tree, Tree { kind, rows })
                    .map_err(no_memory)?;
                track(set, || tree_element(tree, kind));
            }
            Op::TreeDrop { tree } => {
                let t = trees.remove(&tree).ok_or(UNKNOWN_TREE)?;
                track(set, || tree_element(tree, t.kind));
                for (k, v) in t.rows() {
                    track(set, || row_element(tree, k, v));
                }
            }
            Op::BlobRef { id, delta } => {
                let old = blobs.get(id).copied().unwrap_or(0);
                let new = i128::from(old) + i128::from(delta);
                let new = u64::try_from(new).map_err(|_| Error::Invalid("model: reference"))?;
                if new > 0 {
                    blobs.try_insert(*id, new).map_err(no_memory)?;
                } else {
                    blobs.remove(id);
                }
                if old > 0 {
                    track(set, || blob_element(id, old));
                }
                if new > 0 {
                    track(set, || blob_element(id, new));
                }
            }
            Op::BlobLink { .. } => {}
        }
        Ok(())
    }

    /// The published state of `snap` as a model, charged to `budget`:
    /// every tree but the engine's, each read by a cursor in small
    /// steps, and each blob's references, its bytes read whole and
    /// required to hash to its id. Directory entries that disagree with
    /// the trees they describe are `Invalid`, naming the model.
    pub fn of<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
    ) -> Result<Self, Error> {
        let mut m = Self::new(budget)?;
        let dir = directory(snap, budget)?;
        let mut value = BudgetVec::filled(budget, VALUE_MAX, 0u8).map_err(no_memory)?;
        if u64::from(snap.published().trees) != dir.len() as u64 {
            return Err(Error::Invalid("model: directory count"));
        }
        for &(id, info) in dir.iter() {
            if snap.tree_info(id)? != Some(info) {
                return Err(Error::Invalid("model: tree info"));
            }
            if engine_tree(id) {
                continue;
            }
            m.apply(&Op::TreeNew {
                tree: id,
                kind: info.kind,
            })?;
            scan_values(snap, id, SCAN, &mut value, |k, v| {
                m.apply(&Op::Put {
                    tree: id,
                    key: k,
                    value: v,
                })
            })?;
        }
        let mut buf = BudgetVec::filled(budget, MAX_READ, 0u8).map_err(no_memory)?;
        if dir.iter().any(|&(id, _)| id == BLOBS) {
            let mut heads = BudgetVec::new(budget).map_err(no_memory)?;
            scan(snap, BLOBS, SCAN, |k, v| {
                if let Some(id) = head_id(k) {
                    let refs = blob::Head::decode(v)?.refs;
                    heads.try_push((id, refs)).map_err(no_memory)?;
                }
                Ok(())
            })?;
            for &(id, refs) in heads.iter() {
                // A manifest outlives no reference (DESIGN.md §11).
                if refs == 0 {
                    return Err(Error::Invalid("model: blob without references"));
                }
                let b = snap
                    .blob(&id)?
                    .ok_or(Error::Invalid("model: blob not found"))?;
                if b.refs() != refs {
                    return Err(Error::Invalid("model: blob references"));
                }
                let mut h = Sha256::new();
                let mut at = 0;
                while at < b.len() {
                    let n = b.read(at, &mut buf)?;
                    if n == 0 {
                        return Err(Error::Invalid("model: blob read nothing"));
                    }
                    h.update(buf.get(..n).unwrap_or_default());
                    at += n as u64;
                }
                if h.finalize() != id {
                    return Err(Error::Invalid("model: blob bytes"));
                }
                m.apply(&Op::BlobRef {
                    id: &id,
                    delta: i32::try_from(refs).map_err(|_| Error::Invalid("model: refs"))?,
                })?;
            }
        }
        Ok(m)
    }
}

impl PartialEq for Model {
    fn eq(&self, other: &Self) -> bool {
        self.trees.len() == other.trees.len()
            && self
                .trees
                .iter()
                .zip(other.trees.iter())
                .all(|(a, b)| a == b)
            && self.blobs.len() == other.blobs.len()
            && self
                .blobs
                .iter()
                .zip(other.blobs.iter())
                .all(|(a, b)| a == b)
    }
}

impl fmt::Debug for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Model")
            .field("trees", &DebugMap(&self.trees))
            .field("blobs", &DebugMap(&self.blobs))
            .finish()
    }
}

struct DebugMap<'a, K, V>(&'a BudgetMap<K, V>);

impl<K: fmt::Debug, V: fmt::Debug> fmt::Debug for DebugMap<'_, K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.0.iter()).finish()
    }
}

/// The trees the engine makes and keeps itself.
fn engine_tree(id: u32) -> bool {
    id == DIRECTORY || id == BLOBS || id == RECEIPTS || id == RECEIPT_EXPIRY
}

/// A blob manifest's first row's id.
fn head_id(key: &[u8]) -> Option<[u8; 32]> {
    if key.len() != blob::KEY_LEN || key.last() != Some(&0) {
        return None;
    }
    key.get(..32)?.try_into().ok()
}

/// Every directory entry of `snap`, in tree order.
fn directory<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    budget: &Budget,
) -> Result<BudgetVec<(u32, TreeInfo)>, Error> {
    let mut dir = BudgetVec::new(budget).map_err(no_memory)?;
    scan(snap, DIRECTORY, SCAN, |k, v| {
        let id = <[u8; 4]>::try_from(k)
            .map(u32::from_be_bytes)
            .map_err(|_| Error::Invalid("model: directory key"))?;
        dir.try_push((id, TreeInfo::decode(v)?)).map_err(no_memory)
    })?;
    Ok(dir)
}

/// Every row of `tree` in `snap`, in key order, `pace` at a time; its
/// values inline, as the engine's trees hold them.
fn scan<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    tree: u32,
    pace: Pace,
    f: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    scan_in(snap, tree, pace, None, f)
}

/// [`scan`] of a client's tree, each value read into `value`, one in
/// overflow pages included.
fn scan_values<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    tree: u32,
    pace: Pace,
    value: &mut [u8],
    f: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    scan_in(snap, tree, pace, Some(value), f)
}

fn scan_in<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    tree: u32,
    pace: Pace,
    mut value: Option<&mut [u8]>,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut c = snap.cursor(tree, Direction::Forward, Start::Edge)?;
    let mut failed = None;
    loop {
        let mut p = pace;
        let mut row = |k: &[u8], v: &[u8]| match f(k, v) {
            Ok(()) => true,
            Err(e) => {
                failed = Some(e);
                false
            }
        };
        let step = match value.as_deref_mut() {
            Some(buf) => c.next_into(&mut p, buf, &mut row)?,
            None => c.next(&mut p, &mut row)?,
        };
        if let Some(e) = failed {
            return Err(e);
        }
        if step == Step::Done {
            return Ok(());
        }
    }
}

/// The content digest's encoding (DESIGN.md §19), shared by the model
/// and a snapshot's scan: for each tree a client made, in id order,
/// `01`, its id and kind, then each row in key order as `01`,
/// `klen:u16`, the key, `vlen:u32` and the value, then `00`; then
/// `00`, and each blob as `01`, its id and `refs:u64`; then `00`.
struct Content {
    h: Sha256,
    set: [u8; 32],
}

/// A state's two digests: the content digest, ordered, and the
/// order-free one a model keeps as it applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Digests {
    pub ordered: [u8; 32],
    pub set: [u8; 32],
}

const CONTENT_TAG: &[u8] = b"td-db sim content 1\n";

impl Content {
    fn new() -> Self {
        let mut h = Sha256::new();
        h.update(CONTENT_TAG);
        Self { h, set: [0; 32] }
    }

    fn tree(&mut self, id: u32, kind: u8) {
        self.h.update(&[1]);
        self.h.update(&id.to_be_bytes());
        self.h.update(&[kind]);
        mix(&mut self.set, tree_element(id, kind));
    }

    fn row(&mut self, id: u32, k: &[u8], v: &[u8]) {
        self.h.update(&[1]);
        self.h.update(&(k.len() as u16).to_be_bytes());
        self.h.update(k);
        self.h.update(&(v.len() as u32).to_be_bytes());
        self.h.update(v);
        mix(&mut self.set, row_element(id, k, v));
    }

    fn tree_end(&mut self) {
        self.h.update(&[0]);
    }

    fn blobs_begin(&mut self) {
        self.h.update(&[0]);
    }

    fn blob(&mut self, id: &[u8; 32], refs: u64) {
        self.h.update(&[1]);
        self.h.update(id);
        self.h.update(&refs.to_be_bytes());
        mix(&mut self.set, blob_element(id, refs));
    }

    fn finish(mut self) -> Digests {
        self.h.update(&[0]);
        Digests {
            ordered: self.h.finalize(),
            set: self.set,
        }
    }
}

/// The digests of `snap`'s published state, every tree read by a
/// cursor in small steps; the directory's entries are held in
/// `budget` while the trees are read.
pub fn digests<S: Storage, C: Clock>(
    snap: &Snapshot<'_, S, C>,
    budget: &Budget,
) -> Result<Digests, Error> {
    let dir = directory(snap, budget)?;
    let mut value = BudgetVec::filled(budget, VALUE_MAX, 0u8).map_err(no_memory)?;
    let mut c = Content::new();
    for &(id, info) in dir.iter() {
        if engine_tree(id) {
            continue;
        }
        c.tree(id, info.kind);
        scan_values(snap, id, SCAN, &mut value, |k, v| {
            c.row(id, k, v);
            Ok(())
        })?;
        c.tree_end();
    }
    c.blobs_begin();
    if dir.iter().any(|&(id, _)| id == BLOBS) {
        scan(snap, BLOBS, SCAN, |k, v| {
            if let Some(id) = head_id(k) {
                c.blob(&id, blob::Head::decode(v)?.refs);
            }
            Ok(())
        })?;
    }
    Ok(c.finish())
}

// ---- the workload ----

/// A blob a workload uploads: its bytes are a function of `seed` and
/// `len`, so they are made again to upload, compare and hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobSpec {
    pub id: [u8; 32],
    pub len: u64,
    pub seed: u64,
}

impl BlobSpec {
    pub fn new(len: u64, seed: u64) -> Self {
        let mut h = Sha256::new();
        let mut buf = [0u8; 4096];
        let mut at = 0;
        while at < len {
            let n = (len - at).min(buf.len() as u64) as usize;
            let part = buf.get_mut(..n).unwrap_or_default();
            Self::bytes(seed, at, part);
            h.update(part);
            at += n as u64;
        }
        Self {
            id: h.finalize(),
            len,
            seed,
        }
    }

    fn bytes(seed: u64, offset: u64, out: &mut [u8]) {
        for (p, b) in (offset..).zip(out.iter_mut()) {
            let word = Rng::new(seed ^ (p / 8).wrapping_mul(0x9e37_79b9_7f4a_7c15)).next_u64();
            *b = word
                .to_le_bytes()
                .get((p % 8) as usize)
                .copied()
                .unwrap_or(0);
        }
    }

    /// The blob's bytes from `offset`, to fill `out`.
    pub fn fill(&self, offset: u64, out: &mut [u8]) {
        Self::bytes(self.seed, offset, out)
    }

    /// Whether `got` is the blob's bytes from `offset`.
    pub fn matches(&self, offset: u64, got: &[u8]) -> bool {
        let mut want = [0u8; 512];
        got.chunks(want.len())
            .zip((offset..).step_by(want.len()))
            .all(|(part, at)| {
                let w = want.get_mut(..part.len()).unwrap_or_default();
                self.fill(at, w);
                w == part
            })
    }
}

/// One operation of a generated transaction.
#[derive(Clone, Copy, Debug)]
pub enum SimOp<'a> {
    Tree(Op<'a>),
    /// Upload this blob and reference it.
    BlobAdd(BlobSpec),
    /// Drop a reference to this blob.
    BlobRemove([u8; 32]),
}

impl SimOp<'_> {
    /// Apply to `model` as the engine commits it.
    pub fn apply(&self, model: &mut Model) -> Result<(), Error> {
        match self {
            SimOp::Tree(op) => model.apply(op),
            SimOp::BlobAdd(spec) => model.apply(&Op::BlobRef {
                id: &spec.id,
                delta: 1,
            }),
            SimOp::BlobRemove(id) => model.apply(&Op::BlobRef { id, delta: -1 }),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Gen {
    Put {
        tree: u32,
        key: (usize, usize),
        value: (usize, usize),
    },
    Delete {
        tree: u32,
        key: (usize, usize),
    },
    New {
        tree: u32,
        kind: u8,
    },
    Drop {
        tree: u32,
    },
    BlobAdd(BlobSpec),
    BlobRemove([u8; 32]),
}

/// A generated group: its transactions' operations, their keys and
/// values in one buffer. An operation can be skipped after the fact,
/// as an upload the store refused is.
pub struct Batch {
    ops: BudgetVec<(Gen, bool)>,
    bytes: BudgetVec<u8>,
    ends: BudgetVec<usize>,
}

impl Batch {
    pub fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            ops: BudgetVec::new(budget).map_err(no_memory)?,
            bytes: BudgetVec::new(budget).map_err(no_memory)?,
            ends: BudgetVec::new(budget).map_err(no_memory)?,
        })
    }

    pub fn clear(&mut self) {
        self.ops.clear();
        self.bytes.clear();
        self.ends.clear();
    }

    pub fn txns(&self) -> usize {
        self.ends.len()
    }

    fn span(&self, txn: usize) -> (usize, usize) {
        let start = match txn.checked_sub(1) {
            Some(p) => self.ends.get(p).copied().unwrap_or(0),
            None => 0,
        };
        (start, self.ends.get(txn).copied().unwrap_or(start))
    }

    fn slice(&self, (a, b): (usize, usize)) -> &[u8] {
        self.bytes.get(a..b).unwrap_or_default()
    }

    fn sim_op(&self, gen: Gen) -> SimOp<'_> {
        match gen {
            Gen::Put { tree, key, value } => SimOp::Tree(Op::Put {
                tree,
                key: self.slice(key),
                value: self.slice(value),
            }),
            Gen::Delete { tree, key } => SimOp::Tree(Op::Delete {
                tree,
                key: self.slice(key),
            }),
            Gen::New { tree, kind } => SimOp::Tree(Op::TreeNew { tree, kind }),
            Gen::Drop { tree } => SimOp::Tree(Op::TreeDrop { tree }),
            Gen::BlobAdd(spec) => SimOp::BlobAdd(spec),
            Gen::BlobRemove(id) => SimOp::BlobRemove(id),
        }
    }

    /// Transaction `txn`'s operations that were not skipped, in order,
    /// with their positions in the batch.
    pub fn ops(&self, txn: usize) -> impl Iterator<Item = (usize, SimOp<'_>)> {
        let (a, b) = self.span(txn);
        (a..b).filter_map(move |i| match self.ops.get(i) {
            Some(&(gen, false)) => Some((i, self.sim_op(gen))),
            _ => None,
        })
    }

    /// Leave operation `i` out of its transaction.
    pub fn skip(&mut self, i: usize) {
        if let Some((_, s)) = self.ops.get_mut(i) {
            *s = true;
        }
    }

    fn bytes_of(&mut self, b: &[u8]) -> Result<(usize, usize), Error> {
        let start = self.bytes.len();
        self.bytes.try_extend_from_slice(b).map_err(no_memory)?;
        Ok((start, self.bytes.len()))
    }

    /// `n` bytes of `rng` into the buffer.
    fn random(&mut self, rng: &mut Rng, n: usize) -> Result<(usize, usize), Error> {
        let start = self.bytes.len();
        let mut piece = [0u8; 4096];
        let mut left = n;
        while left > 0 {
            let p = piece.get_mut(..left.min(4096)).unwrap_or_default();
            rng.fill(p);
            self.bytes.try_extend_from_slice(p).map_err(no_memory)?;
            left -= p.len();
        }
        Ok((start, self.bytes.len()))
    }

    fn op(&mut self, gen: Gen) -> Result<(), Error> {
        self.ops.try_push((gen, false)).map_err(no_memory)
    }

    fn end_txn(&mut self) -> Result<(), Error> {
        self.ends.try_push(self.ops.len()).map_err(no_memory)
    }

    /// Apply transaction `txn` to `model`, as the engine committed it.
    pub fn apply(&self, txn: usize, model: &mut Model) -> Result<(), Error> {
        for (_, op) in self.ops(txn) {
            op.apply(model)?;
        }
        Ok(())
    }
}

/// What a workload generates: its trees, keys, values and operation
/// mix. Rates are per million.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    /// User trees, from the first, at most [`VIEW_TREES`].
    pub trees: u32,
    /// Distinct keys a tree may hold.
    pub keys: u64,
    /// Letters a key's index is written in.
    pub alphabet: u8,
    /// Bytes a key may carry past its index.
    pub key_pad: u64,
    /// The largest ordinary value.
    pub value_max: u64,
    /// Values of 2,000 to 3,499 bytes, kept inline beside their key;
    /// one in three of them, one a transaction at most, past the
    /// inline limit, up to [`VALUE_MAX`], in overflow pages.
    pub large: u32,
    pub ops_max: u64,
    pub txns_max: u64,
    pub drop: u32,
    pub blob: u32,
    pub blob_max: u64,
    /// Groups a phase of growth, then of shrinking, lasts; 0 for none.
    pub phase: u64,
}

impl Shape {
    /// A small workload over four trees and short keys, without blobs.
    pub const SMALL: Shape = Shape {
        trees: 4,
        keys: 156,
        alphabet: 5,
        key_pad: 0,
        value_max: 199,
        large: 50_000,
        ops_max: 6,
        txns_max: 5,
        drop: 30_000,
        blob: 0,
        blob_max: 0,
        phase: 0,
    };

    /// A shape drawn for a store of `store` bytes.
    fn draw(rng: &mut Rng, store: u64) -> Shape {
        let room = store >> 20;
        Shape {
            trees: 1 + rng.below(VIEW_TREES as u64) as u32,
            keys: 16 + rng.below(40 * room.max(1)),
            alphabet: [2, 5, 26].get(rng.below(3) as usize).copied().unwrap_or(26),
            key_pad: rng.below(40),
            value_max: 16 + rng.below(600),
            large: rng.below(150_000) as u32,
            ops_max: 1 + rng.below(8),
            txns_max: 1 + rng.below(8),
            drop: rng.below(20_000) as u32,
            blob: rng.below(80_000) as u32,
            blob_max: rng.below(200 << 10),
            phase: 4 + rng.below(60),
        }
    }

    /// Key number `index`: `k`, the index in the shape's letters, then
    /// up to `key_pad` more bytes; written to `out`, its length
    /// returned.
    pub fn key(&self, index: u64, out: &mut [u8; KEY_BUF]) -> usize {
        let base = u64::from(self.alphabet.clamp(2, 26));
        let mut n = 0;
        let mut put = |b: u8, n: &mut usize| {
            if let Some(o) = out.get_mut(*n) {
                *o = b;
                *n += 1;
            }
        };
        put(b'k', &mut n);
        let mut i = index;
        loop {
            put(b'a' + (i % base) as u8, &mut n);
            i /= base;
            if i == 0 {
                break;
            }
        }
        let pad = Rng::new(index).below(self.key_pad.saturating_add(1));
        for _ in 0..pad {
            put(b'_', &mut n);
        }
        n.min(KEY_MAX)
    }
}

/// A workload: transactions valid against a model, generated a group
/// at a time.
pub struct Workload {
    shape: Shape,
    groups: u64,
    specs: BudgetMap<[u8; 32], BlobSpec>,
}

/// The first user tree a workload uses.
pub const FIRST_TREE: u32 = crate::engine::FIRST_USER_TREE;

impl Workload {
    pub fn new(shape: Shape, budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            shape,
            groups: 0,
            specs: BudgetMap::new(budget).map_err(no_memory)?,
        })
    }

    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    /// The blob of `id`, as this workload made it.
    pub fn spec(&self, id: &[u8; 32]) -> Option<BlobSpec> {
        self.specs.get(id).copied()
    }

    /// Fill `batch` with a group of transactions valid against `model`
    /// and each other: trees made before they are written, references
    /// dropped only while held.
    pub fn group(&mut self, rng: &mut Rng, model: &Model, batch: &mut Batch) -> Result<(), Error> {
        batch.clear();
        let shape = self.shape;
        let trees = (shape.trees as usize).clamp(1, VIEW_TREES);
        let mut view = [None; VIEW_TREES];
        for (i, v) in view.iter_mut().enumerate().take(trees) {
            *v = model.tree(FIRST_TREE + i as u32).map(Tree::kind);
        }
        let mut deltas = [([0u8; 32], 0i64); 64];
        let mut n_deltas = 0;
        let grow = shape.phase == 0 || (self.groups / shape.phase).is_multiple_of(2);
        self.groups += 1;
        let put_per_mille = if grow { 700 } else { 300 };
        let mut key = [0u8; KEY_BUF];
        for _ in 0..1 + rng.below(shape.txns_max.max(1)) {
            // One overflow value a transaction keeps it well within the
            // smallest log's ring.
            let mut big = false;
            for _ in 0..1 + rng.below(shape.ops_max.max(1)) {
                let t = rng.below(trees as u64) as usize;
                let tree = FIRST_TREE + t as u32;
                let Some(slot) = view.get_mut(t) else {
                    continue;
                };
                let Some(_) = slot else {
                    let kind = tree as u8;
                    *slot = Some(kind);
                    batch.op(Gen::New { tree, kind })?;
                    continue;
                };
                if rng.chance(shape.drop) {
                    *slot = None;
                    batch.op(Gen::Drop { tree })?;
                    continue;
                }
                if shape.blob > 0 && rng.chance(shape.blob) {
                    if let Some(gen) = self.blob_op(rng, model, &mut deltas, &mut n_deltas)? {
                        batch.op(gen)?;
                        continue;
                    }
                }
                // A row the model holds, or any of the key space.
                let existing = model
                    .tree(tree)
                    .filter(|t| !t.is_empty() && rng.below(2) == 0)
                    .and_then(|t| t.row(rng.below(t.len() as u64) as usize));
                let k = match existing {
                    Some((k, _)) => batch.bytes_of(k)?,
                    None => {
                        let n = shape.key(rng.below(shape.keys.max(1)), &mut key);
                        batch.bytes_of(key.get(..n).unwrap_or_default())?
                    }
                };
                if rng.below(1000) < put_per_mille {
                    let room = INLINE_MAX.saturating_sub(k.1 - k.0);
                    let n = if rng.chance(shape.large) {
                        if !big && rng.below(3) == 0 {
                            big = true;
                            let more = VALUE_MAX.saturating_sub(room) as u64;
                            room.saturating_add(1 + rng.below(more) as usize)
                        } else {
                            (2000 + rng.below(1500) as usize).min(room)
                        }
                    } else {
                        (rng.below(shape.value_max.saturating_add(1)) as usize).min(room)
                    };
                    let v = batch.random(rng, n)?;
                    batch.op(Gen::Put {
                        tree,
                        key: k,
                        value: v,
                    })?;
                } else {
                    batch.op(Gen::Delete { tree, key: k })?;
                }
            }
            batch.end_txn()?;
        }
        Ok(())
    }

    /// A blob operation: a new blob, another reference to one held, or
    /// a reference dropped; `None` when none applies.
    fn blob_op(
        &mut self,
        rng: &mut Rng,
        model: &Model,
        deltas: &mut [([u8; 32], i64); 64],
        n: &mut usize,
    ) -> Result<Option<Gen>, Error> {
        if *n >= deltas.len() {
            return Ok(None);
        }
        let held = |id: &[u8; 32], deltas: &[([u8; 32], i64)]| {
            let d: i64 = deltas.iter().filter(|(x, _)| x == id).map(|(_, d)| d).sum();
            i64::try_from(model.blob_refs(id)).unwrap_or(i64::MAX) + d
        };
        let pick = model
            .blobs()
            .nth(rng.below(model.blobs().len() as u64) as usize)
            .map(|(id, _)| *id);
        let gen = match rng.below(3) {
            0 => {
                let len = rng.below(self.shape.blob_max.min(BLOB_MAX).saturating_add(1));
                let spec = BlobSpec::new(len, rng.next_u64());
                self.specs.try_insert(spec.id, spec).map_err(no_memory)?;
                Gen::BlobAdd(spec)
            }
            1 => match pick.and_then(|id| self.spec(&id)) {
                Some(spec) => Gen::BlobAdd(spec),
                None => return Ok(None),
            },
            _ => match pick {
                Some(id) if held(&id, deltas.get(..*n).unwrap_or_default()) > 0 => {
                    Gen::BlobRemove(id)
                }
                _ => return Ok(None),
            },
        };
        let (id, d) = match gen {
            Gen::BlobAdd(spec) => (spec.id, 1),
            Gen::BlobRemove(id) => (id, -1),
            _ => return Ok(None),
        };
        if let Some(slot) = deltas.get_mut(*n) {
            *slot = (id, d);
            *n += 1;
        }
        Ok(Some(gen))
    }
}

// ---- the run ----

/// What a run is: its seed and its length in steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub seed: u64,
    pub steps: u64,
}

/// Which oracle a failure broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Oracle {
    /// The content digest differs from the model's.
    Model,
    /// A query answered otherwise than the model.
    Query,
    /// An acknowledged commit was lost, or recovery reached a commit
    /// no call sent.
    Durability,
    /// The receipts disagree with the transactions applied.
    Receipts,
    /// `verify` found damage, a block stayed reserved or a unit was
    /// rewritten between syncs.
    Structure,
    /// Past tolerance, the store answered what no commit held.
    Damage,
    /// The engine refused or failed where no fault explains it.
    Engine,
    /// The simulation itself could not go on: its budget, or a
    /// transaction the engine committed and the model could not apply.
    Harness,
}

impl Oracle {
    fn name(self) -> &'static str {
        match self {
            Oracle::Model => "model",
            Oracle::Query => "query",
            Oracle::Durability => "durability",
            Oracle::Receipts => "receipts",
            Oracle::Structure => "structure",
            Oracle::Damage => "damage",
            Oracle::Engine => "engine",
            Oracle::Harness => "harness",
        }
    }
}

/// A run's failure: the oracle, what it saw, and where to replay it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub seed: u64,
    pub steps: u64,
    /// The step it failed at, from 1.
    pub step: u64,
    pub oracle: Oracle,
    pub what: &'static str,
    pub error: Option<Error>,
    /// What was found and what the oracle wanted, where numbers say it.
    pub numbers: Option<(u64, u64)>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "seed {} step {}: {} oracle: {}",
            self.seed,
            self.step,
            self.oracle.name(),
            self.what
        )?;
        if let Some((got, want)) = self.numbers {
            write!(f, " (got {got}, want {want})")?;
        }
        if let Some(e) = self.error {
            write!(f, ": {e}")?;
        }
        write!(f, "; replay: td-db-sim --seed {}", self.seed)?;
        if self.steps != DEFAULT_STEPS {
            write!(f, " --steps {}", self.steps)?;
        }
        Ok(())
    }
}

/// What a run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub seed: u64,
    pub steps: u64,
    pub groups: u64,
    pub commits: u64,
    /// Transactions the engine refused (`Busy`, `Space`, a log too
    /// full) or that followed one in their group.
    pub refused_txns: u64,
    pub checkpoints: u64,
    /// Offline growths run, and those the simulated filesystem refused
    /// for space part way.
    pub growths: u64,
    pub growth_refusals: u64,
    /// Online growths started (DESIGN.md §16, "Growth"): by a trigger,
    /// of them by a need, and by `grow_to`; slices filled; slices the
    /// filesystem refused; starts that found a tail and waited; holds
    /// taken, and holds revoked for space.
    pub online_growths: u64,
    pub need_growths: u64,
    pub admin_growths: u64,
    pub slices: u64,
    pub slice_refusals: u64,
    pub tail_waits: u64,
    pub holds: u64,
    pub holds_revoked: u64,
    pub restarts: u64,
    pub crashes: u64,
    /// Opens cut by the power going off part way.
    pub recovery_cuts: u64,
    /// Opens that met an injected read error and opened again.
    pub flaky_opens: u64,
    pub sync_faults: u64,
    pub write_faults: u64,
    pub power_cuts: u64,
    /// Damage within tolerance: one log copy or one superblock copy.
    pub tolerated_damage: u64,
    pub queries: u64,
    /// Queries an injected read error refused.
    pub read_refusals: u64,
    pub blob_adds: u64,
    pub snapshots_held: u64,
    pub snapshots_expired: u64,
    /// A tree's pages grew or shrank between groups.
    pub splits: u64,
    pub merges: u64,
    /// The log ring came round at least once.
    pub ring_wrapped: bool,
    /// The run's last phase was past tolerance.
    pub damaged: bool,
    /// That phase ended in a refusal, or the store at an earlier
    /// commit.
    pub refused: bool,
    pub rolled_back: bool,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "seed {} steps {}: {} groups, {} commits, {} refused, {} checkpoints, \
             {} growths ({} refused), online {} growths ({} by need, {} admin), {} slices ({} refused), \
             {} tail waits, {} holds ({} revoked), {} restarts ({} crashes, {} recovery cuts), \
             faults: {} power, {} sync, \
             {} write, {} tolerated damage; {} queries, {} blobs, {} splits, {} merges{}",
            self.seed,
            self.steps,
            self.groups,
            self.commits,
            self.refused_txns,
            self.checkpoints,
            self.growths,
            self.growth_refusals,
            self.online_growths,
            self.need_growths,
            self.admin_growths,
            self.slices,
            self.slice_refusals,
            self.tail_waits,
            self.holds,
            self.holds_revoked,
            self.restarts,
            self.crashes,
            self.recovery_cuts,
            self.power_cuts,
            self.sync_faults,
            self.write_faults,
            self.tolerated_damage,
            self.queries,
            self.blob_adds,
            self.splits,
            self.merges,
            if self.ring_wrapped {
                ", ring wrapped"
            } else {
                ""
            },
        )?;
        if self.damaged {
            f.write_str(match (self.refused, self.rolled_back) {
                (_, true) => "; damaged: rolled back",
                (true, _) => "; damaged: refused",
                _ => "; damaged: answered",
            })?;
        }
        Ok(())
    }
}

/// Run `config` with memory from `budget`.
pub fn run(config: &Config, budget: &Budget) -> Result<Summary, Failure> {
    let mut sim = match Sim::new(config, budget) {
        Ok(sim) => sim,
        Err(e) => {
            return Err(Failure {
                seed: config.seed,
                steps: config.steps,
                step: 0,
                oracle: Oracle::Harness,
                what: "the run could not start",
                error: Some(e),
                numbers: None,
            })
        }
    };
    match sim.go() {
        Ok(()) | Err(End::Refused) => Ok(sim.summary),
        Err(End::Fail(f)) => Err(f),
    }
}

/// Past tolerance, what damage a run's last phase does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Damage {
    /// Bytes of the grid rot.
    GridRot,
    /// Blocks of the grid fail their reads.
    GridReads,
    /// Both copies of the live superblock pair rot.
    LivePair,
    /// Writes are lost or land elsewhere.
    Writes,
}

/// What a run draws from its seed before it starts.
#[derive(Clone, Copy, Debug)]
struct Plan {
    store: u64,
    /// The largest block count the store may grow to, and the bytes the
    /// simulated filesystem lets it reach, at first.
    max: u64,
    capacity: u64,
    log: u64,
    frames: usize,
    shape: Shape,
    /// Per mille: a group or checkpoint with a fault armed.
    fault: u64,
    /// Per mille: an open cut part way.
    recovery_cut: u64,
    /// Per mille: an open that meets one read error.
    flaky_open: u64,
    /// Per mille: a query under read errors.
    flaky_query: u64,
    /// The log copy, if any, whose sectors may rot.
    log_copy: Option<u64>,
    /// The copy of each superblock pair, 0 or 1, that may rot. A run
    /// with flaky opens has none: a copy rotted and its twin unread
    /// would leave the pair unseen (two faults).
    sb_copy: Option<u64>,
    damage: Option<Damage>,
    /// Online growth: the step, 0 for none, and the threshold, in
    /// blocks; whether the writer calls the growth's step at all; the
    /// simulated time an extension takes a block; whether a pin may be
    /// a hold.
    grow_step: u64,
    grow_below: u64,
    calls_step: bool,
    extend_ns: u64,
    holds: bool,
}

impl Plan {
    fn draw(rng: &mut Rng) -> Plan {
        let store = (4 + rng.below(9)) << 20;
        let log = if store >= 8 << 20 && rng.below(2) == 0 {
            2 << 20
        } else {
            1 << 20
        };
        let frames = MIN_ENGINE_FRAMES + rng.below(256) as usize;
        let shape = Shape::draw(rng, store - log);
        let blocks = store / BLOCK64;
        let top = crate::store::ceiling(LAYOUT);
        let max = blocks + rng.below(top.saturating_sub(blocks) + 1);
        let capacity = (blocks + rng.below(max - blocks + 1)) * BLOCK64;
        let damage = match rng.below(8) {
            0 => Some(Damage::GridRot),
            1 => Some(Damage::GridReads),
            2 => Some(Damage::LivePair),
            3 => Some(Damage::Writes),
            _ => None,
        };
        let flaky_open = if rng.below(2) == 0 { 0 } else { rng.below(300) };
        let grow_step = match rng.below(6) {
            0 => 0,
            1 | 2 => SLICE,
            3 | 4 => SLICE * (1 + rng.below(8)),
            _ => blocks / 2,
        };
        let grow_below = rng.below(blocks / 2);
        let calls_step = rng.below(8) != 0;
        let extend_ns = if rng.below(2) == 0 {
            0
        } else {
            rng.below(500_000)
        };
        let holds = rng.below(2) == 0;
        Plan {
            store,
            max,
            capacity,
            log,
            frames,
            shape,
            fault: 20 + rng.below(150),
            recovery_cut: rng.below(400),
            flaky_open,
            flaky_query: rng.below(150),
            log_copy: (rng.below(3) != 0).then(|| rng.below(2)),
            sb_copy: (flaky_open == 0 && rng.below(2) == 0).then(|| rng.below(2)),
            damage,
            grow_step,
            grow_below,
            calls_step,
            extend_ns,
            holds,
        }
    }
}

/// How a run stops early.
enum End {
    Fail(Failure),
    /// Past tolerance, the store refused: the run is done.
    Refused,
}

/// What a life of the engine ended with.
enum Next {
    /// Drop the engine and open again, after a crash or not.
    Restart {
        crash: bool,
    },
    Done,
}

/// The engine before one or more checkpoints, for the publish's
/// liveness.
#[derive(Clone, Copy)]
struct Before {
    count: u64,
    pinned: bool,
    withheld: u64,
}

/// How a checkpoint went.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Checkpointed {
    Done,
    /// A fault fired and failed the engine.
    Failed,
}

/// A snapshot held across steps and the digest it must read.
struct Pin<'d> {
    snap: SimSnap<'d>,
    digest: [u8; 32],
    /// A hold (DESIGN.md §17), which space pressure may revoke.
    hold: bool,
}

type SimDb<'a> = Db<&'a SimStorage, &'a SimClock>;
type SimEngine<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;
type SimSnap<'a> = Snapshot<'a, &'a SimStorage, &'a SimClock>;
type SimTicket<'a> = crate::blob::Ticket<'a, &'a SimStorage, &'a SimClock>;

/// The largest blob a run holds unlinked.
const HOARD_MAX: u64 = BLOB_MAX;
/// Unlinked tickets a run holds at most.
const HOARD: usize = 12;
type SimCursor<'s, 'a> = SnapshotCursor<'s, 'a, &'a SimStorage, &'a SimClock>;

struct Sim<'b> {
    config: Config,
    budget: &'b Budget,
    rng: Rng,
    plan: Plan,
    step: u64,
    /// The steps the run takes, its damaged phase's included.
    limit: u64,
    model: Model,
    /// The order-free digest after each commit, from commit 0.
    history: BudgetVec<[u8; 32]>,
    workload: Workload,
    batch: Batch,
    /// The batch is a call that failed: its transactions are known by
    /// their receipts once the store opens.
    pending: bool,
    /// The last commit acknowledged, and the model's.
    seq: u64,
    /// Transactions numbered so far; each one's op id is its number.
    txn: u64,
    /// The last checkpoint answered `Busy("log full")` or `Space`.
    needs_checkpoint: bool,
    /// The largest block count a returned checkpoint published: no
    /// recovery finds less (DESIGN.md §3).
    published: u64,
    /// Checkpoints in a row, with no snapshot or hold pinning releases,
    /// that withheld a growth of at least the least growth: the second
    /// such fails liveness (DESIGN.md §6).
    withheld_streak: u64,
    /// The online growth as the harness saw it (DESIGN.md §16,
    /// "Growth"): the last slice's end and duration, which the next
    /// slice may not start before the end of again, and the wait the
    /// next slice refused for space must report.
    pace: Option<(u64, u64)>,
    backoff: u64,
    /// A request was refused for want of blocks since the engine last
    /// told such to ask again.
    refused: bool,
    /// When the growth last started, resumed or filled a slice, by the
    /// storage's clock: holds are spared for space while it fills only
    /// within the longest wait of it.
    moved: u64,
    /// A write was refused for release-queue room since the last look
    /// at the checkpoint triggers.
    queue_refused: bool,
    /// Pages of each user tree at the last look.
    pages: [u64; VIEW_TREES],
    /// The run's steps are spent: recover once more, then the
    /// damaged phase or the end.
    finishing: bool,
    damaged: bool,
    /// Faults armed for the damaged phase, kept across restarts.
    base_faults: Faults,
    /// The storage's counts when the current step, or open, began: a
    /// fault fired since if its count grew.
    before: SimStats,
    frame: BudgetVec<u8>,
    summary: Summary,
}

fn op_id(n: u64) -> [u8; 16] {
    let mut id = [0u8; 16];
    for (d, s) in id.iter_mut().zip(n.to_be_bytes()) {
        *d = s;
    }
    if let Some(last) = id.last_mut() {
        *last = 1;
    }
    id
}

/// Whether an open may meet a scheduled read error. Never with a cut:
/// one fault at a time. Never after a cut open: the cut may have torn
/// a copy of the live superblock pair that recovery was rewriting, and
/// the remaining copy unread would leave the pair unseen, two faults
/// together past what DESIGN.md §7 tolerates. Never past tolerance,
/// where a refusal is the oracle's; and at most `FLAKY_OPENS` in a row.
fn may_flake(cut: bool, cuts: u32, flakes: u32, damaged: bool) -> bool {
    !cut && cuts == 0 && !damaged && flakes < FLAKY_OPENS
}

/// Errors that past tolerance are a refusal: the store detected
/// damage, could not read, or stopped.
fn refusal(e: &Error) -> bool {
    matches!(
        e,
        Error::Corrupt(_)
            | Error::BlobCorrupt(_)
            | Error::Io(_)
            | Error::Format(_)
            | Error::Failed
            | Error::LogChanged
            | Error::Busy(_)
            | Error::Space
    )
}

impl<'b> Sim<'b> {
    fn new(config: &Config, budget: &'b Budget) -> Result<Self, Error> {
        let mut rng = Rng::new(config.seed);
        let plan = Plan::draw(&mut rng);
        let mut history = BudgetVec::new(budget).map_err(no_memory)?;
        history.try_push([0; 32]).map_err(no_memory)?;
        Ok(Self {
            config: *config,
            budget,
            rng,
            plan,
            step: 0,
            limit: config.steps,
            model: Model::tracked(budget)?,
            history,
            workload: Workload::new(plan.shape, budget)?,
            batch: Batch::new(budget)?,
            pending: false,
            seq: 0,
            txn: 0,
            needs_checkpoint: false,
            published: 0,
            withheld_streak: 0,
            pace: None,
            moved: 0,
            backoff: BACKOFF_MIN_NS,
            refused: false,
            queue_refused: false,
            pages: [0; VIEW_TREES],
            finishing: false,
            damaged: false,
            base_faults: Faults::default(),
            before: SimStats::default(),
            frame: BudgetVec::filled(budget, MAX_READ.max(MAX_FRAME), 0u8).map_err(no_memory)?,
            summary: Summary {
                seed: config.seed,
                steps: config.steps,
                ..Summary::default()
            },
        })
    }

    fn fail(&self, oracle: Oracle, what: &'static str) -> End {
        End::Fail(Failure {
            seed: self.config.seed,
            steps: self.config.steps,
            step: self.step,
            oracle: self.oracle(oracle),
            what,
            error: None,
            numbers: None,
        })
    }

    fn fail_with(&self, oracle: Oracle, what: &'static str, e: Error) -> End {
        match self.fail(oracle, what) {
            End::Fail(f) => End::Fail(Failure {
                error: Some(e),
                ..f
            }),
            end => end,
        }
    }

    fn fail_numbers(&self, oracle: Oracle, what: &'static str, got: u64, want: u64) -> End {
        match self.fail(oracle, what) {
            End::Fail(f) => End::Fail(Failure {
                numbers: Some((got, want)),
                ..f
            }),
            end => end,
        }
    }

    /// An engine error: past tolerance a refusal ends the run, else it
    /// breaks the named oracle.
    fn engine(&mut self, oracle: Oracle, what: &'static str, e: Error) -> End {
        if self.damaged && refusal(&e) {
            self.summary.refused = true;
            End::Refused
        } else {
            self.fail_with(oracle, what, e)
        }
    }

    /// `oracle`, or past tolerance the damage oracle for one on what the
    /// store answered; every failure is labelled through it.
    fn oracle(&self, oracle: Oracle) -> Oracle {
        match oracle {
            Oracle::Model
            | Oracle::Query
            | Oracle::Durability
            | Oracle::Receipts
            | Oracle::Structure
                if self.damaged =>
            {
                Oracle::Damage
            }
            o => o,
        }
    }

    fn harness(&self, e: Error) -> End {
        self.fail_with(Oracle::Harness, "the simulation's own step failed", e)
    }

    fn io(&self, e: crate::io::IoError) -> End {
        self.harness(Error::Io(e))
    }

    /// Note the storage's counts: the faults that fire from here on are
    /// the ones [`excused`](Self::excused) accepts.
    fn mark(&mut self, storage: &SimStorage) -> Result<(), End> {
        self.before = storage.stats().map_err(|e| self.io(e))?;
        Ok(())
    }

    /// Whether `err` is what a transient fault the simulation injected
    /// since the [`mark`](Self::mark) makes the engine answer: an I/O
    /// error of the kind the simulation reports (`Os` or `Injected`,
    /// or `Short` for a write) of an operation one failed, an injected
    /// one with the power off, or the engine stopped after a write or
    /// sync failed or the power went. No other error is the harness's
    /// doing; a read of a unit damaged for good is the store's to
    /// refuse, not excused.
    fn excused(&self, storage: &SimStorage, err: &Error) -> Result<bool, End> {
        let now = storage.stats().map_err(|e| self.io(e))?;
        let off = !storage.powered().map_err(|e| self.io(e))?;
        let b = &self.before;
        let reads = now.failed_reads > b.failed_reads;
        let writes = now.failed_writes > b.failed_writes;
        let syncs = now.failed_syncs > b.failed_syncs;
        let reported = |io: &crate::io::IoError| matches!(io.kind, IoKind::Os | IoKind::Injected);
        Ok(match err {
            Error::Io(io) => match io.op {
                IoOp::Read => reads && reported(io),
                IoOp::Write | IoOp::Extend => writes && (reported(io) || io.kind == IoKind::Short),
                IoOp::Sync => syncs && reported(io),
                _ => off && io.kind == IoKind::Injected,
            },
            Error::Failed => writes || syncs || off,
            _ => false,
        })
    }

    /// After an operation that left the store running (`Ok`, or a
    /// `Space` or `Busy` refusal): no write or sync failed
    /// and the power stayed on since the [`mark`](Self::mark), as
    /// either is fatal to the store (DESIGN.md §7).
    fn unscathed(&self, storage: &SimStorage, what: &'static str) -> Result<(), End> {
        let now = storage.stats().map_err(|e| self.io(e))?;
        let off = !storage.powered().map_err(|e| self.io(e))?;
        let b = &self.before;
        if off || now.failed_writes > b.failed_writes || now.failed_syncs > b.failed_syncs {
            return Err(self.fail(Oracle::Engine, what));
        }
        Ok(())
    }

    fn chance(&mut self, per_mille: u64) -> bool {
        self.rng.below(1000) < per_mille
    }

    fn go(&mut self) -> Result<(), End> {
        let storage =
            SimStorage::new(0, self.plan.capacity, self.rng.next_u64()).map_err(|e| self.io(e))?;
        // The storage's own clock, which its extensions advance: a
        // growth's slices take simulated time.
        storage.set_extend_cost(self.plan.extend_ns);
        let clock = storage.clock();
        clock.set_wall_ms(START_MS);
        let mut first = true;
        let mut cuts = 0;
        let mut flakes = 0;
        loop {
            // A new process makes its storage at the count of the
            // superblock it selects, as the server's open does; one that
            // selects none opens over the storage as it is, and refuses.
            let expect = if first {
                None
            } else {
                self.restart_at(&storage)?
            };
            // Bytes past the count: a growth that did not finish.
            let tail = match expect {
                Some(count) => {
                    storage.file_len().map_err(|e| self.io(e))? > count.saturating_mul(BLOCK64)
                }
                None => false,
            };
            // A new engine, with nothing filled past its count.
            self.withheld_streak = 0;
            self.pace = None;
            self.backoff = BACKOFF_MIN_NS;
            self.refused = false;
            // Its maximum raised or lowered across restarts.
            let max = match self.rng.below(10) {
                0 => 0,
                1 => crate::store::ceiling(LAYOUT),
                _ => self.plan.max,
            };
            let cache = Cache::with_frames(self.budget, &storage, self.plan.frames)
                .map_err(|e| self.harness(e))?;
            let config = DbConfig {
                blob_max: BLOB_MAX,
                max_blocks: max,
                expect_blocks: expect,
                grow_step: self.plan.grow_step,
                grow_below: self.plan.grow_below,
                tail,
                ..DbConfig::default()
            };
            let opened_ns = clock.monotonic_ns();
            let db = Db::new(cache, clock, &config)
                .map_err(|e| self.harness(e))?
                .with_layout(LAYOUT)
                .with_slice(SLICE);
            let mut e = if first {
                let opts = CreateOptions {
                    size: self.plan.store,
                    log_bytes: self.plan.log,
                    store_id: [7; 16],
                    store_epoch: [8; 16],
                    now_ms: 1_000,
                };
                Engine::create(&db, &opts).map_err(|e| self.harness(e))?
            } else {
                let cut = cuts < RECOVERY_CUTS && self.chance(self.plan.recovery_cut);
                let flaky =
                    may_flake(cut, cuts, flakes, self.damaged) && self.chance(self.plan.flaky_open);
                if cut {
                    storage
                        .power_off_after(self.rng.below(40))
                        .map_err(|e| self.io(e))?;
                }
                if flaky {
                    // Among the open's first reads, its superblocks',
                    // free set's and directory's, where a failure
                    // refuses it; a log read's failure has its twin.
                    storage
                        .fail_read_after(self.rng.below(16))
                        .map_err(|e| self.io(e))?;
                }
                self.mark(&storage)?;
                let opened = Engine::open(&db);
                let fired = storage
                    .stats()
                    .map_err(|e| self.io(e))?
                    .scheduled_read_failures
                    > self.before.scheduled_read_failures;
                let off = !storage.powered().map_err(|e| self.io(e))?;
                storage.power_off_after(u64::MAX).map_err(|e| self.io(e))?;
                storage.fail_read_after(u64::MAX).map_err(|e| self.io(e))?;
                match opened {
                    Ok((e, _)) => {
                        self.unscathed(&storage, "an open succeeded over a failed write or sync")?;
                        e
                    }
                    Err(err) if cut && off && self.excused(&storage, &err)? => {
                        // Recovery cut part way: crash there and open again.
                        cuts += 1;
                        self.summary.recovery_cuts += 1;
                        self.check_rewrites(&storage)?;
                        self.crash(&storage)?;
                        continue;
                    }
                    Err(Error::Io(io))
                        if flaky && fired && io.op == IoOp::Read && io.kind == IoKind::Os =>
                    {
                        // The scheduled read error refused the open: the
                        // process ends, and the next opens again.
                        flakes += 1;
                        self.summary.flaky_opens += 1;
                        self.check_rewrites(&storage)?;
                        storage.reopen().map_err(|e| self.io(e))?;
                        continue;
                    }
                    Err(err) => {
                        return Err(self.engine(Oracle::Durability, "the store did not open", err))
                    }
                }
            };
            cuts = 0;
            flakes = 0;
            self.tail_wait(&e, tail, opened_ns)?;
            if !first {
                self.recovered(&storage, &db, &e)?;
                if self.finishing {
                    self.finishing = false;
                    if self.damaged || !self.begin_damage(&storage, &e)? {
                        return Ok(());
                    }
                    if self.plan.damage != Some(Damage::Writes) {
                        // The damage is done: open over it.
                        drop(e);
                        self.restart(&storage, true)?;
                        continue;
                    }
                }
            }
            first = false;
            let next = self.life(&storage, clock, &db, &mut e)?;
            drop(e);
            match next {
                Next::Restart { crash } => self.restart(&storage, crash)?,
                Next::Done => return Ok(()),
            }
        }
    }

    /// Make the storage at the count of the superblock a new process
    /// selects, the tail past it unread (DESIGN.md §3): the count, or
    /// none when no superblock selects.
    fn restart_at(&self, storage: &SimStorage) -> Result<Option<u64>, End> {
        let Ok(sel) = superblock::select_read_only(&storage) else {
            return Ok(None);
        };
        let count = sel.superblock.block_count;
        match storage.restart_at(count.saturating_mul(BLOCK64)) {
            Ok(()) => Ok(Some(count)),
            // A count past the file: the open refuses it truncated.
            Err(e) if e.kind == IoKind::OutOfRange => Ok(None),
            Err(e) => Err(self.io(e)),
        }
    }

    /// The preallocation oracle (DESIGN.md §3): no write but an
    /// extension's zeros touched a unit not preallocated, and the
    /// durable count lies within the preallocated prefix.
    fn preallocated(&self, storage: &SimStorage, e: &SimEngine<'_>) -> Result<(), End> {
        let stats = storage.stats().map_err(|err| self.io(err))?;
        if stats.unpreallocated_writes != 0 {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "a write landed on a unit not preallocated",
                stats.unpreallocated_writes,
                0,
            ));
        }
        let prefix = storage.preallocated().map_err(|err| self.io(err))?;
        let counted = e.superblock().block_count.saturating_mul(BLOCK64);
        if counted > prefix {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "a superblock counts blocks past the preallocated prefix",
                counted,
                prefix,
            ));
        }
        Ok(())
    }

    /// Grow the store offline by a target drawn up to its maximum, a
    /// fault armed or not, the filesystem's room sometimes raised to
    /// the maximum. Returns whether the engine lives.
    /// What [`publish_liveness`](Self::publish_liveness) compares after
    /// one or more checkpoints: the count, whether a snapshot or hold
    /// pinned releases, and the engine's withheld checkpoints.
    fn before_publish(&self, e: &SimEngine<'_>) -> Result<Before, End> {
        let pins = e.db().pins_now().map_err(|err| self.harness(err))?;
        Ok(Before {
            count: e.superblock().block_count,
            pinned: pins != Pins::NONE,
            withheld: e.withheld(),
        })
    }

    /// Liveness of a growth's publish (DESIGN.md §6): with nothing
    /// pinning releases, a growth of at least the least growth filled
    /// is published by the second checkpoint; the first may only
    /// reclaim. A checkpoint that published, or ran pinned, ends the
    /// streak.
    fn publish_liveness(&mut self, e: &SimEngine<'_>, before: Before) -> Result<(), End> {
        if before.pinned || e.superblock().block_count > before.count {
            self.withheld_streak = 0;
            return Ok(());
        }
        self.withheld_streak += e.withheld().saturating_sub(before.withheld);
        if self.withheld_streak >= 2 {
            let unpublished = e.unpublished().map_err(|err| self.harness(err))?;
            return Err(self.fail_numbers(
                Oracle::Engine,
                "a growth stayed unpublished over two checkpoints that nothing pinned",
                unpublished,
                e.least_growth(),
            ));
        }
        Ok(())
    }

    fn grow(&mut self, storage: &SimStorage, e: &mut SimEngine<'_>) -> Result<bool, End> {
        let before = self.before_publish(e)?;
        let published = e.superblock().block_count;
        let least = e.least_growth();
        let max = e.max_blocks();
        if published.saturating_add(least) > max {
            return Ok(true);
        }
        if self.chance(300) {
            storage
                .set_capacity(max.saturating_mul(BLOCK64))
                .map_err(|err| self.io(err))?;
        }
        // Half the time a few slices, leaving room to grow online.
        let span = match self.rng.below(2) {
            0 => (max - published - least).min(4 * SLICE),
            _ => max - published - least,
        };
        let target = published + least + self.rng.below(span + 1);
        let step = match self.rng.below(3) {
            0 => 0,
            n => least
                .saturating_mul(n)
                .saturating_mul(1 + self.rng.below(8)),
        };
        let armed = self.chance(self.plan.fault);
        self.arm(storage, armed, 60)?;
        if self.chance(100) {
            let fault = match self.rng.below(3) {
                0 => ExtendFault::Short(1 + self.rng.below(4) as u32),
                1 => ExtendFault::Stuck,
                _ => ExtendFault::NoSpaceAfter(self.rng.below(SLICE * BLOCK64)),
            };
            storage
                .fail_next_extend(fault)
                .map_err(|err| self.io(err))?;
        }
        // A target at or under what an earlier growth left filled only
        // publishes that: the growth ends at the larger.
        let start = storage.size().map_err(|err| self.io(err))? / BLOCK64;
        let end = target.max(start);
        let r = e.grow_blocking(target, step);
        self.disarm(storage)?;
        match r {
            Ok(grown) => {
                self.unscathed(storage, "a growth succeeded over a failed write or sync")?;
                self.summary.growths += 1;
                let count = e.superblock().block_count;
                let filled = storage.size().map_err(|err| self.io(err))? / BLOCK64;
                self.publish_liveness(e, before)?;
                let withheld = e.withheld() > before.withheld;
                let ok = match grown {
                    Grown::Published => count == end,
                    // What was filled is published unless it is under
                    // the least growth or the queue was short.
                    Grown::NoSpace => {
                        self.summary.growth_refusals += 1;
                        count == filled || filled.saturating_sub(count) < least || withheld
                    }
                    // Only a queue that snapshots or holds kept short.
                    Grown::Unpublished => {
                        filled == end && count < filled && before.pinned && withheld
                    }
                };
                if !ok {
                    return Err(self.fail_numbers(
                        Oracle::Engine,
                        "a growth published other than it reported",
                        count,
                        end,
                    ));
                }
                self.published = self.published.max(count);
                self.preallocated(storage, e)?;
                self.check_content(e)?;
                Ok(true)
            }
            Err(err) if e.failed() && self.excused(storage, &err)? => Ok(false),
            Err(err) => Err(self.engine(Oracle::Engine, "a growth failed", err)),
        }
    }

    /// A start that found a tail waits 60 s before any automatic
    /// growth, unless its engine cannot grow; any other starts idle
    /// (DESIGN.md §16, "Growth").
    fn tail_wait(&mut self, e: &SimEngine<'_>, tail: bool, opened_ns: u64) -> Result<(), End> {
        let can = self.plan.grow_step != 0
            && e.superblock().block_count.saturating_add(e.least_growth()) <= e.max_blocks();
        let want = if tail && can {
            self.summary.tail_waits += 1;
            GrowState::Waiting {
                target: None,
                until_ns: opened_ns.saturating_add(TAIL_WAIT_NS),
            }
        } else {
            GrowState::Idle
        };
        if e.grow_state() != want {
            return Err(self.fail(Oracle::Engine, "a start's growth state is not its tail's"));
        }
        Ok(())
    }

    /// One step of the online growth, a fault armed or not, under the
    /// state machine's oracles (DESIGN.md §16, "Growth"): no slice
    /// before a wait ends or closer than the last one's duration, up to
    /// [`GROW_WAIT_NS`], or [`NEEDED_PAUSE`]'s part of it while a refused
    /// request waits, the wait after a refusal 1 s doubling to 60 s and
    /// reset by a slice, a wait resuming its own target, nothing past the
    /// maximum, a need a checkpoint has not met, or one never told to
    /// wait, unmet by the free blocks starting a growth whenever the store
    /// can grow, and no refused request left waiting for nothing while a
    /// growth may serve it. Returns whether the engine lives.
    fn grow_step(
        &mut self,
        storage: &SimStorage,
        db: &SimDb<'_>,
        e: &mut SimEngine<'_>,
    ) -> Result<bool, End> {
        let state = e.grow_state();
        let published = e.superblock().block_count;
        let least = e.least_growth();
        let max = e.max_blocks();
        let size = storage.size().map_err(|err| self.io(err))? / BLOCK64;
        // What the step takes first: the uploads' needs, and those
        // their grants served.
        e.take_uploads_needs().map_err(|err| self.harness(err))?;
        let need = e.held_need();
        let waited = e.holds_need();
        let may = e.may_grow();
        let available = db.free_set().map_err(|err| self.harness(err))?.available();
        let armed = self.chance(self.plan.fault / 2);
        self.arm(storage, armed, 4)?;
        if self.chance(30) {
            let fault = match self.rng.below(2) {
                0 => ExtendFault::Short(1 + self.rng.below(4) as u32),
                _ => ExtendFault::NoSpaceAfter(self.rng.below(SLICE * BLOCK64)),
            };
            storage
                .fail_next_extend(fault)
                .map_err(|err| self.io(err))?;
        }
        let clock = storage.clock();
        let t0 = clock.monotonic_ns();
        let r = e.grow_step();
        let t1 = clock.monotonic_ns();
        self.disarm(storage)?;
        let g = match r {
            Ok(g) => g,
            Err(err) if e.failed() && self.excused(storage, &err)? => return Ok(false),
            Err(err) => return Err(self.engine(Oracle::Engine, "a growth step failed", err)),
        };
        self.unscathed(
            storage,
            "a growth step succeeded over a failed write or sync",
        )?;
        let now = storage.size().map_err(|err| self.io(err))? / BLOCK64;
        let sliced = now > size;
        let after = e.grow_state();
        let target = match after {
            GrowState::Filling { target }
            | GrowState::Waiting {
                target: Some(target),
                ..
            } => target,
            _ => 0,
        };
        if now > max || target > max {
            return Err(self.fail_numbers(
                Oracle::Engine,
                "a growth past the maximum",
                now.max(target),
                max,
            ));
        }
        if let GrowState::Waiting { until_ns, .. } = state {
            if t0 < until_ns && (g != Grow::Idle || sliced || after != state) {
                return Err(self.fail(Oracle::Engine, "a growth acted before its wait ended"));
            }
        }
        match g {
            Grow::Started { from, target, why } => {
                if from != published || target < published.saturating_add(least) {
                    return Err(self.fail_numbers(
                        Oracle::Engine,
                        "a growth started under the least growth",
                        target,
                        published.saturating_add(least),
                    ));
                }
                // The pacing carries over from the last growth.
                self.moved = t0;
                self.summary.online_growths += 1;
                self.summary.need_growths += u64::from(why == Why::Need);
            }
            Grow::Resumed => {
                let GrowState::Waiting {
                    target: Some(waited),
                    ..
                } = state
                else {
                    return Err(self.fail(Oracle::Engine, "a growth resumed no wait"));
                };
                if after != (GrowState::Filling { target: waited }) {
                    return Err(self.fail(Oracle::Engine, "a wait resumed another target"));
                }
                self.moved = t0;
            }
            Grow::Slice | Grow::Filled if sliced => {
                if let Some((end, took)) = self.pace {
                    let part = if waited { NEEDED_PAUSE } else { 1 };
                    let due = end.saturating_add(took.min(GROW_WAIT_NS) / part);
                    if t0 < due {
                        return Err(self.fail_numbers(
                            Oracle::Engine,
                            "a slice closer than the last one's duration",
                            t0,
                            due,
                        ));
                    }
                }
                self.pace = Some((t1, t1 - t0));
                self.moved = t1;
                self.backoff = BACKOFF_MIN_NS;
                self.summary.slices += 1;
            }
            Grow::NoSpace { retry_ns, .. } => {
                if retry_ns != self.backoff {
                    return Err(self.fail_numbers(
                        Oracle::Engine,
                        "a refused slice's wait is not the backoff's",
                        retry_ns,
                        self.backoff,
                    ));
                }
                self.backoff = self.backoff.saturating_mul(2).min(BACKOFF_MAX_NS);
                self.pace = None;
                self.summary.slice_refusals += 1;
            }
            _ => {}
        }
        // Review 3, M-A: whether space came back is read off the free
        // blocks, never off what a checkpoint reclaimed.
        if state == GrowState::Idle && may && size < published.saturating_add(least) {
            if let Some((blocks, waiting, checkpointed)) = need {
                let judged = !waiting || checkpointed;
                let started = matches!(g, Grow::Started { why: Why::Need, .. });
                if judged && available < blocks && !started {
                    return Err(self.fail_numbers(
                        Oracle::Engine,
                        "an unmet need, judged, started no growth",
                        available,
                        blocks,
                    ));
                }
            }
        }
        // With no growth to wait for, the server gives the refusals out.
        if e.take_turn().map_err(|err| self.harness(err))? || !e.gives_room() {
            self.refused = false;
        }
        if self.refused && !e.holds_need() {
            return Err(self.fail(Oracle::Engine, "a refused request waits for nothing"));
        }
        Ok(true)
    }

    /// An upload refused for space notes a need of blocks, or, found
    /// scattered, its size. In this single-threaded run it has just given
    /// back all its reservations.
    fn upload_noted(&mut self, db: &SimDb<'_>, len: u64, err: &Error) -> Result<(), End> {
        let space = matches!(err, Error::Space | Error::Busy(BUSY_SPACE_WAIT));
        self.refused |= space;
        if space && !db.need_recorded() {
            let scattered = *err == Error::Space && db.scattered_recorded();
            if scattered && fragmented(db, len).map_err(|e| self.harness(e))? {
                return Ok(());
            }
            return Err(self.fail_with(Oracle::Engine, "an upload's refusal noted no need", *err));
        }
        Ok(())
    }

    /// Let the held tickets go, or take tickets for blobs up to the
    /// largest, held unlinked, until one is refused: the store's room
    /// spent, so that the threshold fires and a refusal for space notes
    /// a need the next step grows by. Returns whether the engine lives.
    fn hoard<'d>(
        &mut self,
        storage: &SimStorage,
        db: &'d SimDb<'d>,
        e: &SimEngine<'d>,
        hoard: &mut [Option<SimTicket<'d>>; HOARD],
    ) -> Result<bool, End> {
        if self.rng.below(3) == 0 {
            for slot in hoard.iter_mut() {
                slot.take();
            }
            return Ok(true);
        }
        // Each refused size halved, down to a block.
        let mut len = 1 + self.rng.below(HOARD_MAX);
        for slot in hoard.iter_mut() {
            if slot.is_some() {
                continue;
            }
            let spec = BlobSpec::new(len, self.rng.next_u64());
            match upload_for(db, &spec, &mut self.frame, MAX_UPLOAD_MS) {
                Ok(t) => {
                    self.unscathed(storage, "an upload succeeded over a failed write or sync")?;
                    *slot = Some(t);
                }
                Err(err @ (Error::Busy(_) | Error::Space)) if !e.failed() && len > BLOCK64 => {
                    self.upload_noted(db, spec.len, &err)?;
                    len /= 2;
                }
                Err(err @ (Error::Busy(_) | Error::Space)) if !e.failed() => {
                    self.upload_noted(db, spec.len, &err)?;
                    break;
                }
                Err(err) if e.failed() && self.excused(storage, &err)? => return Ok(false),
                Err(err) => return Err(self.engine(Oracle::Engine, "an upload failed", err)),
            }
        }
        Ok(true)
    }

    /// The admin's growth to a drawn target: at or under what is
    /// filled, which ends a growth, or between the least growth and
    /// the maximum, or past it, refused.
    fn grow_to(&mut self, storage: &SimStorage, e: &mut SimEngine<'_>) -> Result<(), End> {
        let published = e.superblock().block_count;
        let least = e.least_growth();
        let max = e.max_blocks();
        let filled = storage.size().map_err(|err| self.io(err))? / BLOCK64;
        let target = match self.rng.below(4) {
            0 => filled.saturating_sub(self.rng.below(SLICE)),
            1 => max + 1 + self.rng.below(SLICE),
            _ => {
                let low = published.saturating_add(least);
                low + self.rng.below(max.saturating_sub(low) + 1)
            }
        };
        let r = e.grow_to(target);
        let ok = match r {
            Ok(Grow::Filled) => target <= filled && e.grow_state() == GrowState::Idle,
            Ok(Grow::Started {
                target: t,
                why: Why::Admin,
                ..
            }) => {
                self.backoff = BACKOFF_MIN_NS;
                self.moved = storage.clock().monotonic_ns();
                self.summary.admin_growths += 1;
                t == target && target <= max && target >= published.saturating_add(least)
            }
            Err(Error::Invalid(_)) => {
                target > max || (target > filled && target < published.saturating_add(least))
            }
            _ => false,
        };
        if !ok {
            return Err(self.fail_numbers(
                Oracle::Engine,
                "grow_to answered other than its bounds say",
                target,
                max,
            ));
        }
        Ok(())
    }

    /// The checkpoint triggers, under the revocation oracle (DESIGN.md
    /// §6): no hold is revoked for space while the store fills and has
    /// moved within the longest wait, or while a filled growth awaits
    /// the checkpoint that publishes it, unless the release queue is
    /// three quarters full or refused a write.
    fn look(
        &mut self,
        storage: &SimStorage,
        db: &SimDb<'_>,
        e: &mut SimEngine<'_>,
        pins: &[Option<Pin<'_>>; 2],
    ) -> Result<bool, End> {
        let state = e.grow_state();
        let (queue_full, release_room) = {
            let free = db.free_set().map_err(|err| self.harness(err))?;
            let queued = free.release_cap().saturating_sub(free.release_room());
            (
                queued.saturating_mul(4) >= free.release_cap().saturating_mul(3),
                free.release_room() as u64,
            )
        };
        let now = storage.clock().monotonic_ns();
        let filled = storage.size().map_err(|err| self.io(err))? / BLOCK64;
        let published = e.superblock().block_count;
        let growing = match state {
            GrowState::Filling { .. } => now.saturating_sub(self.moved) <= BACKOFF_MAX_NS,
            GrowState::Idle => {
                filled >= published.saturating_add(e.least_growth())
                    && release_room >= e.checkpoint_need()
            }
            GrowState::Waiting { .. } => false,
        };
        let queue_refused = std::mem::take(&mut self.queue_refused);
        let valid = pins
            .each_ref()
            .map(|p| p.as_ref().is_some_and(|p| p.hold && p.snap.valid()));
        let due = e.needs_checkpoint();
        for (p, was) in pins.iter().zip(valid) {
            let Some(p) = p else { continue };
            if !was || !p.snap.revoked_for_space() {
                continue;
            }
            self.summary.holds_revoked += 1;
            if growing && !queue_full && !queue_refused {
                return Err(self.fail(
                    Oracle::Engine,
                    "a hold was revoked for space while the store grew",
                ));
            }
        }
        Ok(due)
    }

    fn restart(&mut self, storage: &SimStorage, crash: bool) -> Result<(), End> {
        self.summary.restarts += 1;
        self.check_rewrites(storage)?;
        if crash || !storage.powered().map_err(|e| self.io(e))? {
            self.crash(storage)?;
        } else {
            // A new process may write once more each unit the last one
            // left unsynced (`SimStorage::reopen`).
            storage.reopen().map_err(|e| self.io(e))?;
        }
        Ok(())
    }

    /// No unit was written twice between syncs by one process, a new
    /// process's first write of a unit the last left unsynced excepted.
    /// A misdirected write leaves its target unsynced, so the engine's
    /// own write there counts: past tolerance this says nothing.
    fn check_rewrites(&self, storage: &SimStorage) -> Result<(), End> {
        let s = storage.stats().map_err(|e| self.io(e))?;
        if s.unsynced_rewrites != 0 && self.base_faults.misdirected_write == 0 {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "a unit was rewritten between syncs",
                s.unsynced_rewrites,
                0,
            ));
        }
        Ok(())
    }

    /// Crash with seeded fates: each unit drawn alone, all kept, all
    /// dropped, all garbage, or a prefix of the write order kept with
    /// the write at its edge torn.
    fn crash(&mut self, storage: &SimStorage) -> Result<(), End> {
        self.summary.crashes += 1;
        let r = match self.rng.below(10) {
            0 => storage.crash_with(|_| Fate::Keep),
            1 => storage.crash_with(|_| Fate::Drop),
            2 => storage.crash_with(|_| Fate::Garbage),
            3 | 4 => {
                let (mut lo, mut hi) = (u64::MAX, 0);
                storage
                    .each_unsynced(|u| {
                        lo = lo.min(u.last_write);
                        hi = hi.max(u.last_write);
                    })
                    .map_err(|e| self.io(e))?;
                let edge = lo.saturating_add(self.rng.below(hi.saturating_sub(lo) + 1));
                let mut torn = Rng::new(self.rng.next_u64());
                storage.crash_with(|u| match u.last_write.cmp(&edge) {
                    Ordering::Less => Fate::Keep,
                    Ordering::Greater => Fate::Drop,
                    Ordering::Equal => match torn.below(3) {
                        0 => Fate::Keep,
                        1 => Fate::Drop,
                        _ => Fate::Garbage,
                    },
                })
            }
            _ => storage.crash_random(),
        };
        r.map_err(|e| self.io(e))
    }

    /// One life of an open engine: steps until a fault fails it, a
    /// restart is drawn, or the steps are spent.
    fn life<'d>(
        &mut self,
        storage: &SimStorage,
        clock: &SimClock,
        db: &'d SimDb<'d>,
        e: &mut SimEngine<'d>,
    ) -> Result<Next, End> {
        let mut pins: [Option<Pin<'d>>; 2] = [None, None];
        // Tickets held unlinked: reserved blocks that fill the store, so
        // that writes and uploads are refused for space and the store
        // grows by every trigger.
        let mut hoard: [Option<SimTicket<'d>>; HOARD] = Default::default();
        loop {
            if self.step >= self.limit {
                self.mark(storage)?;
                self.release_all(&mut pins, e, storage)?;
                if self.damaged {
                    return Ok(Next::Done);
                }
                // A last crash and recovery before the run ends.
                self.finishing = true;
                return Ok(Next::Restart { crash: true });
            }
            self.step += 1;
            self.summary.steps = self.step;
            self.mark(storage)?;
            clock.advance_ms(self.rng.below(40));
            // The writer's pass: the growth's step, then a checkpoint
            // when due (DESIGN.md §16).
            if self.plan.calls_step && !self.grow_step(storage, db, e)? {
                self.release_all(&mut pins, e, storage)?;
                let powered = storage.powered().map_err(|err| self.io(err))?;
                let crash = !powered || self.rng.below(3) != 0;
                return Ok(Next::Restart { crash });
            }
            if self.needs_checkpoint || self.look(storage, db, e, &pins)? {
                match self.checkpoint(storage, e, false)? {
                    Checkpointed::Done => continue,
                    Checkpointed::Failed => {
                        self.release_all(&mut pins, e, storage)?;
                        return Ok(Next::Restart { crash: true });
                    }
                }
            }
            let roll = self.rng.below(1000);
            let alive = match roll {
                0..=559 => self.group(storage, db, e)?,
                560..=629 => {
                    let armed = self.chance(self.plan.fault);
                    self.checkpoint(storage, e, armed)? != Checkpointed::Failed
                }
                630..=654 => {
                    self.release_all(&mut pins, e, storage)?;
                    let crash = self.rng.below(3) != 0;
                    return Ok(Next::Restart { crash });
                }
                655..=774 => {
                    self.query(storage, e)?;
                    true
                }
                775..=834 => self.pin(&mut pins, e, storage)?,
                835..=849 => {
                    clock.advance_ms(DEFAULT_SNAPSHOT_MAX_MS + 1);
                    true
                }
                850..=869 => {
                    // Backwards, as a wall clock may step.
                    let now = clock.wall_ms();
                    clock.set_wall_ms(now.saturating_sub(self.rng.below(5_000) as i64));
                    true
                }
                870..=899 => {
                    self.tolerated_damage(storage, e)?;
                    true
                }
                900..=907 => self.grow(storage, e)?,
                908..=924 => {
                    self.grow_to(storage, e)?;
                    true
                }
                925..=934 => {
                    // The filesystem's room tightens or loosens.
                    let size = storage.size().map_err(|err| self.io(err))?;
                    let top = e.max_blocks().saturating_mul(BLOCK64).max(size);
                    let room = match self.rng.below(2) {
                        0 => top,
                        _ => size + self.rng.below(top - size + 1),
                    };
                    storage.set_capacity(room).map_err(|err| self.io(err))?;
                    true
                }
                935..=954 => self.hoard(storage, db, e, &mut hoard)?,
                955..=974 => {
                    // Toward or past a refused slice's wait, or a tail's.
                    let wait = TAIL_WAIT_NS / 1_000_000;
                    clock.advance_ms(wait / 2 + self.rng.below(wait / 2 + 2));
                    true
                }
                _ => self.group(storage, db, e)?,
            };
            if !alive {
                self.release_all(&mut pins, e, storage)?;
                let powered = storage.powered().map_err(|err| self.io(err))?;
                let crash = !powered || self.rng.below(3) != 0;
                return Ok(Next::Restart { crash });
            }
        }
    }

    /// Arm a fault for the next operation, drawn as `armed` says.
    /// Whether one fired is the storage's counts' to say
    /// ([`excused`](Self::excused)), not the arming's.
    fn arm(&mut self, storage: &SimStorage, armed: bool, ops: u64) -> Result<(), End> {
        if !armed {
            return Ok(());
        }
        let r = match self.rng.below(10) {
            0..=4 => {
                self.summary.power_cuts += 1;
                storage.power_off_after(self.rng.below(ops))
            }
            5..=7 => {
                self.summary.sync_faults += 1;
                storage.fail_sync_after(self.rng.below(3))
            }
            _ => {
                self.summary.write_faults += 1;
                let rate = 20_000 + self.rng.below(200_000) as u32;
                let faults = if self.rng.below(2) == 0 {
                    Faults {
                        write_error: rate,
                        ..self.base_faults
                    }
                } else {
                    Faults {
                        short_write: rate,
                        ..self.base_faults
                    }
                };
                storage.set_faults(faults)
            }
        };
        r.map_err(|e| self.io(e))
    }

    fn disarm(&self, storage: &SimStorage) -> Result<(), End> {
        storage.power_off_after(u64::MAX).map_err(|e| self.io(e))?;
        storage.fail_sync_after(u64::MAX).map_err(|e| self.io(e))?;
        storage.set_faults(self.base_faults).map_err(|e| self.io(e))
    }

    /// A checkpoint, a fault armed or not.
    fn checkpoint(
        &mut self,
        storage: &SimStorage,
        e: &mut SimEngine<'_>,
        armed: bool,
    ) -> Result<Checkpointed, End> {
        let before = self.before_publish(e)?;
        self.arm(storage, armed, 60)?;
        // As the server's checkpoint thread does, or as an admin's request.
        let r = match self.rng.below(2) {
            0 => write_first(e).and_then(|()| e.checkpoint()),
            _ => e.checkpoint(),
        };
        self.disarm(storage)?;
        match r {
            Ok(()) => {
                self.unscathed(
                    storage,
                    "a checkpoint succeeded over a failed write or sync",
                )?;
                self.publish_liveness(e, before)?;
                self.summary.checkpoints += 1;
                self.needs_checkpoint = false;
                self.published = self.published.max(e.superblock().block_count);
                self.preallocated(storage, e)?;
                Ok(Checkpointed::Done)
            }
            Err(err) if e.failed() && self.excused(storage, &err)? => Ok(Checkpointed::Failed),
            // Liveness (DESIGN.md §6): a checkpoint between groups is
            // never refused, a growth filled or not.
            Err(err) => Err(self.engine(Oracle::Engine, "a checkpoint was refused", err)),
        }
    }

    /// Generate a group and run it, uploads first. Returns whether the
    /// engine lives.
    fn group<'d>(
        &mut self,
        storage: &SimStorage,
        db: &'d SimDb<'d>,
        e: &mut SimEngine<'d>,
    ) -> Result<bool, End> {
        self.workload
            .group(&mut self.rng, &self.model, &mut self.batch)
            .map_err(|err| self.harness(err))?;
        let armed = self.chance(self.plan.fault);
        self.arm(storage, armed, 12)?;
        let budget = self.budget;
        let mut tickets = BudgetVec::new(budget).map_err(|err| self.harness(no_memory(err)))?;
        let mut adds = BudgetVec::new(budget).map_err(|err| self.harness(no_memory(err)))?;
        // Uploads, as a client makes them before it sends the calls.
        for at in 0..self.batch.ops.len() {
            let Some(&(Gen::BlobAdd(spec), false)) = self.batch.ops.get(at) else {
                continue;
            };
            match upload(db, &spec, &mut self.frame) {
                Ok(t) => {
                    self.unscathed(storage, "an upload succeeded over a failed write or sync")?;
                    adds.try_push((at, BlobChange::Add(t.add())))
                        .map_err(|err| self.harness(no_memory(err)))?;
                    tickets
                        .try_push(t)
                        .map_err(|err| self.harness(no_memory(err)))?;
                }
                Err(err) if self.excused(storage, &err)? => {
                    drop(tickets);
                    self.disarm(storage)?;
                    if !e.failed() {
                        // An upload's failed write or sync, or the power
                        // gone, fails the store.
                        return Err(self.fail_with(
                            Oracle::Engine,
                            "an upload's fault left the store running",
                            err,
                        ));
                    }
                    return Ok(false);
                }
                Err(err @ (Error::Busy(_) | Error::Space)) if !e.failed() => {
                    self.unscathed(storage, "an upload refused over a failed write or sync")?;
                    self.upload_noted(db, spec.len, &err)?;
                    self.batch.skip(at)
                }
                Err(err) => return Err(self.engine(Oracle::Engine, "an upload failed", err)),
            }
        }
        let outcome = self.send(e, &adds);
        drop(tickets);
        self.disarm(storage)?;
        self.summary.groups += 1;
        let o = match outcome? {
            Ok(o) => {
                self.unscathed(storage, "a group succeeded over a failed write or sync")?;
                o
            }
            Err(err) => {
                if !e.failed() {
                    return Err(self.engine(
                        Oracle::Engine,
                        "a group failed without failing the engine",
                        err,
                    ));
                }
                if !self.excused(storage, &err)? {
                    return Err(self.engine(
                        Oracle::Engine,
                        "a group failed with an error no injected fault explains",
                        err,
                    ));
                }
                self.pending = true;
                return Ok(false);
            }
        };
        if o.results().len() != self.batch.txns() {
            return Err(self.fail_numbers(
                Oracle::Engine,
                "a group answered another number of transactions",
                o.results().len() as u64,
                self.batch.txns() as u64,
            ));
        }
        self.txn += self.batch.txns() as u64;
        let mut expect = self.seq + 1;
        let mut refused = false;
        for (txn, r) in o.results().iter().enumerate() {
            match *r {
                Outcome::Committed(s) => {
                    if s != expect {
                        return Err(self.fail_numbers(
                            Oracle::Durability,
                            "commits out of sequence",
                            s,
                            expect,
                        ));
                    }
                    self.commit(txn)?;
                    expect += 1;
                }
                Outcome::Rejected(Error::Busy(why)) => {
                    refused = true;
                    self.needs_checkpoint |= why == BUSY_LOG_FULL;
                    self.queue_refused |= why == BUSY_RELEASES;
                    self.refused |= why == BUSY_SPACE_WAIT;
                    self.summary.refused_txns += 1;
                    // Told to wait for a checkpoint: a need, judged
                    // after one.
                    if why == BUSY_SPACE_WAIT && e.held_need().is_none() {
                        return Err(
                            self.fail(Oracle::Engine, "a refusal to wait for space noted no need")
                        );
                    }
                }
                Outcome::Rejected(Error::Space) => {
                    refused = true;
                    self.needs_checkpoint = true;
                    self.summary.refused_txns += 1;
                    self.refused = true;
                    // A refusal for space asks for a growth.
                    if e.held_need().is_none() {
                        return Err(self.fail(Oracle::Engine, "a refusal for space noted no need"));
                    }
                }
                Outcome::Aborted(
                    Abort::Budget { .. } | Abort::ReadBudget { .. } | Abort::Footprint { .. },
                ) => {
                    refused = true;
                    self.needs_checkpoint = true;
                    self.summary.refused_txns += 1;
                }
                // A transaction made for a state an earlier refusal
                // left otherwise.
                Outcome::Rejected(Error::Invalid(_)) if refused || self.skipped(txn) => {
                    self.summary.refused_txns += 1;
                }
                Outcome::Rejected(err) if self.damaged && refusal(&err) => {
                    refused = true;
                    self.summary.refused = true;
                }
                Outcome::Rejected(err) => {
                    return Err(self.fail_with(Oracle::Engine, "a transaction was refused", err));
                }
                _ => return Err(self.fail(Oracle::Engine, "a transaction aborted")),
            }
        }
        if e.commit_seq() != self.seq {
            return Err(self.fail_numbers(
                Oracle::Durability,
                "the engine's commit is not the last answered",
                e.commit_seq(),
                self.seq,
            ));
        }
        self.observe(e)?;
        self.check_content(e)?;
        if self.rng.below(4) == 0 {
            self.query(storage, e)?;
        }
        Ok(true)
    }

    /// Whether a transaction before `txn`, or `txn`, lost an operation
    /// to a refused upload.
    fn skipped(&self, txn: usize) -> bool {
        (0..=txn).any(|t| {
            let (a, b) = self.batch.span(t);
            (a..b).any(|i| matches!(self.batch.ops.get(i), Some((_, true))))
        })
    }

    /// Send the batch as one call.
    fn send(
        &self,
        e: &mut SimEngine<'_>,
        adds: &BudgetVec<(usize, BlobChange)>,
    ) -> Result<Result<crate::engine::GroupOutcome, Error>, End> {
        let h = |err| self.harness(no_memory(err));
        let budget = self.budget;
        let mut ids = BudgetVec::new(budget).map_err(h)?;
        let mut ops = BudgetVec::new(budget).map_err(h)?;
        let mut changes = BudgetVec::new(budget).map_err(h)?;
        let mut spans = BudgetVec::new(budget).map_err(h)?;
        for txn in 0..self.batch.txns() {
            ids.try_push(op_id(self.txn + txn as u64)).map_err(h)?;
            let (o, c) = (ops.len(), changes.len());
            for (at, op) in self.batch.ops(txn) {
                match op {
                    SimOp::Tree(op) => ops.try_push(op).map_err(h)?,
                    SimOp::BlobAdd(_) => {
                        if let Some(&(_, add)) = adds.iter().find(|(i, _)| *i == at) {
                            changes.try_push(add).map_err(h)?;
                        }
                    }
                    SimOp::BlobRemove(id) => changes.try_push(BlobChange::Remove(id)).map_err(h)?,
                }
            }
            spans
                .try_push(((o, ops.len()), (c, changes.len())))
                .map_err(h)?;
        }
        let mut progs = BudgetVec::new(budget).map_err(h)?;
        for &((o0, o1), (c0, c1)) in spans.iter() {
            progs
                .try_push(Ops {
                    ops: ops.get(o0..o1).unwrap_or_default(),
                    blobs: changes.get(c0..c1).unwrap_or_default(),
                    result: &[],
                })
                .map_err(h)?;
        }
        let now = e.db().clock().wall_ms().max(e.published().now_ms);
        let expires_ms = u64::try_from(now).unwrap_or(0) + 3_600_000;
        let epoch = e.superblock().store_epoch;
        let mut reqs = BudgetVec::new(budget).map_err(h)?;
        for (program, id) in progs.iter().zip(ids.iter()) {
            reqs.try_push(Request::Txn(TxnRequest {
                role: ROLE,
                op_id: *id,
                epoch,
                expires_ms,
                schema_version: 0,
                statements: &[],
                request: id.get(..8).unwrap_or_default(),
                deadline_ns: u64::MAX,
                program,
            }))
            .map_err(h)?;
        }
        Ok(e.run_group(&reqs))
    }

    /// Apply transaction `txn` of the batch, committed, to the model.
    fn commit(&mut self, txn: usize) -> Result<(), End> {
        if let Err(err) = self.batch.apply(txn, &mut self.model) {
            return Err(self.fail_with(
                Oracle::Model,
                "the engine committed what the model refuses",
                err,
            ));
        }
        for (_, op) in self.batch.ops(txn) {
            if matches!(op, SimOp::BlobAdd(_)) {
                self.summary.blob_adds += 1;
            }
        }
        self.history
            .try_push(self.model.set_digest())
            .map_err(|err| self.harness(no_memory(err)))?;
        self.seq += 1;
        self.summary.commits += 1;
        Ok(())
    }

    /// Note how the trees and the log moved.
    fn observe(&mut self, e: &SimEngine<'_>) -> Result<(), End> {
        if e.log_end().lsn > e.log_capacity() {
            self.summary.ring_wrapped = true;
        }
        let mut now = [0u64; VIEW_TREES];
        for (i, pages) in now.iter_mut().enumerate() {
            *pages = match e.tree_info(FIRST_TREE + i as u32) {
                Ok(info) => info.map_or(0, |info| info.pages),
                Err(err) => {
                    return Err(self.engine(Oracle::Engine, "a directory lookup failed", err))
                }
            };
        }
        for (last, pages) in self.pages.iter_mut().zip(now) {
            if pages > *last && *last > 0 {
                self.summary.splits += 1;
            }
            if pages < *last && pages > 0 {
                self.summary.merges += 1;
            }
            *last = pages;
        }
        Ok(())
    }

    /// The model oracle on the published state.
    fn check_content(&mut self, e: &SimEngine<'_>) -> Result<(), End> {
        let snap = e
            .snapshot()
            .map_err(|err| self.engine(Oracle::Engine, "no snapshot", err))?;
        if snap.commit_seq() != self.seq {
            return Err(self.fail_numbers(
                Oracle::Model,
                "a snapshot of another commit",
                snap.commit_seq(),
                self.seq,
            ));
        }
        let d = digests(&snap, self.budget)
            .map_err(|err| self.engine(Oracle::Model, "the content could not be read", err))?;
        if d.ordered != self.model.digest() {
            return Err(self.fail_numbers(
                Oracle::Model,
                "the content digest is not the model's",
                snap.commit_seq(),
                self.seq,
            ));
        }
        if d.set != self.model.set_digest() {
            return Err(self.fail(Oracle::Model, "the order-free digest is not the model's"));
        }
        Ok(())
    }

    /// After an open: the durability, receipt, model and structure
    /// oracles.
    fn recovered(
        &mut self,
        storage: &SimStorage,
        db: &SimDb<'_>,
        e: &SimEngine<'_>,
    ) -> Result<(), End> {
        // A new engine decides afresh whether it needs a checkpoint.
        self.needs_checkpoint = false;
        let got = e.commit_seq();
        let sent = if self.pending {
            self.batch.txns() as u64
        } else {
            0
        };
        if got < self.seq {
            if self.damaged {
                return self.rolled_back(e, got);
            }
            return Err(self.fail_numbers(
                Oracle::Durability,
                "an acknowledged commit was lost",
                got,
                self.seq,
            ));
        }
        if got > self.seq + sent {
            return Err(self.fail_numbers(
                Oracle::Durability,
                "recovery reached a commit no call sent",
                got,
                self.seq + sent,
            ));
        }
        if self.pending {
            // The call in flight: its transactions by their receipts.
            let mut found = [(0u64, 0usize); 64];
            let mut n = 0;
            for txn in 0..self.batch.txns() {
                let id = op_id(self.txn + txn as u64);
                let head = e.receipt(ROLE, &id).map_err(|err| {
                    self.engine(Oracle::Receipts, "a receipt could not be read", err)
                })?;
                if let Some(h) = head {
                    if h.status != Status::Committed
                        || h.commit_seq <= self.seq
                        || h.commit_seq > got
                    {
                        return Err(self.fail_numbers(
                            Oracle::Receipts,
                            "a receipt of the call in flight is outside its commits",
                            h.commit_seq,
                            got,
                        ));
                    }
                    if let Some(slot) = found.get_mut(n) {
                        *slot = (h.commit_seq, txn);
                        n += 1;
                    }
                }
            }
            let found = found.get_mut(..n).unwrap_or_default();
            found.sort_unstable();
            if n as u64 != got - self.seq {
                return Err(self.fail_numbers(
                    Oracle::Receipts,
                    "the recovered commits are not the call's receipts",
                    n as u64,
                    got - self.seq,
                ));
            }
            for &(s, txn) in found.iter() {
                if s != self.seq + 1 {
                    return Err(self.fail_numbers(
                        Oracle::Receipts,
                        "the call's receipts are not dense",
                        s,
                        self.seq + 1,
                    ));
                }
                self.commit(txn)?;
            }
            self.txn += self.batch.txns() as u64;
            self.pending = false;
        }
        self.check_content(e)?;
        self.check_receipts(e)?;
        self.verify(storage, e)?;
        if !self.damaged {
            // The count is one a checkpoint published, at least the last
            // a returned one did, and the storage was made at it.
            let count = e.superblock().block_count;
            if count < self.published {
                return Err(self.fail_numbers(
                    Oracle::Durability,
                    "recovery found a block count under one published",
                    count,
                    self.published,
                ));
            }
            let size = storage.size().map_err(|err| self.io(err))?;
            if size != count.saturating_mul(BLOCK64) {
                return Err(self.fail_numbers(
                    Oracle::Structure,
                    "the storage's size is not the superblock's count",
                    size,
                    count.saturating_mul(BLOCK64),
                ));
            }
            self.preallocated(storage, e)?;
        }
        let reserved = db.free_set().map_err(|err| self.harness(err))?.reserved();
        if reserved != 0 {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "blocks reserved after recovery",
                reserved,
                0,
            ));
        }
        self.check_rewrites(storage)?;
        self.observe(e)
    }

    /// Past tolerance the store opened at commit `got`, before the last
    /// acknowledged: it must be the model's state there.
    fn rolled_back(&mut self, e: &SimEngine<'_>, got: u64) -> Result<(), End> {
        let snap = e
            .snapshot()
            .map_err(|err| self.engine(Oracle::Damage, "no snapshot", err))?;
        let d = digests(&snap, self.budget)
            .map_err(|err| self.engine(Oracle::Damage, "the content could not be read", err))?;
        let want = usize::try_from(got)
            .ok()
            .and_then(|i| self.history.get(i))
            .copied();
        if want != Some(d.set) {
            return Err(self.fail_numbers(
                Oracle::Damage,
                "a damaged store opened at no commit's state",
                got,
                self.seq,
            ));
        }
        self.summary.rolled_back = true;
        self.summary.refused = true;
        Err(End::Refused)
    }

    /// Every transaction through the commit has its receipt, acknowledged
    /// or not, with its request's digest, and an expiry entry each.
    fn check_receipts(&mut self, e: &SimEngine<'_>) -> Result<(), End> {
        let snap = e
            .snapshot()
            .map_err(|err| self.engine(Oracle::Engine, "no snapshot", err))?;
        let epoch = e.superblock().store_epoch;
        let seq = self.seq;
        let words = usize::try_from(seq / 64 + 1).unwrap_or(usize::MAX);
        let mut seen = BudgetVec::filled(self.budget, words, 0u64)
            .map_err(|err| self.harness(no_memory(err)))?;
        let mut count = 0u64;
        let mut wrong: Option<&'static str> = None;
        let present = |tree| snap.tree_info(tree).map(|i| i.is_some());
        let has = present(RECEIPTS)
            .map_err(|err| self.engine(Oracle::Receipts, "the receipts could not be read", err))?;
        if has {
            let r = scan(&snap, RECEIPTS, SCAN, |k, v| {
                if k == &receipt::HORIZON_KEY[..] {
                    return Ok(());
                }
                let (role, id, part) = receipt::parse_key(k)?;
                if part != 0 {
                    return Ok(());
                }
                let h = receipt::Head::decode(v)?;
                let request = id.get(..8).unwrap_or_default();
                let digest = receipt::digest(ROLE, &epoch, h.expires_ms, request);
                let bit = h.commit_seq.wrapping_sub(1);
                let word = usize::try_from(bit / 64).ok().and_then(|w| seen.get_mut(w));
                match word {
                    _ if role != ROLE || h.status != Status::Committed => {
                        wrong = Some("a receipt of another role or status")
                    }
                    _ if h.digest != digest => wrong = Some("a receipt with another digest"),
                    Some(w) if h.commit_seq >= 1 && h.commit_seq <= seq => {
                        if *w & (1 << (bit % 64)) != 0 {
                            wrong = Some("two receipts at one commit");
                        }
                        *w |= 1 << (bit % 64);
                    }
                    _ => wrong = Some("a receipt past the commit"),
                }
                count += 1;
                Ok(())
            });
            r.map_err(|err| self.engine(Oracle::Receipts, "the receipts could not be read", err))?;
        }
        if let Some(what) = wrong {
            return Err(self.fail(Oracle::Receipts, what));
        }
        if count != seq {
            return Err(self.fail_numbers(
                Oracle::Receipts,
                "receipts are not one per commit",
                count,
                seq,
            ));
        }
        let mut expiries = 0u64;
        if present(RECEIPT_EXPIRY)
            .map_err(|err| self.engine(Oracle::Receipts, "the receipts could not be read", err))?
        {
            scan(&snap, RECEIPT_EXPIRY, SCAN, |_, _| {
                expiries += 1;
                Ok(())
            })
            .map_err(|err| self.engine(Oracle::Receipts, "the expiries could not be read", err))?;
        }
        if expiries != count {
            return Err(self.fail_numbers(
                Oracle::Receipts,
                "expiry entries are not one per receipt",
                expiries,
                count,
            ));
        }
        Ok(())
    }

    /// The structure oracle: the checkpoint verifies clean.
    fn verify(&mut self, storage: &SimStorage, e: &SimEngine<'_>) -> Result<(), End> {
        let sb = *e.superblock();
        let bytes = crate::verify::budget_for(sb.block_count);
        let child = self
            .budget
            .child(bytes.saturating_add(1 << 20))
            .map_err(|err| self.harness(no_memory(err)))?;
        let mut findings = 0u64;
        let report = crate::verify::store_in(storage, &sb, LAYOUT, &child, &|| true, &mut |note| {
            if matches!(note, crate::verify::Note::Finding(_)) {
                findings += 1;
            }
            true
        });
        let report =
            report.map_err(|err| self.engine(Oracle::Structure, "verify did not run", err))?;
        if self.damaged {
            return Ok(());
        }
        if findings != 0 || report.findings != 0 {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "verify found damage",
                report.findings.max(findings),
                0,
            ));
        }
        if report.commit_seq != self.seq {
            return Err(self.fail_numbers(
                Oracle::Structure,
                "the checkpoint verified is not the recovered commit",
                report.commit_seq,
                self.seq,
            ));
        }
        Ok(())
    }

    /// The query oracle: point gets, a range each way and a blob's
    /// bytes, through a fresh snapshot, sometimes under read errors.
    fn query(&mut self, storage: &SimStorage, e: &SimEngine<'_>) -> Result<(), End> {
        self.summary.queries += 1;
        let flaky = self.chance(self.plan.flaky_query);
        if flaky {
            storage
                .set_faults(Faults {
                    read_error: 20_000,
                    ..self.base_faults
                })
                .map_err(|err| self.io(err))?;
        }
        self.mark(storage)?;
        let r = self.queries(e);
        storage
            .set_faults(self.base_faults)
            .map_err(|err| self.io(err))?;
        match r {
            Ok(()) => Ok(()),
            Err(QueryEnd::Engine(err @ Error::Io(io)))
                if flaky && io.op == IoOp::Read && self.excused(storage, &err)? =>
            {
                self.summary.read_refusals += 1;
                Ok(())
            }
            Err(QueryEnd::Engine(err)) => Err(self.engine(Oracle::Query, "a query failed", err)),
            Err(QueryEnd::Wrong(what)) => Err(self.fail(Oracle::Query, what)),
        }
    }

    fn queries(&mut self, e: &SimEngine<'_>) -> Result<(), QueryEnd> {
        let snap = e.snapshot().map_err(QueryEnd::Engine)?;
        let shape = *self.workload.shape();
        let trees = (shape.trees as usize).clamp(1, VIEW_TREES) as u64;
        let tree = FIRST_TREE + self.rng.below(trees + 1) as u32;
        let model = self.model.tree(tree);
        // Every other commit's queries read through a reader `within`
        // and the tree's handle (DESIGN.md §10), the rest by id.
        let within = if self.seq % 2 == 1 {
            let w = snap.within().map_err(QueryEnd::Engine)?;
            Some((w, w.tree(tree).map_err(QueryEnd::Engine)?))
        } else {
            None
        };
        let mut key = [0u8; KEY_BUF];
        for _ in 0..4 {
            let k: &[u8] = match model.filter(|t| !t.is_empty() && self.rng.below(2) == 0) {
                Some(t) => t
                    .row(self.rng.below(t.len() as u64) as usize)
                    .map(|(k, _)| k)
                    .unwrap_or_default(),
                None => {
                    let n = shape.key(self.rng.below(shape.keys.max(1)), &mut key);
                    key.get(..n).unwrap_or_default()
                }
            };
            let want = model.and_then(|t| t.get(k));
            let value = &mut self.frame;
            let got = match &within {
                None => snap.get_into(tree, k, value),
                Some((w, Some(t))) => w.get_into(t, k, value),
                Some((_, None)) => Err(Error::Invalid("unknown tree")),
            };
            let got = got.map(|n| n.map(|n| want == value.get(..n)));
            match (got, model) {
                (Err(Error::Invalid("unknown tree")), None) => {}
                (Err(err), _) => return Err(QueryEnd::Engine(err)),
                (Ok(_), None) => return Err(QueryEnd::Wrong("a dropped tree answered a get")),
                (Ok(None), Some(_)) if want.is_none() => {}
                (Ok(Some(true)), Some(_)) => {}
                (Ok(_), Some(_)) => return Err(QueryEnd::Wrong("a get answered otherwise")),
            }
        }
        if let Some(t) = model {
            let open = |dir: Direction, start: Start<'_>| match &within {
                None => snap.cursor(tree, dir, start),
                Some((w, Some(h))) => w.cursor(h, dir, start),
                Some((_, None)) => Err(Error::Invalid("unknown tree")),
            };
            Self::range(&mut self.rng, &open, t, &shape, &mut self.frame)?;
        }
        self.blob_query(&snap)
    }

    /// A range from a random bound, either way, compared row by row.
    fn range<'s, 'a>(
        rng: &mut Rng,
        open: &dyn Fn(Direction, Start<'_>) -> Result<SimCursor<'s, 'a>, Error>,
        t: &Tree,
        shape: &Shape,
        value: &mut [u8],
    ) -> Result<(), QueryEnd> {
        let mut key = [0u8; KEY_BUF];
        let n = shape.key(rng.below(shape.keys.max(1)), &mut key);
        let k = key.get(..n).unwrap_or_default();
        let dir = if rng.below(2) == 0 {
            Direction::Forward
        } else {
            Direction::Reverse
        };
        let (start, first) = match rng.below(3) {
            0 => (
                Start::Edge,
                match dir {
                    Direction::Forward => 0,
                    Direction::Reverse => t.len(),
                },
            ),
            1 => (
                Start::Included(k),
                match dir {
                    Direction::Forward => t.lower_bound(k),
                    // Rows at or below k.
                    Direction::Reverse => {
                        let lb = t.lower_bound(k);
                        lb + usize::from(t.get(k).is_some())
                    }
                },
            ),
            _ => (
                Start::Excluded(k),
                match dir {
                    Direction::Forward => t.lower_bound(k) + usize::from(t.get(k).is_some()),
                    Direction::Reverse => t.lower_bound(k),
                },
            ),
        };
        // `first` is the next row forward, or one past the next reverse.
        let limit = 1 + rng.below(200) as usize;
        let mut c = open(dir, start).map_err(QueryEnd::Engine)?;
        let mut at = first;
        let mut seen = 0usize;
        let mut wrong = false;
        loop {
            let mut pace = Pace {
                rows: 1 + rng.below(40),
                pages: 1 + rng.below(8),
            };
            let step = c
                .next_into(&mut pace, value, |k, v| {
                    let want = match dir {
                        Direction::Forward => {
                            let w = t.row(at);
                            at += 1;
                            w
                        }
                        Direction::Reverse => match at.checked_sub(1) {
                            Some(p) => {
                                at = p;
                                t.row(p)
                            }
                            None => None,
                        },
                    };
                    wrong |= want != Some((k, v));
                    seen += 1;
                    !wrong && seen < limit
                })
                .map_err(QueryEnd::Engine)?;
            if wrong {
                return Err(QueryEnd::Wrong("a range answered another row"));
            }
            match step {
                Step::Done => {
                    let left = match dir {
                        Direction::Forward => at < t.len(),
                        Direction::Reverse => at > 0,
                    };
                    if left {
                        return Err(QueryEnd::Wrong("a range ended before the model's"));
                    }
                    return Ok(());
                }
                // Only the callback stops a range: at its limit.
                Step::Stopped if seen == limit => return Ok(()),
                Step::Stopped => return Err(QueryEnd::Wrong("a range stopped early")),
                Step::Paused => {}
            }
        }
    }

    /// A blob's bytes from a random place, and an id no blob has.
    fn blob_query(&mut self, snap: &SimSnap<'_>) -> Result<(), QueryEnd> {
        let none = [0xa5u8; 32];
        if snap.blob(&none).map_err(QueryEnd::Engine)?.is_some() {
            return Err(QueryEnd::Wrong("a blob no one uploaded"));
        }
        let n = self.model.blobs().len() as u64;
        if n == 0 {
            return Ok(());
        }
        let pick = self.rng.below(n) as usize;
        let Some((id, refs)) = self.model.blobs().nth(pick).map(|(id, r)| (*id, r)) else {
            return Ok(());
        };
        let Some(spec) = self.workload.spec(&id) else {
            return Ok(());
        };
        let Some(b) = snap.blob(&id).map_err(QueryEnd::Engine)? else {
            return Err(QueryEnd::Wrong("a blob held is missing"));
        };
        if b.refs() != refs || b.len() != spec.len {
            return Err(QueryEnd::Wrong("a blob's references or length"));
        }
        let offset = self.rng.below(spec.len + 1);
        let len = (spec.len - offset).min(1 + self.rng.below(MAX_READ as u64)) as usize;
        let buf = self.frame.get_mut(..len).unwrap_or_default();
        let got = b.read(offset, buf).map_err(QueryEnd::Engine)?;
        if got != len || !spec.matches(offset, buf) {
            return Err(QueryEnd::Wrong("a blob read other bytes"));
        }
        Ok(())
    }

    /// Hold a snapshot or, in a run that takes them, a hold across
    /// steps, or let one go and check it read the state it was taken
    /// at. Returns whether the engine lives.
    fn pin<'d>(
        &mut self,
        pins: &mut [Option<Pin<'d>>; 2],
        e: &mut SimEngine<'d>,
        storage: &SimStorage,
    ) -> Result<bool, End> {
        let i = self.rng.below(2) as usize;
        let hold = self.plan.holds && self.rng.below(2) == 0;
        let Some(slot) = pins.get_mut(i) else {
            return Ok(true);
        };
        if let Some(p) = slot.take() {
            self.release(p, e, storage)?;
            return Ok(true);
        }
        let snap = if hold {
            // A hold checkpoints first: the liveness oracle's.
            let before = self.before_publish(e)?;
            match e.hold(DEFAULT_SNAPSHOT_MAX_MS) {
                Ok((snap, sb)) => {
                    self.unscathed(storage, "a hold succeeded over a failed write or sync")?;
                    self.publish_liveness(e, before)?;
                    self.published = self.published.max(sb.block_count);
                    self.preallocated(storage, e)?;
                    self.summary.holds += 1;
                    snap
                }
                Err(err) if e.failed() && self.excused(storage, &err)? => return Ok(false),
                Err(err) => return Err(self.engine(Oracle::Engine, "a hold was refused", err)),
            }
        } else {
            e.snapshot()
                .map_err(|err| self.engine(Oracle::Engine, "no snapshot", err))?
        };
        if snap.commit_seq() != self.seq {
            return Err(self.fail_numbers(
                Oracle::Model,
                "a snapshot of another commit",
                snap.commit_seq(),
                self.seq,
            ));
        }
        self.summary.snapshots_held += 1;
        if let Some(slot) = pins.get_mut(i) {
            *slot = Some(Pin {
                snap,
                digest: self.model.digest(),
                hold,
            });
        }
        Ok(true)
    }

    fn release(&mut self, p: Pin<'_>, e: &SimEngine<'_>, storage: &SimStorage) -> Result<(), End> {
        match digests(&p.snap, self.budget) {
            Ok(d) if d.ordered == p.digest => Ok(()),
            Ok(_) => Err(self.fail(Oracle::Model, "a held snapshot read another state")),
            Err(Error::SnapshotExpired) => {
                self.summary.snapshots_expired += 1;
                Ok(())
            }
            // A read that evicted a dirty frame met the fault that
            // failed the engine.
            Err(err @ (Error::Failed | Error::Io(_))) if self.excused(storage, &err)? => {
                if matches!(err, Error::Failed) && !e.failed() {
                    return Err(self.fail_with(
                        Oracle::Engine,
                        "a held snapshot read a stopped store",
                        err,
                    ));
                }
                Ok(())
            }
            Err(err) => Err(self.engine(Oracle::Model, "a held snapshot could not be read", err)),
        }
    }

    fn release_all(
        &mut self,
        pins: &mut [Option<Pin<'_>>; 2],
        e: &SimEngine<'_>,
        storage: &SimStorage,
    ) -> Result<(), End> {
        for slot in pins.iter_mut() {
            if let Some(p) = slot.take() {
                self.release(p, e, storage)?;
            }
        }
        Ok(())
    }

    /// Damage the design tolerates: sectors of one log copy rot, or the
    /// plan's copy of either superblock pair does, until written again.
    /// A copy that fails its reads for good is not among them: at a
    /// tail the crash tore in the other log copy recovery cannot tell a
    /// torn entry from an unreadable valid one, and refuses; and a pair
    /// one of whose copies stays unreadable has one copy left for step
    /// 2 of recovery to rewrite in place (DESIGN.md §7).
    fn tolerated_damage(&mut self, storage: &SimStorage, e: &SimEngine<'_>) -> Result<(), End> {
        let sb = e.superblock();
        let sector = SECTOR as u64;
        let ring = sb.log_blocks / 2 * BLOCK64;
        let log = match (self.plan.log_copy, self.plan.sb_copy) {
            (Some(_), Some(_)) => self.rng.below(2) == 0,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return Ok(()),
        };
        self.summary.tolerated_damage += 1;
        let r = match (log, self.plan.log_copy, self.plan.sb_copy) {
            (true, Some(copy), _) => {
                let start = LOG_FIRST * BLOCK64 + copy * ring;
                let at = start + self.rng.below(ring / sector) * sector;
                let len = ((1 + self.rng.below(4)) * sector).min(start + ring - at);
                storage.rot(at, usize::try_from(len).unwrap_or(0))
            }
            (_, _, Some(copy)) => {
                // Copy `copy` of either pair: slot `copy * 2` is pair
                // A's, `copy * 2 + 1` pair B's.
                let slot = copy * 2 + self.rng.below(2);
                let room = superblock::LEN as u64;
                let off = self.rng.below(room);
                let at = slot * BLOCK64 + off;
                let len = usize::try_from(1 + self.rng.below(room - off)).unwrap_or(1);
                storage.rot(at, len)
            }
            _ => Ok(()),
        };
        r.map_err(|err| self.io(err))
    }

    /// Begin the damaged phase the plan names, if any: damage past
    /// tolerance, then more steps whose answers must be the model's or
    /// refusals.
    fn begin_damage(&mut self, storage: &SimStorage, e: &SimEngine<'_>) -> Result<bool, End> {
        let Some(damage) = self.plan.damage else {
            return Ok(false);
        };
        self.damaged = true;
        self.summary.damaged = true;
        self.limit = self.step + DAMAGE_STEPS;
        let sb = e.superblock();
        let grid = (LOG_FIRST + sb.log_blocks) * BLOCK64;
        let size = storage.size().map_err(|err| self.io(err))?;
        let r = match damage {
            Damage::GridRot | Damage::GridReads => {
                // A live tree's root half the time, else anywhere in
                // the grid, free blocks included.
                let trees = self.model.trees().len() as u64;
                let pick = self.rng.below(trees.saturating_mul(2).max(1));
                let tree = self.model.trees().nth(pick as usize).map(|(id, _)| id);
                let info = match tree {
                    Some(id) => e.tree_info(id).map_err(|err| {
                        self.fail_with(Oracle::Engine, "a directory lookup failed", err)
                    })?,
                    None => None,
                };
                let root = info.filter(|info| !info.root.is_empty());
                let at = match root {
                    Some(info) => info.root.ptr.address * BLOCK64 + self.rng.below(BLOCK64 - 64),
                    None => grid + self.rng.below(size.saturating_sub(grid).max(1)),
                };
                let len = 1 + self.rng.below(16 << 10).min(size.saturating_sub(at + 1));
                let len = usize::try_from(len).unwrap_or(1);
                if damage == Damage::GridRot {
                    storage.rot(at, len)
                } else {
                    storage.fail_reads(at, len)
                }
            }
            Damage::LivePair => {
                let mut r = Ok(());
                for slot in pair_slots(sb.sequence) {
                    let at =
                        u64::from(slot) * BLOCK64 + self.rng.below(superblock::LEN as u64 - 64);
                    r = r.and(storage.rot(at, 1 + self.rng.below(64) as usize));
                }
                r
            }
            Damage::Writes => {
                self.base_faults = Faults {
                    lost_write: 5_000 + self.rng.below(50_000) as u32,
                    misdirected_write: 5_000 + self.rng.below(50_000) as u32,
                    ..Faults::default()
                };
                storage.set_faults(self.base_faults)
            }
        };
        r.map_err(|err| self.io(err))?;
        Ok(true)
    }
}

/// Why a query stopped.
enum QueryEnd {
    Engine(Error),
    Wrong(&'static str),
}

/// Check fragmentation independently against the free bitmap: the
/// largest runs an upload may take do not hold it.
fn fragmented(db: &SimDb<'_>, len: u64) -> Result<bool, Error> {
    let blocks = blob::blocks_for(len);
    if blocks <= blob::MAX_RUNS as u64 {
        return Ok(false);
    }
    let link = (blob::parts(len, blob::MAX_RUNS) as u64)
        .saturating_add(6)
        .saturating_mul(crate::btree::OP_BLOCKS)
        .saturating_add(crate::page::OVERFLOW_PAGES as u64);
    let floor = db.uploads_floor()?.saturating_add(link);
    let free = db.free_set()?;
    if free.available() < blocks.saturating_add(floor.max(free.claim())) {
        return Ok(false);
    }
    let mut largest = [0u64; blob::MAX_RUNS];
    let mut run = 0;
    for block in free.grid_first()..=free.blocks() {
        if block < free.blocks() && !free.is_busy(block) {
            run += 1;
        } else if let Some(least) = largest.iter_mut().min() {
            *least = run.max(*least);
            run = 0;
        }
    }
    Ok(largest.iter().sum::<u64>() < blocks)
}

/// Write the dirty pages in parts, as far as is worth it.
fn write_first(e: &SimEngine<'_>) -> Result<(), Error> {
    let mut sweep = Sweep::default();
    while e.db().write_part(&mut sweep)?.is_some() {}
    Ok(())
}

/// Upload `spec` whole through `db`, `frame` its scratch.
fn upload<'d>(
    db: &'d SimDb<'d>,
    spec: &BlobSpec,
    frame: &mut [u8],
) -> Result<crate::blob::Ticket<'d, &'d SimStorage, &'d SimClock>, Error> {
    upload_for(db, spec, frame, 60_000)
}

/// [`upload`], its ticket given `timeout_ms`.
fn upload_for<'d>(
    db: &'d SimDb<'d>,
    spec: &BlobSpec,
    frame: &mut [u8],
    timeout_ms: u64,
) -> Result<crate::blob::Ticket<'d, &'d SimStorage, &'d SimClock>, Error> {
    let mut u = db.begin_upload(spec.len, &spec.id, timeout_ms)?;
    let mut at = 0;
    while at < spec.len {
        let n = (spec.len - at).min(MAX_FRAME as u64) as usize;
        let part = frame.get_mut(..n).ok_or(Error::Invalid("upload frame"))?;
        spec.fill(at, part);
        u.write(part)?;
        at += n as u64;
    }
    u.end()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
#[path = "tests/simulate.rs"]
mod tests;
