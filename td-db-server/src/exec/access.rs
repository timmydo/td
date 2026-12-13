//! What a statement reads through: a query a [`Snapshot`], a command
//! the writer's [`Tx`]. Both copy each row they reach into the
//! executor's buffers and count it as the engine does (DESIGN.md §12):
//! a get is a visit, a row a cursor yields is one, and so is its end.
//! A query's pages count a value's overflow pages beside its path.

use super::Fail;
use td_db::blob::BlobChange;
use td_db::btree::{Budget, Direction, Start, Step, VALUE_BUFFER};
use td_db::db::{Reader, SnapshotCursor, Tree};
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::page::overflow_pages;
use td_db::txn::{Stop, Tx, TxCursor, Write};

pub(crate) trait Access {
    type Cur;
    /// Copy `key`'s value in `tree` into `out`, its length; `None` if
    /// absent.
    fn get(&mut self, tree: u32, key: &[u8], out: &mut [u8]) -> Result<Option<usize>, Fail>;
    fn open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<Self::Cur, Fail>;
    /// The cursor's next row, copied; `None` at its end.
    fn next(
        &mut self,
        c: &mut Self::Cur,
        key: &mut [u8],
        value: &mut [u8],
    ) -> Result<Option<(usize, usize)>, Fail>;
    fn close(&mut self, c: Self::Cur);
    /// `now()`: the snapshot's or the group's clock.
    fn now_ms(&self) -> i64;
    /// Visits so far.
    fn visits(&self) -> u64;
    /// A put (`Some` value) or delete: only a command writes.
    fn write(&mut self, w: Write, tree: u32, key: &[u8], value: Option<&[u8]>) -> Result<(), Fail>;
    fn blob(&mut self, change: BlobChange) -> Result<(), Fail>;
    /// Append to the transaction's result.
    fn result(&mut self, bytes: &[u8]) -> Result<(), Fail>;
}

const READ_ONLY: Fail = Fail::Invalid("a query writes nothing");

fn copy(dst: &mut [u8], src: &[u8]) -> Result<usize, Fail> {
    dst.get_mut(..src.len())
        .ok_or(Fail::Invalid("a row past its buffer"))?
        .copy_from_slice(src);
    Ok(src.len())
}

/// A query's reads: a query's page through [`Snapshot::within`], an
/// export's or audit's through [`Snapshot::reader`].
///
/// [`Snapshot::within`]: td_db::db::Snapshot::within
/// [`Snapshot::reader`]: td_db::db::Snapshot::reader
pub(crate) struct SnapAccess<'s, 'd, S: Storage, C: Clock> {
    r: Reader<'s, 'd, S, C>,
    pub visits: u64,
    /// Storage reads left: the pages a cursor steps through, a get's
    /// tree height, and each value's overflow pages. Spent, the query
    /// is cut (`Fail::Reads`).
    pub pages: u64,
    /// Trees read so far, each root read once from the directory.
    trees: [Option<(u32, Tree)>; TREES],
}

/// Trees whose roots a query remembers; a query's lookups touch a few,
/// and one past these is looked up again.
const TREES: usize = 16;

impl<'s, 'd, S: Storage, C: Clock> SnapAccess<'s, 'd, S, C> {
    pub(crate) fn new(r: Reader<'s, 'd, S, C>, pages: u64) -> Self {
        Self {
            r,
            visits: 0,
            pages,
            trees: [None; TREES],
        }
    }

    /// Tree `id` of the snapshot; the directory's read is not charged.
    fn tree(&mut self, id: u32) -> Result<Tree, Fail> {
        if let Some((_, t)) = self.trees.iter().flatten().find(|(i, _)| *i == id) {
            return Ok(*t);
        }
        let t = self
            .r
            .tree(id)
            .map_err(store)?
            .ok_or(store(Error::Invalid("unknown tree")))?;
        if let Some(slot) = self.trees.iter_mut().find(|s| s.is_none()) {
            *slot = Some((id, t));
        }
        Ok(t)
    }
}

/// A snapshot cursor and the bound it stops at.
pub(crate) struct SnapCur<'s, 'd, S: Storage, C: Clock> {
    cursor: SnapshotCursor<'s, 'd, S, C>,
    dir: Direction,
    stop: [u8; KEY_MAX],
    stop_len: usize,
    /// 0 none, 1 included, 2 excluded.
    stop_kind: u8,
    done: bool,
}

impl<S: Storage, C: Clock> SnapCur<'_, '_, S, C> {
    fn admits(&self, key: &[u8]) -> bool {
        let k = self.stop.get(..self.stop_len).unwrap_or_default();
        let c = key.cmp(k);
        let fwd = self.dir == Direction::Forward;
        match self.stop_kind {
            1 => c.is_eq() || (c.is_lt() == fwd),
            2 => !c.is_eq() && (c.is_lt() == fwd),
            _ => true,
        }
    }
}

fn store(e: Error) -> Fail {
    Fail::Stop(Stop::Error(e))
}

/// A read's error: a value longer than the executor's buffer is the
/// statement's, as a copy into it says.
fn read(e: Error) -> Fail {
    if e == VALUE_BUFFER {
        Fail::Invalid("a row past its buffer")
    } else {
        store(e)
    }
}

impl<'s, 'd, S: Storage, C: Clock> Access for SnapAccess<'s, 'd, S, C> {
    type Cur = SnapCur<'s, 'd, S, C>;

    fn get(&mut self, tree: u32, key: &[u8], out: &mut [u8]) -> Result<Option<usize>, Fail> {
        let t = self.tree(tree)?;
        let h = u64::from(t.height()).max(1);
        self.pages = self.pages.checked_sub(h).ok_or(Fail::Reads)?;
        self.visits += 1;
        let got = self.r.get_into(&t, key, out).map_err(read)?;
        // Its overflow pages are read: the row is delivered, as a
        // cursor's is, and what they took spends the rest.
        if let Some(n) = got {
            let more = overflow_pages(key.len(), n) as u64;
            self.pages = self.pages.saturating_sub(more);
        }
        Ok(got)
    }

    fn open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<Self::Cur, Fail> {
        let (start, stop) = match dir {
            Direction::Forward => (lo, hi),
            Direction::Reverse => (hi, lo),
        };
        let t = self.tree(tree)?;
        let cursor = self.r.cursor(&t, dir, start).map_err(store)?;
        let mut c = SnapCur {
            cursor,
            dir,
            stop: [0; KEY_MAX],
            stop_len: 0,
            stop_kind: 0,
            done: false,
        };
        let (kind, k) = match stop {
            Start::Edge => (0, &[][..]),
            Start::Included(k) => (1, k),
            Start::Excluded(k) => (2, k),
        };
        c.stop_len = copy(&mut c.stop, k)?;
        c.stop_kind = kind;
        Ok(c)
    }

    fn next(
        &mut self,
        c: &mut Self::Cur,
        key: &mut [u8],
        value: &mut [u8],
    ) -> Result<Option<(usize, usize)>, Fail> {
        self.visits += 1;
        if c.done {
            return Ok(None);
        }
        let mut budget = Budget {
            rows: 1,
            pages: self.pages,
        };
        let mut got = None;
        let mut bad = false;
        // The value lands at the head of `value`; its overflow pages
        // come out of the budget.
        let step = c
            .cursor
            .next_into(&mut budget, value, |k, v| {
                match copy(key, k) {
                    Ok(kl) => got = Some((kl, v.len())),
                    Err(_) => bad = true,
                }
                false
            })
            .map_err(read)?;
        self.pages = budget.pages;
        if bad {
            return Err(Fail::Invalid("a row past its buffer"));
        }
        match got {
            Some((kl, vl)) if c.admits(key.get(..kl).unwrap_or_default()) => Ok(Some((kl, vl))),
            Some(_) => {
                c.done = true;
                Ok(None)
            }
            None if step == Step::Paused => Err(Fail::Reads),
            None => {
                c.done = true;
                Ok(None)
            }
        }
    }

    fn close(&mut self, _c: Self::Cur) {}

    fn now_ms(&self) -> i64 {
        self.r.snapshot().now_ms()
    }

    fn visits(&self) -> u64 {
        self.visits
    }

    fn write(&mut self, _: Write, _: u32, _: &[u8], _: Option<&[u8]>) -> Result<(), Fail> {
        Err(READ_ONLY)
    }

    fn blob(&mut self, _: BlobChange) -> Result<(), Fail> {
        Err(READ_ONLY)
    }

    fn result(&mut self, _: &[u8]) -> Result<(), Fail> {
        Err(READ_ONLY)
    }
}

/// A command's reads and writes; a row write goes through `hook` when
/// a migration is pending (DESIGN.md §15).
pub(crate) struct TxAccess<'a, 't> {
    pub tx: &'a mut Tx<'t>,
    pub visits: u64,
    pub hook: Option<&'a mut dyn Maintain>,
}

/// What maintains a pending migration's builds through an active
/// schema's command: each row write, and the transaction's end.
pub trait Maintain {
    /// The pending migration's source digest and the next tree id its
    /// Begin left, which the head must hold.
    fn pending(&self) -> (&[u8; 32], u32);
    /// A transaction begins: nothing carries over.
    fn begin(&mut self);
    /// Put (`Some`) or delete `key`'s row in table tree `tree`, and keep
    /// the builds of the row.
    fn row(
        &mut self,
        tx: &mut Tx<'_>,
        tree: u32,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(), Stop>;
    /// The transaction's statements are done: record what failed it.
    fn end(&mut self, tx: &mut Tx<'_>) -> Result<(), Stop>;
}

impl Access for TxAccess<'_, '_> {
    type Cur = TxCursor;

    fn get(&mut self, tree: u32, key: &[u8], out: &mut [u8]) -> Result<Option<usize>, Fail> {
        self.visits += 1;
        match self
            .tx
            .get(tree, key, |v| copy(out, v))
            .map_err(Fail::Stop)?
        {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    fn open(
        &mut self,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
    ) -> Result<TxCursor, Fail> {
        self.tx.cursor(tree, dir, lo, hi).map_err(Fail::Stop)
    }

    fn next(
        &mut self,
        c: &mut TxCursor,
        key: &mut [u8],
        value: &mut [u8],
    ) -> Result<Option<(usize, usize)>, Fail> {
        self.visits += 1;
        let r = self
            .tx
            .next(c, |k, v| Ok::<_, Fail>((copy(key, k)?, copy(value, v)?)))
            .map_err(Fail::Stop)?;
        match r {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    fn close(&mut self, c: TxCursor) {
        self.tx.close(c);
    }

    fn now_ms(&self) -> i64 {
        i64::try_from(self.tx.now_ms()).unwrap_or(i64::MAX)
    }

    fn visits(&self) -> u64 {
        self.visits
    }

    fn write(&mut self, w: Write, tree: u32, key: &[u8], value: Option<&[u8]>) -> Result<(), Fail> {
        match (&mut self.hook, w, value) {
            (Some(h), Write::Row, _) => h.row(self.tx, tree, key, value),
            (_, _, Some(v)) => self.tx.put(w, tree, key, v),
            (_, _, None) => self.tx.delete(w, tree, key),
        }
        .map_err(Fail::Stop)
    }

    fn blob(&mut self, change: BlobChange) -> Result<(), Fail> {
        self.tx.blob(change).map_err(Fail::Stop)
    }

    fn result(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        self.tx.result(bytes).map_err(Fail::Stop)
    }
}
