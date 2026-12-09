//! Classification oracles (DESIGN.md §15, §19): each instant
//! difference passes with its match and count; each refused one is
//! refused by kind, message and place; td-mta's store gains a column
//! and a statement.

use super::*;
use td_alloc::Budget;

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}

fn ok(src: &str) -> Schema<'_> {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("refused at {e} ({:?})", e.kind),
    }
}

/// Every column of version 1 stored by every row.
const V1: &str = "store s version 1; role r; role q; channel c; abort a = 1;
table t { id bytes(16), v u64, s text(64)?, w u32 default 7,
          primary key (id), check (v < 100),
          index by_v (v), trigram index words (v; s), }
table u { id bytes(16), t bytes(16), primary key (id, t),
          foreign key (t) references t, unique index by_t (t), }
query get(id bytes(16)) for r { select v from t where id = $id }
command put(id bytes(16), v u64) for r { insert t (id, v) values ($id, $v); }
";

/// The tables of `V1` declared with `t` changed to `table_t`.
fn v2(table_t: &str, rest: &str) -> String {
    format!(
        "store s version 2; role r; role q; channel c; abort a = 1;
{table_t}
table u {{ id bytes(16), t bytes(16), primary key (id, t),
          foreign key (t) references t, unique index by_t (t), }}
{rest}"
    )
}

const T1: &str = "table t { id bytes(16), v u64, s text(64)?, w u32 default 7,
          primary key (id), check (v < 100),
          index by_v (v), trigram index words (v; s), }";

/// `STATEMENTS` without the insert, for a column no insert names.
const QUERY: &str = "query get(id bytes(16)) for r { select v from t where id = $id }";

const STATEMENTS: &str = "
query get(id bytes(16)) for r { select v from t where id = $id }
command put(id bytes(16), v u64) for r { insert t (id, v) values ($id, $v); }
";

struct Out {
    tables: Vec<u32>,
    indexes: Vec<u32>,
    columns: Vec<u32>,
    checks: Vec<u32>,
    foreign: Vec<u32>,
    r: Result<Changes, Refused>,
}

fn run(old: &Schema<'_>, since: &[u16], new: &Schema<'_>) -> Out {
    let mut tables = vec![0; new.tables().len()];
    let mut indexes = vec![0; new.indexes().len()];
    let mut columns = vec![0; new.columns().len()];
    let mut checks = vec![0; new.checks().len()];
    let mut foreign = vec![0; new.foreign_keys().len()];
    let r = classify(
        old,
        since,
        new,
        Map {
            tables: &mut tables,
            indexes: &mut indexes,
            columns: &mut columns,
            checks: &mut checks,
            foreign: &mut foreign,
        },
    );
    Out {
        tables,
        indexes,
        columns,
        checks,
        foreign,
        r,
    }
}

fn zero(s: &Schema<'_>) -> Vec<u16> {
    vec![0; s.columns().len()]
}

fn changes(src: &str) -> (Changes, Out) {
    let old = ok(V1);
    let new = ok(src);
    let out = run(&old, &zero(&old), &new);
    match out.r {
        Ok(c) => (c, out),
        Err(e) => panic!("refused at {e} ({:?})", e.kind),
    }
}

fn refused(old_src: &str, since: Option<&[u16]>, src: &str) -> Refused {
    let old = ok(old_src);
    let new = ok(src);
    let z = zero(&old);
    match run(&old, since.unwrap_or(&z), &new).r {
        Ok(c) => panic!("accepted: {c:?}"),
        Err(e) => e,
    }
}

#[test]
fn the_same_schema_at_the_next_version_changes_nothing() {
    let (c, out) = changes(&v2(T1, STATEMENTS));
    assert!(!c.any(), "{c:?}");
    assert_eq!(out.tables, [0, 1]);
    assert_eq!(out.indexes, [0, 1, 2]);
    assert_eq!(out.columns, (0..6).collect::<Vec<u32>>());
    assert_eq!((out.checks, out.foreign), (vec![0], vec![0]));
}

#[test]
fn instant_differences_pass_with_their_match() {
    // A new table first, with every kind of constraint, since it is
    // empty; new columns, nullable or defaulted, last in an existing
    // table; the check and an index removed.
    let t = "table n { id u32, t bytes(16), d text(32)?, primary key (id),
                       foreign key (t) references t, check (id > 0),
                       index by_t (t), trigram index nw (id; d), }
table t { id bytes(16), v u64, s text(64)?, w u32 default 7,
          x u64?, y text(8) default 'y', primary key (id),
          trigram index words (v; s), }";
    let rest = "query get2(id bytes(16)) for q { select v, x from t where id = $id }
command put(id bytes(16), v u64, x u64) for r, q notify c {
    insert t (id, v, x) values ($id, $v, $x);
}
channel d;
role z;";
    let (c, out) = changes(&v2(t, rest));
    assert_eq!(
        c,
        Changes {
            tables_added: 1,
            columns_added: 2,
            indexes_added: 2,
            indexes_removed: 1,
            checks_removed: 1,
            foreign_keys_removed: 0,
            statements_added: 1,
            statements_removed: 1,
            roles_added: 1,
            roles_removed: 0,
            channels_added: 1,
            channels_removed: 0,
            ..Changes::default()
        }
    );
    assert!(!c.builds());
    // n is new; t was 0, u 1.
    assert_eq!(out.tables, [NEW, 0, 1]);
    // n's two indexes are new; words was 1, by_t 2.
    assert_eq!(out.indexes, [NEW, NEW, 1, 2]);
    // n's columns, then t's old four and its two new ones, then u's.
    assert_eq!(out.columns, [NEW, NEW, NEW, 0, 1, 2, 3, NEW, NEW, 4, 5]);
    // n's check and foreign key are new; u's foreign key was 0.
    assert_eq!((out.checks, out.foreign), (vec![NEW], vec![NEW, 0]));
    // A foreign key and a role go too.
    let u = "table u { id bytes(16), t bytes(16), primary key (id, t), unique index by_t (t), }";
    let src =
        format!("store s version 2; role r; channel c; abort a = 1;\n{T1}\n{u}\n{STATEMENTS}");
    let (c, _) = changes(&src);
    assert_eq!((c.foreign_keys_removed, c.roles_removed), (1, 1));
}

#[test]
fn a_changed_default_is_instant_unless_older_rows_read_it() {
    let src = v2(
        &T1.replace("w u32 default 7", "w u32 default 8"),
        STATEMENTS,
    );
    let (c, _) = changes(&src);
    assert!(!c.any());
    // Column w (3) was added by format 1: its rows of format 0 read 7.
    let since = [0, 0, 0, 1, 0, 0];
    let e = refused(V1, Some(&since), &src);
    assert_eq!(e.kind, Refusal::Offline);
    assert_eq!(
        e.message,
        "a column a migration added keeps the default older rows read"
    );
    // Kept as it was, it passes.
    let old = ok(V1);
    let src2 = v2(T1, STATEMENTS);
    let same = ok(&src2);
    assert!(run(&old, &since, &same).r.is_ok());
}

/// Each difference refused, by kind and message, located in the new
/// source at `near`.
#[test]
fn each_refused_difference_names_itself() {
    use Refusal::{Build, Lineage, Offline};
    let cases: &[(&str, &str, Refusal, &str, &str)] = &[
        (
            "the store",
            &v2(T1, STATEMENTS).replace("store s", "store other"),
            Lineage,
            "another store's schema",
            "",
        ),
        (
            "a version past the next",
            &v2(T1, STATEMENTS).replace("version 2", "version 3"),
            Lineage,
            "a version past the next: declare the next",
            "",
        ),
        (
            "the active version",
            &v2(T1, STATEMENTS).replace("version 2", "version 1"),
            Lineage,
            "the active version again: declare the next",
            "",
        ),
        (
            "a table removed",
            &format!(
                "store s version 2; role r; role q; channel c; abort a = 1;\n{T1}\n{}",
                STATEMENTS
            ),
            Offline,
            "removing a table is not online",
            "",
        ),
        (
            "a column removed",
            &v2(&T1.replace("w u32 default 7,", ""), STATEMENTS),
            Offline,
            "removing a column is not online",
            "table t",
        ),
        (
            "a type changed",
            &v2(
                &T1.replace("v u64", "v u32"),
                STATEMENTS.replace("v u64", "v u32").as_str(),
            ),
            Offline,
            "changing a column's type is not online",
            "v u32",
        ),
        (
            "a column made nullable",
            &v2(&T1.replace("v u64", "v u64?"), STATEMENTS),
            Offline,
            "changing a column's nullability is not online",
            "v u64?",
        ),
        (
            "a new column ahead of an old one",
            &v2(&T1.replace("w u32", "x u8?, w u32"), STATEMENTS),
            Offline,
            "a table's columns keep their order, new ones last",
            "w u32",
        ),
        (
            "columns reordered",
            &v2(
                &T1.replace("v u64, s text(64)?", "s text(64)?, v u64"),
                STATEMENTS,
            ),
            Offline,
            "a table's columns keep their order, new ones last",
            "v u64,",
        ),
        (
            "a new column neither nullable nor defaulted",
            &v2(
                &T1.replace("w u32 default 7,", "w u32 default 7, x u64,"),
                QUERY,
            ),
            Offline,
            "a column added to a table is nullable or has a default",
            "x u64",
        ),
        (
            "a primary key changed",
            &v2(
                &T1.replace("primary key (id)", "primary key (id desc)"),
                STATEMENTS,
            ),
            Offline,
            "changing a primary key is not online",
            "table t",
        ),
        (
            "a trigram index's scope changed",
            &v2(&T1.replace("words (v; s)", "words (w; s)"), STATEMENTS),
            Offline,
            "changing a trigram index's scope or column is not online",
            "trigram index",
        ),
        (
            "a trigram index's column changed",
            &v2(
                &T1.replace("words (v; s)", "words (v; y)")
                    .replace("w u32 default 7,", "w u32 default 7, y text(8)?,"),
                STATEMENTS,
            ),
            Offline,
            "changing a trigram index's scope or column is not online",
            "trigram index",
        ),
        (
            "a trigram index built over a blob column",
            &v2(
                &T1.replace("w u32 default 7,", "w u32 default 7, b blob?,")
                    .replace("(v; s), }", "(v; s), trigram index bw (id; b), }"),
                STATEMENTS,
            ),
            Build,
            "a trigram index built on an existing table indexes text, \
             not a blob, whose trigrams come with its upload",
            "trigram index bw",
        ),
    ];
    // An older version: the active one is 3 here.
    let e = refused(
        &V1.replace("version 1", "version 3"),
        None,
        &v2(T1, STATEMENTS),
    );
    assert_eq!(
        (e.kind, e.message),
        (
            Lineage,
            "an older version than the active one: declare the next"
        )
    );
    for (what, src, kind, message, near) in cases {
        let e = refused(V1, None, src);
        assert_eq!((e.kind, e.message), (*kind, *message), "{what}");
        if !near.is_empty() {
            let at = src.find(near).unwrap_or_else(|| panic!("{what}: {near}"));
            assert_eq!(e.offset as usize, at, "{what}");
            let (line, column) = line_column(src.as_bytes(), e.offset);
            assert_eq!((e.line, e.column), (line, column), "{what}");
        }
    }
}

/// Each difference a build or a validation answers is counted, its
/// item left unmatched: a new plain, unique and trigram index on an
/// existing table, a changed index (the old counted removed), a new
/// check and a new foreign key.
#[test]
fn builds_are_counted_and_left_unmatched() {
    let t = T1
        .replace(
            "index by_v (v),",
            "unique index by_v (v), index by_w (w), trigram index ws (w; s),",
        )
        .replace(
            "check (v < 100),",
            "check (v < 100), check (w < 9), foreign key (id) references t,",
        );
    let (c, out) = changes(&v2(&t, STATEMENTS));
    assert_eq!(
        c,
        Changes {
            indexes_built: 3,
            indexes_removed: 1,
            checks_validated: 1,
            foreign_keys_validated: 1,
            ..Changes::default()
        }
    );
    assert!(c.builds());
    // by_v changed, by_w and ws new; words and by_t kept.
    assert_eq!(out.indexes, [NEW, NEW, NEW, 1, 2]);
    assert_eq!(out.checks, [0, NEW]);
    assert_eq!(out.foreign, [NEW, 0]);
}

const PROGRAM: &str =
    "command fill() for migration { update t set v = 1 where id = x'00000000000000000000000000000000'; }";

/// A migration command parses with no role and no parameter, and is
/// counted as the program; one of the old source declared again is
/// refused; a role cannot be named `migration` nor such a command take
/// parameters.
#[test]
fn a_program_is_its_versions_own() {
    let src = v2(T1, &format!("{STATEMENTS}{PROGRAM}"));
    let new = ok(&src);
    let fill = new.statement("fill").unwrap();
    let st = new.statements()[usize::from(fill)];
    assert!(st.migration && st.roles == 0);
    assert_eq!(
        &src.as_bytes()[st.at as usize..st.end as usize],
        PROGRAM.as_bytes()
    );
    let (c, _) = changes(&src);
    assert_eq!(c.program, 1);
    let v3 = src.replace("version 2", "version 3");
    let e = refused(&src, None, &v3);
    assert_eq!(
        (e.kind, e.message),
        (
            Refusal::Program,
            "a migration command is its version's own: remove the last version's"
        )
    );
    assert_eq!(e.offset as usize, v3.find("command fill").unwrap());
    let bad = |s: &str| {
        Schema::parse(s.as_bytes(), &budget())
            .err()
            .map(|e| e.message)
    };
    assert_eq!(
        bad("store s version 1; role migration;"),
        Some("`migration` marks a migration's commands, not a role")
    );
    assert_eq!(
        bad("store s version 1; table t { id u8, primary key (id), }
             command f(x u8) for migration { delete from t where id = $x; }"),
        Some("a migration command takes no parameters")
    );
    // Not a query's.
    assert!(bad("store s version 1; table t { id u8, primary key (id), }
             query f() for migration { select id from t where id = 1 }")
    .is_some());
}

#[test]
fn a_map_of_another_size_is_refused() {
    let old = ok(V1);
    let src2 = v2(T1, STATEMENTS);
    let new = ok(&src2);
    let mut t = vec![0; 1];
    let mut i = vec![0; new.indexes().len()];
    let mut c = vec![0; new.columns().len()];
    let mut k = vec![0; new.checks().len()];
    let mut f = vec![0; new.foreign_keys().len()];
    let r = classify(
        &old,
        &zero(&old),
        &new,
        Map {
            tables: &mut t,
            indexes: &mut i,
            columns: &mut c,
            checks: &mut k,
            foreign: &mut f,
        },
    );
    assert_eq!(r.unwrap_err().kind, Refusal::Lineage);
}

const MTA: &str = include_str!("../../tests/mta.tdb");

/// td-mta's store at version 2: a column on `accounts` and a query
/// reading it, classified with no allocation.
#[test]
fn td_mtas_store_gains_a_column_and_a_statement() {
    let old = ok(MTA);
    let src = MTA
        .replace("store mail version 1;", "store mail version 2;")
        .replacen(
            "    floor u64,\n    primary key (id),",
            "    floor u64,\n    quota u64 default 0,\n    primary key (id),",
            1,
        )
        + "\nquery account_quota(id bytes(16)) for frontend {\n    select quota from accounts where id = $id\n}\n";
    let new = ok(&src);
    let since = zero(&old);
    let mut t = vec![0; new.tables().len()];
    let mut i = vec![0; new.indexes().len()];
    let mut c = vec![0; new.columns().len()];
    let mut k = vec![0; new.checks().len()];
    let mut f = vec![0; new.foreign_keys().len()];
    let r = classify(
        &old,
        &since,
        &new,
        Map {
            tables: &mut t,
            indexes: &mut i,
            columns: &mut c,
            checks: &mut k,
            foreign: &mut f,
        },
    )
    .unwrap();
    assert_eq!(
        r,
        Changes {
            columns_added: 1,
            statements_added: 1,
            ..Changes::default()
        }
    );
    assert_eq!(c.iter().filter(|&&x| x == NEW).count(), 1);
    assert_eq!(c[3], NEW);
    assert!(t.iter().enumerate().all(|(n, &o)| o as usize == n));
}
