//! A trigram index's vacuum (DESIGN.md §14).
//!
//! A merge rewrites only a list's last block, so the numbers of rows
//! deleted after their merge stay in full blocks. A vacuum pass walks
//! the postings tree from its start to its end, a block a unit, from a
//! cursor kept under the counts tree's key `[0]`: it drops each number
//! no longer mapped, and a block left under half full takes the blocks
//! after it in the list while both are under half full, one block keyed
//! by its first. Each list's count and the counter's totals follow what
//! it drops. A pass ends at the tree's end; the next begins at its
//! start.
//!
//! A step reads its blocks with one cursor and writes each block only
//! once the cursor has passed it, so no write of its own lies ahead of
//! the cursor: each block read is exactly one visit, as the engine
//! counts them (DESIGN.md §12), and the step's spending is its own
//! count.

use super::access::{Access, TxAccess};
use super::merge::{cat, read_counter, Spend, COUNTER, LIST_KEY, OPS, PAYLOAD, VISITS};
use super::postings::{self, BLOCK};
use super::{Executor, Fail, IndexMeta, SLOT};
use std::cell::RefCell;
use td_db::btree::{Direction, Start};
use td_db::error::Error;
use td_db::key::KEY_MAX;
use td_db::txn::{Program, Stop, Tx, Write};
use td_db_plan::{DELETE_LOG, PUT_LOG};

/// Blocks one step takes from its cursor at most.
pub const VACUUM_SLICE: u32 = 256;
/// Numbers counted stale below which no pass is due: a block's worth.
pub const VACUUM_MIN: u32 = BLOCK as u32;
/// The pass's cursor, under the counts tree: no count's key is a byte.
pub(crate) const VACUUM_KEY: &[u8] = &[0];
/// A block under this many numbers may take its successor.
const HALF: usize = BLOCK / 2;
/// A block written: its old key deleted, its numbers put.
const BLOCK_LOG: u64 = (DELETE_LOG + LIST_KEY) + (PUT_LOG + LIST_KEY + 4 * BLOCK as u64);
/// One block read at most: the cursor's visit, each of its numbers'
/// mappings (a get each) and its list's count; its key deleted, the
/// count put, and the block held before it written.
const READ_VISITS: u64 = 1 + BLOCK as u64 + 1;
const READ_OPS: u64 = 4;
const READ_LOG: u64 = (DELETE_LOG + LIST_KEY) + (PUT_LOG + LIST_KEY) + BLOCK_LOG;
/// The step's last: the counter (a get and a put), the cursor's row, a
/// flag and a key, and the block held last written.
const TAIL_VISITS: u64 = 1;
const TAIL_OPS: u64 = 4;
const TAIL_LOG: u64 = (PUT_LOG + COUNTER) + (PUT_LOG + 2 + KEY_MAX as u64) + BLOCK_LOG;

const PROGRESS: Fail = Fail::Invalid("a trigram vacuum's cursor of another shape");
const SHAPE: Fail = Fail::Invalid("a posting block of another shape");

fn bad() -> Fail {
    Fail::Invalid("a trigram vacuum the executor did not plan")
}

/// The program of one vacuum step of a trigram index: see
/// [`Executor::trigram_vacuum`].
pub struct Vacuum<'x, 's> {
    exec: RefCell<&'x mut Executor<'s>>,
    index: u32,
    slice: u32,
}

impl Program for Vacuum<'_, '_> {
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
        exec.vacuum_step(&mut a, self.index, self.slice)
            .map_err(super::stop)
    }
}

/// A key and its length.
#[derive(Clone, Copy)]
struct Key {
    b: [u8; KEY_MAX],
    len: usize,
}

impl Key {
    const NONE: Self = Self {
        b: [0; KEY_MAX],
        len: 0,
    };

    fn of(k: &[u8]) -> Result<Self, Fail> {
        let mut b = [0u8; KEY_MAX];
        b.get_mut(..k.len()).ok_or_else(bad)?.copy_from_slice(k);
        Ok(Self { b, len: k.len() })
    }

    fn get(&self) -> Result<&[u8], Fail> {
        self.b.get(..self.len).ok_or_else(bad)
    }
}

/// The block read last that may still take its successor: its key as
/// read, its list's prefix length, the scratch slot its numbers kept
/// are in, their count, and whether it differs from what was read.
#[derive(Clone, Copy)]
struct Held {
    key: Key,
    pl: usize,
    slot: usize,
    n: usize,
    dirty: bool,
}

/// What a step's walk reached.
struct Walk {
    held: Option<Held>,
    last: Key,
    reads: u32,
    ended: bool,
}

impl<'s> Executor<'s> {
    /// One vacuum step of trigram index `index`, as the program the
    /// writer runs between client groups while
    /// [`TrigramState::needs_vacuum`](super::TrigramState::needs_vacuum)
    /// holds and no merge is needed. It takes at most `slice` blocks, 1
    /// to [`VACUUM_SLICE`], from the pass's cursor, and stops short of
    /// any whose worst case the engine's bounds no longer hold. Its
    /// scratch is the executor's own.
    pub fn trigram_vacuum<'x>(&'x mut self, index: u32, slice: u32) -> Vacuum<'x, 's> {
        Vacuum {
            exec: RefCell::new(self),
            index,
            slice,
        }
    }

    fn vacuum_step<A: Access>(&mut self, a: &mut A, index: u32, slice: u32) -> Result<(), Fail> {
        let ix = self.trigram(index)?;
        let postings = ix.tree.saturating_add(3);
        let counts = ix.tree.saturating_add(4);
        let slice = slice.clamp(1, VACUUM_SLICE);
        // From the tree's start, or the cursor's key: at it, a block
        // the step before left under half full, read again with its
        // successor; past it, else.
        let (from, inclusive) = match a.get(counts, VACUUM_KEY, &mut self.scr.part)? {
            Some(n) => {
                let p = self.scr.part.get(..n).ok_or_else(bad)?;
                let (&flag, k) = p.split_first().ok_or(PROGRESS)?;
                if flag > 1 || k.is_empty() || k.len() > KEY_MAX {
                    return Err(PROGRESS);
                }
                (Some(Key::of(k)?), flag == 1)
            }
            None => (None, false),
        };
        let mut sp = Spend::default();
        let walk = {
            let lo = match &from {
                None => Start::Edge,
                Some(k) if inclusive => Start::Included(k.get()?),
                Some(k) => Start::Excluded(k.get()?),
            };
            let mut c = a.open(postings, Direction::Forward, lo, Start::Edge)?;
            let r = self.vacuum_walk(a, &ix, &mut c, inclusive, slice, &mut sp);
            a.close(c);
            r?
        };
        // The block held last is written now the cursor is closed.
        let mut nk = Key::NONE;
        let mut under = false;
        if let Some(h) = walk.held {
            nk = self.vacuum_flush(a, postings, &h, &mut sp)?;
            under = h.n < HALF;
        }
        if sp.dropped > 0 {
            let back = ix.tree.saturating_add(1);
            let c = read_counter(a, back, &mut self.scr.evalue)?;
            let n = c.rewritten(0, sp.dropped)?.encode(&mut self.scr.evalue)?;
            let v = self.scr.evalue.get(..n).ok_or_else(bad)?;
            a.write(Write::Entry, back, &[], Some(v))?;
        }
        if walk.ended {
            if from.is_some() {
                a.write(Write::Entry, counts, VACUUM_KEY, None)?;
            }
            return Ok(());
        }
        let (key, flag) = match (walk.reads, from) {
            (0, Some(k)) => (k, inclusive),
            (0, None) => return Ok(()),
            _ if under => (nk, true),
            // Past the last read, and the held block if its key grew.
            _ => (
                std::cmp::max_by(walk.last, nk, |x, y| {
                    x.b.get(..x.len).cmp(&y.b.get(..y.len))
                }),
                false,
            ),
        };
        let n = cat(&mut self.scr.part, &[&[u8::from(flag)], key.get()?])?;
        let v = self.scr.part.get(..n).ok_or_else(bad)?;
        a.write(Write::Entry, counts, VACUUM_KEY, Some(v))?;
        Ok(())
    }

    /// The step's blocks, read by `c` while its slice and the engine's
    /// bounds hold one more; the first read again, if `again`, no unit.
    fn vacuum_walk<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        c: &mut A::Cur,
        again: bool,
        slice: u32,
        sp: &mut Spend,
    ) -> Result<Walk, Fail> {
        let postings = ix.tree.saturating_add(3);
        let mut w = Walk {
            held: None,
            last: Key::NONE,
            reads: 0,
            ended: false,
        };
        loop {
            let unit = !(again && w.reads == 0);
            if unit && sp.units >= slice {
                return Ok(w);
            }
            let room = a.visits().saturating_add(READ_VISITS + TAIL_VISITS) <= VISITS
                && sp.ops + READ_OPS + TAIL_OPS <= OPS
                && sp.log + READ_LOG + TAIL_LOG <= PAYLOAD;
            if !room {
                return Ok(w);
            }
            let Some((kl, vl)) = a.next(c, &mut self.scr.ekey, &mut self.scr.part)? else {
                w.ended = true;
                return Ok(w);
            };
            w.reads += 1;
            sp.units += u32::from(unit);
            w.last = Key::of(self.scr.ekey.get(..kl).ok_or_else(bad)?)?;
            // Into the slot the held block is not in.
            let slot = w.held.map_or(0, |h| 1 - h.slot);
            let nx = {
                let v = self.scr.part.get(..vl).ok_or_else(bad)?;
                let out = self
                    .scr
                    .blocks
                    .get_mut(slot * SLOT..(slot + 1) * SLOT)
                    .ok_or_else(bad)?;
                match postings::decode(v, out) {
                    Some(n) if n > 0 => n,
                    _ => return Err(SHAPE),
                }
            };
            // Scope, list, first number.
            let pl = kl.checked_sub(4).ok_or(SHAPE)?;
            let sl = pl.checked_sub(4).ok_or(SHAPE)?;
            let key = w.last;
            let k = key.get()?;
            let lx = self.vacuum_live(a, ix, k.get(..sl).ok_or_else(bad)?, slot, nx)?;
            let dropped = (nx - lx) as u64;
            if dropped > 0 {
                self.vacuum_count(a, ix, k.get(..pl).ok_or_else(bad)?, dropped, sp)?;
                sp.dropped += dropped;
            }
            if lx == 0 {
                self.vacuum_delete(a, postings, k, sp)?;
                continue;
            }
            if let Some(h) = w.held.as_mut() {
                let same = h.pl == pl && h.key.get()?.get(..pl) == k.get(..pl);
                if same && h.n < HALF && lx < HALF {
                    // Its numbers after the held block's, both slots of
                    // the first two.
                    let (s0, s1) = self.scr.blocks.split_at_mut_checked(SLOT).ok_or_else(bad)?;
                    let (dst, src) = if h.slot == 0 { (s0, s1) } else { (s1, s0) };
                    dst.get_mut(h.n..h.n + lx)
                        .ok_or_else(bad)?
                        .copy_from_slice(src.get(..lx).ok_or_else(bad)?);
                    h.n += lx;
                    h.dirty = true;
                    self.vacuum_delete(a, postings, k, sp)?;
                    continue;
                }
            }
            if let Some(h) = w.held.take() {
                self.vacuum_flush(a, postings, &h, sp)?;
            }
            w.held = Some(Held {
                key,
                pl,
                slot,
                n: lx,
                dirty: lx < nx,
            });
        }
    }

    /// Slot `slot`'s first `n` numbers still mapped in `scope`, kept in
    /// place; their count.
    fn vacuum_live<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        scope: &[u8],
        slot: usize,
        n: usize,
    ) -> Result<usize, Fail> {
        let mut k = 0usize;
        let mut mk = [0u8; KEY_MAX];
        for i in 0..n {
            let x = *self.scr.blocks.get(slot * SLOT + i).ok_or_else(bad)?;
            let ml = cat(&mut mk, &[scope, &x.to_be_bytes()])?;
            let key = mk.get(..ml).ok_or_else(bad)?;
            if a.get(ix.tree, key, &mut self.scr.rbuf)?.is_some() {
                *self.scr.blocks.get_mut(slot * SLOT + k).ok_or_else(bad)? = x;
                k += 1;
            }
        }
        Ok(k)
    }

    /// The held block written if it differs from what was read, keyed
    /// by its first number in place of its old key; that key.
    fn vacuum_flush<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        h: &Held,
        sp: &mut Spend,
    ) -> Result<Key, Fail> {
        let old = h.key.get()?;
        if !h.dirty {
            return Ok(h.key);
        }
        let nums = self
            .scr
            .blocks
            .get(h.slot * SLOT..h.slot * SLOT + h.n)
            .ok_or_else(bad)?;
        let first = *nums.first().ok_or_else(bad)?;
        let mut key = Key::NONE;
        key.len = cat(
            &mut key.b,
            &[old.get(..h.pl).ok_or_else(bad)?, &first.to_be_bytes()],
        )?;
        let vl = postings::encode(nums, &mut self.scr.part).ok_or_else(bad)?;
        let k = key.get()?;
        if k != old {
            self.vacuum_delete(a, tree, old, sp)?;
        }
        let v = self.scr.part.get(..vl).ok_or_else(bad)?;
        a.write(Write::Entry, tree, k, Some(v))?;
        sp.ops += 1;
        sp.log += PUT_LOG + (key.len + vl) as u64;
        Ok(key)
    }

    fn vacuum_delete<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        key: &[u8],
        sp: &mut Spend,
    ) -> Result<(), Fail> {
        a.write(Write::Entry, tree, key, None)?;
        sp.ops += 1;
        sp.log += DELETE_LOG + key.len() as u64;
        Ok(())
    }

    /// The list `prefix`'s count less `dropped`; gone at zero, as its
    /// blocks are.
    fn vacuum_count<A: Access>(
        &mut self,
        a: &mut A,
        ix: &IndexMeta,
        prefix: &[u8],
        dropped: u64,
        sp: &mut Spend,
    ) -> Result<(), Fail> {
        let counts = ix.tree.saturating_add(4);
        let had = match a.get(counts, prefix, &mut self.scr.evalue)? {
            Some(4) => self
                .scr
                .evalue
                .get(..4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or_else(bad)?,
            _ => return Err(Fail::Invalid("a trigram count of another shape")),
        };
        let now = u64::from(had)
            .checked_sub(dropped)
            .and_then(|x| u32::try_from(x).ok())
            .ok_or(Fail::Invalid("a trigram count short of its blocks"))?;
        if now == 0 {
            return self.vacuum_delete(a, counts, prefix, sp);
        }
        a.write(Write::Entry, counts, prefix, Some(&now.to_be_bytes()))?;
        sp.ops += 1;
        sp.log += PUT_LOG + prefix.len() as u64 + 4;
        Ok(())
    }
}
