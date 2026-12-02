//! The schema's half of `verify`, and the state digest (DESIGN.md §17).
//!
//! One pass over a snapshot's tables, in name order and each in
//! primary key order, decodes every row through the active schema (an
//! older format's row reading its added columns' defaults) and feeds
//! its live columns' values to the state digest. With checks on, each
//! row is held to the schema as well: its entry in each of its table's
//! indexes is probed and must hold the value the row gives, its checks
//! evaluated, its foreign keys' parents probed, and each blob it names
//! must exist. An index whose tree holds more entries than its rows
//! give holds entries no row gives. Then each blob's reference count is
//! held to the rows that name it, a batch of blob ids at a time over the
//! tables with blob columns, and the catalog and ledger to the trees and
//! the schema.
//!
//! Memory is the executor's and a batch of blob ids from the caller's
//! budget; nothing grows with the store.

use super::access::{Access, SnapAccess};
use super::value::V;
use super::{Args, Ctx, ExecError, Executor, Fail};
use crate::catalog::LedgerRow;
use std::fmt;
use td_alloc::{Budget, BudgetVec};
use td_db::blob::{self, Head as BlobHead, BLOBS};
use td_db::btree::{Direction, Start};
use td_db::db::Snapshot;
use td_db::digest::{self, Canon, STATE_TAG};
use td_db::engine::{CATALOG, SCHEMA_LEDGER};
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::row::ROW_MAX;
use td_db::types::Value;
use td_db_client::schema::{IndexKind, Schema};
use td_db_plan::{Body, Bounds, Plan, NONE, ROW_REGISTER, WORK_MAX};

const ROW: usize = ROW_REGISTER as usize;
/// Blob ids one reference-count pass counts at most.
pub const BLOB_BATCH: usize = 1 << 16;
/// The bytes an audit takes from its budget past its executor.
pub const AUDIT_EXTRA: usize = BLOB_BATCH * std::mem::size_of::<Counted>() + 4 * KEY_MAX + ROW_MAX;

/// Rows between an audit's questions whether to go on.
pub const ALIVE_ROWS: u64 = 1024;
/// An audit its caller ended.
pub const STOPPED: ExecError = ExecError::Invalid("the audit was stopped");
/// A state digest over a row that does not decode.
pub const UNDECODABLE: ExecError = ExecError::Invalid("a row that does not decode");

/// The leading bytes of a key a problem names.
pub const KEY_SHOWN: usize = 32;

/// A row's key as a problem names it: its first [`KEY_SHOWN`] bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub len: usize,
    pub bytes: [u8; KEY_SHOWN],
}

impl Shown {
    pub fn of(k: &[u8]) -> Self {
        let mut bytes = [0u8; KEY_SHOWN];
        let n = k.len().min(KEY_SHOWN);
        if let (Some(d), Some(s)) = (bytes.get_mut(..n), k.get(..n)) {
            d.copy_from_slice(s);
        }
        Self {
            len: k.len(),
            bytes,
        }
    }
}

impl fmt::Display for Shown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.bytes.iter().take(self.len.min(KEY_SHOWN)) {
            write!(f, "{b:02x}")?;
        }
        if self.len > KEY_SHOWN {
            f.write_str("..")?;
        }
        Ok(())
    }
}

/// One thing the schema's checks found wrong, tables, indexes, checks
/// and foreign keys by declaration index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// A row that does not decode, or of a value its column cannot hold.
    Row { table: u32, key: Shown },
    /// A row's entry absent from an index, or holding another value.
    Entry { index: u32, key: Shown },
    /// An index's tree holds entries no row gives.
    Entries { index: u32, stored: u64, found: u64 },
    /// A row its table's check refuses.
    Check { check: u32, key: Shown },
    /// A row whose foreign key names no parent.
    Orphan { fk: u32, key: Shown },
    /// A blob a row names that the store does not hold.
    Missing { table: u32, key: Shown },
    /// A blob whose reference count is not the rows naming it.
    Refs {
        id: [u8; 32],
        stored: u64,
        found: u64,
    },
    /// The catalog or the ledger.
    Catalog(&'static str),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::Row { table, key } => write!(f, "row table {table} key {key}: undecodable"),
            Problem::Entry { index, key } => {
                write!(f, "index {index} key {key}: the row's entry is missing")
            }
            Problem::Entries {
                index,
                stored,
                found,
            } => write!(
                f,
                "index {index}: {stored} entries, rows give {found}: entries no row gives"
            ),
            Problem::Check { check, key } => write!(f, "check {check} key {key}: refused"),
            Problem::Orphan { fk, key } => write!(f, "foreign key {fk} key {key}: no parent"),
            Problem::Missing { table, key } => {
                write!(f, "row table {table} key {key}: a blob the store lacks")
            }
            Problem::Refs { id, stored, found } => {
                f.write_str("blob ")?;
                for b in id {
                    write!(f, "{b:02x}")?;
                }
                write!(f, ": {stored} references stored, rows hold {found}")
            }
            Problem::Catalog(m) => write!(f, "catalog: {m}"),
        }
    }
}

/// What an audit found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Audited {
    pub rows: u64,
    pub blobs: u64,
    pub problems: u64,
    /// The state digest.
    pub state: [u8; 32],
}

/// A blob of the current batch: its id, its stored count, the rows
/// found naming it.
#[derive(Clone, Copy, Debug, Default)]
pub struct Counted {
    id: [u8; 32],
    stored: u64,
    found: u64,
}

fn fail(f: Fail) -> ExecError {
    match f {
        Fail::Stop(td_db::txn::Stop::Error(e)) => ExecError::Store(e),
        Fail::Invalid(m) => ExecError::Invalid(m),
        Fail::Sink(e) => e,
        _ => ExecError::Invalid("an audit's read"),
    }
}

fn bad() -> Fail {
    Fail::Invalid("an audit the executor did not plan")
}

/// The context an audit evaluates in: maintenance's.
fn context() -> Ctx<'static> {
    Ctx {
        args: &Args::EMPTY,
        uploads: &[],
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
    }
}

/// The state digest's head: the tag, the schema's version and digest.
fn head(version: u64, digest: &[u8; 32]) -> Canon {
    let mut c = Canon::new(STATE_TAG);
    c.u64(version);
    c.bytes(digest);
    c
}

/// The state digest of a store with no schema: no tables, and no blobs,
/// which only a schema's rows can name.
pub fn empty_state() -> [u8; 32] {
    let mut c = head(0, &[0; 32]);
    c.u8(0);
    c.u8(0);
    c.finish()
}

/// Table indexes in name order.
pub(super) fn by_name(s: &Schema<'_>, budget: &Budget) -> Result<BudgetVec<u32>, ExecError> {
    let n = s.tables().len();
    let mut v = td_alloc::BudgetVec::with_capacity(budget, n).map_err(|_| super::ALLOC)?;
    for t in 0..n {
        let t = u32::try_from(t).map_err(|_| super::ALLOC)?;
        v.push_within_capacity(t).map_err(|_| super::ALLOC)?;
    }
    let name = |t: &u32| {
        s.tables()
            .get(*t as usize)
            .map_or("", |x| s.text(x.name))
            .as_bytes()
    };
    v.sort_unstable_by(|a, b| name(a).cmp(name(b)));
    Ok(v)
}

impl Executor<'_> {
    /// Digest, and with `check` audit, the rows of `snap`, reporting
    /// each problem to `sink` (DESIGN.md §17). `budget` gives the blob
    /// batch and the row buffers. `alive` is asked every
    /// [`ALIVE_ROWS`] rows; false ends the audit, refused.
    pub fn audit<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
        check: bool,
        alive: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(&Problem),
    ) -> Result<Audited, ExecError> {
        self.current(snap)?;
        let mut out = Audited::default();
        let mut report = |p: Problem, out: &mut Audited| {
            out.problems += 1;
            sink(&p);
        };
        let s = self.s;
        let order = by_name(s, budget)?;
        let mut key = BudgetVec::filled(budget, KEY_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let mut row = BudgetVec::filled(budget, ROW_MAX, 0u8).map_err(|_| super::ALLOC)?;
        let mut expect =
            BudgetVec::filled(budget, s.indexes().len(), 0u64).map_err(|_| super::ALLOC)?;
        let mut c = head(self.c.version(), self.c.digest());
        let cx = context();
        let mut a = SnapAccess {
            snap,
            visits: 0,
            pages: u64::MAX,
            heights: [(0, 0); super::access::HEIGHTS],
        };
        for &t in order.iter() {
            let tbl = *s.tables().get(t as usize).ok_or(super::BAD)?;
            let tm = self.meta.table(t).map_err(fail)?;
            c.u8(1);
            c.name(s.text(tbl.name).as_bytes())
                .map_err(ExecError::Store)?;
            c.u16(u16::try_from(tbl.columns.len).map_err(|_| super::BAD)?);
            for col in tbl.columns.ids() {
                let col = s.columns().get(col as usize).ok_or(super::BAD)?;
                c.name(s.text(col.name).as_bytes())
                    .map_err(ExecError::Store)?;
                c.column(col.ty, col.nullable);
            }
            let mut cur = a
                .open(tm.tree, Direction::Forward, Start::Edge, Start::Edge)
                .map_err(fail)?;
            loop {
                let got = a.next(&mut cur, &mut key, &mut row).map_err(fail)?;
                let Some((kl, vl)) = got else { break };
                let k = key.get(..kl).ok_or(super::BAD)?;
                let v = row.get(..vl).ok_or(super::BAD)?;
                out.rows += 1;
                if out.rows.is_multiple_of(ALIVE_ROWS) && !alive() {
                    return Err(STOPPED);
                }
                self.st.top = 0;
                self.st.work_limit = self.st.arena.len();
                if self.load_row(t, k, v).is_err() {
                    report(
                        Problem::Row {
                            table: t,
                            key: Shown::of(k),
                        },
                        &mut out,
                    );
                    continue;
                }
                // The row's values, each as its column declares it.
                c.u8(1);
                let cells = self.st.regs.get(ROW).ok_or(super::BAD)?.cells;
                let mut undecodable = false;
                for (j, col) in tbl.columns.ids().enumerate() {
                    let col = s.columns().get(col as usize).ok_or(super::BAD)?;
                    let cell = *cells.get(j).ok_or(super::BAD)?;
                    let value = self.mem(&cx).value(cell).map_err(fail)?;
                    if c.value(col.ty, col.nullable, value).is_err() {
                        undecodable = true;
                    }
                }
                if undecodable {
                    report(
                        Problem::Row {
                            table: t,
                            key: Shown::of(k),
                        },
                        &mut out,
                    );
                }
                if check {
                    let shown = Shown::of(k);
                    self.audit_row(&mut a, &cx, t, &shown, &mut expect, &mut |p| {
                        report(p, &mut out)
                    })
                    .map_err(fail)?;
                }
            }
            a.close(cur);
            c.u8(0);
        }
        c.u8(0);
        if check {
            for (i, ix) in s.indexes().iter().enumerate() {
                let i = u32::try_from(i).map_err(|_| super::BAD)?;
                let m = self.meta.index(i).map_err(fail)?;
                let found = expect.get(i as usize).copied().unwrap_or(0);
                let rows = |tree: u32| -> Result<u64, ExecError> {
                    Ok(snap
                        .tree_info(tree)
                        .map_err(ExecError::Store)?
                        .map_or(0, |info| info.rows))
                };
                let mut stored = rows(m.tree)?;
                if ix.kind == IndexKind::Trigram {
                    // The number-to-key map's rows past its counter
                    // must be the same documents.
                    let back = m.tree.saturating_add(1);
                    let counter = snap
                        .get(back, &[], |_| ())
                        .map_err(ExecError::Store)?
                        .is_some();
                    let held = rows(back)?.saturating_sub(u64::from(counter));
                    if held != stored {
                        stored = stored.max(held);
                    }
                }
                if stored != found {
                    report(
                        Problem::Entries {
                            index: i,
                            stored,
                            found,
                        },
                        &mut out,
                    );
                }
            }
        }
        // Blobs, in id order, a batch at a time, the digest's last part.
        let mut batch: BudgetVec<Counted> =
            td_alloc::BudgetVec::with_capacity(budget, BLOB_BATCH).map_err(|_| super::ALLOC)?;
        let mut after: Option<[u8; 32]> = None;
        // The blobs tree's entries read, asking `alive` as the rows do.
        let mut scanned = 0u64;
        loop {
            batch.clear();
            let from = after.map(|id| blob::key(&id, u8::MAX));
            let lo = match &from {
                Some(k) => Start::Excluded(k),
                None => Start::Edge,
            };
            if snap.tree_info(BLOBS).map_err(ExecError::Store)?.is_some() {
                let mut bc = a
                    .open(BLOBS, Direction::Forward, lo, Start::Edge)
                    .map_err(fail)?;
                while batch.len() < BLOB_BATCH {
                    let Some((kl, vl)) = a.next(&mut bc, &mut key, &mut row).map_err(fail)? else {
                        break;
                    };
                    let (Some(k), Some(v)) = (key.get(..kl), row.get(..vl)) else {
                        break;
                    };
                    if kl != blob::KEY_LEN || k.last() != Some(&0) {
                        continue;
                    }
                    scanned += 1;
                    if scanned.is_multiple_of(ALIVE_ROWS) && !alive() {
                        return Err(STOPPED);
                    }
                    let mut id = [0u8; 32];
                    id.copy_from_slice(k.get(..32).ok_or(super::BAD)?);
                    let h = BlobHead::decode(v).map_err(ExecError::Store)?;
                    batch
                        .push_within_capacity(Counted {
                            id,
                            stored: h.refs,
                            found: 0,
                        })
                        .map_err(|_| super::ALLOC)?;
                    c.u8(1);
                    c.bytes(&id);
                    c.u64(h.length);
                    c.u64(h.refs);
                }
                a.close(bc);
            }
            let Some(last) = batch.last().map(|b| b.id) else {
                break;
            };
            out.blobs += batch.len() as u64;
            if check {
                self.count_refs(&mut a, &cx, &mut key, &mut row, &mut batch, alive)
                    .map_err(fail)?;
                for b in batch.iter() {
                    if b.found != b.stored {
                        report(
                            Problem::Refs {
                                id: b.id,
                                stored: b.stored,
                                found: b.found,
                            },
                            &mut out,
                        );
                    }
                }
            }
            if batch.len() < BLOB_BATCH {
                break;
            }
            after = Some(last);
        }
        c.u8(0);
        if check {
            self.audit_catalog(snap, &mut key, &mut row, &mut |p| report(p, &mut out))?;
        }
        out.state = c.finish();
        Ok(out)
    }

    /// The state digest of `snap` alone: refused, not computed over what
    /// is left, when a row does not decode as its table declares.
    pub fn state_digest<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
    ) -> Result<[u8; 32], ExecError> {
        self.state_digest_while(snap, budget, &|| true)
    }

    /// The same, asking `alive` as an audit does; false ends it,
    /// [`STOPPED`].
    pub fn state_digest_while<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        budget: &Budget,
        alive: &dyn Fn() -> bool,
    ) -> Result<[u8; 32], ExecError> {
        let a = self.audit(snap, budget, false, alive, &mut |_| {})?;
        if a.problems > 0 {
            return Err(UNDECODABLE);
        }
        Ok(a.state)
    }

    /// The row in the row register against its indexes, checks,
    /// foreign keys and blobs; `expect` counts each index's entries.
    fn audit_row<S: Storage, C: Clock>(
        &mut self,
        a: &mut SnapAccess<'_, '_, S, C>,
        cx: &Ctx<'_>,
        t: u32,
        key: &Shown,
        expect: &mut [u64],
        report: &mut dyn FnMut(Problem),
    ) -> Result<(), Fail> {
        let s = self.s;
        let tbl = *s.tables().get(t as usize).ok_or_else(bad)?;
        let mark = self.st.top;
        for i in tbl.indexes.ids() {
            let ip = *self.p.indexes().get(i as usize).ok_or_else(bad)?;
            if ip.filter != NONE && !self.test(a, cx, ip.filter)? {
                continue;
            }
            self.st.top = mark;
            let ix = self.meta.index(i)?;
            let ok = if ix.kind == IndexKind::Trigram {
                let cells = self.st.regs.get(ROW).ok_or_else(bad)?.cells;
                if *cells.get(ix.indexed).ok_or_else(bad)? == V::Null {
                    continue;
                }
                self.trigram_held(a, cx, &ix)?
            } else {
                let (klen, vlen, _) = self.entry_of(cx, &ix, ROW)?;
                let k = self.scr.ekey.get(..klen).ok_or_else(bad)?;
                match a.get(ix.tree, k, &mut self.scr.rbuf)? {
                    Some(n) => self.scr.rbuf.get(..n) == self.scr.evalue.get(..vlen),
                    None => false,
                }
            };
            if let Some(n) = expect.get_mut(i as usize) {
                *n += 1;
            }
            if !ok {
                report(Problem::Entry {
                    index: i,
                    key: *key,
                });
            }
        }
        self.st.top = mark;
        let checks = self.p.tables().get(t as usize).ok_or_else(bad)?.checks;
        for (j, k) in tbl.checks.ids().enumerate() {
            let at = (checks.start as usize).saturating_add(j);
            let prog = *self.p.conds().get(at).ok_or_else(bad)?;
            if self.eval(a, cx, prog)? == V::Bool(false) {
                report(Problem::Check {
                    check: k,
                    key: *key,
                });
            }
            self.st.top = mark;
        }
        self.fk_reset(0);
        self.parent_checks_of(cx, t, ROW, u64::MAX, &|_| true)?;
        if let Some(f) = self.fk_failed(a)? {
            report(Problem::Orphan {
                fk: f.fk,
                key: *key,
            });
        }
        // Each blob it names is held.
        let mask = self.p.tables().get(t as usize).ok_or_else(bad)?.blobs;
        let tm = self.meta.table(t)?;
        for off in 0..tm.ncols {
            if mask & 1u64.checked_shl(off as u32).unwrap_or(0) == 0 {
                continue;
            }
            let cell = *self
                .st
                .regs
                .get(ROW)
                .ok_or_else(bad)?
                .cells
                .get(off)
                .ok_or_else(bad)?;
            if let Value::Blob(id) = self.mem(cx).value(cell)? {
                let k = blob::key(id, 0);
                if a.get(BLOBS, &k, &mut self.scr.rbuf)?.is_none() {
                    report(Problem::Missing {
                        table: t,
                        key: *key,
                    });
                }
            }
        }
        self.st.top = mark;
        Ok(())
    }

    /// Whether the row's trigram document is mapped both ways: its key
    /// to its number, and its scope and number to its key.
    fn trigram_held<S: Storage, C: Clock>(
        &mut self,
        a: &mut SnapAccess<'_, '_, S, C>,
        cx: &Ctx<'_>,
        ix: &super::IndexMeta,
    ) -> Result<bool, Fail> {
        let back = ix.tree.saturating_add(1);
        let klen = self.encode_pk(cx, ix.table, ROW)?;
        let num = {
            let k = self.scr.kbuf.get(..klen).ok_or_else(bad)?;
            match a.get(back, k, &mut self.scr.evalue)? {
                Some(8) => {
                    let mut n = [0u8; 4];
                    n.copy_from_slice(self.scr.evalue.get(..4).ok_or_else(bad)?);
                    n
                }
                _ => return Ok(false),
            }
        };
        let mut skey = [0u8; KEY_MAX];
        let slen = self.scope(cx, ix, &mut skey)?;
        skey.get_mut(slen..slen + 4)
            .ok_or_else(bad)?
            .copy_from_slice(&num);
        let got = a.get(
            ix.tree,
            skey.get(..slen + 4).ok_or_else(bad)?,
            &mut self.scr.rbuf,
        )?;
        Ok(got.is_some_and(|n| self.scr.rbuf.get(..n) == self.scr.kbuf.get(..klen)))
    }

    /// Count the rows naming each blob of `batch`, sorted by id, over
    /// every table with a blob column.
    fn count_refs<S: Storage, C: Clock>(
        &mut self,
        a: &mut SnapAccess<'_, '_, S, C>,
        cx: &Ctx<'_>,
        key: &mut [u8],
        row: &mut [u8],
        batch: &mut [Counted],
        alive: &dyn Fn() -> bool,
    ) -> Result<(), Fail> {
        let mut rows = 0u64;
        for t in 0..self.s.tables().len() {
            let t = u32::try_from(t).map_err(|_| bad())?;
            let mask = self.p.tables().get(t as usize).ok_or_else(bad)?.blobs;
            if mask == 0 {
                continue;
            }
            let tm = self.meta.table(t)?;
            let mut cur = a.open(tm.tree, Direction::Forward, Start::Edge, Start::Edge)?;
            while let Some((kl, vl)) = a.next(&mut cur, key, row)? {
                rows += 1;
                if rows.is_multiple_of(ALIVE_ROWS) && !alive() {
                    return Err(Fail::Sink(STOPPED));
                }
                self.st.top = 0;
                let (Some(k), Some(v)) = (key.get(..kl), row.get(..vl)) else {
                    break;
                };
                if self.load_row(t, k, v).is_err() {
                    continue;
                }
                for off in 0..tm.ncols {
                    if mask & 1u64.checked_shl(off as u32).unwrap_or(0) == 0 {
                        continue;
                    }
                    let cell = *self
                        .st
                        .regs
                        .get(ROW)
                        .ok_or_else(bad)?
                        .cells
                        .get(off)
                        .ok_or_else(bad)?;
                    if let Value::Blob(id) = self.mem(cx).value(cell)? {
                        if let Ok(at) = batch.binary_search_by(|b| b.id.cmp(id)) {
                            if let Some(b) = batch.get_mut(at) {
                                b.found += 1;
                            }
                        }
                    }
                }
            }
            a.close(cur);
        }
        self.st.top = 0;
        Ok(())
    }

    /// The catalog's trees exist with their kinds, and the ledger is a
    /// row per version, ascending, decoding, the last the catalog's.
    fn audit_catalog<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        key: &mut [u8],
        row: &mut [u8],
        report: &mut dyn FnMut(Problem),
    ) -> Result<(), ExecError> {
        for (tree, kind) in self.c.trees() {
            match snap.tree_info(tree).map_err(ExecError::Store)? {
                Some(info) if info.kind == kind => {}
                Some(_) => report(Problem::Catalog("a tree of another kind")),
                None => report(Problem::Catalog("a tree the catalog names is missing")),
            }
        }
        if snap.tree_info(CATALOG).map_err(ExecError::Store)?.is_none() {
            report(Problem::Catalog("no catalog tree"));
        }
        let mut last: Option<LedgerRow> = None;
        let mut bad_rows = 0u64;
        let _ = (key, row);
        digest::each_row(snap, SCHEMA_LEDGER, |k, v| {
            let version = <[u8; 8]>::try_from(k).map(u64::from_be_bytes);
            match version.ok().and_then(|n| LedgerRow::decode(n, v)) {
                Some(r) if last.is_none_or(|l| l.version < r.version) => last = Some(r),
                _ => bad_rows += 1,
            }
            Ok(())
        })
        .map_err(ExecError::Store)?;
        if bad_rows > 0 {
            report(Problem::Catalog("ledger rows that do not decode"));
        }
        match last {
            Some(l) if l.version == self.c.version() && l.source == *self.c.digest() => {}
            _ => report(Problem::Catalog(
                "the ledger's last row is not the catalog's",
            )),
        }
        Ok(())
    }
}
