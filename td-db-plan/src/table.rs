//! What every write to a table owes (DESIGN.md §9, §12, §13, §14):
//! its row and every index entry, uniqueness probes, `check`s, foreign
//! key checks at the transaction's end, blob references, and for a
//! delete the cascade or child check of each foreign key referencing
//! the table, by bounded range on the index the referencing columns
//! lead.

use super::*;
use td_db_client::schema::{IndexKind, Table};

/// [`TablePlan::delete_state`]: not yet planned, being planned (a
/// cascade back to it is a cycle), planned.
const UNPLANNED: u8 = 0;
const PLANNING: u8 = 1;
const PLANNED: u8 = 2;

impl Planner<'_, '_> {
    fn table_at(&self, id: u32) -> Result<Table, Error> {
        self.s.tables().get(id as usize).copied().ok_or(self.bad(0))
    }

    fn table_plan(&self, id: u32) -> Result<TablePlan, Error> {
        self.p.tables.get(id as usize).copied().ok_or(self.bad(0))
    }

    /// A column bit within its table's run.
    fn bit(t: &Table, column: u32) -> u64 {
        1u64.checked_shl(column.wrapping_sub(t.columns.start))
            .unwrap_or(0)
    }

    /// Plan every table's duties.
    pub(super) fn tables(&mut self) -> Result<(), Error> {
        for id in 0..self.s.tables().len() {
            let id = u32::try_from(id).map_err(|_| self.bad(0))?;
            self.table_duties(id)?;
        }
        // The foreign keys referencing each table, grouped by table.
        for id in 0..self.s.tables().len() {
            let id = u32::try_from(id).map_err(|_| self.bad(0))?;
            let start = u32::try_from(self.p.refs.len()).map_err(|_| self.bad(0))?;
            for (f, fk) in self.s.foreign_keys().iter().enumerate() {
                if fk.table == id {
                    let f = u32::try_from(f).map_err(|_| self.bad(0))?;
                    put(&mut self.p.refs, f)?;
                }
            }
            let end = u32::try_from(self.p.refs.len()).map_err(|_| self.bad(0))?;
            if let Some(tp) = self.p.tables.get_mut(id as usize) {
                tp.referenced = Run {
                    start,
                    len: end.saturating_sub(start),
                };
            }
        }
        for id in 0..self.s.tables().len() {
            let id = u32::try_from(id).map_err(|_| self.bad(0))?;
            let insert = self.insert_row(id)?;
            if let Some(tp) = self.p.tables.get_mut(id as usize) {
                tp.insert = insert;
            }
        }
        Ok(())
    }

    fn table_duties(&mut self, id: u32) -> Result<(), Error> {
        let t = self.table_at(id)?;
        self.row_source = t.source;
        let r = self.table_programs(id, &t);
        self.row_source = NONE;
        r
    }

    fn table_programs(&mut self, id: u32, t: &Table) -> Result<(), Error> {
        let start = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(t.at))?;
        for c in t.checks.ids() {
            let check = self
                .s
                .checks()
                .get(c as usize)
                .copied()
                .ok_or(self.bad(t.at))?;
            let prog = self.compile(check.expr)?;
            put(&mut self.p.conds, prog)?;
        }
        let end = u32::try_from(self.p.conds.len()).map_err(|_| self.bad(t.at))?;
        let mut blobs = 0u64;
        for c in t.columns.ids() {
            let column = self.s.columns().get(c as usize).ok_or(self.bad(t.at))?;
            if column.ty == Type::Blob {
                blobs |= Self::bit(t, c);
            }
        }
        if let Some(tp) = self.p.tables.get_mut(id as usize) {
            tp.checks = Run {
                start,
                len: end.saturating_sub(start),
            };
            tp.blobs = blobs;
        }
        for i in t.indexes.ids() {
            let ix = self
                .s
                .indexes()
                .get(i as usize)
                .copied()
                .ok_or(self.bad(t.at))?;
            let mut depends = 0u64;
            for p in ix.parts.ids() {
                let part = self.s.parts().get(p as usize).ok_or(self.bad(t.at))?;
                depends |= Self::bit(t, part.column);
            }
            let mut filter = NONE;
            if let Some(f) = ix.filter {
                filter = self.compile(f)?;
                depends |= self.column_mask(f, t.columns.start)?;
            }
            let (put_cost, delete_cost) = match ix.kind {
                IndexKind::Trigram => {
                    depends |= Self::bit(t, ix.indexed.column);
                    // The counter (an empty key, a number), the number
                    // mapping both ways, a key of the scope and number
                    // one way and the primary key the other, and the
                    // pending parts.
                    let counter = PUT_LOG + TRIGRAM_COUNTER;
                    let mapping =
                        PUT_LOG + 2 * (u64::from(ix.key_max) + 4 + u64::from(t.key_max)) + 4;
                    let parts = TRIGRAM_PARTS.saturating_mul(TRIGRAM_PART_LOG);
                    let unmap = 2 * DELETE_LOG + u64::from(ix.key_max) + 4 + u64::from(t.key_max);
                    let unparts = TRIGRAM_PARTS
                        .saturating_mul(DELETE_LOG + 160)
                        .saturating_add(counter);
                    (
                        Bounds {
                            // The counter's get.
                            visits: 1,
                            tree_ops: TRIGRAM_PUT_OPS,
                            log_bytes: counter
                                .saturating_add(mapping)
                                .saturating_add(PUT_LOG)
                                .saturating_add(parts),
                            ..Bounds::default()
                        },
                        Bounds {
                            visits: TRIGRAM_DELETE_VISITS,
                            tree_ops: TRIGRAM_DELETE_OPS,
                            log_bytes: unmap.saturating_add(unparts),
                            ..Bounds::default()
                        },
                    )
                }
                IndexKind::Plain | IndexKind::Unique => (
                    Bounds {
                        tree_ops: 1,
                        log_bytes: PUT_LOG + u64::from(ix.key_max) + u64::from(ix.value_max),
                        // A unique entry is probed for a duplicate.
                        visits: u64::from(ix.kind == IndexKind::Unique),
                        ..Bounds::default()
                    },
                    Bounds {
                        tree_ops: 1,
                        log_bytes: DELETE_LOG + u64::from(ix.key_max),
                        ..Bounds::default()
                    },
                ),
            };
            if let Some(slot) = self.p.indexes.get_mut(i as usize) {
                *slot = IndexPlan {
                    filter,
                    depends,
                    put: put_cost,
                    delete: delete_cost,
                };
            }
        }
        for f in t.foreign.ids() {
            let fk = self
                .s
                .foreign_keys()
                .get(f as usize)
                .copied()
                .ok_or(self.bad(t.at))?;
            let mut columns = 0u64;
            for p in fk.columns.ids() {
                let part = self.s.parts().get(p as usize).ok_or(self.bad(t.at))?;
                columns |= Self::bit(t, part.column);
            }
            let child_path = self.leading_path(t, fk.columns)?;
            if let Some(slot) = self.p.foreign.get_mut(f as usize) {
                *slot = ForeignPlan {
                    child: id,
                    child_path,
                    columns,
                    parent: fk.table,
                    cascade: fk.cascade,
                };
            }
        }
        Ok(())
    }

    /// The path a parent delete reads children by: the primary key if
    /// the columns lead it, else the first plain or unique index
    /// without a predicate they lead (validation ensured one does).
    fn leading_path(&self, t: &Table, columns: Run) -> Result<u32, Error> {
        let leads = |key: Run| -> Result<bool, Error> {
            if columns.len > key.len {
                return Ok(false);
            }
            for (a, b) in columns.ids().zip(key.ids()) {
                let x = self.s.parts().get(a as usize).ok_or(self.bad(t.at))?;
                let y = self.s.parts().get(b as usize).ok_or(self.bad(t.at))?;
                if x.column != y.column {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        if leads(t.primary)? {
            return Ok(PRIMARY_PATH);
        }
        for i in t.indexes.ids() {
            let ix = self.s.indexes().get(i as usize).ok_or(self.bad(t.at))?;
            if ix.kind != IndexKind::Trigram && ix.filter.is_none() && leads(ix.parts)? {
                return Ok(i);
            }
        }
        Err(self.bad(t.at))
    }

    /// A row put: 11 log bytes, the key and the row value.
    fn row_put(t: &Table) -> Bounds {
        Bounds {
            row_writes: 1,
            tree_ops: 1,
            log_bytes: PUT_LOG + u64::from(t.key_max) + u64::from(t.row_max),
            ..Bounds::default()
        }
    }

    fn index_plan(&self, i: u32) -> Result<IndexPlan, Error> {
        self.p.indexes.get(i as usize).copied().ok_or(self.bad(0))
    }

    /// One row inserted: the conflict probe, the row, every entry, the
    /// parent checks queued, the blobs linked.
    fn insert_row(&self, id: u32) -> Result<Bounds, Error> {
        let t = self.table_at(id)?;
        let tp = self.table_plan(id)?;
        let mut b = Self::row_put(&t).plus(Bounds::visits(1));
        for i in t.indexes.ids() {
            b = b.plus(self.index_plan(i)?.put);
        }
        // A parent check at the end: the parent's get, and when it is
        // missing the child row's, which may have gone since.
        let fks = u64::from(t.foreign.len);
        b.visits = b.visits.saturating_add(fks.saturating_mul(2));
        b.fk_checks = fks;
        b.blob_changes = u64::from(tp.blobs.count_ones());
        Ok(b)
    }

    /// The indexes an update of `changed` columns maintains.
    pub(super) fn maintained(&self, table: u32, changed: u64) -> Result<u16, Error> {
        let t = self.table_at(table)?;
        let mut mask = 0u16;
        for (k, i) in t.indexes.ids().enumerate() {
            if self.index_plan(i)?.depends & changed != 0 {
                mask |= 1u16.checked_shl(k as u32).unwrap_or(0);
            }
        }
        Ok(mask)
    }

    /// One row updated: the row, each maintained entry deleted and put,
    /// parent checks of the changed foreign keys, the blobs changed.
    pub(super) fn update_row(&self, table: u32, changed: u64) -> Result<Bounds, Error> {
        let t = self.table_at(table)?;
        let tp = self.table_plan(table)?;
        let mut b = Self::row_put(&t);
        let mask = self.maintained(table, changed)?;
        for (k, i) in t.indexes.ids().enumerate() {
            if mask & 1u16.checked_shl(k as u32).unwrap_or(0) != 0 {
                let ix = self.index_plan(i)?;
                b = b.plus(ix.delete).plus(ix.put);
            }
        }
        for f in t.foreign.ids() {
            let fk = self.p.foreign.get(f as usize).ok_or(self.bad(t.at))?;
            if fk.columns & changed != 0 {
                b.visits = b.visits.saturating_add(2);
                b.fk_checks = b.fk_checks.saturating_add(1);
            }
        }
        b.blob_changes = 2 * u64::from((tp.blobs & changed).count_ones());
        Ok(b)
    }

    /// One row deleted, its cascades included, planned once a table
    /// and held to [`CASCADE_DEPTH`] with no cycle. `at` locates a
    /// refusal for the statement that deletes.
    pub(super) fn delete_row(&mut self, table: u32) -> Result<(Bounds, u8), Error> {
        let tp = self.table_plan(table)?;
        match tp.delete_state {
            PLANNED => return Ok((tp.delete, tp.cascade_depth)),
            PLANNING => return Err(self.bad(0)),
            _ => {}
        }
        if let Some(slot) = self.p.tables.get_mut(table as usize) {
            slot.delete_state = PLANNING;
        }
        let r = self.delete_row_at(table);
        let state = if r.is_ok() { PLANNED } else { UNPLANNED };
        if let Some(slot) = self.p.tables.get_mut(table as usize) {
            slot.delete_state = state;
            if let Ok((b, d)) = r {
                slot.delete = b;
                slot.cascade_depth = d;
            }
        }
        r
    }

    fn delete_row_at(&mut self, table: u32) -> Result<(Bounds, u8), Error> {
        let t = self.table_at(table)?;
        let tp = self.table_plan(table)?;
        let mut b = Bounds {
            row_writes: 1,
            tree_ops: 1,
            log_bytes: DELETE_LOG + u64::from(t.key_max),
            blob_changes: u64::from(tp.blobs.count_ones()),
            ..Bounds::default()
        };
        for i in t.indexes.ids() {
            b = b.plus(self.index_plan(i)?.delete);
        }
        let mut depth = 0u8;
        let mut work = 0u64;
        for r in tp.referenced.ids() {
            let f = self.p.refs.get(r as usize).copied().ok_or(self.bad(t.at))?;
            let fk = self
                .p
                .foreign
                .get(f as usize)
                .copied()
                .ok_or(self.bad(t.at))?;
            let at = self.s.foreign_keys().get(f as usize).map_or(0, |k| k.at);
            if fk.cascade == 0 {
                // A child check at the transaction's end: the parent's
                // get, then the child path's first step.
                b.visits = b.visits.saturating_add(2);
                b.fk_checks = b.fk_checks.saturating_add(1);
                continue;
            }
            let state = self.table_plan(fk.child)?.delete_state;
            if state == PLANNING {
                return Err(self.err(
                    ErrorKind::Cascade,
                    at,
                    "a cascade that reaches its own table cannot be bounded",
                ));
            }
            let (child, d) = self.delete_row(fk.child)?;
            // A child's row and keys, read on its path, over its own
            // cascades'.
            work = work.max(
                self.row_image(fk.child, fk.child_path)
                    .saturating_add(child.work_bytes),
            );
            let d = d.saturating_add(1);
            if d > CASCADE_DEPTH {
                return Err(self.err(ErrorKind::Cascade, at, "cascades nest at most 4 deep"));
            }
            depth = depth.max(d);
            // Up to N children by range, each an entry and its row on
            // an index path, and one more read to refuse an N+1th.
            let n = u64::from(fk.cascade);
            let factor = if fk.child_path == PRIMARY_PATH { 1 } else { 2 };
            b = b
                .plus(Bounds::visits(n.saturating_mul(factor).saturating_add(1)))
                .plus(child.times(n));
        }
        b.work_bytes = work;
        Ok((b, depth))
    }
}
