//! A store's schema source (DESIGN.md §13): lexing, parsing into a
//! bounded tree, and static validation.
//!
//! [`Schema::parse`] takes the source as bytes, refuses it past
//! [`SOURCE_MAX`], counts its tokens, allocates every arena at once from
//! that count, then parses and validates without allocating. The result
//! names every statement by declaration index and carries the source's
//! SHA-256, the digest a client presents in `Hello`. Planning (access
//! paths, boundedness rules 1 to 7, derived bounds) reads the validated
//! tree; nothing here plans.

mod ast;
mod check;
mod lex;
mod parse;

pub use ast::*;

use std::fmt;
use td_primitives::sha::{Digest, Sha256};

/// The longest schema source.
pub const SOURCE_MAX: usize = 1 << 20;
/// The longest identifier, in bytes.
pub const IDENT_MAX: usize = 64;
/// The longest string or bytes literal, decoded.
pub const LITERAL_MAX: usize = 65_535;
/// Entries in each arena: expressions, steps, list entries and so on.
pub const NODES: usize = 65_536;
/// Expression height (subselects included) and syntactic nesting.
pub const HEIGHT_MAX: u8 = 64;
/// Operands of one flat `and`, `or` or `+ -` chain.
pub const CHAIN_MAX: usize = 64;
/// Trees a schema creates, of the 4,096 the engine holds (DESIGN.md
/// §18): a table, a plain or unique index one each, a trigram index
/// five (§14).
pub const TREES: usize = 4093;
/// Trees one trigram index creates: number to key and back, pending,
/// postings and counts.
pub const TRIGRAM_TREES: usize = 5;
pub const TABLES: usize = 256;
pub const COLUMNS: usize = TABLE_COLUMNS;
/// Plain, unique and trigram indexes together, per table.
pub const INDEXES: usize = 16;
pub const INDEX_COLUMNS: usize = 8;
pub const PRIMARY_COLUMNS: usize = 8;
pub const STATEMENTS: usize = 2048;
pub const ROLES: usize = 16;
pub const CHANNELS: usize = 64;
pub const ABORTS: usize = 256;
pub const PARAMS: usize = 32;
pub const ARRAY_MAX: usize = 1024;
pub const LIMIT_MAX: u64 = 4096;
pub const LET_ROWS: usize = 1024;
pub const SCAN_MAX: u64 = 65_536;
pub const CASCADE_MAX: u64 = 4096;
/// Lookups below the first table: joins and `exists` together.
pub const LOOKUP_DEPTH: usize = 4;
/// Names one command binds: lets, loop variables and ordinals.
pub const BINDINGS: usize = 64;
/// A trigram index's scope columns, encoded (DESIGN.md §14).
pub const TRIGRAM_SCOPE: usize = 128;
/// Values in a parenthesized row.
pub const ROW_VALUES: usize = KEY_COLUMNS;
/// Items in one projection, `returning` or `return`.
pub const ITEMS: usize = COLUMNS;

/// What kind of rule a source broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Not in the grammar.
    Syntax,
    /// Past a stated limit.
    Limit,
    /// A name declared twice, unknown or ambiguous.
    Name,
    /// A type error: no implicit conversion.
    Type,
    /// A key, index or row over its encoded bound, or a key rule.
    Key,
    /// Setup could not allocate the arenas.
    Alloc,
}

/// A refusal with its place in the source. `line` and `column` count
/// from 1; `column` counts characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub offset: u32,
    pub line: u32,
    pub column: u32,
    pub message: &'static str,
}

impl Error {
    pub(crate) fn new(kind: ErrorKind, offset: u32, message: &'static str) -> Self {
        Self {
            kind,
            offset,
            line: 0,
            column: 0,
            message,
        }
    }

    pub(crate) fn refused_allocation() -> Self {
        Self::new(ErrorKind::Alloc, 0, "allocation refused")
    }

    /// Fill in the line and column of `offset`.
    fn locate(mut self, src: &[u8]) -> Self {
        (self.line, self.column) = line_column(src, self.offset);
        self
    }
}

/// The line and column, from 1, of byte `offset` in `src`; the column
/// counts characters. Planning locates its refusals with it too.
pub fn line_column(src: &[u8], offset: u32) -> (u32, u32) {
    let end = (offset as usize).min(src.len());
    let before = src.get(..end).unwrap_or_default();
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let lines = before.iter().filter(|&&b| b == b'\n').count();
    let chars = before
        .get(line_start..)
        .unwrap_or_default()
        .iter()
        .filter(|&&b| b & 0xC0 != 0x80)
        .count();
    (
        u32::try_from(lines + 1).unwrap_or(u32::MAX),
        u32::try_from(chars + 1).unwrap_or(u32::MAX),
    )
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl std::error::Error for Error {}

/// Every node the tree holds, each arena allocated once at setup with
/// room for one entry per token (a node consumes at least one), capped
/// at its limit.
pub(crate) struct Arenas {
    roles: Vec<Name>,
    channels: Vec<Name>,
    aborts: Vec<Abort>,
    tables: Vec<Table>,
    columns: Vec<Column>,
    parts: Vec<KeyPart>,
    indexes: Vec<Index>,
    foreign: Vec<ForeignKey>,
    checks: Vec<Check>,
    statements: Vec<Statement>,
    params: Vec<Param>,
    names: Vec<Name>,
    steps: Vec<Step>,
    selects: Vec<Select>,
    sources: Vec<Source>,
    items: Vec<Item>,
    assigns: Vec<Assign>,
    exprs: Vec<Expr>,
    lists: Vec<u32>,
    /// Lists, items and sources nest (a subselect inside a list), so
    /// each is gathered on a stack and moved to its arena whole.
    pending_exprs: Vec<u32>,
    pending_items: Vec<Item>,
    pending_sources: Vec<Source>,
}

fn arena<T>(n: usize) -> Result<Vec<T>, Error> {
    td_alloc::with_capacity(n).map_err(|_| Error::refused_allocation())
}

impl Arenas {
    pub(crate) fn new(tokens: usize) -> Result<Self, Error> {
        let n = tokens.min(NODES);
        Ok(Self {
            roles: arena(n.min(ROLES))?,
            channels: arena(n.min(CHANNELS))?,
            aborts: arena(n.min(ABORTS))?,
            tables: arena(n.min(TABLES))?,
            columns: arena(n.min(TABLES * COLUMNS))?,
            parts: arena(n)?,
            indexes: arena(n.min(TABLES * INDEXES))?,
            foreign: arena(n)?,
            checks: arena(n)?,
            statements: arena(n.min(STATEMENTS))?,
            params: arena(n)?,
            names: arena(n)?,
            steps: arena(n)?,
            selects: arena(n)?,
            sources: arena(n)?,
            items: arena(n)?,
            assigns: arena(n)?,
            exprs: arena(n)?,
            lists: arena(n)?,
            pending_exprs: arena(n)?,
            pending_items: arena(n)?,
            pending_sources: arena(n)?,
        })
    }
}

/// Refuse a source that is too long, not UTF-8, or holds a control
/// character other than tab and line feed; count its
/// tokens, refusing a malformed one.
pub(crate) fn prepare(src: &[u8]) -> Result<usize, Error> {
    if src.len() > SOURCE_MAX {
        let at = u32::try_from(SOURCE_MAX).unwrap_or(u32::MAX);
        return Err(Error::new(
            ErrorKind::Limit,
            at,
            "a schema is at most 1 MiB",
        ));
    }
    if let Err(e) = std::str::from_utf8(src) {
        let at = u32::try_from(e.valid_up_to()).unwrap_or(u32::MAX);
        return Err(Error::new(ErrorKind::Syntax, at, "not UTF-8"));
    }
    if let Some(i) = src
        .iter()
        .position(|&b| (b < 0x20 && !matches!(b, b'\t' | b'\n')) || b == 0x7F)
    {
        let at = u32::try_from(i).unwrap_or(u32::MAX);
        return Err(Error::new(ErrorKind::Syntax, at, "a control character"));
    }
    let mut lex = lex::Lexer::new(src);
    let mut tokens = 0usize;
    loop {
        tokens += 1;
        if lex.next()?.tok == lex::Tok::Eof {
            return Ok(tokens);
        }
    }
}

/// Parse and validate into arenas already allocated; allocates nothing.
/// Returns the header and the work done, which on failure is the work
/// done up to it.
pub(crate) fn parse_into(src: &[u8], a: &mut Arenas) -> (Result<parse::Header, Error>, u64) {
    let mut work = 0;
    let header = {
        let mut p = match parse::Parser::new(src, a) {
            Ok(p) => p,
            Err(e) => return (Err(e), work),
        };
        let header = p.schema();
        work += p.work;
        match header {
            Ok(h) => h,
            Err(e) => return (Err(e), work),
        }
    };
    let mut c = check::Checker::new(src, a);
    let r = c.check();
    work += c.work;
    (r.map(|()| header), work)
}

/// SHA-256 of the source bytes: the digest a client presents in `Hello`
/// and the schema ledger records (DESIGN.md §15).
pub fn digest(source: &[u8]) -> [u8; 32] {
    Sha256::digest(source)
}

/// A parsed and validated schema, borrowing its source.
pub struct Schema<'s> {
    src: &'s [u8],
    digest: [u8; 32],
    store: Name,
    version: u64,
    work: u64,
    a: Arenas,
}

fn find(src: &[u8], names: impl Iterator<Item = Name>, name: &str) -> Option<usize> {
    names
        .enumerate()
        .find(|(_, n)| src.get(n.range()) == Some(name.as_bytes()))
        .map(|(i, _)| i)
}

impl<'s> Schema<'s> {
    pub fn parse(source: &'s [u8]) -> Result<Self, Error> {
        Self::parse_counting(source).0
    }

    /// [`Schema::parse`], and the work done whether or not it succeeded.
    fn parse_counting(source: &'s [u8]) -> (Result<Self, Error>, u64) {
        let tokens = match prepare(source) {
            Ok(n) => n,
            Err(e) => return (Err(e.locate(source)), 0),
        };
        let work = tokens as u64;
        let mut a = match Arenas::new(tokens) {
            Ok(a) => a,
            Err(e) => return (Err(e.locate(source)), work),
        };
        let (header, more) = parse_into(source, &mut a);
        let work = work + more;
        match header {
            Ok(h) => (
                Ok(Self {
                    src: source,
                    digest: digest(source),
                    store: h.store,
                    version: h.version,
                    work,
                    a,
                }),
                work,
            ),
            Err(e) => (Err(e.locate(source)), work),
        }
    }

    pub fn source(&self) -> &'s [u8] {
        self.src
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// The text a name spans.
    pub fn text(&self, name: Name) -> &'s str {
        self.src
            .get(name.range())
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or_default()
    }

    pub fn store(&self) -> &'s str {
        self.text(self.store)
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Tokens, nodes and name comparisons the parse took; linear in the
    /// source with factors the limits bound.
    pub fn work(&self) -> u64 {
        self.work
    }

    /// A statement's declaration index, what a call names.
    pub fn statement(&self, name: &str) -> Option<u16> {
        let i = find(self.src, self.a.statements.iter().map(|s| s.name), name)?;
        u16::try_from(i).ok()
    }

    /// A role's declaration index.
    pub fn role(&self, name: &str) -> Option<u8> {
        u8::try_from(find(self.src, self.a.roles.iter().copied(), name)?).ok()
    }

    /// A channel's declaration index.
    pub fn channel(&self, name: &str) -> Option<u8> {
        u8::try_from(find(self.src, self.a.channels.iter().copied(), name)?).ok()
    }

    pub fn table(&self, name: &str) -> Option<u32> {
        u32::try_from(find(self.src, self.a.tables.iter().map(|t| t.name), name)?).ok()
    }

    /// A string literal's value, `''` as one quote, into `out`; its
    /// length, or `None` if `out` is short or `literal` is not one.
    pub fn string_value(&self, literal: Name, out: &mut [u8]) -> Option<usize> {
        lex::decode_string(self.src.get(literal.range())?, out)
    }

    /// An `x'..'` literal's bytes into `out`, as for
    /// [`Schema::string_value`].
    pub fn bytes_value(&self, literal: Name, out: &mut [u8]) -> Option<usize> {
        let text = self.src.get(literal.range())?;
        let hex = text.get(2..text.len().checked_sub(1)?)?;
        let digit = |c: u8| (c as char).to_digit(16).and_then(|d| u8::try_from(d).ok());
        let mut n = 0;
        for pair in hex.chunks(2) {
            let (&hi, &lo) = (pair.first()?, pair.get(1)?);
            *out.get_mut(n)? = digit(hi)? << 4 | digit(lo)?;
            n += 1;
        }
        Some(n)
    }

    pub fn roles(&self) -> &[Name] {
        &self.a.roles
    }
    pub fn channels(&self) -> &[Name] {
        &self.a.channels
    }
    pub fn aborts(&self) -> &[Abort] {
        &self.a.aborts
    }
    pub fn tables(&self) -> &[Table] {
        &self.a.tables
    }
    pub fn columns(&self) -> &[Column] {
        &self.a.columns
    }
    pub fn parts(&self) -> &[KeyPart] {
        &self.a.parts
    }
    pub fn indexes(&self) -> &[Index] {
        &self.a.indexes
    }
    pub fn foreign_keys(&self) -> &[ForeignKey] {
        &self.a.foreign
    }
    pub fn checks(&self) -> &[Check] {
        &self.a.checks
    }
    pub fn statements(&self) -> &[Statement] {
        &self.a.statements
    }
    pub fn params(&self) -> &[Param] {
        &self.a.params
    }
    pub fn names(&self) -> &[Name] {
        &self.a.names
    }
    pub fn steps(&self) -> &[Step] {
        &self.a.steps
    }
    pub fn selects(&self) -> &[Select] {
        &self.a.selects
    }
    pub fn sources(&self) -> &[Source] {
        &self.a.sources
    }
    pub fn items(&self) -> &[Item] {
        &self.a.items
    }
    pub fn assigns(&self) -> &[Assign] {
        &self.a.assigns
    }
    pub fn exprs(&self) -> &[Expr] {
        &self.a.exprs
    }
    pub fn lists(&self) -> &[u32] {
        &self.a.lists
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
