//! `contains` through a trigram index (DESIGN.md §14).
//!
//! Candidates come in ascending document number from three sources
//! merged: the intersection of the four rarest of the term's posting
//! lists, ranked by their counts; the overflow list; and the pending
//! rows of the scope, each tested against the term's trigram set. A
//! number two sources give is one candidate. A term without a trigram
//! walks the scope's number mapping: every row is a candidate.
//!
//! The intersection runs a window at a time: each list is brought to a
//! block holding its first number at or past the window's start, the
//! start leaps to the largest of those, and the window ends at the
//! smallest last number the held blocks share; their parts in it are
//! intersected in memory. A list far denser than the rarest is brought
//! there by seeking, a block found by a reverse cursor from the number;
//! others step to their next block.
//!
//! Each block, part or map entry read and each candidate is a unit of
//! the walk's `scan`. Before each, the walk's position is noted as the
//! number below which every source has nothing left to give, so a cut
//! resumes exactly: every number at or below it was judged.

use super::access::Access;
use super::lookup::{sort_u32, trigram, Walk};
use super::merge::{pending_part, OVERFLOW_LIST, OVERFLOW_PART, PENDING_KEY_SHAPE, SCOPE_MAX};
use super::postings::{self, GALLOP_RATIO};
use super::resume::inclusive;
use super::value::{Loc, V};
use super::{Buf, Ctx, Executor, Fail, SLOT};
use std::cmp::Ordering;
use td_db::btree::{Direction, Start};
use td_db::key::{self, KEY_COLUMNS, KEY_MAX};
use td_db_plan::{trigram_term_max, KeyValue, TRIGRAM_RANK_MAX};

/// A pending part's key: a scope of at most 128 bytes, the number and
/// the part.
pub(crate) const PENDING_KEY: usize = 160;
/// Posting lists a search intersects; their blocks' slots come first
/// in the executor's scratch, then the candidates', then the overflow
/// list's.
const LISTS: usize = 4;
const CAND: usize = LISTS;
const OVER: usize = LISTS + 1;
/// Past every number: a source with nothing left.
const INF: u64 = 1 << 32;

fn bad() -> Fail {
    Fail::Invalid("a trigram search the planner did not plan")
}

/// A posting list read a block at a time.
#[derive(Clone, Copy, Debug, Default)]
struct List {
    id: u32,
    /// The numbers its held block has in its slot.
    len: usize,
    have: bool,
    /// No block follows the held one.
    end: bool,
    /// Far denser than the rarest: found by seeking.
    seek: bool,
}

/// A trigram search's state, the walk's.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Tri {
    /// The term's sorted distinct trigrams, big endian, in the arena.
    term: Buf,
    nterm: usize,
    /// The scope's encoded key and room for a number after it.
    sbuf: Buf,
    scope: usize,
    /// The index's first tree.
    tree: u32,
    ended: bool,
    ranked: bool,
    /// A term without a trigram: the map walk.
    map_walk: bool,
    /// Every number below this is judged, and noted as the position.
    noted: u64,
    /// Pending: a part read ahead of its number's group, in the
    /// register's entry buffers; the next candidate; every candidate
    /// below `qfront` given; the cursor ended.
    held: Option<(usize, usize)>,
    qhead: Option<u32>,
    qfront: u64,
    qend: bool,
    qdone: bool,
    /// Postings: the lists, candidates in their slot from `cpos` to
    /// `cand`, and every candidate below `pfront` found.
    lists: [List; LISTS],
    k: usize,
    cand: usize,
    cpos: usize,
    pfront: u64,
    pdone: bool,
    /// The overflow list.
    over: List,
    ohead: Option<u32>,
    ofront: u64,
    odone: bool,
}

impl Tri {
    pub(crate) fn end(&mut self) {
        self.ended = true;
    }

    fn new(term: Buf, nterm: usize, sbuf: Buf, scope: usize, tree: u32, start: u64) -> Self {
        Self {
            term,
            nterm,
            sbuf,
            scope,
            tree,
            ended: false,
            ranked: false,
            map_walk: nterm == 0,
            noted: start,
            held: None,
            qhead: None,
            qfront: start,
            qend: false,
            qdone: false,
            lists: [List::default(); LISTS],
            k: 0,
            cand: 0,
            cpos: 0,
            pfront: start,
            pdone: false,
            over: List::default(),
            ohead: None,
            ofront: start,
            odone: false,
        }
    }

    fn list(&self, j: usize) -> List {
        if j == OVER {
            self.over
        } else {
            self.lists.get(j).copied().unwrap_or_default()
        }
    }

    fn set_list(&mut self, j: usize, l: List) {
        if j == OVER {
            self.over = l;
        } else if let Some(x) = self.lists.get_mut(j) {
            *x = l;
        }
    }
}

/// `parts` concatenated into `out`; its length.
fn cat(out: &mut [u8], parts: &[&[u8]]) -> Result<usize, Fail> {
    let mut at = 0usize;
    for p in parts {
        let end = at.checked_add(p.len()).ok_or_else(bad)?;
        out.get_mut(at..end).ok_or_else(bad)?.copy_from_slice(p);
        at = end;
    }
    Ok(at)
}

impl Executor<'_> {
    pub(crate) fn trigram_open<A: Access>(
        &mut self,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        index: u32,
        term: u32,
        a: &mut A,
    ) -> Result<(), Fail> {
        let ix = self.meta.index(index)?;
        // The scope, fixed by equality.
        let mut vals = [V::Null; KEY_COLUMNS];
        let mut n = 0usize;
        let mut null = false;
        for k in w.l.fixed.ids() {
            let part = *self.p.keys().get(k as usize).ok_or_else(bad)?;
            let KeyValue::One(p) = part.value else {
                return Err(bad());
            };
            let v = self.eval(a, cx, p)?;
            null |= v == V::Null;
            *vals.get_mut(n).ok_or_else(bad)? = v;
            n += 1;
        }
        let none = |term: Buf| {
            let mut t = Tri::new(term, 0, Buf::default(), 0, ix.tree, 0);
            t.ended = true;
            t
        };
        // A null term or scope matches nothing.
        let term_bytes = match self.eval(a, cx, term)? {
            V::Text(l) | V::Bytes(l) if !null => l,
            _ => {
                w.tri = Some(none(Buf::default()));
                return Ok(());
            }
        };
        let bound = self
            .s
            .exprs()
            .get(
                self.p
                    .programs()
                    .get(term as usize)
                    .map_or(u32::MAX, |p| p.expr) as usize,
            )
            .map_or(0, |e| trigram_term_max(e.ty));
        let bound = usize::try_from(bound).map_err(|_| bad())?;
        let buf = self.carve(bound.checked_mul(4).ok_or_else(bad)?)?;
        let nterm = self.term_trigrams(cx, term_bytes, buf)?;
        let slen = {
            let (m, scr, meta) = self.mem_scr(cx);
            let cols = meta.cols(ix.parts);
            super::lookup::encode_key(&m, cols, vals.get(..n).ok_or_else(bad)?, &mut scr.kbuf)?
        };
        // The scope in a buffer of its own, as it may be wider than the
        // table's key, with room for a number after it.
        let sbuf = self.carve(SCOPE_MAX + 4)?;
        if slen + 4 > sbuf.cap {
            return Err(Fail::Invalid("a trigram scope past its bound"));
        }
        let src = self.scr.kbuf.get(..slen).ok_or_else(bad)?;
        self.st
            .arena
            .get_mut(sbuf.at..sbuf.at + slen)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        // From the continuation's number again, or past it.
        let start = match w.resume {
            Some(rp) => {
                let num = cx
                    .resume
                    .get(rp.off..rp.off + rp.len)
                    .and_then(|k| <[u8; 4]>::try_from(k).ok())
                    .ok_or(Fail::Invalid("a continuation of another query"))?;
                u64::from(u32::from_be_bytes(num)) + u64::from(!inclusive(rp.mode))
            }
            None => 0,
        };
        let mut t = Tri::new(buf, nterm, sbuf, slen, ix.tree, start);
        if start >= INF {
            t.ended = true;
            w.tri = Some(t);
            return Ok(());
        }
        // The pending parts, or for a term without a trigram the number
        // mapping, from the scope's first number not yet judged.
        let mut lo = [0u8; KEY_MAX];
        let mut hi = [0u8; KEY_MAX];
        let scope = self.st.arena.get(sbuf.at..sbuf.at + slen).ok_or_else(bad)?;
        let ll = cat(&mut lo, &[scope, &(start as u32).to_be_bytes()])?;
        let hl = cat(&mut hi, &[scope])?;
        let hl = key::prefix_end(hi.get_mut(..hl).ok_or_else(bad)?);
        let tree = if t.map_walk {
            ix.tree
        } else {
            ix.tree.saturating_add(2)
        };
        let h = match hl {
            Some(n) => Start::Excluded(hi.get(..n).ok_or_else(bad)?),
            None => Start::Edge,
        };
        let cur = a.open(
            tree,
            Direction::Forward,
            Start::Included(lo.get(..ll).ok_or_else(bad)?),
            h,
        )?;
        w.cur = Some(cur);
        w.tri = Some(t);
        Ok(())
    }

    /// The term's trigrams, sorted and distinct, into `buf`; the count.
    /// A term past the bound `buf` was carved for is refused: the arena
    /// past `buf` is another buffer's.
    fn term_trigrams(&mut self, cx: &Ctx<'_>, term: Loc, buf: Buf) -> Result<usize, Fail> {
        let n = (term.len as usize).saturating_sub(2);
        if n.checked_mul(4).is_none_or(|b| b > buf.cap) {
            return Err(Fail::Invalid("a contains term past its type's bound"));
        }
        for i in 0..n {
            let t = {
                let m = self.mem(cx);
                let b = m.bytes(term)?;
                trigram(b.get(i..i + 3).ok_or_else(bad)?)
            };
            self.st
                .arena
                .get_mut(buf.at + 4 * i..buf.at + 4 * i + 4)
                .ok_or_else(bad)?
                .copy_from_slice(&t.to_be_bytes());
        }
        let slice = self
            .st
            .arena
            .get_mut(buf.at..buf.at + 4 * n)
            .ok_or_else(bad)?;
        Ok(sort_u32(slice, n))
    }

    pub(crate) fn trigram_step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
    ) -> Result<bool, Fail> {
        let mut t = w.tri.ok_or_else(bad)?;
        let r = self.search(a, cx, w, &mut t);
        w.tri = Some(t);
        match r {
            Ok(true) => Ok(true),
            Ok(false) => {
                self.end(a, w);
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// The next candidate the residuals admit, its row in the walk's
    /// register; false at the end, the `limit`, or a cut.
    fn search<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        t: &mut Tri,
    ) -> Result<bool, Fail> {
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        loop {
            if t.ended || (w.l.limit > 0 && w.rows >= u64::from(w.l.limit)) {
                t.ended = true;
                return Ok(false);
            }
            let x = if t.map_walk {
                // Every mapped number of the scope, its primary key
                // the mapping's value.
                if !self.unit(cx, w, t)? {
                    return Ok(false);
                }
                let got = {
                    let (k, v) = super::lookup::rw_rw(&mut self.st.arena, r.buf.ekey, r.buf.key)?;
                    let cur = w.cur.as_mut().ok_or_else(bad)?;
                    a.next(cur, k, v)?
                };
                let Some((kl, vl)) = got else {
                    t.ended = true;
                    return Ok(false);
                };
                let num = self.key_number(r.buf.ekey, kl, t.scope)?;
                t.qfront = u64::from(num) + 1;
                if let Some(reg) = self.st.regs.get_mut(w.reg) {
                    reg.buf.key.len = vl;
                }
                num
            } else {
                if !t.ranked {
                    self.rank(a, t)?;
                }
                // Each source's next candidate, or the number below which
                // it has none and past which it has not looked.
                let p = if t.pdone {
                    (INF, true)
                } else if t.cpos < t.cand {
                    (u64::from(self.number(CAND, t.cpos)?), true)
                } else {
                    (t.pfront, false)
                };
                let o = match (t.odone, t.ohead) {
                    (true, _) => (INF, true),
                    (false, Some(h)) => (u64::from(h), true),
                    (false, None) => (t.ofront, false),
                };
                let q = match (t.qdone, t.qhead) {
                    (true, _) => (INF, true),
                    (false, Some(h)) => (u64::from(h), true),
                    (false, None) => (t.qfront, false),
                };
                let ready = [p, o, q]
                    .iter()
                    .filter(|s| s.1)
                    .fold(INF, |m, s| m.min(s.0));
                // A source that has not looked as far as the smallest
                // candidate looks first, the one furthest behind.
                let behind = [p, o, q]
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.1 && s.0 <= ready)
                    .min_by_key(|(_, s)| s.0)
                    .map(|(i, _)| i);
                if let Some(i) = behind {
                    let more = match i {
                        0 => self.p_step(a, cx, w, t)?,
                        1 => self.o_step(a, cx, w, t)?,
                        _ => self.q_step(a, cx, w, t)?,
                    };
                    if !more {
                        return Ok(false);
                    }
                    continue;
                }
                let (p, o, q) = (p.0, o.0, q.0);
                let x = ready;
                if x >= INF {
                    t.ended = true;
                    return Ok(false);
                }
                // The candidate is a unit, its number's get its visit.
                if !self.unit(cx, w, t)? {
                    return Ok(false);
                }
                let x32 = u32::try_from(x).map_err(|_| bad())?;
                if p == x {
                    t.cpos += 1;
                }
                if o == x {
                    t.ohead = None;
                    t.ofront = x + 1;
                }
                if q == x {
                    t.qhead = None;
                    t.qfront = x + 1;
                }
                // Its primary key; a number no longer mapped is a
                // deleted row's, stale in a block.
                let mk = {
                    let scope = self
                        .st
                        .arena
                        .get(t.sbuf.at..t.sbuf.at + t.scope)
                        .ok_or_else(bad)?;
                    cat(&mut self.scr.ekey, &[scope, &x32.to_be_bytes()])?
                };
                let found = {
                    let k = self.scr.ekey.get(..mk).ok_or_else(bad)?;
                    let out = self
                        .st
                        .arena
                        .get_mut(r.buf.key.at..r.buf.key.at + r.buf.key.cap)
                        .ok_or_else(bad)?;
                    a.get(t.tree, k, out)?
                };
                let Some(klen) = found else { continue };
                if let Some(reg) = self.st.regs.get_mut(w.reg) {
                    reg.buf.key.len = klen;
                }
                x32
            };
            let klen = self.st.regs.get(w.reg).ok_or_else(bad)?.buf.key.len;
            let got = {
                let (k, row) =
                    super::lookup::ro_rw(&mut self.st.arena, (r.buf.key.at, klen), r.buf.row)?;
                a.get(w.table_tree, k, row)?
            };
            let vl = got.ok_or(Fail::Invalid("a trigram document without its row"))?;
            if let Some(reg) = self.st.regs.get_mut(w.reg) {
                reg.buf.row.len = vl;
            }
            // Read whole once its row is: a cut before resumes at it.
            if let Some(j) = w.place {
                self.note_read(cx, w, j, 4, Some(x.to_be_bytes()))?;
            }
            t.noted = u64::from(x) + 1;
            self.load(w.reg)?;
            let pass = self.residuals(a, cx, w)?;
            // An `exists` the residual ran may have cut the query,
            // which then judges no further candidate.
            if cx.query && self.st.partial {
                return Ok(false);
            }
            if !pass {
                continue;
            }
            w.yielded();
            return Ok(true);
        }
    }

    /// The number in key `b` of `len` bytes after the scope.
    fn key_number(&self, b: Buf, len: usize, scope: usize) -> Result<u32, Fail> {
        let k = self.st.arena.get(b.at..b.at + len).ok_or_else(bad)?;
        k.get(scope..scope + 4)
            .and_then(|n| <[u8; 4]>::try_from(n).ok())
            .map(u32::from_be_bytes)
            .ok_or_else(bad)
    }

    /// Number `i` of slot `j`.
    fn number(&self, j: usize, i: usize) -> Result<u32, Fail> {
        self.scr.blocks.get(j * SLOT + i).copied().ok_or_else(bad)
    }

    /// The numbers list `j`'s held block has.
    fn held_block(&self, j: usize, len: usize) -> Result<&[u32], Fail> {
        self.scr
            .blocks
            .get(j * SLOT..j * SLOT + len)
            .ok_or_else(bad)
    }

    /// One unit of the walk's `scan`, its position noted first; false
    /// if the scan is spent and the query cut.
    fn unit<C>(&mut self, cx: &Ctx<'_>, w: &mut Walk<C>, t: &mut Tri) -> Result<bool, Fail> {
        let safe = if t.map_walk {
            t.qfront
        } else {
            let p = if t.pdone {
                INF
            } else if t.cpos < t.cand {
                u64::from(self.number(CAND, t.cpos)?)
            } else {
                t.pfront
            };
            let o = if t.odone {
                INF
            } else {
                t.ohead.map_or(t.ofront, u64::from)
            };
            let q = if t.qdone {
                INF
            } else {
                t.qhead.map_or(t.qfront, u64::from)
            };
            p.min(o).min(q)
        };
        if safe > t.noted && safe < INF {
            if let Some(j) = w.place {
                let past = u32::try_from(safe - 1).map_err(|_| bad())?;
                self.note_read(cx, w, j, 4, Some(past.to_be_bytes()))?;
            }
            t.noted = safe;
        }
        self.visit(cx, w)
    }

    /// A count of the scope's list `id`: the numbers its blocks hold.
    fn count<A: Access>(&mut self, a: &mut A, t: &Tri, id: u32) -> Result<u32, Fail> {
        let mut k = [0u8; KEY_MAX];
        let scope = self
            .st
            .arena
            .get(t.sbuf.at..t.sbuf.at + t.scope)
            .ok_or_else(bad)?;
        let kl = cat(&mut k, &[scope, &id.to_be_bytes()])?;
        let key = k.get(..kl).ok_or_else(bad)?;
        match a.get(t.tree.saturating_add(4), key, &mut self.scr.evalue)? {
            None => Ok(0),
            Some(4) => self
                .scr
                .evalue
                .get(..4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or_else(bad),
            Some(_) => Err(Fail::Invalid("a trigram count of another shape")),
        }
    }

    /// Rank the term's lists by count and keep the four rarest; a list
    /// none holds empties the intersection. A term of more distinct
    /// trigrams than [`TRIGRAM_RANK_MAX`] ranks that many, spread evenly
    /// over its sorted set: the rarest of a subset still give every
    /// row holding the term.
    fn rank<A: Access>(&mut self, a: &mut A, t: &mut Tri) -> Result<(), Fail> {
        let mut top = [(0u32, 0u32); LISTS];
        let mut n = 0usize;
        let most = TRIGRAM_RANK_MAX as usize;
        for r in 0..t.nterm.min(most) {
            let i = if t.nterm <= most {
                r
            } else {
                r * t.nterm / most
            };
            let at = t.term.at + 4 * i;
            let id = self
                .st
                .arena
                .get(at..at + 4)
                .and_then(|b| <[u8; 4]>::try_from(b).ok())
                .map(u32::from_be_bytes)
                .ok_or_else(bad)?;
            let c = self.count(a, t, id)?;
            // Kept in (count, list) order, the four smallest.
            let item = (c, id);
            let pos = if n < LISTS {
                n
            } else if top.last().is_some_and(|&p| item < p) {
                LISTS - 1
            } else {
                continue;
            };
            if let Some(d) = top.get_mut(pos) {
                *d = item;
            }
            n = (n + 1).min(LISTS);
            let mut j = pos;
            while j > 0 {
                let (p, q) = match (top.get(j - 1), top.get(j)) {
                    (Some(&p), Some(&q)) => (p, q),
                    _ => return Err(bad()),
                };
                if q >= p {
                    break;
                }
                *top.get_mut(j - 1).ok_or_else(bad)? = q;
                *top.get_mut(j).ok_or_else(bad)? = p;
                j -= 1;
            }
        }
        t.k = n;
        let rarest = u64::from(top.first().map_or(0, |x| x.0));
        for (l, &(count, id)) in t.lists.iter_mut().zip(top.iter()).take(n) {
            *l = List {
                id,
                seek: u64::from(count) > rarest.saturating_mul(GALLOP_RATIO as u64),
                ..List::default()
            };
        }
        t.pdone = n == 0 || rarest == 0;
        let oc = self.count(a, t, OVERFLOW_LIST)?;
        t.over = List {
            id: OVERFLOW_LIST,
            ..List::default()
        };
        t.odone = oc == 0;
        t.ranked = true;
        Ok(())
    }

    /// Read one block of list `j` with a fresh cursor into its slot;
    /// its numbers' count, `None` if the cursor found none.
    fn read_block<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        dir: Direction,
        lo: Start<'_>,
        hi: Start<'_>,
        j: usize,
    ) -> Result<Option<usize>, Fail> {
        let mut cur = a.open(tree, dir, lo, hi)?;
        let got = a.next(&mut cur, &mut self.scr.evalue, &mut self.scr.part);
        a.close(cur);
        let Some((_, vl)) = got? else {
            return Ok(None);
        };
        let v = self.scr.part.get(..vl).ok_or_else(bad)?;
        let slot = self
            .scr
            .blocks
            .get_mut(j * SLOT..(j + 1) * SLOT)
            .ok_or_else(bad)?;
        match postings::decode(v, slot) {
            Some(n) if n > 0 => Ok(Some(n)),
            _ => Err(Fail::Invalid("a posting block of another shape")),
        }
    }

    /// Hold list `j`'s block with its first number at or past `x`:
    /// whether it has one, `None` if the scan is spent.
    fn fetch<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        t: &mut Tri,
        j: usize,
        x: u32,
    ) -> Result<Option<bool>, Fail> {
        let mut l = t.list(j);
        let last = |s: &Self, l: &List| -> Result<u32, Fail> {
            s.held_block(j, l.len)?.last().copied().ok_or_else(bad)
        };
        if l.have && last(self, &l)? >= x {
            return Ok(Some(true));
        }
        if l.have && l.end {
            return Ok(Some(false));
        }
        let tree = t.tree.saturating_add(3);
        let mut prefix = [0u8; KEY_MAX];
        let pl = {
            let scope = self
                .st
                .arena
                .get(t.sbuf.at..t.sbuf.at + t.scope)
                .ok_or_else(bad)?;
            cat(&mut prefix, &[scope, &l.id.to_be_bytes()])?
        };
        let mut end = prefix;
        let el = key::prefix_end(end.get_mut(..pl).ok_or_else(bad)?);
        let mut at = [0u8; KEY_MAX];
        let pre = prefix.get(..pl).ok_or_else(bad)?;
        if l.have && !l.seek {
            // The block after the one held.
            if !self.unit(cx, w, t)? {
                return Ok(None);
            }
            let first = *self.held_block(j, l.len)?.first().ok_or_else(bad)?;
            let al = cat(&mut at, &[pre, &first.to_be_bytes()])?;
            let lo = Start::Excluded(at.get(..al).ok_or_else(bad)?);
            let hi = match el {
                Some(n) => Start::Excluded(end.get(..n).ok_or_else(bad)?),
                None => Start::Edge,
            };
            match self.read_block(a, tree, Direction::Forward, lo, hi, j)? {
                Some(n) => {
                    l.len = n;
                    t.set_list(j, l);
                    if last(self, &l)? >= x {
                        return Ok(Some(true));
                    }
                }
                None => {
                    l.end = true;
                    t.set_list(j, l);
                    return Ok(Some(false));
                }
            }
        }
        // The last block starting at or before `x`, which holds it if
        // the list does; else the first block after.
        if !self.unit(cx, w, t)? {
            return Ok(None);
        }
        let al = cat(&mut at, &[pre, &x.to_be_bytes()])?;
        let found = {
            let lo = Start::Included(pre);
            let hi = Start::Included(at.get(..al).ok_or_else(bad)?);
            self.read_block(a, tree, Direction::Reverse, lo, hi, j)?
        };
        if let Some(n) = found {
            l.len = n;
            l.have = true;
            l.end = false;
            t.set_list(j, l);
            if last(self, &l)? >= x {
                return Ok(Some(true));
            }
        }
        if !self.unit(cx, w, t)? {
            return Ok(None);
        }
        let after = {
            let lo = Start::Excluded(at.get(..al).ok_or_else(bad)?);
            let hi = match el {
                Some(n) => Start::Excluded(end.get(..n).ok_or_else(bad)?),
                None => Start::Edge,
            };
            self.read_block(a, tree, Direction::Forward, lo, hi, j)?
        };
        match after {
            Some(n) => {
                l.len = n;
                l.have = true;
                l.end = false;
                t.set_list(j, l);
                Ok(Some(true))
            }
            None => {
                l.end = true;
                t.set_list(j, l);
                Ok(Some(false))
            }
        }
    }

    /// Postings' next window of candidates; false on a cut.
    fn p_step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        t: &mut Tri,
    ) -> Result<bool, Fail> {
        {
            if t.pfront >= INF {
                t.pdone = true;
                return Ok(true);
            }
            let mut x = u32::try_from(t.pfront).map_err(|_| bad())?;
            // Leap: each list's first number at or past the start, the
            // start the largest of them, until all hold a block past it.
            loop {
                let mut moved = false;
                for j in 0..t.k {
                    match self.fetch(a, cx, w, t, j, x)? {
                        None => return Ok(false),
                        Some(false) => {
                            t.pdone = true;
                            return Ok(true);
                        }
                        Some(true) => {}
                    }
                    let b = self.held_block(j, t.list(j).len)?;
                    let h = *b.get(postings::seek(b, 0, x)).ok_or_else(bad)?;
                    if h > x {
                        x = h;
                        moved = true;
                        t.pfront = u64::from(x);
                    }
                }
                if !moved {
                    break;
                }
            }
            // The window: to the smallest last number held.
            let mut hi = u32::MAX;
            for j in 0..t.k {
                let b = self.held_block(j, t.list(j).len)?;
                hi = hi.min(*b.last().ok_or_else(bad)?);
            }
            let mut span = [(0usize, 0usize); LISTS];
            for (j, s) in span.iter_mut().enumerate().take(t.k) {
                let b = self.held_block(j, t.list(j).len)?;
                let from = postings::seek(b, 0, x);
                let to = from + b.get(from..).map_or(0, |r| r.partition_point(|&y| y <= hi));
                *s = (j * SLOT + from, to - from);
            }
            // Smallest first: the candidates shrink as they go.
            let mut order = [0usize, 1, 2, 3];
            let order = order.get_mut(..t.k).ok_or_else(bad)?;
            order.sort_unstable_by_key(|&j| span.get(j).map_or(0, |s| s.1));
            let (lists, rest) = self
                .scr
                .blocks
                .split_at_mut_checked(LISTS * SLOT)
                .ok_or_else(bad)?;
            let cand = rest.get_mut(..SLOT).ok_or_else(bad)?;
            let mut n = 0usize;
            for (i, &j) in order.iter().enumerate() {
                let (at, len) = *span.get(j).ok_or_else(bad)?;
                let s = lists.get(at..at + len).ok_or_else(bad)?;
                if i == 0 {
                    cand.get_mut(..len).ok_or_else(bad)?.copy_from_slice(s);
                    n = len;
                } else {
                    n = postings::intersect(cand, n, s);
                }
            }
            t.cand = n;
            t.cpos = 0;
            t.pfront = u64::from(hi) + 1;
        }
        Ok(true)
    }

    /// The overflow list's next number; false on a cut.
    fn o_step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        t: &mut Tri,
    ) -> Result<bool, Fail> {
        if !t.odone && t.ohead.is_none() {
            if t.ofront >= INF {
                t.odone = true;
                return Ok(true);
            }
            let x = u32::try_from(t.ofront).map_err(|_| bad())?;
            match self.fetch(a, cx, w, t, OVER, x)? {
                None => return Ok(false),
                Some(false) => t.odone = true,
                Some(true) => {
                    let b = self.held_block(OVER, t.over.len)?;
                    t.ohead = Some(*b.get(postings::seek(b, 0, x)).ok_or_else(bad)?);
                }
            }
        }
        Ok(true)
    }

    /// Pending's next number judged: a candidate if its parts hold all
    /// the term's trigrams or it is an overflow row; false on a cut.
    fn q_step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        t: &mut Tri,
    ) -> Result<bool, Fail> {
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        if !t.qdone && t.qhead.is_none() {
            if t.qend && t.held.is_none() {
                t.qdone = true;
                return Ok(true);
            }
            let mut matched = 0usize;
            let mut failed = false;
            let mut overflow = false;
            let mut number: Option<u32> = None;
            loop {
                let row = match t.held.take() {
                    Some(h) => Some(h),
                    None if t.qend => None,
                    None => {
                        if !self.unit(cx, w, t)? {
                            return Ok(false);
                        }
                        let (k, v) =
                            super::lookup::rw_rw(&mut self.st.arena, r.buf.ekey, r.buf.evalue)?;
                        let cur = w.cur.as_mut().ok_or_else(bad)?;
                        a.next(cur, k, v)?
                    }
                };
                let Some((kl, vl)) = row else {
                    t.qend = true;
                    break;
                };
                if kl != t.scope + 5 {
                    return Err(PENDING_KEY_SHAPE);
                }
                let num = self.key_number(r.buf.ekey, kl, t.scope)?;
                match number {
                    None => number = Some(num),
                    // The next number's first part waits in the buffers.
                    Some(n) if n != num => {
                        t.held = Some((kl, vl));
                        break;
                    }
                    Some(_) => {}
                }
                let k = self
                    .st
                    .arena
                    .get(r.buf.ekey.at..r.buf.ekey.at + kl)
                    .ok_or_else(bad)?;
                let part = *k.get(t.scope + 4).ok_or_else(bad)?;
                let v = self
                    .st
                    .arena
                    .get(r.buf.evalue.at..r.buf.evalue.at + vl)
                    .ok_or_else(bad)?;
                let chunks = pending_part(part, v)?;
                if part == OVERFLOW_PART {
                    overflow = true;
                    continue;
                }
                if failed {
                    continue;
                }
                let term = self
                    .st
                    .arena
                    .get(t.term.at..t.term.at + 4 * t.nterm)
                    .ok_or_else(bad)?;
                // Both sorted: a document trigram past the term's next
                // means the document lacks it.
                for chunk in chunks {
                    let Some(want) = term.get(4 * matched..4 * matched + 4) else {
                        break;
                    };
                    match chunk.as_slice().cmp(want) {
                        Ordering::Less => {}
                        Ordering::Equal => matched += 1,
                        Ordering::Greater => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            let Some(num) = number else {
                t.qdone = true;
                return Ok(true);
            };
            if overflow || (!failed && matched == t.nterm) {
                t.qhead = Some(num);
            } else {
                t.qfront = u64::from(num) + 1;
            }
        }
        Ok(true)
    }
}
