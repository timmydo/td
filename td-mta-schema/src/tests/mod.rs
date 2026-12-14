//! `mail.tdb` compiles and plans as the server's `create` does, and the
//! mapping covers both schemas: td-mta's PostgreSQL migrations, read
//! from td-mta's sources at schema [`SOURCE_VERSION`] and replayed into
//! a model (tables, columns, defaults, named checks, keys, indexes,
//! cascades), and the validated td-db tree.

mod accounts;
mod counters;
mod derived;
mod exec;
mod hard;
mod jmap;
mod lifecycle;
mod limits;
mod queue;
mod recovery;
mod replica;
mod service;
mod statements;

use super::map::{
    TableMap, Transform, Why, Width, ADDED_INDEXES, DERIVED, EXPLICIT_CASCADES, TABLES, UNCARRIED,
    WIDENED,
};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use td_alloc::Budget;
use td_db_client::schema::{IndexKind, Schema, Table};
use td_db_plan::Plans;
use td_db_types::{Type, KEY_MAX, ROW_MAX};

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}

fn parsed(budget: &Budget) -> Schema<'static> {
    match Schema::parse(SCHEMA.as_bytes(), budget) {
        Ok(s) => s,
        Err(e) => panic!("mail.tdb:{e} ({:?})", e.kind),
    }
}

#[test]
fn schema_parses_and_plans() {
    let budget = budget();
    let s = parsed(&budget);
    if let Err(e) = Plans::new(&s, &budget) {
        panic!("mail.tdb does not plan: {e}");
    }
    assert_eq!(s.store(), "mail");
    assert_eq!(s.version(), 1);
    assert!(s.table("route_owner_receipts").is_none());
    assert_eq!(s.tables().len(), 64);
}

// ---- tokens: both schemas' expressions compare as token strings -------

/// `s` as lowercase tokens: names, numbers, quoted strings, `( ) ,`
/// and operators, `<>` as `!=`, `pg_catalog.` dropped.
fn tokens(s: &str) -> Vec<String> {
    let s = s.replace("pg_catalog.", "");
    let b: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let c = b[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            let mut j = i + 1;
            while b[j] != '\'' || b.get(j + 1) == Some(&'\'') {
                j += if b[j] == '\'' { 2 } else { 1 };
            }
            out.push(b[i..=j].iter().collect());
            i = j + 1;
        } else if c.is_ascii_alphanumeric() || c == '_' {
            let mut j = i;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == '_') {
                j += 1;
            }
            out.push(b[i..j].iter().collect::<String>().to_ascii_lowercase());
            i = j;
        } else {
            let two: String = b[i..(i + 2).min(b.len())].iter().collect();
            if ["<=", ">=", "<>", "!="].contains(&two.as_str()) {
                out.push(if two == "<>" { "!=".into() } else { two });
                i += 2;
            } else {
                out.push(c.to_string());
                i += 1;
            }
        }
    }
    out
}

fn canon(s: &str) -> String {
    tokens(s).join(" ")
}

/// Without parentheses that enclose the whole.
fn strip_outer(t: &[String]) -> Vec<String> {
    let mut t = t.to_vec();
    loop {
        if t.first().map(String::as_str) != Some("(") || t.last().map(String::as_str) != Some(")") {
            return t;
        }
        let mut depth = 0;
        for (i, x) in t.iter().enumerate() {
            match x.as_str() {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if depth == 0 && i + 1 < t.len() {
                return t;
            }
        }
        t = t[1..t.len() - 1].to_vec();
    }
}

/// The conjuncts of `t`: split at `and` outside parentheses, a
/// `between`'s own `and` kept.
fn conjuncts(t: &[String]) -> Vec<Vec<String>> {
    let t = strip_outer(t);
    let (mut out, mut cur, mut depth, mut between) = (Vec::new(), Vec::new(), 0, false);
    for x in t {
        match x.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            "between" if depth == 0 => between = true,
            "and" if depth == 0 && between => between = false,
            "and" if depth == 0 => {
                out.push(strip_outer(&cur));
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(x);
    }
    out.push(strip_outer(&cur));
    out
}

// ---- td-db's side ----------------------------------------------------

struct TdbColumn {
    name: String,
    ty: Type,
    nullable: bool,
    /// The default's tokens.
    default: Option<String>,
}

struct TdbIndex {
    name: String,
    kind: IndexKind,
    /// The partial index's predicate's tokens.
    filter: Option<String>,
    columns: Vec<(String, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Fk {
    columns: Vec<String>,
    parent: String,
    cascade: u32,
}

struct TdbTable {
    columns: Vec<TdbColumn>,
    primary: Vec<String>,
    foreign: Vec<Fk>,
    indexes: Vec<TdbIndex>,
    /// Each check's expression, as tokens.
    checks: Vec<String>,
}

impl TdbTable {
    fn column(&self, name: &str) -> Option<&TdbColumn> {
        self.columns.iter().find(|c| c.name == name)
    }
}

/// The declaration item starting at byte `at`: up to its `,` or `}`
/// outside parentheses and quotes.
fn item(src: &str, at: usize) -> &str {
    let (mut depth, mut quote) = (0, false);
    for (i, ch) in src[at..].char_indices() {
        match ch {
            '\'' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => depth -= 1,
            ',' | '}' if !quote && depth == 0 => return &src[at..at + i],
            _ => {}
        }
    }
    &src[at..]
}

/// The tokens after the top-level word `word` of `t`.
fn after_word(t: &[String], word: &str) -> Option<String> {
    let mut depth = 0;
    for (i, x) in t.iter().enumerate() {
        match x.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            w if w == word && depth == 0 => return Some(t[i + 1..].join(" ")),
            _ => {}
        }
    }
    None
}

fn tdb_tables(s: &Schema<'_>) -> BTreeMap<String, TdbTable> {
    let src = SCHEMA;
    let column_name = |i: u32| s.text(s.columns()[i as usize].name).to_string();
    let parts = |run: td_db_client::schema::Run| -> Vec<(String, bool)> {
        s.parts()[run.range()]
            .iter()
            .map(|p| (column_name(p.column), p.desc))
            .collect()
    };
    let mut out = BTreeMap::new();
    for t in s.tables() {
        // A derived table has no PostgreSQL source to hold it to.
        if DERIVED.iter().any(|d| d.tdb == s.text(t.name)) {
            continue;
        }
        let table = TdbTable {
            columns: s.columns()[t.columns.range()]
                .iter()
                .map(|c| TdbColumn {
                    name: s.text(c.name).to_string(),
                    ty: c.ty,
                    nullable: c.nullable,
                    default: c.default.and_then(|_| {
                        after_word(&tokens(item(src, c.name.at as usize)), "default")
                    }),
                })
                .collect(),
            primary: parts(t.primary).into_iter().map(|(n, _)| n).collect(),
            foreign: s.foreign_keys()[t.foreign.range()]
                .iter()
                .map(|f| Fk {
                    columns: parts(f.columns).into_iter().map(|(n, _)| n).collect(),
                    parent: s.text(s.tables()[f.table as usize].name).to_string(),
                    cascade: f.cascade,
                })
                .collect(),
            indexes: s.indexes()[t.indexes.range()]
                .iter()
                .map(|ix| {
                    let mut columns = parts(ix.parts);
                    if ix.kind == IndexKind::Trigram {
                        columns.push((column_name(ix.indexed.column), false));
                    }
                    let filter = ix.filter.map(|_| {
                        after_word(&tokens(item(src, ix.name.at as usize)), "where").unwrap()
                    });
                    TdbIndex {
                        name: s.text(ix.name).to_string(),
                        kind: ix.kind,
                        filter,
                        columns,
                    }
                })
                .collect(),
            checks: s.checks()[t.checks.range()]
                .iter()
                .map(|c| {
                    let text = item(src, c.at as usize);
                    let t = tokens(text);
                    assert_eq!(t[0], "check");
                    strip_outer(&t[1..]).join(" ")
                })
                .collect(),
        };
        out.insert(s.text(t.name).to_string(), table);
    }
    out
}

// ---- PostgreSQL's side -----------------------------------------------

/// td-mta's migration ledger, whose list and version the model reads.
const LEDGER: &str = include_str!("../../../td-mta/src/postgres_schema.rs");

/// Each migration file the ledger names, by literal path so the
/// builder's reader graph sees exactly the td-mta files these tests
/// read. The ledger and this table must name the same files.
const MIGRATION_FILES: &[(&str, &str)] = &[
    (
        "postgres_schema.sql",
        include_str!("../../../td-mta/src/postgres_schema.sql"),
    ),
    (
        "postgres_materials.sql",
        include_str!("../../../td-mta/src/postgres_materials.sql"),
    ),
    (
        "postgres_mail.sql",
        include_str!("../../../td-mta/src/postgres_mail.sql"),
    ),
    (
        "postgres_devices.sql",
        include_str!("../../../td-mta/src/postgres_devices.sql"),
    ),
    (
        "postgres_configuration.sql",
        include_str!("../../../td-mta/src/postgres_configuration.sql"),
    ),
    (
        "postgres_accounts.sql",
        include_str!("../../../td-mta/src/postgres_accounts.sql"),
    ),
    (
        "postgres_selection.sql",
        include_str!("../../../td-mta/src/postgres_selection.sql"),
    ),
    (
        "postgres_flags.sql",
        include_str!("../../../td-mta/src/postgres_flags.sql"),
    ),
    (
        "postgres_flag_batches.sql",
        include_str!("../../../td-mta/src/postgres_flag_batches.sql"),
    ),
    (
        "postgres_uploads.sql",
        include_str!("../../../td-mta/src/postgres_uploads.sql"),
    ),
    (
        "postgres_drafts.sql",
        include_str!("../../../td-mta/src/postgres_drafts.sql"),
    ),
    (
        "postgres_mailbox_create.sql",
        include_str!("../../../td-mta/src/postgres_mailbox_create.sql"),
    ),
    (
        "postgres_receiving.sql",
        include_str!("../../../td-mta/src/postgres_receiving.sql"),
    ),
    (
        "postgres_submissions.sql",
        include_str!("../../../td-mta/src/postgres_submissions.sql"),
    ),
    (
        "postgres_submission_routes.sql",
        include_str!("../../../td-mta/src/postgres_submission_routes.sql"),
    ),
    (
        "postgres_route_owners.sql",
        include_str!("../../../td-mta/src/postgres_route_owners.sql"),
    ),
    (
        "postgres_attempts.sql",
        include_str!("../../../td-mta/src/postgres_attempts.sql"),
    ),
    (
        "postgres_attempt_recovery.sql",
        include_str!("../../../td-mta/src/postgres_attempt_recovery.sql"),
    ),
    (
        "postgres_attempt_phases.sql",
        include_str!("../../../td-mta/src/postgres_attempt_phases.sql"),
    ),
    (
        "postgres_attempt_acceptance.sql",
        include_str!("../../../td-mta/src/postgres_attempt_acceptance.sql"),
    ),
    (
        "postgres_attempt_refusal.sql",
        include_str!("../../../td-mta/src/postgres_attempt_refusal.sql"),
    ),
    (
        "postgres_attempt_rcpt.sql",
        include_str!("../../../td-mta/src/postgres_attempt_rcpt.sql"),
    ),
    (
        "postgres_attempt_command.sql",
        include_str!("../../../td-mta/src/postgres_attempt_command.sql"),
    ),
    (
        "postgres_queue_expiry.sql",
        include_str!("../../../td-mta/src/postgres_queue_expiry.sql"),
    ),
    (
        "postgres_route_health.sql",
        include_str!("../../../td-mta/src/postgres_route_health.sql"),
    ),
    (
        "postgres_submission_cancel.sql",
        include_str!("../../../td-mta/src/postgres_submission_cancel.sql"),
    ),
    (
        "postgres_final_capacity.sql",
        include_str!("../../../td-mta/src/postgres_final_capacity.sql"),
    ),
    (
        "postgres_runtime_barrier.sql",
        include_str!("../../../td-mta/src/postgres_runtime_barrier.sql"),
    ),
    (
        "postgres_logs.sql",
        include_str!("../../../td-mta/src/postgres_logs.sql"),
    ),
    (
        "postgres_acme.sql",
        include_str!("../../../td-mta/src/postgres_acme.sql"),
    ),
    (
        "postgres_recovery.sql",
        include_str!("../../../td-mta/src/postgres_recovery.sql"),
    ),
    (
        "postgres_legacy_bodies.sql",
        include_str!("../../../td-mta/src/postgres_legacy_bodies.sql"),
    ),
    (
        "postgres_summaries.sql",
        include_str!("../../../td-mta/src/postgres_summaries.sql"),
    ),
    (
        "postgres_mime_evidence.sql",
        include_str!("../../../td-mta/src/postgres_mime_evidence.sql"),
    ),
    (
        "postgres_search.sql",
        include_str!("../../../td-mta/src/postgres_search.sql"),
    ),
    (
        "postgres_replica_source.sql",
        include_str!("../../../td-mta/src/postgres_replica_source.sql"),
    ),
    (
        "postgres_replica_progress.sql",
        include_str!("../../../td-mta/src/postgres_replica_progress.sql"),
    ),
    (
        "postgres_replica_effects.sql",
        include_str!("../../../td-mta/src/postgres_replica_effects.sql"),
    ),
    (
        "postgres_replica_mailboxes.sql",
        include_str!("../../../td-mta/src/postgres_replica_mailboxes.sql"),
    ),
    (
        "postgres_search_index.sql",
        include_str!("../../../td-mta/src/postgres_search_index.sql"),
    ),
    (
        "postgres_receipt_stamps.sql",
        include_str!("../../../td-mta/src/postgres_receipt_stamps.sql"),
    ),
    (
        "postgres_retry_floor.sql",
        include_str!("../../../td-mta/src/postgres_retry_floor.sql"),
    ),
    (
        "postgres_replica_retention.sql",
        include_str!("../../../td-mta/src/postgres_replica_retention.sql"),
    ),
    (
        "postgres_email_received_order.sql",
        include_str!("../../../td-mta/src/postgres_email_received_order.sql"),
    ),
    (
        "postgres_sender_authentication.sql",
        include_str!("../../../td-mta/src/postgres_sender_authentication.sql"),
    ),
];

/// The service schema, created outside the ledger.
const SERVICE: &str = include_str!("../../../td-mta/src/postgres_service_materials.sql");

#[derive(Clone, Debug)]
struct PgColumn {
    name: String,
    /// The type's first word, `pg_catalog.` removed.
    ty: String,
    nullable: bool,
    /// The default's tokens, while the column has one.
    default: Option<String>,
}

#[derive(Clone, Debug)]
struct PgIndex {
    name: String,
    unique: bool,
    trigram: bool,
    filter: Option<String>,
    columns: Vec<(String, bool)>,
}

#[derive(Clone, Debug)]
struct PgFk {
    columns: Vec<String>,
    parent: String,
    cascade: bool,
}

#[derive(Clone, Debug, Default)]
struct PgTable {
    short: String,
    columns: Vec<PgColumn>,
    primary: Vec<String>,
    foreign: Vec<PgFk>,
    indexes: Vec<PgIndex>,
    /// Each check by the name PostgreSQL gives it, with its expression.
    checks: Vec<(String, String)>,
    /// Every definition and ALTER of the table, whitespace collapsed.
    text: String,
}

impl PgTable {
    fn column(&self, name: &str) -> Option<&PgColumn> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// The columns an expression reads.
    fn vars(&self, expr: &str) -> BTreeSet<String> {
        let t = tokens(expr);
        t.iter()
            .enumerate()
            .filter(|(i, x)| {
                self.column(x).is_some() && t.get(i + 1).map(String::as_str) != Some("(")
            })
            .map(|(_, x)| x.clone())
            .collect()
    }

    /// The conjuncts of the live checks, after every ALTER, that read
    /// `name` alone: the column's own bounds, as tokens.
    fn own(&self, name: &str) -> String {
        let mut out = Vec::new();
        for (_, c) in &self.checks {
            for a in conjuncts(&tokens(c)) {
                let a = a.join(" ");
                let vars = self.vars(&a);
                if vars.len() == 1 && vars.contains(name) {
                    out.push(format!("( {a} )"));
                }
            }
        }
        out.join(" and ")
    }

    /// Name a new check as PostgreSQL does: `<table>_<column>_check`
    /// when it reads one column, else `<table>_check`, then numbered
    /// from 1 past a name in use.
    fn add_check(&mut self, name: Option<&str>, expr: &str) {
        let name = match name {
            Some(n) => n.to_string(),
            None => {
                let vars = self.vars(expr);
                let base = match vars.iter().next() {
                    Some(v) if vars.len() == 1 => format!("{}_{v}_check", self.short),
                    _ => format!("{}_check", self.short),
                };
                let mut name = base.clone();
                let mut pass = 0;
                while self.checks.iter().any(|(n, _)| *n == name) {
                    pass += 1;
                    name = format!("{base}{pass}");
                }
                name
            }
        };
        assert!(!self.checks.iter().any(|(n, _)| *n == name), "{name} twice");
        self.checks.push((name, collapse(expr)));
    }
}

#[derive(Default)]
struct Pg {
    /// The tables alive after the last migration.
    tables: BTreeMap<String, PgTable>,
    /// Every table any migration created.
    created: Vec<String>,
    migrations: usize,
    version: u32,
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// SQL without its `--` comments, split into statements at `;` outside
/// quotes, `$$` bodies and parentheses.
fn statements(sql: &str) -> Vec<String> {
    let text: String = sql
        .lines()
        .map(|l| match l.find("--") {
            Some(i) => &l[..i],
            None => l,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (mut out, mut cur) = (Vec::new(), String::new());
    let (mut quote, mut dollar, mut depth) = (false, false, 0i32);
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let ch = b[i] as char;
        if !quote && ch == '$' && b.get(i + 1) == Some(&b'$') {
            dollar = !dollar;
            cur.push_str("$$");
            i += 2;
            continue;
        }
        if !dollar && ch == '\'' {
            quote = !quote;
        }
        if !quote && !dollar {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                ';' if depth == 0 => {
                    out.push(collapse(&cur));
                    cur.clear();
                    i += 1;
                    continue;
                }
                _ => {}
            }
        }
        cur.push(ch);
        i += 1;
    }
    if !collapse(&cur).is_empty() {
        out.push(collapse(&cur));
    }
    out
}

/// `s` split at commas outside parentheses and quotes.
fn top_level(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut depth, mut quote) = (Vec::new(), String::new(), 0i32, false);
    for ch in s.chars() {
        match ch {
            '\'' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => depth -= 1,
            ',' if !quote && depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// The text inside the parentheses opening at `open`.
fn inside(s: &str, open: usize) -> &str {
    let mut depth = 0;
    for (i, ch) in s[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &s[open + 1..open + i];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced: {s}")
}

/// `s` without its `CHECK (..)` expressions and quoted strings, so a
/// check's `IS NOT NULL` is not read as the column's.
fn without_checks(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find("CHECK") {
        out.push_str(&rest[..at]);
        let open = at + rest[at..].find('(').unwrap();
        let body = inside(rest, open);
        rest = &rest[open + body.len() + 2..];
    }
    out.push_str(rest);
    out.split('\'').step_by(2).collect()
}

fn names(list: &str) -> Vec<String> {
    list.split(',').map(|n| n.trim().to_string()).collect()
}

/// `td_mta.x(` or `td_mta.x (` at the start of `s`: the name.
fn table_name(s: &str) -> String {
    s.split(|c: char| c == '(' || c.is_whitespace())
        .next()
        .unwrap()
        .to_string()
}

/// A foreign key's parent, and whether it cascades: the only
/// referential action the model reads.
fn references(item: &str) -> Option<(String, bool)> {
    let at = item.find("REFERENCES ")?;
    let bare = without_checks(item);
    assert!(!bare.contains("ON UPDATE"), "an ON UPDATE action: {item}");
    let cascades = bare.matches("ON DELETE CASCADE").count();
    assert_eq!(
        bare.matches("ON DELETE").count(),
        cascades,
        "an ON DELETE action other than CASCADE: {item}"
    );
    Some((table_name(&item[at + "REFERENCES ".len()..]), cascades > 0))
}

/// Every `CHECK (..)` expression of `item`, in order.
fn checks_in(item: &str) -> Vec<String> {
    let (mut out, mut rest) = (Vec::new(), item);
    while let Some(at) = rest.find("CHECK") {
        let open = at + rest[at..].find('(').unwrap();
        let body = inside(rest, open);
        out.push(body.to_string());
        rest = &rest[open + body.len() + 2..];
    }
    out
}

/// A column definition; its checks returned for naming.
fn column(item: &str, t: &mut PgTable) -> Vec<String> {
    let mut words = item.split_whitespace();
    let name = words.next().unwrap().to_string();
    let ty = words
        .next()
        .unwrap()
        .trim_start_matches("pg_catalog.")
        .to_string();
    let bare = without_checks(item);
    if bare.contains("PRIMARY KEY") {
        t.primary = vec![name.clone()];
    }
    if let Some((parent, cascade)) = references(item) {
        t.foreign.push(PgFk {
            columns: vec![name.clone()],
            parent,
            cascade,
        });
    }
    if bare.split_whitespace().any(|w| w == "UNIQUE") {
        t.indexes.push(PgIndex {
            name: format!("{}_{name}_key", t.short),
            unique: true,
            trigram: false,
            filter: None,
            columns: vec![(name.clone(), false)],
        });
    }
    let default = item.find(" DEFAULT ").map(|at| {
        let rest = &item[at + " DEFAULT ".len()..];
        let end = [" CHECK", " REFERENCES", " NOT NULL", " PRIMARY", " UNIQUE"]
            .iter()
            .filter_map(|k| rest.find(k))
            .min()
            .unwrap_or(rest.len());
        canon(&rest[..end])
    });
    let nullable = !bare.contains("NOT NULL") && !bare.contains("PRIMARY KEY");
    t.columns.push(PgColumn {
        name,
        ty,
        nullable,
        default,
    });
    checks_in(item)
}

fn create_table(pg: &mut Pg, stmt: &str) {
    let rest = &stmt["CREATE TABLE ".len()..];
    let name = table_name(rest);
    let open = stmt.find('(').unwrap();
    let body = inside(stmt, open);
    // Only storage parameters may follow the columns.
    let tail = stmt[open + body.len() + 2..].trim();
    let with = tail
        .strip_prefix("WITH ")
        .is_some_and(|w| w.starts_with('(') && inside(w, 0).len() + 2 == w.len());
    assert!(
        tail.is_empty() || with,
        "{name}: `{tail}` after its columns"
    );
    let mut t = PgTable {
        short: name.rsplit('.').next().unwrap().to_string(),
        text: collapse(body),
        ..PgTable::default()
    };
    // Checks in declaration order, named once every column is known.
    let mut checks = Vec::new();
    for item in top_level(body) {
        let head = item
            .split(|c: char| c == '(' || c.is_whitespace())
            .next()
            .unwrap();
        match head {
            "CHECK" => checks.push(inside(&item, item.find('(').unwrap()).to_string()),
            "PRIMARY" => t.primary = names(inside(&item, item.find('(').unwrap())),
            "FOREIGN" => {
                let columns = names(inside(&item, item.find('(').unwrap()));
                let (parent, cascade) = references(&item).unwrap();
                t.foreign.push(PgFk {
                    columns,
                    parent,
                    cascade,
                });
            }
            "UNIQUE" => {
                let cols = names(inside(&item, item.find('(').unwrap()));
                t.indexes.push(PgIndex {
                    name: format!("{}_{}_key", t.short, cols.join("_")),
                    unique: true,
                    trigram: false,
                    filter: None,
                    columns: cols.into_iter().map(|c| (c, false)).collect(),
                });
            }
            _ => checks.extend(column(&item, &mut t)),
        }
    }
    for c in &checks {
        t.add_check(None, c);
    }
    for c in &mut t.columns {
        if t.primary.contains(&c.name) {
            c.nullable = false;
        }
    }
    pg.created.push(name.clone());
    assert!(pg.tables.insert(name, t).is_none());
}

fn alter_table(pg: &mut Pg, stmt: &str) {
    let rest = &stmt["ALTER TABLE ".len()..];
    let name = table_name(rest);
    let actions = &rest[name.len()..];
    let t = pg.tables.get_mut(&name).unwrap();
    t.text.push(' ');
    t.text.push_str(actions.trim());
    for action in top_level(actions) {
        let words: Vec<&str> = action.split_whitespace().collect();
        match words.as_slice() {
            ["ADD", "COLUMN", ..] => {
                for check in column(&action["ADD COLUMN ".len()..], t) {
                    t.add_check(None, &check);
                }
            }
            ["ALTER", "COLUMN", col, "DROP", "NOT", "NULL"] => {
                t.columns
                    .iter_mut()
                    .find(|c| c.name == *col)
                    .unwrap()
                    .nullable = true;
            }
            ["ALTER", "COLUMN", col, "DROP", "DEFAULT"] => {
                t.columns
                    .iter_mut()
                    .find(|c| c.name == *col)
                    .unwrap()
                    .default = None;
            }
            ["DROP", "CONSTRAINT", n] => {
                let before = t.checks.len();
                t.checks.retain(|(name, _)| name.as_str() != *n);
                assert_eq!(t.checks.len() + 1, before, "{name}: no constraint {n}");
            }
            ["ADD", "CONSTRAINT", n, ..] => {
                assert!(action.contains(" CHECK"), "{name}: {action}");
                let check = inside(&action, action.find('(').unwrap()).to_string();
                t.add_check(Some(*n), &check);
            }
            ["ADD", ..] if action.starts_with("ADD CHECK") => {
                let check = inside(&action, action.find('(').unwrap()).to_string();
                t.add_check(None, &check);
            }
            _ => panic!("{name}: an ALTER the model does not read: {action}"),
        }
    }
}

fn create_index(pg: &mut Pg, stmt: &str) {
    let unique = stmt.starts_with("CREATE UNIQUE INDEX ");
    let rest = stmt.split_once("INDEX ").unwrap().1;
    let (name, on) = rest.split_once(" ON ").unwrap();
    let table = table_name(on);
    let (columns, trigram) = match on.find(" USING gin(") {
        Some(at) => {
            let col = inside(on, at + " USING gin".len());
            (
                vec![(col.split_whitespace().next().unwrap().to_string(), false)],
                true,
            )
        }
        None => {
            let cols = top_level(inside(on, on.find('(').unwrap()))
                .into_iter()
                .map(|c| {
                    let mut w = c.split_whitespace();
                    (w.next().unwrap().to_string(), w.next() == Some("DESC"))
                })
                .collect();
            (cols, false)
        }
    };
    let filter = on.split_once(" WHERE ").map(|(_, w)| canon(w));
    pg.tables.get_mut(&table).unwrap().indexes.push(PgIndex {
        name: name.to_string(),
        unique,
        trigram,
        filter,
        columns,
    });
}

fn apply(pg: &mut Pg, sql: &str) {
    for stmt in statements(sql) {
        if stmt.starts_with("CREATE TABLE ") {
            create_table(pg, &stmt);
        } else if stmt.starts_with("ALTER TABLE ") {
            alter_table(pg, &stmt);
        } else if let Some(t) = stmt.strip_prefix("DROP TABLE ") {
            assert!(pg.tables.remove(t.trim()).is_some(), "{stmt}");
        } else if stmt.starts_with("CREATE INDEX ") || stmt.starts_with("CREATE UNIQUE INDEX ") {
            create_index(pg, &stmt);
        } else {
            let known = [
                "REVOKE ",
                "INSERT ",
                "DO ",
                "CREATE SCHEMA ",
                "CREATE EXTENSION ",
                "DELETE ",
                "UPDATE ",
            ];
            assert!(known.iter().any(|k| stmt.starts_with(k)), "unread: {stmt}");
        }
    }
}

/// td-mta's PostgreSQL schema as its migrations leave it.
fn postgres() -> Pg {
    let mut pg = Pg::default();
    let list = LEDGER
        .split_once("const MIGRATIONS: &[&str] = &[")
        .unwrap()
        .1;
    let list = list.split_once("\n];").unwrap().0;
    let mut used = BTreeSet::new();
    for entry in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let entry = entry.trim_end_matches(',');
        let sql = match entry.strip_prefix("include_str!(\"") {
            Some(file) => {
                let file = file.trim_end_matches("\")");
                let Some((name, sql)) = MIGRATION_FILES.iter().find(|(n, _)| *n == file) else {
                    panic!("the ledger names {file}, which MIGRATION_FILES lacks")
                };
                assert!(used.insert(*name), "the ledger names {file} twice");
                sql.to_string()
            }
            None => entry.trim_matches('"').to_string(),
        };
        apply(&mut pg, &sql);
        pg.migrations += 1;
    }
    let listed: BTreeSet<&str> = MIGRATION_FILES.iter().map(|(n, _)| *n).collect();
    assert_eq!(used, listed, "MIGRATION_FILES against the ledger");
    assert_eq!(listed.len(), MIGRATION_FILES.len(), "MIGRATION_FILES twice");
    apply(&mut pg, SERVICE);
    let version = LEDGER.split_once("pub const VERSION: u32 = ").unwrap().1;
    pg.version = version.split_once(';').unwrap().0.parse().unwrap();
    pg
}

// ---- the mapping, both ways ------------------------------------------

/// Every PostgreSQL table any migration created, in mapping order: the
/// pin a new table must move.
const PG_TABLES: &[&str] = &[
    "td_mta.schema_migrations",
    "td_mta.config_materials",
    "td_mta.config_material_chunks",
    "td_mta.accounts",
    "td_mta.blob_ids",
    "td_mta.blobs",
    "td_mta.blob_chunks",
    "td_mta.mailboxes",
    "td_mta.threads",
    "td_mta.emails",
    "td_mta.smtp_receipt_recipients",
    "td_mta.memberships",
    "td_mta.keywords",
    "td_mta.thread_anchors",
    "td_mta.submissions",
    "td_mta.recipients",
    "td_mta.leases",
    "td_mta.imports",
    "td_mta.changes",
    "td_mta.devices",
    "td_mta.config_versions",
    "td_mta.config_version_chunks",
    "td_mta.account_bootstraps",
    "td_mta.config_selection",
    "td_mta.config_selection_receipts",
    "td_mta.flag_receipts",
    "td_mta.account_usage",
    "td_mta.upload_receipts",
    "td_mta.draft_receipts",
    "td_mta.mailbox_create_receipts",
    "td_mta.receiving_receipts",
    "td_mta.submission_receipts",
    "td_mta.submission_routes",
    "td_mta.route_owners",
    "td_mta.route_owner_receipts",
    "td_mta.submission_attempts",
    "td_mta.attempt_recovery_receipts",
    "td_mta.attempt_phase_receipts",
    "td_mta.attempt_acceptance_receipts",
    "td_mta.attempt_refusal_receipts",
    "td_mta.attempt_rcpt_receipts",
    "td_mta.attempt_command_receipts",
    "td_mta.submission_expiry_receipts",
    "td_mta.queue_expiry_progress",
    "td_mta.route_health",
    "td_mta.route_health_receipts",
    "td_mta.submission_cancel_receipts",
    "td_mta.attempt_final_reservations",
    "td_mta.runtime_barrier",
    "td_mta.application_log_state",
    "td_mta.application_logs",
    "td_mta.acme_profiles",
    "td_mta.blob_summaries",
    "td_mta.blob_interpretations",
    "td_mta.blob_search",
    "td_mta.replica_source",
    "td_mta.replica_accounts",
    "td_mta.replica_progress",
    "td_mta.replica_pending",
    "td_mta.replica_mailbox_receipts",
    "td_mta.replica_email_receipts",
    "td_mta.replica_blob_identities",
    "td_mta.email_authentication",
    "td_mta.email_dkim_signatures",
    "td_mta_service.material_bindings",
    "td_mta_service.certificate_bindings",
];

#[test]
fn the_66_tables_are_pinned() {
    let mapped: Vec<&str> = TABLES.iter().map(TableMap::pg).collect();
    assert_eq!(mapped, PG_TABLES);
    assert_eq!(PG_TABLES.len(), 66);
    let distinct: BTreeSet<&str> = PG_TABLES.iter().copied().collect();
    assert_eq!(distinct.len(), PG_TABLES.len());
}

#[test]
fn every_postgres_table_is_mapped() {
    let pg = postgres();
    assert_eq!(pg.version, SOURCE_VERSION, "td-mta's schema moved");
    assert_eq!(pg.migrations, SOURCE_VERSION as usize);
    let created: BTreeSet<&str> = pg.created.iter().map(String::as_str).collect();
    let pinned: BTreeSet<&str> = PG_TABLES.iter().copied().collect();
    assert_eq!(created, pinned, "every table a migration created");
    for m in TABLES {
        let alive = pg.tables.contains_key(m.pg());
        match m {
            // Only a table PostgreSQL itself dropped.
            TableMap::Dropped { pg: name, .. } => assert!(!alive, "{name} dropped"),
            _ => assert!(alive, "{} is not in schema {SOURCE_VERSION}", m.pg()),
        }
    }
}

#[test]
fn the_store_epoch_is_carried() {
    let Some(TableMap::Collapsed {
        into,
        columns,
        omitted,
        ..
    }) = TABLES.iter().find(|m| m.pg() == "td_mta.schema_migrations")
    else {
        panic!("schema_migrations is not collapsed")
    };
    assert_eq!(*into, "store_identity");
    let carried: Vec<(&str, &[&str])> = columns.iter().map(|c| (c.tdb, c.pg)).collect();
    assert_eq!(carried, [("epoch", &["store_epoch"][..])]);
    let omitted: Vec<&str> = omitted.iter().map(|o| o.pg).collect();
    assert_eq!(omitted, ["version", "checksum"]);
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let t = &tdb["store_identity"];
    assert_eq!(t.primary, ["singleton"]);
    assert_eq!(t.column("epoch").unwrap().ty, Type::Bytes(16));
    assert!(!t.column("epoch").unwrap().nullable);
}

/// The td-db table and column each mapped column fills.
fn target(tdb: &'static str, c: &map::Column) -> (&'static str, &'static str) {
    match c.how {
        Transform::Elements { table, .. } => (table, c.tdb),
        _ => (tdb, c.tdb),
    }
}

#[test]
fn every_column_maps_both_ways() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    // Each td-db column, and how many mapping columns fill it.
    let mut filled: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut fill = |t: &str, c: &str| {
        *filled.entry((t.to_string(), c.to_string())).or_default() += 1;
    };
    for m in TABLES {
        let Some(source) = pg.tables.get(m.pg()) else {
            continue;
        };
        let pg_columns: BTreeSet<&str> = source.columns.iter().map(|c| c.name.as_str()).collect();
        let mut read = BTreeSet::new();
        match m {
            TableMap::Kept {
                tdb: table,
                columns,
                omitted,
                ..
            } => {
                for c in *columns {
                    read.extend(c.pg.iter().copied());
                    let (t, col) = target(table, c);
                    fill(t, col);
                    if let Transform::Elements {
                        table: child,
                        ordinal,
                    } = c.how
                    {
                        fill(child, ordinal);
                        for k in &tdb[*table].primary {
                            fill(child, k);
                        }
                    }
                }
                read.extend(omitted.iter().map(|o| o.pg));
            }
            TableMap::Collapsed {
                into,
                columns,
                omitted,
                ..
            } => {
                fill(into, "singleton");
                for c in *columns {
                    read.extend(c.pg.iter().copied());
                    fill(into, c.tdb);
                }
                read.extend(omitted.iter().map(|o| o.pg));
            }
            TableMap::Merged {
                into,
                key,
                order,
                column,
                ..
            } => {
                read.extend(key.iter().map(|(k, _)| *k));
                read.insert(order);
                read.extend(column.pg.iter().copied());
                fill(into, column.tdb);
                for (_, parent) in *key {
                    assert!(tdb[*into].primary.iter().any(|p| p == parent), "{parent}");
                }
            }
            TableMap::Transient { columns, .. } => {
                for &(name, types) in *columns {
                    assert!(read.insert(name), "duplicate {}.{name}", m.pg());
                    let ty = source.column(name).unwrap().ty.as_str();
                    assert!(
                        !types.is_empty() && types.contains(&ty),
                        "{}.{name}: {ty}",
                        m.pg()
                    );
                }
            }
            TableMap::Dropped { .. } => continue,
        }
        assert_eq!(read, pg_columns, "{}: PostgreSQL's columns", m.pg());
    }
    let mut every = BTreeMap::new();
    for (t, table) in &tdb {
        for c in &table.columns {
            every.insert((t.clone(), c.name.clone()), 1usize);
        }
    }
    assert_eq!(filled, every, "each td-db column filled exactly once");
}

#[test]
fn derived_tables_are_td_db_s_alone() {
    let budget = budget();
    let s = parsed(&budget);
    let names: Vec<&str> = s.tables().iter().map(|t| s.text(t.name)).collect();
    let derived: Vec<&str> = DERIVED.iter().map(|d| d.tdb).collect();
    assert_eq!(derived, ["mailbox_threads", "mailbox_counts"]);
    // The schema's last tables, and none a mapping fills.
    assert_eq!(names[names.len() - derived.len()..], derived[..]);
    for d in &derived {
        assert!(!filled_by_a_mapping(d), "{d} is a mapping's");
    }
    // tdb_tables holds every other table, each a mapping's.
    let held = tdb_tables(&s);
    assert_eq!(held.len() + derived.len(), names.len());
    for name in held.keys() {
        assert!(filled_by_a_mapping(name), "{name} has no source");
    }
}

/// Whether a mapping fills td-db table `tdb`.
fn filled_by_a_mapping(tdb: &str) -> bool {
    TABLES.iter().any(|m| match m {
        TableMap::Kept {
            tdb: t, columns, ..
        } => {
            *t == tdb
                || columns
                    .iter()
                    .any(|c| matches!(c.how, Transform::Elements { table, .. } if table == tdb))
        }
        TableMap::Merged { into, .. } | TableMap::Collapsed { into, .. } => *into == tdb,
        TableMap::Transient { .. } | TableMap::Dropped { .. } => false,
    })
}

/// The td-db table a PostgreSQL table's rows land in.
fn tdb_of(pg: &str) -> Option<&'static str> {
    TABLES.iter().find(|m| m.pg() == pg).and_then(|m| match m {
        TableMap::Kept { tdb, .. } => Some(*tdb),
        TableMap::Merged { into, .. } | TableMap::Collapsed { into, .. } => Some(*into),
        TableMap::Transient { .. } | TableMap::Dropped { .. } => None,
    })
}

/// How many rows a cascade from its parent can reach: one when the
/// child's key is the foreign key, else the range of the one key
/// column past it, by its PostgreSQL check.
fn cascade_bound(pg: &PgTable, child: &TdbTable, fk: &[String]) -> u32 {
    let rest: Vec<&String> = child.primary.iter().filter(|k| !fk.contains(k)).collect();
    match rest.as_slice() {
        [] => 1,
        [k] => {
            let (lo, hi) = int_range(&pg.own(k), k);
            u32::try_from(hi.unwrap() - lo.unwrap() + 1).unwrap()
        }
        _ => panic!("{rest:?}: no bound"),
    }
}

#[test]
fn every_foreign_key_and_cascade_is_carried_or_uncarried() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let mut carried = BTreeSet::new();
    let mut explicit_used = 0;
    for m in TABLES {
        let Some(source) = pg.tables.get(m.pg()) else {
            continue;
        };
        if matches!(m, TableMap::Transient { .. }) {
            assert_eq!(m.pg(), "td_mta.route_owner_receipts");
            assert_eq!(source.foreign.len(), 1);
            assert_eq!(source.foreign[0].parent, "td_mta.accounts");
            continue;
        }
        for fk in &source.foreign {
            let parent = &fk.parent;
            let TableMap::Kept { tdb: child, .. } = m else {
                let listed = UNCARRIED.iter().any(|u| {
                    u.pg == m.pg() && u.constraint.contains(&format!("REFERENCES {parent}("))
                });
                assert!(listed, "{}: its foreign key to {parent}", m.pg());
                continue;
            };
            let parent = tdb_of(parent).unwrap();
            let Some(d) = tdb[*child]
                .foreign
                .iter()
                .find(|d| d.columns == fk.columns && d.parent == parent)
            else {
                panic!("{child}: foreign key {:?} references {parent}", fk.columns)
            };
            let explicit = EXPLICIT_CASCADES
                .iter()
                .any(|(c, p)| *c == m.pg() && *p == fk.parent);
            if explicit {
                // Held as a plain foreign key; the deleting statements
                // delete the children (statements.tdb).
                assert!(
                    fk.cascade && d.cascade == 0,
                    "{child} -> {parent}: explicit"
                );
                explicit_used += 1;
            } else {
                assert_eq!(d.cascade > 0, fk.cascade, "{child} -> {parent}: cascade");
            }
            if fk.cascade && !explicit {
                let want = cascade_bound(source, &tdb[*child], &fk.columns);
                assert_eq!(d.cascade, want, "{child} -> {parent}: cascade bound");
            }
            carried.insert((child.to_string(), d.clone()));
        }
    }
    // The summary fields' rows: four, as PostgreSQL's array check says.
    let added = Fk {
        columns: vec!["account".to_string(), "blob_id".to_string()],
        parent: "blob_summaries".to_string(),
        cascade: 4,
    };
    let fields = pg.tables["td_mta.blob_summaries"].text.clone();
    assert!(fields.contains("cardinality(fields)=4"));
    for (t, table) in &tdb {
        for fk in &table.foreign {
            let key = (t.clone(), fk.clone());
            let new = t == "blob_summary_fields" && *fk == added;
            assert!(carried.contains(&key) || new, "{t}: {fk:?} has no source");
        }
    }
    let cascades = tdb
        .values()
        .flat_map(|t| &t.foreign)
        .filter(|f| f.cascade > 0)
        .count();
    assert_eq!(cascades, 7);
    assert_eq!(explicit_used, EXPLICIT_CASCADES.len());
}

#[test]
fn every_index_is_carried() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let mut carried = BTreeSet::new();
    for (name, source) in &pg.tables {
        let Some(t) = tdb_of(name) else { continue };
        for ix in &source.indexes {
            let Some(d) = tdb[t].indexes.iter().find(|d| d.name == ix.name) else {
                panic!("{t}: index {} missing", ix.name)
            };
            let kind = match (ix.trigram, ix.unique) {
                (true, _) => IndexKind::Trigram,
                (false, true) => IndexKind::Unique,
                (false, false) => IndexKind::Plain,
            };
            assert_eq!(d.kind, kind, "{}", ix.name);
            assert_eq!(d.filter, ix.filter, "{}: predicate", ix.name);
            let columns = if ix.trigram {
                // td-db scopes the trigram index by account.
                let mut c = vec![("account".to_string(), false)];
                c.extend(ix.columns.iter().cloned());
                c
            } else {
                ix.columns.clone()
            };
            assert_eq!(d.columns, columns, "{}", ix.name);
            carried.insert(ix.name.clone());
        }
    }
    for table in tdb.values() {
        for ix in &table.indexes {
            assert!(
                carried.contains(&ix.name) || ADDED_INDEXES.contains(&ix.name.as_str()),
                "{}: no PostgreSQL index",
                ix.name
            );
        }
    }
}

#[test]
fn every_primary_key_is_carried() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    for m in TABLES {
        let TableMap::Kept { tdb: t, .. } = m else {
            continue;
        };
        let mut want = pg.tables[m.pg()].primary.clone();
        if *t == "imports" {
            // The two variable source identifiers become their digest.
            want.truncate(3);
            want.push("source_ref".to_string());
        }
        assert_eq!(tdb[*t].primary, want, "{t}");
    }
    assert_eq!(
        tdb["blob_summary_fields"].primary,
        ["account", "blob_id", "ordinal"]
    );
}

#[test]
fn every_default_is_carried() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let mut seen = 0;
    for m in TABLES {
        let TableMap::Kept {
            tdb: t, columns, ..
        } = m
        else {
            continue;
        };
        for c in *columns {
            let (table, col) = target(t, c);
            let d = tdb[table].column(col).unwrap();
            let p = pg.tables[m.pg()].column(c.pg[0]).unwrap();
            // An empty default the converter turns to null is no default.
            let want = match (p.default.as_deref(), c.how, d.ty) {
                (Some("''"), Transform::ToBlobOrNull, _) => None,
                (Some("''"), _, Type::Bytes(_) | Type::VarBytes(_)) => Some("x ''".to_string()),
                (v, _, _) => v.map(str::to_string),
            };
            seen += usize::from(want.is_some());
            assert_eq!(d.default, want, "{}.{}: default", m.pg(), p.name);
        }
    }
    assert_eq!(seen, 3);
}

fn narrowest(max: i128) -> Width {
    match max {
        0..=0xFF => Width::U8,
        0x100..=0xFFFF => Width::U16,
        0x1_0000..=0xFFFF_FFFF => Width::U32,
        _ => Width::U64,
    }
}

fn width_type(w: Width) -> Type {
    match w {
        Width::U8 => Type::U8,
        Width::U16 => Type::U16,
        Width::U32 => Type::U32,
        Width::U64 => Type::U64,
    }
}

/// The values a column's own PostgreSQL check admits, as far as a
/// literal bound says: its least and greatest.
fn int_range(own: &str, name: &str) -> (Option<i128>, Option<i128>) {
    let t = tokens(own);
    let num = |i: usize| t.get(i).and_then(|x| x.parse::<i128>().ok());
    let (mut lo, mut hi) = (None, None);
    for i in 0..t.len() {
        if t[i] != name {
            continue;
        }
        match t.get(i + 1).map(String::as_str) {
            Some("between") => {
                lo = num(i + 2);
                hi = num(i + 4);
            }
            Some("in") => {
                let end = t[i..].iter().position(|x| x == ")").unwrap() + i;
                let list: Vec<i128> = (i + 3..end).filter_map(num).collect();
                lo = list.iter().copied().min();
                hi = list.iter().copied().max();
            }
            Some("=") => {
                lo = num(i + 2);
                hi = lo;
            }
            Some(">") => lo = num(i + 2).map(|n| n + 1),
            Some(">=") => lo = num(i + 2),
            _ => continue,
        }
        break;
    }
    (lo, hi)
}

/// The bound a column's own `octet_length` check sets: exact, or at most.
fn octet_bound(own: &str, name: &str) -> Option<(bool, u64)> {
    let t = tokens(own);
    let num = |i: usize| t.get(i).and_then(|x| x.parse::<u64>().ok());
    let at =
        (0..t.len()).find(|&i| t[i..].starts_with(&tokens(&format!("octet_length({name})"))))?;
    match t.get(at + 4).map(String::as_str)? {
        "<=" => Some((false, num(at + 5)?)),
        "=" => Some((true, num(at + 5)?)),
        "between" => Some((false, num(at + 7)?)),
        _ => None,
    }
}

/// Integer columns whose bound is a table check or another column, not
/// their own: the width is the narrowest that table check allows.
const TABLE_BOUNDED: &[(&str, &str, Width)] = &[
    ("td_mta.emails", "peer_family", Width::U8),
    ("td_mta.emails", "tls", Width::U8),
    ("td_mta.emails", "receipt_count", Width::U16),
    (
        "td_mta.submission_cancel_receipts",
        "changed_count",
        Width::U16,
    ),
];

/// Each mapped column: the PostgreSQL table, its td-db table and the
/// column entry.
fn mapped_columns() -> Vec<(&'static str, &'static str, map::Column)> {
    let mut out = Vec::new();
    for m in TABLES {
        match m {
            TableMap::Kept { tdb, columns, .. } => {
                out.extend(columns.iter().map(|c| (m.pg(), *tdb, *c)));
            }
            TableMap::Collapsed { into, columns, .. } => {
                out.extend(columns.iter().map(|c| (m.pg(), *into, *c)));
            }
            TableMap::Merged { into, column, .. } => out.push((m.pg(), *into, *column)),
            TableMap::Transient { .. } | TableMap::Dropped { .. } => {}
        }
    }
    out
}

/// The length an `in` list of strings allows: its longest.
fn in_list_bound(own: &str, name: &str) -> Option<Type> {
    let t = tokens(own);
    let at =
        (0..t.len()).find(|&i| t[i] == name && t.get(i + 1).map(String::as_str) == Some("in"))?;
    let end = at + t[at..].iter().position(|x| x == ")")?;
    let longest = t[at + 3..end]
        .iter()
        .filter(|x| *x != ",")
        .map(|x| x.strip_prefix('\'')?.strip_suffix('\'').map(str::len))
        .collect::<Option<Vec<usize>>>()?
        .into_iter()
        .max()?;
    Some(Type::Text(u16::try_from(longest).ok()?))
}

/// The length a profile-name pattern allows: one character, then up
/// to its repeat count.
fn pattern_bound(own: &str, name: &str) -> Option<Type> {
    let t = tokens(own);
    let at =
        (0..t.len()).find(|&i| t[i] == name && t.get(i + 1).map(String::as_str) == Some("~"))?;
    let pattern = t.get(at + 2)?;
    let rest = pattern.strip_prefix("'^[a-z][a-z0-9_-]{0,")?;
    let n: u16 = rest.strip_suffix("}$'")?.parse().ok()?;
    Some(Type::Text(n + 1))
}

/// The length each element of an array column allows, when every
/// element's `octet_length` is bounded alike.
fn element_bound(own: &str, name: &str) -> Option<(Vec<u64>, Type)> {
    let t = tokens(own);
    let (mut elements, mut bound) = (Vec::new(), None);
    for i in 0..t.len() {
        let w: Vec<&str> = t[i..].iter().take(11).map(String::as_str).collect();
        if let ["octet_length", "(", n, "[", k, "]", ")", "between", _, "and", b] = w.as_slice() {
            if *n != name {
                continue;
            }
            elements.push(k.parse().ok()?);
            let b: u16 = b.parse().ok()?;
            if bound.replace(b).is_some_and(|prior| prior != b) {
                return None;
            }
        }
    }
    Some((elements, Type::VarBytes(bound?)))
}

/// Declared bounds no own check of the column gives, each with the
/// PostgreSQL text a reader held it to: `(table, column, that text,
/// the td-db type)`. A change to either side reds.
const HAND_BOUNDS: &[(&str, &str, &str, Type)] = &[
    (
        "td_mta.emails",
        "peer_octets",
        "octet_length(peer_octets)=CASE peer_family WHEN 4 THEN 4 ELSE 16 END",
        Type::VarBytes(16),
    ),
    (
        "td_mta.emails",
        "ehlo",
        "octet_length(ehlo) BETWEEN 1 AND 255",
        Type::Text(255),
    ),
    (
        "td_mta.emails",
        "reverse_path",
        "octet_length(reverse_path)<=254",
        Type::Text(254),
    ),
    // A PostgreSQL name is at most 63 bytes (NAMEDATALEN 64).
    (
        "td_mta_service.material_bindings",
        "login",
        "login name NOT NULL",
        Type::Text(64),
    ),
    (
        "td_mta_service.certificate_bindings",
        "login",
        "login name NOT NULL",
        Type::Text(64),
    ),
    // Unbounded in PostgreSQL; td-mta writes a configuration version
    // or material id, 16 bytes, and a profile name, at most 64.
    (
        "td_mta_service.material_bindings",
        "version_id",
        "version_id bytea NOT NULL",
        Type::Bytes(16),
    ),
    (
        "td_mta_service.material_bindings",
        "material_id",
        "material_id bytea NOT NULL",
        Type::Bytes(16),
    ),
    (
        "td_mta_service.certificate_bindings",
        "version_id",
        "version_id bytea NOT NULL",
        Type::Bytes(16),
    ),
    (
        "td_mta_service.certificate_bindings",
        "profile",
        "profile text NOT NULL",
        Type::Text(64),
    ),
];

#[test]
fn each_transform_fits_both_columns() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let integer = |t: &str| matches!(t, "int2" | "int4" | "int8" | "integer" | "bigint");
    let (mut unheld, mut hand_used) = (Vec::new(), BTreeSet::new());
    let mut widened_used = BTreeSet::new();
    for (pg_table, table, c) in mapped_columns() {
        let source = &pg.tables[pg_table];
        let (t, col) = target(table, &c);
        let d = tdb[t].column(col).unwrap();
        let p: Vec<&PgColumn> = c.pg.iter().map(|n| source.column(n).unwrap()).collect();
        let first = p[0];
        let at = format!(
            "{pg_table}.{} -> {t}.{col}: {:?} onto {:?}",
            first.name, c.how, d.ty
        );
        let (pg_ok, ty_ok, nullable) = match c.how {
            Transform::Same => (
                matches!(
                    first.ty.as_str(),
                    "bytea" | "text" | "name" | "boolean" | "bool"
                ),
                match first.ty.as_str() {
                    "bytea" => matches!(d.ty, Type::Bytes(_) | Type::VarBytes(_)),
                    "text" | "name" => matches!(d.ty, Type::Text(_)),
                    _ => d.ty == Type::Bool,
                },
                first.nullable,
            ),
            Transform::Seq => (first.ty == "bytea", d.ty == Type::U64, first.nullable),
            Transform::Int(w) => (integer(&first.ty), d.ty == width_type(w), first.nullable),
            Transform::Bool => (integer(&first.ty), d.ty == Type::Bool, first.nullable),
            Transform::Time => (
                matches!(first.ty.as_str(), "bigint" | "int8"),
                d.ty == Type::Time,
                first.nullable,
            ),
            Transform::Timestamptz => (
                first.ty == "timestamptz",
                d.ty == Type::Time,
                first.nullable,
            ),
            Transform::Chunks => (first.ty == "bytea", d.ty == Type::Blob, false),
            Transform::ToBlob => (
                matches!(first.ty.as_str(), "bytea" | "text"),
                d.ty == Type::Blob,
                first.nullable,
            ),
            Transform::ToBlobOrNull => (
                matches!(first.ty.as_str(), "bytea" | "text"),
                d.ty == Type::Blob,
                true,
            ),
            Transform::SourceRef => (
                p.len() == 2 && p.iter().all(|p| p.ty == "bytea" && !p.nullable),
                d.ty == Type::Bytes(32),
                false,
            ),
            Transform::Elements { .. } => (
                first.ty == "bytea[]",
                matches!(d.ty, Type::Bytes(_) | Type::VarBytes(_)),
                false,
            ),
        };
        assert!(pg_ok, "{at}: PostgreSQL's {}", first.ty);
        assert!(ty_ok, "{at}");
        assert_eq!(d.nullable, nullable, "{at}: nullability");
        if c.how != Transform::SourceRef {
            assert_eq!(c.pg.len(), 1, "{at}");
        }
        // The column's own bounds, against the declared type.
        if let (false, Some((exact, n))) = (
            c.how == Transform::SourceRef,
            octet_bound(&source.own(&first.name), &first.name),
        ) {
            let n16 = u16::try_from(n).ok();
            let fits = match (exact, d.ty) {
                (true, Type::Bytes(b) | Type::Text(b)) => Some(b) == n16,
                (true, Type::U64) => n == 8 && c.how == Transform::Seq,
                (false, Type::VarBytes(b) | Type::Text(b)) => Some(b) == n16,
                (false, Type::Blob) => true,
                _ => false,
            };
            assert!(fits, "{at}: octet_length bound {n}");
        }
        // A declared length no own octet_length bound gives.
        let own = source.own(&first.name);
        let bounded = matches!(d.ty, Type::Bytes(_) | Type::VarBytes(_) | Type::Text(_));
        if bounded && c.how != Transform::SourceRef && octet_bound(&own, &first.name).is_none() {
            let hand = HAND_BOUNDS
                .iter()
                .position(|(t, n, _, _)| *t == pg_table && *n == first.name);
            match (c.how, hand) {
                (Transform::Elements { .. }, _) => {
                    let want = Some((vec![1, 2, 3, 4], d.ty));
                    assert_eq!(element_bound(&own, &first.name), want, "{at}");
                }
                (_, Some(i)) => {
                    let (_, _, text, ty) = HAND_BOUNDS[i];
                    assert!(source.text.contains(&collapse(text)), "{at}: `{text}`");
                    assert_eq!(d.ty, ty, "{at}: hand-audited");
                    hand_used.insert(i);
                }
                _ => {
                    // td-db gives a foreign key column its parent's type.
                    let foreign = source
                        .foreign
                        .iter()
                        .any(|f| f.columns.contains(&first.name));
                    let held = foreign
                        || in_list_bound(&own, &first.name) == Some(d.ty)
                        || pattern_bound(&own, &first.name) == Some(d.ty);
                    if !held {
                        unheld.push(format!("{pg_table}.{} {:?}", first.name, d.ty));
                    }
                }
            }
        }
        if let Transform::Int(_) | Transform::Bool = c.how {
            let (lo, hi) = int_range(&own, &first.name);
            let table_bound = TABLE_BOUNDED
                .iter()
                .find(|(t, n, _)| *t == pg_table && *n == first.name);
            let widened = WIDENED
                .iter()
                .find(|(t, n, _)| *t == pg_table && *n == first.name);
            match c.how {
                Transform::Int(w) => {
                    let want = match (widened, table_bound, hi) {
                        (Some((_, _, wide)), _, Some(max)) => {
                            // Wider than the check needs, and the check kept.
                            assert!(*wide > narrowest(max), "{at}: widened");
                            widened_used.insert((pg_table, first.name.clone()));
                            *wide
                        }
                        (Some((_, _, wide)), Some((_, _, w)), None) => {
                            // Bounded by a table check, which is kept.
                            assert!(*wide > *w, "{at}: widened");
                            widened_used.insert((pg_table, first.name.clone()));
                            *wide
                        }
                        (_, Some((_, _, w)), _) => *w,
                        (_, None, Some(max)) => narrowest(max),
                        (_, None, None) => match first.ty.as_str() {
                            "int2" => Width::U16,
                            "int4" | "integer" => Width::U32,
                            _ => Width::U64,
                        },
                    };
                    assert_eq!(w, want, "{at}: the narrowest or widened width");
                    // Unsigned only where PostgreSQL's check says so.
                    if table_bound.is_none() {
                        assert!(lo.is_some_and(|l| l >= 0), "{at}: no lower bound {lo:?}");
                    }
                }
                _ => assert_eq!((lo, hi), (Some(0), Some(1)), "{at}"),
            }
        }
    }
    assert_eq!(
        unheld,
        Vec::<String>::new(),
        "declared bounds nothing holds"
    );
    assert_eq!(
        hand_used.len(),
        HAND_BOUNDS.len(),
        "a HAND_BOUNDS entry unused"
    );
    assert_eq!(widened_used.len(), WIDENED.len(), "a WIDENED entry unused");
}

// ---- checks ----------------------------------------------------------

/// PostgreSQL checks too irregular to translate term by term, each with
/// the td-db checks a reader compared it with: `(PostgreSQL table, its
/// check, td-db table, td-db checks)`. Either side changing reds.
const AUDITED: &[(&str, &str, &str, &[&str])] = &[
    (
        "td_mta.config_materials",
        "length > 0 OR kind IN (5, 6)",
        "config_materials",
        &["length > 0 or kind in (5, 6)"],
    ),
    (
        "td_mta.config_materials",
        "length <= CASE kind WHEN 1 THEN 1026 WHEN 2 THEN 65536 WHEN 3 THEN 16384 WHEN 4 THEN 131072 ELSE 16384 END",
        "config_materials",
        &["length <= case when kind = 1 then 1026 when kind = 2 then 65536 when kind = 3 then 16384 when kind = 4 then 131072 else 16384 end"],
    ),
    (
        "td_mta.emails",
        "(origin=1 AND peer_family IS NOT NULL AND peer_family IN (4,6) AND peer_octets IS NOT NULL AND octet_length(peer_octets)=CASE peer_family WHEN 4 THEN 4 ELSE 16 END AND tls IS NOT NULL AND tls IN (0,1,2) AND ehlo IS NOT NULL AND octet_length(ehlo) BETWEEN 1 AND 255 AND reverse_path IS NOT NULL AND octet_length(reverse_path)<=254 AND receipt_count IS NOT NULL AND receipt_count BETWEEN 1 AND 1000) OR (origin<>1 AND peer_family IS NULL AND peer_octets IS NULL AND gateway IS NULL AND tls IS NULL AND ehlo IS NULL AND reverse_path IS NULL AND receipt_count IS NULL)",
        "emails",
        &["(origin = 1 and peer_family is not null and peer_family in (4, 6) and peer_octets is not null and len(peer_octets) = case when peer_family = 4 then 4 else 16 end and tls is not null and tls in (0, 1, 2) and ehlo is not null and len(ehlo) >= 1 and reverse_path is not null and receipt_count is not null and receipt_count >= 1 and receipt_count <= 1000) or (origin != 1 and peer_family is null and peer_octets is null and gateway is null and tls is null and ehlo is null and reverse_path is null and receipt_count is null)"],
    ),
    (
        "td_mta.submissions",
        "(notification=2)=(notification_email_id IS NOT NULL)",
        "submissions",
        &["(notification = 2) = (notification_email_id is not null)"],
    ),
    (
        "td_mta.recipients",
        "(attempt_count>0)=(attempt_id IS NOT NULL) AND (attempt_count>0)=(last_attempt_at IS NOT NULL) AND (attempt_count>0)=(phase<>0)",
        "recipients",
        &["(attempt_count > 0) = (attempt_id is not null) and (attempt_count > 0) = (last_attempt_at is not null) and (attempt_count > 0) = (phase != 0)"],
    ),
    (
        "td_mta.recipients",
        "state<>7 OR uncertain=1",
        "recipients",
        &["state != 7 or uncertain"],
    ),
    (
        "td_mta.recipients",
        "state<>6 OR uncertain=0",
        "recipients",
        &["state != 6 or not uncertain"],
    ),
    (
        "td_mta.imports",
        "octet_length(source_account)+octet_length(source_object)<=999",
        "imports",
        &["len(source_account) + len(source_object) <= 999"],
    ),
    (
        "td_mta.imports",
        "(source_kind=3)=(historical_blob IS NOT NULL)",
        "imports",
        &["(source_kind = 3) = (historical_blob is not null)"],
    ),
    (
        "td_mta.devices",
        "(revoked_at IS NULL) = (revocation_id IS NULL) AND (revoked_at IS NULL) = (revocation_digest IS NULL)",
        "devices",
        &["(revoked_at is null) = (revocation_id is null) and (revoked_at is null) = (revocation_digest is null)"],
    ),
    (
        "td_mta.config_selection",
        "(generation = pg_catalog.decode('0000000000000000', 'hex')) = (version_id IS NULL)",
        "config_selection",
        &["(generation = 0) = (version_id is null)"],
    ),
    (
        "td_mta.route_owners",
        "(owner_boot IS NULL)=(operation IS NULL) AND (owner_boot IS NULL)=(expires_at IS NULL)",
        "route_owners",
        &["(owner_boot is null) = (operation is null) and (owner_boot is null) = (expires_at is null)"],
    ),
    (
        "td_mta.route_health",
        "(failure_count=0)=(failed_at IS NULL) AND (failure_count=0)=(next_at IS NULL)",
        "route_health",
        &["(failure_count = 0) = (failed_at is null) and (failure_count = 0) = (next_at is null)"],
    ),
    (
        "td_mta.route_health",
        "failure_count<>0 OR (reason=0 AND repair_generation IS NULL)",
        "route_health",
        &["failure_count != 0 or (reason = 0 and repair_generation is null)"],
    ),
    (
        "td_mta.route_health",
        "failure_count=0 OR (next_at>=failed_at AND next_at-failed_at BETWEEN 1000 AND 3600000)",
        "route_health",
        &["failure_count = 0 or (next_at >= failed_at and next_at - failed_at >= 1000 and next_at - failed_at <= 3600000)"],
    ),
    (
        "td_mta.route_health_receipts",
        "(failure_count=0)=(failed_at IS NULL) AND (failure_count=0)=(next_at IS NULL)",
        "route_health_receipts",
        &["(failure_count = 0) = (failed_at is null) and (failure_count = 0) = (next_at is null)"],
    ),
    (
        "td_mta.route_health_receipts",
        "failure_count<>0 OR (reason=0 AND repair_generation IS NULL)",
        "route_health_receipts",
        &["failure_count != 0 or (reason = 0 and repair_generation is null)"],
    ),
    (
        "td_mta.route_health_receipts",
        "failure_count=0 OR (next_at>=failed_at AND next_at-failed_at BETWEEN 1000 AND 3600000)",
        "route_health_receipts",
        &["failure_count = 0 or (next_at >= failed_at and next_at - failed_at >= 1000 and next_at - failed_at <= 3600000)"],
    ),
    (
        "td_mta.submission_cancel_receipts",
        "(changed_count=0)=(new_sequence=old_sequence)",
        "submission_cancel_receipts",
        &["(changed_count = 0) = (new_sequence = old_sequence)"],
    ),
    (
        "td_mta.acme_profiles",
        "(active_generation=0 AND pg_catalog.octet_length(chain)=0 AND pg_catalog.octet_length(key)=0) OR (active_generation>0 AND pg_catalog.octet_length(chain)>0 AND pg_catalog.octet_length(key)>0)",
        "acme_profiles",
        &["(active_generation = 0 and chain is null and len(key) = 0) or (active_generation > 0 and chain is not null and len(key) > 0)"],
    ),
    (
        "td_mta.replica_pending",
        "(kind=1 AND next_state IS NULL AND NOT more AND octet_length(ids)<=4096) OR (kind=2 AND next_cursor IS NULL AND next_state IS NOT NULL)",
        "replica_pending",
        &["(kind = 1 and next_state is null and not more and len(ids) <= 4096) or (kind = 2 and next_cursor is null and next_state is not null)"],
    ),
    (
        "td_mta.replica_email_receipts",
        "(present AND identity IS NOT NULL AND digest IS NOT NULL) OR (NOT present AND digest IS NULL)",
        "replica_email_receipts",
        &["(present and identity is not null and digest is not null) or (not present and digest is null)"],
    ),
    (
        "td_mta.email_authentication",
        "(dmarc_policy IS NULL) = (dmarc_strict_spf IS NULL) AND (dmarc_policy IS NULL) = (dmarc_strict_dkim IS NULL) AND (dmarc_policy IS NULL OR dmarc_policy_domain IS NOT NULL)",
        "email_authentication",
        &["(dmarc_policy is null) = (dmarc_strict_spf is null) and (dmarc_policy is null) = (dmarc_strict_dkim is null) and (dmarc_policy is null or dmarc_policy_domain is not null)"],
    ),
    (
        "td_mta.email_authentication",
        "dmarc_aligned IS NULL OR (dmarc_result='pass' AND dmarc_policy IS NOT NULL)",
        "email_authentication",
        &["dmarc_aligned is null or (dmarc_result = 'pass' and dmarc_policy is not null)"],
    ),
];

/// td-db checks no PostgreSQL check gives term for term, and why.
const ADDED_CHECKS: &[(&str, &str, &str)] = &[
    (
        "store_identity",
        "singleton",
        "the singleton row schema_migrations collapses into",
    ),
    (
        "blob_summary_fields",
        "ordinal <= 3",
        "blob_summaries' array check, cardinality(fields)=4: four rows from 0",
    ),
    (
        "blob_summary_fields",
        "len(field) >= 1",
        "blob_summaries' array check: each field 1 to 16,384 bytes",
    ),
];

/// The least and greatest value of an integer or time type.
fn type_range(ty: Type) -> Option<(i128, i128)> {
    Some(match ty {
        Type::U8 => (0, 0xFF),
        Type::U16 => (0, 0xFFFF),
        Type::U32 => (0, 0xFFFF_FFFF),
        Type::U64 => (0, u64::MAX.into()),
        Type::I64 | Type::Time => (i64::MIN.into(), i64::MAX.into()),
        _ => return None,
    })
}

/// A PostgreSQL conjunct as the td-db conjuncts it becomes; none when
/// the column's declared type holds it. `Err` names a form this does
/// not translate.
fn translate(t: &[String], ty: &dyn Fn(&str) -> Option<Type>) -> Result<Vec<String>, String> {
    let t = strip_outer(t);
    let s: Vec<&str> = t.iter().map(String::as_str).collect();
    let num = |x: &str| x.parse::<i128>().ok();
    let is_col = |x: &str| ty(x).is_some();
    let irregular = || Err(format!("irregular: {}", t.join(" ")));
    let zero = |rest: &[&str]| {
        rest == [
            "decode", "(", "repeat", "(", "'00'", ",", "8", ")", ",", "'hex'", ")",
        ] || rest == ["decode", "(", "'0000000000000000'", ",", "'hex'", ")"]
    };
    match s.as_slice() {
        [c, "is", "null", "or", rest @ ..] if is_col(c) => {
            let rest: Vec<String> = rest.iter().map(|x| x.to_string()).collect();
            let mut out = Vec::new();
            for a in conjuncts(&rest) {
                out.extend(translate(&a, ty)?);
            }
            match out.as_slice() {
                [] => Ok(out),
                [one] => Ok(vec![format!("{c} is null or {one}")]),
                _ => irregular(),
            }
        }
        ["octet_length", "(", c, ")", op @ ("=" | "<="), n] if is_col(c) => {
            let n = num(n).ok_or("a bound")?;
            match (*op, ty(c).unwrap()) {
                ("=", Type::Bytes(b)) if i128::from(b) == n => Ok(vec![]),
                ("=", Type::Text(b)) if i128::from(b) == n => {
                    Ok(vec![format!("len ( {c} ) = {n}")])
                }
                ("=", Type::U64) if n == 8 => Ok(vec![]),
                ("<=", Type::VarBytes(b) | Type::Text(b)) if i128::from(b) == n => Ok(vec![]),
                (_, d) => Err(format!("{c}: octet_length {op} {n} against {d:?}")),
            }
        }
        ["octet_length", "(", c, ")", "between", a, "and", b] if is_col(c) => {
            let (a, b) = (num(a).ok_or("a bound")?, num(b).ok_or("a bound")?);
            match ty(c).unwrap() {
                Type::VarBytes(n) | Type::Text(n) if i128::from(n) == b => Ok(if a > 0 {
                    vec![format!("len ( {c} ) >= {a}")]
                } else {
                    vec![]
                }),
                d => Err(format!("{c}: octet_length at most {b} against {d:?}")),
            }
        }
        [c, "between", a, "and", b] if is_col(c) => {
            let (min, max) = type_range(ty(c).unwrap()).ok_or("not an integer")?;
            let a = num(a).ok_or("a bound")?;
            if a < min {
                return Err(format!("{c}: {a} below its type"));
            }
            let mut out = Vec::new();
            if a > min {
                out.push(format!("{c} >= {a}"));
            }
            match num(b) {
                Some(b) if b > max => return Err(format!("{c}: {b} above its type")),
                Some(b) if b < max => out.push(format!("{c} <= {b}")),
                Some(_) => {}
                None if is_col(b) => out.push(format!("{c} <= {b}")),
                None => return irregular(),
            }
            Ok(out)
        }
        [c, "in", "(", list @ .., ")"] if is_col(c) => {
            if ty(c) == Some(Type::Bool) && list == ["0", ",", "1"] {
                Ok(vec![])
            } else {
                Ok(vec![t.join(" ")])
            }
        }
        [c, op @ (">" | ">=" | "="), n] if is_col(c) && num(n).is_some() => {
            let unsigned = type_range(ty(c).unwrap()).is_some_and(|(min, _)| min == 0);
            if *op == ">=" && num(n) == Some(0) && unsigned {
                Ok(vec![])
            } else {
                Ok(vec![t.join(" ")])
            }
        }
        [c, op @ ("<" | "<=" | ">" | ">=" | "=" | "!="), rest @ ..] if is_col(c) && zero(rest) => {
            Ok(vec![format!("{c} {op} 0")])
        }
        [c, "<" | "<=" | ">" | ">=" | "=" | "!=", d] if is_col(c) && is_col(d) => {
            Ok(vec![t.join(" ")])
        }
        [c] if ty(c) == Some(Type::Bool) => Ok(vec![c.to_string()]),
        _ => irregular(),
    }
}

/// Whether a conjunct is one td-db cannot hold: an operator it lacks, or
/// a column it does not have or holds as a blob.
fn uncarried(t: &[String], ty: &dyn Fn(&str) -> Option<Type>, pg: &PgTable) -> bool {
    if t.iter().any(|x| ["~", "%", "/"].contains(&x.as_str())) {
        return true;
    }
    t.iter().enumerate().any(|(i, x)| {
        pg.column(x).is_some()
            && t.get(i + 1).map(String::as_str) != Some("(")
            && !matches!(ty(x), Some(d) if d != Type::Blob)
    })
}

#[test]
fn every_check_is_carried_or_uncarried() {
    let pg = postgres();
    let budget = budget();
    let s = parsed(&budget);
    let tdb = tdb_tables(&s);
    let mut audited_used = BTreeSet::new();
    let mut expected: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut checks: Vec<(&str, usize)> = Vec::new();
    for m in TABLES {
        let Some(source) = pg.tables.get(m.pg()) else {
            continue;
        };
        checks.push((m.pg(), source.checks.len()));
        let listed = |text: &str| {
            UNCARRIED
                .iter()
                .any(|u| u.pg == m.pg() && canon(u.constraint).contains(text))
        };
        let (table, columns) = match m {
            TableMap::Kept { tdb, columns, .. } => (*tdb, columns.to_vec()),
            TableMap::Collapsed { into, columns, .. } => (*into, columns.to_vec()),
            TableMap::Merged { .. } => {
                for (name, c) in &source.checks {
                    assert!(listed(&canon(c)), "{}: {name} `{c}`", m.pg());
                }
                continue;
            }
            TableMap::Transient { .. } | TableMap::Dropped { .. } => continue,
        };
        // td-db's column for a PostgreSQL one, by the mapping.
        let rename: BTreeMap<&str, &str> = columns
            .iter()
            .filter(|c| c.pg.len() == 1 && !matches!(c.how, Transform::Elements { .. }))
            .map(|c| (c.pg[0], c.tdb))
            .chain(
                columns
                    .iter()
                    .filter(|c| c.how == Transform::SourceRef)
                    .flat_map(|c| c.pg.iter().map(|p| (*p, *p))),
            )
            .collect();
        let d = &tdb[table];
        let ty = |x: &str| -> Option<Type> { d.column(rename.get(x)?).map(|c| c.ty) };
        for (name, check) in &source.checks {
            let at = format!("{}: {name} `{check}`", m.pg());
            if let Some(i) = AUDITED
                .iter()
                .position(|(p, c, _, _)| *p == m.pg() && canon(c) == canon(check))
            {
                assert!(audited_used.insert(i), "{at}: audited twice");
                // A length bound in it is the declared type's, or, for a
                // column whose own check bounds it, no wider than that.
                let t = tokens(check);
                for (i, w) in t.windows(5).enumerate() {
                    let w: Vec<&str> = w.iter().map(String::as_str).collect();
                    let ["octet_length", "(", c, ")", op] = w.as_slice() else {
                        continue;
                    };
                    let b: Option<u16> = match *op {
                        "<=" if i == 0 || t[i - 1] != "+" => {
                            t.get(i + 5).and_then(|b| b.parse().ok())
                        }
                        "between" => t.get(i + 7).and_then(|b| b.parse().ok()),
                        _ => None,
                    };
                    let Some(b) = b else { continue };
                    let own = octet_bound(&source.own(c), c);
                    match (own, ty(c)) {
                        (Some((_, n)), _) => assert!(u64::from(b) <= n, "{at}: {c} past {n}"),
                        (None, Some(Type::Text(n) | Type::VarBytes(n))) => {
                            assert_eq!(n, b, "{at}: {c}'s declared bound")
                        }
                        (None, d) => panic!("{at}: {c} at most {b} against {d:?}"),
                    }
                }
                continue;
            }
            for conjunct in conjuncts(&tokens(check)) {
                if uncarried(&conjunct, &ty, source) {
                    let text = conjunct.join(" ");
                    assert!(listed(&text), "{at}: `{text}` is in no UNCARRIED");
                    // A profile name's pattern: its length is carried.
                    if let [c, "~", "'^[a-z][a-z0-9_-]{0,63}$'"] = conjunct
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .as_slice()
                    {
                        assert_eq!(ty(c), Some(Type::Text(64)), "{at}");
                        expected
                            .entry(table)
                            .or_default()
                            .push(format!("len ( {c} ) >= 1"));
                    }
                    continue;
                }
                match translate(&conjunct, &ty) {
                    Ok(out) => expected.entry(table).or_default().extend(out),
                    Err(e) => panic!("{at}: {e}; translate it or list it in AUDITED"),
                }
            }
        }
    }
    assert_eq!(
        checks, PG_CHECKS,
        "PostgreSQL's checks a table at schema 46"
    );
    assert_eq!(checks.iter().map(|(_, n)| n).sum::<usize>(), 380);
    assert_eq!(
        audited_used.len(),
        AUDITED.len(),
        "an AUDITED check is not PostgreSQL's"
    );
    for (t, table) in &tdb {
        let mut have: Vec<String> = Vec::new();
        for c in &table.checks {
            let audited = AUDITED
                .iter()
                .any(|(_, _, dt, cs)| dt == t && cs.iter().any(|x| canon(x) == *c));
            let added = ADDED_CHECKS
                .iter()
                .any(|(dt, x, _)| dt == t && canon(x) == *c);
            if !audited && !added {
                have.extend(conjuncts(&tokens(c)).into_iter().map(|t| t.join(" ")));
            }
        }
        let mut want = expected.remove(t.as_str()).unwrap_or_default();
        want.sort();
        have.sort();
        assert_eq!(have, want, "{t}: td-db's checks against PostgreSQL's");
    }
    assert!(expected.is_empty(), "{expected:?}");
    for (_, _, t, cs) in AUDITED {
        for c in *cs {
            assert!(
                tdb[*t].checks.contains(&canon(c)),
                "{t}: `{c}` is not td-db's"
            );
        }
    }
    for (t, c, _) in ADDED_CHECKS {
        assert!(
            tdb[*t].checks.contains(&canon(c)),
            "{t}: `{c}` is not td-db's"
        );
    }
}

/// Every PostgreSQL check of a converted or transient table at schema 46,
/// after the constraint ALTERs: the pin a new check must move.
const PG_CHECKS: &[(&str, usize)] = &[
    ("td_mta.schema_migrations", 3),
    ("td_mta.config_materials", 8),
    ("td_mta.config_material_chunks", 2),
    ("td_mta.accounts", 3),
    ("td_mta.blob_ids", 2),
    ("td_mta.blobs", 6),
    ("td_mta.blob_chunks", 4),
    ("td_mta.mailboxes", 9),
    ("td_mta.threads", 3),
    ("td_mta.emails", 8),
    ("td_mta.smtp_receipt_recipients", 4),
    ("td_mta.memberships", 4),
    ("td_mta.keywords", 4),
    ("td_mta.thread_anchors", 4),
    ("td_mta.submissions", 13),
    ("td_mta.recipients", 17),
    ("td_mta.leases", 5),
    ("td_mta.imports", 11),
    ("td_mta.changes", 6),
    ("td_mta.devices", 10),
    ("td_mta.config_versions", 5),
    ("td_mta.config_version_chunks", 2),
    ("td_mta.account_bootstraps", 1),
    ("td_mta.config_selection", 3),
    ("td_mta.config_selection_receipts", 3),
    ("td_mta.flag_receipts", 5),
    ("td_mta.account_usage", 5),
    ("td_mta.upload_receipts", 7),
    ("td_mta.draft_receipts", 9),
    ("td_mta.mailbox_create_receipts", 5),
    ("td_mta.submission_receipts", 8),
    ("td_mta.submission_routes", 3),
    ("td_mta.route_owners", 7),
    ("td_mta.route_owner_receipts", 4),
    ("td_mta.submission_attempts", 11),
    ("td_mta.attempt_recovery_receipts", 6),
    ("td_mta.attempt_phase_receipts", 6),
    ("td_mta.attempt_acceptance_receipts", 6),
    ("td_mta.attempt_refusal_receipts", 6),
    ("td_mta.attempt_rcpt_receipts", 6),
    ("td_mta.attempt_command_receipts", 6),
    ("td_mta.submission_expiry_receipts", 8),
    ("td_mta.queue_expiry_progress", 2),
    ("td_mta.route_health", 11),
    ("td_mta.route_health_receipts", 15),
    ("td_mta.submission_cancel_receipts", 8),
    ("td_mta.attempt_final_reservations", 1),
    ("td_mta.runtime_barrier", 1),
    ("td_mta.application_log_state", 6),
    ("td_mta.application_logs", 5),
    ("td_mta.acme_profiles", 10),
    ("td_mta.blob_summaries", 4),
    ("td_mta.blob_interpretations", 7),
    ("td_mta.blob_search", 6),
    ("td_mta.replica_source", 4),
    ("td_mta.replica_accounts", 6),
    ("td_mta.replica_progress", 7),
    ("td_mta.replica_pending", 9),
    ("td_mta.replica_mailbox_receipts", 2),
    ("td_mta.replica_email_receipts", 6),
    ("td_mta.replica_blob_identities", 3),
    ("td_mta.email_authentication", 11),
    ("td_mta.email_dkim_signatures", 8),
    ("td_mta_service.material_bindings", 0),
    ("td_mta_service.certificate_bindings", 0),
];

#[test]
fn constraint_alters_replace_the_checks_they_name() {
    // Migrations 31, 32 and 42 drop a check by PostgreSQL's generated
    // name and add its replacement; the model must drop the right one.
    let pg = postgres();
    let find = |t: &str, name: &str| -> String {
        let table = &pg.tables[t];
        let (_, c) = table.checks.iter().find(|(n, _)| n == name).unwrap();
        c.clone()
    };
    assert_eq!(
        find("td_mta.recipients", "recipients_reason_check"),
        "reason BETWEEN 0 AND 10"
    );
    assert_eq!(
        find("td_mta.blobs", "blobs_length_check"),
        "length BETWEEN 0 AND 67108864"
    );
    assert_eq!(
        find("td_mta.blob_chunks", "blob_chunks_ordinal_check"),
        "ordinal BETWEEN 0 AND 1023"
    );
    for (t, n) in [
        ("td_mta.route_health", "route_health_check2"),
        (
            "td_mta.route_health_receipts",
            "route_health_receipts_check3",
        ),
    ] {
        let c = find(t, n);
        assert!(c.contains("BETWEEN 1000 AND 3600000"), "{n}: {c}");
        let floors = pg.tables[t]
            .checks
            .iter()
            .filter(|(_, c)| c.contains("next_at-failed_at"))
            .count();
        assert_eq!(floors, 1, "{t}: one retry floor");
    }
}

fn widest(s: &Schema<'_>) -> Vec<(String, u32)> {
    let mut keys = Vec::new();
    let table_name = |t: &Table| s.text(t.name).to_string();
    for t in s.tables() {
        keys.push((table_name(t), t.key_max));
        for ix in &s.indexes()[t.indexes.range()] {
            keys.push((format!("{}.{}", table_name(t), s.text(ix.name)), ix.key_max));
        }
    }
    keys.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    keys
}

#[test]
fn keys_and_rows_are_within_limits() {
    let budget = budget();
    let s = parsed(&budget);
    for t in s.tables() {
        let name = s.text(t.name);
        let key = t.key_max as usize;
        let row = t.row_max as usize;
        assert!(key <= KEY_MAX, "{name}: key {key}, {} over", key - KEY_MAX);
        assert!(row <= ROW_MAX, "{name}: row {row}, {} over", row - ROW_MAX);
        for ix in &s.indexes()[t.indexes.range()] {
            let (k, v) = (ix.key_max as usize, ix.value_max as usize);
            assert!(k <= KEY_MAX, "{name}.{}: key {k}", s.text(ix.name));
            assert!(v <= KEY_MAX, "{name}.{}: value {v}", s.text(ix.name));
        }
    }
    let top: Vec<(String, u32)> = widest(&s).into_iter().take(3).collect();
    let want = [
        ("thread_anchors".to_string(), 1037),
        ("thread_anchors.anchors_email".to_string(), 1037),
        ("keywords".to_string(), 288),
    ];
    assert_eq!(top, want, "the widest keys, margin {}", KEY_MAX - 1037);
    let mut rows: Vec<(String, u32)> = s
        .tables()
        .iter()
        .map(|t| (s.text(t.name).to_string(), t.row_max))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let want = [
        ("acme_profiles".to_string(), 33_970),
        ("blob_interpretations".to_string(), 32_881),
        ("replica_pending".to_string(), 16_707),
    ];
    assert_eq!(
        rows[..3],
        want,
        "the widest rows, margin {}",
        ROW_MAX - 33_970
    );
}

#[test]
fn uncarried_is_pinned_and_in_the_source() {
    let pg = postgres();
    let mut seen = BTreeSet::new();
    for u in UNCARRIED {
        assert!(tdb_of(u.pg).is_some(), "{}: not a converted table", u.pg);
        let text = &pg.tables[u.pg].text;
        assert!(
            text.contains(&collapse(u.constraint)),
            "{}: `{}` is not its migration's text",
            u.pg,
            u.constraint
        );
        assert!(seen.insert((u.pg, u.constraint)), "{} twice", u.constraint);
        assert!(!u.enforced_by.is_empty());
    }
    let pinned: Vec<(&str, Why)> = UNCARRIED.iter().map(|u| (u.pg, u.why)).collect();
    let want: &[(&str, Why)] = &[
        ("td_mta.schema_migrations", Why::OmittedColumn),
        ("td_mta.schema_migrations", Why::OmittedColumn),
        ("td_mta.config_materials", Why::OmittedColumn),
        ("td_mta.config_materials", Why::Division),
        ("td_mta.config_material_chunks", Why::Merged),
        ("td_mta.config_material_chunks", Why::Merged),
        ("td_mta.config_material_chunks", Why::Merged),
        ("td_mta.blobs", Why::Division),
        ("td_mta.blob_chunks", Why::Merged),
        ("td_mta.blob_chunks", Why::Merged),
        ("td_mta.blob_chunks", Why::Merged),
        ("td_mta.blob_chunks", Why::Merged),
        ("td_mta.blob_chunks", Why::Merged),
        ("td_mta.config_versions", Why::OmittedColumn),
        ("td_mta.config_versions", Why::Division),
        ("td_mta.imports", Why::Digest),
        ("td_mta.config_version_chunks", Why::Merged),
        ("td_mta.config_version_chunks", Why::Merged),
        ("td_mta.config_version_chunks", Why::Merged),
        ("td_mta.mailbox_create_receipts", Why::Modulo),
        ("td_mta.submission_routes", Why::Pattern),
        ("td_mta.submission_routes", Why::Pattern),
        ("td_mta.route_owners", Why::Pattern),
        ("td_mta.submission_attempts", Why::Pattern),
        ("td_mta.submission_attempts", Why::Modulo),
        ("td_mta.route_health", Why::Pattern),
        ("td_mta.route_health_receipts", Why::Pattern),
        ("td_mta.attempt_final_reservations", Why::Modulo),
        ("td_mta.application_logs", Why::Pattern),
        ("td_mta.acme_profiles", Why::Pattern),
        ("td_mta.acme_profiles", Why::BlobLength),
        ("td_mta.acme_profiles", Why::BlobLength),
        ("td_mta.blob_summaries", Why::ChildCount),
        ("td_mta.blob_interpretations", Why::BlobLength),
        ("td_mta.blob_interpretations", Why::Division),
        ("td_mta.blob_search", Why::BlobLength),
        ("td_mta.blob_search", Why::BlobLength),
        ("td_mta.blob_search", Why::Typing),
        ("td_mta.replica_pending", Why::Modulo),
    ];
    assert_eq!(pinned, want);
}

#[test]
fn every_pattern_and_modulo_check_is_uncarried() {
    // td-db has no `~`, `%` or `/`: every PostgreSQL check using one is
    // listed, so a new one cannot pass silently.
    let pg = postgres();
    for (name, t) in &pg.tables {
        if tdb_of(name).is_none() {
            continue;
        }
        for op in [" ~ ", "%", ")/", "+65535)/", "+ 65535) /"] {
            for (at, _) in t.text.match_indices(op) {
                let listed = UNCARRIED.iter().any(|u| {
                    let c = collapse(u.constraint);
                    u.pg == name
                        && t.text
                            .match_indices(&c)
                            .any(|(s, _)| s <= at && at < s + c.len())
                });
                assert!(listed, "{name}: `{op}` at {at} of `{}`", t.text);
            }
        }
    }
}

#[test]
fn a_check_is_not_the_column_s_nullability() {
    let mut t = PgTable::default();
    let check = column("x bytea CHECK(x IS NOT NULL OR 'NOT NULL' = '')", &mut t);
    assert!(t.columns[0].nullable);
    assert_eq!(check, ["x IS NOT NULL OR 'NOT NULL' = ''"]);
    column("y bytea NOT NULL CHECK(y IS NULL)", &mut t);
    assert!(!t.columns[1].nullable);
}

#[test]
fn source_ref_preimage_is_length_prefixed() {
    let mut out = [0u8; 16];
    let n = map::source_ref_preimage(b"ab", b"c", &mut out).unwrap();
    assert_eq!(&out[..n], b"\0\x02ab\0\x01c");
    // The pairs ("ab", "c") and ("a", "bc") differ.
    let mut other = [0u8; 16];
    let m = map::source_ref_preimage(b"a", b"bc", &mut other).unwrap();
    assert_ne!(out[..n], other[..m]);
    assert_eq!(map::source_ref_preimage(b"ab", b"c", &mut [0u8; 6]), None);
    let worst = [0u8; 998];
    let mut big = [0u8; 2 * (2 + 998)];
    assert_eq!(
        map::source_ref_preimage(&worst, &worst, &mut big),
        Some(2000)
    );
}
