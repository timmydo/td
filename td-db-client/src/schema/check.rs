//! Static validation (DESIGN.md §13): names unique and resolved, types
//! checked with no implicit conversion, keys and rows within their
//! encoded bounds. It writes each resolution and type into the tree.
//! Access paths and derived bounds are planning's, which reads the
//! validated tree.
//!
//! Recursion follows expression height and block nesting, both held to
//! [`HEIGHT_MAX`] by the parser; scopes live in fixed arrays.

use super::ast::*;
use super::{
    Arenas, Error, ErrorKind, BINDINGS, COLUMNS, HEIGHT_MAX, LET_ROWS, LITERAL_MAX, LOOKUP_DEPTH,
    TREES, TRIGRAM_SCOPE, TRIGRAM_TREES,
};

/// No `contains` may be typed: [`Checker::contains_ok`] names none.
const NO_EXPR: u32 = u32::MAX;

const LEVELS: usize = LOOKUP_DEPTH + 1;

#[derive(Clone, Copy, Default)]
struct Level {
    sources: Run,
    /// Sources visible so far: a join's `on` sees those before it.
    visible: u32,
}

#[derive(Clone, Copy)]
enum Bound {
    Let(u32),
    Loop(u32),
    Ordinal(u32),
}

#[derive(Clone, Copy)]
struct Binding {
    name: Name,
    bound: Bound,
}

/// What a let's rows hold.
#[derive(Clone, Copy)]
enum Shape {
    Count,
    Items(Run),
}

pub(crate) struct Checker<'s, 'a> {
    src: &'s [u8],
    a: &'a mut Arenas,
    /// Nodes visited and names compared: the validation's work.
    pub(crate) work: u64,
    levels: [Level; LEVELS],
    nlevels: usize,
    binds: [Binding; BINDINGS],
    nbinds: usize,
    params: Run,
    /// In a statement: parameters, `now()`, `caller()`, `exists` and
    /// command names. Not in a `check` or a partial index predicate,
    /// which see the row alone.
    statement: bool,
    /// The one `contains` being typed as a top-level conjunct of a
    /// select's `where`, or [`NO_EXPR`].
    contains_ok: u32,
    /// The expression about to be typed may be the `null` literal: it is
    /// a value for a nullable column or of a `case` or `coalesce`.
    null_ok: bool,
}

fn bad(at: u32) -> Error {
    Error::new(ErrorKind::Syntax, at, "malformed tree")
}

fn type_err(at: u32, message: &'static str) -> Error {
    Error::new(ErrorKind::Type, at, message)
}

fn name_err(at: u32, message: &'static str) -> Error {
    Error::new(ErrorKind::Name, at, message)
}

fn key_err(at: u32, message: &'static str) -> Error {
    Error::new(ErrorKind::Key, at, message)
}

/// Whether two types compare: one integer type, bool, blob, fixed bytes
/// of one length, or variable bytes or text of any bounds.
fn same_kind(a: Type, b: Type) -> bool {
    match (a, b) {
        (Type::VarBytes(_), Type::VarBytes(_)) | (Type::Text(_), Type::Text(_)) => true,
        _ => a == b,
    }
}

/// The type holding values of both, for `case` and `coalesce`.
fn join(a: Type, b: Type) -> Option<Type> {
    match (a, b) {
        (Type::VarBytes(x), Type::VarBytes(y)) => Some(Type::VarBytes(x.max(y))),
        (Type::Text(x), Type::Text(y)) => Some(Type::Text(x.max(y))),
        _ => (a == b).then_some(a),
    }
}

/// The integer types `+`, `-` and integer literals apply to.
fn is_integer(ty: Type) -> bool {
    matches!(
        ty,
        Type::U8 | Type::U16 | Type::U32 | Type::U64 | Type::I64 | Type::Time
    )
}

fn scalar(ty: Ty) -> Option<(Type, bool)> {
    match ty {
        Ty::Scalar { ty, nullable } => Some((ty, nullable)),
        _ => None,
    }
}

/// A string literal's decoded length: `''` is one byte.
pub(crate) fn string_len(literal: &[u8]) -> usize {
    let inner = literal
        .get(1..literal.len().saturating_sub(1))
        .unwrap_or_default();
    let quotes = inner.iter().filter(|&&b| b == b'\'').count();
    inner.len() - quotes / 2
}

impl<'s, 'a> Checker<'s, 'a> {
    pub(crate) fn new(src: &'s [u8], a: &'a mut Arenas) -> Self {
        Self {
            src,
            a,
            work: 0,
            levels: [Level::default(); LEVELS],
            nlevels: 0,
            binds: [Binding {
                name: Name::default(),
                bound: Bound::Let(0),
            }; BINDINGS],
            nbinds: 0,
            params: Run::default(),
            statement: false,
            contains_ok: NO_EXPR,
            null_ok: false,
        }
    }

    fn text(&self, name: Name) -> &'s [u8] {
        self.src.get(name.range()).unwrap_or_default()
    }

    fn eq(&mut self, a: Name, b: Name) -> bool {
        self.work += 1;
        self.text(a) == self.text(b)
    }

    fn expr_node(&self, id: u32) -> Result<Expr, Error> {
        self.a.exprs.get(id as usize).copied().ok_or(bad(0))
    }

    fn list(&self, i: u32) -> Result<u32, Error> {
        self.a.lists.get(i as usize).copied().ok_or(bad(0))
    }

    fn column(&self, id: u32) -> Result<Column, Error> {
        self.a.columns.get(id as usize).copied().ok_or(bad(0))
    }

    fn table(&self, id: u32) -> Result<Table, Error> {
        self.a.tables.get(id as usize).copied().ok_or(bad(0))
    }

    fn source(&self, id: u32) -> Result<Source, Error> {
        self.a.sources.get(id as usize).copied().ok_or(bad(0))
    }

    fn part(&self, id: u32) -> Result<KeyPart, Error> {
        self.a.parts.get(id as usize).copied().ok_or(bad(0))
    }

    fn step_node(&self, id: u32) -> Result<Step, Error> {
        self.a.steps.get(id as usize).copied().ok_or(bad(0))
    }

    fn set_step(&mut self, id: u32, kind: StepKind) {
        if let Some(step) = self.a.steps.get_mut(id as usize) {
            step.kind = kind;
        }
    }

    pub(crate) fn check(&mut self) -> Result<(), Error> {
        self.declarations()?;
        self.tables()?;
        self.statements()
    }

    /// Refuse a name the arena `names` selects twice.
    fn unique_names(
        &mut self,
        names: fn(&Arenas) -> &[Name],
        message: &'static str,
    ) -> Result<(), Error> {
        for i in 0..names(self.a).len() {
            let a = names(self.a).get(i).copied().ok_or(bad(0))?;
            for j in 0..i {
                let b = names(self.a).get(j).copied().ok_or(bad(0))?;
                if self.eq(a, b) {
                    return Err(name_err(a.at, message));
                }
            }
        }
        Ok(())
    }

    fn declarations(&mut self) -> Result<(), Error> {
        self.unique_names(|a| &a.roles, "a role declared twice")?;
        self.unique_names(|a| &a.channels, "a channel declared twice")?;
        for i in 0..self.a.aborts.len() {
            let a = self.a.aborts.get(i).copied().ok_or(bad(0))?;
            for j in 0..i {
                let b = self.a.aborts.get(j).copied().ok_or(bad(0))?;
                if self.eq(a.name, b.name) {
                    return Err(name_err(a.name.at, "an abort declared twice"));
                }
                if a.code == b.code {
                    return Err(name_err(a.name.at, "an abort code declared twice"));
                }
            }
        }
        Ok(())
    }

    /// The column of `table` named `name`.
    fn find_column(&mut self, table: Table, name: Name) -> Option<u32> {
        for id in table.columns.ids() {
            let column = self.a.columns.get(id as usize).copied()?;
            if self.eq(column.name, name) {
                return Some(id);
            }
        }
        None
    }

    fn find_table(&mut self, name: Name) -> Option<u32> {
        for id in 0..self.a.tables.len() {
            let t = self.a.tables.get(id).copied()?;
            if self.eq(t.name, name) {
                return u32::try_from(id).ok();
            }
        }
        None
    }

    /// Resolve a run of key parts to columns of `table`, refusing a
    /// repeat; returns the run's worst-case key width.
    fn resolve_parts(&mut self, table: Table, run: Run) -> Result<usize, Error> {
        let mut width = 0;
        for id in run.ids() {
            let part = self.part(id)?;
            let column = self
                .find_column(table, part.name)
                .ok_or(name_err(part.name.at, "unknown column"))?;
            for earlier in run.start..id {
                if self.part(earlier)?.column == column {
                    return Err(key_err(part.name.at, "a column named twice in one key"));
                }
            }
            if let Some(p) = self.a.parts.get_mut(id as usize) {
                p.column = column;
            }
            let c = self.column(column)?;
            width += c.ty.key_width(c.nullable);
        }
        Ok(width)
    }

    fn in_run(&self, run: Run, column: u32) -> Result<bool, Error> {
        for id in run.ids() {
            if self.part(id)?.column == column {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn tables(&mut self) -> Result<(), Error> {
        for i in 0..self.a.tables.len() {
            let t = self.a.tables.get(i).copied().ok_or(bad(0))?;
            for j in 0..i {
                let other = self.a.tables.get(j).copied().ok_or(bad(0))?;
                if self.eq(t.name, other.name) {
                    return Err(name_err(t.name.at, "a table declared twice"));
                }
            }
        }
        let mut trees = 0usize;
        for t in 0..self.a.tables.len() {
            let t = self.a.tables.get(t).copied().ok_or(bad(0))?;
            trees += 1;
            for i in t.indexes.ids() {
                let index = self.a.indexes.get(i as usize).ok_or(bad(0))?;
                trees += match index.kind {
                    IndexKind::Trigram => TRIGRAM_TREES,
                    IndexKind::Plain | IndexKind::Unique => 1,
                };
            }
            if trees > TREES {
                return Err(Error::new(
                    ErrorKind::Limit,
                    t.name.at,
                    "a schema creates at most 4,093 trees",
                ));
            }
        }
        for id in 0..self.a.tables.len() {
            let id = u32::try_from(id).map_err(|_| bad(0))?;
            self.table_shape(id)?;
        }
        for id in 0..self.a.tables.len() {
            let id = u32::try_from(id).map_err(|_| bad(0))?;
            self.table_rules(id)?;
        }
        Ok(())
    }

    /// Columns, defaults, the primary key and the row bound.
    fn table_shape(&mut self, id: u32) -> Result<(), Error> {
        let t = self.table(id)?;
        if t.columns.len == 0 {
            return Err(key_err(t.name.at, "a table needs a column"));
        }
        for c in t.columns.ids() {
            let column = self.column(c)?;
            for earlier in t.columns.start..c {
                let other = self.column(earlier)?;
                if self.eq(column.name, other.name) {
                    return Err(name_err(column.name.at, "a column declared twice"));
                }
            }
            if let Some(default) = column.default {
                self.statement = false;
                self.nlevels = 0;
                self.null_ok = column.nullable;
                let ty = self.expr(default, Some(column.ty))?;
                self.assignable(ty, column, column.name.at)?;
            }
        }
        let key = self.resolve_parts(t, t.primary)?;
        for p in t.primary.ids() {
            let column = self.column(self.part(p)?.column)?;
            if column.nullable {
                return Err(key_err(
                    column.name.at,
                    "a primary key column cannot be null",
                ));
            }
        }
        if key > KEY_MAX {
            return Err(key_err(t.name.at, "a primary key over 1,120 bytes"));
        }
        let mut stored = [Type::Bool; COLUMNS];
        let mut n = 0;
        for c in t.columns.ids() {
            if !self.in_run(t.primary, c)? {
                *stored.get_mut(n).ok_or(bad(t.at))? = self.column(c)?.ty;
                n += 1;
            }
        }
        let row = td_db_types::row_max_len(stored.iter().take(n).copied());
        if row > ROW_MAX {
            return Err(key_err(t.name.at, "a row value over 64 KiB"));
        }
        if let Some(t) = self.a.tables.get_mut(id as usize) {
            t.key_max = key as u32;
            t.row_max = row as u32;
        }
        if let Some(s) = self.a.sources.get_mut(t.source as usize) {
            s.table = id;
        }
        Ok(())
    }

    /// Indexes, checks and foreign keys.
    fn table_rules(&mut self, id: u32) -> Result<(), Error> {
        let t = self.table(id)?;
        for i in t.indexes.ids() {
            let index = self.a.indexes.get(i as usize).copied().ok_or(bad(0))?;
            for earlier in t.indexes.start..i {
                let other = self
                    .a
                    .indexes
                    .get(earlier as usize)
                    .copied()
                    .ok_or(bad(0))?;
                if self.eq(index.name, other.name) {
                    return Err(name_err(index.name.at, "an index declared twice"));
                }
            }
            self.index(t, index, i)?;
        }
        for c in t.checks.ids() {
            let check = self.a.checks.get(c as usize).copied().ok_or(bad(0))?;
            self.row_predicate(t, check.expr)?;
        }
        for f in t.foreign.ids() {
            self.foreign_key(t, f)?;
        }
        Ok(())
    }

    /// A `check` or partial index predicate: the row's columns alone.
    fn row_predicate(&mut self, t: Table, expr: u32) -> Result<(), Error> {
        self.statement = false;
        self.nbinds = 0;
        self.params = Run::default();
        self.nlevels = 0;
        let row = Run {
            start: t.source,
            len: 1,
        };
        self.push_level(row, 1, t.at)?;
        let r = self.condition(expr);
        self.nlevels = 0;
        r
    }

    fn index(&mut self, t: Table, index: Index, id: u32) -> Result<(), Error> {
        let width = self.resolve_parts(t, index.parts)?;
        let (mut key, mut value) = (width, 0);
        match index.kind {
            IndexKind::Trigram => {
                let indexed = self
                    .find_column(t, index.indexed.name)
                    .ok_or(name_err(index.indexed.name.at, "unknown column"))?;
                let column = self.column(indexed)?;
                if !matches!(column.ty, Type::Text(_) | Type::Blob) {
                    return Err(type_err(
                        index.indexed.name.at,
                        "a trigram index is on text or blob",
                    ));
                }
                if self.in_run(index.parts, indexed)? {
                    return Err(key_err(
                        index.indexed.name.at,
                        "the indexed column is in the scope",
                    ));
                }
                // A blob's set comes with its upload, so a row may be
                // indexed anew only when its blob is assigned: a scope no
                // `set` can change (DESIGN.md §14).
                if column.ty == Type::Blob {
                    for p in index.parts.ids() {
                        let part = self.part(p)?;
                        if !self.in_run(t.primary, part.column)? {
                            return Err(key_err(
                                part.name.at,
                                "a blob's trigram scope is primary key columns",
                            ));
                        }
                    }
                }
                if width > TRIGRAM_SCOPE {
                    return Err(key_err(index.at, "a trigram scope over 128 bytes"));
                }
                if let Some(ix) = self.a.indexes.get_mut(id as usize) {
                    ix.indexed.column = indexed;
                }
            }
            IndexKind::Plain | IndexKind::Unique => {
                // The suffix is primary key columns, so a key holds at
                // most 8 + 8 = KEY_COLUMNS columns and a unique index's
                // value, a part of the primary key, at most KEY_MAX bytes.
                let mut suffix = 0;
                for p in t.primary.ids() {
                    let c = self.part(p)?.column;
                    if !self.in_run(index.parts, c)? {
                        let column = self.column(c)?;
                        suffix += column.ty.key_width(column.nullable);
                    }
                }
                let mut nullable = false;
                for p in index.parts.ids() {
                    nullable |= self.column(self.part(p)?.column)?.nullable;
                }
                if index.kind == IndexKind::Plain || nullable {
                    key += suffix;
                }
                if index.kind == IndexKind::Unique {
                    value = suffix;
                }
                if key > KEY_MAX {
                    return Err(key_err(index.at, "an index key over 1,120 bytes"));
                }
            }
        }
        if let Some(filter) = index.filter {
            self.row_predicate(t, filter)?;
        }
        if let Some(ix) = self.a.indexes.get_mut(id as usize) {
            ix.key_max = key as u32;
            ix.value_max = value as u32;
        }
        Ok(())
    }

    fn foreign_key(&mut self, t: Table, id: u32) -> Result<(), Error> {
        let fk = self.a.foreign.get(id as usize).copied().ok_or(bad(0))?;
        self.resolve_parts(t, fk.columns)?;
        let target = self
            .find_table(fk.table_name)
            .ok_or(name_err(fk.table_name.at, "unknown table"))?;
        let parent = self.table(target)?;
        if parent.primary.len != fk.columns.len {
            return Err(key_err(
                fk.at,
                "a foreign key names as many columns as the referenced primary key",
            ));
        }
        for (mine, theirs) in fk.columns.ids().zip(parent.primary.ids()) {
            let a = self.column(self.part(mine)?.column)?;
            let b = self.column(self.part(theirs)?.column)?;
            if a.ty != b.ty {
                return Err(type_err(
                    a.name.at,
                    "a foreign key column's type differs from the referenced column's",
                ));
            }
        }
        let mut leads = self.leads(fk.columns, t.primary)?;
        for i in t.indexes.ids() {
            let index = self.a.indexes.get(i as usize).copied().ok_or(bad(0))?;
            if index.kind != IndexKind::Trigram && index.filter.is_none() {
                leads |= self.leads(fk.columns, index.parts)?;
            }
        }
        if !leads {
            return Err(key_err(
                fk.at,
                "a foreign key's columns must lead the primary key or an index",
            ));
        }
        if let Some(f) = self.a.foreign.get_mut(id as usize) {
            f.table = target;
        }
        Ok(())
    }

    /// Whether `columns` are the first parts of `key`, in order.
    fn leads(&self, columns: Run, key: Run) -> Result<bool, Error> {
        if columns.len > key.len {
            return Ok(false);
        }
        for (a, b) in columns.ids().zip(key.ids()) {
            if self.part(a)?.column != self.part(b)?.column {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn statements(&mut self) -> Result<(), Error> {
        for i in 0..self.a.statements.len() {
            let s = self.a.statements.get(i).copied().ok_or(bad(0))?;
            for j in 0..i {
                let other = self.a.statements.get(j).copied().ok_or(bad(0))?;
                if self.eq(s.name, other.name) {
                    return Err(name_err(s.name.at, "a statement declared twice"));
                }
            }
        }
        for i in 0..self.a.statements.len() {
            let s = self.a.statements.get(i).copied().ok_or(bad(0))?;
            self.statement_body(i, s)?;
        }
        Ok(())
    }

    /// Resolve `names` against a declaration list as a bit set.
    fn mask(&mut self, names: Run, roles: bool) -> Result<u64, Error> {
        let mut mask = 0u64;
        for id in names.ids() {
            let name = self.a.names.get(id as usize).copied().ok_or(bad(0))?;
            let n = if roles {
                self.a.roles.len()
            } else {
                self.a.channels.len()
            };
            let mut found = None;
            for d in 0..n {
                let declared = if roles {
                    self.a.roles.get(d).copied()
                } else {
                    self.a.channels.get(d).copied()
                };
                if self.eq(declared.ok_or(bad(0))?, name) {
                    found = Some(d);
                    break;
                }
            }
            let d = found.ok_or(name_err(
                name.at,
                if roles {
                    "unknown role"
                } else {
                    "unknown channel"
                },
            ))?;
            let bit = 1u64 << d;
            if mask & bit != 0 {
                return Err(name_err(name.at, "named twice"));
            }
            mask |= bit;
        }
        Ok(mask)
    }

    fn statement_body(&mut self, index: usize, s: Statement) -> Result<(), Error> {
        let roles = self.mask(s.role_names, true)?;
        let notify = self.mask(s.notify_names, false)?;
        for p in s.params.ids() {
            let param = self.a.params.get(p as usize).copied().ok_or(bad(0))?;
            for earlier in s.params.start..p {
                let other = self.a.params.get(earlier as usize).copied().ok_or(bad(0))?;
                if self.eq(param.name, other.name) {
                    return Err(name_err(param.name.at, "a parameter declared twice"));
                }
            }
        }
        self.statement = true;
        self.params = s.params;
        self.nlevels = 0;
        self.nbinds = 0;
        match s.body {
            Body::Query(select) => {
                self.select_in(select, true)?;
            }
            Body::Command(run) => self.block(run)?,
        }
        if let Some(st) = self.a.statements.get_mut(index) {
            st.roles = u16::try_from(roles).unwrap_or(0);
            st.notify = notify;
        }
        Ok(())
    }

    fn push_level(&mut self, sources: Run, visible: u32, at: u32) -> Result<(), Error> {
        let mut total = sources.len as usize;
        for level in self.levels.iter().take(self.nlevels) {
            total += level.sources.len as usize;
        }
        if total > LOOKUP_DEPTH + 1 {
            return Err(Error::new(
                ErrorKind::Limit,
                at,
                "lookups nest at most 4 deep",
            ));
        }
        for new in sources.ids() {
            let alias = self.source(new)?.alias;
            for l in 0..self.nlevels {
                let outer = self.levels.get(l).copied().ok_or(bad(0))?;
                for old in outer.sources.ids() {
                    let other = self.source(old)?.alias;
                    if self.eq(alias, other) {
                        return Err(name_err(alias.at, "an alias already in scope"));
                    }
                }
            }
        }
        let slot = self.levels.get_mut(self.nlevels).ok_or(Error::new(
            ErrorKind::Limit,
            at,
            "lookups nest at most 4 deep",
        ))?;
        *slot = Level { sources, visible };
        self.nlevels += 1;
        Ok(())
    }

    fn pop_level(&mut self) {
        self.nlevels = self.nlevels.saturating_sub(1);
    }

    /// Resolve a source's table and its `using` path.
    fn bind_source(&mut self, id: u32) -> Result<Table, Error> {
        let s = self.source(id)?;
        let table = self
            .find_table(s.table_name)
            .ok_or(name_err(s.table_name.at, "unknown table"))?;
        let t = self.table(table)?;
        let mut path = PRIMARY_PATH;
        if let Some(name) = s.path {
            let mut found = None;
            for i in t.indexes.ids() {
                let index = self.a.indexes.get(i as usize).copied().ok_or(bad(0))?;
                if self.eq(index.name, name) {
                    found = Some((i, index.kind));
                }
            }
            match found {
                None => return Err(name_err(name.at, "unknown index")),
                Some((_, IndexKind::Trigram)) => {
                    return Err(key_err(name.at, "a trigram index is not an access path"))
                }
                Some((i, _)) => path = i,
            }
        }
        if let Some(src) = self.a.sources.get_mut(id as usize) {
            src.table = table;
            src.index = path;
        }
        Ok(t)
    }

    fn select(&mut self, id: u32) -> Result<Select, Error> {
        self.select_in(id, false)
    }

    /// A select; `query` when it is a query's own, outermost one, whose
    /// caller verifies `contains` candidates.
    fn select_in(&mut self, id: u32, query: bool) -> Result<Select, Error> {
        let s = self.a.selects.get(id as usize).copied().ok_or(bad(0))?;
        self.push_level(s.sources, 0, s.at)?;
        let r = self.select_body(s, query);
        self.pop_level();
        r?;
        Ok(s)
    }

    fn select_body(&mut self, s: Select, query: bool) -> Result<(), Error> {
        for (j, id) in s.sources.ids().enumerate() {
            let source = self.source(id)?;
            for earlier in s.sources.start..id {
                let other = self.source(earlier)?;
                if self.eq(source.alias, other.alias) {
                    return Err(name_err(
                        source.alias.at,
                        "two sources of one name; use `as`",
                    ));
                }
            }
            self.bind_source(id)?;
            if let Some(level) = self
                .nlevels
                .checked_sub(1)
                .and_then(|n| self.levels.get_mut(n))
            {
                level.visible = j as u32 + 1;
            }
            if let Some(on) = source.on {
                self.condition(on)?;
            }
        }
        self.items(s.items)?;
        if let Some(filter) = s.bounds.filter {
            if query {
                self.conjuncts(filter, s.count)?;
            } else {
                self.condition(filter)?;
            }
        }
        Ok(())
    }

    /// A query's `where`: its top-level `and` conjuncts, among which a
    /// `contains` may stand, but not under `count`: its rows are
    /// candidates the caller verifies (section 14). Returns whether it
    /// can be null.
    fn conjuncts(&mut self, id: u32, count: bool) -> Result<bool, Error> {
        self.work += 1;
        let e = self.expr_node(id)?;
        match e.kind {
            ExprKind::Binary {
                op: BinOp::And,
                left,
                right,
            } => {
                let nullable = self.conjuncts(left, count)? | self.conjuncts(right, count)?;
                if let Some(x) = self.a.exprs.get_mut(id as usize) {
                    x.ty = Ty::scalar(Type::Bool, nullable);
                }
                Ok(nullable)
            }
            kind => {
                if let ExprKind::Binary {
                    op: BinOp::Contains,
                    ..
                } = kind
                {
                    if count {
                        return Err(type_err(
                            e.at,
                            "a `count` discards the candidates `contains` returns, which the caller verifies",
                        ));
                    }
                    self.contains_ok = id;
                }
                let r = self.condition(id);
                self.contains_ok = NO_EXPR;
                r?;
                Ok(scalar(self.expr_node(id)?.ty).is_some_and(|s| s.1))
            }
        }
    }

    fn items(&mut self, run: Run) -> Result<(), Error> {
        for i in run.ids() {
            let item = self.a.items.get(i as usize).copied().ok_or(bad(0))?;
            let ty = self.expr(item.expr, None)?;
            if scalar(ty).is_none() {
                let at = self.expr_node(item.expr)?.at;
                return Err(type_err(at, "an item is one value"));
            }
        }
        Ok(())
    }

    /// Refuse two items of one name in a let's row, which `name.field`
    /// could not tell apart.
    fn distinct_items(&mut self, run: Run) -> Result<(), Error> {
        for i in run.ids() {
            let item = self.a.items.get(i as usize).copied().ok_or(bad(0))?;
            let Some(name) = self.item_name(item)? else {
                continue;
            };
            for j in run.start..i {
                let other = self.a.items.get(j as usize).copied().ok_or(bad(0))?;
                if let Some(other) = self.item_name(other)? {
                    if self.eq(name, other) {
                        return Err(name_err(name.at, "two items of one name in a let"));
                    }
                }
            }
        }
        Ok(())
    }

    fn block(&mut self, run: Run) -> Result<(), Error> {
        let mark = self.nbinds;
        let end = run.start.saturating_add(run.len);
        let mut i = run.start;
        while i < end {
            let step = self.step_node(i)?;
            self.step(i, step)?;
            if step.end <= i {
                return Err(bad(step.at));
            }
            i = step.end;
        }
        self.nbinds = mark;
        Ok(())
    }

    fn bind(&mut self, name: Name, bound: Bound) -> Result<(), Error> {
        for b in 0..self.nbinds {
            let other = self.binds.get(b).copied().ok_or(bad(0))?;
            if self.eq(other.name, name) {
                return Err(name_err(name.at, "a name already bound in this command"));
            }
        }
        let slot = self.binds.get_mut(self.nbinds).ok_or(Error::new(
            ErrorKind::Limit,
            name.at,
            "at most 64 names in scope at once",
        ))?;
        *slot = Binding { name, bound };
        self.nbinds += 1;
        Ok(())
    }

    fn step(&mut self, id: u32, step: Step) -> Result<(), Error> {
        match step.kind {
            StepKind::Require {
                one,
                source,
                filter,
                scan,
                code_name,
                ..
            } => {
                self.bind_source(source)?;
                self.push_level(
                    Run {
                        start: source,
                        len: 1,
                    },
                    1,
                    step.at,
                )?;
                let r = filter.map_or(Ok(()), |f| self.condition(f));
                self.pop_level();
                r?;
                let mut code = None;
                for i in 0..self.a.aborts.len() {
                    let abort = self.a.aborts.get(i).copied().ok_or(bad(0))?;
                    if self.eq(abort.name, code_name) {
                        code = u16::try_from(i).ok();
                    }
                }
                let code = code.ok_or(name_err(code_name.at, "unknown abort code"))?;
                let kind = StepKind::Require {
                    one,
                    source,
                    filter,
                    scan,
                    code_name,
                    code,
                };
                self.set_step(id, kind);
            }
            StepKind::Let { name, select } => {
                let limit = match select {
                    Some(s) => {
                        let select = self.select(s)?;
                        // A count limits its input but holds one u32.
                        if select.count {
                            1
                        } else {
                            select.bounds.limit
                        }
                    }
                    None => {
                        let dml = self.step_node(id + 1)?;
                        self.step(id + 1, dml)?;
                        let (bounds, returning) = match dml.kind {
                            StepKind::Insert { returning, .. } => (Bounds::default(), returning),
                            StepKind::Update {
                                bounds, returning, ..
                            }
                            | StepKind::Delete {
                                bounds, returning, ..
                            } => (bounds, returning),
                            _ => return Err(bad(dml.at)),
                        };
                        if returning.len == 0 {
                            return Err(type_err(dml.at, "a let of a write needs `returning`"));
                        }
                        bounds.limit
                    }
                };
                if limit as usize > LET_ROWS {
                    return Err(Error::new(
                        ErrorKind::Limit,
                        step.at,
                        "a let holds at most 1,024 rows",
                    ));
                }
                if let Shape::Items(run) = self.shape(id)? {
                    self.distinct_items(run)?;
                }
                self.bind(name, Bound::Let(id))?;
            }
            StepKind::For {
                var,
                ordinal,
                over_name,
                over_param,
                ..
            } => {
                let over = if over_param {
                    let (i, ty) = self.param(over_name)?;
                    if !matches!(ty, Ty::Array { .. }) {
                        return Err(type_err(over_name.at, "`for` iterates an array or a let"));
                    }
                    Over::Param(i)
                } else {
                    match self.binding(over_name)? {
                        Some(Bound::Let(step)) => Over::Let(step),
                        Some(_) => {
                            return Err(type_err(over_name.at, "`for` iterates an array or a let"))
                        }
                        None => return Err(name_err(over_name.at, "unknown name")),
                    }
                };
                self.set_step(
                    id,
                    StepKind::For {
                        var,
                        ordinal,
                        over_name,
                        over_param,
                        over,
                    },
                );
                let mark = self.nbinds;
                self.bind(var, Bound::Loop(id))?;
                if let Some(ordinal) = ordinal {
                    self.bind(ordinal, Bound::Ordinal(id))?;
                }
                let body = Run {
                    start: id + 1,
                    len: step.end.saturating_sub(id + 1),
                };
                self.block(body)?;
                self.nbinds = mark;
            }
            StepKind::Insert {
                source,
                values,
                conflict,
                returning,
            } => self.write_insert(source, values, conflict, returning)?,
            StepKind::Update {
                source,
                set,
                bounds,
                returning,
            } => {
                let t = self.bind_source(source)?;
                self.push_level(
                    Run {
                        start: source,
                        len: 1,
                    },
                    1,
                    step.at,
                )?;
                let r = self.write_body(t, set, bounds.filter, returning);
                self.pop_level();
                r?;
            }
            StepKind::Delete {
                source,
                bounds,
                returning,
            } => {
                let t = self.bind_source(source)?;
                self.push_level(
                    Run {
                        start: source,
                        len: 1,
                    },
                    1,
                    step.at,
                )?;
                let r = self.write_body(t, Run::default(), bounds.filter, returning);
                self.pop_level();
                r?;
            }
            StepKind::Return { items, .. } => self.return_step(id, items)?,
        }
        Ok(())
    }

    /// `set`, `where` and `returning` against the written table, whose
    /// level is pushed.
    fn write_body(
        &mut self,
        t: Table,
        set: Run,
        filter: Option<u32>,
        returning: Run,
    ) -> Result<(), Error> {
        self.set(t, set, false)?;
        if let Some(filter) = filter {
            self.condition(filter)?;
        }
        self.items(returning)
    }

    /// Resolve and type assignments; `insert` may name key columns.
    fn set(&mut self, t: Table, run: Run, insert: bool) -> Result<(), Error> {
        for i in run.ids() {
            let assign = self.a.assigns.get(i as usize).copied().ok_or(bad(0))?;
            let column = self
                .find_column(t, assign.name)
                .ok_or(name_err(assign.name.at, "unknown column"))?;
            for earlier in run.start..i {
                if self.a.assigns.get(earlier as usize).map(|a| a.column) == Some(column) {
                    return Err(name_err(assign.name.at, "a column assigned twice"));
                }
            }
            if !insert && self.in_run(t.primary, column)? {
                return Err(key_err(
                    assign.name.at,
                    "`set` cannot change a primary key column",
                ));
            }
            if let Some(a) = self.a.assigns.get_mut(i as usize) {
                a.column = column;
            }
            let c = self.column(column)?;
            self.null_ok = c.nullable;
            let ty = self.expr(assign.value, Some(c.ty))?;
            let at = self.expr_node(assign.value)?.at;
            self.assignable(ty, c, at)?;
            // A blob is linked from the call's own upload, never copied
            // from a stored row (DESIGN.md §11).
            let from_call = matches!(
                self.expr_node(assign.value)?.kind,
                ExprKind::Param(_) | ExprKind::Null
            );
            if c.ty == Type::Blob && !from_call {
                return Err(type_err(at, "a blob column takes a blob parameter or null"));
            }
        }
        Ok(())
    }

    fn write_insert(
        &mut self,
        source: u32,
        values: Run,
        conflict: Conflict,
        returning: Run,
    ) -> Result<(), Error> {
        let t = self.bind_source(source)?;
        let at = self.source(source)?.table_name.at;
        // The values are typed before the row's level is pushed, so they
        // see no row.
        self.set(t, values, true)?;
        for c in t.columns.ids() {
            let mut named = false;
            for i in values.ids() {
                named |= self.a.assigns.get(i as usize).map(|a| a.column) == Some(c);
            }
            let column = self.column(c)?;
            if !named && !column.nullable && column.default.is_none() {
                return Err(type_err(
                    at,
                    "an insert omits a non-null column without a default",
                ));
            }
        }
        self.push_level(
            Run {
                start: source,
                len: 1,
            },
            1,
            at,
        )?;
        let r = (|| {
            if let Conflict::Update(set) = conflict {
                self.set(t, set, false)?;
            }
            self.items(returning)
        })();
        self.pop_level();
        r
    }

    fn return_step(&mut self, id: u32, items: Run) -> Result<(), Error> {
        if items.len == 1 {
            let item = self
                .a
                .items
                .get(items.start as usize)
                .copied()
                .ok_or(bad(0))?;
            let e = self.expr_node(item.expr)?;
            if let ExprKind::Ref {
                qualifier: None,
                name,
            } = e.kind
            {
                if let Some(Bound::Let(step)) = self.binding(name)? {
                    if let Some(alias) = item.name {
                        return Err(name_err(alias.at, "a returned let takes no alias"));
                    }
                    if let Some(x) = self.a.exprs.get_mut(item.expr as usize) {
                        x.res = Res::Rows { step };
                    }
                    self.set_step(id, StepKind::Return { items, rows: true });
                    return Ok(());
                }
            }
        }
        self.items(items)
    }

    fn binding(&mut self, name: Name) -> Result<Option<Bound>, Error> {
        for b in 0..self.nbinds {
            let binding = self.binds.get(b).copied().ok_or(bad(0))?;
            if self.eq(binding.name, name) {
                return Ok(Some(binding.bound));
            }
        }
        Ok(None)
    }

    fn param(&mut self, name: Name) -> Result<(u16, Ty), Error> {
        if !self.statement {
            return Err(name_err(name.at, "a parameter outside a statement"));
        }
        for (i, p) in self.params.ids().enumerate() {
            let param = self.a.params.get(p as usize).copied().ok_or(bad(0))?;
            if self.eq(param.name, name) {
                return Ok((u16::try_from(i).unwrap_or(u16::MAX), param.ty));
            }
        }
        Err(name_err(name.at, "unknown parameter"))
    }

    fn assignable(&self, ty: Ty, column: Column, at: u32) -> Result<(), Error> {
        let (ty, nullable) = scalar(ty).ok_or(type_err(at, "a column holds one value"))?;
        if nullable && !column.nullable {
            return Err(type_err(at, "a nullable value for a non-null column"));
        }
        let fits = match (ty, column.ty) {
            (Type::Text(a), Type::Text(b)) | (Type::VarBytes(a), Type::VarBytes(b)) => a <= b,
            _ => ty == column.ty,
        };
        if !fits {
            return Err(type_err(
                at,
                "a value of another type or a wider bound than the column",
            ));
        }
        Ok(())
    }

    fn condition(&mut self, id: u32) -> Result<(), Error> {
        match self.expr(id, Some(Type::Bool))? {
            Ty::Scalar { ty: Type::Bool, .. } => Ok(()),
            _ => Err(type_err(self.expr_node(id)?.at, "expected a condition")),
        }
    }

    /// Whether the expression's type comes from where it is used.
    fn needs_context(&mut self, id: u32) -> Result<bool, Error> {
        self.work += 1;
        let e = self.expr_node(id)?;
        Ok(match e.kind {
            ExprKind::Int(_)
            | ExprKind::NegInt(_)
            | ExprKind::Str(_)
            | ExprKind::Bytes(_)
            | ExprKind::Null => true,
            ExprKind::Coalesce(list) => {
                for i in list.ids() {
                    if !self.needs_context(self.list(i)?)? {
                        return Ok(false);
                    }
                }
                true
            }
            ExprKind::Case { arms, otherwise } => {
                if let Some(o) = otherwise {
                    if !self.needs_context(o)? {
                        return Ok(false);
                    }
                }
                for i in arms.ids().skip(1).step_by(2) {
                    if !self.needs_context(self.list(i)?)? {
                        return Ok(false);
                    }
                }
                true
            }
            _ => false,
        })
    }

    /// Type two operands that must agree, a literal taking the other's
    /// type.
    fn pair(&mut self, left: u32, right: u32, at: u32) -> Result<(Type, bool, Type, bool), Error> {
        let (lt, rt) = if self.needs_context(left)? {
            if self.needs_context(right)? {
                return Err(type_err(at, "an operation on two literals"));
            }
            let rt = self.expr(right, None)?;
            (self.expr(left, scalar(rt).map(|s| s.0))?, rt)
        } else {
            let lt = self.expr(left, None)?;
            (lt, self.expr(right, scalar(lt).map(|s| s.0))?)
        };
        let (l, ln) = scalar(lt).ok_or(type_err(at, "an operand is one value"))?;
        let (r, rn) = scalar(rt).ok_or(type_err(at, "an operand is one value"))?;
        Ok((l, ln, r, rn))
    }

    fn is_null_literal(&self, id: u32) -> Result<bool, Error> {
        Ok(matches!(self.expr_node(id)?.kind, ExprKind::Null))
    }

    fn compare(&mut self, op: BinOp, left: u32, right: u32, at: u32) -> Result<Ty, Error> {
        let l = self.expr_node(left)?;
        let r = self.expr_node(right)?;
        if let (ExprKind::Row(a), ExprKind::Row(b)) = (l.kind, r.kind) {
            if a.len != b.len {
                return Err(type_err(at, "rows of different lengths"));
            }
            let mut nullable = false;
            for (x, y) in a.ids().zip(b.ids()) {
                let (x, y) = (self.list(x)?, self.list(y)?);
                nullable |= self.compare_scalars(op, x, y, at)?;
            }
            let arity = u8::try_from(a.len).unwrap_or(u8::MAX);
            for id in [left, right] {
                if let Some(e) = self.a.exprs.get_mut(id as usize) {
                    e.ty = Ty::Row(arity);
                }
            }
            return Ok(Ty::scalar(Type::Bool, nullable));
        }
        let nullable = self.compare_scalars(op, left, right, at)?;
        Ok(Ty::scalar(Type::Bool, nullable))
    }

    /// Returns whether the comparison can be null.
    fn compare_scalars(
        &mut self,
        op: BinOp,
        left: u32,
        right: u32,
        at: u32,
    ) -> Result<bool, Error> {
        if self.is_null_literal(left)? || self.is_null_literal(right)? {
            return Err(type_err(at, "compare with null using `is null`"));
        }
        let (l, ln, r, rn) = self.pair(left, right, at)?;
        if !same_kind(l, r) {
            return Err(type_err(at, "a comparison of two types"));
        }
        if l == Type::Blob && !matches!(op, BinOp::Eq | BinOp::Ne) {
            return Err(type_err(at, "blobs compare only for equality"));
        }
        Ok(ln || rn)
    }

    /// Unify the values of `case` or `coalesce`: every `step`th list
    /// entry from `skip`, then `extra`. Typed values go first, so a
    /// literal takes their type. Returns the type, whether any value can
    /// be null, and whether all can.
    fn unify(
        &mut self,
        list: Run,
        skip: usize,
        step: usize,
        extra: Option<u32>,
        want: Option<Type>,
        at: u32,
    ) -> Result<(Type, bool, bool), Error> {
        let mut acc: Option<Type> = None;
        let mut any_null = false;
        let mut all_null = true;
        for literal_pass in [false, true] {
            let entries = list.ids().skip(skip).step_by(step);
            for (i, from_list) in entries.map(|i| (i, true)).chain(extra.map(|e| (e, false))) {
                let id = if from_list { self.list(i)? } else { i };
                if self.needs_context(id)? != literal_pass {
                    continue;
                }
                self.null_ok = true;
                let ty = self.expr(id, acc.or(want))?;
                let (t, n) = scalar(ty).ok_or(type_err(at, "a value is one value"))?;
                acc = Some(match acc {
                    None => t,
                    Some(a) => join(a, t).ok_or(type_err(at, "values of two types"))?,
                });
                any_null |= n;
                all_null &= n;
            }
        }
        let ty = acc.ok_or(type_err(at, "no value"))?;
        Ok((ty, any_null, all_null))
    }

    /// Type an expression; a literal takes `want`, the type its context
    /// gives it.
    fn expr(&mut self, id: u32, want: Option<Type>) -> Result<Ty, Error> {
        self.work += 1;
        // Only this expression, not those inside it, may be `null`.
        let null_ok = core::mem::replace(&mut self.null_ok, false);
        let e = self.expr_node(id)?;
        if e.height > HEIGHT_MAX {
            return Err(bad(e.at));
        }
        let at = e.at;
        let mut res = Res::None;
        let ty = match e.kind {
            ExprKind::Int(v) => self.int_literal(v, false, want, at)?,
            ExprKind::NegInt(v) => self.int_literal(v, true, want, at)?,
            ExprKind::Str(span) => {
                let len = string_len(self.text(span));
                match want {
                    Some(Type::Text(n)) if len <= usize::from(n) => {
                        Ty::scalar(Type::Text(n), false)
                    }
                    Some(Type::Text(_)) => {
                        return Err(type_err(at, "a string longer than its column's bound"))
                    }
                    _ => return Err(type_err(at, "a string where no text is expected")),
                }
            }
            ExprKind::Bytes(span) => {
                let len = (span.len as usize).saturating_sub(3) / 2;
                match want {
                    Some(Type::Bytes(n)) if len == usize::from(n) => {
                        Ty::scalar(Type::Bytes(n), false)
                    }
                    Some(Type::VarBytes(n)) if len <= usize::from(n) => {
                        Ty::scalar(Type::VarBytes(n), false)
                    }
                    Some(Type::Bytes(_) | Type::VarBytes(_)) => {
                        return Err(type_err(at, "a bytes literal of another length"))
                    }
                    _ => return Err(type_err(at, "a bytes literal where no bytes are expected")),
                }
            }
            ExprKind::Bool(_) => Ty::scalar(Type::Bool, false),
            ExprKind::Null if !null_ok => {
                return Err(type_err(at, "null only where a nullable value is expected"))
            }
            ExprKind::Null => match want {
                Some(t) => Ty::scalar(t, true),
                None => return Err(type_err(at, "null needs a typed context")),
            },
            ExprKind::Param(name) => {
                let (i, ty) = self.param(name)?;
                res = Res::Param(i);
                ty
            }
            ExprKind::Ref { qualifier, name } => {
                let (r, ty) = self.resolve(qualifier, name)?;
                res = r;
                ty
            }
            ExprKind::Not(inner) => {
                self.condition(inner)?;
                let (_, n) = scalar(self.expr_node(inner)?.ty).ok_or(bad(at))?;
                Ty::scalar(Type::Bool, n)
            }
            ExprKind::Binary { op, left, right } => self.binary(id, op, left, right, at)?,
            ExprKind::IsNull { operand, .. } => {
                if self.is_null_literal(operand)? {
                    return Err(type_err(at, "`null is null`"));
                }
                let ty = self.expr(operand, None)?;
                scalar(ty).ok_or(type_err(at, "`is null` takes one value"))?;
                Ty::scalar(Type::Bool, false)
            }
            ExprKind::InList { operand, list, .. } => {
                if self.needs_context(operand)? {
                    return Err(type_err(at, "the left of `in` needs a type"));
                }
                let (t, mut nullable) = scalar(self.expr(operand, None)?)
                    .ok_or(type_err(at, "`in` takes one value"))?;
                for i in list.ids() {
                    let item = self.list(i)?;
                    let (it, n) = scalar(self.expr(item, Some(t))?)
                        .ok_or(type_err(at, "`in` takes values"))?;
                    if !same_kind(t, it) {
                        return Err(type_err(at, "a comparison of two types"));
                    }
                    nullable |= n;
                }
                Ty::scalar(Type::Bool, nullable)
            }
            ExprKind::InParam { operand, array, .. } => {
                if self.needs_context(operand)? {
                    return Err(type_err(at, "the left of `in` needs a type"));
                }
                let (t, nullable) = scalar(self.expr(operand, None)?)
                    .ok_or(type_err(at, "`in` takes one value"))?;
                match self.expr(array, None)? {
                    Ty::Array { ty, .. } if same_kind(t, ty) => {}
                    _ => return Err(type_err(at, "`in $p` takes an array of the same type")),
                }
                Ty::scalar(Type::Bool, nullable)
            }
            ExprKind::Row(_) => return Err(type_err(at, "a row only appears in a comparison")),
            ExprKind::Len(inner) => match self.expr(inner, None)? {
                Ty::Scalar {
                    ty: Type::Text(_) | Type::Bytes(_) | Type::VarBytes(_),
                    nullable,
                } => Ty::scalar(Type::U32, nullable),
                Ty::Array { .. } => Ty::scalar(Type::U32, false),
                _ => return Err(type_err(at, "len() takes text, bytes or an array")),
            },
            ExprKind::Coalesce(list) => {
                let (ty, _, all_null) = self.unify(list, 0, 1, None, want, at)?;
                Ty::scalar(ty, all_null)
            }
            ExprKind::Case { arms, otherwise } => {
                for i in arms.ids().step_by(2) {
                    self.condition(self.list(i)?)?;
                }
                let (ty, any_null, _) = self.unify(arms, 1, 2, otherwise, want, at)?;
                Ty::scalar(ty, any_null || otherwise.is_none())
            }
            ExprKind::Now | ExprKind::Caller | ExprKind::Exists(_) if !self.statement => {
                return Err(type_err(at, "a row predicate sees the row alone"))
            }
            ExprKind::Now => Ty::scalar(Type::Time, false),
            ExprKind::Caller => Ty::scalar(Type::Text(CALLER_MAX), false),
            ExprKind::Exists(select) => {
                self.select(select)?;
                Ty::scalar(Type::Bool, false)
            }
        };
        if let Some(x) = self.a.exprs.get_mut(id as usize) {
            x.ty = ty;
            x.res = res;
        }
        Ok(ty)
    }

    fn int_literal(
        &self,
        v: u64,
        negative: bool,
        want: Option<Type>,
        at: u32,
    ) -> Result<Ty, Error> {
        let ty = want.ok_or(type_err(at, "an integer literal needs a typed operand"))?;
        let max = match ty {
            Type::U8 => u64::from(u8::MAX),
            Type::U16 => u64::from(u16::MAX),
            Type::U32 => u64::from(u32::MAX),
            Type::U64 => u64::MAX,
            Type::I64 | Type::Time if negative => 1 << 63,
            Type::I64 | Type::Time => i64::MAX as u64,
            _ => {
                return Err(type_err(
                    at,
                    "an integer literal where another type is expected",
                ))
            }
        };
        if negative && !matches!(ty, Type::I64 | Type::Time) {
            return Err(type_err(at, "a negative literal for an unsigned type"));
        }
        if v > max {
            return Err(type_err(at, "an integer literal out of its type's range"));
        }
        Ok(Ty::scalar(ty, false))
    }

    fn binary(&mut self, id: u32, op: BinOp, left: u32, right: u32, at: u32) -> Result<Ty, Error> {
        match op {
            BinOp::And | BinOp::Or => {
                self.condition(left)?;
                self.condition(right)?;
                let n = |c: &Self, id| {
                    c.expr_node(id)
                        .ok()
                        .and_then(|e| scalar(e.ty))
                        .is_some_and(|s| s.1)
                };
                Ok(Ty::scalar(Type::Bool, n(self, left) || n(self, right)))
            }
            BinOp::Add | BinOp::Sub => {
                let (l, ln, r, rn) = self.pair(left, right, at)?;
                if l != r || !is_integer(l) {
                    return Err(type_err(at, "`+` and `-` take two integers of one type"));
                }
                Ok(Ty::scalar(l, ln || rn))
            }
            BinOp::Contains => {
                if self.contains_ok != id {
                    return Err(type_err(
                        at,
                        "`contains` is a top-level conjunct of a query's `where`",
                    ));
                }
                let (l, ln) = scalar(self.expr(left, None)?)
                    .ok_or(type_err(at, "`contains` takes one value"))?;
                let column = matches!(self.expr_node(left)?.res, Res::Column { .. });
                if !column || !matches!(l, Type::Text(_) | Type::Blob) {
                    return Err(type_err(at, "`contains` searches a text or blob column"));
                }
                // A literal term is text, or bytes when written as bytes
                // against a blob.
                let literal_bytes =
                    l == Type::Blob && matches!(self.expr_node(right)?.kind, ExprKind::Bytes(_));
                let want = if literal_bytes {
                    Type::VarBytes(LITERAL_MAX as u16)
                } else {
                    Type::Text(LITERAL_MAX as u16)
                };
                let (r, rn) = scalar(self.expr(right, Some(want))?)
                    .ok_or(type_err(at, "`contains` takes one value"))?;
                // Byte-exact candidates (section 14): a text column takes a
                // text term, a blob column a text or bytes one.
                let fits = match l {
                    Type::Text(_) => matches!(r, Type::Text(_)),
                    _ => matches!(r, Type::Text(_) | Type::VarBytes(_) | Type::Bytes(_)),
                };
                if !fits {
                    return Err(type_err(
                        at,
                        "`contains` takes a text term, or for a blob a text or bytes term",
                    ));
                }
                Ok(Ty::scalar(Type::Bool, ln || rn))
            }
            _ => self.compare(op, left, right, at),
        }
    }

    /// A let's rows.
    fn shape(&self, step: u32) -> Result<Shape, Error> {
        match self.step_node(step)?.kind {
            StepKind::Let {
                select: Some(s), ..
            } => {
                let select = self.a.selects.get(s as usize).copied().ok_or(bad(0))?;
                Ok(if select.count {
                    Shape::Count
                } else {
                    Shape::Items(select.items)
                })
            }
            StepKind::Let { select: None, .. } => match self.step_node(step + 1)?.kind {
                StepKind::Insert { returning, .. }
                | StepKind::Update { returning, .. }
                | StepKind::Delete { returning, .. } => Ok(Shape::Items(returning)),
                _ => Err(bad(0)),
            },
            _ => Err(bad(0)),
        }
    }

    /// The name an item is known by: its alias, or the column or
    /// parameter it is.
    fn item_name(&self, item: Item) -> Result<Option<Name>, Error> {
        if item.name.is_some() {
            return Ok(item.name);
        }
        Ok(match self.expr_node(item.expr)?.kind {
            ExprKind::Ref { name, .. } | ExprKind::Param(name) => Some(name),
            _ => None,
        })
    }

    /// The item of a let row named `field`, or its only item.
    fn field(&mut self, step: u32, field: Option<Name>, at: u32) -> Result<(u16, Ty), Error> {
        match self.shape(step)? {
            Shape::Count => match field {
                None => Ok((0, Ty::scalar(Type::U32, false))),
                Some(f) => Err(name_err(f.at, "a count has no fields")),
            },
            Shape::Items(run) => {
                if let Some(f) = field {
                    for (n, i) in run.ids().enumerate() {
                        let item = self.a.items.get(i as usize).copied().ok_or(bad(0))?;
                        if let Some(name) = self.item_name(item)? {
                            if self.eq(name, f) {
                                let ty = self.expr_node(item.expr)?.ty;
                                return Ok((u16::try_from(n).unwrap_or(u16::MAX), ty));
                            }
                        }
                    }
                    return Err(name_err(f.at, "no such field"));
                }
                if run.len != 1 {
                    return Err(type_err(at, "a let used as a value has one column"));
                }
                let item = self
                    .a
                    .items
                    .get(run.start as usize)
                    .copied()
                    .ok_or(bad(0))?;
                Ok((0, self.expr_node(item.expr)?.ty))
            }
        }
    }

    /// The element type of a `for`'s array, or `None` over a let.
    fn loop_element(&self, step: u32) -> Result<Option<Ty>, Error> {
        match self.step_node(step)?.kind {
            StepKind::For {
                over: Over::Param(i),
                ..
            } => {
                let p = self.params.start.saturating_add(u32::from(i));
                match self.a.params.get(p as usize).map(|p| p.ty) {
                    Some(Ty::Array { ty, .. }) => Ok(Some(Ty::scalar(ty, false))),
                    _ => Err(bad(0)),
                }
            }
            StepKind::For {
                over: Over::Let(_), ..
            } => Ok(None),
            _ => Err(bad(0)),
        }
    }

    fn loop_let(&self, step: u32) -> Result<u32, Error> {
        match self.step_node(step)?.kind {
            StepKind::For {
                over: Over::Let(l), ..
            } => Ok(l),
            _ => Err(bad(0)),
        }
    }

    fn resolve(&mut self, qualifier: Option<Name>, name: Name) -> Result<(Res, Ty), Error> {
        match qualifier {
            None => self.resolve_bare(name),
            Some(q) => self.resolve_qualified(q, name),
        }
    }

    fn resolve_bare(&mut self, name: Name) -> Result<(Res, Ty), Error> {
        for l in (0..self.nlevels).rev() {
            let level = self.levels.get(l).copied().ok_or(bad(0))?;
            let mut found = None;
            for s in level.sources.ids().take(level.visible as usize) {
                let table = self.table(self.source(s)?.table)?;
                if let Some(c) = self.find_column(table, name) {
                    if found.is_some() {
                        return Err(name_err(name.at, "an ambiguous column; qualify it"));
                    }
                    found = Some((s, c));
                }
            }
            if let Some((source, column)) = found {
                if self.statement && self.binding(name)?.is_some() {
                    return Err(name_err(
                        name.at,
                        "a name both a column and bound; rename one",
                    ));
                }
                let c = self.column(column)?;
                return Ok((Res::Column { source, column }, Ty::scalar(c.ty, c.nullable)));
            }
        }
        if self.statement {
            match self.binding(name)? {
                Some(Bound::Let(step)) => {
                    let (item, ty) = self.field(step, None, name.at)?;
                    return Ok((Res::Let { step, item }, ty));
                }
                Some(Bound::Loop(step)) => {
                    if let Some(ty) = self.loop_element(step)? {
                        return Ok((Res::Loop { step, item: None }, ty));
                    }
                    let (item, ty) = self.field(self.loop_let(step)?, None, name.at)?;
                    return Ok((
                        Res::Loop {
                            step,
                            item: Some(item),
                        },
                        ty,
                    ));
                }
                Some(Bound::Ordinal(step)) => {
                    return Ok((Res::Ordinal { step }, Ty::scalar(Type::U32, false)))
                }
                None => {}
            }
        }
        Err(name_err(name.at, "unknown name"))
    }

    fn resolve_qualified(&mut self, q: Name, name: Name) -> Result<(Res, Ty), Error> {
        for l in (0..self.nlevels).rev() {
            let level = self.levels.get(l).copied().ok_or(bad(0))?;
            for s in level.sources.ids().take(level.visible as usize) {
                let source = self.source(s)?;
                if self.eq(source.alias, q) {
                    if self.statement && self.binding(q)?.is_some() {
                        return Err(name_err(q.at, "a name both a source and bound; rename one"));
                    }
                    let table = self.table(source.table)?;
                    let column = self
                        .find_column(table, name)
                        .ok_or(name_err(name.at, "unknown column"))?;
                    let c = self.column(column)?;
                    return Ok((
                        Res::Column { source: s, column },
                        Ty::scalar(c.ty, c.nullable),
                    ));
                }
            }
        }
        if self.statement {
            match self.binding(q)? {
                Some(Bound::Let(step)) => {
                    let (item, ty) = self.field(step, Some(name), name.at)?;
                    return Ok((Res::Let { step, item }, ty));
                }
                Some(Bound::Loop(step)) if self.loop_element(step)?.is_none() => {
                    let (item, ty) = self.field(self.loop_let(step)?, Some(name), name.at)?;
                    return Ok((
                        Res::Loop {
                            step,
                            item: Some(item),
                        },
                        ty,
                    ));
                }
                Some(_) => return Err(name_err(name.at, "a value without fields")),
                None => {}
            }
        }
        Err(name_err(q.at, "unknown table or name"))
    }
}
