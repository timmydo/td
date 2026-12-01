//! Migration's classification (DESIGN.md §15, "Prepare"): how a new
//! validated schema differs from the store's active one, and whether
//! each difference is instant.
//!
//! [`classify`] matches the new schema's tables, columns and indexes to
//! the old ones by name and writes the match into the caller's slices;
//! it allocates nothing. Instant: new tables (with any indexes, checks
//! and foreign keys, since they are empty), new nullable or defaulted
//! columns after a table's existing ones, removed indexes, checks and
//! foreign keys, and any change of statements, roles, channels, aborts
//! and grants. Not online in this format ([`Refusal::Offline`]):
//! removing a table or a column, changing a column's type, nullability
//! or order, a primary key, a trigram index's scope or column, or the
//! default rows of an older format read. Differences that need a build
//! or a validation of existing rows ([`Refusal::Build`]): a new index,
//! `check` or foreign key on an existing table. Those come with the
//! maintenance builds, which are not built yet.
//!
//! The store's catalog keeps which row format added each column; it
//! gives that here as `since`, a format per old column, 0 for those
//! every row stores.

use super::{line_column, Expr, ExprKind, IndexKind, Name, Run, Schema, Table};

/// A table, index or column the old schema lacks.
pub const NEW: u32 = u32::MAX;

/// Why a migration is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not the next version of the same store.
    Lineage,
    /// Not online in this format: an export and import rewrites the
    /// store instead, or a new column copied by program.
    Offline,
    /// Needs a build or validation of existing rows by maintenance
    /// transactions, which are not built yet.
    Build,
}

/// A refused difference, at its place in the new source (the table
/// that lost something, for a removal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub kind: Refusal,
    pub offset: u32,
    pub line: u32,
    pub column: u32,
    pub message: &'static str,
}

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl core::error::Error for Refused {}

/// The caller's slices the match is written into: per new table, index
/// and column, the old one it continues, or [`NEW`].
pub struct Map<'m> {
    pub tables: &'m mut [u32],
    pub indexes: &'m mut [u32],
    pub columns: &'m mut [u32],
}

/// The instant differences found, counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub tables_added: u32,
    pub columns_added: u32,
    /// Indexes of new tables; an existing table gains none here.
    pub indexes_added: u32,
    pub indexes_removed: u32,
    pub checks_removed: u32,
    pub foreign_keys_removed: u32,
    pub statements_added: u32,
    pub statements_removed: u32,
    pub roles_added: u32,
    pub roles_removed: u32,
    pub channels_added: u32,
    pub channels_removed: u32,
}

impl Changes {
    /// Whether a counted difference was found; a statement's body or
    /// grants, an abort or a default changed are instant and uncounted.
    pub fn any(&self) -> bool {
        *self != Self::default()
    }
}

const BAD: &str = "a tree validation did not produce";

struct Ctx<'a, 'o, 'n> {
    old: &'a Schema<'o>,
    new: &'a Schema<'n>,
}

impl Ctx<'_, '_, '_> {
    fn refuse(&self, kind: Refusal, offset: u32, message: &'static str) -> Refused {
        let (line, column) = line_column(self.new.source(), offset);
        Refused {
            kind,
            offset,
            line,
            column,
            message,
        }
    }

    fn old_text(&self, n: Name) -> &[u8] {
        self.old.source().get(n.range()).unwrap_or_default()
    }

    fn new_text(&self, n: Name) -> &[u8] {
        self.new.source().get(n.range()).unwrap_or_default()
    }

    /// Whether old expression `a` and new `b` are the same tree: the
    /// same operators, literals spelled the same and names the same.
    /// Recursion is bounded by validation's height limit.
    fn same_expr(&self, a: u32, b: u32) -> bool {
        let (Some(x), Some(y)) = (
            self.old.exprs().get(a as usize),
            self.new.exprs().get(b as usize),
        ) else {
            return false;
        };
        self.same_kind(x, y)
    }

    fn same_name(&self, a: Name, b: Name) -> bool {
        self.old_text(a) == self.new_text(b)
    }

    fn same_opt_name(&self, a: Option<Name>, b: Option<Name>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => self.same_name(a, b),
            _ => false,
        }
    }

    fn same_opt(&self, a: Option<u32>, b: Option<u32>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(a), Some(b)) => self.same_expr(a, b),
            _ => false,
        }
    }

    fn same_list(&self, a: Run, b: Run) -> bool {
        if a.len != b.len {
            return false;
        }
        let xs = self.old.lists().get(a.range()).unwrap_or_default();
        let ys = self.new.lists().get(b.range()).unwrap_or_default();
        xs.len() == ys.len() && xs.iter().zip(ys).all(|(&x, &y)| self.same_expr(x, y))
    }

    fn same_kind(&self, x: &Expr, y: &Expr) -> bool {
        use ExprKind as K;
        match (x.kind, y.kind) {
            (K::Int(a), K::Int(b)) | (K::NegInt(a), K::NegInt(b)) => a == b,
            (K::Str(a), K::Str(b)) | (K::Bytes(a), K::Bytes(b)) | (K::Param(a), K::Param(b)) => {
                self.same_name(a, b)
            }
            (K::Bool(a), K::Bool(b)) => a == b,
            (K::Null, K::Null) | (K::Now, K::Now) | (K::Caller, K::Caller) => true,
            (
                K::Ref {
                    qualifier: qa,
                    name: na,
                },
                K::Ref {
                    qualifier: qb,
                    name: nb,
                },
            ) => self.same_opt_name(qa, qb) && self.same_name(na, nb),
            (K::Not(a), K::Not(b)) | (K::Len(a), K::Len(b)) => self.same_expr(a, b),
            (
                K::Binary {
                    op: oa,
                    left: la,
                    right: ra,
                },
                K::Binary {
                    op: ob,
                    left: lb,
                    right: rb,
                },
            ) => oa == ob && self.same_expr(la, lb) && self.same_expr(ra, rb),
            (
                K::IsNull {
                    operand: a,
                    negated: na,
                },
                K::IsNull {
                    operand: b,
                    negated: nb,
                },
            ) => na == nb && self.same_expr(a, b),
            (
                K::InList {
                    operand: a,
                    list: la,
                    negated: na,
                },
                K::InList {
                    operand: b,
                    list: lb,
                    negated: nb,
                },
            ) => na == nb && self.same_expr(a, b) && self.same_list(la, lb),
            (K::Row(a), K::Row(b)) | (K::Coalesce(a), K::Coalesce(b)) => self.same_list(a, b),
            (
                K::Case {
                    arms: aa,
                    otherwise: oa,
                },
                K::Case {
                    arms: ab,
                    otherwise: ob,
                },
            ) => self.same_list(aa, ab) && self.same_opt(oa, ob),
            // A row predicate takes no parameter array or subselect.
            _ => false,
        }
    }

    /// The old table named as new table `t` is.
    fn old_table(&self, t: u32) -> Option<u32> {
        let name = self.new.tables().get(t as usize)?.name;
        let n = self.new_text(name);
        self.old
            .tables()
            .iter()
            .position(|o| self.old_text(o.name) == n)
            .and_then(|i| u32::try_from(i).ok())
    }

    /// A key part's column name and order.
    fn same_parts(&self, a: Run, b: Run) -> bool {
        if a.len != b.len {
            return false;
        }
        let xs = self.old.parts().get(a.range()).unwrap_or_default();
        let ys = self.new.parts().get(b.range()).unwrap_or_default();
        xs.len() == ys.len()
            && xs
                .iter()
                .zip(ys)
                .all(|(x, y)| x.desc == y.desc && self.same_name(x.name, y.name))
    }

    /// Old foreign key `a` and new `b` constrain the same: their
    /// columns and the table they reference. A cascade's bound changes
    /// only what a delete does.
    fn same_fk(&self, a: u32, b: u32) -> bool {
        let (Some(x), Some(y)) = (
            self.old.foreign_keys().get(a as usize),
            self.new.foreign_keys().get(b as usize),
        ) else {
            return false;
        };
        self.same_name(x.table_name, y.table_name) && self.same_parts(x.columns, y.columns)
    }
}

/// How many of `b`'s names `a` lacks (added), and of `a`'s `b` lacks
/// (removed); `a` in the old schema, `b` in the new.
fn added_removed(old: &Schema<'_>, a: &[Name], new: &Schema<'_>, b: &[Name]) -> (u32, u32) {
    let lacks = |s: &Schema<'_>, xs: &[Name], t: &Schema<'_>, ys: &[Name]| {
        let n = xs
            .iter()
            .filter(|&&x| !ys.iter().any(|&y| t.text(y) == s.text(x)))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    (lacks(new, b, old, a), lacks(old, a, new, b))
}

/// [`added_removed`] over statement names.
fn statements(old: &Schema<'_>, new: &Schema<'_>) -> (u32, u32) {
    let lacks = |s: &Schema<'_>, t: &Schema<'_>| {
        let n = s
            .statements()
            .iter()
            .filter(|x| t.statement(s.text(x.name)).is_none())
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    (lacks(new, old), lacks(old, new))
}

/// Classify every difference of `new` from `old`, the store's active
/// schema, whose columns' row formats `since` gives (one per old
/// column). The match goes into `map`, whose slices hold one entry per
/// new table, index and column. The first difference that is not
/// instant refuses the migration.
pub fn classify(
    old: &Schema<'_>,
    since: &[u16],
    new: &Schema<'_>,
    map: Map<'_>,
) -> Result<Changes, Refused> {
    let cx = Ctx { old, new };
    let Map {
        tables,
        indexes,
        columns,
    } = map;
    let bad = cx.refuse(Refusal::Lineage, 0, BAD);
    if tables.len() != new.tables().len()
        || indexes.len() != new.indexes().len()
        || columns.len() != new.columns().len()
        || since.len() != old.columns().len()
    {
        return Err(cx.refuse(Refusal::Lineage, 0, "a map of another schema's size"));
    }
    if old.store() != new.store() {
        return Err(cx.refuse(Refusal::Lineage, 0, "another store's schema"));
    }
    if old.version().checked_add(1) != Some(new.version()) {
        return Err(cx.refuse(Refusal::Lineage, 0, "a migration declares the next version"));
    }
    tables.fill(NEW);
    indexes.fill(NEW);
    columns.fill(NEW);
    let mut ch = Changes::default();
    for (ti, t) in new.tables().iter().enumerate() {
        let Some(oi) = cx.old_table(u32::try_from(ti).map_err(|_| bad)?) else {
            ch.tables_added = ch.tables_added.saturating_add(1);
            ch.indexes_added = ch.indexes_added.saturating_add(t.indexes.len);
            continue;
        };
        *tables.get_mut(ti).ok_or(bad)? = oi;
        let o = *old.tables().get(oi as usize).ok_or(bad)?;
        table(&cx, since, &o, t, columns, indexes, &mut ch)?;
    }
    for o in old.tables() {
        let n = cx.old_text(o.name);
        if !new.tables().iter().any(|t| cx.new_text(t.name) == n) {
            return Err(cx.refuse(Refusal::Offline, 0, "removing a table is not online"));
        }
    }
    (ch.statements_added, ch.statements_removed) = statements(old, new);
    (ch.roles_added, ch.roles_removed) = added_removed(old, old.roles(), new, new.roles());
    (ch.channels_added, ch.channels_removed) =
        added_removed(old, old.channels(), new, new.channels());
    Ok(ch)
}

/// Old table `o` continued as new table `t`: its columns, primary key,
/// indexes, checks and foreign keys.
fn table(
    cx: &Ctx<'_, '_, '_>,
    since: &[u16],
    o: &Table,
    t: &Table,
    columns: &mut [u32],
    indexes: &mut [u32],
    ch: &mut Changes,
) -> Result<(), Refused> {
    let bad = cx.refuse(Refusal::Lineage, t.at, BAD);
    let (old, new) = (cx.old, cx.new);
    // Columns: every old one kept, in order, ahead of the new ones.
    let mut last: Option<u32> = None;
    let mut added = false;
    for c in t.columns.ids() {
        let col = new.columns().get(c as usize).ok_or(bad)?;
        let name = cx.new_text(col.name);
        let found = o.columns.ids().find(|&oc| {
            old.columns()
                .get(oc as usize)
                .is_some_and(|x| cx.old_text(x.name) == name)
        });
        let Some(oc) = found else {
            if !col.nullable && col.default.is_none() {
                return Err(cx.refuse(
                    Refusal::Offline,
                    col.name.at,
                    "a column added to a table is nullable or has a default",
                ));
            }
            added = true;
            ch.columns_added = ch.columns_added.saturating_add(1);
            continue;
        };
        if added || last.is_some_and(|l| oc <= l) {
            return Err(cx.refuse(
                Refusal::Offline,
                col.name.at,
                "a table's columns keep their order, new ones last",
            ));
        }
        last = Some(oc);
        let ocol = old.columns().get(oc as usize).ok_or(bad)?;
        if ocol.ty != col.ty {
            return Err(cx.refuse(
                Refusal::Offline,
                col.name.at,
                "changing a column's type is not online",
            ));
        }
        if ocol.nullable != col.nullable {
            return Err(cx.refuse(
                Refusal::Offline,
                col.name.at,
                "changing a column's nullability is not online",
            ));
        }
        let added_later = since.get(oc as usize).is_some_and(|&f| f > 0);
        if added_later && !cx.same_opt(ocol.default, col.default) {
            return Err(cx.refuse(
                Refusal::Offline,
                col.name.at,
                "a column a migration added keeps the default older rows read",
            ));
        }
        *columns.get_mut(c as usize).ok_or(bad)? = oc;
    }
    if t.columns.len.saturating_sub(ch_added_in(columns, t)) != o.columns.len {
        return Err(cx.refuse(Refusal::Offline, t.at, "removing a column is not online"));
    }
    if !cx.same_parts(o.primary, t.primary) {
        return Err(cx.refuse(
            Refusal::Offline,
            t.at,
            "changing a primary key is not online",
        ));
    }
    // Indexes, by name within the table.
    for i in t.indexes.ids() {
        let ix = new.indexes().get(i as usize).ok_or(bad)?;
        let name = cx.new_text(ix.name);
        let found = o.indexes.ids().find(|&oi| {
            old.indexes()
                .get(oi as usize)
                .is_some_and(|x| cx.old_text(x.name) == name)
        });
        let Some(oi) = found else {
            return Err(cx.refuse(
                Refusal::Build,
                ix.at,
                "a new index on an existing table is built by maintenance, not built yet",
            ));
        };
        let ox = old.indexes().get(oi as usize).ok_or(bad)?;
        let same = ox.kind == ix.kind
            && cx.same_parts(ox.parts, ix.parts)
            && cx.same_opt(ox.filter, ix.filter)
            && (ix.kind != IndexKind::Trigram || cx.same_name(ox.indexed.name, ix.indexed.name));
        if !same {
            return Err(
                if ix.kind == IndexKind::Trigram || ox.kind == IndexKind::Trigram {
                    cx.refuse(
                        Refusal::Offline,
                        ix.at,
                        "changing a trigram index's scope or column is not online",
                    )
                } else {
                    cx.refuse(
                        Refusal::Build,
                        ix.at,
                        "a changed index is built anew by maintenance, not built yet",
                    )
                },
            );
        }
        *indexes.get_mut(i as usize).ok_or(bad)? = oi;
    }
    let kept = t
        .indexes
        .ids()
        .filter(|&i| indexes.get(i as usize).is_some_and(|&x| x != NEW))
        .count();
    let removed = (o.indexes.len as usize).saturating_sub(kept);
    ch.indexes_removed = ch
        .indexes_removed
        .saturating_add(u32::try_from(removed).unwrap_or(u32::MAX));
    // Checks: each new one an old one's; the old ones not kept go.
    for k in t.checks.ids() {
        let check = new.checks().get(k as usize).ok_or(bad)?;
        let kept = o.checks.ids().any(|ok| {
            old.checks()
                .get(ok as usize)
                .is_some_and(|x| cx.same_expr(x.expr, check.expr))
        });
        if !kept {
            return Err(cx.refuse(
                Refusal::Build,
                check.at,
                "a new check on an existing table is validated by maintenance, not built yet",
            ));
        }
    }
    let gone = o
        .checks
        .ids()
        .filter(|&ok| {
            let Some(x) = old.checks().get(ok as usize) else {
                return false;
            };
            !t.checks.ids().any(|k| {
                new.checks()
                    .get(k as usize)
                    .is_some_and(|c| cx.same_expr(x.expr, c.expr))
            })
        })
        .count();
    ch.checks_removed = ch
        .checks_removed
        .saturating_add(u32::try_from(gone).unwrap_or(u32::MAX));
    // Foreign keys: each new one an old one's.
    for f in t.foreign.ids() {
        if !o.foreign.ids().any(|of| cx.same_fk(of, f)) {
            let at = new.foreign_keys().get(f as usize).map_or(t.at, |x| x.at);
            return Err(cx.refuse(
                Refusal::Build,
                at,
                "a new foreign key on an existing table is validated by maintenance, not built yet",
            ));
        }
    }
    let gone = o
        .foreign
        .ids()
        .filter(|&of| !t.foreign.ids().any(|f| cx.same_fk(of, f)))
        .count();
    ch.foreign_keys_removed = ch
        .foreign_keys_removed
        .saturating_add(u32::try_from(gone).unwrap_or(u32::MAX));
    Ok(())
}

/// Columns of new table `t` the old schema lacks, as matched so far.
fn ch_added_in(columns: &[u32], t: &Table) -> u32 {
    let n = t
        .columns
        .ids()
        .filter(|&c| columns.get(c as usize).is_none_or(|&x| x == NEW))
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests;
