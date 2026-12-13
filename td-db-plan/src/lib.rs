#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
//! td-db-plan: the planner (`td-db/DESIGN.md` §13, "Boundedness rules"
//! and "Plans"). It reads a validated [`Schema`], holds every statement
//! to rules 1 to 7, derives its worst-case bounds, and compiles it into
//! a small fixed program over cursors that td-db-server's executor runs
//! as it stands. It is `no_std` (`td-std/DESIGN.md`): pure computation
//! over the tree, with its storage from the caller.
//!
//! [`Plans::allocate`] sizes every arena from counts the validated
//! tree gives and takes them from the caller's [`Budget`];
//! [`Plans::plan`] then fills them and allocates nothing.
//! Plans refer to the schema's own nodes by index (tables, columns,
//! indexes, foreign keys, sources, selects, items, assignments, steps)
//! and add what planning decides: lookups with their key ranges and
//! residual filters, compiled expression programs, write plans with
//! their index, check, foreign key and cascade duties, and the bounds.

mod command;
mod explain;
mod expr;
mod path;
mod table;

use core::fmt;
use td_alloc::{Budget, BudgetVec};
use td_db_client::schema::{self, BinOp, ExprKind, Run, Schema, Type, LOOKUP_DEPTH};
use td_db_types::KEY_MAX;

pub use td_db_client::schema::PRIMARY_PATH;

/// Lookup registers: one per lookup along a nesting chain (at most 5,
/// DESIGN.md §13 "Validation"), then [`ROW_REGISTER`].
pub const REGISTERS: usize = LOOKUP_DEPTH + 2;
/// The register a `check` or partial index predicate reads: the row
/// image the executor is testing.
pub const ROW_REGISTER: u8 = (LOOKUP_DEPTH + 1) as u8;
/// Values one expression program holds at once.
pub const STACK_MAX: u16 = 128;
/// Section 18's limits a statement's bounds are held to.
pub const VISITS_MAX: u64 = 65_536;
/// A command's statement's visits: its transaction's less the catalog
/// head's get every program the executor makes reads first (DESIGN.md
/// §15).
pub const COMMAND_VISITS_MAX: u64 = VISITS_MAX - 1;
pub const ROW_WRITES_MAX: u64 = 4_096;
pub const TREE_OPS_MAX: u64 = 32_768;
pub const LOG_MAX: u64 = 4 << 20;
/// What a migration command's transaction keeps of the engine's bounds
/// beside its statement (DESIGN.md §15): the catalog head and the
/// pending record read, two visits, and the head put back with the
/// program's count, one tree operation and at most 256 bytes of log.
pub const MIGRATION_VISITS: u64 = 2;
pub const MIGRATION_OPS: u64 = 1;
pub const MIGRATION_LOG: u64 = 256;
pub const BLOB_CHANGES_MAX: u64 = 1_024;
/// Storage reads a query may take before it is cut.
pub const QUERY_READS: u64 = 4_096;
/// Lookups of a query that can be cut, each a place in its
/// continuation (DESIGN.md §16).
pub const PLACES: usize = 8;
/// [`Lookup::place`] of a lookup that is one full unique key.
pub const NO_PLACE: u8 = u8::MAX;
/// A command's result is its transaction's receipt result, the wire's
/// `Committed` result.
pub const RESULT_MAX: u64 = td_db_client::wire::RESULT_MAX as u64;
/// A query streams its rows in frames: each row fits one frame's body,
/// the 256 KiB after the length less the kind, flags and zero bytes.
pub const FRAME_BODY: u64 = td_db_client::wire::BODY_MAX as u64;
/// A statement's working memory, at its peak: let rows, probe keys,
/// register row images, key buffers and the expression stack. It is
/// the execution arena (DESIGN.md §10), which the executor allocates.
pub const WORK_MAX: u64 = 256 << 10;
/// Probes one lookup makes: its `in` lists and arrays multiplied.
pub const PROBES_MAX: u64 = 1_024;
/// A value on an expression's stack: every value is a number or
/// borrows the bytes of a row, a parameter or the literal pool.
pub const VALUE_BYTES: u64 = 32;
/// Levels of `on delete cascade` below a deleted row.
pub const CASCADE_DEPTH: u8 = 4;
/// What all plans of a schema may occupy (DESIGN.md §10, "Plans and
/// catalog").
pub const PLAN_BYTES: usize = 4 << 20;

/// A trigram index's tree operations for one row (DESIGN.md §14): a
/// row put takes the index's counter, maps the number both ways and
/// writes at most 69 pending parts; a delete unmaps, deletes the parts
/// and, if it found any, counts one pending row fewer. A delete reads
/// the number (a get), its first part left (a cursor's first row, or
/// its end), and if it found one its last (a reverse cursor's first
/// row), a merge's progress (a get) and, in a slice whose lists are
/// under way, the part its next list starts in (a get); then the
/// counter (a get). It deletes the parts between by key, unread, so
/// its visits and storage reads do not grow with the row's parts.
pub const TRIGRAM_PARTS: u64 = 69;
pub const TRIGRAM_PUT_OPS: u64 = 3 + TRIGRAM_PARTS;
pub const TRIGRAM_DELETE_OPS: u64 = 3 + TRIGRAM_PARTS;
pub const TRIGRAM_DELETE_VISITS: u64 = 6;
/// The counter's value: the next number, the rows pending, the
/// numbers postings hold and those counted stale, each a big-endian
/// `u32`.
pub const TRIGRAM_COUNTER: u64 = 16;
/// Pending rows of a trigram index: above the first a merge is due;
/// at the second an insert aborts `Busy` (DESIGN.md §14).
pub const TRIGRAM_MERGE_ABOVE: u32 = 256;
pub const TRIGRAM_PENDING_CAP: u32 = 1_024;
/// Gets a search makes before its scan: a count for each distinct
/// trigram of its term, and the overflow list's.
pub const TRIGRAM_RANK_EXTRA: u64 = 1;
/// A search ranks at most this many of its term's distinct trigrams,
/// spread over them, so a long term's counts stay within a query's
/// storage reads.
pub const TRIGRAM_RANK_MAX: u64 = 64;
/// The most bytes a `contains` term of type `ty` holds: text, bytes of
/// at most N, or for a blob exactly N (DESIGN.md §14). The planner
/// bounds a search's reads and memory by it and the executor carves the
/// term's trigrams by it, so all three read it here.
pub fn trigram_term_max(ty: schema::Ty) -> u64 {
    match ty {
        schema::Ty::Scalar {
            ty: Type::Text(n) | Type::VarBytes(n) | Type::Bytes(n),
            ..
        } => u64::from(n),
        _ => 0,
    }
}
/// A trigram, packed: three bytes in a `u32`.
pub const TRIGRAM_BYTES: u64 = 4;
/// A search's scope, at most 128 bytes encoded, and a document number.
pub const TRIGRAM_SCOPE: u64 = 128 + 4;
/// A pending part: a key under 160 bytes and at most 3,840 bytes of
/// trigrams; and its log bytes.
pub const TRIGRAM_PART: u64 = 160 + 3_840;
pub const TRIGRAM_PART_LOG: u64 = PUT_LOG + TRIGRAM_PART;
/// A log put's fixed bytes beside its key and value, and a delete's.
pub const PUT_LOG: u64 = 11;
pub const DELETE_LOG: u64 = 7;

/// No program, select or slot.
pub const NONE: u32 = u32::MAX;

/// What kind of rule a statement broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Rule 3: a lookup that is not a full unique key needs `limit`.
    Unbounded,
    /// Rule 4: predicates beyond the access path need `scan`.
    Residual,
    /// Rule 2: the order is the access path's.
    Order,
    /// Rule 6: `contains` and its trigram index.
    Contains,
    /// Rule 1: a partial index is a path only under its predicate.
    Partial,
    /// An update changing a column of the index it reads by.
    Path,
    /// A derived bound over a section 18 limit.
    Bounds,
    /// A cascade that cycles or nests too deep.
    Cascade,
    /// A let over its rows, or used as a value without being one row.
    Let,
    /// Past a planner limit: stack, plan size.
    Limit,
    /// Setup could not take the arenas from the budget or allocator.
    Alloc,
    /// The tree was not one validation produced.
    Tree,
}

/// A refusal with its place in the source, as the schema's errors
/// carry it: `line` and `column` count from 1, `column` in characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    /// The statement being planned, by declaration index.
    pub statement: Option<u16>,
    pub offset: u32,
    pub line: u32,
    pub column: u32,
    pub message: &'static str,
}

impl Error {
    fn new(kind: ErrorKind, statement: Option<u16>, offset: u32, message: &'static str) -> Self {
        Self {
            kind,
            statement,
            offset,
            line: 1,
            column: 1,
            message,
        }
    }

    fn refused_allocation() -> Self {
        Self::new(ErrorKind::Alloc, None, 0, "allocation refused")
    }

    fn locate(mut self, src: &[u8]) -> Self {
        (self.line, self.column) = schema::line_column(src, self.offset);
        self
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl core::error::Error for Error {}

/// Worst-case work of one execution: of a statement, a step or a
/// lookup. Arithmetic saturates; a saturated bound is over every limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bounds {
    /// Visits by cursors and point lookups (`DESIGN.md` §12): a row
    /// one, an index entry and its row two, a cursor's end one, as §13
    /// rule 4 counts a walk; passes over a statement's own deletes,
    /// write conflict probes and foreign key checks included.
    pub visits: u64,
    /// Table rows put or deleted.
    pub row_writes: u64,
    /// Puts and deletes in any tree: rows, index entries, trigram
    /// mappings and pending parts. A receipt is the transaction's.
    pub tree_ops: u64,
    /// Log payload of those operations. Blob link records are the
    /// engine's to admit against log room at run time.
    pub log_bytes: u64,
    /// Blob references gained and lost.
    pub blob_changes: u64,
    /// Foreign key checks queued for the transaction's end, each up to
    /// two visits (the parent's get, then the child row's get or the
    /// child path's first step), counted in `visits` too.
    pub fk_checks: u64,
    pub result_rows: u64,
    pub result_bytes: u64,
    /// Working memory: a statement's peak, which the planner tracks as
    /// it walks the plan; a delete's, what its cascades read below it.
    /// Alternatives and steps do not add it.
    pub work_bytes: u64,
}

impl Bounds {
    pub fn plus(self, o: Self) -> Self {
        Self {
            visits: self.visits.saturating_add(o.visits),
            row_writes: self.row_writes.saturating_add(o.row_writes),
            tree_ops: self.tree_ops.saturating_add(o.tree_ops),
            log_bytes: self.log_bytes.saturating_add(o.log_bytes),
            blob_changes: self.blob_changes.saturating_add(o.blob_changes),
            fk_checks: self.fk_checks.saturating_add(o.fk_checks),
            result_rows: self.result_rows.saturating_add(o.result_rows),
            result_bytes: self.result_bytes.saturating_add(o.result_bytes),
            work_bytes: self.work_bytes.max(o.work_bytes),
        }
    }

    /// `n` executions. Working memory is reused, not multiplied.
    pub fn times(self, n: u64) -> Self {
        Self {
            visits: self.visits.saturating_mul(n),
            row_writes: self.row_writes.saturating_mul(n),
            tree_ops: self.tree_ops.saturating_mul(n),
            log_bytes: self.log_bytes.saturating_mul(n),
            blob_changes: self.blob_changes.saturating_mul(n),
            fk_checks: self.fk_checks.saturating_mul(n),
            result_rows: self.result_rows.saturating_mul(n),
            result_bytes: self.result_bytes.saturating_mul(n),
            work_bytes: self.work_bytes,
        }
    }

    /// The larger of two alternatives, field by field.
    pub fn max(self, o: Self) -> Self {
        Self {
            visits: self.visits.max(o.visits),
            row_writes: self.row_writes.max(o.row_writes),
            tree_ops: self.tree_ops.max(o.tree_ops),
            log_bytes: self.log_bytes.max(o.log_bytes),
            blob_changes: self.blob_changes.max(o.blob_changes),
            fk_checks: self.fk_checks.max(o.fk_checks),
            result_rows: self.result_rows.max(o.result_rows),
            result_bytes: self.result_bytes.max(o.result_bytes),
            work_bytes: self.work_bytes.max(o.work_bytes),
        }
    }

    fn visits(n: u64) -> Self {
        Self {
            visits: n,
            ..Self::default()
        }
    }
}

/// One instruction of an expression program, run on a value stack.
/// Logic is SQL's three-valued logic and arithmetic is checked, as in
/// DESIGN.md §13; `case` and `coalesce` jump, so a branch not taken is
/// never evaluated. Jump targets are offsets within the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    /// A scalar parameter, by index in the statement's parameters.
    Param(u16),
    /// A column of the row in a register, by schema column index.
    Column {
        reg: u8,
        column: u32,
    },
    /// An item of a let's one row.
    Let {
        slot: u16,
        item: u16,
    },
    /// An item of the current row of a `for` over a let.
    LoopRow {
        slot: u16,
        item: u16,
    },
    /// The current element of a `for` over an array.
    LoopElement {
        slot: u16,
    },
    /// A `for`'s ordinal, a `u32` from 0.
    Ordinal {
        slot: u16,
    },
    Int {
        ty: Type,
        value: u64,
    },
    /// `-N`: the magnitude, at most 2^63, of an `i64` or `time`.
    NegInt {
        ty: Type,
        magnitude: u64,
    },
    Bool(bool),
    Null(Type),
    /// A text or bytes literal, decoded, in [`Plans::literals`].
    Literal {
        ty: Type,
        at: u32,
        len: u32,
    },
    Now,
    Caller,
    Not,
    And,
    Or,
    /// Pops the right operand, then the left.
    Compare(BinOp),
    /// Pops `n` right values, then `n` left, and compares the rows.
    RowCompare {
        op: BinOp,
        n: u8,
    },
    Add(Type),
    Sub(Type),
    IsNull {
        negated: bool,
    },
    /// Pops `n` list values, then the operand.
    InList {
        n: u16,
        negated: bool,
    },
    /// Pops the operand and tests it against an array parameter.
    InArray {
        param: u16,
        negated: bool,
    },
    Len,
    ArrayLen(u16),
    /// Pops a condition; jumps unless it is true.
    JumpUnlessTrue(u32),
    /// `and`: jumps, keeping the value, if it is false; `false and x`
    /// is false whatever `x` is, so `x` is not evaluated.
    JumpIfFalse(u32),
    /// `or`: jumps, keeping the value, if it is true.
    JumpIfTrue(u32),
    Jump(u32),
    /// Jumps, keeping the value, if it is not null; else pops it.
    JumpIfNotNull(u32),
    /// Runs a planned select as a lookup with limit 1: true if it
    /// yields a row.
    Exists(u32),
}

/// A compiled expression: its instructions, the most values it holds
/// at once, and the visits its `exists` lookups take per evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Program {
    /// The schema expression it compiles, for `explain` and errors.
    pub expr: u32,
    /// In [`Plans::instrs`].
    pub code: Run,
    pub stack: u16,
    pub visits: u64,
}

/// What a lookup's cursor walks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Path {
    #[default]
    Primary,
    /// A plain or unique index, by schema index.
    Index(u32),
    /// `contains` through a trigram index: candidates in the scope its
    /// fixed parts give, for the term the program computes.
    Trigram { index: u32, term: u32 },
}

/// What fixes a key column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyValue {
    /// One value, a program.
    One(u32),
    /// `in (..)`: programs in [`Plans::conds`]; one probe each.
    List(Run),
    /// `in $array`: one probe an element.
    Array(u16),
}

/// A key column and its value, in [`Plans::keys`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPart {
    pub column: u32,
    pub desc: bool,
    pub value: KeyValue,
    /// The conjunct that fixed it.
    pub expr: u32,
}

/// How a range bound meets its key. Bounds are on encoded keys: a
/// descending column's lower value bound is the encoded upper one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoundKind {
    /// The fixed prefix's edge.
    #[default]
    Open,
    /// The prefix's edge past the next column's nulls, which a
    /// comparison never matches: on the lower side, just past them for
    /// an ascending column (nulls sort first); on the upper side, just
    /// before them for a descending one (nulls sort last).
    NotNull,
    /// At `parts` (lower: from it; upper: through every key it
    /// prefixes).
    Inclusive,
    /// Past `parts` (lower: after every key it prefixes; upper: before
    /// it).
    Exclusive,
}

/// One side of a lookup's range over the columns after its fixed
/// prefix. A value that is null at run time makes the lookup empty, as
/// a comparison with null is never true.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyBound {
    pub kind: BoundKind,
    /// In [`Plans::keys`], each with a [`KeyValue::One`].
    pub parts: Run,
    /// The conjunct it came from, or [`NONE`].
    pub expr: u32,
}

/// The plan of one source: a cursor on its path, opened per execution
/// over the fixed prefix (probes sorted and deduplicated by encoded key)
/// and range, filtered by its residuals, stopped by its bounds. An
/// equality whose value is null at run time matches nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lookup {
    pub planned: bool,
    pub table: u32,
    pub reg: u8,
    pub path: Path,
    /// `order by key desc`: the cursor runs in reverse, probes too.
    pub reverse: bool,
    /// The fixed prefix, in [`Plans::keys`], in path order.
    pub fixed: Run,
    pub lo: KeyBound,
    pub hi: KeyBound,
    /// Conditions every row must meet, programs in [`Plans::conds`].
    pub residual: Run,
    /// A partial index's predicate, held by the `where`, or [`NONE`].
    pub partial: u32,
    /// Rows yielded per execution (`limit`), and visits a walk spends
    /// (`scan`: a row one, two through an index, a cursor's end one).
    pub limit: u32,
    pub scan: u32,
    /// A full unique key: at most one row.
    pub unique: bool,
    /// Probes the fixed prefix makes: list and array lengths
    /// multiplied.
    pub probes: u64,
    pub rows: u64,
    pub visits: u64,
    /// In a query, a lookup that walks (not one full unique key) can be
    /// cut: its place in the continuation, or [`NO_PLACE`].
    pub place: u8,
    /// The places of the lookups that run under each of its rows: its
    /// residual's `exists`, then its select's later sources and items,
    /// those planned from its start to its select's end.
    pub under: (u8, u8),
}

/// How a select yields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// Rows, each lookup to its limit.
    #[default]
    Rows,
    /// `exists` and `require`: stop at the first row.
    First,
}

/// A select: its sources' lookups as nested loops, the outer first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectPlan {
    pub planned: bool,
    pub mode: Mode,
    /// The schema select's sources; each source's [`Lookup`] is at the
    /// same index in [`Plans::lookups`].
    pub sources: Run,
    /// Conditions on no source of this select, tested once before its
    /// lookups, programs in [`Plans::conds`].
    pub guard: Run,
    pub count: bool,
    /// The schema select's items; each item's program is at the same
    /// index in [`Plans::items`].
    pub items: Run,
    /// The worst-case result row, by section 9's row widths.
    pub width: u64,
    /// Per execution: rows yielded, visits, probe keys.
    pub bounds: Bounds,
}

/// What a `for` iterates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    Array(u16),
    /// A let's rows, by let slot.
    Let(u16),
}

/// What a write does on a primary key conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnConflict {
    Abort,
    Ignore,
    /// Assignments in the schema's run; programs in [`Plans::assigns`].
    Update(Run),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WriteKind {
    #[default]
    Insert,
    Update,
    Delete,
}

/// An insert, update or delete. Per row written it maintains every
/// index (a partial one by its predicate, old row and new), tests the
/// table's checks, queues foreign key checks for the transaction's end,
/// links and unlinks blobs, and for a delete cascades or queues the
/// child check of each foreign key referencing the table; its table's
/// [`TablePlan`] lists them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WritePlan {
    pub kind: WriteKind,
    pub table: u32,
    /// The source: its row register, and for update and delete its
    /// [`Lookup`].
    pub source: u32,
    pub reg: u8,
    /// Insert values or update `set`, the schema's assignments; each
    /// program is at the same index in [`Plans::assigns`].
    pub assigns: Run,
    pub conflict: OnConflict,
    /// Items, programs in [`Plans::items`]; they read the row written.
    pub returning: Run,
    /// The let its returned rows fill.
    pub into: Option<u16>,
    /// Guards of an update or delete's `where`, as a select's.
    pub guard: Run,
    /// Columns `set` assigns (update, or on conflict update), a bit per
    /// column of the table's run.
    pub changed: u64,
    /// Indexes the update maintains: those whose columns or predicate
    /// read a changed column, a bit per index of the table's run.
    pub indexes: u16,
    /// Rows written per execution.
    pub rows: u64,
    /// The write's bounds per execution, its lookup included.
    pub bounds: Bounds,
}

/// A command step's plan, at its step's index in [`Plans::nodes`]:
/// nodes run in the schema's pre-order, jumping to `end` past a body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeKind {
    #[default]
    None,
    /// The lookup at the source's index; aborts with the declared code
    /// unless it found a row (`one`) or found none.
    Require {
        one: bool,
        source: u32,
        guard: Run,
        code: u16,
    },
    /// A select into a let slot.
    LetSelect { slot: u16, select: u32 },
    /// A write whose returned rows fill the slot follows.
    LetWrite { slot: u16 },
    For {
        slot: u16,
        over: Over,
        iterations: u64,
    },
    /// In [`Plans::writes`].
    Write(u32),
    /// One row of programs in [`Plans::items`].
    Return { items: Run },
    /// A let's rows.
    ReturnRows { slot: u16 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Node {
    pub kind: NodeKind,
    pub at: u32,
    pub end: u32,
    /// Per execution of the step, a `for`'s iterations multiplied.
    pub bounds: Bounds,
}

/// A let's rows: how many, how wide.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LetPlan {
    pub step: u32,
    pub rows: u64,
    pub width: u64,
}

/// A plain, unique or trigram index's duties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IndexPlan {
    /// A partial index's predicate over [`ROW_REGISTER`], or [`NONE`].
    pub filter: u32,
    /// Columns its entry or predicate reads, a bit per column of the
    /// table's run.
    pub depends: u64,
    /// One entry put (or deleted): tree operations and log bytes.
    pub put: Bounds,
    pub delete: Bounds,
}

/// A foreign key's duties.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForeignPlan {
    /// The referencing table and the path a parent delete reads its
    /// rows by: [`PRIMARY_PATH`] or the first index the columns lead.
    pub child: u32,
    pub child_path: u32,
    /// The referencing columns, a bit per column of the child's run.
    pub columns: u64,
    pub parent: u32,
    /// `on delete cascade(N)`, or 0: then a parent delete checks.
    pub cascade: u32,
}

/// A table's duties on every write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TablePlan {
    /// `check` programs over [`ROW_REGISTER`], in [`Plans::conds`].
    pub checks: Run,
    /// Foreign keys referencing this table, ids in [`Plans::refs`].
    pub referenced: Run,
    /// One row inserted, with every index entry, uniqueness probe and
    /// parent check.
    pub insert: Bounds,
    /// One row deleted, cascades included; planned when a statement
    /// deletes from the table or cascades into it.
    pub delete: Bounds,
    pub delete_state: u8,
    pub cascade_depth: u8,
    /// Blob columns, a bit per column of the table's run.
    pub blobs: u64,
}

/// What a statement is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Body {
    /// A query's select.
    Query(u32),
    /// A command's nodes: its steps' run.
    Command(Run),
}

/// One statement's plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub body: Body,
    /// Its lets, in [`Plans::lets`]: slot `i` is entry `start + i`.
    pub lets: Run,
    pub loops: u16,
    /// Lookup registers used, [`ROW_REGISTER`] aside.
    pub registers: u8,
    /// The statement's worst case per call.
    pub bounds: Bounds,
}

/// A conjunct of a `where` or `on` during planning.
#[derive(Clone, Copy, Debug, Default)]
struct Conj {
    expr: u32,
    /// The register of the lookup it filters, or [`GUARD`].
    reg: u8,
    used: bool,
}

/// [`Conj::reg`] of a conjunct on no source of its select.
const GUARD: u8 = u8::MAX;

/// Every plan of a schema, in arenas sized once from it and charged to
/// the budget they were allocated from until they drop.
#[derive(Debug)]
pub struct Plans {
    plans: BudgetVec<Plan>,
    programs: BudgetVec<Program>,
    instrs: BudgetVec<Instr>,
    conds: BudgetVec<u32>,
    keys: BudgetVec<KeyPart>,
    literals: BudgetVec<u8>,
    lookups: BudgetVec<Lookup>,
    selects: BudgetVec<SelectPlan>,
    items: BudgetVec<u32>,
    assigns: BudgetVec<u32>,
    nodes: BudgetVec<Node>,
    writes: BudgetVec<WritePlan>,
    lets: BudgetVec<LetPlan>,
    tables: BudgetVec<TablePlan>,
    indexes: BudgetVec<IndexPlan>,
    foreign: BudgetVec<ForeignPlan>,
    refs: BudgetVec<u32>,
    /// What planning needs only while it runs; [`Plans::new`] returns
    /// it to the budget once the plans are made.
    scratch: Option<Scratch>,
}

/// The planner's scratch, from the plans' budget.
#[derive(Debug)]
struct Scratch {
    /// Conjuncts being planned, and each step's let or loop slot.
    conj: BudgetVec<Conj>,
    slots: BudgetVec<u16>,
    /// The deletes a command makes in each tree, a table's at its index
    /// and an index's after the tables', for its second pass
    /// (DESIGN.md §12: a cursor passes them).
    deletes: BudgetVec<u64>,
}

/// What a schema's plan arenas are sized by beside its node counts.
struct Counts {
    exprs: usize,
    literal_bytes: usize,
    writes: usize,
    lets: usize,
}

impl Counts {
    fn of(s: &Schema<'_>) -> Self {
        let mut literal_bytes = 0usize;
        for e in s.exprs() {
            if let ExprKind::Str(span) | ExprKind::Bytes(span) = e.kind {
                literal_bytes = literal_bytes.saturating_add(span.len as usize);
            }
        }
        let (mut writes, mut lets) = (0usize, 0usize);
        for step in s.steps() {
            match step.kind {
                schema::StepKind::Insert { .. }
                | schema::StepKind::Update { .. }
                | schema::StepKind::Delete { .. } => writes += 1,
                schema::StepKind::Let { .. } => lets += 1,
                _ => {}
            }
        }
        Self {
            exprs: s.exprs().len() + 1,
            literal_bytes,
            writes,
            lets,
        }
    }
}

fn arena<T>(budget: &Budget, n: usize) -> Result<BudgetVec<T>, Error> {
    td_alloc::BudgetVec::with_capacity(budget, n).map_err(|_| Error::refused_allocation())
}

fn filled<T: Copy>(budget: &Budget, n: usize, value: T) -> Result<BudgetVec<T>, Error> {
    td_alloc::BudgetVec::filled(budget, n, value).map_err(|_| Error::refused_allocation())
}

/// Push within the capacity setup gave; never grows.
fn put<T>(v: &mut BudgetVec<T>, value: T) -> Result<u32, Error> {
    let full = Error::new(ErrorKind::Limit, None, 0, "a plan arena is full");
    if v.len() >= v.capacity() {
        return Err(full);
    }
    let id = u32::try_from(v.len()).map_err(|_| Error::refused_allocation())?;
    v.push_within_capacity(value).map_err(|_| full)?;
    Ok(id)
}

/// Store into a per-node arena at an index validation gave.
fn set<T>(v: &mut [T], i: u32, value: T) -> Result<(), Error> {
    let slot = v.get_mut(i as usize).ok_or(Error::new(
        ErrorKind::Tree,
        None,
        0,
        "a tree validation did not produce",
    ))?;
    *slot = value;
    Ok(())
}

/// Reset a per-node arena in place.
fn reset<T: Copy + Default>(v: &mut [T]) {
    for x in v {
        *x = T::default();
    }
}

impl Plans {
    /// Allocate every arena from the validated tree's counts: one plan
    /// per statement, one lookup per source, one select plan per
    /// select, one program slot per item and assignment, one node per
    /// step; programs, conditions and key parts at most one per
    /// expression, instructions at most three; the literal pool the
    /// literals' source bytes. The arenas, [`Plans::size`] bytes, are
    /// taken from `budget`.
    pub fn allocate(s: &Schema<'_>, budget: &Budget) -> Result<Self, Error> {
        // Refuse a schema whose plans would pass the limit before
        // reserving any of them.
        if Self::size(s) > PLAN_BYTES {
            let at = s.statements().last().map_or(0, |st| st.at);
            return Err(Error::new(
                ErrorKind::Limit,
                None,
                at,
                "a schema's plans take at most 4 MiB",
            ));
        }
        let Counts {
            exprs,
            literal_bytes,
            writes,
            lets,
        } = Counts::of(s);
        let b = budget;
        Ok(Self {
            plans: arena(b, s.statements().len())?,
            programs: arena(b, exprs)?,
            instrs: arena(b, exprs.saturating_mul(3))?,
            conds: arena(b, exprs)?,
            keys: arena(b, exprs)?,
            literals: arena(b, literal_bytes)?,
            lookups: filled(b, s.sources().len(), Lookup::default())?,
            selects: filled(b, s.selects().len(), SelectPlan::default())?,
            items: filled(b, s.items().len(), NONE)?,
            assigns: filled(b, s.assigns().len(), NONE)?,
            nodes: filled(b, s.steps().len(), Node::default())?,
            writes: arena(b, writes)?,
            lets: arena(b, lets)?,
            tables: filled(b, s.tables().len(), TablePlan::default())?,
            indexes: filled(b, s.indexes().len(), IndexPlan::default())?,
            foreign: filled(b, s.foreign_keys().len(), ForeignPlan::default())?,
            refs: arena(b, s.foreign_keys().len())?,
            scratch: Some(Scratch {
                conj: arena(b, exprs)?,
                slots: filled(b, s.steps().len(), 0)?,
                deletes: filled(b, s.tables().len() + s.indexes().len(), 0)?,
            }),
        })
    }

    /// The bytes [`Plans::allocate`] reserves for `s`, from its counts:
    /// what planning holds at its peak, the scratch included.
    pub fn size(s: &Schema<'_>) -> usize {
        fn size<T>(n: usize) -> usize {
            n.saturating_mul(core::mem::size_of::<T>())
        }
        let Counts {
            exprs,
            literal_bytes,
            writes,
            lets,
        } = Counts::of(s);
        [
            size::<Plan>(s.statements().len()),
            size::<Program>(exprs),
            size::<Instr>(exprs.saturating_mul(3)),
            size::<u32>(exprs),
            size::<KeyPart>(exprs),
            literal_bytes,
            size::<Lookup>(s.sources().len()),
            size::<SelectPlan>(s.selects().len()),
            size::<u32>(s.items().len()),
            size::<u32>(s.assigns().len()),
            size::<Node>(s.steps().len()),
            size::<WritePlan>(writes),
            size::<LetPlan>(lets),
            size::<TablePlan>(s.tables().len()),
            size::<IndexPlan>(s.indexes().len()),
            size::<ForeignPlan>(s.foreign_keys().len()),
            size::<u32>(s.foreign_keys().len()),
            size::<Conj>(exprs),
            size::<u16>(s.steps().len()),
            size::<u64>(s.tables().len() + s.indexes().len()),
        ]
        .iter()
        .fold(0usize, |a, &x| a.saturating_add(x))
    }

    /// Bytes the arenas hold, and the scratch while it is held.
    pub fn bytes(&self) -> usize {
        fn b<T>(v: &BudgetVec<T>) -> usize {
            v.capacity().saturating_mul(core::mem::size_of::<T>())
        }
        [
            b(&self.plans),
            b(&self.programs),
            b(&self.instrs),
            b(&self.conds),
            b(&self.keys),
            b(&self.literals),
            b(&self.lookups),
            b(&self.selects),
            b(&self.items),
            b(&self.assigns),
            b(&self.nodes),
            b(&self.writes),
            b(&self.lets),
            b(&self.tables),
            b(&self.indexes),
            b(&self.foreign),
            b(&self.refs),
            self.scratch.as_ref().map_or(0, |x| b(&x.conj)),
            self.scratch.as_ref().map_or(0, |x| b(&x.slots)),
            self.scratch.as_ref().map_or(0, |x| b(&x.deletes)),
        ]
        .iter()
        .fold(0usize, |a, &x| a.saturating_add(x))
    }

    /// Plan every statement of `s`, the schema the arenas were sized
    /// from; allocates nothing. Stops at the first refusal. Plans from
    /// [`Plans::new`] have released their scratch and refuse it.
    pub fn plan(&mut self, s: &Schema<'_>) -> Result<(), Error> {
        let Some(mut x) = self.scratch.take() else {
            return Err(Error::new(
                ErrorKind::Limit,
                None,
                0,
                "the planner's scratch is released",
            ));
        };
        self.clear(&mut x);
        let r = Planner::new(s, self, &mut x).all();
        self.scratch = Some(x);
        r.map_err(|e| e.locate(s.source()))
    }

    /// [`Plans::allocate`] then [`Plans::plan`], then the scratch
    /// returned to the budget: the plans keep only their arenas.
    pub fn new(s: &Schema<'_>, budget: &Budget) -> Result<Self, Error> {
        let mut p = Self::allocate(s, budget).map_err(|e| e.locate(s.source()))?;
        p.plan(s)?;
        p.scratch = None;
        Ok(p)
    }

    fn clear(&mut self, x: &mut Scratch) {
        self.plans.clear();
        self.programs.clear();
        self.instrs.clear();
        self.conds.clear();
        self.keys.clear();
        self.literals.clear();
        self.writes.clear();
        self.lets.clear();
        self.refs.clear();
        x.conj.clear();
        reset(&mut self.lookups);
        reset(&mut self.selects);
        reset(&mut self.nodes);
        reset(&mut self.tables);
        reset(&mut self.indexes);
        reset(&mut self.foreign);
        reset(&mut x.slots);
        reset(&mut x.deletes);
        for i in self.items.iter_mut().chain(self.assigns.iter_mut()) {
            *i = NONE;
        }
    }

    /// A statement's plan, by declaration index.
    pub fn statement(&self, i: u16) -> Option<&Plan> {
        self.plans.get(usize::from(i))
    }
    pub fn plans(&self) -> &[Plan] {
        &self.plans
    }
    pub fn programs(&self) -> &[Program] {
        &self.programs
    }
    pub fn instrs(&self) -> &[Instr] {
        &self.instrs
    }
    /// Program ids: residuals, guards, checks and `in (..)` probes.
    pub fn conds(&self) -> &[u32] {
        &self.conds
    }
    pub fn keys(&self) -> &[KeyPart] {
        &self.keys
    }
    pub fn literals(&self) -> &[u8] {
        &self.literals
    }
    /// One per schema source.
    pub fn lookups(&self) -> &[Lookup] {
        &self.lookups
    }
    /// One per schema select.
    pub fn selects(&self) -> &[SelectPlan] {
        &self.selects
    }
    /// One program per schema item, or [`NONE`].
    pub fn items(&self) -> &[u32] {
        &self.items
    }
    /// One program per schema assignment, or [`NONE`].
    pub fn assigns(&self) -> &[u32] {
        &self.assigns
    }
    /// One per schema step.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    pub fn writes(&self) -> &[WritePlan] {
        &self.writes
    }
    pub fn lets(&self) -> &[LetPlan] {
        &self.lets
    }
    /// One per schema table.
    pub fn tables(&self) -> &[TablePlan] {
        &self.tables
    }
    /// One per schema index.
    pub fn indexes(&self) -> &[IndexPlan] {
        &self.indexes
    }
    /// One per schema foreign key.
    pub fn foreign_keys(&self) -> &[ForeignPlan] {
        &self.foreign
    }
    /// Foreign key ids, the runs [`TablePlan::referenced`] names.
    pub fn refs(&self) -> &[u32] {
        &self.refs
    }
}

/// The planning walk's state over one schema and its arenas.
struct Planner<'a, 's> {
    s: &'a Schema<'s>,
    p: &'a mut Plans,
    x: &'a mut Scratch,
    /// Sources bound to lookup registers, a register per position.
    regs: [u32; LOOKUP_DEPTH + 1],
    nregs: usize,
    /// The source a row predicate reads, bound to [`ROW_REGISTER`].
    row_source: u32,
    statement: Option<u16>,
    params: Run,
    /// The current statement's lets and loops so far.
    let_base: u32,
    nlets: u16,
    nloops: u16,
    registers: u8,
    /// Working memory held now, and the statement's peak: lets held
    /// for the rest of the statement, then what the bound registers
    /// hold (row images, key buffers, probe keys). `marks[i]` is what
    /// was held before register `i` was bound.
    live: u64,
    peak: u64,
    marks: [u64; LOOKUP_DEPTH + 1],
    /// The `for` iterations around the step being planned.
    mult: u64,
    /// A command's second pass, which knows its deletes.
    second: bool,
    /// A query's places so far.
    places: u16,
    /// The most overflow pages a row of a table the statement looks up
    /// spans (DESIGN.md §8).
    spill: u64,
}

impl<'a, 's> Planner<'a, 's> {
    fn new(s: &'a Schema<'s>, p: &'a mut Plans, x: &'a mut Scratch) -> Self {
        Self {
            s,
            p,
            x,
            regs: [NONE; LOOKUP_DEPTH + 1],
            nregs: 0,
            row_source: NONE,
            statement: None,
            params: Run::default(),
            let_base: 0,
            nlets: 0,
            nloops: 0,
            registers: 0,
            live: 0,
            peak: 0,
            marks: [0; LOOKUP_DEPTH + 1],
            mult: 1,
            second: false,
            places: 0,
            spill: 0,
        }
    }

    /// Hold `bytes` more until the registers bound now are released.
    fn hold(&mut self, bytes: u64, at: u32) -> Result<(), Error> {
        self.live = self.live.saturating_add(bytes);
        self.raise(0, at)
    }

    /// Note a peak of `extra` bytes over what is held, refusing a
    /// statement whose working memory passes the execution arena.
    fn raise(&mut self, extra: u64, at: u32) -> Result<(), Error> {
        self.peak = self.peak.max(self.live.saturating_add(extra));
        if self.peak > WORK_MAX {
            return Err(self.err(ErrorKind::Bounds, at, "over 256 KiB of working memory"));
        }
        Ok(())
    }

    /// A row of `table`: its key and value.
    fn image(&self, table: u32) -> u64 {
        self.s
            .tables()
            .get(table as usize)
            .map_or((KEY_MAX + td_db_types::ROW_MAX) as u64, |t| {
                u64::from(t.key_max).saturating_add(u64::from(t.row_max))
            })
    }

    /// The largest index entry a write of `table` encodes, one at a
    /// time: a key and its value, or a trigram index's pending part.
    fn entry(&self, table: u32) -> u64 {
        let Some(t) = self.s.tables().get(table as usize) else {
            return 0;
        };
        let mut most = 0u64;
        for i in t.indexes.ids() {
            if let Some(ix) = self.s.indexes().get(i as usize) {
                let bytes = match ix.kind {
                    // A text column's trigrams are extracted beside the
                    // part being written; a blob's come with its upload.
                    schema::IndexKind::Trigram => {
                        let text =
                            self.s
                                .columns()
                                .get(ix.indexed.column as usize)
                                .map_or(0, |c| match c.ty {
                                    Type::Text(n) => u64::from(n),
                                    _ => 0,
                                });
                        TRIGRAM_PART.saturating_add(text.saturating_mul(TRIGRAM_BYTES))
                    }
                    _ => u64::from(ix.key_max).saturating_add(u64::from(ix.value_max)),
                };
                most = most.max(bytes);
            }
        }
        most
    }

    /// A register over `table` read by `index`: its row's key and
    /// value, a scratch to decode the key, the cursor's two bounds; and
    /// on an index, the entry's key and value and a scratch to decode
    /// the entry (the executor's layout, `exec::Layout`).
    fn row_image(&self, table: u32, index: u32) -> u64 {
        let tk = self
            .s
            .tables()
            .get(table as usize)
            .map_or(KEY_MAX as u64, |t| u64::from(t.key_max));
        let base = self.image(table).saturating_add(tk);
        match self.s.indexes().get(index as usize) {
            Some(ix) if index != PRIMARY_PATH => {
                let ik = u64::from(ix.key_max);
                base.saturating_add(ik.saturating_mul(4))
                    .saturating_add(u64::from(ix.value_max))
            }
            _ => base.saturating_add(tk.saturating_mul(2)),
        }
    }

    /// The deletes slot of a table read by `index`.
    fn tree_slot(&self, table: u32, index: u32) -> usize {
        if index == PRIMARY_PATH {
            table as usize
        } else {
            self.s.tables().len().saturating_add(index as usize)
        }
    }

    /// Deletes the statement makes in tree `slot`: known in the second
    /// pass of a command, none in the first.
    fn own_deletes(&self, slot: usize) -> u64 {
        if self.second {
            self.x.deletes.get(slot).copied().unwrap_or(0)
        } else {
            0
        }
    }

    /// Note `n` deletes in tree `slot` in the first pass, times the
    /// `for` loops around them.
    fn note_deletes(&mut self, slot: usize, n: u64) {
        if !self.second {
            let n = n.saturating_mul(self.mult);
            if let Some(d) = self.x.deletes.get_mut(slot) {
                *d = d.saturating_add(n);
            }
        }
    }

    fn err(&self, kind: ErrorKind, at: u32, message: &'static str) -> Error {
        Error::new(kind, self.statement, at, message)
    }

    fn bad(&self, at: u32) -> Error {
        self.err(ErrorKind::Tree, at, "a tree validation did not produce")
    }

    fn all(&mut self) -> Result<(), Error> {
        self.tables()?;
        for i in 0..self.s.statements().len() {
            let i = u16::try_from(i).map_err(|_| self.bad(0))?;
            self.statement = Some(i);
            let plan = self.statement_plan(i)?;
            put(&mut self.p.plans, plan)?;
        }
        self.statement = None;
        Ok(())
    }

    /// Bind `n` sources from `start` to the next registers.
    fn push_regs(&mut self, sources: Run, at: u32) -> Result<u8, Error> {
        let base = self.nregs;
        for id in sources.ids() {
            let slot = self.regs.get_mut(self.nregs).ok_or(Error::new(
                ErrorKind::Tree,
                self.statement,
                at,
                "lookups nest at most 4 deep",
            ))?;
            *slot = id;
            if let Some(m) = self.marks.get_mut(self.nregs) {
                *m = self.live;
            }
            self.nregs += 1;
            let src = self.s.sources().get(id as usize).ok_or(self.bad(at))?;
            let image = self.row_image(src.table, src.index);
            self.hold(image, at)?;
        }
        self.registers = self.registers.max(self.nregs as u8);
        u8::try_from(base).map_err(|_| self.bad(at))
    }

    fn pop_regs(&mut self, to: u8) {
        let to = usize::from(to);
        if to < self.nregs {
            if let Some(&m) = self.marks.get(to) {
                self.live = m;
            }
            self.nregs = to;
        }
    }

    /// The register a source's row is in.
    fn reg_of(&self, source: u32) -> Option<u8> {
        if source == self.row_source {
            return Some(ROW_REGISTER);
        }
        self.regs
            .iter()
            .take(self.nregs)
            .position(|&s| s == source)
            .and_then(|i| u8::try_from(i).ok())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
