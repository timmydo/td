//! Transactions as programs the writer runs (DESIGN.md §12).
//!
//! A [`Program`] reads the group's newest state through a [`Tx`] and
//! writes into the transaction's overlay, which every later read of the
//! transaction consults first. Only a program that returns `Ok` with
//! every bound kept is applied; anything else leaves no trace and its
//! group goes on. The engine runs a program again, from scratch, when
//! its group is discarded and re-applied, so a program must decide only
//! from what it reads through the `Tx` and its own parameters.

use crate::blob::BlobChange;
use crate::btree::{Cursor, Direction, Root, Start};
use crate::engine::Abort;
use crate::error::Error;
use crate::key::KEY_MAX;
use crate::log::Op;

/// Rows one transaction may reach through gets and cursors.
pub const MAX_VISITS: u64 = 65_536;
/// Cache misses per send. The next miss aborts with `ReadBudget`.
pub const MAX_READS: u64 = 256;
/// Table rows one transaction may put or delete.
pub const MAX_ROW_WRITES: u64 = 8_192;
/// Cursors one transaction may hold open at once.
pub const MAX_CURSORS: usize = 16;

/// A transaction's commands (DESIGN.md §12, "Execution in the writer").
///
/// `run` must be deterministic given what it reads through `tx` and its
/// own parameters: no clock but [`Tx::now_ms`], no counter or other
/// state that outlives one run. A group discarded part way runs its
/// programs again from scratch against the same state, and a re-run
/// that writes otherwise than the first fails the store.
pub trait Program {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop>;
}

/// Why a program stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The transaction aborts, definitely not applied, and its group
    /// goes on: a declared constraint, or a bound the engine enforced.
    Abort(Abort),
    /// The engine refused something; fatal errors fail the store.
    Error(Error),
}

impl From<Error> for Stop {
    fn from(e: Error) -> Self {
        Stop::Error(e)
    }
}

impl From<Abort> for Stop {
    fn from(a: Abort) -> Self {
        Stop::Abort(a)
    }
}

/// What a put or delete counts as: a table row, within
/// [`MAX_ROW_WRITES`], or another entry (an index entry, a mapping),
/// within the tree operations alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    Row,
    Entry,
}

/// An open cursor of the running transaction: [`Tx::next`] steps it.
#[derive(Debug)]
pub struct TxCursor {
    pub(crate) slot: usize,
    pub(crate) id: u64,
}

/// What a running transaction may do; the engine's side of a [`Tx`].
pub(crate) trait Access {
    fn now_ms(&self) -> u64;
    fn commit_seq(&self) -> u64;
    fn store_epoch(&self) -> [u8; 16];
    fn set_call(&mut self, call: u16);
    fn get(&mut self, tree: u32, key: &[u8], f: &mut dyn FnMut(&[u8])) -> Result<bool, Stop>;
    fn open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<TxCursor, Stop>;
    fn next(&mut self, c: &TxCursor, f: &mut dyn FnMut(&[u8], &[u8])) -> Result<bool, Stop>;
    fn close(&mut self, c: TxCursor);
    fn write(&mut self, w: Write, tree: u32, key: &[u8], value: Option<&[u8]>) -> Result<(), Stop>;
    fn tree_change(&mut self, tree: u32, kind: Option<u8>) -> Result<(), Stop>;
    fn blob(&mut self, change: BlobChange) -> Result<(), Stop>;
    fn result(&mut self, bytes: &[u8]) -> Result<(), Stop>;
}

/// A running transaction: reads see the group's newest state under the
/// transaction's own writes. Every call checks the bounds; once one
/// stopped the transaction, every later call returns the same stop,
/// which the engine answers whatever the program returns.
pub struct Tx<'t> {
    pub(crate) access: &'t mut dyn Access,
}

impl Tx<'_> {
    /// The group's clock: the same for every transaction of the group,
    /// and when it is applied again.
    pub fn now_ms(&self) -> u64 {
        self.access.now_ms()
    }

    /// The commit sequence the transaction takes if it commits: one
    /// past the last commit before it, the same when its group is
    /// applied again.
    pub fn commit_seq(&self) -> u64 {
        self.access.commit_seq()
    }

    /// The store epoch the transaction carries: it runs only when that
    /// is the store's.
    pub fn store_epoch(&self) -> [u8; 16] {
        self.access.store_epoch()
    }

    /// The call the program is running, which the engine's own aborts
    /// (`Budget`, `ReadBudget`, `Footprint`, `Deadline`) name.
    pub fn set_call(&mut self, call: u16) {
        self.access.set_call(call);
    }

    /// Run `f` on the value of `key` in `tree`; one row visit.
    pub fn get<R>(
        &mut self,
        tree: u32,
        key: &[u8],
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>, Stop> {
        let mut f = Some(f);
        let mut out = None;
        self.access.get(tree, key, &mut |v| {
            if let Some(f) = f.take() {
                out = Some(f(v));
            }
        })?;
        Ok(out)
    }

    /// A cursor over `tree` from `lo` to `hi` (each an edge, or a key
    /// included or excluded), reverse from `hi` down for
    /// [`Direction::Reverse`]. Each row it reaches is a visit.
    pub fn cursor(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<TxCursor, Stop> {
        self.access.open(tree, dir, lo, hi)
    }

    /// The cursor's next row, `None` past its range. A row the
    /// transaction wrote before is seen as written, wherever the cursor
    /// stands.
    pub fn next<R>(
        &mut self,
        c: &mut TxCursor,
        f: impl FnOnce(&[u8], &[u8]) -> R,
    ) -> Result<Option<R>, Stop> {
        let mut f = Some(f);
        let mut out = None;
        self.access.next(c, &mut |k, v| {
            if let Some(f) = f.take() {
                out = Some(f(k, v));
            }
        })?;
        Ok(out)
    }

    pub fn close(&mut self, c: TxCursor) {
        self.access.close(c);
    }

    pub fn put(&mut self, w: Write, tree: u32, key: &[u8], value: &[u8]) -> Result<(), Stop> {
        self.access.write(w, tree, key, Some(value))
    }

    pub fn delete(&mut self, w: Write, tree: u32, key: &[u8]) -> Result<(), Stop> {
        self.access.write(w, tree, key, None)
    }

    pub fn tree_new(&mut self, tree: u32, kind: u8) -> Result<(), Stop> {
        self.access.tree_change(tree, Some(kind))
    }

    pub fn tree_drop(&mut self, tree: u32) -> Result<(), Stop> {
        self.access.tree_change(tree, None)
    }

    /// A blob reference gained or lost, at most 1,024 (DESIGN.md §11,
    /// §12).
    pub fn blob(&mut self, change: BlobChange) -> Result<(), Stop> {
        self.access.blob(change)
    }

    /// Append to the transaction's result, at most 16 KiB: what the
    /// receipt stores and the caller is answered.
    pub fn result(&mut self, bytes: &[u8]) -> Result<(), Stop> {
        self.access.result(bytes)
    }
}

/// The built-in program: tree operations and blob changes decided
/// before the request, and the result to store.
#[derive(Clone, Copy, Debug)]
pub struct Ops<'a> {
    pub ops: &'a [Op<'a>],
    pub blobs: &'a [BlobChange],
    pub result: &'a [u8],
}

impl Ops<'_> {
    pub const EMPTY: Ops<'static> = Ops {
        ops: &[],
        blobs: &[],
        result: &[],
    };
}

impl Program for Ops<'_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        for change in self.blobs {
            tx.blob(*change)?;
        }
        for op in self.ops {
            match *op {
                Op::Put { tree, key, value } => tx.put(Write::Entry, tree, key, value)?,
                Op::Delete { tree, key } => tx.delete(Write::Entry, tree, key)?,
                Op::TreeNew { tree, kind } => tx.tree_new(tree, kind)?,
                Op::TreeDrop { tree } => tx.tree_drop(tree)?,
                Op::BlobLink { .. } | Op::BlobRef { .. } => {
                    return Err(Error::Invalid("blob operations are the engine's").into());
                }
            }
        }
        tx.result(self.result)
    }
}

/// A bound of a cursor's range, its key copied.
#[derive(Clone, Copy)]
pub(crate) struct Edge {
    kind: u8,
    key: [u8; KEY_MAX],
    len: usize,
}

impl Edge {
    const OPEN: u8 = 0;
    const INCLUDED: u8 = 1;
    const EXCLUDED: u8 = 2;

    pub(crate) fn set(&mut self, s: Start<'_>) -> Result<(), Error> {
        let (kind, k) = match s {
            Start::Edge => (Self::OPEN, &[][..]),
            Start::Included(k) => (Self::INCLUDED, k),
            Start::Excluded(k) => (Self::EXCLUDED, k),
        };
        self.key
            .get_mut(..k.len())
            .ok_or(Error::Invalid("key too long"))?
            .copy_from_slice(k);
        self.kind = kind;
        self.len = k.len();
        Ok(())
    }

    pub(crate) fn start(&self) -> Start<'_> {
        let k = self.key.get(..self.len).unwrap_or_default();
        match self.kind {
            Self::INCLUDED => Start::Included(k),
            Self::EXCLUDED => Start::Excluded(k),
            _ => Start::Edge,
        }
    }

    /// Whether `key` lies inside this bound as the scan's end, which
    /// scans in direction `dir`.
    pub(crate) fn admits(&self, key: &[u8], dir: Direction) -> bool {
        let k = self.key.get(..self.len).unwrap_or_default();
        let c = key.cmp(k);
        let fwd = dir == Direction::Forward;
        match self.kind {
            Self::INCLUDED => c.is_eq() || (c.is_lt() == fwd),
            Self::EXCLUDED => !c.is_eq() && (c.is_lt() == fwd),
            _ => true,
        }
    }
}

/// One open cursor's state, allocated at open: the tree's own rows
/// through a writer cursor, the next of them read ahead (its value in
/// the engine's buffer for the slot, overflow pages read), and the
/// last key it yielded or passed, from which the write set is sought
/// anew each step, so that rows the transaction writes meanwhile are
/// seen.
pub(crate) struct Slot {
    /// 0 when free.
    pub(crate) id: u64,
    pub(crate) tree: u32,
    /// The tree's epoch in the write set when the cursor opened: a
    /// creation or drop since ends it.
    pub(crate) epoch: u32,
    pub(crate) dir: Direction,
    pub(crate) base: Cursor,
    pub(crate) base_done: bool,
    /// The tree's next row, read ahead: its key's and value's lengths.
    pub(crate) peek: Option<(usize, usize)>,
    pub(crate) peek_key: [u8; KEY_MAX],
    /// The bound it starts from, and the one it ends at.
    pub(crate) from: Edge,
    pub(crate) to: Edge,
    pub(crate) last: Option<usize>,
    pub(crate) last_key: [u8; KEY_MAX],
    /// It returned its end: it stays there.
    pub(crate) done: bool,
}

impl Slot {
    pub(crate) fn new() -> Result<Self, Error> {
        let edge = Edge {
            kind: Edge::OPEN,
            key: [0; KEY_MAX],
            len: 0,
        };
        Ok(Self {
            id: 0,
            tree: 0,
            epoch: 0,
            dir: Direction::Forward,
            base: Cursor::new(Root::EMPTY, Direction::Forward, Start::Edge)?,
            base_done: true,
            peek: None,
            peek_key: [0; KEY_MAX],
            from: edge,
            to: edge,
            last: None,
            last_key: [0; KEY_MAX],
            done: false,
        })
    }

    /// Where the write set is sought from: past the last key, or the
    /// starting bound.
    pub(crate) fn resume(&self) -> Start<'_> {
        match self.last {
            Some(n) => Start::Excluded(self.last_key.get(..n).unwrap_or_default()),
            None => self.from.start(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn edges_admit_by_direction() {
        let mut e = Slot::new().unwrap().to;
        let f = Direction::Forward;
        let r = Direction::Reverse;
        e.set(Start::Included(b"m")).unwrap();
        assert!(e.admits(b"a", f) && e.admits(b"m", f) && !e.admits(b"z", f));
        assert!(!e.admits(b"a", r) && e.admits(b"m", r) && e.admits(b"z", r));
        e.set(Start::Excluded(b"m")).unwrap();
        assert!(e.admits(b"a", f) && !e.admits(b"m", f) && !e.admits(b"z", f));
        assert!(!e.admits(b"a", r) && !e.admits(b"m", r) && e.admits(b"z", r));
        e.set(Start::Edge).unwrap();
        assert!(e.admits(b"a", f) && e.admits(b"z", r));
        assert!(e.set(Start::Included(&[0; KEY_MAX + 1])).is_err());
    }
}
