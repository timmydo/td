//! Logical import (DESIGN.md §17), the schema's part: an export's rows
//! mapped onto the target schema's columns by name, encoded in the
//! table's codec, and inserted through the insert path, a batch a
//! transaction: the primary key probed, each `check` evaluated, the row
//! put, every index entry put with its unique probe, each trigram
//! document indexed and each blob referenced from its upload. Foreign
//! keys are not queued: tables load in name order and a table may name
//! itself, so they are checked whole once every row is in, by verify.
//!
//! A batch is entries `row:u64 klen:u16 vlen:u32 blobs:u8`, then the
//! key, the row and the blob ids the row names, all little endian.

use super::access::{Access, TxAccess};
use super::audit::Shown;
use super::value::V;
use super::{stop, Args, Ctx, Executor, Fail, Upload};
use std::cell::{Cell, RefCell};
use td_db::engine::Abort;
use td_db::error::Error;
use td_db::key::{self, KEY_COLUMNS};
use td_db::page::INLINE_MAX;
use td_db::row::RowSchema;
use td_db::txn::{Program, Stop, Tx};
use td_db::types::{Value, TABLE_COLUMNS};
use td_db_plan::{Body, Bounds, Plan, ROW_REGISTER, WORK_MAX};

const ROW: usize = ROW_REGISTER as usize;
/// Rows one import transaction inserts at most.
pub const IMPORT_ROWS: usize = 256;
/// An entry's head in a batch.
pub const ENTRY_HEAD: usize = 15;

/// Where a target column's values come from (DESIGN.md §17).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnFrom {
    /// The export's column at this index of its table frame.
    Export(usize),
    /// Absent from the export: the column's default.
    Default,
    /// Absent from the export: null, the column nullable.
    Null,
}

/// Why an import refused a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// A value the target column cannot hold: the column's offset in
    /// its table, and why.
    Value(usize, &'static str),
    /// Another row holds its primary key.
    Duplicate,
    /// A check is false: its place among its table's, from 1.
    Check(u32),
    /// A unique index holds its key for another row.
    Unique,
    /// It does not decode as its table's codec: a fault.
    Undecodable,
    /// The row whole, no one column's value, past what its table can
    /// hold, and why.
    Whole(&'static str),
}

/// A row an import transaction refused: its number in its table, from
/// 1, why, and its key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowRefusal {
    pub row: u64,
    pub why: Why,
    pub key: Shown,
}

/// One entry of a batch.
#[derive(Clone, Copy, Debug)]
pub struct Entry<'b> {
    pub row: u64,
    pub key: &'b [u8],
    pub value: &'b [u8],
    /// The blob ids, 32 bytes each.
    pub blobs: &'b [u8],
}

/// The entry at the front of `b`, and its length.
pub fn entry(b: &[u8]) -> Option<(Entry<'_>, usize)> {
    let row = u64::from_le_bytes(b.get(..8)?.try_into().ok()?);
    let klen = usize::from(u16::from_le_bytes(b.get(8..10)?.try_into().ok()?));
    let vlen = u32::from_le_bytes(b.get(10..14)?.try_into().ok()?) as usize;
    let n = usize::from(*b.get(14)?);
    let k = ENTRY_HEAD;
    let v = k.checked_add(klen)?;
    let i = v.checked_add(vlen)?;
    let end = i.checked_add(n.checked_mul(32)?)?;
    Some((
        Entry {
            row,
            key: b.get(k..v)?,
            value: b.get(v..i)?,
            blobs: b.get(i..end)?,
        },
        end,
    ))
}

impl Executor<'_> {
    /// Encode an export's row, `vals` by its table frame's columns, as
    /// a batch entry of table `t` into `out`: each target column's
    /// value from `from`, held to its type and nullability, the key, the
    /// row in the oldest of the table's formats that holds it (one whose
    /// later columns all hold their defaults, as a row of that format
    /// reads them), and the blob ids the row names. The entry's length;
    /// refused, why and the row's key when it encodes.
    pub fn import_entry(
        &self,
        t: u32,
        row: u64,
        from: &[ColumnFrom],
        vals: &[Value<'_>],
        out: &mut [u8],
    ) -> Result<usize, (Why, Option<Shown>)> {
        let fault = (Why::Undecodable, None);
        let tbl = *self.s.tables().get(t as usize).ok_or(fault)?;
        let tm = self.meta.table(t).map_err(|_| fault)?;
        let mut target = [Value::Null; TABLE_COLUMNS];
        let mut col_ids = [0u32; TABLE_COLUMNS];
        let mut ids = 0usize;
        let (head, rest) = out.split_at_mut_checked(ENTRY_HEAD).ok_or(fault)?;
        for (j, col_id) in tbl.columns.ids().enumerate() {
            let v = match from.get(j).ok_or(fault)? {
                ColumnFrom::Export(i) => *vals.get(*i).ok_or(fault)?,
                ColumnFrom::Default => self.c.default_value(col_id).ok_or(fault)?,
                ColumnFrom::Null => Value::Null,
            };
            if let Value::Blob(_) = v {
                ids += 1;
            }
            *target.get_mut(j).ok_or(fault)? = v;
            *col_ids.get_mut(j).ok_or(fault)? = col_id;
        }
        let fits = |j: usize| -> Result<(), &'static str> {
            let col = col_ids
                .get(j)
                .and_then(|&c| self.s.columns().get(c as usize))
                .ok_or("a column")?;
            target.get(j).ok_or("a column")?.fits(col.ty, col.nullable)
        };
        let mut kv = [Value::Null; KEY_COLUMNS];
        let offs = self.meta.offs(tm.key);
        for (d, &off) in kv.iter_mut().zip(offs) {
            let j = usize::from(off);
            fits(j).map_err(|m| (Why::Value(j, m), None))?;
            *d = *target.get(j).ok_or(fault)?;
        }
        let cols = self.meta.cols(tm.key);
        let first = offs.first().map_or(0, |&o| usize::from(o));
        let kl = key::encode(cols, kv.get(..cols.len()).ok_or(fault)?, rest).map_err(|_| {
            (
                Why::Value(first, "a key value its column cannot hold"),
                None,
            )
        })?;
        let shown = Shown::of(rest.get(..kl).ok_or(fault)?);
        for j in 0..tbl.columns.len as usize {
            fits(j).map_err(|m| (Why::Value(j, m), Some(shown)))?;
        }
        let all = self.meta.fields_of(&tm);
        let foffs = self.meta.field_offs(&tm);
        let mut rv = [Value::Null; TABLE_COLUMNS];
        let mut format = 0u16;
        for ((d, &off), f) in rv.iter_mut().zip(foffs).zip(all) {
            let j = usize::from(off);
            *d = *target.get(j).ok_or(fault)?;
            let col = *col_ids.get(j).ok_or(fault)?;
            if Some(*d) != self.c.default_value(col) {
                format = format.max(f.since);
            }
        }
        let stored = all.iter().take_while(|f| f.since <= format).count();
        let schema = RowSchema::new(format, all.get(..stored).ok_or(fault)?).map_err(|_| fault)?;
        let vl = schema
            .encode(
                rv.get(..stored).ok_or(fault)?,
                rest.get_mut(kl..).ok_or(fault)?,
            )
            .map_err(|_| (Why::Whole("a row its table cannot hold"), Some(shown)))?;
        // Overflow chains are not built: the engine refuses a row past
        // a page's inline bound, which is said here by its table, row
        // and key (DESIGN.md §17).
        if kl.saturating_add(vl) > INLINE_MAX {
            return Err((Why::Whole("a row past a page's inline bound"), Some(shown)));
        }
        let mut at = kl + vl;
        for v in target.iter().take(tbl.columns.len as usize) {
            if let Value::Blob(id) = v {
                rest.get_mut(at..at + 32).ok_or(fault)?.copy_from_slice(*id);
                at += 32;
            }
        }
        head.get_mut(..8)
            .ok_or(fault)?
            .copy_from_slice(&row.to_le_bytes());
        let kl16 = u16::try_from(kl).map_err(|_| fault)?;
        head.get_mut(8..10)
            .ok_or(fault)?
            .copy_from_slice(&kl16.to_le_bytes());
        let vl32 = u32::try_from(vl).map_err(|_| fault)?;
        head.get_mut(10..14)
            .ok_or(fault)?
            .copy_from_slice(&vl32.to_le_bytes());
        *head.get_mut(14).ok_or(fault)? = u8::try_from(ids).map_err(|_| fault)?;
        Ok(ENTRY_HEAD + at)
    }

    /// Insert one row of table `t`, its stored `key` and `value`,
    /// through the insert path but its foreign keys.
    fn import_row<A: Access>(
        &mut self,
        a: &mut A,
        cx: &Ctx<'_>,
        t: u32,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), (Fail, Why)> {
        let fault = |f: Fail| (f, Why::Undecodable);
        self.st.top = 0;
        self.st.work_limit = self.st.arena.len();
        let tbl = *self
            .s
            .tables()
            .get(t as usize)
            .ok_or((Fail::Invalid("no such table"), Why::Undecodable))?;
        let tm = self.meta.table(t).map_err(fault)?;
        self.load_row(t, key, value).map_err(fault)?;
        let found = a.get(tm.tree, key, &mut self.scr.rbuf).map_err(fault)?;
        if found.is_some() {
            return Err((super::constraint(cx, 0), Why::Duplicate));
        }
        let mark = self.st.top;
        let checks = self
            .p
            .tables()
            .get(t as usize)
            .ok_or((Fail::Invalid("no such table"), Why::Undecodable))?
            .checks;
        for j in 0..tbl.checks.len as usize {
            let at = (checks.start as usize).saturating_add(j);
            let prog = *self
                .p
                .conds()
                .get(at)
                .ok_or((Fail::Invalid("a check"), Why::Undecodable))?;
            if self.eval(a, cx, prog).map_err(fault)? == V::Bool(false) {
                return Err((
                    super::constraint(cx, 0),
                    Why::Check(u32::try_from(j + 1).unwrap_or(u32::MAX)),
                ));
            }
            self.st.top = mark;
        }
        let (kl, vl) = (key.len(), value.len());
        self.scr
            .kbuf
            .get_mut(..kl)
            .ok_or((Fail::Invalid("a key"), Why::Undecodable))?
            .copy_from_slice(key);
        self.scr
            .rbuf
            .get_mut(..vl)
            .ok_or((Fail::Invalid("a row"), Why::Undecodable))?
            .copy_from_slice(value);
        self.put_row(a, tm.tree, kl, Some(vl)).map_err(fault)?;
        self.entries(a, cx, t, u16::MAX, true)
            .map_err(|f| match f {
                Fail::Stop(Stop::Abort(Abort::Constraint { .. })) => (f, Why::Unique),
                f => (f, Why::Undecodable),
            })?;
        self.blobs(a, cx, t, None, ROW, u64::MAX).map_err(fault)?;
        self.st.top = 0;
        Ok(())
    }
}

impl<'s> Executor<'s> {
    /// The program that inserts the batch `rows` into table `t`, its
    /// blobs' uploads `uploads`; a row it refuses is told in `refused`.
    pub fn import_rows<'x>(
        &'x mut self,
        t: u32,
        rows: &'x [u8],
        uploads: &'x [Upload<'x>],
        refused: &'x Cell<Option<RowRefusal>>,
    ) -> ImportRows<'x, 's> {
        ImportRows {
            exec: RefCell::new(self),
            table: t,
            rows,
            uploads,
            refused,
        }
    }
}

/// The program of one import batch: see [`Executor::import_rows`].
pub struct ImportRows<'x, 's> {
    exec: RefCell<&'x mut Executor<'s>>,
    table: u32,
    rows: &'x [u8],
    uploads: &'x [Upload<'x>],
    refused: &'x Cell<Option<RowRefusal>>,
}

impl Program for ImportRows<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut ex = self
            .exec
            .try_borrow_mut()
            .map_err(|_| Stop::Error(Error::Invalid("the executor is running")))?;
        ex.current_in(tx, None)?;
        let cx = Ctx {
            args: &Args::EMPTY,
            uploads: self.uploads,
            caller: "",
            call: 0,
            plan: Plan {
                body: Body::Command(td_db_client::schema::Run::default()),
                lets: td_db_client::schema::Run::default(),
                loops: 0,
                registers: 0,
                bounds: Bounds {
                    work_bytes: WORK_MAX,
                    ..Bounds::default()
                },
            },
            query: false,
            resume: &[],
        };
        let mut a = TxAccess {
            tx,
            visits: 0,
            hook: None,
        };
        let mut at = 0usize;
        while at < self.rows.len() {
            let (e, n) = self
                .rows
                .get(at..)
                .and_then(entry)
                .ok_or(Stop::Error(Error::Invalid("an import batch")))?;
            if let Err((f, why)) = ex.import_row(&mut a, &cx, self.table, e.key, e.value) {
                if matches!(f, Fail::Stop(Stop::Abort(Abort::Constraint { .. }))) {
                    self.refused.set(Some(RowRefusal {
                        row: e.row,
                        why,
                        key: Shown::of(e.key),
                    }));
                }
                return Err(stop(f));
            }
            at += n;
        }
        Ok(())
    }
}
