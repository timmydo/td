//! Writes (DESIGN.md §9, §12, §13, §14): rows and every index entry,
//! uniqueness probes, `check`s, foreign keys queued for the end of the
//! transaction, cascades, blob references, trigram documents, and
//! `on conflict`.

use super::access::Access;
use super::lookup::{encode_key, sort_u32, trigram};
use super::merge::{
    pending_part, read_counter, slice_row, Counter, LISTS_DONE, OVERFLOW_LIST, OVERFLOW_PART,
    PENDING_KEY_SHAPE,
};
use super::value::V;
use super::BUSY_TRIGRAM;
use super::{
    constraint, Buf, Ctx, Executor, Fail, FkCheck, IndexMeta, Reg, CASCADE, FK_CHECKS, TEMP,
};
use td_db::blob::BlobChange;
use td_db::btree::{Direction, Start};
use td_db::engine::Abort;
use td_db::error::Error;
use td_db::key::{self, KEY_COLUMNS, KEY_MAX};
use td_db::row::RowSchema;
use td_db::txn::{Stop, Write};
use td_db::types::Value;
use td_db_client::schema::{IndexKind, Run, TABLE_COLUMNS};
use td_db_plan::{
    ForeignPlan, OnConflict, WriteKind, WritePlan, DELETE_LOG, NONE, PRIMARY_PATH, PUT_LOG,
    ROW_REGISTER, TRIGRAM_PENDING_CAP,
};

fn bad() -> Fail {
    Fail::Invalid("a write the planner did not plan")
}

/// Trigrams a pending part holds (DESIGN.md §14): a posting block's,
/// the most a merge, a delete and a search take a part to hold.
const PART_TRIGRAMS: usize = super::postings::BLOCK;
/// A row with more distinct trigrams is `overflow` (DESIGN.md §14).
pub(crate) const TRIGRAMS_MAX: usize = 65_536;
// The planner's bounds for a row's parts and a part's bytes, its key's
// room beside its trigrams.
const _: () = assert!(TRIGRAMS_MAX.div_ceil(PART_TRIGRAMS) as u64 == td_db_plan::TRIGRAM_PARTS);
const _: () = assert!(
    (PART_TRIGRAMS as u64 * td_db_plan::TRIGRAM_BYTES + super::search::PENDING_KEY as u64)
        == td_db_plan::TRIGRAM_PART
);
const ROW: usize = ROW_REGISTER as usize;
/// A pending row whose parts are not the ones its number's lists give:
/// a delete refuses it rather than leave parts it would not reach.
const PENDING_ROW_PARTS: Fail = Fail::Invalid("a pending row of other parts than its lists");

impl Executor<'_> {
    pub(crate) fn write<A: Access>(&mut self, a: &mut A, cx: &Ctx<'_>, w: u32) -> Result<(), Fail> {
        let wp = *self.p.writes().get(w as usize).ok_or_else(bad)?;
        if wp.kind == WriteKind::Insert {
            return self.insert_rows(a, cx, &wp);
        }
        for k in wp.guard.ids() {
            let g = *self.p.conds().get(k as usize).ok_or_else(bad)?;
            if !self.test(a, cx, g)? {
                return Ok(());
            }
        }
        let mark = self.st.top;
        let mut walk = self.open(a, cx, wp.source)?;
        let r = (|| {
            while self.step(a, cx, &mut walk)? {
                let reg = walk.reg;
                if wp.kind == WriteKind::Update {
                    self.update_one(a, cx, &wp, reg, wp.assigns)?;
                } else {
                    let t = wp.table;
                    self.delete_one(a, cx, t, reg, 0)?;
                    self.returning(a, cx, &wp)?;
                }
                self.spend(cx, a.visits())?;
            }
            Ok(())
        })();
        self.end(a, &mut walk);
        self.st.top = mark;
        r
    }

    fn insert_rows<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        wp: &WritePlan,
    ) -> Result<(), Fail> {
        let mark = self.st.top;
        let r = self.insert_at(a, cx, wp);
        self.st.top = mark;
        r
    }

    fn insert_at<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        wp: &WritePlan,
    ) -> Result<(), Fail> {
        let tm = self.meta.table(wp.table)?;
        let reg = usize::from(wp.reg);
        // The values see no row, and are planned before the register
        // is: an `exists` among them takes it, so it is bound after.
        let mut cells = [V::Null; TABLE_COLUMNS];
        for (off, c) in (tm.first..tm.first.saturating_add(tm.ncols as u32)).enumerate() {
            if let Some(d) = self.c.default_of(c) {
                *cells.get_mut(off).ok_or_else(bad)? = d;
            }
        }
        for i in wp.assigns.ids() {
            let prog = *self.p.assigns().get(i as usize).ok_or_else(bad)?;
            let col = self.s.assigns().get(i as usize).ok_or_else(bad)?.column;
            let v = self.eval(a, cx, prog)?;
            let off = col.checked_sub(tm.first).ok_or_else(bad)? as usize;
            *cells.get_mut(off).ok_or_else(bad)? = v;
        }
        self.bind(reg, wp.table, PRIMARY_PATH)?;
        self.set_cells(reg, cells)?;
        let klen = self.encode_pk(cx, wp.table, reg)?;
        // The primary key conflict probe.
        let found = {
            let key = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
            a.get(tm.tree, key, &mut self.scr.rbuf)?
        };
        if let Some(vlen) = found {
            return match wp.conflict {
                OnConflict::Abort => Err(constraint(cx, 0)),
                OnConflict::Ignore => Ok(()),
                OnConflict::Update(set) => {
                    // The stored row, which `set` reads.
                    let r = *self.st.regs.get(reg).ok_or_else(bad)?;
                    self.copy_in(r.buf.key, klen, true)?;
                    self.copy_in(r.buf.row, vlen, false)?;
                    if let Some(x) = self.st.regs.get_mut(reg) {
                        x.buf.key.len = klen;
                        x.buf.row.len = vlen;
                    }
                    self.load(reg)?;
                    self.update_one(a, cx, wp, reg, set)
                }
            };
        }
        self.alias(reg, ROW)?;
        self.checks(a, cx, wp.table)?;
        let rlen = self.encode_row(cx, wp.table, reg)?;
        self.put_row(a, tm.tree, klen, Some(rlen))?;
        let all = u16::MAX;
        self.entries(a, cx, wp.table, all, true)?;
        self.parent_checks(cx, wp.table, reg, u64::MAX)?;
        self.blobs(a, cx, wp.table, None, reg, u64::MAX)?;
        self.returning(a, cx, wp)?;
        self.spend(cx, a.visits())
    }

    /// Update the row in `reg` by `set`, then its `returning`.
    fn update_one<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        wp: &WritePlan,
        reg: usize,
        set: Run,
    ) -> Result<(), Fail> {
        let mark = self.st.top;
        let r = self.update_at(a, cx, wp, reg, set);
        self.st.top = mark;
        r
    }

    fn update_at<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        wp: &WritePlan,
        reg: usize,
        set: Run,
    ) -> Result<(), Fail> {
        let t = self.s.tables().get(wp.table as usize).ok_or_else(bad)?;
        let tm = self.meta.table(wp.table)?;
        let old = *self.st.regs.get(reg).ok_or_else(bad)?;
        // Every value reads the old row before any is assigned.
        let mut cells = old.cells;
        for i in set.ids() {
            let prog = *self.p.assigns().get(i as usize).ok_or_else(bad)?;
            let col = self.s.assigns().get(i as usize).ok_or_else(bad)?.column;
            let v = self.eval(a, cx, prog)?;
            let off = col.checked_sub(tm.first).ok_or_else(bad)? as usize;
            *cells.get_mut(off).ok_or_else(bad)? = v;
        }
        let row = self.carve(t.row_max as usize)?;
        *self.st.regs.get_mut(TEMP).ok_or_else(bad)? = Reg {
            table: wp.table,
            buf: super::Layout {
                key: old.buf.key,
                row,
                ..old.buf
            },
            loaded: true,
            cells,
        };
        let klen = old.buf.key.len;
        self.copy_out(old.buf.key, klen)?;
        // The old entries out, then the new row's in.
        self.alias(reg, ROW)?;
        self.entries(a, cx, wp.table, wp.indexes, false)?;
        self.alias(TEMP, ROW)?;
        self.checks(a, cx, wp.table)?;
        let rlen = self.encode_row(cx, wp.table, TEMP)?;
        self.copy_out(old.buf.key, klen)?;
        self.put_row(a, tm.tree, klen, Some(rlen))?;
        self.entries(a, cx, wp.table, wp.indexes, true)?;
        self.parent_checks(cx, wp.table, TEMP, wp.changed)?;
        self.blobs(a, cx, wp.table, Some(reg), TEMP, wp.changed)?;
        // The new row's image is written and its cells borrow none of
        // it: released, as planning counts it, before an `exists` in
        // `returning` takes the arena.
        self.st.top = row.at;
        // `returning` reads the row written.
        if let Some(r) = self.st.regs.get_mut(reg) {
            r.cells = cells;
        }
        self.returning(a, cx, wp)?;
        self.spend(cx, a.visits())
    }

    /// Delete the row in `reg`: its entries, blobs and row, then each
    /// foreign key referencing it, a child check or a cascade.
    fn delete_one<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        table: u32,
        reg: usize,
        depth: usize,
    ) -> Result<(), Fail> {
        let tm = self.meta.table(table)?;
        self.alias(reg, ROW)?;
        self.entries(a, cx, table, u16::MAX, false)?;
        self.blobs(a, cx, table, Some(reg), usize::MAX, u64::MAX)?;
        let r = *self.st.regs.get(reg).ok_or_else(bad)?;
        let klen = r.buf.key.len;
        self.copy_out(r.buf.key, klen)?;
        self.put_row(a, tm.tree, klen, None)?;
        let referenced = self
            .p
            .tables()
            .get(table as usize)
            .ok_or_else(bad)?
            .referenced;
        for k in referenced.ids() {
            let f = *self.p.refs().get(k as usize).ok_or_else(bad)?;
            let fp = *self.p.foreign_keys().get(f as usize).ok_or_else(bad)?;
            if fp.cascade == 0 {
                self.child_check(cx, &fp, f, reg)?;
            } else {
                self.cascade(a, cx, &fp, reg, depth)?;
            }
        }
        Ok(())
    }

    /// `on delete cascade(N)`: delete up to N children of the row in
    /// `parent` by range on their path, refusing an N+1th.
    fn cascade<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        fp: &ForeignPlan,
        parent: usize,
        depth: usize,
    ) -> Result<(), Fail> {
        let reg = CASCADE
            .checked_add(depth)
            .filter(|&r| r < self.st.regs.len())
            .ok_or_else(bad)?;
        let mark = self.st.top;
        let plen = self.child_prefix(cx, fp, parent)?;
        self.bind(reg, fp.child, fp.child_path)?;
        let r = self.cascade_at(a, cx, fp, reg, plen, depth);
        self.st.top = mark;
        r
    }

    fn cascade_at<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        fp: &ForeignPlan,
        reg: usize,
        plen: usize,
        depth: usize,
    ) -> Result<(), Fail> {
        let r = *self.st.regs.get(reg).ok_or_else(bad)?;
        // The prefix in the low bound, its end in the high one.
        self.copy_in(r.buf.lo, plen, true)?;
        self.copy_in(r.buf.hi, plen, true)?;
        let hi_len = {
            let hi = self
                .st
                .arena
                .get_mut(r.buf.hi.at..r.buf.hi.at + plen)
                .ok_or_else(bad)?;
            key::prefix_end(hi)
        };
        let index = if fp.child_path == PRIMARY_PATH {
            None
        } else {
            Some(self.meta.index(fp.child_path)?)
        };
        let tree = match index {
            Some(ix) => ix.tree,
            None => self.meta.table(fp.child)?.tree,
        };
        let table_tree = self.meta.table(fp.child)?.tree;
        let mut cur = {
            let lo = self
                .st
                .arena
                .get(r.buf.lo.at..r.buf.lo.at + plen)
                .ok_or_else(bad)?;
            let hi = match hi_len {
                Some(n) => Start::Excluded(
                    self.st
                        .arena
                        .get(r.buf.hi.at..r.buf.hi.at + n)
                        .ok_or_else(bad)?,
                ),
                None => Start::Edge,
            };
            a.open(tree, Direction::Forward, Start::Included(lo), hi)?
        };
        let res = (|| {
            let mut n = 0u32;
            loop {
                let (kb, vb) = match index {
                    Some(_) => (r.buf.ekey, r.buf.evalue),
                    None => (r.buf.key, r.buf.row),
                };
                let got = {
                    let (k, v) = super::lookup::rw_rw(&mut self.st.arena, kb, vb)?;
                    a.next(&mut cur, k, v)?
                };
                let Some((kl, vl)) = got else {
                    return Ok(());
                };
                if n >= fp.cascade {
                    // An N+1th child.
                    return Err(constraint(cx, 0));
                }
                n += 1;
                if let Some(x) = self.st.regs.get_mut(reg) {
                    if index.is_some() {
                        x.buf.ekey.len = kl;
                        x.buf.evalue.len = vl;
                    } else {
                        x.buf.key.len = kl;
                        x.buf.row.len = vl;
                    }
                }
                if let Some(ix) = index {
                    let rr = *self.st.regs.get(reg).ok_or_else(bad)?;
                    let klen = self.pk_of_entry(&ix, fp.child, &rr)?;
                    let found = {
                        let (k, row) = super::lookup::ro_rw(
                            &mut self.st.arena,
                            (rr.buf.key.at, klen),
                            rr.buf.row,
                        )?;
                        a.get(table_tree, k, row)?
                    };
                    let vlen = found.ok_or(Fail::Invalid("an index entry without its row"))?;
                    if let Some(x) = self.st.regs.get_mut(reg) {
                        x.buf.key.len = klen;
                        x.buf.row.len = vlen;
                    }
                }
                self.load(reg)?;
                self.delete_one(a, cx, fp.child, reg, depth + 1)?;
            }
        })();
        a.close(cur);
        res
    }

    /// The row's `returning` items into its let.
    fn returning<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        wp: &WritePlan,
    ) -> Result<(), Fail> {
        let Some(slot) = wp.into else {
            return Ok(());
        };
        let len = self.encode_items(a, cx, wp.returning)?;
        self.let_push_row(slot, len)
    }

    fn let_push_row(&mut self, slot: u16, len: usize) -> Result<(), Fail> {
        let l = self.st.lets.get_mut(usize::from(slot)).ok_or_else(bad)?;
        let at = l.buf.end();
        let end = at.saturating_add(len);
        if end > l.buf.at.saturating_add(l.buf.cap) {
            return Err(Fail::Invalid("a let past its planned rows"));
        }
        l.buf.len += len;
        l.rows += 1;
        let src = self.scr.out.get(..len).ok_or_else(bad)?;
        self.st
            .arena
            .get_mut(at..end)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        Ok(())
    }

    /// The table's `check`s on the row image: false aborts.
    fn checks<A: Access>(&mut self, a: &mut A, cx: &Ctx<'_>, table: u32) -> Result<(), Fail> {
        let checks = self.p.tables().get(table as usize).ok_or_else(bad)?.checks;
        for k in checks.ids() {
            let prog = *self.p.conds().get(k as usize).ok_or_else(bad)?;
            if self.eval(a, cx, prog)? == V::Bool(false) {
                return Err(constraint(cx, 0));
            }
        }
        Ok(())
    }

    /// Put (`Some` row length in `scr.rbuf`) or delete the row whose
    /// key is in `scr.kbuf`.
    pub(super) fn put_row<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        klen: usize,
        row: Option<usize>,
    ) -> Result<(), Fail> {
        if self.frozen.contains(&tree) {
            return Err(Fail::Invalid(super::FROZEN));
        }
        let key = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
        let value = match row {
            Some(n) => Some(self.scr.rbuf.get(..n).ok_or_else(bad)?),
            None => None,
        };
        a.write(Write::Row, tree, key, value)?;
        let s = &mut self.st.spent;
        s.row_writes += 1;
        s.tree_ops += 1;
        s.log_bytes += match row {
            Some(n) => PUT_LOG + (klen + n) as u64,
            None => DELETE_LOG + klen as u64,
        };
        Ok(())
    }

    /// An entry put or deleted, its key in `scr.ekey` and value in
    /// `scr.evalue`.
    pub(super) fn put_entry<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        klen: usize,
        vlen: Option<usize>,
    ) -> Result<(), Fail> {
        let key = self.scr.ekey.get(..klen).ok_or_else(bad)?;
        let value = match vlen {
            Some(n) => Some(self.scr.evalue.get(..n).ok_or_else(bad)?),
            None => None,
        };
        a.write(Write::Entry, tree, key, value)?;
        let s = &mut self.st.spent;
        s.tree_ops += 1;
        s.log_bytes += match vlen {
            Some(n) => PUT_LOG + (klen + n) as u64,
            None => DELETE_LOG + klen as u64,
        };
        Ok(())
    }

    /// Put or delete the entries of the table's indexes in `mask` (a
    /// bit per index of its run) for the row image in [`ROW_REGISTER`].
    pub(super) fn entries<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        table: u32,
        mask: u16,
        put: bool,
    ) -> Result<(), Fail> {
        let t = *self.s.tables().get(table as usize).ok_or_else(bad)?;
        for (k, i) in t.indexes.ids().enumerate() {
            if mask & 1u16.checked_shl(k as u32).unwrap_or(0) == 0 {
                continue;
            }
            let ip = *self.p.indexes().get(i as usize).ok_or_else(bad)?;
            if ip.filter != NONE && !self.test(a, cx, ip.filter)? {
                continue;
            }
            let ix = self.meta.index(i)?;
            if ix.kind == IndexKind::Trigram {
                if put {
                    self.trigram_put(a, cx, &ix)?;
                } else {
                    self.trigram_delete(a, cx, &ix)?;
                }
                continue;
            }
            let (klen, vlen, probe) = self.entry_of(cx, &ix, ROW)?;
            if !put {
                self.put_entry(a, ix.tree, klen, None)?;
                continue;
            }
            if probe {
                let dup = {
                    let key = self.scr.ekey.get(..klen).ok_or_else(bad)?;
                    a.get(ix.tree, key, &mut self.scr.rbuf)?
                };
                if dup.is_some() {
                    return Err(constraint(cx, 0));
                }
            }
            self.put_entry(a, ix.tree, klen, Some(vlen))?;
        }
        Ok(())
    }

    /// Encode the entry of the row in `reg` into `scr.ekey` and
    /// `scr.evalue` (DESIGN.md §9): the lengths, and whether it is a
    /// unique entry to probe.
    pub(super) fn entry_of(
        &mut self,
        cx: &Ctx<'_>,
        ix: &IndexMeta,
        reg: usize,
    ) -> Result<(usize, usize, bool), Fail> {
        let cells = self.st.regs.get(reg).ok_or_else(bad)?.cells;
        let parts = ix.parts.1;
        let all = (ix.parts.0, ix.parts.1 + ix.suffix.1);
        let mut vals = [V::Null; KEY_COLUMNS];
        for (v, &off) in vals.iter_mut().zip(self.meta.offs(all)) {
            *v = *cells.get(usize::from(off)).ok_or_else(bad)?;
        }
        let null = vals.iter().take(parts).any(|v| *v == V::Null);
        let unique = ix.kind == IndexKind::Unique && !null;
        let (m, scr, meta) = self.mem_scr(cx);
        let cols = meta.cols(all);
        if !unique {
            let n = encode_key(
                &m,
                cols,
                vals.get(..cols.len()).ok_or_else(bad)?,
                &mut scr.ekey,
            )?;
            return Ok((n, 0, false));
        }
        let (pc, sc) = cols.split_at(parts);
        let k = encode_key(&m, pc, vals.get(..parts).ok_or_else(bad)?, &mut scr.ekey)?;
        let v = encode_key(
            &m,
            sc,
            vals.get(parts..cols.len()).ok_or_else(bad)?,
            &mut scr.evalue,
        )?;
        Ok((k, v, true))
    }

    /// Set a register's cells, loaded.
    fn set_cells(&mut self, reg: usize, cells: [V; TABLE_COLUMNS]) -> Result<(), Fail> {
        let r = self.st.regs.get_mut(reg).ok_or_else(bad)?;
        r.cells = cells;
        r.loaded = true;
        Ok(())
    }

    /// Encode the primary key of the row in `reg` into `scr.kbuf`.
    pub(super) fn encode_pk(
        &mut self,
        cx: &Ctx<'_>,
        table: u32,
        reg: usize,
    ) -> Result<usize, Fail> {
        let tm = self.meta.table(table)?;
        let cells = self.st.regs.get(reg).ok_or_else(bad)?.cells;
        let mut vals = [V::Null; KEY_COLUMNS];
        for (v, &off) in vals.iter_mut().zip(self.meta.offs(tm.key)) {
            *v = *cells.get(usize::from(off)).ok_or_else(bad)?;
        }
        let n = tm.key.1;
        let (m, scr, meta) = self.mem_scr(cx);
        encode_key(
            &m,
            meta.cols(tm.key),
            vals.get(..n).ok_or_else(bad)?,
            &mut scr.kbuf,
        )
    }

    /// Encode the row value of the row in `reg` into `scr.rbuf`.
    fn encode_row(&mut self, cx: &Ctx<'_>, table: u32, reg: usize) -> Result<usize, Fail> {
        let tm = self.meta.table(table)?;
        let cells = self.st.regs.get(reg).ok_or_else(bad)?.cells;
        let (m, scr, meta) = self.mem_scr(cx);
        let all = meta.fields_of(&tm);
        let offs = meta.field_offs(&tm);
        // A pending migration's program writes the active schema's
        // format: the fields after it must hold their defaults, which
        // that format's rows read (DESIGN.md §15).
        let stored = all
            .iter()
            .take_while(|f| f.since <= tm.write_format)
            .count();
        let fields = all.get(..stored).ok_or_else(bad)?;
        let schema = RowSchema::new(tm.write_format, fields).map_err(|_| bad())?;
        let mut vals = [Value::Null; TABLE_COLUMNS];
        for (i, (v, &off)) in vals.iter_mut().zip(offs).enumerate() {
            *v = m.value(*cells.get(usize::from(off)).ok_or_else(bad)?)?;
            if i >= stored && all.get(i).and_then(|f| f.default) != Some(*v) {
                return Err(Fail::Invalid(
                    "a migration command sets a column the active schema's rows lack",
                ));
            }
        }
        let vals = vals.get(..stored).ok_or_else(bad)?;
        schema
            .encode(vals, &mut scr.rbuf)
            .map_err(|_| Fail::Invalid("a value its column cannot hold"))
    }

    /// Copy `len` bytes of `scr.kbuf` (`key`) or `scr.rbuf` into `b`.
    fn copy_in(&mut self, b: Buf, len: usize, key: bool) -> Result<(), Fail> {
        let src = if key { &self.scr.kbuf } else { &self.scr.rbuf };
        let src = src.get(..len).ok_or_else(bad)?;
        self.st
            .arena
            .get_mut(b.at..b.at.saturating_add(len))
            .ok_or_else(bad)?
            .copy_from_slice(src);
        Ok(())
    }

    /// Copy `len` bytes of an arena span into `scr.kbuf`.
    fn copy_out(&mut self, b: Buf, len: usize) -> Result<(), Fail> {
        let src = self
            .st
            .arena
            .get(b.at..b.at.saturating_add(len))
            .ok_or_else(bad)?;
        self.scr
            .kbuf
            .get_mut(..len)
            .ok_or_else(bad)?
            .copy_from_slice(src);
        Ok(())
    }

    // Blobs.

    /// Blob references of the table's blob columns in `changed`: a
    /// removal for each non-null old value (`old`), an addition for each
    /// new one (`new`, `usize::MAX` for none), where the two differ.
    pub(super) fn blobs<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        table: u32,
        old: Option<usize>,
        new: usize,
        changed: u64,
    ) -> Result<(), Fail> {
        let mask = self.p.tables().get(table as usize).ok_or_else(bad)?.blobs & changed;
        if mask == 0 {
            return Ok(());
        }
        let tm = self.meta.table(table)?;
        for off in 0..tm.ncols {
            if mask & 1u64.checked_shl(off as u32).unwrap_or(0) == 0 {
                continue;
            }
            let get = |r: Option<usize>| -> Result<Option<[u8; 32]>, Fail> {
                let Some(r) = r.filter(|&r| r != usize::MAX) else {
                    return Ok(None);
                };
                let v = *self
                    .st
                    .regs
                    .get(r)
                    .ok_or_else(bad)?
                    .cells
                    .get(off)
                    .ok_or_else(bad)?;
                match self.mem(cx).value(v)? {
                    Value::Blob(id) => Ok(Some(*id)),
                    Value::Null => Ok(None),
                    _ => Err(bad()),
                }
            };
            let (was, now) = (get(old)?, get(Some(new))?);
            if was == now {
                continue;
            }
            if let Some(id) = was {
                a.blob(BlobChange::Remove(id))?;
                self.st.spent.blob_changes += 1;
            }
            if let Some(id) = now {
                let up = cx
                    .uploads
                    .iter()
                    .find(|u| *u.add.id() == id)
                    .ok_or(Fail::Invalid("a blob without its upload"))?;
                a.blob(BlobChange::Add(up.add))?;
                self.st.spent.blob_changes += 1;
            }
        }
        Ok(())
    }

    // Foreign keys.

    /// Queue a parent check for each foreign key of the table whose
    /// columns are in `changed` and not null in the row in `reg`.
    pub(super) fn parent_checks(
        &mut self,
        cx: &Ctx<'_>,
        table: u32,
        reg: usize,
        changed: u64,
    ) -> Result<(), Fail> {
        self.parent_checks_of(cx, table, reg, changed, &|_| true)
    }

    /// The same for the foreign keys `pick` takes.
    pub(super) fn parent_checks_of(
        &mut self,
        cx: &Ctx<'_>,
        table: u32,
        reg: usize,
        changed: u64,
        pick: &dyn Fn(u32) -> bool,
    ) -> Result<(), Fail> {
        let t = *self.s.tables().get(table as usize).ok_or_else(bad)?;
        let tm = self.meta.table(table)?;
        let cells = self.st.regs.get(reg).ok_or_else(bad)?.cells;
        let mut pk = [0u8; KEY_MAX];
        let mut key = [0u8; KEY_MAX];
        let mut pk_len = None;
        for f in t.foreign.ids() {
            let fp = *self.p.foreign_keys().get(f as usize).ok_or_else(bad)?;
            if fp.columns & changed == 0 || !pick(f) {
                continue;
            }
            let fk = *self.s.foreign_keys().get(f as usize).ok_or_else(bad)?;
            let mut vals = [V::Null; KEY_COLUMNS];
            let mut n = 0usize;
            for p in fk.columns.ids() {
                let col = self.s.parts().get(p as usize).ok_or_else(bad)?.column;
                let off = col.checked_sub(tm.first).ok_or_else(bad)? as usize;
                *vals.get_mut(n).ok_or_else(bad)? = *cells.get(off).ok_or_else(bad)?;
                n += 1;
            }
            if vals.iter().take(n).any(|v| *v == V::Null) {
                continue;
            }
            // The child's own key, so that the check at the end can tell
            // whether the row still references the parent.
            let pl = match pk_len {
                Some(l) => l,
                None => {
                    let l = self.encode_pk(cx, table, reg)?;
                    let src = self.scr.kbuf.get(..l).ok_or_else(bad)?;
                    pk.get_mut(..l).ok_or_else(bad)?.copy_from_slice(src);
                    pk_len = Some(l);
                    l
                }
            };
            let parent = self.meta.table(fp.parent)?;
            let kl = {
                let (m, _, meta) = self.mem_scr(cx);
                encode_key(
                    &m,
                    meta.cols(parent.key),
                    vals.get(..n).ok_or_else(bad)?,
                    &mut key,
                )?
            };
            let check = FkCheck {
                parent_tree: parent.tree,
                child_tree: u32::MAX,
                child_table: table,
                fk: f,
                call: cx.call,
                ..FkCheck::default()
            };
            let key = key.get(..kl).ok_or_else(bad)?;
            self.fk_push(cx, check, key, pk.get(..pl).ok_or_else(bad)?)?;
        }
        Ok(())
    }

    /// Encode the child path prefix of the row in `parent` for `fp` into
    /// `scr.kbuf`: the parent's key values over the leading columns of
    /// the path the child is read by. Returns its length.
    fn child_prefix(
        &mut self,
        cx: &Ctx<'_>,
        fp: &ForeignPlan,
        parent: usize,
    ) -> Result<usize, Fail> {
        let pm = self.meta.table(fp.parent)?;
        let cells = self.st.regs.get(parent).ok_or_else(bad)?.cells;
        let mut vals = [V::Null; KEY_COLUMNS];
        for (v, &off) in vals.iter_mut().zip(self.meta.offs(pm.key)) {
            *v = *cells.get(usize::from(off)).ok_or_else(bad)?;
        }
        let n = pm.key.1;
        let range = if fp.child_path == PRIMARY_PATH {
            self.meta.table(fp.child)?.key
        } else {
            self.meta.index(fp.child_path)?.parts
        };
        let (m, scr, meta) = self.mem_scr(cx);
        let cols = meta.cols(range).get(..n).ok_or_else(bad)?;
        encode_key(&m, cols, vals.get(..n).ok_or_else(bad)?, &mut scr.kbuf)
    }

    /// Queue the child check of a deleted parent row in `parent`.
    pub(super) fn child_check(
        &mut self,
        cx: &Ctx<'_>,
        fp: &ForeignPlan,
        fk: u32,
        parent: usize,
    ) -> Result<(), Fail> {
        let r = *self.st.regs.get(parent).ok_or_else(bad)?;
        let plen = self.child_prefix(cx, fp, parent)?;
        let mut prefix = [0u8; KEY_MAX];
        let src = self.scr.kbuf.get(..plen).ok_or_else(bad)?;
        prefix.get_mut(..plen).ok_or_else(bad)?.copy_from_slice(src);
        let child_tree = if fp.child_path == PRIMARY_PATH {
            self.meta.table(fp.child)?.tree
        } else {
            self.meta.index(fp.child_path)?.tree
        };
        let check = FkCheck {
            parent_tree: self.meta.table(fp.parent)?.tree,
            child_tree,
            child_table: fp.child,
            fk,
            call: cx.call,
            ..FkCheck::default()
        };
        let mut key = [0u8; KEY_MAX];
        let src = self
            .st
            .arena
            .get(r.buf.key.at..r.buf.key.end())
            .ok_or_else(bad)?;
        key.get_mut(..src.len())
            .ok_or_else(bad)?
            .copy_from_slice(src);
        let klen = src.len();
        self.fk_push(
            cx,
            check,
            key.get(..klen).ok_or_else(bad)?,
            prefix.get(..plen).ok_or_else(bad)?,
        )
    }

    /// Queue a check: the parent's key, and the child's key (a parent
    /// check) or path prefix (a child check); once per distinct check.
    pub(super) fn fk_push(
        &mut self,
        cx: &Ctx<'_>,
        c: FkCheck,
        key: &[u8],
        extra: &[u8],
    ) -> Result<(), Fail> {
        self.st.spent.fk_checks += 1;
        // A check is its parent, child path, child table and foreign
        // key, and its bytes: two foreign keys of a table to one parent,
        // or two tables' rows of equal keys, are distinct checks.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ self.st.fk_seed;
        let ids = [c.parent_tree, c.child_tree, c.child_table, c.fk];
        for b in ids.iter().flat_map(|x| x.to_le_bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        for b in key.iter().chain(extra) {
            h = (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
        }
        let slots = self.st.fk_set.len();
        let mut i = (h as usize) % slots.max(1);
        loop {
            let at = *self.st.fk_set.get(i).ok_or_else(bad)?;
            if at == u32::MAX {
                break;
            }
            let q = *self.st.fk.get(at as usize).ok_or_else(bad)?;
            let same = q.parent_tree == c.parent_tree
                && q.child_tree == c.child_tree
                && q.child_table == c.child_table
                && q.fk == c.fk
                && self.st.fk_bytes.get(q.key.0..q.key.0 + q.key.1) == Some(key)
                && self.st.fk_bytes.get(q.extra.0..q.extra.0 + q.extra.1) == Some(extra);
            if same {
                return Ok(());
            }
            i = (i + 1) % slots;
        }
        let used = self.st.fk_used;
        let n = self.st.fk_n;
        let end = used + key.len() + extra.len();
        if n >= FK_CHECKS || end > self.st.fk_bytes.len() {
            return Err(super::budget(cx));
        }
        let mid = used + key.len();
        self.st
            .fk_bytes
            .get_mut(used..mid)
            .ok_or_else(bad)?
            .copy_from_slice(key);
        self.st
            .fk_bytes
            .get_mut(mid..end)
            .ok_or_else(bad)?
            .copy_from_slice(extra);
        *self.st.fk.get_mut(n).ok_or_else(bad)? = FkCheck {
            key: (used, key.len()),
            extra: (mid, extra.len()),
            ..c
        };
        *self.st.fk_set.get_mut(i).ok_or_else(bad)? = u32::try_from(n).map_err(|_| bad())?;
        self.st.fk_n = n + 1;
        self.st.fk_used = end;
        Ok(())
    }

    /// Run the transaction's queued foreign key checks, in the order
    /// queued: the first failing aborts, naming the call that queued it.
    /// A parent check fails when the parent is missing and the child row
    /// still references it; a child check when the parent is missing and
    /// a row is under the child path's prefix.
    pub(crate) fn fk_checks<A: Access>(&mut self, a: &mut A) -> Result<(), Fail> {
        match self.fk_failed(a)? {
            Some(c) => Err(Fail::Stop(Stop::Abort(Abort::Constraint {
                call: c.call,
                code: 0,
            }))),
            None => Ok(()),
        }
    }

    /// The first queued check that fails, if any.
    pub(super) fn fk_failed<A: Access>(&mut self, a: &mut A) -> Result<Option<FkCheck>, Fail> {
        for i in 0..self.st.fk_n {
            let c = *self.st.fk.get(i).ok_or_else(bad)?;
            let fail = Ok(Some(c));
            let key = self
                .st
                .fk_bytes
                .get(c.key.0..c.key.0 + c.key.1)
                .ok_or_else(bad)?;
            if a.get(c.parent_tree, key, &mut self.scr.rbuf)?.is_some() {
                continue;
            }
            let extra = self
                .st
                .fk_bytes
                .get(c.extra.0..c.extra.0 + c.extra.1)
                .ok_or_else(bad)?;
            if c.child_tree == u32::MAX {
                if self.still_references(a, &c)? {
                    return fail;
                }
                continue;
            }
            let mut end = [0u8; KEY_MAX];
            end.get_mut(..extra.len())
                .ok_or_else(bad)?
                .copy_from_slice(extra);
            let hi = match key::prefix_end(end.get_mut(..extra.len()).ok_or_else(bad)?) {
                Some(n) => Start::Excluded(end.get(..n).ok_or_else(bad)?),
                None => Start::Edge,
            };
            let mut cur = a.open(c.child_tree, Direction::Forward, Start::Included(extra), hi)?;
            let found = a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.rbuf);
            a.close(cur);
            if found?.is_some() {
                return fail;
            }
        }
        Ok(None)
    }

    /// Whether the child row a parent check names still exists with the
    /// foreign key values the check was queued for.
    fn still_references<A: Access>(&mut self, a: &mut A, c: &FkCheck) -> Result<bool, Fail> {
        let tm = self.meta.table(c.child_table)?;
        let pk = self
            .st
            .fk_bytes
            .get(c.extra.0..c.extra.0 + c.extra.1)
            .ok_or_else(bad)?;
        let Some(vlen) = a.get(tm.tree, pk, &mut self.scr.rbuf)? else {
            return Ok(false);
        };
        let fk = *self.s.foreign_keys().get(c.fk as usize).ok_or_else(bad)?;
        let parent = self.meta.table(
            self.p
                .foreign_keys()
                .get(c.fk as usize)
                .ok_or_else(bad)?
                .parent,
        )?;
        let mut by_col = [Value::Null; TABLE_COLUMNS];
        let mut scratch = [0u8; KEY_MAX];
        let mut kv = [Value::Null; KEY_COLUMNS];
        let kv = kv.get_mut(..tm.key.1).ok_or_else(bad)?;
        key::decode(self.meta.cols(tm.key), pk, &mut scratch, kv)
            .map_err(|_| Fail::Invalid("a key that does not decode"))?;
        for (v, &off) in kv.iter().zip(self.meta.offs(tm.key)) {
            *by_col.get_mut(usize::from(off)).ok_or_else(bad)? = *v;
        }
        let row = self.scr.rbuf.get(..vlen).ok_or_else(bad)?;
        let schema = RowSchema::new(tm.format, self.meta.fields_of(&tm)).map_err(|_| bad())?;
        let decoded = schema
            .decode(row)
            .map_err(|_| Fail::Invalid("a row that does not decode"))?;
        for (i, &off) in self.meta.field_offs(&tm).iter().enumerate() {
            *by_col.get_mut(usize::from(off)).ok_or_else(bad)? = decoded
                .get(i)
                .map_err(|_| Fail::Invalid("a row that does not decode"))?;
        }
        let mut vals = [Value::Null; KEY_COLUMNS];
        let mut n = 0usize;
        for p in fk.columns.ids() {
            let col = self.s.parts().get(p as usize).ok_or_else(bad)?.column;
            let off = col.checked_sub(tm.first).ok_or_else(bad)? as usize;
            *vals.get_mut(n).ok_or_else(bad)? = *by_col.get(off).ok_or_else(bad)?;
            n += 1;
        }
        if vals.iter().take(n).any(Value::is_null) {
            return Ok(false);
        }
        let mut now = [0u8; KEY_MAX];
        let len = key::encode(
            self.meta.cols(parent.key),
            vals.get(..n).ok_or_else(bad)?,
            &mut now,
        )
        .map_err(|_| bad())?;
        let queued = self
            .st
            .fk_bytes
            .get(c.key.0..c.key.0 + c.key.1)
            .ok_or_else(bad)?;
        Ok(now.get(..len) == Some(queued))
    }

    // Trigram documents (DESIGN.md §14).

    /// The trigram index's scope for the row image in [`ROW_REGISTER`],
    /// encoded at `out`'s start.
    pub(super) fn scope(
        &self,
        cx: &Ctx<'_>,
        ix: &IndexMeta,
        out: &mut [u8],
    ) -> Result<usize, Fail> {
        let cells = self.st.regs.get(ROW).ok_or_else(bad)?.cells;
        let mut vals = [V::Null; KEY_COLUMNS];
        for (v, &off) in vals.iter_mut().zip(self.meta.offs(ix.parts)) {
            *v = *cells.get(usize::from(off)).ok_or_else(bad)?;
        }
        let m = self.mem(cx);
        encode_key(
            &m,
            self.meta.cols(ix.parts),
            vals.get(..ix.parts.1).ok_or_else(bad)?,
            out,
        )
    }

    /// Index the row image's document: a new number, mapped both ways,
    /// and its trigram set in pending parts.
    pub(super) fn trigram_put<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        ix: &IndexMeta,
    ) -> Result<(), Fail> {
        let cells = self.st.regs.get(ROW).ok_or_else(bad)?.cells;
        let v = *cells.get(ix.indexed).ok_or_else(bad)?;
        if v == V::Null {
            return Ok(());
        }
        let mark = self.st.top;
        let r = self.trigram_put_at(a, cx, ix, v);
        self.st.top = mark;
        r
    }

    fn trigram_put_at<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        ix: &IndexMeta,
        v: V,
    ) -> Result<(), Fail> {
        // The set, sorted and distinct: a text's in `scr.tset`, big
        // endian; an upload's read in place, never copied whole.
        let (set, n, overflow) = match v {
            V::Text(l) => {
                let len = l.len as usize;
                let n = len.saturating_sub(2);
                for i in 0..n {
                    let t = {
                        let b = self.mem(cx).bytes(l)?;
                        trigram(b.get(i..i + 3).ok_or_else(bad)?)
                    };
                    self.scr
                        .tset
                        .get_mut(4 * i..4 * i + 4)
                        .ok_or_else(bad)?
                        .copy_from_slice(&t.to_be_bytes());
                }
                let s = self.scr.tset.get_mut(..4 * n).ok_or_else(bad)?;
                let n = sort_u32(s, n);
                (None, n, n > TRIGRAMS_MAX)
            }
            V::Blob(l) => {
                let id = <[u8; 32]>::try_from(self.mem(cx).bytes(l)?).map_err(|_| bad())?;
                let up = cx
                    .uploads
                    .iter()
                    .find(|u| *u.add.id() == id)
                    .ok_or(Fail::Invalid("a blob without its upload"))?;
                match up.trigrams {
                    Some(t) if t.len() <= TRIGRAMS_MAX => {
                        let sorted = t.windows(2).all(|w| w.first() < w.get(1));
                        if !sorted || t.iter().any(|&x| x >= 1 << 24) {
                            return Err(Fail::Invalid("an upload's trigrams not a set"));
                        }
                        (Some(t), t.len(), false)
                    }
                    _ => (None, 0, true),
                }
            }
            _ => return Err(bad()),
        };
        let back = ix.tree.saturating_add(1);
        let pending = ix.tree.saturating_add(2);
        // The counter: the next number, never reused, and the rows
        // pending, at most the cap (DESIGN.md §14).
        let c = read_counter(a, back, &mut self.scr.evalue)?;
        if c.pending >= TRIGRAM_PENDING_CAP {
            return Err(Fail::Stop(Stop::Error(Error::Busy(BUSY_TRIGRAM))));
        }
        let num = c.next;
        let next = Counter {
            next: num
                .checked_add(1)
                .ok_or(Fail::Invalid("trigram numbers spent"))?,
            pending: c.pending + 1,
            ..c
        };
        // The lists a merge puts the row in, kept with its number so a
        // delete after the merge counts them stale.
        let lists = if overflow { 1 } else { n };
        let lists = u32::try_from(lists).map_err(|_| bad())?;
        let n8 = next.encode(&mut self.scr.evalue)?;
        self.put_entry(a, back, 0, Some(n8))?;
        // Scope and number to primary key, and back.
        let mut skey = [0u8; KEY_MAX];
        let slen = self.scope(cx, ix, &mut skey)?;
        let klen = self.encode_pk(cx, ix.table, ROW)?;
        let nb = num.to_be_bytes();
        let mk = slen + 4;
        self.scr
            .ekey
            .get_mut(..slen)
            .ok_or_else(bad)?
            .copy_from_slice(skey.get(..slen).ok_or_else(bad)?);
        self.scr
            .ekey
            .get_mut(slen..mk)
            .ok_or_else(bad)?
            .copy_from_slice(&nb);
        let pk = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
        self.scr
            .evalue
            .get_mut(..klen)
            .ok_or_else(bad)?
            .copy_from_slice(pk);
        self.put_entry(a, ix.tree, mk, Some(klen))?;
        let pk = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
        self.scr
            .ekey
            .get_mut(..klen)
            .ok_or_else(bad)?
            .copy_from_slice(pk);
        let v = self.scr.evalue.get_mut(..8).ok_or_else(bad)?;
        v.get_mut(..4).ok_or_else(bad)?.copy_from_slice(&nb);
        v.get_mut(4..)
            .ok_or_else(bad)?
            .copy_from_slice(&lists.to_be_bytes());
        self.put_entry(a, back, klen, Some(8))?;
        // Pending parts, or the overflow marker; an empty set is one
        // empty part, so a term without trigrams still finds the row.
        self.scr
            .ekey
            .get_mut(..slen)
            .ok_or_else(bad)?
            .copy_from_slice(skey.get(..slen).ok_or_else(bad)?);
        self.scr
            .ekey
            .get_mut(slen..mk)
            .ok_or_else(bad)?
            .copy_from_slice(&nb);
        if overflow {
            *self.scr.ekey.get_mut(mk).ok_or_else(bad)? = OVERFLOW_PART;
            return self.put_part(a, pending, mk + 1, 0);
        }
        let parts = n.div_ceil(PART_TRIGRAMS).max(1);
        for p in 0..parts {
            let from = p * PART_TRIGRAMS;
            let to = (from + PART_TRIGRAMS).min(n);
            match set {
                Some(t) => {
                    let src = t.get(from..to).ok_or_else(bad)?;
                    let dst = self.scr.part.get_mut(..4 * src.len()).ok_or_else(bad)?;
                    for (d, x) in dst.chunks_mut(4).zip(src) {
                        d.copy_from_slice(&x.to_be_bytes());
                    }
                }
                None => {
                    let src = self.scr.tset.get(4 * from..4 * to).ok_or_else(bad)?;
                    self.scr
                        .part
                        .get_mut(..src.len())
                        .ok_or_else(bad)?
                        .copy_from_slice(src);
                }
            }
            *self.scr.ekey.get_mut(mk).ok_or_else(bad)? = u8::try_from(p).map_err(|_| bad())?;
            self.put_part(a, pending, mk + 1, 4 * (to - from))?;
        }
        Ok(())
    }

    /// A pending part: key in `scr.ekey`, value in `scr.part`.
    fn put_part<A: Access>(
        &mut self,
        a: &mut A,
        tree: u32,
        klen: usize,
        vlen: usize,
    ) -> Result<(), Fail> {
        let key = self.scr.ekey.get(..klen).ok_or_else(bad)?;
        let value = self.scr.part.get(..vlen).ok_or_else(bad)?;
        a.write(Write::Entry, tree, key, Some(value))?;
        let s = &mut self.st.spent;
        s.tree_ops += 1;
        s.log_bytes += PUT_LOG + (klen + vlen) as u64;
        Ok(())
    }

    /// Unindex the row image's document: its number's mappings, its
    /// pending parts and, if it had any, its place in the pending
    /// count. Every number of it postings hold is counted stale, for a
    /// vacuum to drop (DESIGN.md §14): with no parts a merge took it
    /// into all its lists; with parts, a slice under way may have put
    /// it in some.
    ///
    /// Of its parts it reads the first and the last left, and in a
    /// slice whose lists are under way the one its next list starts in;
    /// the rest it deletes by key, its number's lists giving how many
    /// it has. So it reads a few pages however many parts the row has,
    /// and a transaction deleting many pending rows stays within its
    /// storage reads (DESIGN.md §12).
    pub(super) fn trigram_delete<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        ix: &IndexMeta,
    ) -> Result<(), Fail> {
        let back = ix.tree.saturating_add(1);
        let pending = ix.tree.saturating_add(2);
        let klen = self.encode_pk(cx, ix.table, ROW)?;
        let (num, lists) = {
            let key = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
            match a.get(back, key, &mut self.scr.evalue)? {
                Some(8) => {
                    let v = self.scr.evalue.get(..8).ok_or_else(bad)?;
                    let (n, l) = v.split_at(4);
                    let n = <[u8; 4]>::try_from(n).map_err(|_| bad())?;
                    let l = <[u8; 4]>::try_from(l).map_err(|_| bad())?;
                    (n, u32::from_be_bytes(l))
                }
                Some(_) => return Err(Fail::Invalid("a trigram number of another shape")),
                None => return Ok(()),
            }
        };
        let pk = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
        self.scr
            .ekey
            .get_mut(..klen)
            .ok_or_else(bad)?
            .copy_from_slice(pk);
        self.put_entry(a, back, klen, None)?;
        let mut skey = [0u8; KEY_MAX];
        let slen = self.scope(cx, ix, &mut skey)?;
        skey.get_mut(slen..slen + 4)
            .ok_or_else(bad)?
            .copy_from_slice(&num);
        let mk = slen + 4;
        self.scr
            .ekey
            .get_mut(..mk)
            .ok_or_else(bad)?
            .copy_from_slice(skey.get(..mk).ok_or_else(bad)?);
        self.put_entry(a, ix.tree, mk, None)?;
        let mut end = skey;
        let hi_len = key::prefix_end(end.get_mut(..mk).ok_or_else(bad)?);
        let prefix = skey.get(..mk).ok_or_else(bad)?;
        let end = match hi_len {
            Some(n) => Some(end.get(..n).ok_or_else(bad)?),
            None => None,
        };
        let first = self.pending_edge(a, pending, prefix, end, Direction::Forward)?;
        let counts = ix.tree.saturating_add(4);
        // The numbers a slice under way has put in lists: every one once
        // its lists are done, its parts then perhaps partly finished,
        // else its trigrams below the next list, whose parts are all
        // still here. A later list never takes the row: a merge reads
        // its lists from the parts this deletes.
        let mut merged = 0u64;
        if let Some(p0) = first {
            let last = self
                .pending_edge(a, pending, prefix, end, Direction::Reverse)?
                .ok_or_else(bad)?;
            // An overflow row's one part, else a part for each 960
            // lists, at least one: finishing deletes a row's parts
            // from its first, so the last is always left.
            // Lists past a row's most, or an overflow row's other than
            // one, are no row's: their parts could pass the delete's
            // planned tree operations or meet the overflow part.
            let over = p0 == OVERFLOW_PART;
            let want = if over {
                if lists != 1 {
                    return Err(PENDING_ROW_PARTS);
                }
                OVERFLOW_PART
            } else {
                let lists = usize::try_from(lists).map_err(|_| PENDING_ROW_PARTS)?;
                if lists > TRIGRAMS_MAX {
                    return Err(PENDING_ROW_PARTS);
                }
                let parts = lists.div_ceil(PART_TRIGRAMS).max(1);
                u8::try_from(parts - 1).map_err(|_| PENDING_ROW_PARTS)?
            };
            if last != want {
                return Err(PENDING_ROW_PARTS);
            }
            let scope = skey.get(..slen).ok_or_else(bad)?;
            let n = u32::from_be_bytes(num);
            merged = match slice_row(a, counts, scope, n, &mut self.scr.evalue)? {
                None => 0,
                Some(r) if r.next == LISTS_DONE || r.done => u64::from(lists),
                Some(r) if over => u64::from(OVERFLOW_LIST < r.next),
                Some(r) => {
                    // The whole parts before its next list's, then that
                    // part's trigrams below it.
                    self.scr
                        .ekey
                        .get_mut(..mk)
                        .ok_or_else(bad)?
                        .copy_from_slice(prefix);
                    *self.scr.ekey.get_mut(mk).ok_or_else(bad)? = r.part;
                    let k = self.scr.ekey.get(..mk + 1).ok_or_else(bad)?;
                    let vl = a
                        .get(pending, k, &mut self.scr.part)?
                        .ok_or(PENDING_ROW_PARTS)?;
                    let v = self.scr.part.get(..vl).ok_or_else(bad)?;
                    let c = pending_part(r.part, v)?;
                    let below = c
                        .iter()
                        .filter(|x| u32::from_be_bytes(**x) < r.next)
                        .count();
                    u64::from(r.part) * PART_TRIGRAMS as u64 + below as u64
                }
            };
            for p in p0..=last {
                self.scr
                    .ekey
                    .get_mut(..mk)
                    .ok_or_else(bad)?
                    .copy_from_slice(prefix);
                *self.scr.ekey.get_mut(mk).ok_or_else(bad)? = p;
                self.put_entry(a, pending, mk + 1, None)?;
            }
        }
        // Still pending: one row fewer, and what a slice merged of it
        // stale. Merged: its lists' numbers stale. Vacuum drops them.
        let c = read_counter(a, back, &mut self.scr.evalue)?;
        let less = if first.is_some() {
            Counter {
                pending: c
                    .pending
                    .checked_sub(1)
                    .ok_or(Fail::Invalid("a trigram counter short of its rows"))?,
                stale: c
                    .stale
                    .saturating_add(u32::try_from(merged).unwrap_or(u32::MAX)),
                ..c
            }
        } else {
            Counter {
                stale: c.stale.saturating_add(lists),
                ..c
            }
        };
        if less != c {
            let n = less.encode(&mut self.scr.evalue)?;
            self.put_entry(a, back, 0, Some(n))?;
        }
        Ok(())
    }

    /// The first or last pending entry of a row, `prefix` its scope and
    /// number and `end` past them, its key and shape checked as a merge
    /// reads them: its part.
    fn pending_edge<A: Access>(
        &mut self,
        a: &mut A,
        pending: u32,
        prefix: &[u8],
        end: Option<&[u8]>,
        dir: Direction,
    ) -> Result<Option<u8>, Fail> {
        let hi = match end {
            Some(e) => Start::Excluded(e),
            None => Start::Edge,
        };
        let mut cur = a.open(pending, dir, Start::Included(prefix), hi)?;
        let got = a.next(&mut cur, &mut self.scr.ekey, &mut self.scr.part);
        a.close(cur);
        let Some((kl, vl)) = got? else {
            return Ok(None);
        };
        if kl != prefix.len() + 1 {
            return Err(PENDING_KEY_SHAPE);
        }
        let part = *self.scr.ekey.get(prefix.len()).ok_or_else(bad)?;
        pending_part(part, self.scr.part.get(..vl).ok_or_else(bad)?)?;
        Ok(Some(part))
    }
}
