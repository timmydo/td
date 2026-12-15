//! A trigram index's counter and merge (DESIGN.md §14).
//!
//! The counter, under the number tree's empty key, holds the next
//! document number, the rows pending, the numbers postings hold and of
//! those the ones counted stale. A merge moves a slice of
//! pending rows, the oldest of the first scope in key order, into
//! postings in list order over as many steps as its bounds need: each
//! step rewrites the last block of each list it reaches once, keeping
//! every number it held and appending the slice's, and when every list
//! is done deletes the slice's pending parts. A deleted row's numbers
//! are vacuum's to drop. Its progress is a row under the counts tree's
//! empty key, so a step decides only from the group's state.

use super::access::{Access, TxAccess};
use super::postings::{self, BLOCK};
use super::vacuum::{VACUUM_KEY, VACUUM_MIN};
use super::{ExecError, Executor, Fail, IndexMeta, SLOT};
use std::cell::RefCell;
use td_db::btree::{Direction, Start};
use td_db::db::Snapshot;
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::key::{self, KEY_MAX};
use td_db::txn::{Program, Stop, Tx, Write};
use td_db_client::schema::IndexKind;
use td_db_plan::{
    COMMAND_VISITS_MAX, DELETE_LOG, LOG_MAX, PUT_LOG, TREE_OPS_MAX, TRIGRAM_MERGE_ABOVE,
};

/// Rows one slice takes: one bit each in a list's row set.
pub const MERGE_ROWS: usize = 64;
/// Units one step spends at most: a posting list rewritten, or a
/// finished slice's pending part deleted.
pub const MERGE_SLICE: u32 = 256;
/// The list overflow rows are merged into: past every trigram.
pub const OVERFLOW_LIST: u32 = 1 << 24;
/// A slice's progress once every list is merged.
pub(crate) const LISTS_DONE: u32 = u32::MAX;
/// A trigram index's scope, encoded, at most.
pub(crate) const SCOPE_MAX: usize = 128;
/// The pending part an overflow row holds instead of its trigrams.
pub(crate) const OVERFLOW_PART: u8 = 0xFF;
/// A posting block's or count's key: the scope, the list, a number.
pub(crate) const LIST_KEY: u64 = SCOPE_MAX as u64 + 8;

/// One list's rewrite at most: the last block found (a visit) and the
/// count (a get); the old block's key deleted, two blocks and the count
/// put.
const LIST_VISITS: u64 = 2;
const LIST_OPS: u64 = 4;
const LIST_LOG: u64 = (DELETE_LOG + LIST_KEY)
    + 2 * (PUT_LOG + LIST_KEY + 4 * BLOCK as u64)
    + (PUT_LOG + LIST_KEY - 4 + 4);
/// A pending part deleted: the cursor's next row after it is read
/// before the step may stop.
const PART_VISITS: u64 = 2;
const PART_LOG: u64 = DELETE_LOG + SCOPE_MAX as u64 + 5;
/// The step's last writes: the counter (a get and a put) and its
/// progress.
const TAIL_VISITS: u64 = 1;
const TAIL_OPS: u64 = 2;
const TAIL_LOG: u64 = (PUT_LOG + COUNTER) + (PUT_LOG + STATE_MAX as u64);
/// What a step leaves of the engine's bounds (DESIGN.md §12): the
/// catalog head's get, the visits a slice's rows take to read, and the
/// record's fixed bytes.
const READ_VISITS: u64 = (MERGE_ROWS as u64) * 4 + 2;
pub(crate) const VISITS: u64 = COMMAND_VISITS_MAX - READ_VISITS;
pub(crate) const OPS: u64 = TREE_OPS_MAX - 16;
pub(crate) const PAYLOAD: u64 = LOG_MAX - (64 << 10);

/// A slice's progress, encoded: the scope's length and bytes, the
/// numbers below `hi` it holds, the next list, the next row to finish,
/// its rows, the rows with no list left, and each row's number and the
/// part its next list starts in.
const STATE_MAX: usize = 1 + SCOPE_MAX + 4 + 4 + 1 + 1 + 8 + MERGE_ROWS * 5;

/// The counter's bytes: four big-endian `u32`s.
pub(crate) const COUNTER: u64 = 16;

/// The counter's value: the next number, the rows pending, the numbers
/// the index's posting blocks hold, and how many of those are counted
/// stale: a row deleted adds the lists a merge put it in, a vacuum
/// takes off what it drops (DESIGN.md §14).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counter {
    pub next: u32,
    pub pending: u32,
    pub total: u32,
    pub stale: u32,
}

impl Counter {
    fn decode(b: &[u8]) -> Option<Self> {
        let (c, rest) = b.as_chunks::<4>();
        let [n, p, t, s] = c else { return None };
        rest.is_empty().then_some(Self {
            next: u32::from_be_bytes(*n),
            pending: u32::from_be_bytes(*p),
            total: u32::from_be_bytes(*t),
            stale: u32::from_be_bytes(*s),
        })
    }

    pub fn encode(&self, out: &mut [u8]) -> Result<usize, Fail> {
        let d = out
            .get_mut(..COUNTER as usize)
            .ok_or(Fail::Invalid("a counter past its buffer"))?;
        let fields = [self.next, self.pending, self.total, self.stale];
        for (c, v) in d.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            *c = v.to_be_bytes();
        }
        Ok(COUNTER as usize)
    }

    /// `dropped` numbers gone from posting blocks and `added` merged
    /// in.
    pub fn rewritten(self, added: u64, dropped: u64) -> Result<Self, Fail> {
        let total = u64::from(self.total)
            .checked_add(added)
            .and_then(|t| t.checked_sub(dropped))
            .and_then(|t| u32::try_from(t).ok())
            .ok_or(Fail::Invalid("a trigram counter short of its postings"))?;
        let stale = u64::from(self.stale).saturating_sub(dropped);
        Ok(Self {
            total,
            stale: u32::try_from(stale).unwrap_or(u32::MAX),
            ..self
        })
    }
}

const SHAPE: Fail = Fail::Invalid("a trigram counter of another shape");
/// A pending key not exactly (scope, number, part): a merge (starting
/// a slice, reading its parts or finishing it), a delete and a search
/// refuse it.
pub(crate) const PENDING_KEY_SHAPE: Fail = Fail::Invalid("a pending key of another shape");
const PENDING_PART_SHAPE: Fail = Fail::Invalid("a pending part of another shape");

/// Pending part `part`'s trigrams `v`, as a merge, a delete and a
/// search take them: whole, at most [`BLOCK`], and none in an
/// [`OVERFLOW_PART`].
pub(crate) fn pending_part(part: u8, v: &[u8]) -> Result<&[[u8; 4]], Fail> {
    let (c, rest) = v.as_chunks::<4>();
    let shaped = if part == OVERFLOW_PART {
        v.is_empty()
    } else {
        rest.is_empty() && c.len() <= BLOCK
    };
    if shaped {
        Ok(c)
    } else {
        Err(PENDING_PART_SHAPE)
    }
}

/// The counter of the index whose number tree is `back`, read into
/// `buf`; none yet is zero of each.
pub(crate) fn read_counter<A: Access>(
    a: &mut A,
    back: u32,
    buf: &mut [u8],
) -> Result<Counter, Fail> {
    match a.get(back, &[], buf)? {
        None => Ok(Counter::default()),
        Some(16) => buf.get(..16).and_then(Counter::decode).ok_or(SHAPE),
        Some(_) => Err(SHAPE),
    }
}

/// A row of the slice under way, as its progress holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SliceRow {
    /// The slice's next list: every list below it holds the row's
    /// number, and at [`LISTS_DONE`] every list does.
    pub next: u32,
    /// The part the row's next list starts in: every part before it
    /// is whole and below `next`.
    pub part: u8,
    /// The row has no list left: every one of its lists holds it.
    pub done: bool,
}

/// Row `num` of `scope` in the slice under way in the index whose
/// counts tree is `counts`, read into `buf`; `None` when no slice holds
/// the row.
pub(crate) fn slice_row<A: Access>(
    a: &mut A,
    counts: u32,
    scope: &[u8],
    num: u32,
    buf: &mut [u8],
) -> Result<Option<SliceRow>, Fail> {
    let Some(n) = a.get(counts, &[], buf)? else {
        return Ok(None);
    };
    let s = buf.get(..n).and_then(Slice::decode).ok_or(STATE)?;
    if s.scope() != scope {
        return Ok(None);
    }
    let rows = s.rows.get(..s.n).ok_or(STATE)?;
    Ok(rows.iter().position(|r| r.0 == num).and_then(|i| {
        let (_, part) = *rows.get(i)?;
        let done = s.done & 1u64.checked_shl(u32::try_from(i).ok()?)? != 0;
        Some(SliceRow {
            next: s.t,
            part,
            done,
        })
    }))
}

/// A trigram index's pending rows, the numbers its postings hold and
/// those counted stale, and whether a merge or a vacuum pass is under
/// way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrigramState {
    pub pending: u32,
    pub merging: bool,
    pub total: u32,
    pub stale: u32,
    pub vacuuming: bool,
}

impl TrigramState {
    /// The writer runs merge steps between client groups while this
    /// holds: a slice is under way, or more than 256 rows pend.
    pub fn needs_merge(&self) -> bool {
        self.merging || self.pending > TRIGRAM_MERGE_ABOVE
    }

    /// The writer runs vacuum steps between client groups while this
    /// holds and no merge is needed: a pass is under way, or at least
    /// 960 numbers, and more than a quarter of the postings, are
    /// counted stale.
    pub fn needs_vacuum(&self) -> bool {
        self.vacuuming
            || (self.stale >= VACUUM_MIN && u64::from(self.stale) * 4 > u64::from(self.total))
    }
}

/// The program of one merge step of a trigram index: see
/// [`Executor::trigram_merge`].
pub struct Merge<'x, 's> {
    exec: RefCell<&'x mut Executor<'s>>,
    index: u32,
    slice: u32,
}

impl Program for Merge<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut exec = self
            .exec
            .try_borrow_mut()
            .map_err(|_| Stop::Error(Error::Invalid("the executor is running")))?;
        exec.current_in(tx, None)?;
        let mut a = TxAccess {
            tx,
            visits: 0,
            hook: None,
        };
        exec.merge_step(&mut a, self.index, self.slice)
            .map_err(super::stop)
    }
}

/// A slice in progress.
struct Slice {
    scope: [u8; SCOPE_MAX],
    slen: usize,
    hi: u32,
    /// The next list to merge, or [`LISTS_DONE`].
    t: u32,
    /// The first row whose pending parts are not yet deleted.
    fin: usize,
    n: usize,
    /// Rows with no list left to merge.
    done: u64,
    /// Each row's number and the part its next list starts in.
    rows: [(u32, u8); MERGE_ROWS],
}

impl Slice {
    fn scope(&self) -> &[u8] {
        self.scope.get(..self.slen).unwrap_or_default()
    }

    fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let mut w = Out { out, at: 0 };
        w.put(&[u8::try_from(self.slen).ok()?])?;
        w.put(self.scope())?;
        w.put(&self.hi.to_be_bytes())?;
        w.put(&self.t.to_be_bytes())?;
        w.put(&[u8::try_from(self.fin).ok()?, u8::try_from(self.n).ok()?])?;
        w.put(&self.done.to_be_bytes())?;
        for (num, hint) in self.rows.get(..self.n)? {
            w.put(&num.to_be_bytes())?;
            w.put(&[*hint])?;
        }
        Some(w.at)
    }

    fn decode(b: &[u8]) -> Option<Self> {
        let mut r = In { b, at: 0 };
        let slen = usize::from(r.u8()?);
        let mut scope = [0u8; SCOPE_MAX];
        scope.get_mut(..slen)?.copy_from_slice(r.take(slen)?);
        let hi = r.u32()?;
        let t = r.u32()?;
        let fin = usize::from(r.u8()?);
        let n = usize::from(r.u8()?);
        let done = u64::from_be_bytes(<[u8; 8]>::try_from(r.take(8)?).ok()?);
        if n > MERGE_ROWS || fin > n {
            return None;
        }
        let mut rows = [(0u32, 0u8); MERGE_ROWS];
        for slot in rows.get_mut(..n)? {
            *slot = (r.u32()?, r.u8()?);
        }
        (r.at == b.len()).then_some(Self {
            scope,
            slen,
            hi,
            t,
            fin,
            n,
            done,
            rows,
        })
    }
}

struct Out<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Out<'_> {
    fn put(&mut self, b: &[u8]) -> Option<()> {
        let end = self.at.checked_add(b.len())?;
        self.out.get_mut(self.at..end)?.copy_from_slice(b);
        self.at = end;
        Some(())
    }
}

struct In<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.b.get(self.at..end)?;
        self.at = end;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(<[u8; 4]>::try_from(self.take(4)?).ok()?))
    }
}

/// What a step has written, against the engine's bounds; visits are
/// the access's own count.
#[derive(Default)]
pub(crate) struct Spend {
    pub ops: u64,
    pub log: u64,
    pub units: u32,
    /// Numbers merged into postings, and dropped from them.
    pub added: u64,
    pub dropped: u64,
}

const STATE: Fail = Fail::Invalid("a trigram merge's progress of another shape");

fn bad() -> Fail {
    Fail::Invalid("a trigram merge the executor did not plan")
}

/// `a ++ b ++ c` into `out`; its length.
pub(crate) fn cat(out: &mut [u8], parts: &[&[u8]]) -> Result<usize, Fail> {
    let mut at = 0usize;
    for p in parts {
        let end = at.checked_add(p.len()).ok_or_else(bad)?;
        out.get_mut(at..end).ok_or_else(bad)?.copy_from_slice(p);
        at = end;
    }
    Ok(at)
}

/// `(list, rows)` pairs: a list and the slice rows holding it, a bit a
/// row.
type Batch = [(u32, u64); MERGE_SLICE as usize];

impl<'s> Executor<'s> {
    /// The pending rows of trigram index `index` (its declaration
    /// index) on `snap`, its postings' numbers and stale ones, and
    /// whether a merge or a vacuum pass is under way: three gets.
    pub fn trigram_state<S: Storage, C: Clock>(
        &self,
        snap: &Snapshot<'_, S, C>,
        index: u32,
    ) -> Result<TrigramState, ExecError> {
        self.current(snap)?;
        let ix = self.trigram(index).map_err(|_| NOT_TRIGRAM)?;
        let c = snap
            .get(ix.tree.saturating_add(1), &[], Counter::decode)
            .map_err(ExecError::Store)?;
        let c = match c {
            None => Counter::default(),
            Some(Some(c)) => c,
            Some(None) => return Err(ExecError::Invalid("a trigram counter of another shape")),
        };
        let counts = ix.tree.saturating_add(4);
        let under = |key: &[u8]| {
            snap.get(counts, key, |_| ())
                .map(|x| x.is_some())
                .map_err(ExecError::Store)
        };
        Ok(TrigramState {
            pending: c.pending,
            merging: under(&[])?,
            total: c.total,
            stale: c.stale,
            vacuuming: under(VACUUM_KEY)?,
        })
    }

    /// One merge step of trigram index `index`, as the program the
    /// writer runs between client groups while
    /// [`TrigramState::needs_merge`] holds. It spends at most `slice`
    /// units, 1 to [`MERGE_SLICE`]: a posting list rewritten, or a
    /// pending part deleted once the slice's lists are done; and stops
    /// short of any list or part whose worst case the engine's bounds
    /// no longer hold. On `ReadBudget`, `Budget` or `Footprint` the
    /// writer halves the slice down to one unit. The executor provides
    /// the scratch space.
    pub fn trigram_merge<'x>(&'x mut self, index: u32, slice: u32) -> Merge<'x, 's> {
        Merge {
            exec: RefCell::new(self),
            index,
            slice,
        }
    }

    pub(crate) fn trigram(&self, index: u32) -> Result<IndexMeta, Fail> {
        let ix = self.meta.index(index)?;
        if ix.kind != IndexKind::Trigram {
            return Err(Fail::Invalid("not a trigram index"));
        }
        Ok(ix)
    }

    fn merge_step<A: Access>(&mut self, a: &mut A, index: u32, slice: u32) -> Result<(), Fail> {
        let ix = self.trigram(index)?;
        let counts = ix.tree.saturating_add(4);
        let slice = slice.clamp(1, MERGE_SLICE);
        let mut sp = Spend::default();
        let stored = match a.get(counts, &[], &mut self.scr.part)? {
            Some(n) => Some(
                self.scr
                    .part
                    .get(..n)
                    .and_then(Slice::decode)
                    .ok_or(STATE)?,
            ),
            None => None,
        };
        let had = stored.is_some();
        let mut s = match stored {
            Some(s) => s,
            None => match self.start_slice(a, &ix)? {
                Some(s) => s,
                None => return Ok(()),
            },
        };
        if s.t != LISTS_DONE {
            self.merge_lists(a, &ix, &mut s, slice, &mut sp)?;
        }
        let mut finished = 0u32;
        if s.t == LISTS_DONE {
            finished = self.finish(a, &ix, &mut s, slice, &mut sp)?;
        }
        if finished > 0 || sp.added > 0 {
            let back = ix.tree.saturating_add(1);
            let c = read_counter(a, back, &mut self.scr.evalue)?;
            let less = Counter {
                pending: c
                    .pending
                    .checked_sub(finished)
                    .ok_or(Fail::Invalid("a trigram counter short of its rows"))?,
                ..c.rewritten(sp.added, 0)?
            };
            let n = less.encode(&mut self.scr.evalue)?;
            let v = self.scr.evalue.get(..n).ok_or_else(bad)?;
            a.write(Write::Entry, back, &[], Some(v))?;
        }
        if s.t == LISTS_DONE && s.fin == s.n {
            if had {
                a.write(Write::Entry, counts, &[], None)?;
            }
        } else {
            let n = s.encode(&mut self.scr.part).ok_or_else(bad)?;
            let v = self.scr.part.get(..n).ok_or_else(bad)?;
            a.write(Write::Entry, counts, &[], Some(v))?;
        }
        Ok(())
    }

    /// A new slice: the first scope in pending's key order, its oldest
    /// rows up to [`MERGE_ROWS`], each found by a cursor from past the
    /// one before, so a row's further parts are not read. The first
    /// key's scope is confirmed by its number's mapping, and each later
    /// key must be as long.
    fn start_slice<A: Access>(&mut self, a: &mut A, ix: &IndexMeta) -> Result<Option<Slice>, Fail> {
        let pending = ix.tree.saturating_add(2);
        let mut s = Slice {
            scope: [0; SCOPE_MAX],
            slen: 0,
            hi: 0,
            t: 0,
            fin: 0,
            n: 0,
            done: 0,
            rows: [(0, 0); MERGE_ROWS],
        };
        let mut lo = [0u8; KEY_MAX];
        let mut hi = [0u8; KEY_MAX];
        let mut lo_len = 0usize;
        let mut hi_len: Option<usize> = None;
        while s.n < MERGE_ROWS {
            let got = {
                let lo_b = lo.get(..lo_len).ok_or_else(bad)?;
                let lo_s = if s.n == 0 {
                    Start::Edge
                } else {
                    Start::Included(lo_b)
                };
                let hi_s = match (s.n, hi_len) {
                    (0, _) | (_, None) => Start::Edge,
                    (_, Some(n)) => Start::Excluded(hi.get(..n).ok_or_else(bad)?),
                };
                let mut cur = a.open(pending, Direction::Forward, lo_s, hi_s)?;
                let r = a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.part);
                a.close(cur);
                r?
            };
            let Some((kl, _)) = got else { break };
            let k = self.scr.ekey.get(..kl).ok_or_else(bad)?;
            let slen = kl.checked_sub(5).ok_or(PENDING_KEY_SHAPE)?;
            let num = k
                .get(slen..slen + 4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or_else(bad)?;
            if s.n > 0 && slen != s.slen {
                return Err(PENDING_KEY_SHAPE);
            }
            if s.n == 0 {
                if slen > SCOPE_MAX {
                    return Err(Fail::Invalid("a trigram scope past its bound"));
                }
                // The first key's length gives the scope: its number
                // mapped there, as every pending row's is, confirms it.
                let mapped = k.get(..slen + 4).ok_or_else(bad)?;
                if a.get(ix.tree, mapped, &mut self.scr.evalue)?.is_none() {
                    return Err(PENDING_KEY_SHAPE);
                }
                s.slen = slen;
                s.scope
                    .get_mut(..slen)
                    .ok_or_else(bad)?
                    .copy_from_slice(k.get(..slen).ok_or_else(bad)?);
                hi.get_mut(..slen)
                    .ok_or_else(bad)?
                    .copy_from_slice(s.scope());
                hi_len = key::prefix_end(hi.get_mut(..slen).ok_or_else(bad)?);
            }
            *s.rows.get_mut(s.n).ok_or_else(bad)? = (num, 0);
            s.n += 1;
            s.hi = num
                .checked_add(1)
                .ok_or(Fail::Invalid("trigram numbers spent"))?;
            lo_len = cat(&mut lo, &[s.scope(), &s.hi.to_be_bytes()])?;
        }
        Ok((s.n > 0).then_some(s))
    }

    /// Merge the slice's next lists: read each row's trigrams from its
    /// hinted part on, keeping the smallest `slice` lists at or past
    /// `s.t` with the rows holding each, then rewrite those lists in
    /// order while the bounds hold a list's worst case.
    fn merge_lists<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        s: &mut Slice,
        slice: u32,
        sp: &mut Spend,
    ) -> Result<(), Fail> {
        let pending = ix.tree.saturating_add(2);
        let cap = (slice as usize).min(MERGE_SLICE as usize);
        let mut batch: Batch = [(0, 0); MERGE_SLICE as usize];
        let mut tmp: Batch = [(0, 0); MERGE_SLICE as usize];
        let mut blen = 0usize;
        // Lists past the batch's last were left out.
        let mut capped = false;
        // Per row: the parts read and their last list, and whether its
        // cursor ended. A row reads its hinted part, the next, and only
        // if that is its last and short, the end: a part before its
        // last holds 960 lists, more than a batch, so the row stops
        // there.
        let mut seen = [[(0u8, 0u32); 3]; MERGE_ROWS];
        let mut nseen = [0usize; MERGE_ROWS];
        let mut ended = [false; MERGE_ROWS];
        let mut lo = [0u8; KEY_MAX];
        let mut hi = [0u8; KEY_MAX];
        for i in 0..s.n {
            let bit = 1u64 << i;
            if s.done & bit != 0 {
                continue;
            }
            let (num, hint) = *s.rows.get(i).ok_or_else(bad)?;
            let ll = cat(&mut lo, &[s.scope(), &num.to_be_bytes(), &[hint]])?;
            let pl = cat(&mut hi, &[s.scope(), &num.to_be_bytes()])?;
            let hl = key::prefix_end(hi.get_mut(..pl).ok_or_else(bad)?);
            let mut cur = {
                let l = Start::Included(lo.get(..ll).ok_or_else(bad)?);
                let h = match hl {
                    Some(n) => Start::Excluded(hi.get(..n).ok_or_else(bad)?),
                    None => Start::Edge,
                };
                a.open(pending, Direction::Forward, l, h)?
            };
            let r = (|| -> Result<(), Fail> {
                loop {
                    let Some((kl, vl)) =
                        a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.part)?
                    else {
                        *ended.get_mut(i).ok_or_else(bad)? = true;
                        return Ok(());
                    };
                    if kl != pl + 1 {
                        return Err(PENDING_KEY_SHAPE);
                    }
                    let part = *self.scr.ekey.get(pl).ok_or_else(bad)?;
                    let v = self.scr.part.get(..vl).ok_or_else(bad)?;
                    let c = pending_part(part, v)?;
                    // An overflow row's one part stands for its list.
                    let over = [OVERFLOW_LIST];
                    let mut nums = [0u32; BLOCK];
                    let vals: &[u32] = if part == OVERFLOW_PART {
                        &over
                    } else {
                        for (d, x) in nums.iter_mut().zip(c) {
                            *d = u32::from_be_bytes(*x);
                        }
                        nums.get(..c.len()).ok_or_else(bad)?
                    };
                    let Some(&last) = vals.last() else { continue };
                    let ns = nseen.get_mut(i).ok_or_else(bad)?;
                    *seen
                        .get_mut(i)
                        .and_then(|r| r.get_mut(*ns))
                        .ok_or(Fail::Invalid("a slice row read past three parts"))? = (part, last);
                    *ns += 1;
                    let from = vals.partition_point(|&x| x < s.t);
                    let run = vals.get(from..).unwrap_or_default();
                    let full_max = (blen == cap).then(|| batch.get(blen.wrapping_sub(1)));
                    if let (Some(Some(&(max, _))), Some(&first)) = (full_max, run.first()) {
                        if first > max {
                            capped = true;
                            return Ok(());
                        }
                    }
                    let (n, cut, left) = merge_run(&batch, blen, run, bit, cap, &mut tmp);
                    batch
                        .get_mut(..n)
                        .ok_or_else(bad)?
                        .copy_from_slice(tmp.get(..n).ok_or_else(bad)?);
                    blen = n;
                    capped |= cut;
                    // Its lists past the batch wait for a later step;
                    // with none left out, its next part may still hold
                    // lists below the batch's last, so it is read.
                    if left {
                        return Ok(());
                    }
                }
            })();
            a.close(cur);
            r?;
        }
        let t_cap = match (capped, batch.get(blen.wrapping_sub(1))) {
            (true, Some(&(max, _))) => max.checked_add(1).ok_or_else(bad)?,
            _ => LISTS_DONE,
        };
        let mut t_next = t_cap;
        for &(list, rows) in batch.get(..blen).ok_or_else(bad)? {
            let room = a.visits().saturating_add(LIST_VISITS + TAIL_VISITS) <= VISITS
                && sp.ops + LIST_OPS + TAIL_OPS <= OPS
                && sp.log + LIST_LOG + TAIL_LOG <= PAYLOAD
                && sp.units < slice;
            if !room {
                t_next = list;
                break;
            }
            self.merge_list(a, ix, s, list, rows, sp)?;
            sp.units += 1;
        }
        // Each row's next list starts in the first part read whose last
        // reaches it; a row with none left is done.
        for i in 0..s.n {
            let bit = 1u64 << i;
            if s.done & bit != 0 {
                continue;
            }
            let ns = *nseen.get(i).ok_or_else(bad)?;
            let parts = seen.get(i).and_then(|r| r.get(..ns)).ok_or_else(bad)?;
            match parts.iter().find(|(_, last)| *last >= t_next) {
                Some(&(p, _)) => {
                    if let Some(r) = s.rows.get_mut(i) {
                        r.1 = p;
                    }
                }
                None if *ended.get(i).ok_or_else(bad)? || t_next == LISTS_DONE => s.done |= bit,
                None => {
                    if let (Some(r), Some(&(p, _))) = (s.rows.get_mut(i), parts.last()) {
                        r.1 = p;
                    }
                }
            }
        }
        s.t = t_next;
        Ok(())
    }

    /// Rewrite list `list` of the slice's scope with the numbers of the
    /// rows in `rows`: its last block's numbers, a deleted row's among
    /// them, then the new ones, in one block or, past [`BLOCK`], two;
    /// and its count.
    fn merge_list<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        s: &Slice,
        list: u32,
        rows: u64,
        sp: &mut Spend,
    ) -> Result<(), Fail> {
        let postings = ix.tree.saturating_add(3);
        let counts = ix.tree.saturating_add(4);
        let mut prefix = [0u8; KEY_MAX];
        let pl = cat(&mut prefix, &[s.scope(), &list.to_be_bytes()])?;
        let mut end = prefix;
        let el = key::prefix_end(end.get_mut(..pl).ok_or_else(bad)?);
        // The last block: the one a reverse cursor meets first.
        let found = {
            let lo = Start::Included(prefix.get(..pl).ok_or_else(bad)?);
            let hi = match el {
                Some(n) => Start::Excluded(end.get(..n).ok_or_else(bad)?),
                None => Start::Edge,
            };
            let mut cur = a.open(postings, Direction::Reverse, lo, hi)?;
            let r = a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.part);
            a.close(cur);
            r?
        };
        let (old, merged) = {
            let (old, rest) = self.scr.blocks.split_at_mut_checked(SLOT).ok_or_else(bad)?;
            (old, rest.get_mut(..SLOT).ok_or_else(bad)?)
        };
        let mut old_key = [0u8; KEY_MAX];
        let (old_len, old_first) = match found {
            Some((kl, vl)) => {
                old_key
                    .get_mut(..kl)
                    .ok_or_else(bad)?
                    .copy_from_slice(self.scr.ekey.get(..kl).ok_or_else(bad)?);
                let v = self.scr.part.get(..vl).ok_or_else(bad)?;
                let n = postings::decode(v, old)
                    .ok_or(Fail::Invalid("a posting block of another shape"))?;
                (n, Some(kl))
            }
            None => (0, None),
        };
        // The slice's numbers come after every number merged before in
        // this scope; a union keeps the block sorted and distinct.
        let mut news = [0u32; MERGE_ROWS];
        let mut nn = 0usize;
        for (i, &(num, _)) in s.rows.get(..s.n).ok_or_else(bad)?.iter().enumerate() {
            if rows & (1u64 << i) != 0 {
                *news.get_mut(nn).ok_or_else(bad)? = num;
                nn += 1;
            }
        }
        let total = union(
            old.get(..old_len).ok_or_else(bad)?,
            news.get(..nn).ok_or_else(bad)?,
            merged,
        )
        .ok_or_else(bad)?;
        let merged = merged.get(..total).ok_or_else(bad)?;
        let first = *merged.first().ok_or_else(bad)?;
        sp.added += nn as u64;
        // The old key goes when its block's first number changed.
        if let Some(kl) = old_first {
            let mut nk = [0u8; KEY_MAX];
            let nl = cat(
                &mut nk,
                &[prefix.get(..pl).ok_or_else(bad)?, &first.to_be_bytes()],
            )?;
            if old_key.get(..kl) != nk.get(..nl) {
                let k = old_key.get(..kl).ok_or_else(bad)?;
                a.write(Write::Entry, postings, k, None)?;
                sp.ops += 1;
                sp.log += DELETE_LOG + kl as u64;
            }
        }
        for chunk in merged.chunks(BLOCK) {
            let head = *chunk.first().ok_or_else(bad)?;
            let mut bk = [0u8; KEY_MAX];
            let bl = cat(
                &mut bk,
                &[prefix.get(..pl).ok_or_else(bad)?, &head.to_be_bytes()],
            )?;
            let vl = postings::encode(chunk, &mut self.scr.part).ok_or_else(bad)?;
            let k = bk.get(..bl).ok_or_else(bad)?;
            let v = self.scr.part.get(..vl).ok_or_else(bad)?;
            a.write(Write::Entry, postings, k, Some(v))?;
            sp.ops += 1;
            sp.log += PUT_LOG + (bl + vl) as u64;
        }
        // The count: the numbers its blocks hold, stale ones included
        // until a vacuum drops them.
        let key = prefix.get(..pl).ok_or_else(bad)?;
        let had = match a.get(counts, key, &mut self.scr.evalue)? {
            None => 0,
            Some(4) => self
                .scr
                .evalue
                .get(..4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or_else(bad)?,
            Some(_) => return Err(Fail::Invalid("a trigram count of another shape")),
        };
        let now = u64::from(had)
            .checked_sub(old_len as u64)
            .and_then(|x| x.checked_add(total as u64))
            .and_then(|x| u32::try_from(x).ok())
            .ok_or(Fail::Invalid("a trigram count short of its blocks"))?;
        a.write(Write::Entry, counts, key, Some(&now.to_be_bytes()))?;
        sp.ops += 1;
        sp.log += PUT_LOG + pl as u64 + 4;
        Ok(())
    }

    /// Delete the finished slice's pending parts, row by row from
    /// `s.fin`, while the step's units and bounds hold one more part;
    /// the rows whose last part this step deleted.
    fn finish<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        s: &mut Slice,
        slice: u32,
        sp: &mut Spend,
    ) -> Result<u32, Fail> {
        let pending = ix.tree.saturating_add(2);
        let mut finished = 0u32;
        let mut lo = [0u8; KEY_MAX];
        let mut hi = [0u8; KEY_MAX];
        while s.fin < s.n {
            let (num, _) = *s.rows.get(s.fin).ok_or_else(bad)?;
            let ll = cat(&mut lo, &[s.scope(), &num.to_be_bytes()])?;
            hi.get_mut(..ll)
                .ok_or_else(bad)?
                .copy_from_slice(lo.get(..ll).ok_or_else(bad)?);
            let hl = key::prefix_end(hi.get_mut(..ll).ok_or_else(bad)?);
            let mut cur = {
                let l = Start::Included(lo.get(..ll).ok_or_else(bad)?);
                let h = match hl {
                    Some(n) => Start::Excluded(hi.get(..n).ok_or_else(bad)?),
                    None => Start::Edge,
                };
                a.open(pending, Direction::Forward, l, h)?
            };
            let mut deleted = false;
            let r = (|| -> Result<bool, Fail> {
                loop {
                    let Some((kl, _)) = a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.part)?
                    else {
                        return Ok(true);
                    };
                    // Its key is (scope, number, part), so PART_LOG holds
                    // its delete.
                    if kl != ll + 1 {
                        return Err(PENDING_KEY_SHAPE);
                    }
                    // A part deleted is followed by the cursor's next
                    // step, which says whether it was the row's last.
                    let room = a.visits().saturating_add(PART_VISITS + TAIL_VISITS) <= VISITS
                        && sp.ops + 1 + TAIL_OPS <= OPS
                        && sp.log + PART_LOG + TAIL_LOG <= PAYLOAD
                        && sp.units < slice;
                    if !room {
                        return Ok(false);
                    }
                    let k = self.scr.ekey.get(..kl).ok_or_else(bad)?;
                    a.write(Write::Entry, pending, k, None)?;
                    sp.ops += 1;
                    sp.log += DELETE_LOG + kl as u64;
                    sp.units += 1;
                    deleted = true;
                }
            })();
            a.close(cur);
            if !r? {
                break;
            }
            if deleted {
                finished += 1;
            }
            s.fin += 1;
        }
        Ok(finished)
    }
}

const NOT_TRIGRAM: ExecError = ExecError::Invalid("not a trigram index");

/// Merge the sorted, distinct `run` of one row (bit `bit`) into the
/// first `n` of `batch`, by list, into `out`, keeping the smallest
/// `cap` lists; its length, whether any list was left out, and whether
/// any of the run's was.
fn merge_run(
    batch: &Batch,
    n: usize,
    run: &[u32],
    bit: u64,
    cap: usize,
    out: &mut Batch,
) -> (usize, bool, bool) {
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    let b = batch.get(..n).unwrap_or_default();
    loop {
        let x = b.get(i);
        let y = run.get(j);
        if k == cap {
            return (k, x.is_some() || y.is_some(), y.is_some());
        }
        let item = match (x, y) {
            (None, None) => break,
            (Some(&(l, r)), None) => {
                i += 1;
                (l, r)
            }
            (None, Some(&t)) => {
                j += 1;
                (t, bit)
            }
            (Some(&(l, r)), Some(&t)) => {
                if l < t {
                    i += 1;
                    (l, r)
                } else if t < l {
                    j += 1;
                    (t, bit)
                } else {
                    i += 1;
                    j += 1;
                    (l, r | bit)
                }
            }
        };
        if let Some(o) = out.get_mut(k) {
            *o = item;
        }
        k += 1;
    }
    (k, false, false)
}

/// The sorted union of `a` and `b`, both sorted and distinct, into
/// `out`; its length, `None` past `out`.
fn union(a: &[u32], b: &[u32], out: &mut [u32]) -> Option<usize> {
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    loop {
        let v = match (a.get(i), b.get(j)) {
            (None, None) => return Some(k),
            (Some(&x), None) => {
                i += 1;
                x
            }
            (None, Some(&y)) => {
                j += 1;
                y
            }
            (Some(&x), Some(&y)) => {
                i += usize::from(x <= y);
                j += usize::from(y <= x);
                x.min(y)
            }
        };
        *out.get_mut(k)? = v;
        k += 1;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_slice_round_trips() {
        let mut s = Slice {
            scope: [0; SCOPE_MAX],
            slen: SCOPE_MAX,
            hi: 99,
            t: 0x1234,
            fin: 3,
            n: MERGE_ROWS,
            done: 0xF0F0,
            rows: [(0, 0); MERGE_ROWS],
        };
        s.scope.fill(7);
        for (i, r) in s.rows.iter_mut().enumerate() {
            *r = (i as u32 * 3, (i % 70) as u8);
        }
        let mut buf = [0u8; STATE_MAX];
        let n = s.encode(&mut buf).unwrap();
        assert_eq!(n, STATE_MAX);
        let d = Slice::decode(&buf[..n]).unwrap();
        assert_eq!(
            (d.slen, d.hi, d.t, d.fin, d.n, d.done),
            (s.slen, s.hi, s.t, s.fin, s.n, s.done)
        );
        assert_eq!(d.rows, s.rows);
        assert!(Slice::decode(&buf[..n - 1]).is_none());
        assert!(s.encode(&mut buf[..n - 1]).is_none());
    }

    #[test]
    fn a_run_merges_capped() {
        let mut b: Batch = [(0, 0); MERGE_SLICE as usize];
        let mut out: Batch = [(0, 0); MERGE_SLICE as usize];
        b[0] = (2, 1);
        b[1] = (5, 1);
        let r = merge_run(&b, 2, &[1, 5, 9], 2, 3, &mut out);
        assert_eq!(r, (3, true, true));
        assert_eq!(&out[..3], &[(1, 2), (2, 1), (5, 3)]);
        let r = merge_run(&b, 2, &[1, 5, 9], 2, 8, &mut out);
        assert_eq!(r, (4, false, false));
        // The run placed whole, the batch's last left out.
        let r = merge_run(&b, 2, &[1], 2, 2, &mut out);
        assert_eq!(r, (2, true, false));
        assert_eq!(&out[..2], &[(1, 2), (2, 1)]);
        // Exactly full: nothing left out.
        let r = merge_run(&b, 2, &[1], 2, 3, &mut out);
        assert_eq!(r, (3, false, false));
        let mut u = [0u32; 4];
        assert_eq!(union(&[1, 3], &[2, 3, 4], &mut u), Some(4));
        assert_eq!(u, [1, 2, 3, 4]);
        assert_eq!(union(&[1, 3], &[2, 4, 5], &mut u), None);
    }

    #[test]
    fn a_whole_slice_fits_the_engines_bounds() {
        // A rewrite reads no number's mapping: a full slice of lists'
        // worst cases, or of parts', is within every bound, so only
        // the slice and the storage reads end a step.
        // Before its units the room check counts the visits already
        // spent: the progress, the counter and each row's parts and end
        // (`READ_VISITS`), a new slice's cursor a row and its first
        // row's number mapping, and the cursor end of each row
        // finishing finds deleted.
        let units = u64::from(MERGE_SLICE);
        let before = READ_VISITS + 2 * MERGE_ROWS as u64 + 1;
        assert!(before + units * LIST_VISITS.max(PART_VISITS) + TAIL_VISITS <= VISITS);
        assert!(units * (LIST_OPS + 1) + TAIL_OPS <= OPS);
        assert!(units * LIST_LOG.max(PART_LOG) + TAIL_LOG <= PAYLOAD);
    }
}
