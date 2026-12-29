//! A pending migration's builds and program (DESIGN.md §15).
//!
//! A [`Builder`] is an executor over the new schema and the prepared
//! catalog, bound to the active one's head. It runs three kinds of
//! transaction the writer schedules by [`Builder::work`]: merges of a
//! pending trigram index's rows, build steps, and the program's
//! commands. And it is the hook an active schema's command writes rows
//! through ([`Executor::command_building`]), which keeps the builds.
//!
//! A build step passes one existing table's rows in primary key order
//! from its pass's cursor, the last key it read: it puts each row's
//! entries in the table's new indexes, evaluates its new checks and
//! queues the parent checks of its new foreign keys. The hook keeps a
//! row's builds only at or below the cursor: a row above it is read by
//! a later step as it stands then, so each row is built once, from its
//! last state. A row a hook or step finds violating a build fails the
//! migration, recorded, and never aborts the writing transaction.

use super::access::{Access, Maintain, TxAccess};
use super::lookup::rw_rw;
use super::merge::{read_counter, Merge};
use super::value::V;
use super::{stop, Args, Call, Ctx, ExecError, Executor, Fail, FkCheck, HeadIs};
use crate::catalog::{
    head_pending, head_with_program, pass_key, Build, CatalogError, Prepared, Record, Violation,
    ViolationKind, HEAD_KEY, HEAD_LEN, PASS_DONE, PASS_RUNNING,
};
use std::cell::RefCell;
use td_alloc::{Budget, BudgetVec};
use td_db::btree::{Direction, Start};
use td_db::db::Snapshot;
use td_db::engine::{Abort, CATALOG};
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::row::ROW_MAX;
use td_db::txn::{Program, Stop, Tx, Write};
use td_db_client::schema::{IndexKind, Run, Schema};
use td_db_plan::{
    Body, Bounds, Plan, Plans, COMMAND_VISITS_MAX, LOG_MAX, NONE, PRIMARY_PATH, PUT_LOG,
    ROW_REGISTER, TREE_OPS_MAX, TRIGRAM_PENDING_CAP, WORK_MAX,
};

/// The `Busy` reason of a command whose executor does not keep the
/// migration pending: retry it through the migration's [`Builder`], or
/// without one once it ended.
pub const BUSY_MIGRATION: &str = "a migration is pending";
/// Rows one build step reads at most.
pub const BUILD_SLICE: u32 = 256;
const ROW: usize = ROW_REGISTER as usize;
/// What a build step keeps of the engine's bounds past its rows: its
/// pass's progress and the pending record put, and their log.
pub(crate) const TAIL_OPS: u64 = 2;
pub(crate) const TAIL_LOG: u64 = 2 * (PUT_LOG + 8 + 64 + 2 * KEY_MAX as u64);

/// What the writer runs next for a pending migration: a merge of a
/// pending trigram index past its rows' threshold, a build step, the
/// program's next command, or nothing, the migration ready to activate
/// or failed and to cancel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Held by value: no work allocates.
#[allow(clippy::large_enum_variant)]
pub enum Work {
    Merge(u32),
    Build,
    Program,
    Ready,
    Failed(Violation),
}

/// A pass's cursor as the running transaction read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cur {
    Unread,
    /// No step read a row yet.
    Before,
    /// The last key read, its length in [`Builder::keys`].
    At(usize),
    Done,
}

/// What [`Executor::pending_rows`] does with a row's builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Put,
    Delete,
    /// At a transaction's end: its unique entries and checks.
    Judge,
}

/// Rows a transaction's hook defers a verdict on, and their keys'
/// bytes; past either, a verdict is the write's own.
const DEFER_ROWS: usize = 1_024;
const DEFER_BYTES: usize = 64 << 10;

/// A pending migration's executor and hook.
pub struct Builder<'s> {
    exec: Executor<'s>,
    build: &'s Build,
    /// Per new table: its pass's cursor, the key at `KEY_MAX` a table.
    cur: BudgetVec<Cur>,
    keys: BudgetVec<u8>,
    /// Per new table: a new foreign key names it its parent.
    parent: BudgetVec<bool>,
    /// The row a hooked write replaces.
    old: BudgetVec<u8>,
    violation: Option<Violation>,
    /// The rows the last build step read.
    read: u32,
    /// Whether the record says the migration failed, as this
    /// transaction read it.
    failed: Option<bool>,
    /// Rows whose unique entries or checks a write found violated,
    /// judged again at the transaction's end: a table and a key span.
    defer: BudgetVec<(u32, usize, usize)>,
    defer_n: usize,
    defer_keys: BudgetVec<u8>,
    defer_used: usize,
    /// A test's lower bounds for a step: visits, operations, log.
    #[cfg(test)]
    pub(crate) room: Option<[u64; 3]>,
    /// What the last step spent: visits, tree operations, log, rows.
    #[cfg(test)]
    pub(crate) seen: (u64, u64, u64, u32),
}

const ALLOC: ExecError = ExecError::Invalid("the executor's memory");

fn bad() -> Fail {
    Fail::Invalid("a build the executor did not plan")
}

/// The context maintenance evaluates in: no arguments, uploads or
/// caller.
fn maintenance() -> Ctx<'static> {
    Ctx {
        args: &Args::EMPTY,
        uploads: &[],
        caller: "",
        call: 0,
        plan: Plan {
            body: Body::Command(Run::default()),
            lets: Run::default(),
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

fn copy(dst: &mut [u8], src: &[u8]) -> Result<usize, Stop> {
    dst.get_mut(..src.len())
        .ok_or(Stop::Error(Error::Invalid("a row past its buffer")))?
        .copy_from_slice(src);
    Ok(src.len())
}

fn write(tx: &mut Tx<'_>, tree: u32, key: &[u8], value: Option<&[u8]>) -> Result<(), Stop> {
    match value {
        Some(v) => tx.put(Write::Row, tree, key, v),
        None => tx.delete(Write::Row, tree, key),
    }
}

/// Record `v` as the migration's failure, unless one already is.
fn record(tx: &mut Tx<'_>, v: Violation) -> Result<(), Stop> {
    let mut rec = Record::get(tx)?;
    if rec.failed.is_none() {
        rec.failed = Some(v);
        rec.store(tx)?;
    }
    Ok(())
}

impl<'s> Builder<'s> {
    /// The executor of `next`, a migration [`Begin`](crate::catalog::Begin)
    /// made pending, over `s`, its schema, and `p`, its plans; allocated
    /// once from `budget`, like an [`Executor`].
    pub fn new(
        s: &'s Schema<'s>,
        p: &'s Plans,
        next: &'s Prepared,
        key: &[u8; 32],
        budget: &Budget,
    ) -> Result<Self, ExecError> {
        let (Some(build), Some((version, digest))) = (next.build(), next.base()) else {
            return Err(ExecError::Invalid(
                "a migration with nothing to build or run",
            ));
        };
        let mut exec = Executor::new(s, p, next.catalog(), key, budget)?;
        exec.base = Some((version, *digest));
        let nt = s.tables().len();
        let mut frozen = td_alloc::BudgetVec::with_capacity(budget, nt).map_err(|_| ALLOC)?;
        for (t, tm) in exec.meta.tables.iter_mut().enumerate() {
            tm.write_format = *build.old_format.get(t).ok_or(ALLOC)?;
            if build.frozen.get(t) == Some(&true) {
                frozen.try_push(tm.tree).map_err(|_| ALLOC)?;
            }
        }
        exec.frozen = frozen;
        let mut parent = BudgetVec::filled(budget, nt, false).map_err(|_| ALLOC)?;
        for (f, fk) in s.foreign_keys().iter().enumerate() {
            if build.fk.get(f) == Some(&true) {
                *parent.get_mut(fk.table as usize).ok_or(ALLOC)? = true;
            }
        }
        Ok(Self {
            exec,
            build,
            cur: BudgetVec::filled(budget, nt, Cur::Unread).map_err(|_| ALLOC)?,
            keys: BudgetVec::filled(budget, nt.saturating_mul(KEY_MAX), 0).map_err(|_| ALLOC)?,
            parent,
            old: BudgetVec::filled(budget, ROW_MAX, 0).map_err(|_| ALLOC)?,
            violation: None,
            read: 0,
            failed: None,
            defer: BudgetVec::filled(budget, DEFER_ROWS, (0, 0, 0)).map_err(|_| ALLOC)?,
            defer_n: 0,
            defer_keys: BudgetVec::filled(budget, DEFER_BYTES, 0).map_err(|_| ALLOC)?,
            defer_used: 0,
            #[cfg(test)]
            room: None,
            #[cfg(test)]
            seen: (0, 0, 0, 0),
        })
    }

    /// What the writer runs next (DESIGN.md §15): a failure first, then
    /// a merge of a pending trigram index whose rows need one, then the
    /// build steps until every pass is done, then the program's
    /// commands in order, then nothing: the migration activates.
    pub fn work<S: Storage, C: Clock>(&self, snap: &Snapshot<'_, S, C>) -> Result<Work, ExecError> {
        self.exec.current(snap)?;
        let rec = Record::read(snap)
            .map_err(|e| match e {
                CatalogError::Store(e) => ExecError::Store(e),
                _ => ExecError::Invalid("a pending record of another shape"),
            })?
            .ok_or(ExecError::SchemaChanged)?;
        if let Some(v) = rec.failed {
            return Ok(Work::Failed(v));
        }
        for (i, ix) in self.exec.s.indexes().iter().enumerate() {
            let i = u32::try_from(i).map_err(|_| ALLOC)?;
            let pending = self.build.index.get(i as usize) == Some(&true);
            if pending
                && ix.kind == IndexKind::Trigram
                && self.exec.trigram_state(snap, i)?.needs_merge()
            {
                return Ok(Work::Merge(i));
            }
        }
        if !rec.built {
            return Ok(Work::Build);
        }
        let done = snap
            .get(CATALOG, HEAD_KEY, head_pending)
            .map_err(ExecError::Store)?
            .flatten()
            .map_or(0, |(_, n)| n);
        if done < self.build.program_len() {
            return Ok(Work::Program);
        }
        Ok(Work::Ready)
    }

    /// One build step: up to `slice` rows, 1 to [`BUILD_SLICE`], of the
    /// first pass not done, fewer where a pending trigram index's rows
    /// would pass their cap or the engine's bounds would not hold the
    /// next row's worst case. The step after the last pass's end marks
    /// the builds done. On `ReadBudget`, `Budget` or `Footprint` the
    /// writer halves the slice down to one row.
    pub fn build_step<'x>(&'x mut self, slice: u32) -> BuildStep<'x, 's> {
        BuildStep {
            b: RefCell::new(self),
            slice,
        }
    }

    /// The rows the last build step read, which count once it commits.
    pub fn read(&self) -> u64 {
        u64::from(self.read)
    }

    /// The program's next command, run as `caller`, once every pass is
    /// done; it counts itself in the head, so a command never runs
    /// twice.
    pub fn program_step<'x>(&'x mut self, caller: &'x str) -> ProgramStep<'x, 's> {
        ProgramStep {
            b: RefCell::new(self),
            caller,
        }
    }

    /// One merge step of pending trigram index `index`.
    pub fn merge<'x>(&'x mut self, index: u32, slice: u32) -> Merge<'x, 's> {
        self.exec.trigram_merge(index, slice)
    }

    /// Whether the migration failed, the record read once a
    /// transaction.
    fn failed(&mut self, tx: &mut Tx<'_>) -> Result<bool, Stop> {
        if let Some(f) = self.failed {
            return Ok(f);
        }
        let f = Record::get(tx)?.failed.is_some();
        self.failed = Some(f);
        Ok(f)
    }

    /// Defer the verdict on table `t`'s row `key` to the transaction's
    /// end; false past the room to.
    fn defer_row(&mut self, t: u32, key: &[u8]) -> bool {
        let (at, n) = (self.defer_used, self.defer_n);
        let end = at.saturating_add(key.len());
        let (Some(slot), Some(dst)) = (self.defer.get_mut(n), self.defer_keys.get_mut(at..end))
        else {
            return false;
        };
        dst.copy_from_slice(key);
        *slot = (t, at, key.len());
        self.defer_n = n + 1;
        self.defer_used = end;
        true
    }

    /// Whether a pass covers `key` of table `t`: a key at or below its
    /// cursor, or every key once done.
    fn covered(&mut self, tx: &mut Tx<'_>, t: usize, key: &[u8]) -> Result<bool, Stop> {
        let at = t.saturating_mul(KEY_MAX);
        let room = self
            .keys
            .get_mut(at..at.saturating_add(KEY_MAX))
            .ok_or(Stop::Error(Error::Invalid("a pass of no table")))?;
        let cur = self
            .cur
            .get_mut(t)
            .ok_or(Stop::Error(Error::Invalid("a pass of no table")))?;
        if *cur == Cur::Unread {
            let tree = self
                .exec
                .meta
                .tables
                .get(t)
                .ok_or(Stop::Error(Error::Invalid("a pass of no table")))?
                .tree;
            let got = tx.get(CATALOG, &pass_key(tree), |v| match v.split_first() {
                Some((&PASS_DONE, [])) => Ok(Cur::Done),
                Some((&PASS_RUNNING, k)) => copy(room, k).map(Cur::At),
                _ => Err(Stop::Error(Error::Invalid(
                    "a pass's progress of another shape",
                ))),
            })?;
            *cur = match got {
                None => Cur::Before,
                Some(c) => c?,
            };
        }
        Ok(match *cur {
            Cur::Done => true,
            Cur::At(n) => room.get(..n).is_some_and(|last| key <= last),
            Cur::Before | Cur::Unread => false,
        })
    }
}

impl Maintain for Builder<'_> {
    fn pending(&self) -> (&[u8; 32], u32) {
        (self.exec.c.digest(), self.exec.c.next_tree())
    }

    fn begin(&mut self) {
        self.cur.fill(Cur::Unread);
        self.violation = None;
        self.failed = None;
        self.defer_n = 0;
        self.defer_used = 0;
        self.exec.fk_reset(0);
    }

    fn row(
        &mut self,
        tx: &mut Tx<'_>,
        tree: u32,
        key: &[u8],
        value: Option<&[u8]>,
    ) -> Result<(), Stop> {
        let table = self.exec.meta.tables.iter().position(|m| m.tree == tree);
        let Some(t) = table else {
            return write(tx, tree, key, value);
        };
        let pass = self.build.pass.get(t) == Some(&true);
        let parent = value.is_none() && self.parent.get(t) == Some(&true);
        if !pass && !parent {
            return write(tx, tree, key, value);
        }
        let covered = pass && self.covered(tx, t, key)?;
        // A failed migration's trees are only dropped: kept no longer,
        // its pending trigram rows reach no cap.
        if (!covered && !parent) || self.failed(tx)? {
            return write(tx, tree, key, value);
        }
        let build: &Build = self.build;
        let Self { exec, old, .. } = &mut *self;
        let had = match tx.get(tree, key, |v| copy(old, v))? {
            Some(n) => Some(n?),
            None => None,
        };
        write(tx, tree, key, value)?;
        let was = match had {
            Some(n) => Some(old.get(..n).ok_or(Stop::Error(Error::Invalid("a row")))?),
            None => None,
        };
        let now = if covered { value } else { None };
        let mut a = TxAccess {
            tx,
            visits: 0,
            hook: None,
        };
        let t = u32::try_from(t).map_err(|_| Stop::Error(Error::Invalid("a table")))?;
        let v = exec
            .maintain(&mut a, build, t, key, was, now, covered, parent)
            .map_err(stop)?;
        // A unique key or check violated now may hold at the end, which
        // is the state judged; past the room to defer, judged now.
        if v.is_some() && !self.defer_row(t, key) {
            self.violation = self.violation.or(v);
        }
        Ok(())
    }

    fn end(&mut self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let Self {
            exec,
            build,
            old,
            defer,
            defer_keys,
            defer_n,
            violation,
            ..
        } = &mut *self;
        for &(t, at, len) in defer.iter().take(*defer_n) {
            if violation.is_some() {
                break;
            }
            let key = defer_keys
                .get(at..at.saturating_add(len))
                .ok_or(Stop::Error(Error::Invalid("a deferred key")))?;
            let mut a = TxAccess {
                tx: &mut *tx,
                visits: 0,
                hook: None,
            };
            *violation = exec.judge(&mut a, build, t, key, old).map_err(stop)?;
        }
        if self.violation.is_none() {
            let mut a = TxAccess {
                tx: &mut *tx,
                visits: 0,
                hook: None,
            };
            self.violation = self.exec.fk_violation(&mut a).map_err(stop)?;
        }
        match self.violation {
            Some(v) => record(tx, v),
            None => Ok(()),
        }
    }
}

/// The program of one build step: see [`Builder::build_step`].
pub struct BuildStep<'x, 's> {
    b: RefCell<&'x mut Builder<'s>>,
    slice: u32,
}

impl Program for BuildStep<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut b = self
            .b
            .try_borrow_mut()
            .map_err(|_| Stop::Error(Error::Invalid("the executor is running")))?;
        const ROOM: [u64; 3] = [COMMAND_VISITS_MAX, TREE_OPS_MAX, LOG_MAX];
        #[cfg(test)]
        let room = b.room.unwrap_or(ROOM);
        #[cfg(not(test))]
        let room = ROOM;
        let Builder { exec, build, .. } = &mut **b;
        exec.current_in(tx, None)?;
        let mut a = TxAccess {
            tx,
            visits: 0,
            hook: None,
        };
        let rows = exec
            .build_step(&mut a, build, self.slice, room)
            .map_err(stop)?;
        b.read = rows;
        #[cfg(test)]
        {
            let (visits, s) = b.exec.st.seen;
            b.seen = (visits, s.tree_ops, s.log_bytes, rows);
        }
        Ok(())
    }
}

/// The program of the program's next command: see
/// [`Builder::program_step`].
pub struct ProgramStep<'x, 's> {
    b: RefCell<&'x mut Builder<'s>>,
    caller: &'x str,
}

impl Program for ProgramStep<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut b = self
            .b
            .try_borrow_mut()
            .map_err(|_| Stop::Error(Error::Invalid("the executor is running")))?;
        let Builder { exec, build, .. } = &mut **b;
        // The head and the record: the two visits the planner leaves a
        // migration command.
        let mut head = [0u8; HEAD_LEN];
        let got = tx.get(CATALOG, HEAD_KEY, |v| {
            (exec.head(v, None), copy(&mut head, v))
        })?;
        match got {
            Some((HeadIs::Current, Ok(HEAD_LEN))) => {}
            _ => return Err(Stop::Abort(Abort::SchemaChanged)),
        }
        let refuse = |m| Err(Stop::Error(Error::Invalid(m)));
        let done = head_pending(&head).map_or(0, |(_, n)| n);
        let rec = Record::get(tx)?;
        if rec.failed.is_some() {
            return refuse("the migration failed: cancel it");
        }
        if !rec.built {
            return refuse("a build is pending");
        }
        let Some(&statement) = build.program.get(usize::from(done)) else {
            return refuse("the migration's program has run");
        };
        let call = Call {
            statement,
            args: Args::EMPTY,
            uploads: &[],
        };
        exec.run_calls(tx, self.caller, &[call], None)?;
        let mut out = [0u8; HEAD_LEN];
        let next = done
            .checked_add(1)
            .ok_or(Stop::Error(Error::Invalid("a program's count")))?;
        head_with_program(&head, next, &mut out).ok_or(Stop::Error(Error::Invalid("a head")))?;
        tx.put(Write::Entry, CATALOG, HEAD_KEY, &out)
    }
}

impl Executor<'_> {
    /// Copy table `t`'s row, `key` and `value`, into the row register,
    /// decoded.
    pub(super) fn load_row(&mut self, t: u32, key: &[u8], value: &[u8]) -> Result<(), Fail> {
        self.bind(ROW, t, PRIMARY_PATH)?;
        let r = *self.st.regs.get(ROW).ok_or_else(bad)?;
        if key.len() > r.buf.key.cap || value.len() > r.buf.row.cap {
            return Err(Fail::Invalid("a row past its table's widths"));
        }
        let (k, v) = rw_rw(&mut self.st.arena, r.buf.key, r.buf.row)?;
        k.get_mut(..key.len()).ok_or_else(bad)?.copy_from_slice(key);
        v.get_mut(..value.len())
            .ok_or_else(bad)?
            .copy_from_slice(value);
        let r = self.st.regs.get_mut(ROW).ok_or_else(bad)?;
        r.buf.key.len = key.len();
        r.buf.row.len = value.len();
        self.load(ROW)
    }

    /// Keep a hooked write's builds: the row's entries out of the new
    /// indexes (`was`, when the pass covers it), its parent's children
    /// checked when a new foreign key names it (`parent`, a delete),
    /// and the new row's builds (`now`, when covered).
    #[allow(clippy::too_many_arguments)]
    fn maintain(
        &mut self,
        a: &mut TxAccess<'_, '_>,
        b: &Build,
        t: u32,
        key: &[u8],
        was: Option<&[u8]>,
        now: Option<&[u8]>,
        covered: bool,
        parent: bool,
    ) -> Result<Option<Violation>, Fail> {
        let cx = maintenance();
        self.st.top = 0;
        self.st.work_limit = self.st.arena.len();
        if let Some(row) = was {
            self.load_row(t, key, row)?;
            if covered {
                self.pending_rows(a, &cx, b, t, Mode::Delete)?;
            }
            if parent {
                for (f, fk) in self.s.foreign_keys().iter().enumerate() {
                    if b.fk.get(f) != Some(&true) || fk.table != t {
                        continue;
                    }
                    let fp = *self.p.foreign_keys().get(f).ok_or_else(bad)?;
                    let f = u32::try_from(f).map_err(|_| bad())?;
                    self.child_check(&cx, &fp, f, ROW)?;
                }
            }
            self.st.top = 0;
        }
        let Some(row) = now else {
            return Ok(None);
        };
        self.load_row(t, key, row)?;
        let v = self.pending_rows(a, &cx, b, t, Mode::Put);
        self.st.top = 0;
        v
    }

    /// The new indexes' entries of the row in the row register: put,
    /// deleted, or judged at a transaction's end (`Mode`). Put, its new
    /// checks are evaluated and its new foreign keys' parent checks
    /// queued; judged, its unique entries probed and put if a write
    /// deferred them, and its checks evaluated. The first violation.
    fn pending_rows(
        &mut self,
        a: &mut TxAccess<'_, '_>,
        cx: &Ctx<'_>,
        b: &Build,
        t: u32,
        mode: Mode,
    ) -> Result<Option<Violation>, Fail> {
        let tbl = *self.s.tables().get(t as usize).ok_or_else(bad)?;
        let mut v = None;
        for i in tbl.indexes.ids() {
            if b.index.get(i as usize) != Some(&true) {
                continue;
            }
            let ip = *self.p.indexes().get(i as usize).ok_or_else(bad)?;
            if ip.filter != NONE && !self.test(a, cx, ip.filter)? {
                continue;
            }
            let ix = self.meta.index(i)?;
            if ix.kind == IndexKind::Trigram {
                match mode {
                    Mode::Put => self.trigram_put(a, cx, &ix)?,
                    Mode::Delete => self.trigram_delete(a, cx, &ix)?,
                    Mode::Judge => {}
                }
                continue;
            }
            let (klen, vlen, probe) = self.entry_of(cx, &ix, ROW)?;
            if !probe {
                match mode {
                    Mode::Put => self.put_entry(a, ix.tree, klen, Some(vlen))?,
                    Mode::Delete => self.put_entry(a, ix.tree, klen, None)?,
                    Mode::Judge => {}
                }
                continue;
            }
            // A unique entry: whose it is, if any.
            let held = {
                let key = self.scr.ekey.get(..klen).ok_or_else(bad)?;
                a.get(ix.tree, key, &mut self.scr.rbuf)?
            };
            let ours = held.is_some_and(|n| {
                self.scr.rbuf.get(..n).is_some()
                    && self.scr.rbuf.get(..n) == self.scr.evalue.get(..vlen)
            });
            match (mode, held) {
                // Another row's, its put deferred: not ours to delete.
                (Mode::Delete, _) if !ours => {}
                (Mode::Delete, _) => self.put_entry(a, ix.tree, klen, None)?,
                (_, Some(_)) if ours => {}
                (_, Some(_)) => {
                    if v.is_none() {
                        v = Some(self.violation(cx, ViolationKind::Unique, i, t)?);
                    }
                }
                (_, None) => self.put_entry(a, ix.tree, klen, Some(vlen))?,
            }
        }
        if mode == Mode::Delete {
            return Ok(v);
        }
        let checks = self.p.tables().get(t as usize).ok_or_else(bad)?.checks;
        for (j, k) in tbl.checks.ids().enumerate() {
            if b.check.get(k as usize) != Some(&true) {
                continue;
            }
            let at = (checks.start as usize).saturating_add(j);
            let prog = *self.p.conds().get(at).ok_or_else(bad)?;
            if self.eval(a, cx, prog)? == V::Bool(false) && v.is_none() {
                v = Some(self.violation(cx, ViolationKind::Check, k, t)?);
            }
        }
        if mode == Mode::Put {
            self.parent_checks_of(cx, t, ROW, u64::MAX, &|f| {
                b.fk.get(f as usize) == Some(&true)
            })?;
        }
        Ok(v)
    }

    /// Judge table `t`'s row `key` as the transaction leaves it, a
    /// write of it having deferred a verdict; none if it is gone.
    fn judge(
        &mut self,
        a: &mut TxAccess<'_, '_>,
        b: &Build,
        t: u32,
        key: &[u8],
        buf: &mut [u8],
    ) -> Result<Option<Violation>, Fail> {
        let tree = self.meta.table(t)?.tree;
        let Some(n) = a.get(tree, key, buf)? else {
            return Ok(None);
        };
        let cx = maintenance();
        self.st.top = 0;
        self.st.work_limit = self.st.arena.len();
        self.load_row(t, key, buf.get(..n).ok_or_else(bad)?)?;
        let v = self.pending_rows(a, &cx, b, t, Mode::Judge);
        self.st.top = 0;
        v
    }

    /// A violation naming the row in the row register.
    fn violation(
        &mut self,
        cx: &Ctx<'_>,
        kind: ViolationKind,
        item: u32,
        t: u32,
    ) -> Result<Violation, Fail> {
        let tree = self.meta.table(t)?.tree;
        let n = self.encode_pk(cx, t, ROW)?;
        let key = self.scr.kbuf.get(..n).ok_or_else(bad)?;
        Violation::new(kind, item, tree, key).ok_or_else(bad)
    }

    /// The first queued foreign key check that fails, as a violation:
    /// a parent check names the child row, a child check the parent.
    fn fk_violation(&mut self, a: &mut TxAccess<'_, '_>) -> Result<Option<Violation>, Fail> {
        let Some(c) = self.fk_failed(a)? else {
            return Ok(None);
        };
        let FkCheck { key, extra, fk, .. } = c;
        let span = |r: (usize, usize)| self.st.fk_bytes.get(r.0..r.0.saturating_add(r.1));
        let (tree, bytes) = if c.child_tree == u32::MAX {
            (self.meta.table(c.child_table)?.tree, span(extra))
        } else {
            (c.parent_tree, span(key))
        };
        let bytes = bytes.ok_or_else(bad)?;
        Ok(Some(
            Violation::new(ViolationKind::ForeignKey, fk, tree, bytes).ok_or_else(bad)?,
        ))
    }

    /// One build step of `b` within `room`, the step's visits, tree
    /// operations and log.
    fn build_step(
        &mut self,
        a: &mut TxAccess<'_, '_>,
        b: &Build,
        slice: u32,
        room: [u64; 3],
    ) -> Result<u32, Fail> {
        let mut rec = Record::get(a.tx).map_err(Fail::Stop)?;
        a.visits += 1;
        if rec.failed.is_some() || rec.built {
            return Ok(0);
        }
        // The first pass not done, and its cursor.
        let mut last = [0u8; KEY_MAX];
        let mut found = None;
        for t in b.pass_tables() {
            let tree = self.meta.table(t)?.tree;
            let got = a.get(CATALOG, &pass_key(tree), &mut self.scr.rbuf)?;
            let Some(n) = got else {
                found = Some((t, None));
                break;
            };
            let v = self.scr.rbuf.get(..n).ok_or_else(bad)?;
            match v.split_first() {
                Some((&PASS_DONE, [])) => continue,
                Some((&PASS_RUNNING, k)) => {
                    last.get_mut(..k.len()).ok_or_else(bad)?.copy_from_slice(k);
                    found = Some((t, Some(k.len())));
                    break;
                }
                _ => return Err(Fail::Invalid("a pass's progress of another shape")),
            }
        }
        let Some((t, from)) = found else {
            rec.built = true;
            rec.store(a.tx).map_err(Fail::Stop)?;
            return Ok(0);
        };
        let tm = self.meta.table(t)?;
        let tbl = *self.s.tables().get(t as usize).ok_or_else(bad)?;
        // No row past a pending trigram index's cap.
        let mut rows = slice.clamp(1, BUILD_SLICE);
        for i in tbl.indexes.ids() {
            let ix = self.meta.index(i)?;
            if b.index.get(i as usize) == Some(&true) && ix.kind == IndexKind::Trigram {
                let c = read_counter(a, ix.tree.saturating_add(1), &mut self.scr.evalue)?;
                rows = rows.min(TRIGRAM_PENDING_CAP.saturating_sub(c.pending));
            }
        }
        let ib = self.p.tables().get(t as usize).ok_or_else(bad)?.insert;
        let cx = maintenance();
        self.st.top = 0;
        self.st.work_limit = self.st.arena.len();
        self.st.spent = super::Spent::default();
        self.fk_reset(a.tx.now_ms());
        self.bind(ROW, t, PRIMARY_PATH)?;
        let mark = self.st.top;
        let r0 = *self.st.regs.get(ROW).ok_or_else(bad)?;
        let [visits, ops, log] = room;
        let mut cur = {
            let lo = match from {
                Some(n) => Start::Excluded(last.get(..n).ok_or_else(bad)?),
                None => Start::Edge,
            };
            a.open(tm.tree, Direction::Forward, lo, Start::Edge)?
        };
        let mut read = 0u32;
        let mut done = false;
        let mut at = from;
        let mut v = None;
        let r = (|| {
            while read < rows && v.is_none() {
                // The next row's worst case, and its cursor's visit.
                let s = &self.st.spent;
                let fits = a.visits.saturating_add(1).saturating_add(ib.visits) <= visits
                    && s.tree_ops + ib.tree_ops + TAIL_OPS <= ops
                    && s.log_bytes + ib.log_bytes + TAIL_LOG <= log;
                if !fits {
                    break;
                }
                let got = {
                    let (k, row) = rw_rw(&mut self.st.arena, r0.buf.key, r0.buf.row)?;
                    a.next(&mut cur, k, row)?
                };
                let Some((kl, vl)) = got else {
                    done = true;
                    break;
                };
                if let Some(x) = self.st.regs.get_mut(ROW) {
                    x.buf.key.len = kl;
                    x.buf.row.len = vl;
                }
                self.load(ROW)?;
                let k = self
                    .st
                    .arena
                    .get(r0.buf.key.at..r0.buf.key.at.saturating_add(kl))
                    .ok_or_else(bad)?;
                last.get_mut(..kl).ok_or_else(bad)?.copy_from_slice(k);
                at = Some(kl);
                v = self.pending_rows(a, &cx, b, t, Mode::Put)?;
                self.st.top = mark;
                read += 1;
            }
            Ok(())
        })();
        a.close(cur);
        r?;
        if v.is_none() {
            v = self.fk_violation(a)?;
        }
        let mut pv = [0u8; 1 + KEY_MAX];
        let (state, n) = match (done, at) {
            (true, _) => (PASS_DONE, 1),
            (false, Some(n)) => {
                let k = last.get(..n).ok_or_else(bad)?;
                pv.get_mut(1..1 + n).ok_or_else(bad)?.copy_from_slice(k);
                (PASS_RUNNING, 1 + n)
            }
            (false, None) => (PASS_RUNNING, 0),
        };
        if let Some(s) = pv.first_mut() {
            *s = state;
        }
        if n > 0 {
            let p = pv.get(..n).ok_or_else(bad)?;
            a.tx.put(Write::Entry, CATALOG, &pass_key(tm.tree), p)
                .map_err(Fail::Stop)?;
        }
        if let Some(v) = v {
            rec.failed = Some(v);
            rec.store(a.tx).map_err(Fail::Stop)?;
        }
        #[cfg(test)]
        {
            self.st.seen = (a.visits, self.st.spent);
        }
        Ok(read)
    }
}
