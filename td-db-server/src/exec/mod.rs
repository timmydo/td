//! The executor (DESIGN.md §12, §13 "Execution"): it runs the plans of
//! [`td_db_plan`] exactly as compiled, a query on a [`Snapshot`] and a
//! command as a [`Program`] the writer runs over its [`Tx`].
//!
//! [`Executor::new`] allocates everything a connection needs once: the
//! 256 KiB execution arena the planner bounds a statement's working
//! memory by, registers, let and loop slots, the foreign key queue, and
//! key, row and entry buffers. Running a statement allocates nothing:
//! registers, probe keys, let rows and a write's new row are carved from
//! the arena as the planner accounted them (its `row_image` mirrors
//! [`Layout`]) and given back as lookups close.
//!
//! A program decides only from what it reads through its `Tx`, its
//! arguments, the group's clock and the caller's role, and starts from
//! nothing each run, so a group applied again decides the same
//! (DESIGN.md §12).

mod access;
mod audit;
mod build;
mod eval;
mod export;
mod import;
mod lookup;
mod merge;
mod postings;
mod resume;
mod run;
mod search;
mod vacuum;
pub(crate) mod value;
mod write;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unreachable
)]
mod tests;

use crate::catalog::{self, head_is, HEAD_KEY};
pub use access::Maintain;
use access::{SnapAccess, TxAccess};
pub use audit::{
    empty_state, Audited, Problem, Shown, ALIVE_ROWS, AUDIT_EXTRA, BLOB_BATCH, STOPPED, UNDECODABLE,
};
pub use build::{BuildStep, Builder, ProgramStep, Work, BUILD_SLICE, BUSY_MIGRATION};
pub use export::{
    export, table_frame, tables_in_order, ExportOf, Exported, CANON_ROW, EXPORT_EXTRA,
};
pub use import::{
    entry as import_entry_at, ColumnFrom, Entry as ImportEntry, ImportRows, RowRefusal, Why,
    ENTRY_HEAD as IMPORT_ENTRY_HEAD, IMPORT_ROWS,
};
use std::cell::RefCell;
use std::hash::BuildHasher;
use td_alloc::{Budget, BudgetVec};
use td_db::blob::BlobAdd;
use td_db::db::{Reader, Snapshot};
use td_db::engine::{Abort, CATALOG};
use td_db::error::Error;
use td_db::io::{Clock, Storage};
use td_db::key::KEY_MAX;
use td_db::row::{Field, ROW_MAX};
use td_db::txn::{Program, Stop, Tx};
use td_db::types::{Column, Type};
use td_db_client::schema::{IndexKind, Run, Schema, TABLE_COLUMNS};
use td_db_client::wire::CALLS_MAX;
use td_db_plan::{
    Body, Plan, Plans, FRAME_BODY, PLACES, QUERY_READS, REGISTERS, TRIGRAM_PART, WORK_MAX,
};
use value::V;

pub use crate::catalog::Catalog;
pub use merge::{Merge, TrigramState, MERGE_ROWS, MERGE_SLICE, OVERFLOW_LIST};
pub use td_db::types::Value;
pub use td_db_client::wire::{Arg, ArgRef, Args, Array};
pub use vacuum::{Vacuum, VACUUM_MIN, VACUUM_SLICE};

// td-db-bench measures the text trigram extraction and the posting
// intersections themselves (DESIGN.md §20).
pub(crate) use lookup::{sort_u32, trigram};
pub(crate) use postings::{gallop_short, intersect, merge, BLOCK as POSTING_BLOCK};
// A connection extracts an upload's trigram set to this bound.
pub(crate) use write::TRIGRAMS_MAX;

/// The `Busy` reason of an insert into a trigram index whose pending
/// rows are at their cap (DESIGN.md §14): retry once a merge ran.
pub const BUSY_TRIGRAM: &str = "trigram index pending full";
/// A pending migration's program writing a table the active schema
/// holds to an index, check or foreign key the new one drops or
/// changes (DESIGN.md §15).
pub(crate) const FROZEN: &str = "a migration command writes a table whose index, check or \
                                 foreign key the new schema drops or changes";
/// A posting block's numbers in the executor's scratch, room left for
/// a merge's new ones before it splits.
pub(crate) const SLOT: usize = postings::BLOCK + MERGE_ROWS;
/// Slots: a search's four lists, its overflow list and its candidates.
const SLOTS: usize = 6;
/// Levels of `on delete cascade` below a deleted row.
const CASCADE_LEVELS: usize = td_db_plan::CASCADE_DEPTH as usize;
/// The executor's registers past the planner's: a write's new row
/// beside its lookup's, and one a cascade level.
pub(crate) const TEMP: usize = REGISTERS;
pub(crate) const CASCADE: usize = TEMP + 1;
const NREGS: usize = CASCADE + CASCADE_LEVELS + 1;
/// Trees a trigram index owns (DESIGN.md §14), from its id: number to
/// primary key, back (and the counter), pending, postings, counts.
pub const TRIGRAM_TREES: u32 = 5;
/// Foreign key checks one transaction queues, duplicates once, and the
/// bytes of their keys (DESIGN.md §18).
pub const FK_CHECKS: usize = 16_384;
pub const FK_BYTES: usize = 512 << 10;
/// `tree_new`'s kind tags: a table, an index, a trigram index's tree.
pub const KIND_TABLE: u8 = 1;
pub const KIND_INDEX: u8 = 2;
pub const KIND_TRIGRAM: u8 = 3;
/// A continuation's longest (DESIGN.md §16): a `count`'s running
/// count, then a position for each place, a lookup the query can cut,
/// each a mode byte, the lookup (`u32`), the rows it yielded before
/// (`u16`), its key's length (`u16`) and the key (none for a verdict),
/// then its tag.
pub const CONTINUATION_MAX: usize =
    resume::HEAD + PLACES * (resume::LEVEL_HEAD + KEY_MAX) + resume::TAG;
// The wire's bound, which a client holds a token in, is this one.
const _: () = assert!(CONTINUATION_MAX == td_db_client::wire::CONTINUATION_MAX);
// A statement's planned blob changes are held to its transaction's.
const _: () = assert!(td_db_plan::BLOB_CHANGES_MAX == td_db::blob::MAX_BLOB_CHANGES as u64);
// A statement's planned row writes fit in its transaction's.
const _: () = assert!(td_db_plan::ROW_WRITES_MAX <= td_db::txn::MAX_ROW_WRITES);

/// A blob a call stores: the upload's claim (DESIGN.md §11), and the
/// trigram set its connection extracted for a trigram index, sorted and
/// distinct, or `None` to index it as `overflow` (DESIGN.md §14).
#[derive(Clone, Copy, Debug)]
pub struct Upload<'a> {
    pub add: BlobAdd,
    pub trigrams: Option<&'a [u32]>,
}

/// One call of a declared statement.
#[derive(Clone, Copy, Debug)]
pub struct Call<'a> {
    /// The statement's declaration index.
    pub statement: u16,
    /// Its arguments as the wire carried them, decoded by its
    /// parameters ([`Args::parse`]).
    pub args: Args<'a>,
    pub uploads: &'a [Upload<'a>],
}

/// A query's end (DESIGN.md §16, `Done(partial, continuation, work)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Done {
    pub rows: u64,
    /// A `scan` stopped it before its `limit`;
    /// [`Executor::continuation`] resumes it.
    pub partial: bool,
    /// Visits taken.
    pub work: u64,
}

/// Why a query, or a call before it ran, failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// The call does not match its statement, or the store its plans.
    Invalid(&'static str),
    /// A bound was passed: one the plan derived (a fault in the
    /// derivation), or a query's page that made no progress.
    Budget(&'static str),
    /// The query met a constraint: arithmetic that overflows, or a value
    /// a let lacks (code 0).
    Constraint(u16),
    /// The store's schema is no longer the one the executor was built
    /// for: an activation committed since (DESIGN.md §15). The client
    /// reconnects with the new schema's digest.
    SchemaChanged,
    Store(Error),
}

/// What stops a statement inside the executor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fail {
    Stop(Stop),
    /// A query's storage reads are spent: a cut, as at a `scan`.
    Reads,
    Invalid(&'static str),
    /// The caller's sink refused a row.
    Sink(ExecError),
}

const ALLOC: ExecError = ExecError::Invalid("the executor's memory");
const BAD: ExecError = ExecError::Invalid("a schema validation did not produce");

/// A span of the arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Buf {
    pub at: usize,
    pub cap: usize,
    pub len: usize,
}

impl Buf {
    pub fn end(&self) -> usize {
        self.at.saturating_add(self.len)
    }
}

/// A register's buffers in the arena, as the planner's `row_image`
/// sizes them: the row's key and value and a scratch its key decodes
/// into; the cursor's two bounds; on an index path the entry's key and
/// value and a scratch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Layout {
    pub key: Buf,
    pub row: Buf,
    pub scratch: Buf,
    pub lo: Buf,
    pub hi: Buf,
    pub ekey: Buf,
    pub evalue: Buf,
    pub escratch: Buf,
}

/// A register: the row a lookup or write stands on, decoded into a
/// value a column of its table.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reg {
    pub table: u32,
    pub buf: Layout,
    pub loaded: bool,
    pub cells: [V; TABLE_COLUMNS],
}

impl Default for Reg {
    fn default() -> Self {
        Self {
            table: u32::MAX,
            buf: Layout::default(),
            loaded: false,
            cells: [V::Null; TABLE_COLUMNS],
        }
    }
}

/// A let's rows in the arena, in the row codec of [`value::encode_row`]
/// (a `count`'s, its `u32`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LetSlot {
    pub buf: Buf,
    pub rows: u64,
    pub items: Run,
    pub count: bool,
}

/// A `for`'s place.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LoopSlot {
    /// The array parameter, or `u16::MAX` over a let.
    pub param: u16,
    pub let_slot: u16,
    pub index: u64,
    /// Over a let: the current row's arena offset.
    pub row: usize,
}

/// A table's codec: its primary key columns and its row's fields, each
/// with its offset in the table's columns.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TableMeta {
    pub tree: u32,
    /// The row format rows are read in (DESIGN.md §15).
    pub format: u16,
    /// The format new rows are written in: `format`, or a pending
    /// migration's program's the active schema's (DESIGN.md §15).
    pub write_format: u16,
    pub first: u32,
    pub ncols: usize,
    /// In [`Meta::keys`] and [`Meta::pos`].
    pub key: (usize, usize),
    /// In [`Meta::fields`] and [`Meta::field_pos`].
    pub fields: (usize, usize),
}

/// An index's entry: its parts, then the primary key columns its parts
/// lack, which a plain entry's key and a unique entry's value carry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexMeta {
    pub tree: u32,
    pub table: u32,
    pub kind: IndexKind,
    pub parts: (usize, usize),
    pub suffix: (usize, usize),
    /// A trigram index's indexed column, its offset in the table.
    pub indexed: usize,
}

/// Table and index codecs, built once. A field a migration added
/// reads its default, from the catalog's pool, in a row of a format
/// before it.
pub(crate) struct Meta<'s> {
    pub tables: BudgetVec<TableMeta>,
    pub indexes: BudgetVec<IndexMeta>,
    pub keys: BudgetVec<Column>,
    pub pos: BudgetVec<u8>,
    pub fields: BudgetVec<Field<'s>>,
    pub field_pos: BudgetVec<u8>,
}

/// One queued foreign key check (DESIGN.md §12: once, at the end).
/// A parent check gets the parent's key and passes, or else the child
/// row it names must no longer reference it; a child check, after a
/// parent's delete, passes when the parent exists again and otherwise
/// requires no row under the child path's prefix.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FkCheck {
    pub parent_tree: u32,
    /// The parent's key in the queue's bytes.
    pub key: (usize, usize),
    /// `u32::MAX` for a parent check, else the child path's tree.
    pub child_tree: u32,
    pub child_table: u32,
    /// The foreign key, for a parent check.
    pub fk: u32,
    /// A parent check's child key, or a child check's path prefix.
    pub extra: (usize, usize),
    pub call: u16,
}

/// What one statement spent, against its plan's bounds.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Spent {
    pub row_writes: u64,
    pub tree_ops: u64,
    pub log_bytes: u64,
    pub blob_changes: u64,
    pub fk_checks: u64,
    pub result_bytes: u64,
}

/// Fixed buffers beside the arena: a key, a row, an index entry, a
/// pending part, a result row.
pub(crate) struct Scr {
    pub kbuf: BudgetVec<u8>,
    pub rbuf: BudgetVec<u8>,
    pub ekey: BudgetVec<u8>,
    pub evalue: BudgetVec<u8>,
    pub part: BudgetVec<u8>,
    pub out: BudgetVec<u8>,
    /// A text column's trigram set, sorted: sized by the widest text a
    /// trigram index of the schema reads.
    pub tset: BudgetVec<u8>,
    /// Posting blocks' numbers, [`SLOT`] a block: a search's lists and
    /// candidates, or a merge's old and rewritten block; none for
    /// a schema without a trigram index.
    pub blocks: BudgetVec<u32>,
}

/// A connection's per-statement state.
pub(crate) struct State {
    pub arena: BudgetVec<u8>,
    pub top: usize,
    pub regs: BudgetVec<Reg>,
    pub lets: BudgetVec<LetSlot>,
    pub loops: BudgetVec<LoopSlot>,
    /// The continuation a cut query resumes from.
    pub cont: BudgetVec<u8>,
    pub cont_len: usize,
    /// A query's positions, one per place (a lookup it can cut): the
    /// last key its walk read whole, at `KEY_MAX` a place, `None` until
    /// it reads one.
    pub pos: BudgetVec<u8>,
    pub pos_len: [Option<usize>; PLACES],
    /// Each position's mode: past a row read, or a probe's end.
    pub pos_mode: [u8; PLACES],
    /// The rows each place's walk yielded before its position's row.
    pub pos_rows: [u64; PLACES],
    /// The lookup each place's walk runs, and whether it is open.
    pub pos_src: [u32; PLACES],
    pub open_at: [bool; PLACES],
    /// The continuation given, a position a place (DESIGN.md §13,
    /// "Execution"), and whether each is spent: taken by its walk, or
    /// left behind by a walk above it.
    pub res: [resume::Resume; PLACES],
    pub res_used: [bool; PLACES],
    pub nres: usize,
    /// The `exists` decided under the rows open now, at their verdict
    /// places: the verdict and the place's lookup.
    pub verdict: [Option<(bool, u32)>; PLACES],
    /// The key continuations are tagged under, drawn per executor.
    pub cont_key: [u8; 32],
    /// A partial `count`'s rows counted on earlier pages.
    pub count_base: u64,
    /// The arena a statement may use: its plan's working memory.
    pub work_limit: usize,
    /// The foreign key queue's hash seed: a key drawn per connection,
    /// mixed with the group's clock each run.
    pub fk_key: u64,
    pub fk_seed: u64,
    pub fk: BudgetVec<FkCheck>,
    pub fk_n: usize,
    pub fk_bytes: BudgetVec<u8>,
    pub fk_used: usize,
    /// Open addressing over `fk`, for duplicates.
    pub fk_set: BudgetVec<u32>,
    pub spent: Spent,
    /// A query's: a scan stopped it, and the rows it yielded.
    pub partial: bool,
    pub rows: u64,
    /// Bounds a test lowers to see the executor's `Budget`.
    #[cfg(test)]
    pub squeeze: Option<td_db_plan::Bounds>,
    /// A query's storage reads, a test's to lower.
    #[cfg(test)]
    pub reads: Option<u64>,
    /// A page that made no progress answers as it is, for a test.
    #[cfg(test)]
    pub no_stall: bool,
    /// What the last call spent, visits first.
    #[cfg(test)]
    pub seen: (u64, Spent),
    /// The arena the last statement took at most.
    #[cfg(test)]
    pub peak: usize,
}

/// What one call runs with.
pub(crate) struct Ctx<'c> {
    pub args: &'c Args<'c>,
    pub uploads: &'c [Upload<'c>],
    pub caller: &'c str,
    pub call: u16,
    pub plan: Plan,
    pub query: bool,
    /// A query's continuation, parsed into `State::res`.
    pub resume: &'c [u8],
}

/// A connection's executor over one schema's plans.
pub struct Executor<'s> {
    pub(crate) s: &'s Schema<'s>,
    pub(crate) p: &'s Plans,
    pub(crate) c: &'s Catalog,
    pub(crate) meta: Meta<'s>,
    pub(crate) st: State,
    pub(crate) scr: Scr,
    /// A pending migration's executor: the version and digest of the
    /// active catalog the head must name, its own its pending digest.
    pub(crate) base: Option<(u64, [u8; 32])>,
    /// Table trees a pending migration's program does not write.
    pub(crate) frozen: BudgetVec<u32>,
}

/// Bytes of the widest text column's trigram set among the schema's
/// trigram indexes: four a trigram.
fn text_trigram_bytes(s: &Schema<'_>) -> usize {
    s.indexes()
        .iter()
        .filter(|ix| ix.kind == IndexKind::Trigram)
        .filter_map(|ix| s.columns().get(ix.indexed.column as usize))
        .map(|c| match c.ty {
            Type::Text(n) => 4 * usize::from(n).saturating_sub(2),
            _ => 0,
        })
        .max()
        .unwrap_or(0)
}

fn filled<T: Copy>(b: &Budget, n: usize, v: T) -> Result<BudgetVec<T>, ExecError> {
    BudgetVec::filled(b, n, v).map_err(|_| ALLOC)
}

impl<'s> Executor<'s> {
    /// Everything a connection runs statements with, allocated now from
    /// `budget`, over `s`, its plans `p` and `c`, the store's catalog
    /// bound to `s`. `key` tags its continuations: the server's, drawn
    /// once from the random source when it starts and shared by every
    /// connection, so a token outlives its connection but not the
    /// server process.
    pub fn new(
        s: &'s Schema<'s>,
        p: &'s Plans,
        c: &'s Catalog,
        key: &[u8; 32],
        budget: &Budget,
    ) -> Result<Self, ExecError> {
        if !c.bound_to(s) {
            return Err(ExecError::Invalid("the catalog is another schema's"));
        }
        let b = budget;
        let meta = Meta::new(s, c, b)?;
        let cont_key = *key;
        let lets = p.plans().iter().map(|x| x.lets.len as usize).max();
        let loops = p.plans().iter().map(|x| usize::from(x.loops)).max();
        let st = State {
            arena: filled(b, WORK_MAX as usize, 0)?,
            top: 0,
            regs: filled(b, NREGS, Reg::default())?,
            lets: filled(b, lets.unwrap_or(0), LetSlot::default())?,
            loops: filled(b, loops.unwrap_or(0), LoopSlot::default())?,
            cont: filled(b, CONTINUATION_MAX, 0)?,
            cont_len: 0,
            pos: filled(b, PLACES * KEY_MAX, 0)?,
            pos_len: [None; PLACES],
            pos_mode: [resume::PAST; PLACES],
            pos_rows: [0; PLACES],
            pos_src: [0; PLACES],
            open_at: [false; PLACES],
            res: [resume::Resume::default(); PLACES],
            res_used: [false; PLACES],
            verdict: [None; PLACES],
            cont_key,
            nres: 0,
            count_base: 0,
            work_limit: 0,
            fk_key: std::collections::hash_map::RandomState::new().hash_one(0x7464_6462_u64),
            fk_seed: 0,
            fk: filled(b, FK_CHECKS, FkCheck::default())?,
            fk_n: 0,
            fk_bytes: filled(b, FK_BYTES, 0)?,
            fk_used: 0,
            fk_set: filled(b, FK_CHECKS * 2, u32::MAX)?,
            spent: Spent::default(),
            partial: false,
            rows: 0,
            #[cfg(test)]
            squeeze: None,
            #[cfg(test)]
            reads: None,
            #[cfg(test)]
            no_stall: false,
            #[cfg(test)]
            seen: (0, Spent::default()),
            #[cfg(test)]
            peak: 0,
        };
        let scr = Scr {
            kbuf: filled(b, KEY_MAX, 0)?,
            rbuf: filled(b, ROW_MAX, 0)?,
            ekey: filled(b, KEY_MAX, 0)?,
            evalue: filled(b, KEY_MAX, 0)?,
            part: filled(b, TRIGRAM_PART as usize, 0)?,
            out: filled(b, FRAME_BODY as usize, 0)?,
            tset: filled(b, text_trigram_bytes(s), 0)?,
            blocks: {
                let any = s.indexes().iter().any(|ix| ix.kind == IndexKind::Trigram);
                filled(b, if any { SLOT * SLOTS } else { 0 }, 0)?
            },
        };
        Ok(Self {
            s,
            p,
            c,
            meta,
            st,
            scr,
            base: None,
            frozen: BudgetVec::new(b).map_err(|_| ALLOC)?,
        })
    }

    /// Run a query on `snap`, handing each result row to `sink`. Pass a
    /// partial run's [`Executor::continuation`] to resume it.
    pub fn query<S: Storage, C: Clock>(
        &mut self,
        snap: &Snapshot<'_, S, C>,
        caller: &str,
        call: &Call<'_>,
        continuation: Option<&[u8]>,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), ExecError>,
    ) -> Result<Done, ExecError> {
        let plan = *self
            .p
            .statement(call.statement)
            .ok_or(ExecError::Invalid("no such statement"))?;
        let Body::Query(sel) = plan.body else {
            return Err(ExecError::Invalid("a command runs in a transaction"));
        };
        // The page judges its snapshot's age once, here; each read after
        // checks its word (DESIGN.md §10).
        let r = snap.within().map_err(ExecError::Store)?;
        self.current_by(&r)?;
        self.check_args(call)?;
        // A continuation is this executor's for this call, or refused.
        let given = continuation.unwrap_or_default();
        let resume = if given.is_empty() {
            given
        } else {
            self.verified(call.statement, caller, &call.args, given)?
        };
        let cx = Ctx {
            args: &call.args,
            uploads: call.uploads,
            caller,
            call: 0,
            plan,
            query: true,
            resume,
        };
        #[cfg(test)]
        let pages = self.st.reads.unwrap_or(QUERY_READS);
        #[cfg(not(test))]
        let pages = QUERY_READS;
        let mut a = SnapAccess::new(r, pages);
        self.begin(&plan);
        self.resume(&cx, sel)?;
        let r = self.query_rows(&mut a, &cx, sel, sink);
        if !self.st.partial {
            self.st.cont_len = 0;
        }
        let work = a.visits;
        // A page of no rows that leaves the client where it was would
        // be this page again: a row needs more than a page's scan or
        // storage reads.
        #[cfg(test)]
        let detect = !self.st.no_stall;
        #[cfg(not(test))]
        let detect = true;
        if detect && r.is_ok() && self.st.partial && self.st.rows == 0 && self.stalled(cx.resume) {
            self.st.cont_len = 0;
            return Err(ExecError::Budget("a row needs more than one page"));
        }
        if r.is_ok() && self.st.partial {
            let payload = self.st.cont.get(..self.st.cont_len).ok_or(ALLOC)?;
            let tag = self.tag(call.statement, caller, &call.args, payload)?;
            let end = self.st.cont_len + resume::TAG;
            self.st
                .cont
                .get_mut(self.st.cont_len..end)
                .ok_or(ALLOC)?
                .copy_from_slice(&tag);
            self.st.cont_len = end;
        }
        match r {
            Ok(()) => Ok(Done {
                rows: self.st.rows,
                partial: self.st.partial,
                work,
            }),
            Err(Fail::Reads) => Err(ExecError::Invalid("storage reads outside a lookup")),
            Err(Fail::Invalid(m)) => Err(ExecError::Invalid(m)),
            Err(Fail::Sink(e)) => Err(e),
            Err(Fail::Stop(Stop::Error(e))) => Err(ExecError::Store(e)),
            Err(Fail::Stop(Stop::Abort(Abort::Constraint { code, .. }))) => {
                Err(ExecError::Constraint(code))
            }
            Err(Fail::Stop(Stop::Abort(_))) => Err(ExecError::Budget("a bound the plan derived")),
        }
    }

    /// Refuse a snapshot whose catalog is not this executor's: an
    /// activation committed since it was built.
    /// A missing catalog or head is `SchemaChanged`; any other error
    /// is the store's.
    pub(crate) fn current<S: Storage, C: Clock>(
        &self,
        snap: &Snapshot<'_, S, C>,
    ) -> Result<(), ExecError> {
        self.current_by(&snap.reader())
    }

    /// [`current`](Self::current) through `r`.
    fn current_by<S: Storage, C: Clock>(&self, r: &Reader<'_, '_, S, C>) -> Result<(), ExecError> {
        let Some(t) = r.tree(CATALOG).map_err(ExecError::Store)? else {
            return Err(ExecError::SchemaChanged);
        };
        match r
            .get(&t, HEAD_KEY, |v| self.head(v, None))
            .map_err(ExecError::Store)?
        {
            Some(HeadIs::Current) => Ok(()),
            _ => Err(ExecError::SchemaChanged),
        }
    }

    /// `current` of an executor of `cat` with no migration's base, for
    /// a caller holding none: a connection's `Hello`.
    pub(crate) fn catalog_current<S: Storage, C: Clock>(
        snap: &Snapshot<'_, S, C>,
        cat: &catalog::Catalog,
    ) -> Result<(), ExecError> {
        if snap.tree_info(CATALOG).map_err(ExecError::Store)?.is_none() {
            return Err(ExecError::SchemaChanged);
        }
        match snap
            .get(CATALOG, HEAD_KEY, |v| {
                head_is(v, cat.version(), cat.digest())
            })
            .map_err(ExecError::Store)?
        {
            Some(true) => Ok(()),
            _ => Err(ExecError::SchemaChanged),
        }
    }

    /// The same in the writer, first in every program the executor
    /// makes: an activation earlier in the group, or since the
    /// connection bound, aborts it `SchemaChanged`. One visit of the
    /// transaction's (DESIGN.md §18). A command's names the migration
    /// it maintains, `pending`: its digest, zeros for none, and the
    /// head's next tree its Begin left; another pending, begun or
    /// ended since, is `Busy` ([`BUSY_MIGRATION`]).
    pub(crate) fn current_in(
        &self,
        tx: &mut Tx<'_>,
        pending: Option<([u8; 32], Option<u32>)>,
    ) -> Result<(), Stop> {
        match tx.get(CATALOG, HEAD_KEY, |v| self.head(v, pending))? {
            Some(HeadIs::Current) => Ok(()),
            Some(HeadIs::Busy) => Err(Stop::Error(Error::Busy(BUSY_MIGRATION))),
            _ => Err(Stop::Abort(Abort::SchemaChanged)),
        }
    }

    /// What the stored head `v` says of this executor: its schema's
    /// version, or a pending migration's executor's base and its own
    /// digest pending; and the pending digest a command expects.
    fn head(&self, v: &[u8], expect: Option<([u8; 32], Option<u32>)>) -> HeadIs {
        let (pending, _) = catalog::head_pending(v).unwrap_or(([0xFF; 32], 0));
        let next_tree = catalog::head_next_tree(v);
        // A pending migration's executor is its own preparation's: one
        // of the same source begun again after a cancel took other
        // trees.
        let current = match &self.base {
            None => head_is(v, self.c.version(), self.c.digest()),
            Some((version, digest)) => {
                head_is(v, *version, digest)
                    && pending == *self.c.digest()
                    && next_tree == Some(self.c.next_tree())
            }
        };
        match expect {
            _ if !current => HeadIs::Changed,
            Some((e, _)) if e != pending => HeadIs::Busy,
            Some((_, Some(n))) if next_tree != Some(n) => HeadIs::Busy,
            _ => HeadIs::Current,
        }
    }

    /// Where the last query resumes; empty unless it was partial.
    pub fn continuation(&self) -> &[u8] {
        self.st.cont.get(..self.st.cont_len).unwrap_or_default()
    }

    /// A transaction's calls of commands as the program the writer
    /// runs; `caller` is the role, `caller()`'s value.
    pub fn command<'x>(&'x mut self, caller: &'x str, calls: &'x [Call<'x>]) -> Command<'x, 's> {
        Command {
            exec: RefCell::new(self),
            caller,
            calls,
            hook: RefCell::new(None),
        }
    }

    /// The same while a migration is pending: each row write goes
    /// through `hook`, its [`Builder`], which keeps the builds. A
    /// command without one while a migration is pending, or with one of
    /// a migration no longer pending, is `Busy` ([`BUSY_MIGRATION`]).
    pub fn command_building<'x>(
        &'x mut self,
        caller: &'x str,
        calls: &'x [Call<'x>],
        hook: &'x mut dyn Maintain,
    ) -> Command<'x, 's> {
        Command {
            exec: RefCell::new(self),
            caller,
            calls,
            hook: RefCell::new(Some(hook)),
        }
    }

    /// Fresh per-statement state.
    fn begin(&mut self, plan: &Plan) {
        self.st.top = 0;
        #[cfg(test)]
        {
            self.st.peak = 0;
        }
        #[cfg(test)]
        let plan = &Plan {
            bounds: self.st.squeeze.unwrap_or(plan.bounds),
            ..*plan
        };
        self.st.work_limit = usize::try_from(plan.bounds.work_bytes)
            .unwrap_or(usize::MAX)
            .min(self.st.arena.len());
        self.st.spent = Spent::default();
        self.st.partial = false;
        self.st.rows = 0;
        self.st.cont_len = 0;
        self.st.pos_len = [None; PLACES];
        self.st.open_at = [false; PLACES];
        self.st.res_used = [false; PLACES];
        self.st.verdict = [None; PLACES];
        self.st.nres = 0;
        self.st.count_base = 0;
        for r in self.st.regs.iter_mut() {
            r.loaded = false;
        }
    }

    /// Refuse arguments not decoded by the statement's parameters. Their
    /// values were checked against those types and bounds as they were
    /// decoded ([`Args::parse`]).
    fn check_args(&self, call: &Call<'_>) -> Result<(), ExecError> {
        let st = self
            .s
            .statements()
            .get(usize::from(call.statement))
            .ok_or(ExecError::Invalid("no such statement"))?;
        let params = self.s.params().get(st.params.range()).unwrap_or_default();
        let decoded = call.args.params();
        if decoded.len() != params.len() || decoded.iter().zip(params).any(|(a, b)| a.ty != b.ty) {
            return Err(ExecError::Invalid(
                "arguments of another statement's parameters",
            ));
        }
        Ok(())
    }

    /// The statement's bounds, or a test's lower ones.
    fn bounds(&self, cx: &Ctx<'_>) -> td_db_plan::Bounds {
        #[cfg(test)]
        if let Some(b) = self.st.squeeze {
            return b;
        }
        cx.plan.bounds
    }

    /// Hold what the statement spent to its plan's bounds: past one, a
    /// command aborts `Budget` and a query fails.
    pub(crate) fn spend(&self, cx: &Ctx<'_>, visits: u64) -> Result<(), Fail> {
        let b = self.bounds(cx);
        let s = &self.st.spent;
        let over = visits > b.visits
            || s.row_writes > b.row_writes
            || s.tree_ops > b.tree_ops
            || s.log_bytes > b.log_bytes
            || s.blob_changes > b.blob_changes
            || s.fk_checks > b.fk_checks
            || s.result_bytes > b.result_bytes;
        if over {
            return Err(budget(cx));
        }
        Ok(())
    }

    /// Carve `n` bytes from the arena.
    pub(crate) fn carve(&mut self, n: usize) -> Result<Buf, Fail> {
        let at = self.st.top;
        let end = at
            .checked_add(n)
            .filter(|&e| e <= self.st.work_limit)
            .ok_or(Fail::Invalid("working memory past the plan's"))?;
        self.st.top = end;
        #[cfg(test)]
        {
            self.st.peak = self.st.peak.max(end);
        }
        Ok(Buf { at, cap: n, len: 0 })
    }

    /// Values' memory, and the fixed buffers to encode into.
    pub(crate) fn mem_scr<'m>(
        &'m mut self,
        cx: &'m Ctx<'m>,
    ) -> (value::Mem<'m>, &'m mut Scr, &'m Meta<'s>) {
        (
            value::Mem {
                arena: &self.st.arena,
                literals: self.p.literals(),
                pool: self.c.pool(),
                caller: cx.caller,
                args: cx.args,
            },
            &mut self.scr,
            &self.meta,
        )
    }
}

/// `Budget`, naming the call.
pub(crate) fn budget(cx: &Ctx<'_>) -> Fail {
    Fail::Stop(Stop::Abort(Abort::Budget { call: cx.call }))
}

/// A declared constraint, or code 0 for an undeclared one.
pub(crate) fn constraint(cx: &Ctx<'_>, code: u16) -> Fail {
    Fail::Stop(Stop::Abort(Abort::Constraint {
        call: cx.call,
        code,
    }))
}

fn push<T>(v: &mut BudgetVec<T>, x: T) -> Result<(), ExecError> {
    v.try_push(x).map_err(|_| ALLOC)
}

fn room<T>(b: &Budget, n: usize) -> Result<BudgetVec<T>, ExecError> {
    td_alloc::BudgetVec::with_capacity(b, n).map_err(|_| ALLOC)
}

impl<'s> Meta<'s> {
    fn new(s: &Schema<'_>, c: &'s Catalog, b: &Budget) -> Result<Self, ExecError> {
        let ncols = s.columns().len();
        let nkeys = s.parts().len().saturating_mul(2);
        let mut m = Meta {
            tables: room(b, s.tables().len())?,
            indexes: room(b, s.indexes().len())?,
            keys: room(b, nkeys)?,
            pos: room(b, nkeys)?,
            fields: room(b, ncols)?,
            field_pos: room(b, ncols)?,
        };
        for (ti, t) in s.tables().iter().enumerate() {
            let key_start = m.keys.len();
            let mut in_key = [false; TABLE_COLUMNS];
            for p in t.primary.ids() {
                let part = s.parts().get(p as usize).ok_or(BAD)?;
                let c = s.columns().get(part.column as usize).ok_or(BAD)?;
                let off = part.column.checked_sub(t.columns.start).ok_or(BAD)? as usize;
                push(
                    &mut m.keys,
                    Column {
                        ty: c.ty,
                        nullable: c.nullable,
                        descending: part.desc,
                    },
                )?;
                push(&mut m.pos, u8::try_from(off).map_err(|_| BAD)?)?;
                *in_key.get_mut(off).ok_or(BAD)? = true;
            }
            let field_start = m.fields.len();
            for (off, col_id) in t.columns.ids().enumerate() {
                let col = s.columns().get(col_id as usize).ok_or(BAD)?;
                if in_key.get(off).copied().unwrap_or(false) {
                    continue;
                }
                let column = Column {
                    ty: col.ty,
                    nullable: col.nullable,
                    descending: false,
                };
                let since = *c.since().get(col_id as usize).ok_or(BAD)?;
                // An older row lacks it and reads its default, null for
                // a nullable column without one.
                let field = if since == 0 {
                    Field::new(column)
                } else {
                    Field::added(column, since, c.default_value(col_id).ok_or(BAD)?)
                };
                push(&mut m.fields, field)?;
                push(&mut m.field_pos, u8::try_from(off).map_err(|_| BAD)?)?;
            }
            push(
                &mut m.tables,
                TableMeta {
                    tree: *c.tables().get(ti).ok_or(BAD)?,
                    format: *c.formats().get(ti).ok_or(BAD)?,
                    write_format: *c.formats().get(ti).ok_or(BAD)?,
                    first: t.columns.start,
                    ncols: t.columns.len as usize,
                    key: (key_start, t.primary.len as usize),
                    fields: (field_start, m.fields.len() - field_start),
                },
            )?;
        }
        for (ii, ix) in s.indexes().iter().enumerate() {
            let table = s
                .tables()
                .iter()
                .position(|t| t.indexes.ids().any(|j| j as usize == ii))
                .ok_or(BAD)?;
            let t = s.tables().get(table).ok_or(BAD)?;
            let col = |p: u32| -> Result<(Column, u8), ExecError> {
                let part = s.parts().get(p as usize).ok_or(BAD)?;
                let c = s.columns().get(part.column as usize).ok_or(BAD)?;
                let off = part.column.checked_sub(t.columns.start).ok_or(BAD)?;
                Ok((
                    Column {
                        ty: c.ty,
                        nullable: c.nullable,
                        descending: part.desc,
                    },
                    u8::try_from(off).map_err(|_| BAD)?,
                ))
            };
            let parts = m.keys.len();
            for p in ix.parts.ids() {
                let (c, off) = col(p)?;
                push(&mut m.keys, c)?;
                push(&mut m.pos, off)?;
            }
            let suffix = m.keys.len();
            if ix.kind != IndexKind::Trigram {
                for p in t.primary.ids() {
                    let column = s.parts().get(p as usize).ok_or(BAD)?.column;
                    let present = ix.parts.ids().any(|q| {
                        s.parts()
                            .get(q as usize)
                            .is_some_and(|x| x.column == column)
                    });
                    if !present {
                        let (c, off) = col(p)?;
                        push(&mut m.keys, c)?;
                        push(&mut m.pos, off)?;
                    }
                }
            }
            push(
                &mut m.indexes,
                IndexMeta {
                    tree: *c.indexes().get(ii).ok_or(BAD)?,
                    table: u32::try_from(table).map_err(|_| BAD)?,
                    kind: ix.kind,
                    parts: (parts, ix.parts.len as usize),
                    suffix: (suffix, m.keys.len() - suffix),
                    indexed: ix.indexed.column.wrapping_sub(t.columns.start) as usize,
                },
            )?;
        }
        Ok(m)
    }

    pub fn table(&self, t: u32) -> Result<TableMeta, Fail> {
        self.tables
            .get(t as usize)
            .copied()
            .ok_or(Fail::Invalid("no such table"))
    }

    pub fn index(&self, i: u32) -> Result<IndexMeta, Fail> {
        self.indexes
            .get(i as usize)
            .copied()
            .ok_or(Fail::Invalid("no such index"))
    }

    pub fn cols(&self, r: (usize, usize)) -> &[Column] {
        self.keys
            .get(r.0..r.0.saturating_add(r.1))
            .unwrap_or_default()
    }

    pub fn offs(&self, r: (usize, usize)) -> &[u8] {
        self.pos
            .get(r.0..r.0.saturating_add(r.1))
            .unwrap_or_default()
    }

    pub fn fields_of(&self, t: &TableMeta) -> &[Field<'s>] {
        self.fields
            .get(t.fields.0..t.fields.0.saturating_add(t.fields.1))
            .unwrap_or_default()
    }

    pub fn field_offs(&self, t: &TableMeta) -> &[u8] {
        self.field_pos
            .get(t.fields.0..t.fields.0.saturating_add(t.fields.1))
            .unwrap_or_default()
    }
}

/// A transaction's calls of commands: the program the writer runs.
pub struct Command<'x, 's> {
    exec: RefCell<&'x mut Executor<'s>>,
    caller: &'x str,
    calls: &'x [Call<'x>],
    hook: RefCell<Option<&'x mut dyn Maintain>>,
}

impl Program for Command<'_, '_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let running = || Stop::Error(Error::Invalid("the executor is running"));
        let mut exec = self.exec.try_borrow_mut().map_err(|_| running())?;
        let mut hook = self.hook.try_borrow_mut().map_err(|_| running())?;
        let expect = match hook.as_ref() {
            Some(h) => {
                let (d, n) = h.pending();
                (*d, Some(n))
            }
            None => ([0; 32], None),
        };
        exec.current_in(tx, Some(expect))?;
        // A migration's commands are its program's, run by its builder
        // only (DESIGN.md §15).
        let program = self.calls.iter().any(|c| {
            exec.s
                .statements()
                .get(usize::from(c.statement))
                .is_some_and(|st| st.migration)
        });
        if program {
            return Err(Stop::Error(Error::Invalid(
                "a migration command runs only as its migration's program",
            )));
        }
        if let Some(h) = reborrow(&mut hook) {
            h.begin();
        }
        exec.run_calls(tx, self.caller, self.calls, reborrow(&mut hook))?;
        match reborrow(&mut hook) {
            Some(h) => h.end(tx),
            None => Ok(()),
        }
    }
}

/// The hook for one use, its object's lifetime the borrow's.
fn reborrow<'a>(h: &'a mut Option<&mut dyn Maintain>) -> Option<&'a mut dyn Maintain> {
    match h {
        Some(h) => Some(&mut **h),
        None => None,
    }
}

/// What a stored head says of an executor (`Executor::head`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeadIs {
    Current,
    /// Its schema's, another migration pending than the command keeps.
    Busy,
    Changed,
}

fn stop(f: Fail) -> Stop {
    match f {
        Fail::Stop(s) => s,
        Fail::Invalid(m) => Stop::Error(Error::Invalid(m)),
        Fail::Reads => Stop::Error(Error::Invalid("a storage read budget in a command")),
        Fail::Sink(_) => Stop::Error(Error::Invalid("a result sink in a command")),
    }
}

impl Executor<'_> {
    /// The calls, once the head is checked: each row write through
    /// `hook` while a migration is pending.
    pub(crate) fn run_calls(
        &mut self,
        tx: &mut Tx<'_>,
        caller: &str,
        calls: &[Call<'_>],
        mut hook: Option<&mut dyn Maintain>,
    ) -> Result<(), Stop> {
        // Nothing outlives a run: the queue starts empty every time.
        self.fk_reset(tx.now_ms());
        for (i, call) in calls.iter().enumerate() {
            let n = u16::try_from(i)
                .ok()
                .filter(|_| i < CALLS_MAX)
                .ok_or(Stop::Error(Error::Invalid("over 520 calls")))?;
            tx.set_call(n);
            self.check_args(call).map_err(|e| match e {
                ExecError::Invalid(m) => Stop::Error(Error::Invalid(m)),
                ExecError::Store(e) => Stop::Error(e),
                ExecError::Budget(_) | ExecError::Constraint(_) | ExecError::SchemaChanged => {
                    Stop::Error(Error::Invalid("call"))
                }
            })?;
            let plan = *self
                .p
                .statement(call.statement)
                .ok_or(Stop::Error(Error::Invalid("no such statement")))?;
            let Body::Command(run) = plan.body else {
                return Err(Stop::Error(Error::Invalid("a query is not a command")));
            };
            let cx = Ctx {
                args: &call.args,
                uploads: call.uploads,
                caller,
                call: n,
                plan,
                query: false,
                resume: &[],
            };
            let mut a = TxAccess {
                tx,
                visits: 0,
                hook: reborrow(&mut hook),
            };
            self.begin(&plan);
            self.block(&mut a, &cx, run).map_err(stop)?;
            self.spend(&cx, a.visits).map_err(stop)?;
            #[cfg(test)]
            {
                self.st.seen = (a.visits, self.st.spent);
            }
        }
        // Foreign keys once, against the transaction's last state.
        let mut a = TxAccess {
            tx,
            visits: 0,
            hook: None,
        };
        self.fk_checks(&mut a).map_err(stop)
    }

    /// Empty the foreign key queue; its slots' seed from the group's
    /// clock.
    pub(crate) fn fk_reset(&mut self, now_ms: u64) {
        self.st.fk_n = 0;
        self.st.fk_used = 0;
        self.st.fk_set.fill(u32::MAX);
        // Slots, not outcomes, depend on the seed: the same per group.
        self.st.fk_seed = (self.st.fk_key ^ now_ms).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}
