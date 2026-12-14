//! How each td-db table of td-mta-schema's `SCHEMA` is read from
//! PostgreSQL, built from td-mta-schema's mapping (`map::TABLES` and
//! `map::DERIVED`): every td-db table has exactly one source, every one
//! of its columns exactly one PostgreSQL value or rule, and every
//! PostgreSQL table and column at the mapped schema is accounted for,
//! with the type the mapping expects of it (`check_source`).

use crate::error::Error;
use crate::source::{self, Source, Text};
use td_alloc::{Budget, BudgetVec};
use td_db::key::KEY_COLUMNS;
use td_db::types::{Column, Type, TABLE_COLUMNS};
use td_db_client::schema::Schema;
use td_mta_schema::map::{self, TableMap, Transform};

/// Rows a cursor fetches at a time.
pub const BATCH: u32 = 256;
/// Rows at a time from a table holding inline blob texts, of up to
/// 8.25 MiB each: what the session's 256 MiB result holds.
pub const BLOB_BATCH: u32 = 8;

/// Where a td-db column's value comes from.
#[derive(Clone, Copy, Debug)]
pub enum Src {
    /// One PostgreSQL column of the row's select list, by its transform.
    Col {
        at: usize,
        how: Transform,
        pg: &'static str,
    },
    /// `source_account` and `source_object` at `at` and `at + 1`,
    /// hashed as `map::source_ref_preimage`.
    SourceRef { at: usize },
    /// A merged chunk table's rows for this row, concatenated.
    Chunks {
        pg: &'static str,
        key: &'static [(&'static str, &'static str)],
        order: &'static str,
        bytes: &'static str,
    },
    /// A collapsed table's singleton key: true.
    Singleton,
    /// An array element's 0-based place.
    Ordinal,
    /// An array element; the array is at `at`.
    Element { at: usize },
    /// A derived table's column, computed.
    Derived,
}

/// The derived tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Derive {
    Threads,
    Counts,
}

/// What a td-db table is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A PostgreSQL table of its own.
    Kept,
    /// A PostgreSQL array column's elements, a row each.
    Elements,
    /// Every row of a PostgreSQL table reduced to one.
    Collapsed,
    /// Computed from other converted rows.
    Derived(Derive),
}

/// One td-db table's plan.
#[derive(Clone, Copy, Debug)]
pub struct Table {
    /// Its index among the schema's tables.
    pub t: u32,
    pub name: &'static str,
    /// The PostgreSQL table read; empty for a derived one.
    pub pg: &'static str,
    pub kind: Kind,
    pub n: usize,
    pub names: [&'static str; TABLE_COLUMNS],
    pub cols: [Src; TABLE_COLUMNS],
    pub types: [Column; TABLE_COLUMNS],
    /// The select list: PostgreSQL expressions, in order.
    pub select: [&'static str; TABLE_COLUMNS + 1],
    pub nselect: usize,
    /// The primary key: each part's column index and its column.
    pub key: [usize; KEY_COLUMNS],
    pub key_cols: [Column; KEY_COLUMNS],
    pub nkey: usize,
    pub batch: u32,
}

impl Table {
    pub fn names(&self) -> &[&'static str] {
        self.names.get(..self.n).unwrap_or_default()
    }

    pub fn cols(&self) -> &[Src] {
        self.cols.get(..self.n).unwrap_or_default()
    }

    pub fn types(&self) -> &[Column] {
        self.types.get(..self.n).unwrap_or_default()
    }

    pub fn key(&self) -> &[usize] {
        self.key.get(..self.nkey).unwrap_or_default()
    }

    pub fn key_cols(&self) -> &[Column] {
        self.key_cols.get(..self.nkey).unwrap_or_default()
    }

    /// The column named `name`.
    pub fn column(&self, name: &str) -> Option<usize> {
        self.names().iter().position(|n| *n == name)
    }

    /// The statement that reads its rows in primary key order, into `out`.
    pub fn sql(&self, out: &mut Text) -> Result<(), Error> {
        out.clear();
        out.put("SELECT ")?;
        for (i, e) in self.select.iter().take(self.nselect).enumerate() {
            if i > 0 {
                out.put(", ")?;
            }
            out.put(e)?;
        }
        out.put(" FROM ")?;
        out.put(self.pg)?;
        out.put(" ORDER BY ")?;
        match self.kind {
            Kind::Collapsed => out.put("version")?,
            Kind::Elements => {
                // The parent's key, the element's own columns before its
                // ordinal.
                let mut first = true;
                for (&j, kc) in self.key().iter().zip(self.key_cols()) {
                    match self.cols.get(j) {
                        Some(Src::Col { pg, .. }) => {
                            if !first {
                                out.put(", ")?;
                            }
                            out.put(pg)?;
                            if kc.descending {
                                out.put(" DESC")?;
                            }
                            first = false;
                        }
                        // The array's order is the ordinal's.
                        Some(Src::Ordinal) if kc.descending => {
                            return Err(Error::Plan("a descending ordinal"));
                        }
                        _ => {}
                    }
                }
            }
            Kind::Kept => {
                for (i, (&j, kc)) in self.key().iter().zip(self.key_cols()).enumerate() {
                    if i > 0 {
                        out.put(", ")?;
                    }
                    match self.cols.get(j) {
                        Some(Src::Col { pg, .. }) => {
                            out.put(pg)?;
                            if matches!(self.types.get(j).map(|c| c.ty), Some(Type::Text(_))) {
                                out.put(" COLLATE \"C\"")?;
                            }
                        }
                        Some(Src::SourceRef { .. }) => out.put(SOURCE_REF_SQL)?,
                        _ => return Err(Error::Plan("a key column no ordering reads")),
                    }
                    if kc.descending {
                        out.put(" DESC")?;
                    }
                }
            }
            Kind::Derived(_) => return Err(Error::Plan("a derived table's statement")),
        }
        Ok(())
    }
}

/// imports' key order in PostgreSQL: `map::source_ref_preimage`'s
/// SHA-256. The converter computes the same value itself and holds the
/// rows to ascending, so a difference refuses rather than misorders.
const SOURCE_REF_SQL: &str = "pg_catalog.sha256(\
     pg_catalog.int2send(pg_catalog.octet_length(source_account)::int2) || source_account || \
     pg_catalog.int2send(pg_catalog.octet_length(source_object)::int2) || source_object)";

/// A `timestamptz` crosses no wire here: its microseconds since the
/// Unix epoch, which the converter rounds up to milliseconds.
const LEASE_UNTIL_SQL: &str = "(pg_catalog.extract('epoch', lease_until) * 1000000)::int8";

const NONE: Src = Src::Derived;
const NO_COL: Column = Column::new(Type::Bool);

/// The plan of every td-db table, in the export's (name) order.
pub struct Plan {
    pub tables: BudgetVec<Table>,
}

fn find_kept(name: &str) -> Option<&'static TableMap> {
    map::TABLES
        .iter()
        .find(|m| matches!(m, TableMap::Kept { tdb, .. } if *tdb == name))
}

fn find_collapsed(name: &str) -> Option<&'static TableMap> {
    map::TABLES
        .iter()
        .find(|m| matches!(m, TableMap::Collapsed { into, .. } if *into == name))
}

/// The Kept table and its column whose `Elements` fill table `name`.
fn find_elements(name: &str) -> Option<(&'static TableMap, &'static map::Column)> {
    map::TABLES.iter().find_map(|m| match m {
        TableMap::Kept { columns, .. } => columns
            .iter()
            .find(|c| matches!(c.how, Transform::Elements { table, .. } if table == name))
            .map(|c| (m, c)),
        _ => None,
    })
}

fn merged_into(name: &str, column: &str) -> Option<&'static TableMap> {
    map::TABLES.iter().find(|m| {
        matches!(m, TableMap::Merged { into, column: c, .. } if *into == name && c.tdb == column)
    })
}

impl Plan {
    /// The plan of `s`, td-mta-schema's `SCHEMA`.
    pub fn new(s: &Schema<'static>, budget: &Budget) -> Result<Self, Error> {
        // Its one failure is the budget's.
        let order = td_db_server::exec::tables_in_order(s, budget).map_err(|_| Error::Memory)?;
        let mut tables = td_alloc::BudgetVec::with_capacity(budget, order.len())?;
        for &t in order.iter() {
            tables.try_push(table(s, t)?)?;
        }
        // Each mapped td-db name is a table of the schema.
        for m in map::TABLES {
            let named = match m {
                TableMap::Kept { tdb, columns, .. } => {
                    for c in columns.iter() {
                        if let Transform::Elements { table, .. } = c.how {
                            if s.table(table).is_none() {
                                return Err(Error::Plan("an Elements table the schema lacks"));
                            }
                        }
                    }
                    Some(*tdb)
                }
                TableMap::Merged { into, .. } | TableMap::Collapsed { into, .. } => Some(*into),
                TableMap::Transient { .. } | TableMap::Dropped { .. } => None,
            };
            if named.is_some_and(|n| s.table(n).is_none()) {
                return Err(Error::Plan("a mapped table the schema lacks"));
            }
        }
        Ok(Self { tables })
    }
}

fn table(s: &Schema<'static>, t: u32) -> Result<Table, Error> {
    let tbl = *s.tables().get(t as usize).ok_or(Error::Plan("a table"))?;
    let name = s.text(tbl.name);
    let mut p = Table {
        t,
        name,
        pg: "",
        kind: Kind::Kept,
        n: 0,
        names: [""; TABLE_COLUMNS],
        cols: [NONE; TABLE_COLUMNS],
        types: [NO_COL; TABLE_COLUMNS],
        select: [""; TABLE_COLUMNS + 1],
        nselect: 0,
        key: [0; KEY_COLUMNS],
        key_cols: [NO_COL; KEY_COLUMNS],
        nkey: 0,
        batch: BATCH,
    };
    for (j, c) in tbl.columns.ids().enumerate() {
        let col = s.columns().get(c as usize).ok_or(Error::Plan("a column"))?;
        *p.names.get_mut(j).ok_or(Error::Plan("columns"))? = s.text(col.name);
        *p.types.get_mut(j).ok_or(Error::Plan("columns"))? = Column {
            ty: col.ty,
            nullable: col.nullable,
            descending: false,
        };
        p.n = j + 1;
    }
    for (i, part) in tbl.primary.ids().enumerate() {
        let part = s.parts().get(part as usize).ok_or(Error::Plan("a key"))?;
        let j = tbl
            .columns
            .ids()
            .position(|c| c == part.column)
            .ok_or(Error::Plan("a key column"))?;
        let mut col = *p.types.get(j).ok_or(Error::Plan("a key column"))?;
        col.descending = part.desc;
        *p.key.get_mut(i).ok_or(Error::Plan("a key"))? = j;
        *p.key_cols.get_mut(i).ok_or(Error::Plan("a key"))? = col;
        p.nkey = i + 1;
    }
    if let Some(m) = find_kept(name) {
        kept(&mut p, m)?;
    } else if let Some(m) = find_collapsed(name) {
        collapsed(&mut p, m)?;
    } else if let Some((parent, column)) = find_elements(name) {
        elements(&mut p, parent, column)?;
    } else if map::DERIVED.iter().any(|d| d.tdb == name) {
        p.kind = Kind::Derived(match name {
            "mailbox_threads" => Derive::Threads,
            "mailbox_counts" => Derive::Counts,
            _ => return Err(Error::Plan("a derived table without a rule here")),
        });
    } else {
        return Err(Error::Plan("a td-db table no PostgreSQL table fills"));
    }
    let sources = usize::from(find_kept(name).is_some())
        + usize::from(find_collapsed(name).is_some())
        + usize::from(find_elements(name).is_some())
        + usize::from(map::DERIVED.iter().any(|d| d.tdb == name));
    if sources != 1 {
        return Err(Error::Plan("a td-db table with more than one source"));
    }
    Ok(p)
}

fn push_select(p: &mut Table, e: &'static str) -> Result<usize, Error> {
    let at = p.nselect;
    *p.select.get_mut(at).ok_or(Error::Plan("a select list"))? = e;
    p.nselect = at + 1;
    Ok(at)
}

fn kept(p: &mut Table, m: &'static TableMap) -> Result<(), Error> {
    let TableMap::Kept { pg, columns, .. } = *m else {
        return Err(Error::Plan("not a kept table"));
    };
    p.pg = pg;
    for c in columns.iter() {
        if matches!(c.how, Transform::Elements { .. }) {
            continue;
        }
        if p.column(c.tdb).is_none() {
            return Err(Error::Plan("a mapped column the td-db table lacks"));
        }
    }
    for j in 0..p.n {
        let cn = *p.names.get(j).ok_or(Error::Plan("a column"))?;
        let mapped = columns
            .iter()
            .find(|c| c.tdb == cn && !matches!(c.how, Transform::Elements { .. }));
        let src = match (mapped, merged_into(p.name, cn)) {
            (Some(c), None) => match c.how {
                Transform::SourceRef => {
                    let [a, o] = c.pg else {
                        return Err(Error::Plan("a source_ref of other than two columns"));
                    };
                    let at = push_select(p, a)?;
                    push_select(p, o)?;
                    Src::SourceRef { at }
                }
                Transform::Chunks => return Err(Error::Plan("chunks in a kept table")),
                how => {
                    let [pg] = c.pg else {
                        return Err(Error::Plan("a column of several PostgreSQL columns"));
                    };
                    let e = if matches!(how, Transform::Timestamptz) {
                        if *pg != "lease_until" {
                            return Err(Error::Plan("a timestamptz this plan does not read"));
                        }
                        LEASE_UNTIL_SQL
                    } else {
                        pg
                    };
                    if matches!(how, Transform::ToBlob | Transform::ToBlobOrNull) {
                        p.batch = BLOB_BATCH;
                    }
                    Src::Col {
                        at: push_select(p, e)?,
                        how,
                        pg,
                    }
                }
            },
            (
                None,
                Some(TableMap::Merged {
                    pg: chunks,
                    key,
                    order,
                    column,
                    ..
                }),
            ) => {
                let [bytes] = column.pg else {
                    return Err(Error::Plan("a chunk column of several columns"));
                };
                // The chunks are found by the parent's primary key.
                let parent: &[usize] = p.key();
                if key.len() != parent.len()
                    || key
                        .iter()
                        .zip(parent)
                        .any(|((_, pk), &j)| p.names.get(j) != Some(pk))
                {
                    return Err(Error::Plan("chunks keyed by other than the primary key"));
                }
                if p.column("length").is_none() {
                    return Err(Error::Plan("chunks in a table without a length"));
                }
                Src::Chunks {
                    pg: chunks,
                    key,
                    order,
                    bytes,
                }
            }
            _ => return Err(Error::Plan("a td-db column with no single source")),
        };
        *p.cols.get_mut(j).ok_or(Error::Plan("a column"))? = src;
    }
    // A blob is found again by its row's key: fixed bytes and integers,
    // 32 bytes at most (`blobs::Locator`).
    if p.types().iter().any(|c| c.ty == Type::Blob) {
        let mut len = 0usize;
        for c in p.key_cols() {
            len += match c.ty {
                Type::Bytes(n) if n <= 16 => usize::from(n),
                Type::U8 | Type::U16 | Type::U32 | Type::U64 => 8,
                _ => return Err(Error::Plan("a blob's row keyed by another type")),
            };
        }
        if len > 32 {
            return Err(Error::Plan("a blob's row key past 32 bytes"));
        }
    }
    Ok(())
}

fn collapsed(p: &mut Table, m: &'static TableMap) -> Result<(), Error> {
    let TableMap::Collapsed { pg, columns, .. } = *m else {
        return Err(Error::Plan("not a collapsed table"));
    };
    p.pg = pg;
    p.kind = Kind::Collapsed;
    for j in 0..p.n {
        let cn = *p.names.get(j).ok_or(Error::Plan("a column"))?;
        let src = if cn == "singleton" && p.key() == [j] {
            Src::Singleton
        } else {
            let c = columns
                .iter()
                .find(|c| c.tdb == cn)
                .ok_or(Error::Plan("a collapsed column with no source"))?;
            let [pg] = c.pg else {
                return Err(Error::Plan("a collapsed column of several columns"));
            };
            if !matches!(c.how, Transform::Same) {
                return Err(Error::Plan("a collapsed column transformed"));
            }
            Src::Col {
                at: push_select(p, pg)?,
                how: c.how,
                pg,
            }
        };
        *p.cols.get_mut(j).ok_or(Error::Plan("a column"))? = src;
    }
    Ok(())
}

fn elements(
    p: &mut Table,
    parent: &'static TableMap,
    column: &'static map::Column,
) -> Result<(), Error> {
    let (TableMap::Kept { pg, columns, .. }, Transform::Elements { ordinal, .. }) =
        (*parent, column.how)
    else {
        return Err(Error::Plan("not an elements column"));
    };
    let [array] = column.pg else {
        return Err(Error::Plan("an array of several columns"));
    };
    p.pg = pg;
    p.kind = Kind::Elements;
    // The row's primary key: the parent's columns of the same names,
    // then the ordinal.
    let mut array_at = None;
    for j in 0..p.n {
        let cn = *p.names.get(j).ok_or(Error::Plan("a column"))?;
        let src = if cn == ordinal {
            Src::Ordinal
        } else if cn == column.tdb {
            let at = match array_at {
                Some(at) => at,
                None => {
                    let at = push_select(p, array)?;
                    array_at = Some(at);
                    at
                }
            };
            Src::Element { at }
        } else {
            let c = columns
                .iter()
                .find(|c| c.tdb == cn && matches!(c.how, Transform::Same))
                .ok_or(Error::Plan("an element column the parent lacks"))?;
            let [pg] = c.pg else {
                return Err(Error::Plan("a parent column of several columns"));
            };
            Src::Col {
                at: push_select(p, pg)?,
                how: Transform::Same,
                pg,
            }
        };
        *p.cols.get_mut(j).ok_or(Error::Plan("a column"))? = src;
    }
    // Rows ordered by the parent's key then the ordinal: the key is the
    // parent's columns, then the ordinal, last.
    let last = p.key().last().copied();
    if last
        .and_then(|j| p.cols.get(j))
        .is_none_or(|c| !matches!(c, Src::Ordinal))
    {
        return Err(Error::Plan("an elements key not ending in its ordinal"));
    }
    if array_at.is_none() {
        return Err(Error::Plan("an elements table without its element"));
    }
    // The select list ends with the array; the key's parent columns
    // come first, in key order.
    Ok(())
}

/// What PostgreSQL type a mapped column must have, given its transform
/// and its td-db column's type.
fn expected(how: Transform, ty: Type) -> &'static [&'static str] {
    const INT: &[&str] = &["smallint", "integer", "bigint"];
    match how {
        Transform::Same => match ty {
            Type::Bytes(_) | Type::VarBytes(_) => &["bytea"],
            Type::Text(_) => &["text", "name"],
            Type::Bool => &["boolean"],
            _ => &[],
        },
        Transform::Seq | Transform::SourceRef | Transform::Chunks => &["bytea"],
        Transform::Int(_) | Transform::Bool => INT,
        Transform::Time => &["bigint"],
        Transform::Timestamptz => &["timestamp with time zone"],
        Transform::ToBlob | Transform::ToBlobOrNull => &["bytea", "text"],
        Transform::Elements { .. } => &["bytea[]"],
    }
}

/// The type a PostgreSQL column `pg` of map table `m` must have, `Some`
/// with no names for an omitted one, `None` for a column the mapping
/// does not know.
fn column_type(
    s: &Schema<'static>,
    m: &'static TableMap,
    pg: &str,
) -> Option<&'static [&'static str]> {
    let tdb_type = |table: &str, column: &str| -> Option<Type> {
        let t = s.tables().get(s.table(table)? as usize)?;
        t.columns.ids().find_map(|c| {
            let col = s.columns().get(c as usize)?;
            (s.text(col.name) == column).then_some(col.ty)
        })
    };
    match m {
        TableMap::Kept {
            tdb,
            columns,
            omitted,
            ..
        } => {
            if omitted.iter().any(|o| o.pg == pg) {
                return Some(&[]);
            }
            let c = columns.iter().find(|c| c.pg.contains(&pg))?;
            let ty = match c.how {
                // source_account and source_object are also kept as
                // themselves.
                Transform::SourceRef => Type::VarBytes(1),
                Transform::Elements { table, .. } => tdb_type(table, c.tdb)?,
                _ => tdb_type(tdb, c.tdb)?,
            };
            Some(expected(c.how, ty))
        }
        TableMap::Merged {
            key, order, column, ..
        } => {
            if key.iter().any(|(k, _)| *k == pg) {
                Some(&["bytea"])
            } else if *order == pg {
                Some(&["smallint", "integer", "bigint"])
            } else if column.pg.contains(&pg) {
                Some(&["bytea"])
            } else {
                None
            }
        }
        TableMap::Collapsed {
            into,
            columns,
            omitted,
            ..
        } => {
            if omitted.iter().any(|o| o.pg == pg) {
                return Some(&[]);
            }
            let c = columns.iter().find(|c| c.pg.contains(&pg))?;
            Some(expected(c.how, tdb_type(into, c.tdb)?))
        }
        TableMap::Transient { columns, .. } => columns
            .iter()
            .find_map(|(name, types)| (*name == pg && !types.is_empty()).then_some(*types)),
        TableMap::Dropped { .. } => None,
    }
}

/// The distinct PostgreSQL columns map table `m` names.
fn column_count(m: &'static TableMap) -> usize {
    let mut names: [&str; 2 * TABLE_COLUMNS] = [""; 2 * TABLE_COLUMNS];
    let mut n = 0usize;
    let mut add = |c: &'static str| {
        if !names.iter().take(n).any(|x| *x == c) {
            if let Some(d) = names.get_mut(n) {
                *d = c;
                n += 1;
            }
        }
    };
    match m {
        TableMap::Kept {
            columns, omitted, ..
        }
        | TableMap::Collapsed {
            columns, omitted, ..
        } => {
            for c in columns.iter() {
                for p in c.pg {
                    add(p);
                }
            }
            for o in omitted.iter() {
                add(o.pg);
            }
        }
        TableMap::Merged {
            key, order, column, ..
        } => {
            for (k, _) in key.iter() {
                add(k);
            }
            add(order);
            for p in column.pg {
                add(p);
            }
        }
        TableMap::Transient { columns, .. } => {
            for (name, _) in *columns {
                add(name);
            }
        }
        TableMap::Dropped { .. } => {}
    }
    n
}

/// Hold the PostgreSQL store's tables and columns to the mapping: every
/// base table of `td_mta` and `td_mta_service` a mapped one, none of the
/// dropped ones, each column one the mapping reads or omits, of the type
/// it expects, and every mapped table and column present. The service
/// schema, which td-mta's deployment makes, may be absent as a whole:
/// its tables then convert as empty.
pub fn check_source(src: &mut Source, s: &Schema<'static>, budget: &Budget) -> Result<bool, Error> {
    let n = map::TABLES.len();
    let mut seen = BudgetVec::filled(budget, n, 0usize)?;
    // The schema present, its tables must all be: a present but
    // incomplete service schema is refused, not read as absent.
    let service = src.service()?;
    let mut failed: Option<Error> = None;
    // A table of no columns still yields its row, the column null.
    src.query(
        "SELECT n.nspname || '.' || c.relname, a.attname, \
         pg_catalog.format_type(a.atttypid, a.atttypmod) \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
         AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE n.nspname IN ('td_mta', 'td_mta_service') AND c.relkind IN ('r', 'p') \
         ORDER BY 1, a.attnum",
        &[],
        &mut |r| {
            if failed.is_some() {
                return Ok(());
            }
            let bad = Error::Schema("a catalog row");
            let table: &str = r.get(0).map_err(|_| bad)?;
            let column: Option<&str> = r.get(1).map_err(|_| bad)?;
            let ty: Option<&str> = r.get(2).map_err(|_| bad)?;
            let Some(i) = map::TABLES.iter().position(|m| m.pg() == table) else {
                failed = Some(Error::Schema("a table the mapping does not know"));
                return Ok(());
            };
            let m = map::TABLES.get(i).ok_or(bad)?;
            if matches!(m, TableMap::Dropped { .. }) {
                // Refused below as present, not as a column unknown.
                if let Some(c) = seen.get_mut(i) {
                    *c += 1;
                }
                return Ok(());
            }
            // A mapped table of no columns: none counted, so refused
            // below as missing its columns.
            let (Some(column), Some(ty)) = (column, ty) else {
                return Ok(());
            };
            match column_type(s, m, column) {
                None => failed = Some(Error::Schema("a column the mapping does not know")),
                Some(want) if !want.is_empty() && !want.contains(&ty) => {
                    failed = Some(Error::Schema(
                        "a column of a type the mapping does not read",
                    ))
                }
                Some(_) => {
                    if let Some(c) = seen.get_mut(i) {
                        *c += 1;
                    }
                }
            }
            Ok(())
        },
    )?;
    if let Some(e) = failed {
        return Err(e);
    }
    for (m, &count) in map::TABLES.iter().zip(seen.iter()) {
        let optional = m.pg().starts_with("td_mta_service.") && !service;
        match m {
            TableMap::Dropped { .. } if count > 0 => {
                return Err(Error::Schema("a table the mapping drops is present"));
            }
            TableMap::Dropped { .. } => {}
            _ if optional && count == 0 => {}
            _ if count != column_count(m) => {
                return Err(Error::Schema("a mapped table or column is missing"));
            }
            _ => {}
        }
    }
    Ok(service)
}

/// Whether `t` is read from the service schema.
pub fn is_service(t: &Table) -> bool {
    t.pg.starts_with("td_mta_service.")
}

/// Read a column of `row` at select position `at` as an integer.
pub fn int_at(
    row: &td_postgres::RowRef<'_>,
    at: usize,
    t: &Table,
    j: usize,
) -> Result<Option<i64>, Error> {
    source::int(row, at, t.name, t.names.get(j).copied().unwrap_or(""))
}
