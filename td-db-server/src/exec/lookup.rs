//! Lookups (DESIGN.md §13, rules 1 to 6): a register's buffers, the
//! fixed prefix's probes encoded, sorted and deduplicated, each probe's
//! range on encoded keys, a get for a full unique key or a cursor, an
//! index entry's row, the residual filters, `limit` and `scan`; and
//! `contains` over a trigram index's pending parts.
//!
//! Visits are counted as the engine counts them (DESIGN.md §12): a get,
//! a row a cursor yields, its end; an index entry and its row are two.

use super::access::Access;
use super::resume::{inclusive, Resume, AT, AT_END, NONE, PAST, PAST_PREFIX};
use super::value::{from_value, Loc, Mem, Src, V};
use super::{budget, Buf, Ctx, Executor, Fail, IndexMeta, Layout, Reg};
use crate::plan::{
    BoundKind, KeyBound, KeyValue, Lookup, Path, NO_PLACE, PLACES, PRIMARY_PATH, TRIGRAM_PART,
};
use td_db::btree::{Direction, Start};
use td_db::key::{self, KEY_COLUMNS, KEY_MAX};
use td_db::row::RowSchema;
use td_db::types::{Column, Type, Value};
use td_db_client::schema::IndexKind;

fn bad() -> Fail {
    Fail::Invalid("a lookup the planner did not plan")
}

/// A range bound held in a register buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum EdgeKind {
    #[default]
    Edge,
    Included,
    Excluded,
}

/// One lookup's run: its probes and the probe it is on, its cursor,
/// and what it spent.
pub(crate) struct Walk<C> {
    pub l: Lookup,
    pub reg: usize,
    /// In a query, its place, whose position a continuation keeps.
    pub place: Option<usize>,
    /// The continuation's position for this walk, when it applies.
    resume: Option<Resume>,
    /// Rows read whole.
    reads: u64,
    /// The probe its cursor is on.
    probe: usize,
    tree: u32,
    table_tree: u32,
    index: Option<IndexMeta>,
    cur: Option<C>,
    probes: Buf,
    stride: usize,
    nprobes: usize,
    next: usize,
    lo: EdgeKind,
    hi: EdgeKind,
    pub rows: u64,
    /// Visits the `scan` bound counts.
    pub scanned: u64,
    /// A trigram search's own state.
    tri: Option<Tri>,
}

#[derive(Clone, Copy)]
struct Tri {
    /// The term's sorted distinct trigrams, big endian, in the arena.
    term: Buf,
    nterm: usize,
    /// The scope's encoded key and room for a number after it.
    sbuf: Buf,
    scope: usize,
    index: u32,
    /// A part row read ahead of its number's group, in `reg.ekey` and
    /// `reg.evalue`.
    held: Option<(usize, usize)>,
    ended: bool,
}

/// Split the arena into a read-only and a writable buffer.
pub(crate) fn ro_rw(
    arena: &mut [u8],
    ro: (usize, usize),
    rw: Buf,
) -> Result<(&[u8], &mut [u8]), Fail> {
    let (ra, rl) = ro;
    let overlap = ra < rw.at.saturating_add(rw.cap) && rw.at < ra.saturating_add(rl);
    if overlap && rl > 0 && rw.cap > 0 {
        return Err(bad());
    }
    if ra < rw.at {
        let (a, b) = arena.split_at_mut(rw.at);
        Ok((
            a.get(ra..ra.saturating_add(rl)).ok_or_else(bad)?,
            b.get_mut(..rw.cap).ok_or_else(bad)?,
        ))
    } else {
        let (a, b) = arena.split_at_mut(ra);
        Ok((
            b.get(..rl).ok_or_else(bad)?,
            a.get_mut(rw.at..rw.at.saturating_add(rw.cap))
                .ok_or_else(bad)?,
        ))
    }
}

/// Two writable buffers of the arena.
pub(crate) fn rw_rw(arena: &mut [u8], x: Buf, y: Buf) -> Result<(&mut [u8], &mut [u8]), Fail> {
    if x.at < y.at {
        let (a, b) = arena.split_at_mut(y.at);
        let xa = a
            .get_mut(x.at..x.at.saturating_add(x.cap))
            .ok_or_else(bad)?;
        Ok((xa, b.get_mut(..y.cap).ok_or_else(bad)?))
    } else {
        let (a, b) = arena.split_at_mut(x.at);
        let ya = a
            .get_mut(y.at..y.at.saturating_add(y.cap))
            .ok_or_else(bad)?;
        Ok((b.get_mut(..x.cap).ok_or_else(bad)?, ya))
    }
}

/// Encode values over key columns into `out`.
pub(crate) fn encode_key(
    m: &Mem<'_>,
    cols: &[Column],
    vals: &[V],
    out: &mut [u8],
) -> Result<usize, Fail> {
    let mut v = [Value::Null; KEY_COLUMNS];
    for (slot, x) in v.iter_mut().zip(vals) {
        *slot = m.value(*x)?;
    }
    let v = v.get(..vals.len()).ok_or_else(bad)?;
    key::encode(cols, v, out).map_err(|_| Fail::Invalid("a key value its column cannot hold"))
}

fn start(kind: EdgeKind, bytes: &[u8]) -> Start<'_> {
    match kind {
        EdgeKind::Edge => Start::Edge,
        EdgeKind::Included => Start::Included(bytes),
        EdgeKind::Excluded => Start::Excluded(bytes),
    }
}

impl Executor<'_> {
    /// The register layout of `table` read by `index` (the planner's
    /// `row_image`).
    pub(crate) fn layout(&mut self, table: u32, index: u32) -> Result<Layout, Fail> {
        let t = self.s.tables().get(table as usize).ok_or_else(bad)?;
        let (tk, rm) = (t.key_max as usize, t.row_max as usize);
        let key = self.carve(tk)?;
        let row = self.carve(rm)?;
        let scratch = self.carve(tk)?;
        let mut l = Layout {
            key,
            row,
            scratch,
            ..Layout::default()
        };
        match self.s.indexes().get(index as usize) {
            Some(ix) if index != PRIMARY_PATH => {
                let (ik, iv) = (ix.key_max as usize, ix.value_max as usize);
                l.lo = self.carve(ik)?;
                l.hi = self.carve(ik)?;
                l.ekey = self.carve(ik)?;
                l.evalue = self.carve(iv)?;
                l.escratch = self.carve(ik)?;
            }
            _ => {
                l.lo = self.carve(tk)?;
                l.hi = self.carve(tk)?;
            }
        }
        Ok(l)
    }

    /// Bind register `reg` to a fresh layout over `table`.
    pub(crate) fn bind(&mut self, reg: usize, table: u32, index: u32) -> Result<(), Fail> {
        let buf = self.layout(table, index)?;
        let r = self.st.regs.get_mut(reg).ok_or_else(bad)?;
        *r = Reg {
            table,
            buf,
            loaded: false,
            cells: r.cells,
        };
        Ok(())
    }

    /// Decode the key and row in register `reg`'s buffers into its
    /// cells.
    pub(crate) fn load(&mut self, reg: usize) -> Result<(), Fail> {
        let r = *self.st.regs.get(reg).ok_or_else(bad)?;
        let t = self.meta.table(r.table)?;
        let cols = self.meta.cols(t.key);
        let offs = self.meta.offs(t.key);
        let fields = self.meta.fields_of(&t);
        let fpos = self.meta.field_offs(&t);
        // The decoders return values borrowing their buffers: each is
        // placed by a checked offset within the buffer it must lie in.
        let outside = std::cell::Cell::new(false);
        let mut cells = r.cells;
        {
            let (k, sc) = ro_rw(
                &mut self.st.arena,
                (r.buf.key.at, r.buf.key.len),
                r.buf.scratch,
            )?;
            let (kr, sr) = (k.as_ptr_range(), sc.as_ptr_range());
            let mut vals = [Value::Null; KEY_COLUMNS];
            let out = vals.get_mut(..cols.len()).ok_or_else(bad)?;
            key::decode(cols, k, sc, out)
                .map_err(|_| Fail::Invalid("a key that does not decode"))?;
            let (kat, sat) = (r.buf.key.at, r.buf.scratch.at);
            for (v, &off) in out.iter().zip(offs.iter()) {
                let loc = |b: &[u8]| {
                    within(&kr, kat, b)
                        .or_else(|| within(&sr, sat, b))
                        .unwrap_or_else(|| {
                            outside.set(true);
                            NOWHERE
                        })
                };
                *cells.get_mut(usize::from(off)).ok_or_else(bad)? = from_value(*v, loc);
            }
        }
        let row = self
            .st
            .arena
            .get(r.buf.row.at..r.buf.row.at.saturating_add(r.buf.row.len))
            .ok_or_else(bad)?;
        let schema = RowSchema::new(0, fields).map_err(|_| bad())?;
        let decoded = schema
            .decode(row)
            .map_err(|_| Fail::Invalid("a row that does not decode"))?;
        let rat = r.buf.row.at;
        for (i, &off) in fpos.iter().enumerate() {
            let v = decoded
                .get(i)
                .map_err(|_| Fail::Invalid("a row that does not decode"))?;
            let loc = |b: &[u8]| {
                within(&row.as_ptr_range(), rat, b).unwrap_or_else(|| {
                    outside.set(true);
                    NOWHERE
                })
            };
            *cells.get_mut(usize::from(off)).ok_or_else(bad)? = from_value(v, loc);
        }
        if outside.get() {
            return Err(Fail::Invalid("a decoded value outside its buffer"));
        }
        let r = self.st.regs.get_mut(reg).ok_or_else(bad)?;
        r.cells = cells;
        r.loaded = true;
        Ok(())
    }

    /// Copy register `from`'s row and cells to `to` (the row image a
    /// `check` or partial index predicate reads).
    pub(crate) fn alias(&mut self, from: usize, to: usize) -> Result<(), Fail> {
        let r = *self.st.regs.get(from).ok_or_else(bad)?;
        *self.st.regs.get_mut(to).ok_or_else(bad)? = r;
        Ok(())
    }

    /// Open lookup `src` on its register.
    pub(crate) fn open<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        src: u32,
    ) -> Result<Walk<A::Cur>, Fail> {
        let l = *self.p.lookups().get(src as usize).ok_or_else(bad)?;
        if !l.planned {
            return Err(bad());
        }
        let reg = usize::from(l.reg);
        let tm = self.meta.table(l.table)?;
        let path = match l.path {
            Path::Index(i) => i,
            _ => PRIMARY_PATH,
        };
        self.bind(reg, l.table, path)?;
        let (tree, index) = match l.path {
            Path::Index(i) => {
                let ix = self.meta.index(i)?;
                (ix.tree, Some(ix))
            }
            _ => (tm.tree, None),
        };
        // A query's walk with a place keeps a position there; the given
        // continuation's applies to its lookup's first walk unless a
        // walk above it has left its given row.
        let place = (cx.query && l.place != NO_PLACE).then_some(usize::from(l.place));
        let mut resume = None;
        if let Some(j) = place {
            if j >= PLACES {
                return Err(bad());
            }
            if j < self.st.nres && !*self.st.res_used.get(j).ok_or_else(bad)? {
                resume = self
                    .st
                    .res
                    .get(j)
                    .copied()
                    .filter(|r| r.mode != NONE && r.src == src);
                if resume.is_some() {
                    *self.st.res_used.get_mut(j).ok_or_else(bad)? = true;
                }
            }
            *self.st.pos_len.get_mut(j).ok_or_else(bad)? = None;
            *self.st.open_at.get_mut(j).ok_or_else(bad)? = true;
            *self.st.pos_src.get_mut(j).ok_or_else(bad)? = src;
        }
        let mut w = Walk {
            l,
            reg,
            place,
            resume,
            reads: 0,
            probe: 0,
            tree,
            table_tree: tm.tree,
            index,
            cur: None,
            probes: Buf::default(),
            stride: 0,
            nprobes: 0,
            next: 0,
            lo: EdgeKind::Edge,
            hi: EdgeKind::Edge,
            rows: resume.map_or(0, |r| r.rows),
            scanned: 0,
            tri: None,
        };
        if let Path::Trigram { index, term } = l.path {
            // A pending part's key and value.
            let ekey = self.carve(PENDING_KEY)?;
            let evalue = self.carve(TRIGRAM_PART as usize - PENDING_KEY)?;
            let r = self.st.regs.get_mut(reg).ok_or_else(bad)?;
            r.buf.ekey = ekey;
            r.buf.evalue = evalue;
            self.trigram_open(cx, &mut w, index, term, a)?;
            return Ok(w);
        }
        // The fixed prefix's probes.
        let mut ncombos = 1u64;
        let mut stride = 0usize;
        for k in l.fixed.ids() {
            let part = *self.p.keys().get(k as usize).ok_or_else(bad)?;
            let c = self.s.columns().get(part.column as usize).ok_or_else(bad)?;
            stride += c.ty.key_width(c.nullable);
            ncombos = ncombos.saturating_mul(match part.value {
                KeyValue::One(_) => 1,
                KeyValue::List(r) => u64::from(r.len),
                KeyValue::Array(p) => match cx.args.get(usize::from(p)) {
                    Some(super::Arg::Array(x)) => x.len() as u64,
                    _ => return Err(bad()),
                },
            });
        }
        let n = usize::try_from(ncombos).map_err(|_| bad())?;
        if l.probes > 1 {
            w.probes = self.carve(n.saturating_mul(stride))?;
        }
        w.stride = stride;
        let mut kept = 0usize;
        for c in 0..n {
            let Some(len) = self.probe_key(a, cx, &l, c)? else {
                continue;
            };
            if l.probes > 1 {
                let at = w.probes.at + kept * stride;
                let src = self.scr.kbuf.get(..len).ok_or_else(bad)?;
                let dst = self.st.arena.get_mut(at..at + stride).ok_or_else(bad)?;
                dst.fill(0);
                dst.get_mut(..len).ok_or_else(bad)?.copy_from_slice(src);
            } else {
                // One probe: its prefix waits in the low bound.
                let r = self.st.regs.get(reg).ok_or_else(bad)?;
                let at = r.buf.lo.at;
                let src = self.scr.kbuf.get(..len).ok_or_else(bad)?;
                self.st
                    .arena
                    .get_mut(at..at + len)
                    .ok_or_else(bad)?
                    .copy_from_slice(src);
                if let Some(r) = self.st.regs.get_mut(reg) {
                    r.buf.lo.len = len;
                }
            }
            kept += 1;
        }
        if l.probes > 1 {
            kept = self.sort_probes(&l, w.probes.at, stride, kept)?;
        }
        w.nprobes = kept;
        Ok(w)
    }

    /// Probe `c`'s prefix encoded into `scr.kbuf`; `None` when a value
    /// is null, which no equality matches.
    fn probe_key<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        l: &Lookup,
        mut c: usize,
    ) -> Result<Option<usize>, Fail> {
        let mut vals = [V::Null; KEY_COLUMNS];
        let mut cols = [Column::new(Type::Bool); KEY_COLUMNS];
        let mut n = 0usize;
        for k in l.fixed.ids() {
            let part = *self.p.keys().get(k as usize).ok_or_else(bad)?;
            let col = *self.s.columns().get(part.column as usize).ok_or_else(bad)?;
            let v = match part.value {
                KeyValue::One(p) => self.eval(a, cx, p)?,
                KeyValue::List(r) => {
                    let len = (r.len as usize).max(1);
                    let d = c % len;
                    c /= len;
                    let p = *self.p.conds().get(r.start as usize + d).ok_or_else(bad)?;
                    self.eval(a, cx, p)?
                }
                KeyValue::Array(p) => {
                    let len = match cx.args.get(usize::from(p)) {
                        Some(super::Arg::Array(x)) => x.len().max(1),
                        _ => return Err(bad()),
                    };
                    let d = c % len;
                    c /= len;
                    super::eval::arg(cx, p, u16::try_from(d).map_err(|_| bad())?)?
                }
            };
            if v == V::Null {
                return Ok(None);
            }
            *vals.get_mut(n).ok_or_else(bad)? = v;
            *cols.get_mut(n).ok_or_else(bad)? = Column {
                ty: col.ty,
                nullable: col.nullable,
                descending: part.desc,
            };
            n += 1;
        }
        let (m, scr, _) = self.mem_scr(cx);
        let len = encode_key(
            &m,
            cols.get(..n).ok_or_else(bad)?,
            vals.get(..n).ok_or_else(bad)?,
            &mut scr.kbuf,
        )?;
        Ok(Some(len))
    }

    /// Sort the probes' prefixes by encoded key and drop duplicates;
    /// the count kept.
    fn sort_probes(
        &mut self,
        l: &Lookup,
        at: usize,
        stride: usize,
        n: usize,
    ) -> Result<usize, Fail> {
        let mut cols = [Column::new(Type::Bool); KEY_COLUMNS];
        let mut k = 0usize;
        for i in l.fixed.ids() {
            let part = *self.p.keys().get(i as usize).ok_or_else(bad)?;
            let col = *self.s.columns().get(part.column as usize).ok_or_else(bad)?;
            *cols.get_mut(k).ok_or_else(bad)? = Column {
                ty: col.ty,
                nullable: col.nullable,
                descending: part.desc,
            };
            k += 1;
        }
        let cols = cols.get(..k).ok_or_else(bad)?;
        let arena = self.st.arena.get_mut(at..at + n * stride).ok_or_else(bad)?;
        let len = |s: &[u8]| key::skip(cols, s).unwrap_or(s.len());
        let less = |arena: &[u8], i: usize, j: usize| {
            let a = arena.get(i * stride..(i + 1) * stride).unwrap_or_default();
            let b = arena.get(j * stride..(j + 1) * stride).unwrap_or_default();
            a.get(..len(a)) < b.get(..len(b))
        };
        let swap = |arena: &mut [u8], i: usize, j: usize| {
            if i == j {
                return;
            }
            let (lo, hi) = (i.min(j), i.max(j));
            let (x, y) = arena.split_at_mut(hi * stride);
            if let (Some(x), Some(y)) = (
                x.get_mut(lo * stride..(lo + 1) * stride),
                y.get_mut(..stride),
            ) {
                x.swap_with_slice(y);
            }
        };
        // Heap sort: no allocation, n log n.
        let sift = |arena: &mut [u8], mut root: usize, end: usize| loop {
            let mut child = 2 * root + 1;
            if child >= end {
                break;
            }
            if child + 1 < end && less(arena, child, child + 1) {
                child += 1;
            }
            if less(arena, root, child) {
                swap(arena, root, child);
                root = child;
            } else {
                break;
            }
        };
        for i in (0..n / 2).rev() {
            sift(arena, i, n);
        }
        for end in (1..n).rev() {
            swap(arena, 0, end);
            sift(arena, 0, end);
        }
        let mut kept = 0usize;
        for i in 0..n {
            if kept > 0 {
                let a = arena.get(i * stride..(i + 1) * stride).unwrap_or_default();
                let b = arena
                    .get((kept - 1) * stride..kept * stride)
                    .unwrap_or_default();
                if a.get(..len(a)) == b.get(..len(b)) {
                    continue;
                }
            }
            swap(arena, kept, i);
            kept += 1;
        }
        Ok(kept)
    }

    /// Set up probe `p`'s range in the register's bound buffers; false
    /// when it is empty. The prefix is in `scr.kbuf`.
    fn edges<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
        plen: usize,
    ) -> Result<bool, Fail> {
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        let lo = self.bound(a, cx, &w.l, w.l.lo, plen, r.buf.lo, true)?;
        let hi = self.bound(a, cx, &w.l, w.l.hi, plen, r.buf.hi, false)?;
        let (Some((lk, ll)), Some((hk, hl))) = (lo, hi) else {
            return Ok(false);
        };
        w.lo = lk;
        w.hi = hk;
        if let Some(r) = self.st.regs.get_mut(w.reg) {
            r.buf.lo.len = ll;
            r.buf.hi.len = hl;
        }
        Ok(true)
    }

    /// One side of a range: the prefix and the bound's values, as an
    /// edge into `buf`; `None` for an empty range.
    #[allow(clippy::too_many_arguments)]
    fn bound<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        l: &Lookup,
        b: KeyBound,
        plen: usize,
        buf: Buf,
        lower: bool,
    ) -> Result<Option<(EdgeKind, usize)>, Fail> {
        // The bound's values after the prefix.
        let mut vals = [V::Null; KEY_COLUMNS];
        let mut cols = [Column::new(Type::Bool); KEY_COLUMNS];
        let mut n = 0usize;
        for k in b.parts.ids() {
            let part = *self.p.keys().get(k as usize).ok_or_else(bad)?;
            let col = *self.s.columns().get(part.column as usize).ok_or_else(bad)?;
            let KeyValue::One(p) = part.value else {
                return Err(bad());
            };
            let v = self.eval(a, cx, p)?;
            if v == V::Null {
                return Ok(None);
            }
            *vals.get_mut(n).ok_or_else(bad)? = v;
            *cols.get_mut(n).ok_or_else(bad)? = Column {
                ty: col.ty,
                nullable: col.nullable,
                descending: part.desc,
            };
            n += 1;
        }
        let _ = l;
        let ext = {
            let (m, scr, _) = self.mem_scr(cx);
            encode_key(
                &m,
                cols.get(..n).ok_or_else(bad)?,
                vals.get(..n).ok_or_else(bad)?,
                &mut scr.ekey,
            )?
        };
        let prefix = self.scr.kbuf.get(..plen).ok_or_else(bad)?;
        let ext = self.scr.ekey.get(..ext).ok_or_else(bad)?;
        let out = self
            .st
            .arena
            .get_mut(buf.at..buf.at.saturating_add(buf.cap))
            .ok_or_else(bad)?;
        // The range's edge; a nullable column's nulls are `00`, first
        // ascending, and `FF` (complemented), last descending.
        let (kind, extra): (u8, &[u8]) = match (b.kind, lower) {
            (BoundKind::Open, true) if plen == 0 => return Ok(Some((EdgeKind::Edge, 0))),
            (BoundKind::Open, true) => (0, &[]),
            (BoundKind::Open, false) if plen == 0 => return Ok(Some((EdgeKind::Edge, 0))),
            (BoundKind::Open, false) => (1, &[]),
            (BoundKind::NotNull, true) => (0, &[1]),
            (BoundKind::NotNull, false) => (2, &[0xFF]),
            (BoundKind::Inclusive, true) => (0, ext),
            (BoundKind::Exclusive, false) => (2, ext),
            (BoundKind::Inclusive, false) => (1, ext),
            (BoundKind::Exclusive, true) => (3, ext),
        };
        let n = concat(out, prefix, extra)?;
        Ok(match kind {
            0 => Some((EdgeKind::Included, n)),
            2 => Some((EdgeKind::Excluded, n)),
            // Past every key the bytes prefix: the upper edge of an
            // inclusive bound, the lower of an exclusive one.
            1 => match out.get_mut(..n).and_then(key::prefix_end) {
                Some(n) => Some((EdgeKind::Excluded, n)),
                None => Some((EdgeKind::Edge, 0)),
            },
            _ => out
                .get_mut(..n)
                .and_then(key::prefix_end)
                .map(|n| (EdgeKind::Included, n)),
        })
    }

    /// Spend one visit of the walk, within its `scan`: past it a query
    /// is partial and a command aborts `Budget`.
    fn visit<C>(&mut self, cx: &Ctx<'_>, w: &mut Walk<C>) -> Result<bool, Fail> {
        if w.l.scan > 0 && w.scanned >= u64::from(w.l.scan) {
            if cx.query {
                self.cut_here(cx, w)?;
                return Ok(false);
            }
            return Err(budget(cx));
        }
        w.scanned += 1;
        Ok(true)
    }

    /// The walk's next row in its register, its residuals held; false
    /// at its end, at its `limit`, or in a query at its `scan` or the
    /// query's storage reads.
    pub(crate) fn step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
    ) -> Result<bool, Fail> {
        match self.step_inner(a, cx, w) {
            Err(Fail::Reads) if cx.query => {
                self.cut_here(cx, w)?;
                self.end(a, w);
                Ok(false)
            }
            r => r,
        }
    }

    fn step_inner<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
    ) -> Result<bool, Fail> {
        if w.tri.is_some() {
            return self.trigram_step(a, cx, w);
        }
        loop {
            if w.l.limit > 0 && w.rows >= u64::from(w.l.limit) {
                self.end(a, w);
                return Ok(false);
            }
            if w.cur.is_none() {
                if w.next >= w.nprobes {
                    return Ok(false);
                }
                let p = if w.l.reverse {
                    w.nprobes - 1 - w.next
                } else {
                    w.next
                };
                w.next += 1;
                w.probe = p;
                let plen = self.prefix_of(w, p)?;
                if !self.edges(a, cx, w, plen)? {
                    continue;
                }
                if w.l.unique {
                    if self.before_resume(cx, w)? {
                        continue;
                    }
                    if !self.visit(cx, w)? {
                        return Ok(false);
                    }
                    if !self.fetch_unique(a, w)? {
                        // Past the probe's key, which holds no row.
                        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
                        self.probe_done(w, r.buf.lo)?;
                        continue;
                    }
                    let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
                    let len = if w.index.is_some() {
                        r.buf.ekey.len
                    } else {
                        r.buf.key.len
                    };
                    self.read_whole(cx, w, len)?;
                    if self.residuals(a, cx, w)? {
                        if cx.query && self.st.partial {
                            return Ok(false);
                        }
                        w.rows += 1;
                        return Ok(true);
                    }
                    continue;
                }
                let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
                let lo_b = self
                    .st
                    .arena
                    .get(r.buf.lo.at..r.buf.lo.at + r.buf.lo.len)
                    .ok_or_else(bad)?;
                let hi_b = self
                    .st
                    .arena
                    .get(r.buf.hi.at..r.buf.hi.at + r.buf.hi.len)
                    .ok_or_else(bad)?;
                let dir = if w.l.reverse {
                    Direction::Reverse
                } else {
                    Direction::Forward
                };
                let (mut lo, mut hi) = (start(w.lo, lo_b), start(w.hi, hi_b));
                if let Some(rp) = w.resume {
                    let key = cx.resume.get(rp.off..rp.off + rp.len).ok_or_else(bad)?;
                    if w.l.reverse {
                        hi = tighter(hi, key, false, inclusive(rp.mode));
                    } else {
                        lo = tighter(lo, key, true, inclusive(rp.mode));
                    }
                }
                // A probe wholly before the continuation's position is
                // skipped without a cursor, whose end would be a visit.
                if w.resume.is_some() && empty(lo, hi) {
                    continue;
                }
                w.cur = Some(a.open(w.tree, dir, lo, hi)?);
            }
            if !self.visit(cx, w)? {
                self.end(a, w);
                return Ok(false);
            }
            let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
            let (kb, vb) = match w.index {
                Some(_) => (r.buf.ekey, r.buf.evalue),
                None => (r.buf.key, r.buf.row),
            };
            let got = {
                let (k, v) = super::lookup::rw_rw(&mut self.st.arena, kb, vb)?;
                let cur = w.cur.as_mut().ok_or_else(bad)?;
                a.next(cur, k, v)?
            };
            let Some((kl, vl)) = got else {
                if let Some(c) = w.cur.take() {
                    a.close(c);
                }
                if w.nprobes > 1 {
                    self.probe_ended(w)?;
                }
                continue;
            };
            if let Some(reg) = self.st.regs.get_mut(w.reg) {
                if w.index.is_some() {
                    reg.buf.ekey.len = kl;
                    reg.buf.evalue.len = vl;
                } else {
                    reg.buf.key.len = kl;
                    reg.buf.row.len = vl;
                }
            }
            if w.index.is_some() {
                if !self.visit(cx, w)? {
                    self.end(a, w);
                    return Ok(false);
                }
                if !self.entry_row(a, w)? {
                    return Err(Fail::Invalid("an index entry without its row"));
                }
            }
            // Read whole: a continuation resumes past it.
            self.read_whole(cx, w, kl)?;
            self.load(w.reg)?;
            if self.residuals(a, cx, w)? {
                // An `exists` the residual ran may have cut the query.
                if cx.query && self.st.partial {
                    return Ok(false);
                }
                w.rows += 1;
                return Ok(true);
            }
        }
    }

    /// A whole row read by a walk of a query, its key `len` bytes of
    /// the register's walked key buffer: the walk's position.
    fn read_whole<C>(&mut self, cx: &Ctx<'_>, w: &mut Walk<C>, len: usize) -> Result<(), Fail> {
        let Some(j) = w.place else {
            self.forget(w);
            return Ok(());
        };
        self.note_read(cx, w, j, len, None)
    }

    /// A walk on a new row, or past one: the verdicts of the `exists`
    /// under its rows were of the one before.
    fn forget<C>(&mut self, w: &Walk<C>) {
        let (from, to) = w.l.under;
        let (from, to) = (usize::from(from), usize::from(to).min(PLACES));
        for v in self.st.verdict.get_mut(from..to).unwrap_or_default() {
            *v = None;
        }
    }

    /// Record place `j`'s position: a trigram document's `num`, or the
    /// first `len` bytes of the register's walked key buffer. The given
    /// continuation's positions under the walk hold only under the row
    /// its own position named, read first.
    fn note_read<C>(
        &mut self,
        cx: &Ctx<'_>,
        w: &mut Walk<C>,
        j: usize,
        len: usize,
        num: Option<[u8; 4]>,
    ) -> Result<(), Fail> {
        self.forget(w);
        let at = j.checked_mul(KEY_MAX).ok_or_else(bad)?;
        let len = match num {
            Some(n) => {
                self.st
                    .pos
                    .get_mut(at..at + 4)
                    .ok_or_else(bad)?
                    .copy_from_slice(&n);
                4
            }
            None => {
                let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
                let b = if w.index.is_some() {
                    r.buf.ekey
                } else {
                    r.buf.key
                };
                let src = self.st.arena.get(b.at..b.at + len).ok_or_else(bad)?;
                self.st
                    .pos
                    .get_mut(at..at + len)
                    .ok_or_else(bad)?
                    .copy_from_slice(src);
                len
            }
        };
        *self.st.pos_len.get_mut(j).ok_or_else(bad)? = Some(len);
        *self.st.pos_mode.get_mut(j).ok_or_else(bad)? = PAST;
        *self.st.pos_rows.get_mut(j).ok_or_else(bad)? = w.rows;
        let key = self.st.pos.get(at..at + len).ok_or_else(bad)?;
        let same = match w.resume {
            Some(rp) if rp.mode == AT && w.reads == 0 => {
                cx.resume.get(rp.off..rp.off + rp.len) == Some(key)
            }
            _ => false,
        };
        if !same {
            self.left(w);
        }
        w.reads += 1;
        Ok(())
    }

    /// A probe of several whose cursor ended: the position moves to the
    /// probe's end, so that pages of empty probes still progress. In
    /// key order that is its prefix's end, restarted at; descending,
    /// its prefix, resumed below.
    fn probe_ended<C>(&mut self, w: &mut Walk<C>) -> Result<(), Fail> {
        if w.place.is_none() {
            return Ok(());
        }
        let len = self.prefix_of(w, w.probe)?;
        if w.l.reverse {
            return self.probe_key_done(w, len, PAST_PREFIX);
        }
        match key::prefix_end(self.scr.kbuf.get_mut(..len).ok_or_else(bad)?) {
            Some(n) => self.probe_key_done(w, n, AT_END),
            // Nothing follows.
            None => Ok(()),
        }
    }

    /// A unique probe that found nothing, its whole key in `b`.
    fn probe_done<C>(&mut self, w: &mut Walk<C>, b: Buf) -> Result<(), Fail> {
        if w.place.is_none() {
            return Ok(());
        }
        let src = self.st.arena.get(b.at..b.at + b.len).ok_or_else(bad)?;
        self.scr
            .kbuf
            .get_mut(..b.len)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        self.probe_key_done(w, b.len, PAST)
    }

    /// A position from `scr.kbuf[..len]` in `mode`; the given
    /// continuation's positions under the walk no longer hold.
    fn probe_key_done<C>(&mut self, w: &mut Walk<C>, len: usize, mode: u8) -> Result<(), Fail> {
        let Some(j) = w.place else {
            return Ok(());
        };
        self.forget(w);
        let src = self.scr.kbuf.get(..len).ok_or_else(bad)?;
        let off = j.checked_mul(KEY_MAX).ok_or_else(bad)?;
        self.st
            .pos
            .get_mut(off..off + len)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        *self.st.pos_len.get_mut(j).ok_or_else(bad)? = Some(len);
        *self.st.pos_mode.get_mut(j).ok_or_else(bad)? = mode;
        *self.st.pos_rows.get_mut(j).ok_or_else(bad)? = w.rows;
        self.left(w);
        Ok(())
    }

    /// A walk that took a given position and moved off its row: the
    /// given positions of the lookups under its rows, not yet reached,
    /// were taken under that row and are spent.
    fn left<C>(&mut self, w: &Walk<C>) {
        if w.resume.is_none() {
            return;
        }
        let (from, to) = w.l.under;
        let (from, to) = (usize::from(from), usize::from(to).min(PLACES));
        for u in self.st.res_used.get_mut(from..to).unwrap_or_default() {
            *u = true;
        }
    }

    /// Whether a unique walk's probe, its key in the low bound, comes
    /// before the continuation's position, and so is skipped.
    fn before_resume<C>(&self, cx: &Ctx<'_>, w: &Walk<C>) -> Result<bool, Fail> {
        let Some(rp) = w.resume else {
            return Ok(false);
        };
        let key = cx.resume.get(rp.off..rp.off + rp.len).ok_or_else(bad)?;
        let r = self.st.regs.get(w.reg).ok_or_else(bad)?;
        let probe = self
            .st
            .arena
            .get(r.buf.lo.at..r.buf.lo.at + r.buf.lo.len)
            .ok_or_else(bad)?;
        let order = if w.l.reverse {
            key.cmp(probe)
        } else {
            probe.cmp(key)
        };
        Ok(match order {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Equal => !inclusive(rp.mode),
            std::cmp::Ordering::Greater => false,
        })
    }

    /// A walk that reached its `scan` or the query's storage reads:
    /// spend nothing more, cut the query there.
    fn cut_here<C>(&mut self, cx: &Ctx<'_>, w: &Walk<C>) -> Result<(), Fail> {
        if !self.st.partial {
            self.cut(cx, w.place, w.rows, w.resume, w.l.under)?;
        }
        self.st.partial = true;
        Ok(())
    }

    /// Close the walk's cursor.
    pub(crate) fn end<A: Access>(&mut self, a: &mut A, w: &mut Walk<A::Cur>) {
        if let Some(c) = w.cur.take() {
            a.close(c);
        }
        if let Some(o) = w.place.and_then(|j| self.st.open_at.get_mut(j)) {
            *o = false;
        }
        w.next = w.nprobes;
        if let Some(t) = w.tri.as_mut() {
            t.ended = true;
        }
    }

    /// Probe `p`'s prefix into `scr.kbuf`, its length.
    fn prefix_of<C>(&mut self, w: &Walk<C>, p: usize) -> Result<usize, Fail> {
        if w.l.probes > 1 {
            let at = w.probes.at + p * w.stride;
            let slot = self.st.arena.get(at..at + w.stride).ok_or_else(bad)?;
            let mut cols = [Column::new(Type::Bool); KEY_COLUMNS];
            let mut n = 0;
            for k in w.l.fixed.ids() {
                let part = *self.p.keys().get(k as usize).ok_or_else(bad)?;
                let col = *self.s.columns().get(part.column as usize).ok_or_else(bad)?;
                *cols.get_mut(n).ok_or_else(bad)? = Column {
                    ty: col.ty,
                    nullable: col.nullable,
                    descending: part.desc,
                };
                n += 1;
            }
            let len = key::skip(cols.get(..n).ok_or_else(bad)?, slot).map_err(|_| bad())?;
            self.scr
                .kbuf
                .get_mut(..len)
                .ok_or_else(bad)?
                .copy_from_slice(slot.get(..len).ok_or_else(bad)?);
            Ok(len)
        } else {
            let r = self.st.regs.get(w.reg).ok_or_else(bad)?;
            let len = r.buf.lo.len;
            let src = self
                .st
                .arena
                .get(r.buf.lo.at..r.buf.lo.at + len)
                .ok_or_else(bad)?;
            self.scr
                .kbuf
                .get_mut(..len)
                .ok_or_else(bad)?
                .copy_from_slice(src);
            Ok(len)
        }
    }

    /// A full unique key's get: the row, or on an index the entry and
    /// then its row.
    fn fetch_unique<A: Access>(&mut self, a: &mut A, w: &mut Walk<A::Cur>) -> Result<bool, Fail> {
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        // The low bound holds the whole key.
        let klen = r.buf.lo.len;
        match w.index {
            None => {
                let found = {
                    let (k, row) = ro_rw(&mut self.st.arena, (r.buf.lo.at, klen), r.buf.row)?;
                    a.get(w.tree, k, row)?
                };
                let Some(vl) = found else {
                    return Ok(false);
                };
                let (k, dst) = ro_rw(&mut self.st.arena, (r.buf.lo.at, klen), r.buf.key)?;
                dst.get_mut(..klen).ok_or_else(bad)?.copy_from_slice(k);
                if let Some(reg) = self.st.regs.get_mut(w.reg) {
                    reg.buf.key.len = klen;
                    reg.buf.row.len = vl;
                }
            }
            Some(_) => {
                let found = {
                    let (k, v) = ro_rw(&mut self.st.arena, (r.buf.lo.at, klen), r.buf.evalue)?;
                    a.get(w.tree, k, v)?
                };
                let Some(vl) = found else {
                    return Ok(false);
                };
                let (k, dst) = ro_rw(&mut self.st.arena, (r.buf.lo.at, klen), r.buf.ekey)?;
                dst.get_mut(..klen).ok_or_else(bad)?.copy_from_slice(k);
                if let Some(reg) = self.st.regs.get_mut(w.reg) {
                    reg.buf.ekey.len = klen;
                    reg.buf.evalue.len = vl;
                }
                if !self.entry_row(a, w)? {
                    return Err(Fail::Invalid("an index entry without its row"));
                }
            }
        }
        self.load(w.reg)?;
        Ok(true)
    }

    /// The row an index entry in the register names: its primary key
    /// from the entry, then a get.
    fn entry_row<A: Access>(&mut self, a: &mut A, w: &Walk<A::Cur>) -> Result<bool, Fail> {
        let ix = w.index.ok_or_else(bad)?;
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        let klen = self.pk_of_entry(&ix, r.table, &r)?;
        if let Some(reg) = self.st.regs.get_mut(w.reg) {
            reg.buf.key.len = klen;
        }
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        let found = {
            let (k, row) = ro_rw(&mut self.st.arena, (r.buf.key.at, klen), r.buf.row)?;
            a.get(w.table_tree, k, row)?
        };
        match found {
            Some(vl) => {
                if let Some(reg) = self.st.regs.get_mut(w.reg) {
                    reg.buf.row.len = vl;
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Encode the primary key an entry in `r.buf.ekey`/`evalue` names
    /// into `r.buf.key`, its length.
    pub(crate) fn pk_of_entry(
        &mut self,
        ix: &IndexMeta,
        table: u32,
        r: &Reg,
    ) -> Result<usize, Fail> {
        let t = self.meta.table(table)?;
        let parts = self.meta.cols(ix.parts);
        let suffix = self.meta.cols(ix.suffix);
        let part_offs = self.meta.offs(ix.parts);
        let suffix_offs = self.meta.offs(ix.suffix);
        let key_cols = self.meta.cols(t.key);
        let key_offs = self.meta.offs(t.key);
        let mut by_col = [Value::Null; td_db_client::schema::TABLE_COLUMNS];
        let ek = self
            .st
            .arena
            .get(r.buf.ekey.at..r.buf.ekey.at + r.buf.ekey.len)
            .ok_or_else(bad)?;
        let ev = self
            .st
            .arena
            .get(r.buf.evalue.at..r.buf.evalue.at + r.buf.evalue.len)
            .ok_or_else(bad)?;
        let mut s1 = [0u8; KEY_MAX];
        let mut s2 = [0u8; KEY_MAX];
        let mut pv = [Value::Null; KEY_COLUMNS];
        let np = parts.len();
        let used = key::decode_prefix(parts, ek, &mut s1, pv.get_mut(..np).ok_or_else(bad)?)
            .map_err(|_| Fail::Invalid("an entry that does not decode"))?;
        for (v, &off) in pv.iter().zip(part_offs) {
            *by_col.get_mut(usize::from(off)).ok_or_else(bad)? = *v;
        }
        // A plain entry's key, or a unique one's with a null part,
        // carries the suffix; a unique one's value otherwise.
        let null_part = pv.iter().take(np).any(Value::is_null);
        let rest = if ix.kind == IndexKind::Plain || null_part {
            ek.get(used..).ok_or_else(bad)?
        } else {
            ev
        };
        let mut sv = [Value::Null; KEY_COLUMNS];
        let ns = suffix.len();
        key::decode(suffix, rest, &mut s2, sv.get_mut(..ns).ok_or_else(bad)?)
            .map_err(|_| Fail::Invalid("an entry that does not decode"))?;
        for (v, &off) in sv.iter().zip(suffix_offs) {
            *by_col.get_mut(usize::from(off)).ok_or_else(bad)? = *v;
        }
        let mut kv = [Value::Null; KEY_COLUMNS];
        for (slot, &off) in kv.iter_mut().zip(key_offs) {
            *slot = *by_col.get(usize::from(off)).ok_or_else(bad)?;
        }
        let n = key::encode(
            key_cols,
            kv.get(..key_cols.len()).ok_or_else(bad)?,
            &mut self.scr.kbuf,
        )
        .map_err(|_| bad())?;
        let src = self.scr.kbuf.get(..n).ok_or_else(bad)?;
        self.st
            .arena
            .get_mut(r.buf.key.at..r.buf.key.at + n)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        Ok(n)
    }

    /// The walk's residual filters on its row.
    fn residuals<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &Walk<A::Cur>,
    ) -> Result<bool, Fail> {
        for k in w.l.residual.ids() {
            let p = *self.p.conds().get(k as usize).ok_or_else(bad)?;
            if !self.test(a, cx, p)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Trigram search (DESIGN.md §14) over the pending parts.

    fn trigram_open<A: Access>(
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
        let t = self.eval(a, cx, term)?;
        let term_bytes = match t {
            V::Text(l) | V::Bytes(l) => l,
            _ => {
                // A null term matches nothing.
                w.nprobes = 0;
                w.tri = Some(Tri {
                    term: Buf::default(),
                    nterm: 0,
                    sbuf: Buf::default(),
                    scope: 0,
                    index,
                    held: None,
                    ended: true,
                });
                return Ok(());
            }
        };
        let bound = match self
            .s
            .exprs()
            .get(
                self.p
                    .programs()
                    .get(term as usize)
                    .map_or(u32::MAX, |p| p.expr) as usize,
            )
            .map(|e| e.ty)
        {
            Some(td_db_client::schema::Ty::Scalar {
                ty: Type::Text(n) | Type::VarBytes(n),
                ..
            }) => usize::from(n),
            _ => 0,
        };
        let buf = self.carve(bound.checked_mul(4).ok_or_else(bad)?)?;
        let len = self.term_trigrams(cx, term_bytes, buf)?;
        let scope = if null {
            None
        } else {
            let (m, scr, meta) = self.mem_scr(cx);
            let cols = meta.cols(ix.parts);
            let n = encode_key(&m, cols, vals.get(..n).ok_or_else(bad)?, &mut scr.kbuf)?;
            Some(n)
        };
        let Some(slen) = scope else {
            w.tri = Some(Tri {
                term: buf,
                nterm: 0,
                sbuf: Buf::default(),
                scope: 0,
                index,
                held: None,
                ended: true,
            });
            return Ok(());
        };
        // The pending tree's range: the scope, or from the number a
        // continuation names, in a buffer of its own, as a scope may
        // be wider than the table's key.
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
        let mut lo_len = slen;
        if let Some(rp) = w.resume {
            let num = cx
                .resume
                .get(rp.off..rp.off + rp.len)
                .and_then(|k| <[u8; 4]>::try_from(k).ok())
                .ok_or(Fail::Invalid("a continuation of another query"))?;
            // At its number again, or past it.
            let next = u32::from_be_bytes(num).checked_add(u32::from(!inclusive(rp.mode)));
            match next {
                Some(n) => {
                    self.st
                        .arena
                        .get_mut(sbuf.at + slen..sbuf.at + slen + 4)
                        .ok_or_else(bad)?
                        .copy_from_slice(&n.to_be_bytes());
                    lo_len += 4;
                }
                None => {
                    w.tri = Some(Tri {
                        term: buf,
                        nterm: len,
                        sbuf,
                        scope: slen,
                        index,
                        held: None,
                        ended: true,
                    });
                    return Ok(());
                }
            }
        }
        let hi_len = {
            let s = self.st.arena.get(sbuf.at..sbuf.at + slen).ok_or_else(bad)?;
            let d = self.scr.ekey.get_mut(..slen).ok_or_else(bad)?;
            d.copy_from_slice(s);
            key::prefix_end(d)
        };
        let lo = self
            .st
            .arena
            .get(sbuf.at..sbuf.at + lo_len)
            .ok_or_else(bad)?;
        let hi = match hi_len {
            Some(n) => Start::Excluded(self.scr.ekey.get(..n).ok_or_else(bad)?),
            None => Start::Edge,
        };
        let cur = a.open(
            ix.tree.saturating_add(2),
            Direction::Forward,
            Start::Included(lo),
            hi,
        )?;
        w.cur = Some(cur);
        w.tri = Some(Tri {
            term: buf,
            nterm: len,
            sbuf,
            scope: slen,
            index,
            held: None,
            ended: false,
        });
        Ok(())
    }

    /// The term's trigrams, sorted and distinct, into `buf`; the count.
    fn term_trigrams(&mut self, cx: &Ctx<'_>, term: Loc, buf: Buf) -> Result<usize, Fail> {
        let bytes_len = term.len as usize;
        let n = bytes_len.saturating_sub(2);
        for i in 0..n {
            let t = {
                let m = self.mem(cx);
                let b = m.bytes(term)?;
                let w = b.get(i..i + 3).ok_or_else(bad)?;
                trigram(w)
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

    fn trigram_step<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        w: &mut Walk<A::Cur>,
    ) -> Result<bool, Fail> {
        let mut t = w.tri.ok_or_else(bad)?;
        let ix = self.meta.index(t.index)?;
        let r = *self.st.regs.get(w.reg).ok_or_else(bad)?;
        loop {
            if t.ended || (w.l.limit > 0 && w.rows >= u64::from(w.l.limit)) {
                t.ended = true;
                w.tri = Some(t);
                self.end(a, w);
                return Ok(false);
            }
            // One number's parts: every trigram of the term must be in
            // them, or the document is an overflow.
            let mut matched = 0usize;
            let mut failed = false;
            let mut overflow = false;
            let mut number: Option<[u8; 4]> = None;
            loop {
                let row = match t.held.take() {
                    Some(h) => Some(h),
                    None => {
                        if !self.visit(cx, w)? {
                            t.ended = true;
                            w.tri = Some(t);
                            self.end(a, w);
                            return Ok(false);
                        }
                        let (k, v) = rw_rw(&mut self.st.arena, r.buf.ekey, r.buf.evalue)?;
                        let cur = w.cur.as_mut().ok_or_else(bad)?;
                        a.next(cur, k, v)?
                    }
                };
                let Some((kl, vl)) = row else {
                    t.ended = true;
                    break;
                };
                let k = self
                    .st
                    .arena
                    .get(r.buf.ekey.at..r.buf.ekey.at + kl)
                    .ok_or_else(bad)?;
                let num = <[u8; 4]>::try_from(k.get(t.scope..t.scope + 4).ok_or_else(bad)?)
                    .map_err(|_| bad())?;
                match number {
                    None => number = Some(num),
                    // The next number's first part waits in the buffers.
                    Some(n) if n != num => {
                        t.held = Some((kl, vl));
                        break;
                    }
                    Some(_) => {}
                }
                if k.get(t.scope + 4).copied() == Some(OVERFLOW) {
                    overflow = true;
                    continue;
                }
                if failed {
                    continue;
                }
                let v = self
                    .st
                    .arena
                    .get(r.buf.evalue.at..r.buf.evalue.at + vl)
                    .ok_or_else(bad)?;
                let term = self
                    .st
                    .arena
                    .get(t.term.at..t.term.at + 4 * t.nterm)
                    .ok_or_else(bad)?;
                // Both sorted: a document trigram past the term's next
                // means the document lacks it.
                for chunk in v.as_chunks::<4>().0 {
                    let Some(want) = term.get(4 * matched..4 * matched + 4) else {
                        break;
                    };
                    match chunk.as_slice().cmp(want) {
                        std::cmp::Ordering::Less => {}
                        std::cmp::Ordering::Equal => matched += 1,
                        std::cmp::Ordering::Greater => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            let Some(num) = number else {
                continue;
            };
            if !(overflow || (!failed && matched == t.nterm)) {
                if let Some(j) = w.place {
                    w.tri = Some(t);
                    self.note_read(cx, w, j, 4, Some(num))?;
                }
                continue;
            }
            // A candidate: the number's primary key, then its row.
            let mlen = t.scope + 4;
            let found = {
                let scope = self
                    .st
                    .arena
                    .get(t.sbuf.at..t.sbuf.at + t.scope)
                    .ok_or_else(bad)?;
                let mk = self.scr.ekey.get_mut(..mlen).ok_or_else(bad)?;
                let (x, y) = mk.split_at_mut(t.scope);
                x.copy_from_slice(scope);
                y.copy_from_slice(&num);
                let mk = self.scr.ekey.get(..mlen).ok_or_else(bad)?;
                let out = self
                    .st
                    .arena
                    .get_mut(r.buf.key.at..r.buf.key.at + r.buf.key.cap)
                    .ok_or_else(bad)?;
                a.get(ix.tree, mk, out)?
            };
            let Some(klen) = found else {
                return Err(Fail::Invalid("a trigram document without its number"));
            };
            let got = {
                let (k, row) = ro_rw(&mut self.st.arena, (r.buf.key.at, klen), r.buf.row)?;
                a.get(w.table_tree, k, row)?
            };
            let vl = got.ok_or(Fail::Invalid("a trigram document without its row"))?;
            if let Some(reg) = self.st.regs.get_mut(w.reg) {
                reg.buf.key.len = klen;
                reg.buf.row.len = vl;
            }
            // Read whole once its row is: a cut before resumes at it.
            if let Some(j) = w.place {
                w.tri = Some(t);
                self.note_read(cx, w, j, 4, Some(num))?;
            }
            self.load(w.reg)?;
            if !self.residuals(a, cx, w)? {
                continue;
            }
            if cx.query && self.st.partial {
                w.tri = Some(t);
                return Ok(false);
            }
            w.rows += 1;
            w.tri = Some(t);
            return Ok(true);
        }
    }
}

/// A placeholder for a value found outside its buffer, refused after.
const NOWHERE: Loc = Loc {
    src: Src::Arena,
    at: 0,
    len: 0,
};

/// Where `b`, which a decoder returned borrowing a buffer whose bytes
/// span `r`, lies in the arena, the buffer being at `base`; `None`
/// if it is not inside it.
fn within(r: &std::ops::Range<*const u8>, base: usize, b: &[u8]) -> Option<Loc> {
    let s = b.as_ptr_range();
    if s.start < r.start || s.end > r.end {
        return None;
    }
    let off = (s.start as usize).checked_sub(r.start as usize)?;
    Some(Loc {
        src: Src::Arena,
        at: u32::try_from(base.checked_add(off)?).ok()?,
        len: u32::try_from(b.len()).ok()?,
    })
}

/// `a ++ b` at `out`'s start; its length.
fn concat(out: &mut [u8], a: &[u8], b: &[u8]) -> Result<usize, Fail> {
    let n = a.len().saturating_add(b.len());
    let d = out.get_mut(..n).ok_or_else(bad)?;
    let (x, y) = d.split_at_mut(a.len());
    x.copy_from_slice(a);
    y.copy_from_slice(b);
    Ok(n)
}

/// A pending part's key: a scope of at most 128 bytes, the number
/// and the part (DESIGN.md §14).
const PENDING_KEY: usize = 160;
/// A trigram index's scope, encoded, at most.
const SCOPE_MAX: usize = 128;

/// The pending part an overflow row holds instead of its trigrams.
pub(crate) const OVERFLOW: u8 = 0xFF;

/// Three bytes, packed.
pub(crate) fn trigram(w: &[u8]) -> u32 {
    let b = |i: usize| u32::from(w.get(i).copied().unwrap_or(0));
    (b(0) << 16) | (b(1) << 8) | b(2)
}

/// Sort `n` big-endian `u32`s in place and drop duplicates; the count.
pub(crate) fn sort_u32(s: &mut [u8], n: usize) -> usize {
    let get = |s: &[u8], i: usize| {
        s.get(4 * i..4 * i + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map_or(0, u32::from_be_bytes)
    };
    let set = |s: &mut [u8], i: usize, v: u32| {
        if let Some(d) = s.get_mut(4 * i..4 * i + 4) {
            d.copy_from_slice(&v.to_be_bytes());
        }
    };
    let sift = |s: &mut [u8], mut root: usize, end: usize| loop {
        let mut child = 2 * root + 1;
        if child >= end {
            break;
        }
        if child + 1 < end && get(s, child) < get(s, child + 1) {
            child += 1;
        }
        let (r, c) = (get(s, root), get(s, child));
        if r < c {
            set(s, root, c);
            set(s, child, r);
            root = child;
        } else {
            break;
        }
    };
    for i in (0..n / 2).rev() {
        sift(s, i, n);
    }
    for end in (1..n).rev() {
        let (x, y) = (get(s, 0), get(s, end));
        set(s, 0, y);
        set(s, end, x);
        sift(s, 0, end);
    }
    let mut kept = 0;
    for i in 0..n {
        let v = get(s, i);
        if kept > 0 && get(s, kept - 1) == v {
            continue;
        }
        set(s, kept, v);
        kept += 1;
    }
    kept
}

/// The tighter of a range's start and "from `key`" (forward), or of
/// its end and "down to `key`" (reverse): `key` included when `at`.
fn tighter<'a>(s: Start<'a>, key: &'a [u8], lower: bool, at: bool) -> Start<'a> {
    let new = if at {
        Start::Included(key)
    } else {
        Start::Excluded(key)
    };
    match s {
        Start::Edge => new,
        Start::Included(k) | Start::Excluded(k) => {
            let beyond = if lower { key > k } else { key < k };
            if beyond || (key == k && matches!(s, Start::Included(_))) {
                new
            } else {
                s
            }
        }
    }
}

/// Whether no key lies between `lo` and `hi`.
fn empty(lo: Start<'_>, hi: Start<'_>) -> bool {
    match (lo, hi) {
        (Start::Included(a), Start::Included(b)) => a > b,
        (Start::Included(a) | Start::Excluded(a), Start::Included(b) | Start::Excluded(b)) => {
            a >= b
        }
        _ => false,
    }
}
