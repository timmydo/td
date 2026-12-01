//! The schema's syntax tree (DESIGN.md §13): flat arenas of `Copy`
//! nodes that refer to each other by `u32` index and to the source by
//! byte span. Validation resolves every name and types every expression
//! in place, so planning reads this tree and never the source text.

use core::ops::Range;

pub use td_db_types::{Type, BLOB_ID, BYTES_MAX, KEY_COLUMNS, KEY_MAX, ROW_MAX, TABLE_COLUMNS};

/// `caller()` is a role name, an identifier.
pub const CALLER_MAX: u16 = 64;

/// A span of source: an identifier, or a string or bytes literal with
/// its quotes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Name {
    pub at: u32,
    pub len: u32,
}

impl Name {
    pub fn range(self) -> Range<usize> {
        let start = self.at as usize;
        start..start.saturating_add(self.len as usize)
    }
}

/// A run of consecutive entries of one arena.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Run {
    pub start: u32,
    pub len: u32,
}

impl Run {
    pub fn range(self) -> Range<usize> {
        let start = self.start as usize;
        start..start.saturating_add(self.len as usize)
    }

    /// The arena indexes of the run.
    pub fn ids(self) -> Range<u32> {
        self.start..self.start.saturating_add(self.len)
    }
}

/// The static type of an expression or a parameter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ty {
    /// Not yet typed, or a `return` of a `let`'s rows.
    #[default]
    Unknown,
    Scalar {
        ty: Type,
        nullable: bool,
    },
    /// A parameter `[T; N]`: at most N non-null elements.
    Array {
        ty: Type,
        len: u16,
    },
    /// A parenthesized row of this many values, inside a comparison.
    Row(u8),
}

impl Ty {
    pub fn scalar(ty: Type, nullable: bool) -> Self {
        Ty::Scalar { ty, nullable }
    }
}

/// A column of a table.
#[derive(Clone, Copy, Debug)]
pub struct Column {
    pub name: Name,
    pub ty: Type,
    pub nullable: bool,
    /// A literal expression, the value an insert that omits the column
    /// stores and a row of an older format reads (DESIGN.md §15).
    pub default: Option<u32>,
}

/// A column named in a key or a column list.
#[derive(Clone, Copy, Debug)]
pub struct KeyPart {
    pub name: Name,
    /// The column's index in [`Schema::columns`](super::Schema::columns),
    /// once resolved.
    pub column: u32,
    pub desc: bool,
}

/// What an index is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    Plain,
    Unique,
    /// `trigram index name (scope; column)` (DESIGN.md §14): `parts` is
    /// the scope.
    Trigram,
}

#[derive(Clone, Copy, Debug)]
pub struct Index {
    pub name: Name,
    pub at: u32,
    pub kind: IndexKind,
    pub parts: Run,
    /// A partial index's `where` predicate.
    pub filter: Option<u32>,
    /// A trigram index's indexed column.
    pub indexed: KeyPart,
    /// The worst-case encoded key, with its primary key suffix where it
    /// carries one (DESIGN.md §9); for a trigram index, the scope's.
    pub key_max: u32,
    /// A unique index's worst-case value: the primary key columns its
    /// key lacks, key-encoded.
    pub value_max: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct ForeignKey {
    pub at: u32,
    /// The referencing columns, in [`Schema::parts`](super::Schema::parts).
    pub columns: Run,
    pub table_name: Name,
    pub table: u32,
    /// `on delete cascade(N)`; 0 for none.
    pub cascade: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Check {
    pub at: u32,
    pub expr: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Table {
    pub name: Name,
    pub at: u32,
    /// In [`Schema::columns`](super::Schema::columns).
    pub columns: Run,
    /// In [`Schema::parts`](super::Schema::parts).
    pub primary: Run,
    pub indexes: Run,
    pub foreign: Run,
    pub checks: Run,
    /// The source a `check` or partial index predicate resolves against.
    pub source: u32,
    /// The worst-case encoded primary key.
    pub key_max: u32,
    /// The worst-case row value: the columns outside the primary key.
    pub row_max: u32,
}

/// `abort NAME = N;`
#[derive(Clone, Copy, Debug)]
pub struct Abort {
    pub name: Name,
    pub code: u16,
}

#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub name: Name,
    pub ty: Ty,
}

#[derive(Clone, Copy, Debug)]
pub enum Body {
    /// A query's select.
    Query(u32),
    /// A command's steps, in [`Schema::steps`](super::Schema::steps): a
    /// block in pre-order (see [`Step::end`]).
    Command(Run),
}

#[derive(Clone, Copy, Debug)]
pub struct Statement {
    pub name: Name,
    pub at: u32,
    pub params: Run,
    /// The `for` role names and `notify` channel names, in
    /// [`Schema::names`](super::Schema::names).
    pub role_names: Run,
    pub notify_names: Run,
    /// `for` roles, by declaration index in
    /// [`Schema::roles`](super::Schema::roles).
    pub roles: u16,
    /// `notify` channels, by declaration index.
    pub notify: u64,
    pub body: Body,
    /// `for migration`: a command of a migration's program (DESIGN.md
    /// §15), parameterless, which no role may call.
    pub migration: bool,
    /// The end of its declaration in the source: past its closing
    /// brace.
    pub end: u32,
}

/// `order by key [desc]`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    None,
    Key,
    KeyDesc,
}

/// The clauses `select`, `update` and `delete` share. `limit` and `scan`
/// are 0 when absent.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bounds {
    pub filter: Option<u32>,
    pub order: Order,
    pub limit: u32,
    pub scan: u32,
}

/// [`Source::index`] when the access path is the primary key.
pub const PRIMARY_PATH: u32 = u32::MAX;

/// A table a statement reads or writes, under a name.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub table_name: Name,
    /// The alias, or the table's own name.
    pub alias: Name,
    pub table: u32,
    /// `using INDEX`: the access path planning holds to rule 1.
    pub path: Option<Name>,
    /// The path's index in [`Schema::indexes`](super::Schema::indexes),
    /// or [`PRIMARY_PATH`].
    pub index: u32,
    /// A join's `on` predicate.
    pub on: Option<u32>,
    /// A join's own `limit` and `scan`; 0 when absent.
    pub limit: u32,
    pub scan: u32,
}

/// A projection or `returning` item.
#[derive(Clone, Copy, Debug)]
pub struct Item {
    pub expr: u32,
    pub name: Option<Name>,
}

#[derive(Clone, Copy, Debug)]
pub struct Select {
    pub at: u32,
    /// `select count(*)`: one `u32`, and no items.
    pub count: bool,
    pub items: Run,
    /// The first is the `from` table, the rest joins.
    pub sources: Run,
    pub bounds: Bounds,
}

/// `column = value` in `set`, or an inserted value.
#[derive(Clone, Copy, Debug)]
pub struct Assign {
    pub name: Name,
    pub column: u32,
    pub value: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// A duplicate primary key aborts with `Constraint`.
    Abort,
    Ignore,
    /// `on conflict update set ..`, in [`Schema::assigns`](super::Schema::assigns).
    Update(Run),
}

/// What a `for` iterates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Over {
    /// An array parameter, by index in the statement's parameters.
    Param(u16),
    /// A `let`'s rows, by its step.
    Let(u32),
    Unresolved,
}

#[derive(Clone, Copy, Debug)]
pub enum StepKind {
    Require {
        one: bool,
        source: u32,
        filter: Option<u32>,
        scan: u32,
        code_name: Name,
        /// The abort, by declaration index.
        code: u16,
    },
    /// Its value is `select`, or else the DML step that follows it.
    Let { name: Name, select: Option<u32> },
    For {
        var: Name,
        ordinal: Option<Name>,
        over_name: Name,
        /// `$name` rather than a let.
        over_param: bool,
        over: Over,
    },
    Insert {
        /// The inserted table, the source `on conflict update` and
        /// `returning` read.
        source: u32,
        /// One per named column, in order.
        values: Run,
        conflict: Conflict,
        returning: Run,
    },
    Update {
        source: u32,
        set: Run,
        bounds: Bounds,
        returning: Run,
    },
    Delete {
        source: u32,
        bounds: Bounds,
        returning: Run,
    },
    Return {
        items: Run,
        /// `return NAME;` of a `let`: that let's rows.
        rows: bool,
    },
}

/// A command step. Steps are stored in pre-order: a `for` is followed by
/// its body and a `let` of a DML step by that step, and `end` is the
/// index past the last of them, so a block is walked by jumping to each
/// step's `end`.
#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub kind: StepKind,
    pub at: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
    Contains,
}

impl BinOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ExprKind {
    Int(u64),
    /// `-N`: the magnitude, at most 2^63.
    NegInt(u64),
    /// A `'..'` literal, quotes included; `''` is one quote.
    Str(Name),
    /// An `x'..'` literal.
    Bytes(Name),
    Bool(bool),
    Null,
    Param(Name),
    /// `name` or `qualifier.name`.
    Ref {
        qualifier: Option<Name>,
        name: Name,
    },
    Not(u32),
    Binary {
        op: BinOp,
        left: u32,
        right: u32,
    },
    IsNull {
        operand: u32,
        negated: bool,
    },
    /// `x [not] in (..)`, the list in [`Schema::lists`](super::Schema::lists).
    InList {
        operand: u32,
        list: Run,
        negated: bool,
    },
    /// `x [not] in $array`; `array` is a `Param` expression.
    InParam {
        operand: u32,
        array: u32,
        negated: bool,
    },
    Row(Run),
    Len(u32),
    Coalesce(Run),
    /// `case when c then v .. [else e] end`: `arms` holds c, v pairs.
    Case {
        arms: Run,
        otherwise: Option<u32>,
    },
    Now,
    Caller,
    Exists(u32),
}

/// What a name or parameter refers to, once validated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Res {
    #[default]
    None,
    Param(u16),
    /// A column of a source, both as arena indexes.
    Column {
        source: u32,
        column: u32,
    },
    /// An item of a `let`'s row, by the let's step.
    Let {
        step: u32,
        item: u16,
    },
    /// A `for`'s variable: the array element, or an item of the let row.
    Loop {
        step: u32,
        item: Option<u16>,
    },
    /// A `for`'s ordinal, a `u32` from 0.
    Ordinal {
        step: u32,
    },
    /// `return NAME;`: the let's rows.
    Rows {
        step: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub at: u32,
    /// The tree's height below and including this node, subselects
    /// included, which bounds every recursion over it.
    pub height: u8,
    pub ty: Ty,
    pub res: Res,
}
