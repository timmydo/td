//! `verify` for a store's physical structure (DESIGN.md §17): the
//! checkpoint a superblock names, read straight from storage, held to
//! every structural invariant without trusting any of it.
//!
//! - Pointer chain: every page reached from the superblock verifies
//!   against the pointer that named it, decodes, checks whole, is of
//!   its tree, kind and level, and lies in the grid; keys ascend across
//!   a tree and stay within their parents' separators; each overflow
//!   page a leaf cell names is its tree's and holds its part of the
//!   value; each tree's directory entry holds its rows, pages, bytes,
//!   overflow pages and height.
//! - Free set by reachability: every block is reached exactly once
//!   (superblocks and log, tree pages, blob extents, the free set's own
//!   pages) or is free in the checkpoint's bitmap, and the bitmap
//!   counts what the superblock says.
//! - Blobs: each manifest decodes, its parts are all there, its extents
//!   cover its length in the grid, each chunk's bytes hash to the
//!   manifest's hash, and it has a reference.
//! - Receipts: each receipt has its parts and its expiry entry, and
//!   each expiry entry its receipt with that expiry.
//!
//! What needs the schema (rows against indexes, foreign keys, the
//! references blob columns hold, the catalog) is the server's.
//!
//! Memory is the caller's [`Budget`]: a reachability bitmap of one bit
//! a block (2.6 MiB at the largest store), a page buffer a tree level
//! and one for an overflow page,
//! the directory's entries (at most 4,096) and a few blocks; nothing
//! grows with the store's contents. A damaged page is a finding and
//! its subtree is skipped; only a refused budget, a superblock that
//! names no geometry, or a stop ends the run with an error. A stop is
//! asked for before every page, blob chunk and lookup read, so a run
//! ends within one page, or one 64 KiB chunk, of it.

use crate::blob::{self, Head as BlobHead, CHUNK, KEY_LEN, MAX_RUNS};
use crate::btree::{Root, MAX_HEIGHT};
use crate::engine::{TreeInfo, BLOBS, DIRECTORY, FIRST_USER_TREE, MAX_TREES};
use crate::error::Error;
use crate::freeset::{Layout, Reader, READER_BUFS};
use crate::io::Storage;
use crate::key::KEY_MAX;
use crate::layout::{read_block, Block, Header, Kind, Pointer, BLOCK, BLOCK64, LOG_FIRST};
use crate::log::{Ring, MAX_ENTRY};
use crate::page::{self, Entry, Node, INLINE_MAX};
use crate::receipt::{self, Head as ReceiptHead, RECEIPTS, RECEIPT_EXPIRY};
use crate::superblock::{self, Superblock};
use std::fmt;
use td_alloc::{Budget, BudgetVec};
use td_primitives::sha::{Digest, Sha256};

/// Findings reported one by one; past this many only counted.
pub const REPORTED: u64 = 1000;

/// One thing found wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finding {
    /// A page of `tree` at `address` that does not verify, decode or
    /// belong where it was reached.
    Page {
        tree: u32,
        address: u64,
        what: &'static str,
    },
    /// A block reached a second time.
    Twice { tree: u32, address: u64 },
    /// A block outside the grid.
    Outside { tree: u32, address: u64 },
    /// A directory entry's figure its tree does not hold.
    Count {
        tree: u32,
        what: &'static str,
        stored: u64,
        found: u64,
    },
    /// A directory entry that does not decode, or a tree in no place.
    Directory { tree: u32, what: &'static str },
    /// The checkpoint's bitmap says `live` where reachability says not.
    Free { address: u64, live: bool },
    /// The free set's own pages.
    FreeSet { address: u64, what: &'static str },
    /// A blob's manifest or bytes.
    Blob {
        id: [u8; 32],
        chunk: u64,
        what: &'static str,
    },
    /// A receipt or expiry entry.
    Receipt {
        role: u16,
        op_id: [u8; 16],
        what: &'static str,
    },
    /// A superblock copy, by its block, that is not what it should be.
    Superblock { block: u64, what: &'static str },
    /// The log past the checkpoint, damaged so that an open fails.
    Log { what: &'static str },
}

fn hex(f: &mut fmt::Formatter<'_>, b: &[u8]) -> fmt::Result {
    for x in b {
        write!(f, "{x:02x}")?;
    }
    Ok(())
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Finding::Page {
                tree,
                address,
                what,
            } => write!(f, "page tree {tree} block {address}: {what}"),
            Finding::Twice { tree, address } => {
                write!(f, "block {address} reached twice, again by tree {tree}")
            }
            Finding::Outside { tree, address } => {
                write!(f, "block {address} of tree {tree} outside the grid")
            }
            Finding::Count {
                tree,
                what,
                stored,
                found,
            } => write!(f, "count tree {tree} {what}: stored {stored} found {found}"),
            Finding::Directory { tree, what } => write!(f, "directory tree {tree}: {what}"),
            Finding::Free { address, live } => write!(
                f,
                "free set block {address}: {}",
                if live {
                    "marked used, reached by nothing"
                } else {
                    "marked free, reached"
                }
            ),
            Finding::FreeSet { address, what } => write!(f, "free set page {address}: {what}"),
            Finding::Blob { id, chunk, what } => {
                f.write_str("blob ")?;
                hex(f, &id)?;
                write!(f, " chunk {chunk}: {what}")
            }
            Finding::Receipt { role, op_id, what } => {
                write!(f, "receipt role {role} op ")?;
                hex(f, &op_id)?;
                write!(f, ": {what}")
            }
            Finding::Superblock { block, what } => {
                write!(f, "superblock copy block {block}: {what}")
            }
            Finding::Log { what } => write!(f, "log: {what}"),
        }
    }
}

/// What a run reports as it goes.
#[derive(Clone, Copy, Debug)]
pub enum Note<'a> {
    /// A tree walked: what it holds as found.
    Tree {
        tree: u32,
        kind: u8,
        rows: u64,
        pages: u64,
        bytes: u64,
    },
    Finding(&'a Finding),
}

/// What a run found, in sum.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub commit_seq: u64,
    pub trees: u64,
    pub pages: u64,
    pub rows: u64,
    pub blobs: u64,
    pub blob_bytes: u64,
    pub receipts: u64,
    /// Blocks reached, the prefix included.
    pub reached: u64,
    pub findings: u64,
}

/// The bytes a run takes from its budget for a store of `blocks`.
pub const fn budget_for(blocks: u64) -> usize {
    let words = blocks.div_ceil(64);
    let words = if words > usize::MAX as u64 {
        usize::MAX
    } else {
        words as usize
    };
    words
        .saturating_mul(8)
        .saturating_add((MAX_HEIGHT + 2 + READER_BUFS) * BLOCK)
        .saturating_add(MAX_TREES as usize * std::mem::size_of::<(u32, TreeInfo)>())
        .saturating_add(64 << 10)
}

fn alloc<T>(_: T) -> Error {
    Error::Alloc
}

/// What a walk calls with each row.
type RowFn<'f> = dyn FnMut(&mut Ctx<'_>, &[u8], &[u8]) + 'f;

/// The state a run carries: the bitmap of blocks reached and the sink.
struct Ctx<'s> {
    storage: &'s dyn Storage,
    reach: BudgetVec<u64>,
    blocks: u64,
    grid_first: u64,
    report: Report,
    sink: &'s mut dyn FnMut(Note<'_>) -> bool,
    /// Asked before each page, chunk or lookup read: false stops the run.
    alive: &'s dyn Fn() -> bool,
    /// The sink or `alive` said stop: the walks end, the run is refused.
    stopped: bool,
    /// A second walk of trees already checked: nothing marked, and
    /// their pages' findings not reported again.
    quiet: bool,
}

impl Ctx<'_> {
    fn found(&mut self, f: Finding) {
        self.report.findings += 1;
        if self.report.findings <= REPORTED {
            self.note(Note::Finding(&f));
        }
    }

    fn note(&mut self, n: Note<'_>) {
        if !self.stopped && !(self.sink)(n) {
            self.stopped = true;
        }
    }

    /// Whether the run goes on to its next read.
    fn live(&mut self) -> bool {
        if !self.stopped && !(self.alive)() {
            self.stopped = true;
        }
        !self.stopped
    }

    fn reached(&self, b: u64) -> bool {
        usize::try_from(b / 64)
            .ok()
            .and_then(|w| self.reach.get(w))
            .is_some_and(|w| w & (1 << (b % 64)) != 0)
    }

    /// Mark block `b` reached for `tree`; false, and found, if it lies
    /// outside the grid or was reached before.
    fn mark(&mut self, tree: u32, b: u64) -> bool {
        if self.quiet {
            return true;
        }
        if b < self.grid_first || b >= self.blocks {
            self.found(Finding::Outside { tree, address: b });
            return false;
        }
        if self.reached(b) {
            self.found(Finding::Twice { tree, address: b });
            return false;
        }
        if let Some(w) = usize::try_from(b / 64)
            .ok()
            .and_then(|w| self.reach.get_mut(w))
        {
            *w |= 1 << (b % 64);
        }
        self.report.reached += 1;
        true
    }
}

/// A level's position in a walk.
#[derive(Clone, Copy, Debug, Default)]
struct Level {
    idx: usize,
    count: usize,
}

/// An in-order walk over one tree, a page buffer a level and one for
/// an overflow page.
struct Walker {
    blocks: BudgetVec<Block>,
    page: BudgetVec<Block>,
    levels: [Level; MAX_HEIGHT],
    last: [u8; KEY_MAX],
    last_len: Option<usize>,
    bound: [u8; KEY_MAX],
}

/// What a walk found of its tree.
#[derive(Clone, Copy, Debug, Default)]
struct Walked {
    rows: u64,
    pages: u64,
    bytes: u64,
    /// Of `pages`, overflow pages.
    overflow: u64,
    damaged: bool,
}

fn kind_at(level: usize) -> Kind {
    if level == 0 {
        Kind::Leaf
    } else {
        Kind::Internal
    }
}

/// Read and check the page `ptr` names as `tree`'s at `level`.
fn page(
    storage: &dyn Storage,
    tree: u32,
    ptr: Pointer,
    level: usize,
    block: &mut Block,
) -> Result<(), &'static str> {
    let h = read_block(storage, ptr, kind_at(level), block).map_err(|e| match e {
        Error::Corrupt(c) => c.what,
        Error::Io(_) => "unreadable",
        _ => "unreadable",
    })?;
    if h.tree != tree {
        return Err("a page of another tree");
    }
    if usize::from(h.level) != level {
        return Err("a page at another level");
    }
    let node = Node::decode(block).map_err(|_| "a node that does not decode")?;
    node.check().map_err(|e| match e {
        Error::Corrupt(c) => c.what,
        _ => "a node that does not check",
    })?;
    Ok(())
}

/// Whether `tree` is one whose rows the engine writes, and so keeps
/// inline (DESIGN.md §8), and verify reads.
fn inline_only(tree: u32) -> bool {
    matches!(tree, DIRECTORY | BLOBS | RECEIPTS | RECEIPT_EXPIRY)
}

/// Read and check the overflow page `ptr` names as `tree`'s, holding
/// `want` bytes of its value.
fn overflow_page(
    storage: &dyn Storage,
    tree: u32,
    ptr: Pointer,
    want: usize,
    block: &mut Block,
) -> Result<(), &'static str> {
    let h = read_block(storage, ptr, Kind::Overflow, block).map_err(|e| match e {
        Error::Corrupt(c) => c.what,
        _ => "unreadable",
    })?;
    if h.tree != tree {
        return Err("a page of another tree");
    }
    let bytes = page::overflow_bytes(block).map_err(|e| match e {
        Error::Corrupt(c) => c.what,
        _ => "an overflow page that does not check",
    })?;
    if bytes.len() != want {
        return Err("an overflow page of another length");
    }
    Ok(())
}

impl Walker {
    fn new(budget: &Budget) -> Result<Self, Error> {
        Ok(Self {
            blocks: BudgetVec::filled(budget, MAX_HEIGHT, [0u8; BLOCK]).map_err(alloc)?,
            page: BudgetVec::filled(budget, 1, [0u8; BLOCK]).map_err(alloc)?,
            levels: [Level::default(); MAX_HEIGHT],
            last: [0; KEY_MAX],
            last_len: None,
            bound: [0; KEY_MAX],
        })
    }

    /// Load depth `d` from `ptr`; false, found, if it does not check.
    fn load(&mut self, cx: &mut Ctx<'_>, tree: u32, ptr: Pointer, d: usize, level: usize) -> bool {
        if !cx.live() || !cx.mark(tree, ptr.address) {
            return false;
        }
        let Some(block) = self.blocks.get_mut(d) else {
            return false;
        };
        if let Err(what) = page(cx.storage, tree, ptr, level, block) {
            if !cx.quiet {
                cx.found(Finding::Page {
                    tree,
                    address: ptr.address,
                    what,
                });
            }
            return false;
        }
        let count = Node::decode(block).map(|n| n.count()).unwrap_or(0);
        if let Some(l) = self.levels.get_mut(d) {
            *l = Level { idx: 0, count };
        }
        true
    }

    fn node(&self, d: usize) -> Option<Node<'_>> {
        Node::decode(self.blocks.get(d)?).ok()
    }

    /// Reach and check each overflow page of cell `i` of the leaf at
    /// depth `d`; false if one is damaged or reached before.
    fn overflow(
        &mut self,
        cx: &mut Ctx<'_>,
        tree: u32,
        d: usize,
        i: usize,
        w: &mut Walked,
    ) -> bool {
        let Walker { blocks, page, .. } = self;
        let (Some(leaf), Some(buf)) = (blocks.get(d), page.first_mut()) else {
            return false;
        };
        let Ok(Entry::Overflow(o)) = Node::decode(leaf).and_then(|n| n.entry(i)) else {
            return false;
        };
        let mut whole = true;
        for j in 0..o.pages() {
            let Some(ptr) = o.page(j) else {
                return false;
            };
            if !cx.live() {
                return false;
            }
            if !cx.mark(tree, ptr.address) {
                whole = false;
                continue;
            }
            match overflow_page(cx.storage, tree, ptr, o.page_len(j), buf) {
                Ok(()) => {
                    w.pages += 1;
                    w.overflow += 1;
                }
                Err(what) => {
                    if !cx.quiet {
                        cx.found(Finding::Page {
                            tree,
                            address: ptr.address,
                            what,
                        });
                    }
                    whole = false;
                }
            }
        }
        whole
    }

    /// Whether `key` lies within the separators above leaf depth `leaf`:
    /// at or above the nearest one left of the path, below the nearest
    /// one right of it.
    fn within(&mut self, leaf: usize, key: &[u8]) -> bool {
        let Walker {
            blocks,
            levels,
            bound,
            ..
        } = self;
        let node = |d: usize| blocks.get(d).and_then(|b| Node::decode(b).ok());
        for d in (0..leaf).rev() {
            let Some(l) = levels.get(d).copied() else {
                return false;
            };
            if l.idx > 0 {
                let n = node(d).and_then(|n| n.key_into(l.idx, bound).ok());
                match n.and_then(|n| bound.get(..n)) {
                    Some(lo) if key >= lo => break,
                    _ => return false,
                }
            }
        }
        for d in (0..leaf).rev() {
            let Some(l) = levels.get(d).copied() else {
                return false;
            };
            if l.idx + 1 < l.count {
                let n = node(d).and_then(|n| n.key_into(l.idx + 1, bound).ok());
                return match n.and_then(|n| bound.get(..n)) {
                    Some(hi) => key < hi,
                    None => false,
                };
            }
        }
        true
    }

    /// Walk `tree` from `root`, calling `f` with each row in key order.
    fn walk(&mut self, cx: &mut Ctx<'_>, tree: u32, root: Root, f: &mut RowFn<'_>) -> Walked {
        let mut w = Walked::default();
        self.last_len = None;
        let height = usize::from(root.height);
        if height == 0 {
            return w;
        }
        if height > MAX_HEIGHT || !self.load(cx, tree, root.ptr, 0, height - 1) {
            w.damaged = true;
            return w;
        }
        w.pages += 1;
        let mut d = 0usize;
        let mut key = [0u8; KEY_MAX];
        loop {
            let level = height - 1 - d;
            if level == 0 {
                // A leaf: each row in order and within its separators.
                let count = self.levels.get(d).map_or(0, |l| l.count);
                for i in 0..count {
                    let row = self.node(d).and_then(|n| {
                        let kl = n.key_into(i, &mut key).ok()?;
                        let e = n.entry(i).ok()?;
                        Some((kl, e.len(), e.pages()))
                    });
                    let Some((kl, vl, pages)) = row else {
                        w.damaged = true;
                        break;
                    };
                    // The engine's own rows are inline: one in overflow
                    // pages is damage, not a row to pass over. A quiet
                    // pass reads no page the first pass checked.
                    if pages > 0 && inline_only(tree) {
                        if !cx.quiet {
                            cx.found(Finding::Page {
                                tree,
                                address: self.node(d).map_or(0, |n| n.address()),
                                what: "a value in overflow pages",
                            });
                        }
                        w.damaged = true;
                    } else if pages > 0 && !cx.quiet && !self.overflow(cx, tree, d, i, &mut w) {
                        w.damaged = true;
                    }
                    if cx.stopped {
                        return w;
                    }
                    let k = key.get(..kl).unwrap_or_default();
                    let ascending = match self.last_len {
                        Some(n) => self.last.get(..n).is_some_and(|last| k > last),
                        None => true,
                    };
                    if let Some(l) = self.levels.get_mut(d) {
                        l.idx = i;
                    }
                    if (!ascending || !self.within(d, k)) && !cx.quiet {
                        cx.found(Finding::Page {
                            tree,
                            address: self.node(d).map_or(0, |n| n.address()),
                            what: "a key out of order",
                        });
                        w.damaged = true;
                    }
                    if let Some(dst) = self.last.get_mut(..kl) {
                        dst.copy_from_slice(k);
                        self.last_len = Some(kl);
                    }
                    w.rows += 1;
                    w.bytes += (kl + vl) as u64;
                    let Some(b) = self.blocks.get(d) else { break };
                    let Ok(n) = Node::decode(b) else { break };
                    if let Ok(v) = n.value(i) {
                        f(cx, k, v);
                    }
                    if cx.stopped {
                        return w;
                    }
                }
                // Up to the next child not yet walked.
                loop {
                    if d == 0 {
                        return w;
                    }
                    d -= 1;
                    let Some(l) = self.levels.get_mut(d) else {
                        return w;
                    };
                    l.idx += 1;
                    if l.idx < l.count {
                        break;
                    }
                }
            }
            let idx = self.levels.get(d).map_or(0, |l| l.idx);
            let child = self.node(d).and_then(|n| n.child(idx).ok());
            let level = height - 1 - d;
            let loaded = match child {
                Some(c) => self.load(cx, tree, c, d + 1, level - 1),
                None => false,
            };
            if loaded {
                w.pages += 1;
                d += 1;
                continue;
            }
            // A damaged child: skipped, the walk going on past it.
            w.damaged = true;
            if let Some(l) = self.levels.get_mut(d + 1) {
                *l = Level { idx: 0, count: 0 };
            }
            d += 1;
            // Treat it as a leaf of no rows.
            let mut up = true;
            while up {
                if d == 0 {
                    return w;
                }
                d -= 1;
                match self.levels.get_mut(d) {
                    Some(l) => {
                        l.idx += 1;
                        up = l.idx >= l.count;
                    }
                    None => return w,
                }
            }
        }
    }
}

/// The root of the tree whose root page `ptr` names: its height is the
/// page's level plus one.
fn root_of(storage: &dyn Storage, ptr: Pointer, block: &mut Block) -> Result<Root, &'static str> {
    if ptr.is_null() {
        return Ok(Root::EMPTY);
    }
    let offset = ptr
        .address
        .checked_mul(BLOCK64)
        .ok_or("a block past the file")?;
    storage.read_at(block, offset).map_err(|_| "unreadable")?;
    let h = Header::decode(block).ok_or("a header that does not decode")?;
    let height = h.level.checked_add(1).ok_or("a level past the tallest")?;
    if usize::from(height) > MAX_HEIGHT {
        return Err("a level past the tallest");
    }
    Ok(Root { ptr, height })
}

/// The value of `key` in the tree at `root`, copied to `out`: its
/// length, `None` if absent or unreadable.
fn get(
    storage: &dyn Storage,
    tree: u32,
    root: Root,
    key: &[u8],
    block: &mut Block,
    out: &mut [u8],
) -> Option<usize> {
    let mut ptr = root.ptr;
    let mut level = usize::from(root.height).checked_sub(1)?;
    loop {
        page(storage, tree, ptr, level, block).ok()?;
        let n = Node::decode(block).ok()?;
        if level == 0 {
            let (i, exact) = n.lower_bound(key).ok()?;
            if !exact {
                return None;
            }
            let v = n.value(i).ok()?;
            out.get_mut(..v.len())?.copy_from_slice(v);
            return Some(v.len());
        }
        ptr = n.child(n.child_for(key).ok()?).ok()?;
        level -= 1;
    }
}

/// A blob's manifest as its rows go by.
struct BlobState {
    id: [u8; 32],
    head: BlobHead,
    /// The next part expected, and the next chunk to hash.
    part: u8,
    chunk: u64,
    ok: bool,
}

/// Verify `sb`'s checkpoint in `storage`, its memory from `budget`,
/// each tree walked and each finding to `sink`; a `sink` returning
/// false ends the run, refused, as `alive` returning false does before
/// any page, blob chunk or lookup is read.
pub fn store(
    storage: &dyn Storage,
    sb: &Superblock,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    sink: &mut dyn FnMut(Note<'_>) -> bool,
) -> Result<Report, Error> {
    store_in(storage, sb, Layout::REAL, budget, alive, sink)
}

/// [`store`], of a store in free-set layout `layout`.
pub(crate) fn store_in(
    storage: &dyn Storage,
    sb: &Superblock,
    layout: Layout,
    budget: &Budget,
    alive: &dyn Fn() -> bool,
    sink: &mut dyn FnMut(Note<'_>) -> bool,
) -> Result<Report, Error> {
    let blocks = sb.block_count;
    let grid_first = LOG_FIRST
        .checked_add(sb.log_blocks)
        .filter(|&g| g < blocks)
        .ok_or(Error::Invalid("a superblock's geometry"))?;
    let words = usize::try_from(blocks.div_ceil(64)).map_err(|_| Error::Alloc)?;
    let mut cx = Ctx {
        storage,
        reach: BudgetVec::filled(budget, words, 0u64).map_err(alloc)?,
        blocks,
        grid_first,
        report: Report {
            commit_seq: sb.commit_seq,
            ..Report::default()
        },
        sink,
        alive,
        stopped: false,
        quiet: false,
    };
    // The superblocks and the log are the prefix's.
    for b in 0..grid_first {
        if let Some(w) = usize::try_from(b / 64)
            .ok()
            .and_then(|w| cx.reach.get_mut(w))
        {
            *w |= 1 << (b % 64);
        }
    }
    cx.report.reached = grid_first;
    let mut walker = Walker::new(budget)?;
    let mut spare = BudgetVec::filled(budget, READER_BUFS, [0u8; BLOCK]).map_err(alloc)?;
    let mut value = BudgetVec::filled(budget, INLINE_MAX, 0u8).map_err(alloc)?;
    let mut entries: BudgetVec<(u32, TreeInfo)> =
        td_alloc::BudgetVec::with_capacity(budget, MAX_TREES as usize).map_err(alloc)?;
    // The directory: each entry kept for its tree's walk.
    let dir_root = match spare.get_mut(0) {
        Some(b) => root_of(storage, sb.directory_root, b),
        None => Err("no buffer"),
    };
    let dir_root = match dir_root {
        Ok(r) => r,
        Err(what) => {
            cx.found(Finding::Page {
                tree: DIRECTORY,
                address: sb.directory_root.address,
                what,
            });
            Root::EMPTY
        }
    };
    let mut dir_full = false;
    let walked = walker.walk(&mut cx, DIRECTORY, dir_root, &mut |cx, k, v| {
        let tree = match <[u8; 4]>::try_from(k) {
            Ok(b) => u32::from_be_bytes(b),
            Err(_) => {
                cx.found(Finding::Directory {
                    tree: u32::MAX,
                    what: "a key of another length",
                });
                return;
            }
        };
        let info = match TreeInfo::decode(v) {
            Ok(i) => i,
            Err(_) => {
                cx.found(Finding::Directory {
                    tree,
                    what: "an entry that does not decode",
                });
                return;
            }
        };
        if tree == DIRECTORY || (RECEIPT_EXPIRY < tree && tree < FIRST_USER_TREE) {
            cx.found(Finding::Directory {
                tree,
                what: "a reserved tree",
            });
            return;
        }
        if entries.push_within_capacity((tree, info)).is_err() {
            dir_full = true;
        }
    });
    if dir_full {
        cx.found(Finding::Directory {
            tree: DIRECTORY,
            what: "more trees than a store holds",
        });
    }
    cx.report.pages += walked.pages;
    cx.note(Note::Tree {
        tree: DIRECTORY,
        kind: 0,
        rows: walked.rows,
        pages: walked.pages,
        bytes: walked.bytes,
    });
    // Every tree, the blobs tree's extents and chunks checked as its
    // manifest rows go by.
    let mut blob: Option<BlobState> = None;
    for &(tree, info) in entries.iter() {
        if tree == BLOBS {
            let Some(chunk_buf) = spare.get_mut(1) else {
                return Err(Error::Alloc);
            };
            let walked = walker.walk(&mut cx, tree, info.root, &mut |cx, k, v| {
                blob_row(cx, &mut blob, chunk_buf, k, v)
            });
            if let Some(b) = blob.take() {
                blob_end(&mut cx, &b);
            }
            counts(&mut cx, tree, &info, &walked);
            continue;
        }
        let walked = walker.walk(&mut cx, tree, info.root, &mut |_, _, _| {});
        counts(&mut cx, tree, &info, &walked);
    }
    cx.report.trees = entries.len() as u64;
    receipts(&mut cx, &mut walker, &entries, &mut spare, &mut value);
    free_set(&mut cx, sb, layout, &mut spare);
    if cx.stopped {
        return Err(Error::Invalid("verify stopped"));
    }
    Ok(cx.report)
}

/// The log past a checkpoint, judged as an open judges it (DESIGN.md
/// §7, §17).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Log {
    /// `entries` entries recovery would replay, none when the log is
    /// empty past the checkpoint, and whether a torn entry, which
    /// recovery drops, ends them.
    Ends { entries: u64, torn: bool },
    /// Damage that fails an open, as its finding.
    Damaged(Finding),
}

/// Recovery's pass one over `sb`'s log, reading only (DESIGN.md §7):
/// every entry that verifies and chains, each payload validated, and
/// the probe for a damaged entry before the end, in a largest entry's
/// buffer from `budget`. The one check recovery makes that this does
/// not is that the extents an entry links are free, which needs the
/// checkpoint's free set loaded. Only a refused budget, or a superblock
/// that names no ring, is an error.
pub fn log(storage: &dyn Storage, sb: &Superblock, budget: &Budget) -> Result<Log, Error> {
    let ring = Ring::new(sb.log_first, sb.log_blocks)?;
    let mut buf = BudgetVec::filled(budget, MAX_ENTRY, 0u8).map_err(alloc)?;
    match crate::engine::scan_log(storage, ring, sb, &mut buf, &mut |_, _| Ok(())) {
        Ok(s) => Ok(Log::Ends {
            entries: s.entries,
            torn: s.torn,
        }),
        Err(Error::Alloc) => Err(Error::Alloc),
        Err(e) => Ok(Log::Damaged(Finding::Log {
            what: match e {
                Error::Corrupt(c) => c.what,
                Error::Io(_) => "unreadable",
                Error::LogChanged => "changed while read",
                _ => "an entry that does not decode",
            },
        })),
    }
}

/// One superblock copy as read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SbCopy {
    Unreadable,
    /// Never written: no magic, all zero.
    Blank,
    /// Neither blank nor a valid copy for its slot.
    Bad,
    Good(Superblock),
}

fn copy_at(storage: &dyn Storage, slot: u32, buf: &mut [u8; superblock::LEN]) -> SbCopy {
    if storage.read_at(buf, u64::from(slot) * BLOCK64).is_err() {
        return SbCopy::Unreadable;
    }
    match Superblock::decode(buf, slot) {
        Ok(Some(sb)) => SbCopy::Good(sb),
        _ if buf.iter().all(|&b| b == 0) => SbCopy::Blank,
        _ => SbCopy::Bad,
    }
}

fn copy_what(c: SbCopy) -> &'static str {
    match c {
        SbCopy::Unreadable => "unreadable",
        SbCopy::Blank => "missing",
        SbCopy::Bad => "a copy that does not verify",
        SbCopy::Good(_) => "a copy of another checkpoint",
    }
}

/// Each superblock copy that is not what it should be, as a finding to
/// `found` (DESIGN.md §17): lost redundancy an open repairs only in the
/// current pair, if at all. The current pair's copies must both be
/// `sb`; the other pair's both the checkpoint before it, or both blank
/// where no checkpoint has used that pair yet. Reads only.
pub fn superblock_copies(storage: &dyn Storage, sb: &Superblock, found: &mut dyn FnMut(Finding)) {
    let mut buf = [0u8; superblock::LEN];
    for slot in superblock::pair_slots(sb.sequence) {
        let c = copy_at(storage, slot, &mut buf);
        if c != SbCopy::Good(*sb) {
            found(Finding::Superblock {
                block: u64::from(slot),
                what: copy_what(c),
            });
        }
    }
    let older = superblock::pair_slots(sb.sequence.wrapping_add(1));
    let copies = older.map(|slot| (slot, copy_at(storage, slot, &mut buf)));
    if copies.iter().all(|&(_, c)| c == SbCopy::Blank) {
        return;
    }
    let before = copies.iter().find_map(|&(_, c)| match c {
        SbCopy::Good(o)
            if o.sequence.wrapping_add(1) == sb.sequence && o.store_id == sb.store_id =>
        {
            Some(o)
        }
        _ => None,
    });
    for (slot, c) in copies {
        if before.is_none_or(|o| c != SbCopy::Good(o)) {
            found(Finding::Superblock {
                block: u64::from(slot),
                what: copy_what(c),
            });
        }
    }
}

/// A walked tree's figures against its directory entry.
fn counts(cx: &mut Ctx<'_>, tree: u32, info: &TreeInfo, w: &Walked) {
    cx.report.pages += w.pages;
    cx.report.rows += w.rows;
    cx.note(Note::Tree {
        tree,
        kind: info.kind,
        rows: w.rows,
        pages: w.pages,
        bytes: w.bytes,
    });
    for (what, stored, found) in [
        ("rows", info.rows, w.rows),
        ("pages", info.pages, w.pages),
        ("bytes", info.bytes, w.bytes),
        ("overflow pages", info.overflow, w.overflow),
    ] {
        if stored != found {
            cx.found(Finding::Count {
                tree,
                what,
                stored,
                found,
            });
        }
    }
}

fn blob_found(cx: &mut Ctx<'_>, b: &mut BlobState, chunk: u64, what: &'static str) {
    if b.ok {
        cx.found(Finding::Blob {
            id: b.id,
            chunk,
            what,
        });
    }
    b.ok = false;
}

/// A blob's end: every part and chunk seen.
fn blob_end(cx: &mut Ctx<'_>, b: &BlobState) {
    let mut b = BlobState { ..*b };
    if usize::from(b.part) != b.head.parts() || b.chunk != blob::chunks(b.head.length) {
        let c = b.chunk;
        blob_found(cx, &mut b, c, "a manifest missing parts");
    }
}

/// Hash chunk `c` of `b` from its extents and compare it with `want`.
fn blob_chunk(cx: &mut Ctx<'_>, b: &mut BlobState, block: &mut Block, c: u64, want: &[u8]) {
    let length = b.head.length;
    let (lo, hi) = (c * CHUNK, ((c + 1) * CHUNK).min(length));
    if !cx.live() {
        return;
    }
    let mut h = Sha256::new();
    let mut at = lo;
    while at < hi {
        let take = (hi - at).min(BLOCK64 - at % BLOCK64);
        let Some(device) = blob::locate(b.head.runs(), at) else {
            return blob_found(cx, b, c, "a chunk past its extents");
        };
        let Some(buf) = usize::try_from(take).ok().and_then(|t| block.get_mut(..t)) else {
            return blob_found(cx, b, c, "a chunk past its extents");
        };
        if cx.storage.read_at(buf, device.0).is_err() {
            return blob_found(cx, b, c, "an unreadable chunk");
        }
        h.update(buf);
        at += take;
    }
    if h.finalize().get(..16) != Some(want) {
        blob_found(cx, b, c, "a chunk that does not hash to its manifest");
    }
}

/// One manifest row of the blobs tree.
fn blob_row(cx: &mut Ctx<'_>, cur: &mut Option<BlobState>, block: &mut Block, k: &[u8], v: &[u8]) {
    let (Some(id), Some(&part)) = (k.get(..32), k.get(32)) else {
        cx.found(Finding::Blob {
            id: [0; 32],
            chunk: 0,
            what: "a manifest key of another length",
        });
        return;
    };
    let mut idb = [0u8; 32];
    idb.copy_from_slice(id);
    if k.len() != KEY_LEN {
        cx.found(Finding::Blob {
            id: idb,
            chunk: 0,
            what: "a manifest key of another length",
        });
        return;
    }
    if cur.as_ref().is_some_and(|b| b.id != idb) {
        if let Some(b) = cur.take() {
            blob_end(cx, &b);
        }
    }
    if part == 0 {
        let head = match BlobHead::decode(v) {
            Ok(h) => h,
            Err(_) => {
                cx.found(Finding::Blob {
                    id: idb,
                    chunk: 0,
                    what: "a manifest that does not decode",
                });
                *cur = None;
                return;
            }
        };
        let mut b = BlobState {
            id: idb,
            head,
            part: 1,
            chunk: 0,
            ok: true,
        };
        cx.report.blobs += 1;
        cx.report.blob_bytes += head.length;
        if head.refs == 0 {
            blob_found(cx, &mut b, 0, "a blob no reference holds");
        }
        let mut covered = 0u64;
        for r in head.runs() {
            if r.blocks == 0 {
                blob_found(cx, &mut b, 0, "an empty extent");
            }
            for a in r.start..r.start.saturating_add(u64::from(r.blocks)) {
                if !cx.mark(BLOBS, a) {
                    b.ok = false;
                    break;
                }
            }
            covered += u64::from(r.blocks);
        }
        if covered != blob::blocks_for(head.length) || head.n > MAX_RUNS {
            blob_found(cx, &mut b, 0, "extents that do not cover its length");
        }
        let n = head.n;
        let inline = usize::try_from(blob::chunks(head.length))
            .unwrap_or(usize::MAX)
            .min(blob::head_hashes(n));
        for c in 0..inline {
            let (_, at) = blob::hash_at(c, n);
            if let Some(want) = v.get(at..at + 16) {
                if b.ok {
                    blob_chunk(cx, &mut b, block, c as u64, want);
                }
            }
            b.chunk = c as u64 + 1;
        }
        *cur = Some(b);
        return;
    }
    let Some(b) = cur.as_mut().filter(|b| b.id == idb) else {
        cx.found(Finding::Blob {
            id: idb,
            chunk: 0,
            what: "a manifest part without its head",
        });
        return;
    };
    if part != b.part || v.is_empty() || !v.len().is_multiple_of(16) {
        let c = b.chunk;
        return blob_found(cx, b, c, "a manifest part out of place");
    }
    b.part = b.part.saturating_add(1);
    for want in v.chunks(16) {
        let c = b.chunk;
        if c >= blob::chunks(b.head.length) {
            return blob_found(cx, b, c, "a hash past the blob");
        }
        if b.ok {
            blob_chunk(cx, b, block, c, want);
        }
        b.chunk += 1;
    }
}

/// Receipts against the expiry tree, both ways. The trees' pages were
/// checked by the pass over every tree; this one reads them again,
/// quietly, for their pairs.
fn receipts(
    cx: &mut Ctx<'_>,
    walker: &mut Walker,
    entries: &[(u32, TreeInfo)],
    spare: &mut [Block],
    value: &mut [u8],
) {
    let root = |t: u32| entries.iter().find(|(x, _)| *x == t).map(|(_, i)| i.root);
    let (rr, er) = (root(RECEIPTS), root(RECEIPT_EXPIRY));
    let Some(block) = spare.get_mut(0) else {
        return;
    };
    cx.quiet = true;
    // Each head's parts follow it, and its expiry entry exists.
    if let Some(rr) = rr {
        // The receipt whose parts are expected: role, op, next, last.
        let mut expect: Option<(u16, [u8; 16], u8, u8)> = None;
        let mut heads = 0u64;
        walker.walk(cx, RECEIPTS, rr, &mut |cx, k, v| {
            let note = |cx: &mut Ctx<'_>, role: u16, op_id: [u8; 16], what: &'static str| {
                cx.found(Finding::Receipt { role, op_id, what });
            };
            let Ok((role, op, part)) = receipt::parse_key(k) else {
                note(cx, 0, [0; 16], "a key of another shape");
                return;
            };
            if role == 0 {
                if receipt::decode_horizon(v).is_err() || op != [0; 16] || part != 0 {
                    note(cx, 0, op, "a horizon that does not decode");
                }
                return;
            }
            if let Some((r, o, next, last)) = expect {
                if (r, o) == (role, op) && part == next && part <= last {
                    expect = Some((r, o, next.saturating_add(1), last));
                    return;
                }
                if next <= last {
                    note(cx, r, o, "a receipt missing a part");
                }
                expect = None;
            }
            if part != 0 {
                note(cx, role, op, "a part without its receipt");
                return;
            }
            let Ok(h) = ReceiptHead::decode(v) else {
                note(cx, role, op, "a receipt that does not decode");
                return;
            };
            heads += 1;
            let parts = u8::try_from(h.parts()).unwrap_or(u8::MAX);
            expect = Some((role, op, 1, parts));
            if !cx.live() {
                return;
            }
            let key = receipt::expiry_key(h.expires_ms, role, &op);
            let found = er.and_then(|er| get(cx.storage, RECEIPT_EXPIRY, er, &key, block, value));
            if found != Some(0) {
                note(cx, role, op, "a receipt without its expiry entry");
            }
        });
        if let Some((r, o, next, last)) = expect {
            if next <= last {
                cx.found(Finding::Receipt {
                    role: r,
                    op_id: o,
                    what: "a receipt missing a part",
                });
            }
        }
        cx.report.receipts = heads;
    }
    // Each expiry entry names a receipt of that expiry.
    if let Some(er) = er {
        let mut head = [0u8; receipt::HEAD_MAX];
        walker.walk(cx, RECEIPT_EXPIRY, er, &mut |cx, k, v| {
            let Ok((expires, role, op)) = receipt::parse_expiry_key(k) else {
                cx.found(Finding::Receipt {
                    role: 0,
                    op_id: [0; 16],
                    what: "an expiry key of another shape",
                });
                return;
            };
            if !cx.live() {
                return;
            }
            let key = receipt::key(role, &op, 0);
            let got = rr.and_then(|rr| get(cx.storage, RECEIPTS, rr, &key, block, &mut head));
            let ok = v.is_empty()
                && got
                    .and_then(|n| head.get(..n))
                    .and_then(|h| ReceiptHead::decode(h).ok())
                    .is_some_and(|h| h.expires_ms == expires);
            if !ok {
                cx.found(Finding::Receipt {
                    role,
                    op_id: op,
                    what: "an expiry entry without its receipt",
                });
            }
        });
    }
    cx.quiet = false;
}

/// What a finding says of a free-set page that did not read.
fn unread(e: Error, otherwise: &'static str) -> &'static str {
    match e {
        Error::Corrupt(c) => c.what,
        _ => otherwise,
    }
}

/// The checkpoint's free set against what was reached, read through
/// the free set's own reader. Its root, index pages and bitmap pages
/// are reached first, then every bit is compared.
fn free_set(cx: &mut Ctx<'_>, sb: &Superblock, layout: Layout, bufs: &mut [Block]) {
    let root = sb.free_set_root;
    let mut reader = match Reader::open(cx.storage, layout, root, cx.blocks, bufs) {
        Ok(r) => r,
        Err(e) => {
            cx.found(Finding::FreeSet {
                address: root.address,
                what: unread(e, "a root that does not read"),
            });
            return;
        }
    };
    cx.mark(u32::MAX, root.address);
    for i in 0..reader.index_pages() {
        if !cx.live() {
            return;
        }
        let Ok(ptr) = reader.index_pointer(bufs, i) else {
            continue;
        };
        cx.mark(u32::MAX, ptr.address);
        if let Err(e) = reader.read_index(cx.storage, bufs, i) {
            cx.found(Finding::FreeSet {
                address: ptr.address,
                what: unread(e, "an index page that does not read"),
            });
            continue;
        }
        for p in reader.index_range(i) {
            if let Ok(ptr) = reader.page_pointer(cx.storage, bufs, p) {
                cx.mark(u32::MAX, ptr.address);
            }
        }
    }
    let words = reader.words();
    let mut used = 0u64;
    for i in 0..reader.index_pages() {
        // An index page that did not read was found above.
        if reader.read_index(cx.storage, bufs, i).is_err() {
            continue;
        }
        for p in reader.index_range(i) {
            if !cx.live() {
                return;
            }
            let ptr = match reader.read_page(cx.storage, bufs, p) {
                Ok(ptr) => ptr,
                Err(e) => {
                    let address = reader
                        .page_pointer(cx.storage, bufs, p)
                        .map_or(0, |ptr| ptr.address);
                    cx.found(Finding::FreeSet {
                        address,
                        what: unread(e, "a bitmap page that does not read"),
                    });
                    continue;
                }
            };
            if !reader.page_clean(bufs) {
                cx.found(Finding::FreeSet {
                    address: ptr.address,
                    what: "a bitmap page marking past the store's end",
                });
            }
            let first = reader.first_block(p);
            for w in 0..words {
                let word = reader.word(bufs, w);
                for bit in 0..64u64 {
                    let b = first + 64 * w as u64 + bit;
                    if b >= cx.blocks {
                        break;
                    }
                    let live = word & (1 << bit) != 0;
                    used += u64::from(live);
                    if live != cx.reached(b) {
                        cx.found(Finding::Free { address: b, live });
                    }
                }
            }
        }
    }
    if used != sb.blocks_used {
        cx.found(Finding::Count {
            tree: u32::MAX,
            what: "blocks used",
            stored: sb.blocks_used,
            found: used,
        });
    }
}
