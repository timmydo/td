//! Copy-on-write B+trees over the page cache and the free set
//! (DESIGN.md §8).
//!
//! Readers follow sealed pointers from a snapshot root through the
//! cache, copying what they need out of a frame before any caller code
//! runs. One writer changes trees in groups: a page it creates in the
//! current group is unsealed, pinned in the cache, named by a pointer
//! with a zero checksum, and rebuilt in place by later changes in the
//! group; a sealed page it changes is copied to a new block and the old
//! one released after the group's commit. `seal_group` seals a tree's
//! pages bottom-up, after which its root names a fully checksummed
//! tree. A group that fails is undone with `discard_group`.

use crate::cache::{Cache, Reads};
use crate::checksum::H128;
use crate::error::{Error, BUSY_GROUP_ALLOCS, BUSY_RELEASES};
use crate::freeset::{FreeSet, ReleaseMark};
use crate::io::Storage;
use crate::key::KEY_MAX;
use crate::layout::{Block, Header, Kind, Pointer, BLOCK};
use crate::page::{
    self, overflow_head, overflow_pages, Body, Built, Cell, Entry, Key, Node, Overflow, Seq, Shape,
    INLINE_MAX, MERGE_MAX, OVERFLOW_PAGE, OVERFLOW_PAGES, VALUE_MAX,
};

pub use td_db_types::MAX_HEIGHT;
/// The most blocks, and pinned frames, one `put` or `delete` takes for
/// its path: two per level and a new root. A put takes one more for
/// each overflow page of its value ([`overflow_pages`]).
pub const OP_BLOCKS: u64 = 2 * MAX_HEIGHT as u64 + 1;
/// The most release runs one `put` or `delete` queues: two per level
/// and a collapse of the rest, and the overflow pages of the value it
/// replaces or deletes.
pub const OP_RELEASES: usize = 3 * MAX_HEIGHT + OVERFLOW_PAGES;
/// The most blocks one put of a value takes, its overflow pages
/// included.
pub const PUT_BLOCKS: u64 = OP_BLOCKS + OVERFLOW_PAGES as u64;

/// A value longer than the buffer it is read into.
pub const VALUE_BUFFER: Error = Error::Invalid("a value past its buffer");
/// A value in overflow pages, read with no buffer for it.
const NO_BUFFER: Error = Error::Invalid("an overflow value without a buffer");

/// The blocks a put of `vlen` bytes under a key of `klen` takes.
pub fn put_blocks(klen: usize, vlen: usize) -> u64 {
    OP_BLOCKS + overflow_pages(klen, vlen) as u64
}

/// A tree's root and height, as the directory records them; height 0
/// is the empty tree, whose pointer is null.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Root {
    pub ptr: Pointer,
    pub height: u8,
}

impl Root {
    pub const EMPTY: Root = Root {
        ptr: Pointer::NULL,
        height: 0,
    };

    pub fn is_empty(&self) -> bool {
        self.height == 0
    }

    fn check(&self) -> Result<usize, Error> {
        let h = usize::from(self.height);
        if (h == 0) != self.ptr.is_null() || h > MAX_HEIGHT {
            return Err(Error::Invalid("tree root"));
        }
        Ok(h)
    }
}

/// A writer page of the current group.
fn unsealed(ptr: Pointer) -> bool {
    !ptr.is_null() && ptr.checksum == H128::ZERO
}

fn kind_at(level: usize) -> Kind {
    if level == 0 {
        Kind::Leaf
    } else {
        Kind::Internal
    }
}

fn expect(node: &Node<'_>, level: usize) -> Result<(), Error> {
    if usize::from(node.level()) != level || node.kind() != kind_at(level) {
        return Err(Error::corrupt("tree level", node.address()));
    }
    Ok(())
}

/// Run `f` on the node `ptr` names at `level`, under the frame's lock;
/// `f` is this module's own code. Only the writer may follow unsealed
/// pointers.
fn visit<S: Storage, R>(
    cache: &Cache<S>,
    ptr: Pointer,
    level: usize,
    writer: bool,
    f: impl FnOnce(Node<'_>) -> Result<R, Error>,
) -> Result<R, Error> {
    visit_within(cache, ptr, level, writer, None, f)
}

/// [`visit`], a cache miss taking one of `reads`.
fn visit_within<S: Storage, R>(
    cache: &Cache<S>,
    ptr: Pointer,
    level: usize,
    writer: bool,
    reads: Option<&Reads>,
    f: impl FnOnce(Node<'_>) -> Result<R, Error>,
) -> Result<R, Error> {
    let run = |b: &Block| {
        let node = Node::decode(b)?;
        expect(&node, level)?;
        f(node)
    };
    if writer && unsealed(ptr) {
        cache.read_unsealed_within(ptr.address, reads, run)?
    } else {
        cache.read_within(ptr, kind_at(level), reads, run)?
    }
}

/// Copy the node `ptr` names at `level` into `dst`.
fn fetch<S: Storage>(
    cache: &Cache<S>,
    ptr: Pointer,
    level: usize,
    writer: bool,
    dst: &mut Block,
) -> Result<(), Error> {
    fetch_within(cache, ptr, level, writer, None, dst)
}

/// [`fetch`], a cache miss taking one of `reads`.
fn fetch_within<S: Storage>(
    cache: &Cache<S>,
    ptr: Pointer,
    level: usize,
    writer: bool,
    reads: Option<&Reads>,
    dst: &mut Block,
) -> Result<(), Error> {
    if writer && unsealed(ptr) {
        cache.read_unsealed_within(ptr.address, reads, |b| *dst = *b)?;
    } else {
        cache.read_within(ptr, kind_at(level), reads, |b| *dst = *b)?;
    }
    expect(&Node::decode(dst)?, level)
}

/// The leaf `key` would lie in.
fn leaf_for<S: Storage>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    writer: bool,
    reads: Option<&Reads>,
) -> Result<Option<Pointer>, Error> {
    let h = root.check()?;
    if h == 0 {
        return Ok(None);
    }
    let mut ptr = root.ptr;
    for level in (1..h).rev() {
        ptr = visit_within(cache, ptr, level, writer, reads, |n| {
            n.child(n.child_for(key)?)
        })?;
    }
    Ok(Some(ptr))
}

/// Copy the overflow page `ptr` names, which must hold `want` bytes,
/// to the front of `out`.
fn read_page<S: Storage>(
    cache: &Cache<S>,
    ptr: Pointer,
    want: usize,
    writer: bool,
    reads: Option<&Reads>,
    out: &mut [u8],
) -> Result<(), Error> {
    let copy = |b: &Block| {
        let bytes = page::overflow_bytes(b)?;
        if bytes.len() != want {
            return Err(Error::corrupt("overflow page length", ptr.address));
        }
        out.get_mut(..want)
            .ok_or(VALUE_BUFFER)?
            .copy_from_slice(bytes);
        Ok(())
    };
    if writer && unsealed(ptr) {
        cache.read_unsealed_within(ptr.address, reads, copy)?
    } else {
        cache.read_within(ptr, Kind::Overflow, reads, copy)?
    }
}

/// Copy the overflow pages `ptrs` of a value of `total` bytes into
/// `out`, after the `head` bytes already there; each page read is
/// taken from `pages` when given. Only the writer follows unsealed
/// pointers.
#[allow(clippy::too_many_arguments)]
fn read_rest<S: Storage>(
    cache: &Cache<S>,
    ptrs: &[Pointer],
    total: usize,
    head: usize,
    writer: bool,
    reads: Option<&Reads>,
    out: &mut [u8],
    mut pages: Option<&mut u64>,
) -> Result<(), Error> {
    let mut at = head;
    for &ptr in ptrs {
        let want = total.saturating_sub(at).min(OVERFLOW_PAGE);
        if let Some(p) = pages.as_deref_mut() {
            *p = p.saturating_sub(1);
        }
        read_page(
            cache,
            ptr,
            want,
            writer,
            reads,
            out.get_mut(at..).ok_or(VALUE_BUFFER)?,
        )?;
        at += want;
    }
    if at != total {
        return Err(Error::Invalid("overflow pages"));
    }
    Ok(())
}

/// The pointers of `o`'s pages, copied out of their leaf.
fn page_ptrs(o: &Overflow<'_>, address: u64) -> Result<[Pointer; OVERFLOW_PAGES], Error> {
    if o.pages() > OVERFLOW_PAGES {
        return Err(Error::corrupt("overflow pointer", address));
    }
    let mut ptrs = [Pointer::NULL; OVERFLOW_PAGES];
    for (i, p) in ptrs.iter_mut().enumerate().take(o.pages()) {
        *p = o
            .page(i)
            .ok_or(Error::corrupt("overflow pointer", address))?;
    }
    Ok(ptrs)
}

/// Copy the value of `key` into `out`, its overflow pages read after
/// the leaf's lock is let go: its length, `None` if absent. Unless
/// `buffered`, a value in overflow pages is refused [`NO_BUFFER`],
/// whatever its length.
fn read_value<S: Storage>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    writer: bool,
    buffered: bool,
    reads: Option<&Reads>,
    out: &mut [u8],
) -> Result<Option<usize>, Error> {
    let Some(ptr) = leaf_for(cache, root, key, writer, reads)? else {
        return Ok(None);
    };
    let found = visit_within(cache, ptr, 0, writer, reads, |n| {
        let (i, exact) = n.lower_bound(key)?;
        if !exact {
            return Ok(None);
        }
        let (copied, o) = match n.entry(i)? {
            Entry::Inline(v) => (v, None),
            Entry::Overflow(_) if !buffered => return Err(NO_BUFFER),
            Entry::Overflow(o) => {
                if o.total() > out.len() {
                    return Err(VALUE_BUFFER);
                }
                (
                    o.head(),
                    Some((o.total(), page_ptrs(&o, n.address())?, o.pages())),
                )
            }
        };
        out.get_mut(..copied.len())
            .ok_or(VALUE_BUFFER)?
            .copy_from_slice(copied);
        Ok(Some((copied.len(), o)))
    })?;
    match found {
        None => Ok(None),
        Some((n, None)) => Ok(Some(n)),
        Some((head, Some((total, ptrs, pages)))) => {
            let ptrs = ptrs.get(..pages).unwrap_or_default();
            read_rest(cache, ptrs, total, head, writer, reads, out, None)?;
            Ok(Some(total))
        }
    }
}

/// The length of `key`'s value, its overflow pages unread; `None` if
/// absent.
fn read_len<S: Storage>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    writer: bool,
    reads: Option<&Reads>,
) -> Result<Option<usize>, Error> {
    let Some(ptr) = leaf_for(cache, root, key, writer, reads)? else {
        return Ok(None);
    };
    visit_within(cache, ptr, 0, writer, reads, |n| {
        let (i, exact) = n.lower_bound(key)?;
        if !exact {
            return Ok(None);
        }
        Ok(Some(n.entry(i)?.len()))
    })
}

/// [`read_value`] into a buffer of the inline limit, then `f`, run
/// with no lock held. A value in overflow pages is [`NO_BUFFER`]: read
/// it with [`get_into`].
fn lookup<S: Storage, R>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    writer: bool,
    reads: Option<&Reads>,
    f: impl FnOnce(&[u8]) -> R,
) -> Result<Option<R>, Error> {
    let mut value = [0u8; INLINE_MAX];
    let len = read_value(cache, root, key, writer, false, reads, &mut value)?;
    Ok(len.map(|n| f(value.get(..n).unwrap_or_default())))
}

/// Look `key` up in a sealed tree and run `f` on its value, whose cell
/// must hold it inline, key plus value at most [`INLINE_MAX`] bytes;
/// [`get_into`] reads any.
pub fn get<S: Storage, R>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    f: impl FnOnce(&[u8]) -> R,
) -> Result<Option<R>, Error> {
    lookup(cache, root, key, false, None, f)
}

/// [`get`], each cache miss taking one of `reads`.
pub fn get_within<S: Storage, R>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    reads: Option<&Reads>,
    f: impl FnOnce(&[u8]) -> R,
) -> Result<Option<R>, Error> {
    lookup(cache, root, key, false, reads, f)
}

/// Copy the value of `key` in a sealed tree into `out`, its overflow
/// pages included, each cache miss taking one of `reads`: its length,
/// `None` if absent. A value longer than `out` is `Invalid`; one of
/// [`VALUE_MAX`] fits any value.
pub fn get_into<S: Storage>(
    cache: &Cache<S>,
    root: Root,
    key: &[u8],
    reads: Option<&Reads>,
    out: &mut [u8],
) -> Result<Option<usize>, Error> {
    read_value(cache, root, key, false, true, reads, out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Reverse,
}

/// Where a scan begins: at the first row in its direction, or at a key.
/// Forward from `Included(k)` starts at the first key at or above `k`;
/// reverse from it at the last key at or below `k`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start<'a> {
    Edge,
    Included(&'a [u8]),
    Excluded(&'a [u8]),
}

/// What one call of [`Cursor::next`] may spend. `pages` counts pages
/// read: a seek or leaf transition reads up to the tree's height at
/// once, so it may be overrun by height - 1. Rows of a leaf already
/// read cost no pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub rows: u64,
    pub pages: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// No rows remain.
    Done,
    /// The budget ran out; call again to continue.
    Paused,
    /// The callback asked to stop after its row; call again to continue.
    Stopped,
}

#[derive(Clone, Copy, Debug, Default)]
struct Level {
    ptr: Pointer,
    idx: usize,
    count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Seek,
    Ready,
    Advance,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    Edge,
    Included,
    Excluded,
}

/// An index not yet resolved: the last cell of its node.
const LAST: usize = usize::MAX;

/// A resumable range scan over a sealed tree: the path of internal
/// (page, index, count) entries, at most [`MAX_HEIGHT`] - 1, and a copy
/// of the current leaf, so callbacks run with no lock held. It has no
/// sibling links and is valid for as long as its snapshot is. A call
/// that fails changes no position: the next call retries the same step.
/// A [`Cursor::writer`] scans the writer's tree, its group's unsealed
/// pages included, valid while the writer changes nothing.
pub struct Cursor {
    root: Root,
    dir: Direction,
    writer: bool,
    levels: [Level; MAX_HEIGHT],
    phase: Phase,
    bound: Bound,
    /// The start key until the seek, then each row's key.
    key: [u8; KEY_MAX],
    key_len: usize,
    leaf: Block,
    /// The next row of `leaf`.
    pos: usize,
}

impl Cursor {
    pub fn new(root: Root, dir: Direction, start: Start<'_>) -> Result<Self, Error> {
        root.check()?;
        let (bound, bytes) = match start {
            Start::Edge => (Bound::Edge, &[][..]),
            Start::Included(k) => (Bound::Included, k),
            Start::Excluded(k) => (Bound::Excluded, k),
        };
        let mut key = [0u8; KEY_MAX];
        key.get_mut(..bytes.len())
            .ok_or(Error::Invalid("start key too long"))?
            .copy_from_slice(bytes);
        Ok(Self {
            root,
            dir,
            writer: false,
            levels: [Level::default(); MAX_HEIGHT],
            phase: Phase::Seek,
            bound,
            key,
            key_len: bytes.len(),
            leaf: [0; BLOCK],
            pos: 0,
        })
    }

    /// A scan of the writer's tree `root`, which may hold unsealed
    /// pages of its group.
    pub fn writer(root: Root, dir: Direction, start: Start<'_>) -> Result<Self, Error> {
        Ok(Self {
            writer: true,
            ..Self::new(root, dir, start)?
        })
    }

    /// Call `f(key, value)` for each following row until the budget is
    /// spent, `f` returns false, or the rows end. A value in overflow
    /// pages is `Invalid` here: read it with
    /// [`next_into`](Self::next_into).
    pub fn next<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        self.next_within(cache, budget, None, f)
    }

    /// [`next`](Self::next), each cache miss taking one of `reads`.
    pub fn next_within<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        self.step(cache, budget, reads, None, f)
    }

    /// [`next_within`](Self::next_within), each value copied into
    /// `value` and handed to `f` from there, a value in overflow pages
    /// included. Reading one costs a page of the budget for each of its
    /// pages: it is read whole once begun, so it may overrun the budget
    /// by [`OVERFLOW_PAGES`] - 1. A value longer than `value` is
    /// `Invalid`; one of [`VALUE_MAX`] fits any value.
    pub fn next_into<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
        value: &mut [u8],
        f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        self.step(cache, budget, reads, Some(value), f)
    }

    fn step<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
        mut value: Option<&mut [u8]>,
        mut f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Step, Error> {
        loop {
            match self.phase {
                Phase::Done => return Ok(Step::Done),
                Phase::Ready => {
                    if budget.rows == 0 {
                        return Ok(Step::Paused);
                    }
                    match self.emit(cache, budget, reads, value.as_deref_mut(), &mut f)? {
                        Emitted::Leaf => {}
                        Emitted::Stopped => return Ok(Step::Stopped),
                        Emitted::Paused => return Ok(Step::Paused),
                    }
                }
                _ if budget.pages == 0 => return Ok(Step::Paused),
                Phase::Seek => self.seek(cache, budget, reads)?,
                Phase::Advance => self.advance(cache, budget, reads)?,
            }
        }
    }

    fn fwd(&self) -> bool {
        self.dir == Direction::Forward
    }

    /// Read the leaf `ptr` names into the cursor's copy; its count.
    fn load_leaf<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
        ptr: Pointer,
    ) -> Result<usize, Error> {
        budget.pages = budget.pages.saturating_sub(1);
        fetch_within(cache, ptr, 0, self.writer, reads, &mut self.leaf)?;
        Ok(Node::decode(&self.leaf)?.count())
    }

    fn seek<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
    ) -> Result<(), Error> {
        let h = usize::from(self.root.height);
        if h == 0 {
            self.phase = Phase::Done;
            return Ok(());
        }
        let fwd = self.fwd();
        let bound = self.bound;
        let mut levels = self.levels;
        let mut ptr = self.root.ptr;
        for (depth, slot) in levels.iter_mut().enumerate().take(h - 1) {
            let level = h - 1 - depth;
            budget.pages = budget.pages.saturating_sub(1);
            let start = self.key.get(..self.key_len).unwrap_or_default();
            let (idx, count, next) = visit_within(cache, ptr, level, self.writer, reads, |n| {
                let count = n.count();
                let idx = match bound {
                    Bound::Edge if fwd => 0,
                    Bound::Edge => count - 1,
                    Bound::Included | Bound::Excluded => n.child_for(start)?,
                };
                Ok((idx, count, n.child(idx)?))
            })?;
            *slot = Level { ptr, idx, count };
            ptr = next;
        }
        let count = self.load_leaf(cache, budget, reads, ptr)?;
        let node = Node::decode(&self.leaf)?;
        let start = self.key.get(..self.key_len).unwrap_or_default();
        // Before the first row wraps to `LAST`, past the end.
        let pos = match bound {
            Bound::Edge if fwd => 0,
            Bound::Edge => count - 1,
            Bound::Included => {
                let (i, exact) = node.lower_bound(start)?;
                if fwd || exact {
                    i
                } else {
                    i.wrapping_sub(1)
                }
            }
            Bound::Excluded => {
                let (i, exact) = node.lower_bound(start)?;
                if fwd {
                    i + usize::from(exact)
                } else {
                    i.wrapping_sub(1)
                }
            }
        };
        self.levels = levels;
        self.pos = pos;
        self.phase = if pos < count {
            Phase::Ready
        } else {
            Phase::Advance
        };
        Ok(())
    }

    /// Move to the next leaf in the scan's direction. The new path is
    /// built in a copy and taken only once every page was read.
    fn advance<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
    ) -> Result<(), Error> {
        let h = usize::from(self.root.height);
        let fwd = self.fwd();
        let mut levels = self.levels;
        let mut depth = h.saturating_sub(1);
        loop {
            let Some(d) = depth.checked_sub(1) else {
                self.phase = Phase::Done;
                return Ok(());
            };
            depth = d;
            let l = levels
                .get_mut(depth)
                .ok_or(Error::Invalid("cursor depth"))?;
            if fwd && l.idx + 1 < l.count {
                l.idx += 1;
                break;
            }
            if !fwd && l.idx > 0 {
                l.idx -= 1;
                break;
            }
        }
        let mut leaf = Pointer::NULL;
        for d in depth..h - 1 {
            let level = h - 1 - d;
            budget.pages = budget.pages.saturating_sub(1);
            let cur = levels.get(d).copied().unwrap_or_default();
            let (idx, count, child) =
                visit_within(cache, cur.ptr, level, self.writer, reads, |n| {
                    let count = n.count();
                    let idx = if cur.idx == LAST { count - 1 } else { cur.idx };
                    Ok((idx, count, n.child(idx)?))
                })?;
            if let Some(l) = levels.get_mut(d) {
                *l = Level {
                    ptr: cur.ptr,
                    idx,
                    count,
                };
            }
            match levels.get_mut(d + 1).filter(|_| d + 1 < h - 1) {
                Some(next) => {
                    *next = Level {
                        ptr: child,
                        idx: if fwd { 0 } else { LAST },
                        count: 0,
                    }
                }
                None => leaf = child,
            }
        }
        let count = self.load_leaf(cache, budget, reads, leaf)?;
        self.levels = levels;
        self.pos = if fwd { 0 } else { count - 1 };
        self.phase = Phase::Ready;
        Ok(())
    }

    /// Emit rows from the copied leaf, each value copied into `buf`
    /// when given, an overflow value's pages read; until the leaf, the
    /// rows or, before an overflow value, the pages are spent, or `f`
    /// asks to stop. A failure moves nothing.
    fn emit<S: Storage>(
        &mut self,
        cache: &Cache<S>,
        budget: &mut Budget,
        reads: Option<&Reads>,
        mut buf: Option<&mut [u8]>,
        f: &mut impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<Emitted, Error> {
        let fwd = self.fwd();
        let node = Node::decode(&self.leaf)?;
        let count = node.count();
        while budget.rows > 0 {
            let len = node.key_into(self.pos, &mut self.key)?;
            let value: &[u8] = match (node.entry(self.pos)?, buf.as_deref_mut()) {
                (Entry::Inline(v), None) => v,
                (Entry::Inline(v), Some(b)) => {
                    let dst = b.get_mut(..v.len()).ok_or(VALUE_BUFFER)?;
                    dst.copy_from_slice(v);
                    dst
                }
                (Entry::Overflow(_), None) => return Err(NO_BUFFER),
                (Entry::Overflow(o), Some(b)) => {
                    if budget.pages == 0 {
                        return Ok(Emitted::Paused);
                    }
                    let total = o.total();
                    if total > b.len() {
                        return Err(VALUE_BUFFER);
                    }
                    let head = o.head().len();
                    b.get_mut(..head)
                        .ok_or(VALUE_BUFFER)?
                        .copy_from_slice(o.head());
                    let ptrs = page_ptrs(&o, node.address())?;
                    let ptrs = ptrs.get(..o.pages()).unwrap_or_default();
                    let pages = Some(&mut budget.pages);
                    let writer = self.writer;
                    read_rest(cache, ptrs, total, head, writer, reads, b, pages)?;
                    b.get(..total).ok_or(VALUE_BUFFER)?
                }
            };
            budget.rows -= 1;
            let more = f(self.key.get(..len).unwrap_or_default(), value);
            let next = if fwd {
                Some(self.pos + 1).filter(|&i| i < count)
            } else {
                self.pos.checked_sub(1)
            };
            match next {
                Some(i) => self.pos = i,
                None => self.phase = Phase::Advance,
            }
            if !more {
                return Ok(Emitted::Stopped);
            }
            if next.is_none() {
                break;
            }
        }
        Ok(Emitted::Leaf)
    }
}

/// How [`Cursor::emit`] ended.
enum Emitted {
    /// The leaf, or the rows of the budget, are spent.
    Leaf,
    /// `f` asked to stop after its row.
    Stopped,
    /// An overflow value is next and the budget has no page for it.
    Paused,
}

/// What a rebuilt node asks of its parent.
#[derive(Clone, Copy, Debug)]
enum Change {
    /// Rebuilt in place under the same pointer: nothing above changes.
    Same,
    /// No cells remain: drop the child.
    Removed,
    One(Pointer),
    /// Split; the separator is in the level's separator buffer.
    Two {
        left: Pointer,
        right: Pointer,
        sep_len: usize,
    },
    /// Merged with a sibling: children `lo` and `lo + 1` become `ptr`.
    Merged {
        ptr: Pointer,
        lo: usize,
    },
}

fn writer_ptr(address: u64) -> Pointer {
    Pointer {
        address,
        checksum: H128::ZERO,
    }
}

/// The blocks and frames a write moves through.
struct Space<'a, S: Storage> {
    cache: &'a Cache<S>,
    free: &'a mut FreeSet,
    commit: u64,
    /// Fail the step this countdown reaches 1 at.
    #[cfg(test)]
    fault: &'a mut u64,
    /// Set once an overflow page is installed.
    #[cfg(test)]
    wrote_overflow: &'a mut bool,
}

impl<S: Storage> Space<'_, S> {
    /// A point a write can fail at: in tests, an injected fault.
    fn step(&mut self) -> Result<(), Error> {
        #[cfg(test)]
        if *self.fault > 0 {
            *self.fault -= 1;
            if *self.fault == 0 {
                use crate::io::{IoError, IoKind, IoOp};
                return Err(Error::Io(IoError::new(IoOp::Read, IoKind::Injected)));
            }
        }
        Ok(())
    }

    /// An address for a rebuilt `old`: its own while unsealed, else a
    /// new block, `old` being released after the current commit.
    fn place(&mut self, old: Pointer) -> Result<u64, Error> {
        if unsealed(old) {
            return Ok(old.address);
        }
        self.step()?;
        let address = self.free.alloc_low()?;
        if !old.is_null() {
            self.free.release(old.address, 1, self.commit, 0)?;
        }
        Ok(address)
    }

    fn new_block(&mut self) -> Result<u64, Error> {
        self.step()?;
        self.free.alloc_low()
    }

    /// Give up the overflow pages of a value: the group's own, unsealed,
    /// are freed at once and never written; sealed ones are released
    /// after the current commit, a run for each stretch of consecutive
    /// blocks.
    fn release_pages(&mut self, o: &Overflow<'_>) -> Result<(), Error> {
        let mut run: Option<(u64, u32)> = None;
        for i in 0..o.pages() {
            let ptr = o.page(i).ok_or(Error::Invalid("overflow pointer"))?;
            if unsealed(ptr) {
                self.retire(ptr)?;
                continue;
            }
            let a = ptr.address;
            run = match run {
                Some((start, n)) if start.checked_add(u64::from(n)) == Some(a) => {
                    Some((start, n + 1))
                }
                Some((start, n)) => {
                    self.step()?;
                    self.free.release(start, n, self.commit, 0)?;
                    Some((a, 1))
                }
                None => Some((a, 1)),
            };
        }
        if let Some((start, n)) = run {
            self.step()?;
            self.free.release(start, n, self.commit, 0)?;
        }
        Ok(())
    }

    /// The body of a cell holding `value` under a key of `klen` bytes
    /// of `tree`: the value itself when it fits inline, else its
    /// descriptor in `desc`, its overflow pages installed through
    /// `scratch`, unsealed and pinned like the group's other pages until
    /// their leaf seals ([`seal_page`]), so a discard drops them
    /// unwritten.
    fn body<'v>(
        &mut self,
        tree: u32,
        klen: usize,
        value: &'v [u8],
        scratch: &mut Block,
        desc: &'v mut [u8; INLINE_MAX],
    ) -> Result<Body<'v>, Error> {
        let pages = overflow_pages(klen, value.len());
        if pages == 0 {
            return Ok(Body::Value(value));
        }
        let rest = value
            .get(overflow_head(klen)..)
            .ok_or(Error::Invalid("overflow value"))?;
        let mut ptrs = [Pointer::NULL; OVERFLOW_PAGES];
        for (p, bytes) in ptrs.iter_mut().zip(rest.chunks(OVERFLOW_PAGE)) {
            let address = self.new_block()?;
            page::build_overflow(scratch, tree, self.commit, bytes)?;
            *p = self.install(address, scratch)?;
            #[cfg(test)]
            {
                *self.wrote_overflow = true;
            }
        }
        let ptrs = ptrs.get(..pages).ok_or(Error::Invalid("overflow value"))?;
        let n = page::encode_overflow(klen, value, ptrs, desc)?;
        Ok(Body::Overflow(desc.get(..n).unwrap_or_default()))
    }

    fn install(&mut self, address: u64, block: &mut Block) -> Result<Pointer, Error> {
        self.step()?;
        page::set_address(block, address);
        self.cache.install(address, block)?;
        Ok(writer_ptr(address))
    }

    /// Give up `old`: an unsealed page nothing else references is freed
    /// at once; a sealed one is released after the current commit.
    fn retire(&mut self, old: Pointer) -> Result<(), Error> {
        if old.is_null() {
            return Ok(());
        }
        self.step()?;
        if unsealed(old) {
            self.cache.discard(old.address)?;
            self.free.free_unreferenced(old.address, 1)
        } else {
            self.free.release(old.address, 1, self.commit, 0)
        }
    }
}

struct Cx<'a, S: Storage> {
    space: Space<'a, S>,
    tree: u32,
    /// Underfull nodes merge only when the operation deletes.
    merge: bool,
    sib: &'a mut Block,
}

/// Write `seq` as the replacement for the node `old` at `level`: in one
/// node, merged with a sibling under `parent` when underfull, or split.
fn emit<S: Storage>(
    cx: &mut Cx<'_, S>,
    out: &mut [Block],
    seq: &Seq<'_>,
    level: usize,
    old: Pointer,
    parent: Option<(Node<'_>, usize)>,
    sep: &mut [u8; KEY_MAX],
) -> Result<Change, Error> {
    if seq.is_empty() {
        cx.space.retire(old)?;
        return Ok(Change::Removed);
    }
    let shape = Shape {
        kind: kind_at(level),
        level: u8::try_from(level).map_err(|_| Error::Discard("tree height"))?,
        tree: cx.tree,
        birth_seq: cx.space.commit,
    };
    let [left, right, ..] = out else {
        return Err(Error::Invalid("writer scratch"));
    };
    match page::build_split(left, right, &shape, seq)? {
        Built::One(used) => {
            if cx.merge && used < page::UNDERFULL {
                if let Some((p, i)) = parent {
                    if let Some(c) = merge(cx, &shape, left, right, p, i, old)? {
                        return Ok(c);
                    }
                }
            }
            let address = cx.space.place(old)?;
            let ptr = cx.space.install(address, left)?;
            Ok(if ptr == old {
                Change::Same
            } else {
                Change::One(ptr)
            })
        }
        Built::Two { at } => {
            let first = seq.get(at)?.key;
            let prev = seq.get(at.checked_sub(1).ok_or(Error::Invalid("split"))?)?;
            let sep_len = if level == 0 {
                page::separator(&prev.key, &first, sep)?
            } else {
                first.copy_to(0, sep).ok_or(Error::Invalid("separator"))?
            };
            let la = cx.space.place(old)?;
            let ra = cx.space.new_block()?;
            let left = cx.space.install(la, left)?;
            let right = cx.space.install(ra, right)?;
            Ok(Change::Two {
                left,
                right,
                sep_len,
            })
        }
    }
}

/// Merge the underfull `child`, the new content of child `i` of
/// `parent`, with its right sibling, or its left if it is rightmost,
/// when the result is at most half full.
fn merge<S: Storage>(
    cx: &mut Cx<'_, S>,
    shape: &Shape,
    child: &Block,
    merged: &mut Block,
    parent: Node<'_>,
    i: usize,
    old: Pointer,
) -> Result<Option<Change>, Error> {
    let np = parent.count();
    if np < 2 {
        return Ok(None);
    }
    let j = if i + 1 < np { i + 1 } else { i - 1 };
    let sib_ptr = parent.child(j)?;
    let level = usize::from(shape.level);
    cx.space.step()?;
    fetch(cx.space.cache, sib_ptr, level, true, cx.sib)?;
    let sib = Node::decode(cx.sib)?;
    let me = Node::decode(child)?;
    // Merging never shortens a suffix, so the two nodes' cells bound the
    // result from below; skip the trial build when that is too much.
    if Header::LEN + me.cell_bytes()? + sib.cell_bytes()? > MERGE_MAX {
        return Ok(None);
    }
    let (l, r, lo) = if j > i { (me, sib, i) } else { (sib, me, j) };
    let mut seq = Seq::new();
    seq.node(l, 0, l.count())?;
    if level == 0 {
        seq.node(r, 0, r.count())?;
    } else {
        // The right node's minus infinity becomes the parent's separator.
        seq.one(Cell {
            key: parent.key(lo + 1)?,
            body: Body::Child(r.child(0)?),
        })?;
        seq.node(r, 1, r.count())?;
    }
    match page::build(merged, shape, &seq, 0, seq.len())? {
        Some(used) if used <= MERGE_MAX => {}
        _ => return Ok(None),
    }
    let address = if unsealed(old) {
        cx.space.retire(sib_ptr)?;
        old.address
    } else if unsealed(sib_ptr) {
        cx.space.retire(old)?;
        sib_ptr.address
    } else {
        let a = cx.space.new_block()?;
        cx.space.retire(old)?;
        cx.space.retire(sib_ptr)?;
        a
    };
    let ptr = cx.space.install(address, merged)?;
    Ok(Some(Change::Merged { ptr, lo }))
}

/// Replace a root with one child by that child, repeatedly.
fn collapse<S: Storage>(space: &mut Space<'_, S>, root: Root) -> Result<Root, Error> {
    let mut root = root;
    while root.height > 1 {
        let level = usize::from(root.height) - 1;
        space.step()?;
        let only = visit(space.cache, root.ptr, level, true, |n| {
            Ok(if n.count() == 1 {
                Some(n.child(0)?)
            } else {
                None
            })
        })?;
        let Some(child) = only else {
            break;
        };
        space.retire(root.ptr)?;
        root = Root {
            ptr: child,
            height: root.height - 1,
        };
    }
    Ok(root)
}

/// Seal the unsealed page at `address` and every unsealed page below
/// it, children first.
fn seal_page<S: Storage>(cache: &Cache<S>, address: u64, level: usize) -> Result<Pointer, Error> {
    let count = cache.read_unsealed(address, |b| {
        let n = Node::decode(b)?;
        expect(&n, level)?;
        Ok::<_, Error>(n.count())
    })??;
    if level > 0 {
        for i in 0..count {
            let (child, at) = cache.read_unsealed(address, |b| {
                let n = Node::decode(b)?;
                Ok::<_, Error>((n.child(i)?, n.child_offset(i)?))
            })??;
            if unsealed(child) {
                let sealed = seal_page(cache, child.address, level - 1)?;
                cache
                    .write_unsealed(address, |b| sealed.encode(b, at))?
                    .ok_or(Error::Invalid("child pointer"))?;
            }
        }
    } else {
        // A leaf's overflow pages of the group, sealed before the leaf.
        for i in 0..count {
            let mut j = 0;
            loop {
                let next = cache.read_unsealed(address, |b| {
                    let n = Node::decode(b)?;
                    match n.entry(i)? {
                        Entry::Overflow(o) if j < o.pages() => {
                            let ptr = o.page(j).ok_or(Error::Invalid("overflow pointer"))?;
                            Ok::<_, Error>(Some((ptr, n.overflow_offset(i, j)?)))
                        }
                        _ => Ok(None),
                    }
                })??;
                let Some((ptr, at)) = next else {
                    break;
                };
                if unsealed(ptr) {
                    let sealed = cache.seal(ptr.address)?;
                    cache
                        .write_unsealed(address, |b| sealed.encode(b, at))?
                        .ok_or(Error::Invalid("overflow pointer"))?;
                }
                j += 1;
            }
        }
    }
    cache.seal(address)
}

/// The single writer of tree pages, with its scratch blocks allocated
/// once.
///
/// Work happens in groups: [`begin`](Self::begin), any number of
/// `put`, `delete` and `seal_group` calls on any trees, then
/// [`end_group`](Self::end_group). `put` and `delete` refuse bad
/// arguments, a missing group, and too little room for a worst-case
/// operation (`Space`, or `Busy` for the release queue) before changing
/// anything, and a failed read on the way down changes nothing either.
/// Any other error, from any writer call, leaves the group to be
/// discarded: [`must_discard`](Self::must_discard) is then true, every
/// further call answers `Discard`, and [`discard_group`](Self::discard_group)
/// returns the free set and cache to the group's start, after which the
/// caller resumes from its sealed roots of before the group.
pub struct Writer<'c, S: Storage> {
    cache: &'c Cache<S>,
    tree: u32,
    commit: u64,
    mark: Option<ReleaseMark>,
    broken: bool,
    path: Vec<Block>,
    out: Vec<Block>,
    sib: Vec<Block>,
    ptrs: [Pointer; MAX_HEIGHT],
    idxs: [usize; MAX_HEIGHT],
    sep_a: [u8; KEY_MAX],
    sep_b: [u8; KEY_MAX],
    /// The overflow descriptor of the cell a put writes.
    desc: [u8; INLINE_MAX],
    #[cfg(test)]
    fault: u64,
    /// The group installed an overflow page.
    #[cfg(test)]
    wrote_overflow: bool,
}

#[cfg(test)]
thread_local! {
    /// Groups discarded on this thread after they installed an
    /// overflow page.
    static OVERFLOW_DISCARDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Groups this thread's writers discarded after they installed an
/// overflow page.
#[cfg(test)]
pub(crate) fn overflow_discards() -> u64 {
    OVERFLOW_DISCARDS.with(std::cell::Cell::get)
}

impl<'c, S: Storage> Writer<'c, S> {
    pub fn new(cache: &'c Cache<S>, tree: u32) -> Result<Self, Error> {
        Ok(Self {
            cache,
            tree,
            commit: 0,
            mark: None,
            broken: false,
            path: td_alloc::filled_vec(cache.admission(), MAX_HEIGHT, [0; BLOCK])?,
            out: td_alloc::filled_vec(cache.admission(), 2, [0; BLOCK])?,
            sib: td_alloc::filled_vec(cache.admission(), 1, [0; BLOCK])?,
            ptrs: [Pointer::NULL; MAX_HEIGHT],
            idxs: [0; MAX_HEIGHT],
            sep_a: [0; KEY_MAX],
            sep_b: [0; KEY_MAX],
            desc: [0; INLINE_MAX],
            #[cfg(test)]
            fault: 0,
            #[cfg(test)]
            wrote_overflow: false,
        })
    }

    /// Begin a group whose last commit is `commit`: its pages are born
    /// at it, the pages it supersedes are released after it, and `free`
    /// is marked so the group can be discarded.
    pub fn begin(&mut self, free: &mut FreeSet, commit: u64) -> Result<(), Error> {
        if self.mark.is_some() {
            return Err(Error::Invalid("group in progress"));
        }
        self.mark = Some(free.mark()?);
        self.commit = commit;
        self.broken = false;
        #[cfg(test)]
        {
            self.wrote_overflow = false;
        }
        Ok(())
    }

    /// End a group whose trees are all sealed.
    pub fn end_group(&mut self, free: &mut FreeSet) -> Result<(), Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        if self.mark.is_none() {
            return Err(Error::Invalid("no group"));
        }
        if self.cache.unsealed() != 0 {
            return Err(Error::Invalid("unsealed pages remain"));
        }
        self.mark = None;
        free.unmark();
        Ok(())
    }

    /// Undo the group: every block it allocated is free again and its
    /// frame dropped unwritten, every block it released is live again,
    /// and no frame is left unsealed.
    pub fn discard_group(&mut self, free: &mut FreeSet) -> Result<(), Error> {
        let mark = self.mark.ok_or(Error::Invalid("no group"))?;
        let cache = self.cache;
        let mut forgot = Ok(());
        // A refused rollback leaves the mark, so the caller may retry.
        free.rollback(mark, |b| {
            if let Err(e) = cache.forget(b) {
                if forgot.is_ok() {
                    forgot = Err(e);
                }
            }
        })?;
        self.mark = None;
        // Drop the unsealed frames even when a forget failed, so no
        // frame of a block the rollback freed survives unsealed.
        let dropped = cache.discard_unsealed();
        forgot?;
        dropped?;
        self.broken = false;
        #[cfg(test)]
        if std::mem::take(&mut self.wrote_overflow) {
            OVERFLOW_DISCARDS.with(|c| c.set(c.get() + 1));
        }
        Ok(())
    }

    /// Whether a failed call left the group to be discarded.
    pub fn must_discard(&self) -> bool {
        self.broken
    }

    pub fn in_group(&self) -> bool {
        self.mark.is_some()
    }

    pub fn commit(&self) -> u64 {
        self.commit
    }

    pub fn set_tree(&mut self, tree: u32) {
        self.tree = tree;
    }

    #[cfg(test)]
    fn fail_at(&mut self, step: u64) {
        self.fault = step;
    }

    /// Look `key` up, following the group's unsealed pages too; its
    /// cell must hold the value inline, key plus value at most
    /// [`INLINE_MAX`] bytes, as [`get`]'s.
    pub fn get<R>(
        &self,
        root: Root,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        self.get_within(root, key, None, f)
    }

    /// [`get`](Self::get), each cache miss taking one of `reads`.
    pub fn get_within<R>(
        &self,
        root: Root,
        key: &[u8],
        reads: Option<&Reads>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        lookup(self.cache, root, key, true, reads, f)
    }

    /// [`get_into`], following the group's unsealed pages too.
    pub fn get_into(
        &self,
        root: Root,
        key: &[u8],
        reads: Option<&Reads>,
        out: &mut [u8],
    ) -> Result<Option<usize>, Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        read_value(self.cache, root, key, true, true, reads, out)
    }

    /// The length of `key`'s value, its overflow pages unread; `None`
    /// if absent.
    pub fn value_len(&self, root: Root, key: &[u8]) -> Result<Option<usize>, Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        read_len(self.cache, root, key, true, None)
    }

    /// Insert or replace. A value that does not fit inline beside its
    /// key keeps its head in the cell and the rest in overflow pages,
    /// up to [`VALUE_MAX`] bytes.
    pub fn put(
        &mut self,
        free: &mut FreeSet,
        root: Root,
        key: &[u8],
        value: &[u8],
    ) -> Result<Root, Error> {
        if key.len() > KEY_MAX {
            return Err(Error::Invalid("key too long"));
        }
        if value.len() > VALUE_MAX {
            return Err(Error::Invalid("value too large"));
        }
        Ok(self.apply(free, root, key, Some(value))?.0)
    }

    /// Remove `key`; returns the new root and whether it was present.
    pub fn delete(
        &mut self,
        free: &mut FreeSet,
        root: Root,
        key: &[u8],
    ) -> Result<(Root, bool), Error> {
        if key.len() > KEY_MAX {
            return Err(Error::Invalid("key too long"));
        }
        self.apply(free, root, key, None)
    }

    /// Refuse, before any change, an operation that could not finish:
    /// one taking `blocks`, its path's and its value's overflow pages.
    fn admit(&self, free: &FreeSet, root: Root, blocks: u64) -> Result<usize, Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        if self.mark.is_none() || !free.is_marked() {
            return Err(Error::Invalid("no group"));
        }
        let h = root.check()?;
        if free.available() < blocks {
            return Err(Error::Space);
        }
        if free.release_room() < OP_RELEASES {
            return Err(Error::Busy(BUSY_RELEASES));
        }
        if (free.group_alloc_room() as u64) < blocks {
            return Err(Error::Busy(BUSY_GROUP_ALLOCS));
        }
        Ok(h)
    }

    fn apply(
        &mut self,
        free: &mut FreeSet,
        root: Root,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(Root, bool), Error> {
        let blocks = value.map_or(OP_BLOCKS, |v| put_blocks(key.len(), v.len()));
        let h = self.admit(free, root, blocks)?;
        let Writer {
            cache,
            tree,
            commit,
            broken,
            path,
            out,
            sib,
            ptrs,
            idxs,
            sep_a,
            sep_b,
            desc,
            #[cfg(test)]
            fault,
            #[cfg(test)]
            wrote_overflow,
            ..
        } = self;
        let mut cx = Cx {
            space: Space {
                cache,
                free,
                commit: *commit,
                #[cfg(test)]
                fault,
                #[cfg(test)]
                wrote_overflow,
            },
            tree: *tree,
            merge: value.is_none(),
            sib: sib.first_mut().ok_or(Error::Invalid("writer scratch"))?,
        };
        let out = out.as_mut_slice();
        let tree = *tree;
        if h == 0 {
            let Some(v) = value else {
                return Ok((root, false));
            };
            *broken = true;
            let scratch = out.first_mut().ok_or(Error::Invalid("writer scratch"))?;
            let body = cx.space.body(tree, key.len(), v, scratch, desc)?;
            let mut seq = Seq::new();
            seq.one(Cell {
                key: Key::new(key),
                body,
            })?;
            let ptr = match emit(&mut cx, out, &seq, 0, Pointer::NULL, None, sep_a)? {
                Change::One(ptr) => ptr,
                _ => return Err(Error::Invalid("tree root")),
            };
            *broken = false;
            return Ok((Root { ptr, height: 1 }, false));
        }
        // The descent only reads.
        let scratch = Error::Invalid("writer scratch");
        let mut ptr = root.ptr;
        for depth in 0..h {
            let level = h - 1 - depth;
            let dst = path.get_mut(depth).ok_or(scratch)?;
            fetch(cx.space.cache, ptr, level, true, dst)?;
            *ptrs.get_mut(depth).ok_or(scratch)? = ptr;
            if level > 0 {
                let node = Node::decode(dst)?;
                let i = node.child_for(key)?;
                *idxs.get_mut(depth).ok_or(scratch)? = i;
                ptr = node.child(i)?;
            }
        }
        let path: &[Block] = path;
        let parent_of = |depth: usize| -> Result<Option<(Node<'_>, usize)>, Error> {
            let Some(up) = depth.checked_sub(1) else {
                return Ok(None);
            };
            let node = Node::decode(path.get(up).ok_or(scratch)?)?;
            Ok(Some((node, idxs.get(up).copied().ok_or(scratch)?)))
        };
        let leaf_depth = h - 1;
        let leaf = Node::decode(path.get(leaf_depth).ok_or(scratch)?)?;
        let (i, exact) = leaf.lower_bound(key)?;
        if value.is_none() && !exact {
            return Ok((root, false));
        }
        // From here an error leaves the group to be discarded.
        *broken = true;
        if exact {
            if let Entry::Overflow(o) = leaf.entry(i)? {
                cx.space.release_pages(&o)?;
            }
        }
        let body = match value {
            Some(v) => {
                let scratch = out.first_mut().ok_or(scratch)?;
                Some(cx.space.body(tree, key.len(), v, scratch, desc)?)
            }
            None => None,
        };
        let mut seq = Seq::new();
        seq.node(leaf, 0, i)?;
        if let Some(body) = body {
            seq.one(Cell {
                key: Key::new(key),
                body,
            })?;
        }
        seq.node(leaf, i + usize::from(exact), leaf.count())?;
        let sep = if leaf_depth % 2 == 0 {
            &mut *sep_a
        } else {
            &mut *sep_b
        };
        let old = ptrs.get(leaf_depth).copied().ok_or(scratch)?;
        let mut change = emit(&mut cx, out, &seq, 0, old, parent_of(leaf_depth)?, sep)?;
        for depth in (0..leaf_depth).rev() {
            let level = h - 1 - depth;
            let node = Node::decode(path.get(depth).ok_or(scratch)?)?;
            let n = node.count();
            let i = idxs.get(depth).copied().ok_or(scratch)?;
            // The child level wrote the other buffer.
            let (below, sep) = if depth % 2 == 0 {
                (&*sep_b, &mut *sep_a)
            } else {
                (&*sep_a, &mut *sep_b)
            };
            let mut seq = Seq::new();
            match change {
                Change::Same => {
                    *broken = false;
                    return Ok((root, exact));
                }
                Change::Removed => {
                    seq.node(node, 0, i)?;
                    seq.node(node, i + 1, n)?;
                }
                Change::One(p) => {
                    seq.node(node, 0, i)?;
                    seq.one(Cell {
                        key: node.key(i)?,
                        body: Body::Child(p),
                    })?;
                    seq.node(node, i + 1, n)?;
                }
                Change::Two {
                    left,
                    right,
                    sep_len,
                } => {
                    seq.node(node, 0, i)?;
                    seq.one(Cell {
                        key: node.key(i)?,
                        body: Body::Child(left),
                    })?;
                    seq.one(Cell {
                        key: Key::new(below.get(..sep_len).ok_or(scratch)?),
                        body: Body::Child(right),
                    })?;
                    seq.node(node, i + 1, n)?;
                }
                Change::Merged { ptr, lo } => {
                    seq.node(node, 0, lo)?;
                    seq.one(Cell {
                        key: node.key(lo)?,
                        body: Body::Child(ptr),
                    })?;
                    seq.node(node, lo + 2, n)?;
                }
            }
            let old = ptrs.get(depth).copied().ok_or(scratch)?;
            change = emit(&mut cx, out, &seq, level, old, parent_of(depth)?, sep)?;
        }
        let new_root = match change {
            Change::Same => root,
            Change::Removed => Root::EMPTY,
            Change::One(ptr) => Root {
                ptr,
                height: root.height,
            },
            Change::Two {
                left,
                right,
                sep_len,
            } => {
                if h >= MAX_HEIGHT {
                    return Err(Error::Discard("tree height"));
                }
                let mut seq = Seq::new();
                seq.one(Cell {
                    key: Key::new(&[]),
                    body: Body::Child(left),
                })?;
                seq.one(Cell {
                    key: Key::new(sep_a.get(..sep_len).ok_or(scratch)?),
                    body: Body::Child(right),
                })?;
                match emit(&mut cx, out, &seq, h, Pointer::NULL, None, sep_b)? {
                    Change::One(ptr) => Root {
                        ptr,
                        height: root.height + 1,
                    },
                    _ => return Err(Error::Invalid("tree root")),
                }
            }
            Change::Merged { .. } => return Err(Error::Invalid("merge at the root")),
        };
        let new_root = collapse(&mut cx.space, new_root)?;
        *broken = false;
        Ok((new_root, exact))
    }

    /// Seal every unsealed page of the tree bottom-up and return the
    /// root of the fully checksummed result.
    pub fn seal_group(&mut self, root: Root) -> Result<Root, Error> {
        if self.broken {
            return Err(Error::Discard("group failed"));
        }
        if self.mark.is_none() {
            return Err(Error::Invalid("no group"));
        }
        let h = root.check()?;
        if h == 0 || !unsealed(root.ptr) {
            return Ok(root);
        }
        self.broken = true;
        let ptr = seal_page(self.cache, root.ptr.address, h - 1)?;
        self.broken = false;
        Ok(Root {
            ptr,
            height: root.height,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::db::Pins;
    use crate::freeset::Layout;
    use crate::layout::{verify, BLOCK64};
    use crate::sim::{Rng, SimStorage};
    use std::collections::BTreeMap;

    type Model = BTreeMap<Vec<u8>, Vec<u8>>;

    const GRID: u64 = 4;

    /// Seal `root` and end the group.
    fn seal<S: Storage>(w: &mut Writer<'_, S>, free: &mut FreeSet, root: Root) -> Root {
        let root = w.seal_group(root).unwrap();
        w.end_group(free).unwrap();
        root
    }

    fn storage(blocks: u64) -> SimStorage {
        SimStorage::new(blocks * BLOCK64, blocks * BLOCK64, 11).unwrap()
    }

    /// Every page reachable from a sealed root, verified in full against
    /// its pointer: (address, level).
    fn walk<S: Storage>(cache: &Cache<S>, root: Root) -> Vec<(u64, usize)> {
        let mut pages = Vec::new();
        if root.is_empty() {
            return pages;
        }
        let mut stack = vec![(root.ptr, usize::from(root.height) - 1)];
        while let Some((ptr, level)) = stack.pop() {
            assert_ne!(ptr.checksum, H128::ZERO, "unsealed pointer after sealing");
            let block = cache.read(ptr, kind_at(level), |b| *b).unwrap();
            verify(&block, ptr, kind_at(level)).unwrap();
            let node = Node::decode(&block).unwrap();
            node.check().unwrap();
            expect(&node, level).unwrap();
            pages.push((ptr.address, level));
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
                        assert_ne!(p.checksum, H128::ZERO);
                        let page = cache.read(p, Kind::Overflow, |b| *b).unwrap();
                        verify(&page, p, Kind::Overflow).unwrap();
                        assert_eq!(page::overflow_bytes(&page).unwrap().len(), o.page_len(j));
                        pages.push((p.address, 0));
                    }
                }
            }
        }
        pages
    }

    /// The structural oracle: every reachable page verifies, the grid's
    /// live blocks are exactly the reachable ones, and no frame is
    /// pinned.
    fn check_structure<S: Storage>(cache: &Cache<S>, free: &FreeSet, root: Root) {
        let pages = walk(cache, root);
        let mut reachable = vec![false; free.blocks() as usize];
        for &(a, _) in &pages {
            assert!(!reachable[a as usize], "block {a} reached twice");
            reachable[a as usize] = true;
        }
        for b in free.grid_first()..free.blocks() {
            assert_eq!(free.is_live(b), reachable[b as usize], "block {b}");
        }
        assert_eq!(cache.unsealed(), 0);
    }

    /// Run a cursor to the end in steps of random small budgets.
    fn scan<S: Storage>(
        cache: &Cache<S>,
        root: Root,
        dir: Direction,
        start: Start<'_>,
        rng: &mut Rng,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut c = Cursor::new(root, dir, start).unwrap();
        let mut rows = Vec::new();
        let mut value = vec![0u8; VALUE_MAX];
        for _ in 0..1_000_000 {
            let mut budget = Budget {
                rows: 1 + rng.below(40),
                pages: 1 + rng.below(6),
            };
            let stop_after = rng.below(50);
            let mut seen = 0;
            let step = c
                .next_into(cache, &mut budget, None, &mut value, |k, v| {
                    rows.push((k.to_vec(), v.to_vec()));
                    seen += 1;
                    seen <= stop_after
                })
                .unwrap();
            if step == Step::Done {
                break;
            }
        }
        assert!(c.phase == Phase::Done, "scan did not end");
        rows
    }

    fn model_range(model: &Model, dir: Direction, start: Start<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
        use std::ops::Bound::*;
        let range: (std::ops::Bound<&[u8]>, std::ops::Bound<&[u8]>) = match (dir, start) {
            (_, Start::Edge) => (Unbounded, Unbounded),
            (Direction::Forward, Start::Included(k)) => (Included(k), Unbounded),
            (Direction::Forward, Start::Excluded(k)) => (Excluded(k), Unbounded),
            (Direction::Reverse, Start::Included(k)) => (Unbounded, Included(k)),
            (Direction::Reverse, Start::Excluded(k)) => (Unbounded, Excluded(k)),
        };
        let it = model
            .range::<[u8], _>(range)
            .map(|(k, v)| (k.clone(), v.clone()));
        match dir {
            Direction::Forward => it.collect(),
            Direction::Reverse => it.rev().collect(),
        }
    }

    fn check_scans<S: Storage>(cache: &Cache<S>, root: Root, model: &Model, rng: &mut Rng) {
        for dir in [Direction::Forward, Direction::Reverse] {
            assert_eq!(
                scan(cache, root, dir, Start::Edge, rng),
                model_range(model, dir, Start::Edge)
            );
            for _ in 0..6 {
                let probe = if !model.is_empty() && rng.chance(500_000) {
                    model
                        .keys()
                        .nth(rng.below(model.len() as u64) as usize)
                        .unwrap()
                        .clone()
                } else {
                    random_key(rng)
                };
                for start in [Start::Included(&probe), Start::Excluded(&probe)] {
                    assert_eq!(
                        scan(cache, root, dir, start, rng),
                        model_range(model, dir, start),
                        "{dir:?} {start:?}"
                    );
                }
            }
        }
    }

    fn check_gets<S: Storage>(cache: &Cache<S>, root: Root, model: &Model, rng: &mut Rng) {
        let mut out = vec![0u8; VALUE_MAX];
        let mut got = |k: &[u8]| {
            get_into(cache, root, k, None, &mut out)
                .unwrap()
                .map(|n| out[..n].to_vec())
        };
        for (k, v) in model {
            assert_eq!(got(k).as_ref(), Some(v));
        }
        for _ in 0..50 {
            let k = random_key(rng);
            assert_eq!(got(&k).as_ref(), model.get(&k));
        }
    }

    /// Keys from a small space with shared prefixes, so puts replace and
    /// deletes hit.
    fn random_key(rng: &mut Rng) -> Vec<u8> {
        let lead = [b"acct/".as_slice(), b"acct/0042/", b"msg/", b""][rng.below(4) as usize];
        let mut k = lead.to_vec();
        let n = rng.below(4) as usize;
        for _ in 0..n {
            k.push(b'a' + rng.below(6) as u8);
        }
        if rng.chance(100_000) {
            k.extend(std::iter::repeat_n(b'z', rng.below(300) as usize));
        }
        k
    }

    fn random_value(rng: &mut Rng) -> Vec<u8> {
        let n = if rng.chance(15_000) {
            // Past the inline limit: a head and overflow pages.
            3500 + rng.below((VALUE_MAX - 3500) as u64 + 1)
        } else if rng.chance(30_000) {
            1000 + rng.below(2500)
        } else {
            rng.below(120)
        } as usize;
        let mut v = vec![0u8; n];
        rng.fill(&mut v);
        v
    }

    #[test]
    fn model_random_operations() {
        let blocks = 1500;
        let s = storage(blocks);
        let cache = Cache::small(&s, 200).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 9).unwrap();
        let mut rng = Rng::new(42);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        let mut max_height = 0;
        for group in 1..=60u64 {
            w.begin(&mut free, group).unwrap();
            let ops = 1 + rng.below(120);
            for _ in 0..ops {
                let k = random_key(&mut rng);
                // Blocks one operation takes, net of what it frees, and
                // the runs it queues.
                let taken = free.used() + free.pending_releases() as u64;
                let queued = free.pending_releases();
                match rng.below(10) {
                    0..=4 => {
                        let v = random_value(&mut rng);
                        root = w.put(&mut free, root, &k, &v).unwrap();
                        model.insert(k, v);
                    }
                    5..=7 => {
                        let (r, existed) = w.delete(&mut free, root, &k).unwrap();
                        root = r;
                        assert_eq!(existed, model.remove(&k).is_some());
                    }
                    _ => {
                        let mut out = vec![0u8; VALUE_MAX];
                        let got = w.get_into(root, &k, None, &mut out).unwrap();
                        let got = got.map(|n| out[..n].to_vec());
                        assert_eq!(got.as_ref(), model.get(&k));
                    }
                }
                let now = free.used() + free.pending_releases() as u64;
                assert!(now <= taken + PUT_BLOCKS, "{taken} -> {now}");
                assert!(free.pending_releases() <= queued + OP_RELEASES);
            }
            root = seal(&mut w, &mut free, root);
            max_height = max_height.max(root.height);
            check_structure(&cache, &free, root);
            check_gets(&cache, root, &model, &mut rng);
            check_scans(&cache, root, &model, &mut rng);
            // No snapshot outlives its group here.
            cache.flush_dirty().unwrap();
            free.reclaim(group, 0, Pins::NONE);
        }
        assert!(max_height >= 2, "height {max_height}");
        // Delete the rest.
        w.begin(&mut free, 61).unwrap();
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        for k in keys {
            let (r, existed) = w.delete(&mut free, root, &k).unwrap();
            assert!(existed);
            root = r;
        }
        root = seal(&mut w, &mut free, root);
        assert_eq!(root, Root::EMPTY);
        cache.flush_dirty().unwrap();
        free.reclaim(61, 0, Pins::NONE);
        check_structure(&cache, &free, root);
        assert_eq!(free.used(), GRID);
    }

    /// The overflow pages `key`'s cell names, none for an inline value.
    fn chain_of<S: Storage>(cache: &Cache<S>, root: Root, key: &[u8]) -> Vec<Pointer> {
        let leaf = leaf_for(cache, root, key, false, None).unwrap().unwrap();
        visit(cache, leaf, 0, false, |n| {
            let (i, exact) = n.lower_bound(key)?;
            assert!(exact);
            Ok(match n.entry(i)? {
                Entry::Inline(_) => Vec::new(),
                Entry::Overflow(o) => (0..o.pages()).map(|j| o.page(j).unwrap()).collect(),
            })
        })
        .unwrap()
    }

    /// Splits and merges move an overflow value's cell, never its
    /// pages; replacing or deleting it gives the pages back, and a
    /// discarded group frees the pages it wrote.
    #[test]
    fn overflow_cells_move_and_their_pages_stay() {
        let blocks = 1500;
        let s = storage(blocks);
        let cache = Cache::small(&s, 300).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 4).unwrap();
        let mut rng = Rng::new(3);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        let empty = free.used();
        let big = |i: u64| {
            let mut v = vec![0u8; 5_000 + 997 * i as usize];
            Rng::new(i).fill(&mut v);
            v
        };
        let mut group = 0u64;
        w.begin(&mut free, group).unwrap();
        let mut next = |w: &mut Writer<'_, _>, free: &mut FreeSet, root: Root| {
            let root = seal(w, free, root);
            check_structure(&cache, free, root);
            cache.flush_dirty().unwrap();
            free.reclaim(group, 0, Pins::NONE);
            group += 1;
            w.begin(free, group).unwrap();
            root
        };
        for i in 0..20u64 {
            let k = format!("big{i:02}").into_bytes();
            root = w.put(&mut free, root, &k, &big(i)).unwrap();
            model.insert(k, big(i));
        }
        root = next(&mut w, &mut free, root);
        let chains: Vec<Vec<Pointer>> = (0..20u64)
            .map(|i| chain_of(&cache, root, format!("big{i:02}").as_bytes()))
            .collect();
        assert!(chains.iter().all(|c| !c.is_empty()));
        // Small rows between them split every leaf, again and again.
        for i in 0..400u64 {
            let k = format!("big{:02}~{i:03}", i % 20).into_bytes();
            root = w.put(&mut free, root, &k, &vec![i as u8; 300]).unwrap();
            model.insert(k, vec![i as u8; 300]);
        }
        root = next(&mut w, &mut free, root);
        assert!(root.height >= 2);
        for i in 0..20u64 {
            assert_eq!(
                chain_of(&cache, root, format!("big{i:02}").as_bytes()),
                chains[i as usize]
            );
        }
        check_gets(&cache, root, &model, &mut rng);
        check_scans(&cache, root, &model, &mut rng);
        // Deleting them merges the leaves back.
        for i in 0..400u64 {
            let k = format!("big{:02}~{i:03}", i % 20).into_bytes();
            root = w.delete(&mut free, root, &k).unwrap().0;
            model.remove(&k);
        }
        root = next(&mut w, &mut free, root);
        for i in 0..20u64 {
            assert_eq!(
                chain_of(&cache, root, format!("big{i:02}").as_bytes()),
                chains[i as usize]
            );
        }
        check_gets(&cache, root, &model, &mut rng);
        // A discarded group's pages are free again, and its releases
        // live again.
        let sealed = root;
        let used = free.used();
        for i in 0..5u64 {
            let k = format!("big{i:02}").into_bytes();
            root = w.put(&mut free, root, &k, &big(i + 30)).unwrap();
        }
        root = w.put(&mut free, root, b"new", &big(40)).unwrap();
        assert!(free.used() > used && root != sealed);
        w.discard_group(&mut free).unwrap();
        assert_eq!(free.used(), used);
        check_structure(&cache, &free, sealed);
        check_gets(&cache, sealed, &model, &mut rng);
        group += 1;
        w.begin(&mut free, group).unwrap();
        // Replace each by a small value, then delete it: the tree, its
        // pages and theirs are gone.
        let mut root = sealed;
        for i in 0..20u64 {
            let k = format!("big{i:02}").into_bytes();
            root = w.put(&mut free, root, &k, b"small").unwrap();
            model.insert(k, b"small".to_vec());
        }
        root = seal(&mut w, &mut free, root);
        check_structure(&cache, &free, root);
        check_gets(&cache, root, &model, &mut rng);
        group += 1;
        w.begin(&mut free, group).unwrap();
        for i in 0..20u64 {
            root = w
                .delete(&mut free, root, format!("big{i:02}").as_bytes())
                .unwrap()
                .0;
        }
        root = seal(&mut w, &mut free, root);
        assert!(root.is_empty());
        cache.flush_dirty().unwrap();
        free.reclaim(group, 0, Pins::NONE);
        assert_eq!(free.used(), empty);
    }

    #[test]
    fn maximal_entries_grow_and_collapse() {
        let blocks = 1200;
        let s = storage(blocks);
        let cache = Cache::small(&s, 600).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut rng = Rng::new(7);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        let key = |i: u64| {
            // Maximal keys: each bit of a 10-bit index spelled as 100
            // bytes, so neighbours share long prefixes and separators,
            // even after prefix compression, stay hundreds of bytes.
            let n = i * 7919 % 1024;
            let mut k = vec![b'k'; KEY_MAX];
            for bit in 0..10 {
                let b = if n >> (9 - bit) & 1 == 1 { b'1' } else { b'0' };
                k[bit as usize * 100..(bit as usize + 1) * 100].fill(b);
            }
            k
        };
        let value = vec![0x5a; INLINE_MAX - KEY_MAX];
        let mut heights = Vec::new();
        for (group, chunk) in (0..600u64).collect::<Vec<_>>().chunks(60).enumerate() {
            w.begin(&mut free, group as u64 + 1).unwrap();
            for &i in chunk {
                root = w.put(&mut free, root, &key(i), &value).unwrap();
                model.insert(key(i), value.clone());
            }
            root = seal(&mut w, &mut free, root);
            heights.push(root.height);
            check_structure(&cache, &free, root);
            cache.flush_dirty().unwrap();
            free.reclaim(group as u64 + 1, 0, Pins::NONE);
        }
        let top = *heights.last().unwrap();
        assert_eq!(top, 4, "{heights:?}");
        let inserting = heights.len();
        check_scans(&cache, root, &model, &mut rng);
        // Over the limits.
        assert_eq!(
            w.put(&mut free, root, &vec![0; KEY_MAX + 1], b""),
            Err(Error::Invalid("key too long"))
        );
        assert_eq!(
            w.put(&mut free, root, b"k", &vec![0; VALUE_MAX + 1]),
            Err(Error::Invalid("value too large"))
        );
        // Delete in a scattered order; the tree shrinks back to nothing.
        let mut order: Vec<u64> = (0..600).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut commit = 100;
        for chunk in order.chunks(40) {
            commit += 1;
            w.begin(&mut free, commit).unwrap();
            for &i in chunk {
                let (r, existed) = w.delete(&mut free, root, &key(i)).unwrap();
                assert!(existed);
                root = r;
                model.remove(&key(i));
                heights.push(root.height);
            }
            root = seal(&mut w, &mut free, root);
            check_structure(&cache, &free, root);
            check_gets(&cache, root, &model, &mut rng);
            cache.flush_dirty().unwrap();
            free.reclaim(commit, 0, Pins::NONE);
        }
        assert_eq!(root, Root::EMPTY);
        assert_eq!(free.used(), GRID);
        // Deletes never grow the tree, and collapse took it through
        // more than one level on the way down.
        let mut falling: Vec<u8> = heights.iter().copied().skip(inserting).collect();
        assert!(falling.windows(2).all(|w| w[0] >= w[1]), "{falling:?}");
        falling.dedup();
        assert_eq!((falling[0], *falling.last().unwrap()), (top, 0));
        assert!(falling.len() >= 3, "{falling:?}");
    }

    #[test]
    fn splits_and_merges_in_one_group() {
        // Everything within one unsealed group: pages rebuilt in place,
        // split, merged and removed without ever being sealed.
        let blocks = 600;
        let s = storage(blocks);
        let cache = Cache::small(&s, 500).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut rng = Rng::new(3);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        w.begin(&mut free, 1).unwrap();
        for i in 0..3000u32 {
            let k = i.wrapping_mul(2_654_435_761).to_be_bytes().to_vec();
            let v = vec![1; (i % 50) as usize];
            root = w.put(&mut free, root, &k, &v).unwrap();
            model.insert(k, v);
        }
        let grown = root.height;
        let keys: Vec<Vec<u8>> = model.keys().cloned().collect();
        for (n, k) in keys.iter().enumerate() {
            if n % 10 != 0 {
                let (r, existed) = w.delete(&mut free, root, k).unwrap();
                assert!(existed);
                root = r;
                model.remove(k);
            }
        }
        assert!(
            free.pending_releases() == 0,
            "nothing sealed, nothing released"
        );
        root = seal(&mut w, &mut free, root);
        assert!(root.height < grown || grown <= 2);
        check_structure(&cache, &free, root);
        check_scans(&cache, root, &model, &mut rng);
        // Sealed pages touched in the next group are copied.
        let used = free.used();
        w.begin(&mut free, 2).unwrap();
        let (r, existed) = w.delete(&mut free, root, &keys[0]).unwrap();
        assert!(existed);
        model.remove(&keys[0]);
        assert!(free.pending_releases() >= usize::from(root.height));
        root = seal(&mut w, &mut free, r);
        assert!(free.used() <= used);
        check_structure(&cache, &free, root);
        check_gets(&cache, root, &model, &mut rng);
    }

    #[test]
    fn eviction_with_a_working_set_larger_than_the_cache() {
        let blocks = 1200;
        let s = storage(blocks);
        let cache = Cache::small(&s, 24).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut rng = Rng::new(17);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        for group in 1..=200u64 {
            w.begin(&mut free, group).unwrap();
            for _ in 0..5 {
                let k = rng.below(100_000).to_be_bytes().to_vec();
                let v = vec![group as u8; 300 + rng.below(600) as usize];
                root = w.put(&mut free, root, &k, &v).unwrap();
                model.insert(k, v);
            }
            root = seal(&mut w, &mut free, root);
            cache.flush_dirty().unwrap();
            free.reclaim(group, 0, Pins::NONE);
        }
        let pages = walk(&cache, root).len();
        assert!(pages > 3 * cache.frames(), "{pages} pages");
        // Dirty pages were written back when evicted, and read again.
        assert!(s.stats().unwrap().writes > 0);
        check_gets(&cache, root, &model, &mut rng);
        check_scans(&cache, root, &model, &mut rng);
        // Write the rest; a second cache reads everything from storage.
        cache.flush_dirty().unwrap();
        let cold = Cache::small(&s, 16).unwrap();
        check_structure(&cold, &free, root);
        check_gets(&cold, root, &model, &mut rng);
        // Damage to a page is found, never misread.
        let (victim, _) = walk(&cold, root)[pages / 2];
        s.rot(victim * BLOCK64 + 4000, 1).unwrap();
        let cold = Cache::small(&s, 16).unwrap();
        let mut found = false;
        for k in model.keys() {
            match get(&cold, root, k, |v| v.to_vec()) {
                Ok(v) => assert_eq!(v.as_ref(), model.get(k)),
                Err(e) => {
                    assert_eq!(e, Error::corrupt("block checksum", victim));
                    found = true;
                }
            }
        }
        assert!(found);
        // The writer pins its group: a group larger than the cache is
        // refused with Busy, not grown.
        let tiny = Cache::small(&s, 4).unwrap();
        let mut free2 = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w2 = Writer::new(&tiny, 2).unwrap();
        w2.begin(&mut free2, 1).unwrap();
        let mut r2 = Root::EMPTY;
        let mut busy = false;
        for i in 0..2000u32 {
            match w2.put(&mut free2, r2, &i.to_be_bytes(), &[7; 200]) {
                Ok(r) => r2 = r,
                Err(e) => {
                    assert_eq!(e, Error::Busy("cache"));
                    busy = true;
                    break;
                }
            }
        }
        assert!(busy);
    }

    #[test]
    fn readers_share_the_cache_with_the_writer() {
        let blocks = 1500;
        let s = storage(blocks);
        let cache = Cache::small(&s, 64).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut rng = Rng::new(23);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        // Six groups; each copies the pages it touches, releasing the
        // old ones after its commit.
        for group in 1..=6u64 {
            w.begin(&mut free, group).unwrap();
            for _ in 0..80 {
                let k = rng.below(2000).to_be_bytes().to_vec();
                let v = vec![1; rng.below(200) as usize];
                root = w.put(&mut free, root, &k, &v).unwrap();
                model.insert(k, v);
            }
            root = seal(&mut w, &mut free, root);
        }
        let snapshot = root;
        let pinned: Vec<u64> = walk(&cache, snapshot).iter().map(|&(a, _)| a).collect();
        let expected: Vec<(Vec<u8>, Vec<u8>)> =
            model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut reused_while_pinned = 0u64;
        std::thread::scope(|scope| {
            for t in 0..4u64 {
                let (cache, expected) = (&cache, &expected);
                scope.spawn(move || {
                    let mut rng = Rng::new(100 + t);
                    for round in 0..8 {
                        let dir = if (round + t) % 2 == 0 {
                            Direction::Forward
                        } else {
                            Direction::Reverse
                        };
                        let mut want = expected.clone();
                        if dir == Direction::Reverse {
                            want.reverse();
                        }
                        assert_eq!(scan(cache, snapshot, dir, Start::Edge, &mut rng), want);
                        for _ in 0..20 {
                            let (k, v) = &expected[rng.below(expected.len() as u64) as usize];
                            let got = get(cache, snapshot, k, |x| x.to_vec()).unwrap();
                            assert_eq!(got.as_ref(), Some(v));
                        }
                    }
                });
            }
            // The writer builds later groups meanwhile and reclaims with
            // the snapshot at commit 6 pinned: blocks released by commits
            // up to 6 are reused, the snapshot's own never are.
            let mut root = root;
            for group in 7..=40u64 {
                w.begin(&mut free, group).unwrap();
                for _ in 0..6 {
                    let k = rng.below(2000).to_be_bytes().to_vec();
                    if rng.chance(300_000) {
                        root = w.delete(&mut free, root, &k).unwrap().0;
                    } else {
                        root = w.put(&mut free, root, &k, &[group as u8; 64]).unwrap();
                    }
                }
                root = seal(&mut w, &mut free, root);
                cache.flush_dirty().unwrap();
                let available = free.available();
                free.reclaim(group, 0, Pins::snapshot(6));
                reused_while_pinned += free.available() - available;
                assert!(pinned.iter().all(|&a| free.is_busy(a)));
            }
        });
        assert!(reused_while_pinned > 0);
        // Unpinned, the snapshot's blocks are reclaimed and reused.
        cache.flush_dirty().unwrap();
        free.reclaim(40, 0, Pins::NONE);
        assert!(pinned.iter().any(|&a| !free.is_busy(a)));
    }

    #[test]
    fn request_paths_do_not_allocate() {
        let blocks = 800;
        let bytes = blocks * BLOCK64;
        let s = SimStorage::with_admission(bytes, bytes, 11, td_alloc::Alloc::new(8)).unwrap();
        let memory = crate::cache::tests::setup_budget();
        let cache = Cache::with_frames(&memory, &s, 48).unwrap();
        let mut free = FreeSet::new(&memory, Layout::REAL, blocks, GRID).unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut root = Root::EMPTY;
        crate::cache::tests::exhaust_setup(&memory);
        let held = memory.used();
        assert!(matches!(Writer::new(&cache, 1), Err(Error::Alloc)));
        for group in 1..=30u64 {
            w.begin(&mut free, group).unwrap();
            for i in 0..20u64 {
                let k = (i * 31 + group * 7).wrapping_mul(0x9e37).to_be_bytes();
                root = w.put(&mut free, root, &k, &[3; 150]).unwrap();
                if i % 3 == 0 {
                    root = w.delete(&mut free, root, &k).unwrap().0;
                }
                w.get(root, &k, |v| v.len()).unwrap();
            }
            root = seal(&mut w, &mut free, root);
            cache.flush_dirty().unwrap();
            free.reclaim(group, 0, Pins::NONE);
        }
        cache.flush_dirty().unwrap();
        let mut c = Cursor::new(root, Direction::Reverse, Start::Edge).unwrap();
        let mut rows = 0;
        loop {
            let mut budget = Budget { rows: 7, pages: 3 };
            let step = c
                .next(&cache, &mut budget, |_, _| {
                    rows += 1;
                    true
                })
                .unwrap();
            if step == Step::Done {
                break;
            }
        }
        assert!(rows > 100);
        get(&cache, root, &[0; 8], |v| v.len()).unwrap();
        // A failed group and its discard allocate nothing either.
        w.begin(&mut free, 31).unwrap();
        root = w.put(&mut free, root, b"kept?", &[1; 100]).unwrap();
        w.fail_at(2);
        let mut failed = false;
        for i in 0..50u64 {
            if w.put(&mut free, root, &i.to_be_bytes(), &[2; 900]).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed && w.must_discard());
        w.discard_group(&mut free).unwrap();
        assert_eq!(cache.unsealed(), 0);
        assert_eq!(memory.used(), held);
    }

    /// A tree of 2,000 rows written through a large cache and flushed.
    fn written_tree(s: &SimStorage, free: &mut FreeSet) -> (Root, Model) {
        let cache = Cache::small(s, 200).unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        w.begin(free, 1).unwrap();
        for i in 0..2000u32 {
            let k = i.to_be_bytes().to_vec();
            let v = vec![i as u8; 30];
            root = w.put(free, root, &k, &v).unwrap();
            model.insert(k, v);
        }
        root = seal(&mut w, free, root);
        cache.flush_dirty().unwrap();
        (root, model)
    }

    /// Pin every frame of `cache` with unsealed pages at `addresses`.
    fn pin_all<S: Storage>(cache: &Cache<S>, addresses: std::ops::Range<u64>) {
        for a in addresses {
            let mut b = [0u8; BLOCK];
            Header::new(Kind::Leaf, a, 0).encode(&mut b);
            cache.install(a, &b).unwrap();
        }
        assert_eq!(cache.unsealed(), cache.frames());
    }

    #[test]
    fn errors_inside_reads_lose_no_rows() {
        let blocks = 500;
        let s = storage(blocks);
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let (root, model) = written_tree(&s, &mut free);
        assert_eq!(root.height, 2);
        let mut rng = Rng::new(31);
        for dir in [Direction::Forward, Direction::Reverse] {
            let cache = Cache::small(&s, 6).unwrap();
            let mut c = Cursor::new(root, dir, Start::Edge).unwrap();
            let mut rows = Vec::new();
            let mut failures = 0;
            for round in 0.. {
                let mut budget = Budget {
                    rows: 1 + rng.below(300),
                    pages: 1 + rng.below(3),
                };
                // Every third call runs with every frame pinned.
                let pin = round % 3 == 1;
                if pin {
                    pin_all(&cache, 400..406);
                }
                let r = c.next(&cache, &mut budget, |k, v| {
                    rows.push((k.to_vec(), v.to_vec()));
                    true
                });
                if pin {
                    for a in 400..406 {
                        cache.discard(a).unwrap();
                    }
                }
                match r {
                    Ok(Step::Done) => break,
                    Ok(_) => {}
                    Err(e) => {
                        assert_eq!(e, Error::Busy("cache"));
                        failures += 1;
                    }
                }
                assert!(round < 10_000);
            }
            assert!(failures > 5);
            assert_eq!(rows, model_range(&model, dir, Start::Edge), "{dir:?}");
        }
        // A point read refused for want of a frame succeeds afterwards.
        let cache = Cache::small(&s, 6).unwrap();
        pin_all(&cache, 400..406);
        let k = 1234u32.to_be_bytes();
        assert_eq!(
            get(&cache, root, &k, |v| v.to_vec()),
            Err(Error::Busy("cache"))
        );
        for a in 400..406 {
            cache.discard(a).unwrap();
        }
        assert_eq!(
            get(&cache, root, &k, |v| v.to_vec()).unwrap().as_ref(),
            model.get(k.as_slice())
        );
    }

    #[test]
    fn callbacks_run_with_no_lock_held() {
        let blocks = 500;
        let s = storage(blocks);
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let (root, model) = written_tree(&s, &mut free);
        let cache = Cache::small(&s, 8).unwrap();
        // A callback that writes back, reads the same tree and evicts:
        // under a frame lock these would deadlock.
        let mut c = Cursor::new(root, Direction::Forward, Start::Edge).unwrap();
        let mut n = 0;
        let mut budget = Budget {
            rows: u64::MAX,
            pages: u64::MAX,
        };
        let step = c
            .next(&cache, &mut budget, |k, _| {
                cache.flush_dirty().unwrap();
                assert!(get(&cache, root, k, |_| ()).unwrap().is_some());
                n += 1;
                true
            })
            .unwrap();
        assert_eq!((step, n), (Step::Done, model.len()));
        let k = 7u32.to_be_bytes();
        let nested = get(&cache, root, &k, |_| {
            cache.flush_dirty().unwrap();
            get(&cache, root, &k, |v| v.to_vec()).unwrap()
        })
        .unwrap();
        assert_eq!(nested.unwrap().as_ref(), model.get(k.as_slice()));
    }

    /// Everything a discard must restore.
    #[derive(Debug, PartialEq)]
    struct FreeState {
        used: u64,
        available: u64,
        pending: usize,
        live: Vec<bool>,
        busy: Vec<bool>,
    }

    fn free_state(free: &FreeSet) -> FreeState {
        FreeState {
            used: free.used(),
            available: free.available(),
            pending: free.pending_releases(),
            live: (0..free.blocks()).map(|b| free.is_live(b)).collect(),
            busy: (0..free.blocks()).map(|b| free.is_busy(b)).collect(),
        }
    }

    fn check_discarded<S: Storage>(
        cache: &Cache<S>,
        free: &FreeSet,
        before: &FreeState,
        root: Root,
        model: &Model,
        rng: &mut Rng,
    ) {
        assert_eq!(cache.unsealed(), 0);
        assert_eq!(&free_state(free), before);
        assert!(!free.is_marked());
        // No free block keeps bytes that would still be written to it.
        for b in free.grid_first()..free.blocks() {
            if !free.is_busy(b) {
                assert!(!cache.unwritten_at(b), "block {b}");
            }
        }
        check_structure(cache, free, root);
        check_gets(cache, root, model, rng);
        check_scans(cache, root, model, rng);
    }

    #[test]
    fn a_failed_group_is_discarded_exactly() {
        let blocks = 1500;
        let s = storage(blocks);
        let cache = Cache::small(&s, 200).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 4).unwrap();
        let mut rng = Rng::new(77);
        let mut model = Model::new();
        let mut root = Root::EMPTY;
        let mut commit = 0;
        let mut discarded = 0;
        for trial in 0..150u64 {
            let before = free_state(&free);
            let prior = (root, model.clone());
            commit += 1;
            w.begin(&mut free, commit).unwrap();
            let ops = 5 + rng.below(40);
            let fault_op = rng.below(ops);
            let mut failed = false;
            for op in 0..ops {
                if op == fault_op && trial % 4 != 0 {
                    w.fail_at(1 + rng.below(25));
                }
                let k = rng.below(3000).to_be_bytes().to_vec();
                let r = if rng.chance(450_000) {
                    w.delete(&mut free, root, &k).map(|(r, existed)| {
                        assert_eq!(existed, model.remove(&k).is_some());
                        r
                    })
                } else {
                    let v = vec![op as u8; rng.below(700) as usize];
                    model.insert(k.clone(), v.clone());
                    w.put(&mut free, root, &k, &v)
                };
                match r {
                    Ok(r) => root = r,
                    Err(e) => {
                        assert!(matches!(e, Error::Io(_)), "{e}");
                        assert!(w.must_discard());
                        assert_eq!(
                            w.put(&mut free, root, b"k", b"v"),
                            Err(Error::Discard("group failed"))
                        );
                        failed = true;
                        break;
                    }
                }
            }
            w.fail_at(0);
            if failed {
                w.discard_group(&mut free).unwrap();
                (root, model) = prior;
                check_discarded(&cache, &free, &before, root, &model, &mut rng);
                discarded += 1;
            } else {
                root = seal(&mut w, &mut free, root);
                check_structure(&cache, &free, root);
            }
            cache.flush_dirty().unwrap();
            free.reclaim(commit, 0, Pins::NONE);
        }
        assert!(discarded > 50, "{discarded}");
        // A seal that stops partway: part of the group sealed (dirty,
        // evictable), the rest unsealed. Discard drops both.
        let before = free_state(&free);
        let prior = (root, model.clone());
        commit += 1;
        w.begin(&mut free, commit).unwrap();
        for i in 0..400u32 {
            let k = (i * 7).to_be_bytes().to_vec();
            root = w.put(&mut free, root, &k, &[9; 300]).unwrap();
        }
        assert!(root.height >= 2 && unsealed(root.ptr));
        let top = usize::from(root.height) - 1;
        let child = visit(&cache, root.ptr, top, true, |n| n.child(0)).unwrap();
        assert!(unsealed(child));
        seal_page(&cache, child.address, top - 1).unwrap();
        assert!(cache.dirty() > 0);
        w.broken = true;
        assert_eq!(w.seal_group(root), Err(Error::Discard("group failed")));
        assert_eq!(w.end_group(&mut free), Err(Error::Discard("group failed")));
        w.discard_group(&mut free).unwrap();
        (root, model) = prior;
        check_discarded(&cache, &free, &before, root, &model, &mut rng);
        // Refusals before any change need no discard.
        commit += 1;
        w.begin(&mut free, commit).unwrap();
        assert!(w.put(&mut free, root, &[0; KEY_MAX + 1], b"").is_err());
        assert!(!w.must_discard());
        let mut unmarked = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        assert_eq!(
            w.put(&mut unmarked, root, b"k", b"v"),
            Err(Error::Invalid("no group"))
        );
        assert!(!w.must_discard());
        root = seal(&mut w, &mut free, root);
        check_structure(&cache, &free, root);
    }

    #[test]
    fn cursor_budgets_and_stops() {
        let blocks = 400;
        let s = storage(blocks);
        let cache = Cache::small(&s, 100).unwrap();
        let mut free = FreeSet::new(
            &td_alloc::Alloc::new(usize::MAX),
            Layout::REAL,
            blocks,
            GRID,
        )
        .unwrap();
        let mut w = Writer::new(&cache, 1).unwrap();
        let mut root = Root::EMPTY;
        w.begin(&mut free, 1).unwrap();
        for i in 0..2000u32 {
            root = w.put(&mut free, root, &i.to_be_bytes(), &[0; 20]).unwrap();
        }
        root = seal(&mut w, &mut free, root);
        assert!(root.height >= 2);
        // A row budget pauses exactly; the next call resumes.
        let mut c = Cursor::new(
            root,
            Direction::Forward,
            Start::Included(&500u32.to_be_bytes()),
        )
        .unwrap();
        let mut got = Vec::new();
        let mut budget = Budget {
            rows: 3,
            pages: 100,
        };
        let step = c
            .next(&cache, &mut budget, |k, _| {
                got.push(k.to_vec());
                true
            })
            .unwrap();
        assert_eq!((step, got.len()), (Step::Paused, 3));
        let step = c
            .next(
                &cache,
                &mut Budget {
                    rows: 2,
                    pages: 100,
                },
                |k, _| {
                    got.push(k.to_vec());
                    false
                },
            )
            .unwrap();
        assert_eq!(step, Step::Stopped);
        let want: Vec<Vec<u8>> = (500u32..504).map(|i| i.to_be_bytes().to_vec()).collect();
        assert_eq!(got, want);
        // A page budget bounds work per call; overrun is under a height.
        let mut c = Cursor::new(root, Direction::Reverse, Start::Edge).unwrap();
        let mut calls = 0;
        let mut rows = 0;
        loop {
            let mut budget = Budget {
                rows: u64::MAX,
                pages: 1,
            };
            let step = c
                .next(&cache, &mut budget, |_, _| {
                    rows += 1;
                    true
                })
                .unwrap();
            calls += 1;
            if step == Step::Done {
                break;
            }
        }
        assert_eq!(rows, 2000);
        assert!(calls > 2000 / 400);
        // Empty trees and starts past either end.
        let mut c = Cursor::new(Root::EMPTY, Direction::Forward, Start::Edge).unwrap();
        assert_eq!(
            c.next(&cache, &mut Budget { rows: 1, pages: 1 }, |_, _| true)
                .unwrap(),
            Step::Done
        );
        let mut rng = Rng::new(1);
        let past = 5000u32.to_be_bytes();
        assert!(scan(
            &cache,
            root,
            Direction::Forward,
            Start::Included(&past),
            &mut rng
        )
        .is_empty());
        let before = [0u8; 4];
        assert!(scan(
            &cache,
            root,
            Direction::Reverse,
            Start::Excluded(&before),
            &mut rng
        )
        .is_empty());
        assert!(Cursor::new(root, Direction::Forward, Start::Included(&[0; KEY_MAX + 1])).is_err());
        // A reader refuses the writer's unsealed pointers.
        w.begin(&mut free, 2).unwrap();
        let unsealed_root = w.put(&mut free, root, b"new", b"v").unwrap();
        assert!(get(&cache, unsealed_root, b"new", |_| ()).is_err());
        assert_eq!(
            w.get(unsealed_root, b"new", |v| v.to_vec()).unwrap(),
            Some(b"v".to_vec())
        );
    }
}
