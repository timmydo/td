//! Planner oracles (DESIGN.md §19): the section 13 example and td-mta's
//! store plan, with paths and bounds asserted and some worked by hand;
//! every rule refuses a case of its own, located; programs run as
//! compiled; planning allocates only at setup; seeded mutations of both
//! sources never panic; td-mta's scale against the limits (`scale`).

use super::*;
use td_db_client::schema::{ErrorKind as SchemaError, Schema};

mod scale;

/// The fixtures td-db-client's schema tests hold, read where they are.
const EXAMPLE: &str = include_str!("../../../td-db-client/src/schema/tests/example.tdb");
const MTA: &str = include_str!("../../../td-db-client/src/schema/tests/mta.tdb");

/// Room for any schema's arenas or plans.
fn budget() -> Budget {
    limited_budget(usize::MAX)
}

fn limited_budget(attempts: usize) -> Budget {
    Budget::with_reservation_limit(64 << 20, attempts).unwrap()
}

fn schema(src: &str) -> Schema<'_> {
    match Schema::parse(src.as_bytes(), &budget()) {
        Ok(s) => s,
        Err(e) => panic!("schema refused at {e} ({:?})", e.kind),
    }
}

fn plans(s: &Schema<'_>) -> Plans {
    match Plans::new(s, &budget()) {
        Ok(p) => p,
        Err(e) => panic!(
            "plan refused at {e} ({:?}): {:?}",
            e.kind,
            near(s, e.offset)
        ),
    }
}

fn near<'a>(s: &Schema<'a>, offset: u32) -> &'a str {
    let src = std::str::from_utf8(s.source()).unwrap();
    let at = (offset as usize).min(src.len());
    &src[at..(at + 50).min(src.len())]
}

fn refused(src: &str) -> Error {
    let s = schema(src);
    match Plans::new(&s, &budget()) {
        Ok(p) => {
            let mut text = String::new();
            for i in 0..s.statements().len() {
                p.explain(&s, i as u16, &mut text).unwrap();
            }
            panic!("planned:\n{text}")
        }
        Err(e) => e,
    }
}

fn explain(s: &Schema<'_>, p: &Plans, name: &str) -> String {
    let mut text = String::new();
    p.explain(s, s.statement(name).unwrap(), &mut text).unwrap();
    text
}

fn plan_of<'p>(s: &Schema<'_>, p: &'p Plans, name: &str) -> &'p Plan {
    p.statement(s.statement(name).unwrap()).unwrap()
}

/// A query's first lookup.
fn first_lookup(s: &Schema<'_>, p: &Plans, name: &str) -> Lookup {
    match plan_of(s, p, name).body {
        Body::Query(sel) => p.lookups()[p.selects()[sel as usize].sources.start as usize],
        Body::Command(_) => panic!("{name} is a command"),
    }
}

fn column_name<'a>(s: &Schema<'a>, column: u32) -> &'a str {
    s.text(s.columns()[column as usize].name)
}

fn fixed<'a>(s: &Schema<'a>, p: &Plans, l: &Lookup) -> Vec<&'a str> {
    l.fixed
        .ids()
        .map(|k| column_name(s, p.keys()[k as usize].column))
        .collect()
}

/// Every write node of a command, in step order.
fn writes(s: &Schema<'_>, p: &Plans, name: &str) -> Vec<WritePlan> {
    let Body::Command(run) = plan_of(s, p, name).body else {
        panic!("{name} is a query")
    };
    run.ids()
        .filter_map(|i| match p.nodes()[i as usize].kind {
            NodeKind::Write(w) => Some(p.writes()[w as usize]),
            _ => None,
        })
        .collect()
}

#[test]
fn every_statement_of_both_fixtures_plans() {
    for src in [EXAMPLE, MTA] {
        let s = schema(src);
        let p = plans(&s);
        assert_eq!(p.plans().len(), s.statements().len());
        for i in 0..s.statements().len() {
            let plan = p.statement(i as u16).unwrap();
            let b = plan.bounds;
            assert!(b.visits <= VISITS_MAX && b.row_writes <= ROW_WRITES_MAX);
            assert!(b.tree_ops <= TREE_OPS_MAX && b.log_bytes <= LOG_MAX);
            assert!(b.blob_changes <= BLOB_CHANGES_MAX && b.work_bytes <= WORK_MAX);
            let mut text = String::new();
            p.explain(&s, i as u16, &mut text).unwrap();
            assert!(text.contains("bounds: visits"), "{text}");
        }
        // Every source a statement reads has a planned lookup, and
        // every program's code lies in the instruction arena.
        for program in p.programs() {
            assert!(program.code.start as usize + program.code.len as usize <= p.instrs().len());
            assert!(program.stack <= STACK_MAX);
        }
        assert!(p.bytes() <= PLAN_BYTES);
    }
}

#[test]
fn the_design_example_plans_as_worked_by_hand() {
    let s = schema(EXAMPLE);
    let p = plans(&s);

    // changes_page: the primary key with `account` fixed and the row
    // comparison as an exclusive lower bound on (sequence, operation).
    let l = first_lookup(&s, &p, "changes_page");
    assert_eq!(l.path, Path::Primary);
    assert_eq!(fixed(&s, &p, &l), ["account"]);
    assert_eq!(l.lo.kind, BoundKind::Exclusive);
    assert_eq!(l.lo.parts.len, 2);
    assert_eq!(l.hi.kind, BoundKind::Open);
    assert_eq!(l.residual.len, 0);
    assert!(!l.unique && !l.reverse);
    assert_eq!((l.limit, l.rows, l.visits), (128, 128, 128));
    // sequence u64, operation u32, kind u8, object bytes(16) and a
    // bitmap byte: 30 bytes a row.
    let b = plan_of(&s, &p, "changes_page").bounds;
    assert_eq!(b.visits, 128);
    assert_eq!((b.result_rows, b.result_bytes), (128, 128 * 30));
    assert_eq!((b.row_writes, b.tree_ops, b.log_bytes), (0, 0, 0));

    // rename, by hand. accounts: key 16, row 2 + 8 + 8 + 1 = 19.
    // mailboxes: key 32, row 2 + 1,026 + 16 + 66 + 8 + 1 = 1,119.
    // changes: key 28, row 2 + 1 + 16 + 1 = 20.
    //   require one accounts         visits 1
    //   let seq = update accounts    visits 1, write 1, op 1,
    //                                log 11 + 16 + 19 = 46
    //   for box in $ids (256):
    //     update mailboxes (name and changed: no index maintained)
    //                                visits 1, write 1, op 1,
    //                                log 11 + 32 + 1,119 = 1,162
    //     insert changes             visits 1 conflict + 2 parent
    //                                check, write 1, op 1,
    //                                log 11 + 28 + 20 = 59
    //   return seq                   its let's 1 row of 8 + 1 bytes
    //                                after their u32 count
    // Working memory peaks at the loop's update: the let's row, 9; the
    // mailboxes register, its key and row 32 + 1,119 and three key
    // buffers of 32; the new row beside it, 1,151, and the largest
    // entry, by_role's: key 16 + 66 + a 16-byte suffix when role is
    // null, value 16.
    let b = plan_of(&s, &p, "rename").bounds;
    assert_eq!(b.visits, 1 + 1 + 256 * 4);
    assert_eq!(b.row_writes, 1 + 256 * 2);
    assert_eq!(b.tree_ops, 1 + 256 * 2);
    assert_eq!(b.log_bytes, 46 + 256 * (1_162 + 59));
    assert_eq!(b.fk_checks, 256);
    assert_eq!((b.result_rows, b.result_bytes), (1, 4 + 9));
    assert_eq!(b.work_bytes, 9 + (1_151 + 3 * 32) + 1_151 + (98 + 16));
    let w = writes(&s, &p, "rename");
    assert_eq!(w.len(), 3);
    assert_eq!(w[1].indexes, 0, "name and changed are in no index");
    assert_eq!(w[2].conflict, OnConflict::Ignore);
    let Body::Command(run) = plan_of(&s, &p, "rename").body else {
        panic!()
    };
    let kinds: Vec<_> = run.ids().map(|i| p.nodes()[i as usize].kind).collect();
    assert!(matches!(kinds[0], NodeKind::Require { one: true, .. }));
    assert!(matches!(kinds[1], NodeKind::LetWrite { slot: 0 }));
    assert!(matches!(
        kinds[3],
        NodeKind::For {
            over: Over::Array(2),
            iterations: 256,
            ..
        }
    ));
    assert!(matches!(kinds[6], NodeKind::ReturnRows { slot: 0 }));
    // `changed = seq` reads the let's one row.
    let set = w[1].assigns;
    let prog = p.programs()[p.assigns()[set.start as usize + 1] as usize];
    assert_eq!(
        p.instrs()[prog.code.start as usize],
        Instr::Let { slot: 0, item: 0 }
    );
}

#[test]
fn the_mta_store_plans_with_its_paths_and_bounds() {
    let s = schema(MTA);
    let p = plans(&s);

    // A keyset page through an index, joined by full primary key.
    let Body::Query(sel) = plan_of(&s, &p, "mailbox_page").body else {
        panic!()
    };
    let sp = p.selects()[sel as usize];
    let m = p.lookups()[sp.sources.start as usize];
    let e = p.lookups()[sp.sources.start as usize + 1];
    assert!(matches!(m.path, Path::Index(_)));
    assert_eq!(fixed(&s, &p, &m), ["account", "mailbox_id"]);
    assert_eq!(m.lo.kind, BoundKind::Exclusive);
    // An index entry and the row it names are two visits.
    assert_eq!((m.rows, m.visits), (256, 2 * 256));
    assert_eq!(fixed(&s, &p, &e), ["account", "id"]);
    assert!(e.unique);
    assert_eq!((e.rows, e.visits, e.reg), (1, 1, 1));
    // 512 outer visits, one inner each; m.email_id, e.received and
    // e.thread_id: 16 + 8 + 16 + 1 = 41 bytes a row.
    assert_eq!(sp.bounds.visits, 512 + 256);
    assert_eq!(sp.bounds.result_rows, 256);
    assert_eq!(sp.bounds.result_bytes, 256 * 41);

    // The trigram path: scope fixed; a count for 64 of a text(256)
    // term's 254 trigrams and the overflow list's; `scan` its blocks,
    // parts and candidates, each a visit, a candidate's number mapped
    // among them; and the row of each of the 100 it yields.
    let l = first_lookup(&s, &p, "search_text");
    assert!(matches!(l.path, Path::Trigram { .. }));
    assert_eq!(fixed(&s, &p, &l), ["account"]);
    assert_eq!((l.rows, l.visits), (100, 65 + 4096 + 100));
    assert_eq!(l.residual.len, 0);

    // `in $ids` probes: 64 of them, the limit bounding their rows
    // together, and each probe's end a visit but the one the limit
    // stops in; their sorted keys are
    // 64 × (16 + 1,005) bytes, held beside the register: key 16 +
    // 1,005 + 16 = 1,037, row 2 + 1 + 8 = 11, three key buffers; and
    // the key program's one value.
    let l = first_lookup(&s, &p, "anchors");
    assert_eq!(l.probes, 64);
    assert!(matches!(
        p.keys()[l.fixed.start as usize + 1].value,
        KeyValue::Array(1)
    ));
    assert_eq!((l.rows, l.visits), (1024, 1024 + 64 - 1));
    assert_eq!(plan_of(&s, &p, "anchors").bounds.visits, 1024 + 64 - 1);
    assert_eq!(
        plan_of(&s, &p, "anchors").bounds.work_bytes,
        (1_037 + 11 + 3 * 1_037) + 64 * 1_021 + VALUE_BYTES
    );

    // A full unique key needs no limit; exists is a lookup of one row
    // whose residual a unique key makes one visit.
    let l = first_lookup(&s, &p, "certificate");
    assert!(l.unique);
    assert_eq!(
        plan_of(&s, &p, "recipient_replies").bounds.visits,
        1000 + 1000
    );

    // count counts at most its limit and returns one u32.
    let b = plan_of(&s, &p, "keyword_count").bounds;
    assert_eq!((b.visits, b.result_rows, b.result_bytes), (1000, 1, 4));

    // claim_due: a range on a nullable column keeps nulls out, the
    // residual takes `scan`.
    let w = writes(&s, &p, "claim_due");
    let l = p.lookups()[w[0].source as usize];
    assert_eq!(l.fixed.len, 0);
    assert_eq!(l.lo.kind, BoundKind::NotNull);
    assert_eq!(l.hi.kind, BoundKind::Inclusive);
    assert_eq!(l.residual.len, 1);
    assert_eq!((l.rows, l.visits), (16, 256));
    assert_eq!(w[0].indexes, 0, "lease_until is in no index");

    // expire_leases, by hand: nothing fixed, the residuals scanned.
    // recipients: key 16 + 16 + 2 = 34; index due: next_attempt 9 and
    // the key's columns 34 = 43, no suffix. A row deleted: the row
    // and its entry, log (7 + 34) + (7 + 43) = 91. Its cursor may pass
    // the statement's own 512 deletes in recipients: the delete and
    // the tree row it hides, two visits each.
    let b = plan_of(&s, &p, "expire_leases").bounds;
    assert_eq!(b.visits, 4096 + 2 * 512);
    assert_eq!(b.row_writes, 512);
    assert_eq!(b.tree_ops, 512 * 2);
    assert_eq!(b.log_bytes, 512 * 91);

    // destroy_email: the email and its cascades, memberships 1,024,
    // keywords 256, anchors 64, search 1, then the account, a change
    // and an audit row.
    let b = plan_of(&s, &p, "destroy_email").bounds;
    assert_eq!(b.row_writes, 1 + 1024 + 256 + 64 + 1 + 3);
    let emails = s.table("emails").unwrap();
    assert_eq!(p.tables()[emails as usize].cascade_depth, 1);
    // Blob references: the blob row and the search candidate.
    assert_eq!(plan_of(&s, &p, "receive").bounds.blob_changes, 2);
    assert_eq!(plan_of(&s, &p, "destroy_email").bounds.blob_changes, 1);
}

#[test]
fn explain_shows_paths_probes_residuals_and_bounds() {
    let s = schema(MTA);
    let p = plans(&s);
    let text = explain(&s, &p, "claim_due");
    for want in [
        "command claim_due",
        "let claimed =",
        "update recipients: rows 16",
        "lookup recipients by index due, limit 16, scan 256: rows 16, visits 256",
        "from past nulls",
        "to inclusive: next_attempt <= now()",
        "residual lease_until is null or (lease_until < now())",
        "sets lease_until; maintains no index",
    ] {
        assert!(text.contains(want), "{want:?} not in\n{text}");
    }
    let text = explain(&s, &p, "anchors");
    assert!(text.contains("64 probes"), "{text}");
    assert!(text.contains("fix message_id in $ids"), "{text}");
    let text = explain(&s, &p, "search_text");
    assert!(text.contains("by trigram index by_text"), "{text}");
    assert!(text.contains("term $term"), "{text}");
    // A column fixed by one value shows it; working memory is the
    // statement's peak, on its line alone.
    let text = explain(&s, &p, "rename");
    assert!(text.contains("fix id = $account"), "{text}");
    assert!(text.contains("fix account = $account"), "{text}");
    assert_eq!(text.matches("memory").count(), 1, "{text}");
    let line = text.lines().position(|l| l.contains("memory"));
    assert_eq!(line, Some(1), "{text}");
}

#[test]
fn an_update_cannot_move_rows_along_the_index_it_reads() {
    let e = refuses(
        "command m(x bytes(16), y text(64)) for r {
            update t using by_d set d = $y where a = $x and d is not null limit 5; }",
        ErrorKind::Path,
        "an update cannot change a column of the index it reads by",
    );
    assert!(e.statement.is_some());
    // A column outside the path moves nothing.
    let src = with(
        "command m(x u64, y text(64)) for r {
            update t using by_c set d = $y where c = $x limit 5; }",
    );
    plans(&schema(&src));
}

#[test]
fn a_cursor_counts_the_deletes_its_statement_made_ahead_of_it() {
    let src = with(
        "command d(x bytes(16)) for r {
            delete from t where a = $x limit 10;
            let n = select count(*) from t where a = $x limit 100; }
        command k(x bytes(16)) for r {
            let n = select count(*) from t where a = $x limit 100; }",
    );
    let s = schema(&src);
    let p = plans(&s);
    let w = writes(&s, &p, "d");
    let l = p.lookups()[w[0].source as usize];
    // Each of the ten deletes in t is a delete the cursors over t may
    // pass and the row it hides, two visits; the delete's own lookup,
    // 10 rows and its end, included.
    assert_eq!(l.visits, 10 + 2 * 10);
    let count = |name: &str| {
        let Body::Command(run) = plan_of(&s, &p, name).body else {
            panic!()
        };
        let NodeKind::LetSelect { select, .. } = p.nodes()[run.start as usize + 1].kind else {
            panic!()
        };
        p.lookups()[s.selects()[select as usize].sources.start as usize].visits
    };
    assert_eq!(count("d"), 100 + 2 * 10);
    let Body::Command(run) = plan_of(&s, &p, "k").body else {
        panic!()
    };
    let NodeKind::LetSelect { select, .. } = p.nodes()[run.start as usize].kind else {
        panic!()
    };
    assert_eq!(
        p.lookups()[s.selects()[select as usize].sources.start as usize].visits,
        100
    );
}

/// A blob's `contains` term of `bytes(N)` is bounded as one of
/// `bytes(..N)` or `text(N)`: its trigrams' working memory and the
/// counts it ranks, not those of an empty term.
#[test]
fn a_fixed_bytes_term_is_bounded_as_any_other() {
    let q = |name: &str, ty: &str| {
        format!(
            "query {name}(x bytes(16), y {ty}) for r {{ select id from bt \
             where a = $x and e contains $y limit 5 scan 9 }}\n"
        )
    };
    let src = with(&format!(
        "table bt {{ a bytes(16), id u32, e blob, primary key (a, id), \
         trigram index bte (a; e), }}\n{}{}{}{}",
        q("qt", "text(500)"),
        q("qv", "bytes(..500)"),
        q("qf", "bytes(500)"),
        q("q3", "bytes(3)"),
    ));
    let s = schema(&src);
    let p = plans(&s);
    let b = |name| plan_of(&s, &p, name).bounds;
    let (qt, qv, qf, q3) = (b("qt"), b("qv"), b("qf"), b("q3"));
    assert_eq!((qf.visits, qf.work_bytes), (qt.visits, qt.work_bytes));
    assert_eq!((qf.visits, qf.work_bytes), (qv.visits, qv.work_bytes));
    assert!(qf.work_bytes >= 4 * 500, "{}", qf.work_bytes);
    // A 500-byte term ranks 64 counts and the overflow list's; a
    // 3-byte one its trigram's and the overflow list's.
    assert_eq!(qf.visits - q3.visits, 64 - 1);
    assert_eq!(qf.work_bytes - q3.work_bytes, 4 * (500 - 3));
}

/// A lookup's sorted probe keys and a search's buffers are held from
/// its open, so beneath the `exists` its residuals run: with an
/// `exists` over `big` the peak, each adds to it rather than hiding
/// under it.
#[test]
fn a_residual_exists_runs_over_its_lookups_probe_keys_and_search() {
    let probed = |name: &str, n: u32| {
        format!(
            "query {name}(x bytes(16), bs [u32; {n}]) for r {{ select c from t \
             where a = $x and b in $bs \
             and exists(select id from big where id = t.a and w = 'z') limit 5 scan 9 }}\n"
        )
    };
    let search = |name: &str, ty: &str, ex: bool| {
        let ex = if ex {
            " and exists(select id from big where id = t.a and w = 'z')"
        } else {
            ""
        };
        format!(
            "query {name}(x bytes(16), y {ty}) for r {{ select c from t \
             where a = $x and d contains $y{ex} limit 5 scan 9 }}\n"
        )
    };
    let src = with(&format!(
        "{}{}{}{}{}{}",
        probed("p2", 2),
        probed("p64", 64),
        search("s500", "text(500)", true),
        search("s3", "text(3)", true),
        search("n500", "text(500)", false),
        search("n3", "text(3)", false),
    ));
    let s = schema(&src);
    let p = plans(&s);
    let w = |name| plan_of(&s, &p, name).bounds.work_bytes;
    // Each probe's key: a bytes(16) and b u32.
    assert_eq!(w("p64") - w("p2"), (64 - 2) * (16 + 4));
    // The term's trigrams, as without the `exists`.
    assert_eq!(w("s500") - w("s3"), 4 * (500 - 3));
    assert_eq!(w("n500") - w("n3"), 4 * (500 - 3));
    // The `exists` is the peak: the search's buffers lie under it.
    assert!(w("s3") > w("n3") + 65_000, "{} {}", w("s3"), w("n3"));
}

/// Inside an `exists`, a column of a row bound outside it is known
/// before the inner lookup opens, as a parameter is (rule 1): it fixes
/// the inner path's prefix and bounds its range, under a query's row, a
/// join's earlier source, a lookup two levels out and a write's row
/// alike. Written with its path column inside an expression (`b.k +
/// 0 = a.v`) rather than alone, the same correlation fixes nothing and
/// is a residual, which needs a scan and spends it.
#[test]
fn an_outer_column_narrows_an_exists_as_a_parameter_does() {
    let src = "store x version 1;
role r;
table a { k u64, v u64, w u64, primary key (k), }
table b { k u64, x u64, y u64, primary key (k, x), }
query col(k u64) for r {
    select k from a where k > $k
        and exists(select x from b where b.k = a.v and b.x > a.w)
    limit 4 scan 8 }
query param(k u64, v u64, w u64) for r {
    select k from a where k > $k
        and exists(select x from b where b.k = $v and b.x > $w)
    limit 4 scan 8 }
query resid(k u64) for r {
    select k from a where k > $k
        and exists(select x from b where b.k + 0 = a.v and b.x > a.w scan 9)
    limit 4 scan 8 }
query joined(k u64) for r {
    select a.k, c.k from a join a as c limit 2 scan 3 on c.k > a.k
        and exists(select x from b where b.k = c.v and b.x > a.w)
    where a.k = $k }
query nested(k u64) for r {
    select k from a where k = $k
        and exists(select x from b where b.k = a.v
            and exists(select x from b as d where d.k = a.w and d.x = b.y) scan 4) }
command drop_col(k u64) for r {
    delete from a where k = $k
        and exists(select x from b where b.k = a.v and b.x > a.w); }
";
    let s = schema(src);
    let p = plans(&s);
    let visits = |name| plan_of(&s, &p, name).bounds.visits;
    let col = explain(&s, &p, "col");
    for want in [
        "lookup b by primary key: rows 1, visits 1",
        "fix k = a.v",
        "from exclusive: b.x > a.w",
    ] {
        assert!(col.contains(want), "{want:?} not in\n{col}");
    }
    assert!(!col.contains("residual b."), "{col}");
    // The parameter's form plans the inner lookup alike; it reads no
    // row, so it is a guard run once.
    let param = explain(&s, &p, "param");
    assert!(
        param.contains("lookup b by primary key: rows 1, visits 1"),
        "{param}"
    );
    assert!(param.contains("guard exists"), "{param}");
    // The outer walk's 8 visits, each judging its row by one get or
    // cursor visit, against the residual form's scan of 9 each.
    assert_eq!(visits("col"), 8 + 8);
    assert_eq!(visits("resid"), 8 + 8 * 9);
    let resid = explain(&s, &p, "resid");
    assert!(resid.contains("residual (b.k + 0) = a.v"), "{resid}");
    let joined = explain(&s, &p, "joined");
    assert!(joined.contains("fix k = c.v"), "{joined}");
    assert!(joined.contains("from exclusive: b.x > a.w"), "{joined}");
    let nested = explain(&s, &p, "nested");
    assert!(nested.contains("fix k = a.w"), "{nested}");
    assert!(nested.contains("fix x = b.y"), "{nested}");
    assert!(
        nested.contains("lookup b as d by primary key, unique"),
        "{nested}"
    );
    let drop = explain(&s, &p, "drop_col");
    assert!(drop.contains("fix k = a.v"), "{drop}");
    assert!(drop.contains("from exclusive: b.x > a.w"), "{drop}");
    // Without its scan, the residual form is refused.
    let unscanned = src.replace("b.x > a.w scan 9)", "b.x > a.w)");
    let e = refused(&unscanned);
    assert_eq!(e.kind, ErrorKind::Residual, "{e:?}");
}

/// A store to build refusing cases on.
const BASE: &str = "store s version 1; role r; abort a = 1;
table t { a bytes(16), b u32, c u64, d text(64)?, e blob,
          primary key (a, b, c),
          index by_c (c), unique index by_d (a, d) where d is not null,
          trigram index tri (a; d), }
table u { id bytes(16), t bytes(16), v u64, w text(100), primary key (id),
          index by_t (t), }
table big { id bytes(16), w text(65000), primary key (id), }
";

fn with(decls: &str) -> String {
    format!("{BASE}{decls}")
}

fn refuses(decls: &str, kind: ErrorKind, message: &str) -> Error {
    let src = with(decls);
    let e = refused(&src);
    assert_eq!((e.kind, e.message), (kind, message), "{decls}");
    assert!(e.line > 1 && e.column >= 1, "{e:?}");
    e
}

#[test]
fn every_rule_refuses_its_case() {
    use ErrorKind::*;
    // Rule 1: a column fixed without the ones before it.
    refuses(
        "query q(p u32) for r { select c from t where b = $p limit 5 }",
        Residual,
        "an equality on a path column whose earlier columns are not fixed is a residual; it needs `scan M`",
    );
    // Rule 1: a range not on the column after the fixed prefix.
    refuses(
        "query q(x bytes(16), y u64) for r { select c from t where a = $x and c > $y limit 5 }",
        Residual,
        "a range not on the path column after the fixed prefix is a residual; it needs `scan M`",
    );
    // Rule 1: a partial index without its predicate.
    refuses(
        "query q(x bytes(16), y text(64)) for r { select b from t using by_d where a = $x and d = $y }",
        Partial,
        "a partial index is a path only when the `where` holds its predicate",
    );
    // Rule 2: a contains query has no key order.
    refuses(
        "query q(x bytes(16), y text(9)) for r { select b from t where a = $x and d contains $y order by key limit 5 scan 9 }",
        Order,
        "a `contains` query has no key order; drop `order by`",
    );
    // Rule 3: a lookup that is not a full unique key needs `limit`.
    refuses(
        "query q(x bytes(16)) for r { select c from t where a = $x }",
        Unbounded,
        "a lookup that is not a full unique key needs `limit N`",
    );
    refuses(
        "command q(x bytes(16)) for r { delete from t where a = $x; }",
        Unbounded,
        "a lookup that is not a full unique key needs `limit N`",
    );
    // Rule 4: a residual without `scan`.
    refuses(
        "query q(x bytes(16)) for r { select c from t where a = $x and d is null limit 5 }",
        Residual,
        "a predicate beyond the access path is a residual filter; it needs `scan M`",
    );
    refuses(
        "command q(x bytes(16)) for r { require none t where a = $x and d is null else a; }",
        Residual,
        "a predicate beyond the access path is a residual filter; it needs `scan M`",
    );
    // Rule 5: an inner join without bounds of its own.
    refuses(
        "query q(x bytes(16)) for r { select u.v from u as p join u using by_t on u.t = p.id where p.id = $x }",
        Unbounded,
        "a join that is not a full unique key needs its own `limit N`",
    );
    refuses(
        "query q(x bytes(16)) for r { select v from u as p where p.id = $x and exists(select u.id from u using by_t join u as k on k.id = u.id where u.t = p.id) }",
        Residual,
        "an `exists` over a join reads its first source with `scan M`",
    );
    // Rule 6: contains without a trigram index, with its scope unfixed,
    // without scan, and on a join's source.
    refuses(
        "query q(x bytes(16), y text(9)) for r { select v from u where id = $x and w contains $y limit 5 scan 9 }",
        Contains,
        "`contains` needs a trigram index on its column",
    );
    refuses(
        "query q(y text(9)) for r { select b from t where d contains $y limit 5 scan 9 }",
        Contains,
        "`contains` needs its trigram index's scope fixed by equality",
    );
    refuses(
        "query q(x bytes(16), y text(9)) for r { select b from t where a = $x and d contains $y limit 5 }",
        Contains,
        "`contains` needs `scan M`",
    );
    refuses(
        "query q(x bytes(16), y text(9)) for r { select u.v from u join t limit 3 scan 3 on t.a = u.id where u.id = $x and t.d contains $y limit 5 scan 9 }",
        Contains,
        "`contains` searches the first source of a query, not a join's",
    );
    refuses(
        "query q(x bytes(16), y text(9)) for r { select b from t using by_c where a = $x and d contains $y limit 5 scan 9 }",
        Contains,
        "`contains` reads through its trigram index; `using` names no other path",
    );
    // A `for` multiplying writes past 4,096, refused at the `for`.
    let many = "command q(xs [bytes(16); 1024]) for r { for x in $xs {
            insert u (id, t, v, w) values (x, x, 1, '') on conflict ignore;
            insert u (id, t, v, w) values (x, x, 2, '') on conflict ignore;
            insert u (id, t, v, w) values (x, x, 3, '') on conflict ignore;
            insert u (id, t, v, w) values (x, x, 4, '') on conflict ignore;
            insert u (id, t, v, w) values (x, x, 5, '') on conflict ignore;
        } }";
    let e = refuses(many, Bounds, "over 4,096 row writes");
    assert_eq!(&with(many)[e.offset as usize..][..3], "for");
    // A query row past one frame.
    refuses(
        "query q(x bytes(16)) for r { select w, w, w, w, w from big where id = $x }",
        Bounds,
        "a query's result row is at most one frame, 256 KiB",
    );
    // A command's result past the receipt's 16 KiB.
    refuses(
        "command q(x bytes(16)) for r { let k = select w from u using by_t where t = $x limit 200; return k; }",
        Bounds,
        "a command's result over 16 KiB",
    );
    // Let rows past the execution arena.
    refuses(
        "command q(x bytes(16)) for r { let k = select w from big where id = $x; let j = select w from big as g where g.id = $x; let i = select w from big as h where h.id = $x; let m = select w from big as n where n.id = $x; let o = select w from big as y where y.id = $x; }",
        Bounds,
        "over 256 KiB of working memory",
    );
    // A let over 1,024 rows, multiplied by its join.
    refuses(
        "command q(x bytes(16)) for r { let k = select u.v from u using by_t join u as j using by_t limit 2 on j.t = u.id where u.t = $x limit 1000; }",
        Let,
        "a let holds at most 1,024 rows",
    );
    // A let used as a value must be one row.
    refuses(
        "command q(x bytes(16)) for r { let k = select v from u using by_t where t = $x limit 5; update u set v = k where id = $x; }",
        Let,
        "a let used as a value must be one row: a full unique key, a `count`, `limit 1`, or an insert",
    );
    // Visits past 65,535 through nested loops: a command's transaction
    // reads the catalog head first.
    refuses(
        "command q(xs [bytes(16); 1024]) for r { for x in $xs { for y in $xs { require one u where id = y else a; } } }",
        Bounds,
        "a command's statement over 65,535 row visits",
    );
}

/// A statement changes at most its transaction's 1,024 blob references
/// (DESIGN.md §12), td-mta's largest destroy: a delete of a blob row
/// loses one, 1,024 in a `for` plan and one more delete is refused.
#[test]
fn a_statement_changes_at_most_1024_blob_references() {
    assert_eq!(BLOB_CHANGES_MAX, 1_024);
    let table = "table bl { id bytes(16), e blob, primary key (id), }";
    let each = "for x in $xs { delete from bl where id = x; }";
    let at = format!("{table} command q(xs [bytes(16); 1024]) for r {{ {each} }}");
    let src = with(&at);
    let s = schema(&src);
    let p = plans(&s);
    assert_eq!(plan_of(&s, &p, "q").bounds.blob_changes, 1_024);
    let past = format!(
        "{table} command q(xs [bytes(16); 1024], y bytes(16)) for r {{ {each} \
         delete from bl where id = $y; }}"
    );
    refuses(&past, ErrorKind::Bounds, "over 1,024 blob changes");
}

/// A `contains` term is read before its search (DESIGN.md §13, rule
/// 6): it reads no column, its own source's before any row or a
/// join's, and holds no `exists`, which no place would resume. Each is
/// refused at the term; the same term over parameters plans.
#[test]
fn a_contains_term_reads_no_column_and_holds_no_exists() {
    const TERM: &str = "a `contains` term reads no column and holds no `exists`";
    let query = |cond: &str| {
        format!(
            "query q(x bytes(16), y text(9)) for r {{ select b from t where a = $x \
             and d contains case when {cond} then $y else 'zzz' end limit 5 scan 9 }}"
        )
    };
    let src = with(&query("len($y) > 3"));
    let s = schema(&src);
    let p = plans(&s);
    assert!(explain(&s, &p, "q").contains("by trigram index tri"));
    let at_term = |decls: &str, want: &str| {
        let e = refuses(decls, ErrorKind::Contains, TERM);
        let src = with(decls);
        let near = near(&schema(&src), e.offset).to_string();
        assert!(near.starts_with(want), "{near:?} not {want:?}");
    };
    // An `exists` that takes a place, and one over a full unique key,
    // which takes none, alike.
    let placed = "exists(select v from u using by_t where t = $x and v + 0 > 5 scan 2)";
    at_term(&query(placed), "case when exists");
    at_term(
        &query("exists(select v from u where id = $x)"),
        "case when exists",
    );
    // Its own source's column, read before any row.
    at_term(&query("b > 0"), "case when b");
    at_term(
        "query q(x bytes(16)) for r { select b from t where a = $x \
         and d contains d limit 5 scan 9 }",
        "d limit",
    );
    // A join's column.
    at_term(
        "query q(x bytes(16)) for r { select t.b from t join u on u.id = t.a \
         where t.a = $x and t.d contains u.w limit 5 scan 9 }",
        "u.w limit",
    );
}

#[test]
fn paths_take_partial_indexes_descending_ranges_and_guards() {
    let src = with(
        "table v { a bytes(16), at time, n u32?, primary key (a, at desc), index by_n (a, n), }
        query part(x bytes(16), y text(64)) for r {
            select b from t using by_d where a = $x and d = $y and d is not null }
        query recent(x bytes(16), since time) for r {
            select at from v where a = $x and at > $since limit 10 }
        query nulls(x bytes(16), most u32) for r {
            select at from v using by_n where a = $x and n < $most limit 10 }
        query guarded(x bytes(16), ok bool) for r {
            select v from u where id = $x and $ok }
        query both(x bytes(16)) for r {
            select v from u where id in ($x, $x) limit 2 }",
    );
    let s = schema(&src);
    let p = plans(&s);
    // The predicate held, the partial unique index is a unique path.
    let l = first_lookup(&s, &p, "part");
    assert!(matches!(l.path, Path::Index(_)));
    assert!(l.unique && l.partial != NONE && l.residual.len == 0);
    assert_eq!(fixed(&s, &p, &l), ["a", "d"]);
    // `at > $since` on a descending column bounds encoded keys from
    // above.
    let l = first_lookup(&s, &p, "recent");
    assert_eq!(
        (l.lo.kind, l.hi.kind),
        (BoundKind::Open, BoundKind::Exclusive)
    );
    // `n < $most` on a nullable ascending column starts past its nulls.
    let l = first_lookup(&s, &p, "nulls");
    assert_eq!(
        (l.lo.kind, l.hi.kind),
        (BoundKind::NotNull, BoundKind::Exclusive)
    );
    // A condition on no source is a guard, tested once.
    let Body::Query(sel) = plan_of(&s, &p, "guarded").body else {
        panic!()
    };
    assert_eq!(p.selects()[sel as usize].guard.len, 1);
    assert!(first_lookup(&s, &p, "guarded").unique);
    // Two probes on a full key are not one row: `limit` bounds them.
    let l = first_lookup(&s, &p, "both");
    assert!(!l.unique);
    assert_eq!((l.probes, l.rows), (2, 2));
    let e = refuses(
        "query both(x bytes(16)) for r { select v from u where id in ($x, $x) }",
        ErrorKind::Unbounded,
        "a lookup that is not a full unique key needs `limit N`",
    );
    assert_eq!(e.statement, Some(0));
}

#[test]
fn limits_validation_already_holds_refuse_before_planning() {
    // `limit` past 4,096 and lookups five deep are the parser's and
    // validator's to refuse; planning never sees them.
    let e = Schema::parse(
        with("query q(x bytes(16)) for r { select c from t where a = $x limit 4097 }").as_bytes(),
        &budget(),
    )
    .err()
    .unwrap();
    assert_eq!(
        (e.kind, e.message),
        (SchemaError::Limit, "limit N is 1 to 4,096")
    );
    let deep = "query q(x bytes(16)) for r { select a.v from u as a join u as b on b.id = a.id
        join u as c on c.id = a.id join u as d on d.id = a.id join u as e on e.id = a.id
        where a.id = $x and exists(select id from u as f where f.id = $x) }";
    let e = Schema::parse(with(deep).as_bytes(), &budget())
        .err()
        .unwrap();
    assert_eq!(
        (e.kind, e.message),
        (SchemaError::Limit, "lookups nest at most 4 deep")
    );
}

#[test]
fn a_query_cuts_at_most_8_lookups_and_one_without_makes_512_gets() {
    use ErrorKind::*;
    // Each `exists` over `by_t` walks, a place in the continuation; the
    // outer get is one full unique key and takes none.
    let walks = |n: usize| {
        let x: Vec<String> = (0..n)
            .map(|i| {
                format!("exists(select k{i}.id from u as k{i} using by_t where k{i}.t = u.id)")
            })
            .collect();
        format!(
            "query q(x bytes(16)) for r {{ select v from u where id = $x and {} }}",
            x.join(" and ")
        )
    };
    let src = with(&walks(8));
    let s = schema(&src);
    let p = plans(&s);
    let ls: Vec<&Lookup> = p.lookups().iter().filter(|l| l.planned).collect();
    let places: Vec<u8> = ls.iter().map(|l| l.place).collect();
    assert_eq!(places, [NO_PLACE, 0, 1, 2, 3, 4, 5, 6, 7]);
    assert!(ls.iter().skip(1).all(|l| l.under == (l.place, l.place + 1)));
    assert_eq!(ls[0].under, (0, 8));
    refuses(
        &walks(9),
        Bounds,
        "a query walks at most 8 lookups, its joins and `exists` that are not one full unique key",
    );
    // Without places, its gets stay within a query's storage reads:
    // `exists` conjoined as a balanced tree, within an expression's
    // height.
    fn all(x: &[String]) -> String {
        match x {
            [one] => one.clone(),
            _ => {
                let (a, b) = x.split_at(x.len() / 2);
                format!("({} and {})", all(a), all(b))
            }
        }
    }
    let gets = |n: usize| {
        let x: Vec<String> = (0..n)
            .map(|i| format!("exists(select k{i}.v from u as k{i} where k{i}.id = u.t)"))
            .collect();
        format!(
            "query q(x bytes(16)) for r {{ select v from u where id = $x and {} }}",
            all(&x)
        )
    };
    let src = with(&gets(511));
    let s = schema(&src);
    plans(&s);
    refuses(
        &gets(512),
        Bounds,
        "a query of single gets makes at most 512, fewer of rows past the 4,000-byte inline limit",
    );
    // A get of a row that may span overflow pages reads them too: a
    // 20,000-byte column's are 2, 10 pages a get, 409 gets.
    let wide = |n: usize| {
        let x: Vec<String> = (0..n)
            .map(|i| format!("exists(select k{i}.id from w as k{i} where k{i}.id = u.t)"))
            .collect();
        format!(
            "table w {{ id bytes(16), body text(20000), primary key (id), }}\n\
             query q(x bytes(16)) for r {{ select v from u where id = $x and {} }}",
            all(&x)
        )
    };
    let src = with(&wide(408));
    let s = schema(&src);
    let w = &s.tables()[s.tables().len() - 1];
    assert_eq!(
        td_db_types::overflow_pages(w.key_max as usize, w.row_max as usize),
        2
    );
    plans(&s);
    // The bound is the statement's: beside the wide table, a query of
    // the narrow one still makes 511 gets.
    let both = format!(
        "{}\n{}",
        wide(408),
        gets(511).replacen("query q(", "query q2(", 1)
    );
    let src = with(&both);
    plans(&schema(&src));
    refuses(
        &wide(409),
        Bounds,
        "a query of single gets makes at most 512, fewer of rows past the 4,000-byte inline limit",
    );
}

const CASCADES: &str = "store s version 1; role r;
table p { id bytes(16), primary key (id), }
table c1 { p bytes(16), n u32, primary key (p, n),
           foreign key (p) references p on delete cascade(4096), }
table c2 { p bytes(16), n u32, primary key (p, n),
           foreign key (p) references p on delete cascade(1), }
";

#[test]
fn cascades_are_bounded_and_refused_past_their_limits() {
    // Within: one parent, 4,096 children of c1 and one of c2.
    let src = format!(
        "{CASCADES}command d(x bytes(16)) for r {{ delete from c1 where p = $x and n = 0; }}
         command e(x bytes(16)) for r {{ delete from c2 where p = $x and n = 0; }}"
    );
    let s = schema(&src);
    let p = plans(&s);
    assert_eq!(plan_of(&s, &p, "d").bounds.row_writes, 1);
    // A cascade's rows are working memory below the deleted one: p's
    // register, key 16 and row 2, three key buffers; cb's row read on
    // its primary key, key 16 + 4, row 2 + 1 + 2 + 10,000, and three
    // key buffers of 20.
    let src = "store s version 1; role r;
        table p { id bytes(16), primary key (id), }
        table cb { p bytes(16), n u32, w text(10000), primary key (p, n),
                   foreign key (p) references p on delete cascade(1), }
        command d(x bytes(16)) for r { delete from p where id = $x; }";
    let s = schema(src);
    let p = plans(&s);
    assert_eq!(
        plan_of(&s, &p, "d").bounds.work_bytes,
        (16 + 2 + 3 * 16) + (20 + 10_005 + 3 * 20)
    );
    // Past: a parent delete cascades 4,096 + 1 rows, 4,098 writes.
    let src = format!("{CASCADES}command d(x bytes(16)) for r {{ delete from p where id = $x; }}");
    let e = refused(&src);
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Bounds, "over 4,096 row writes")
    );
    // A cascade back to its own table.
    let e = refused(
        "store s version 1; role r;
         table m { a bytes(16), id bytes(16), parent bytes(16)?, primary key (a, id),
                   foreign key (a, parent) references m on delete cascade(4),
                   index by_parent (a, parent), }
         command d(a bytes(16), id bytes(16)) for r { delete from m where a = $a and id = $id; }",
    );
    assert_eq!(
        (e.kind, e.message),
        (
            ErrorKind::Cascade,
            "a cascade that reaches its own table cannot be bounded"
        )
    );
    // Five levels deep.
    let mut chain =
        String::from("store s version 1; role r; table t0 { id u8, primary key (id), }\n");
    for i in 1..=5 {
        chain.push_str(&format!(
            "table t{i} {{ id u8, primary key (id), foreign key (id) references t{} on delete cascade(1), }}\n",
            i - 1
        ));
    }
    chain.push_str("command d(x u8) for r { delete from t0 where id = $x; }");
    let e = refused(&chain);
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Cascade, "cascades nest at most 4 deep")
    );
    // Four deep is within.
    let four = chain.replace(
        "command d(x u8) for r { delete from t0",
        "command d(x u8) for r { delete from t1",
    );
    let s = schema(&four);
    let p = plans(&s);
    assert_eq!(plan_of(&s, &p, "d").bounds.row_writes, 5);
}

#[test]
fn errors_carry_statement_line_and_column() {
    let e = refuses(
        "query q(x bytes(16)) for r {\n  select c from t\n  where a = $x\n}",
        ErrorKind::Unbounded,
        "a lookup that is not a full unique key needs `limit N`",
    );
    assert_eq!(e.statement, Some(0));
    // `t` of `from t`, on the source's eighth line, column 17.
    assert_eq!((e.line, e.column), (BASE.lines().count() as u32 + 2, 17));
}

/// A test evaluator over the integer, boolean and null values a
/// program's control flow needs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum V {
    Null,
    Int(i128),
    Bool(bool),
}

fn run(p: &Plans, prog: u32, params: &[V]) -> V {
    run_reading(p, prog, params, &mut Vec::new())
}

/// Run, noting each parameter read.
fn run_reading(p: &Plans, prog: u32, params: &[V], read: &mut Vec<u16>) -> V {
    let program = p.programs()[prog as usize];
    let code = &p.instrs()[program.code.range()];
    let mut stack: Vec<V> = Vec::new();
    let mut pc = 0usize;
    while pc < code.len() {
        let mut next = pc + 1;
        match code[pc] {
            Instr::Param(i) => {
                read.push(i);
                stack.push(params[i as usize]);
            }
            Instr::Int { value, .. } => stack.push(V::Int(value as i128)),
            Instr::Bool(b) => stack.push(V::Bool(b)),
            Instr::Null(_) => stack.push(V::Null),
            Instr::Add(_) | Instr::Sub(_) | Instr::Compare(_) => {
                let (r, l) = (stack.pop().unwrap(), stack.pop().unwrap());
                stack.push(match (code[pc], l, r) {
                    (_, V::Null, _) | (_, _, V::Null) => V::Null,
                    (Instr::Add(_), V::Int(a), V::Int(b)) => V::Int(a + b),
                    (Instr::Sub(_), V::Int(a), V::Int(b)) => V::Int(a - b),
                    (Instr::Compare(BinOp::Gt), V::Int(a), V::Int(b)) => V::Bool(a > b),
                    (Instr::Compare(BinOp::Eq), V::Int(a), V::Int(b)) => V::Bool(a == b),
                    other => panic!("{other:?}"),
                });
            }
            Instr::JumpUnlessTrue(to) => {
                if stack.pop().unwrap() != V::Bool(true) {
                    next = to as usize;
                }
            }
            Instr::Jump(to) => next = to as usize,
            Instr::JumpIfFalse(to) => {
                if *stack.last().unwrap() == V::Bool(false) {
                    next = to as usize;
                }
            }
            Instr::JumpIfTrue(to) => {
                if *stack.last().unwrap() == V::Bool(true) {
                    next = to as usize;
                }
            }
            Instr::And | Instr::Or => {
                let (r, l) = (stack.pop().unwrap(), stack.pop().unwrap());
                let and = code[pc] == Instr::And;
                stack.push(match (l, r) {
                    (V::Bool(a), _) | (_, V::Bool(a)) if a != and => V::Bool(a),
                    (V::Bool(a), V::Bool(_)) => V::Bool(a),
                    _ => V::Null,
                });
            }
            Instr::JumpIfNotNull(to) => {
                if *stack.last().unwrap() != V::Null {
                    next = to as usize;
                } else {
                    stack.pop();
                }
            }
            other => panic!("{other:?}"),
        }
        assert!(stack.len() <= program.stack as usize);
        pc = next;
    }
    assert_eq!(stack.len(), 1);
    stack[0]
}

#[test]
fn programs_run_as_compiled() {
    let src = "store s version 1; role r;
        table t { id u8, primary key (id), }
        query q(a u64?, b u64?, c u64) for r {
            select coalesce($a, $b, $c) as x,
                   case when $c > 10 then $c + 1 when $c = 5 then 50 else $c - 1 end as y,
                   case when $c > 10 then $c end as z
            from t where id = 1
        }";
    let s = schema(src);
    let p = plans(&s);
    let Body::Query(sel) = plan_of(&s, &p, "q").body else {
        panic!()
    };
    let items = p.selects()[sel as usize].items;
    let prog = |k: u32| p.items()[(items.start + k) as usize];
    let n = V::Null;
    let i = V::Int;
    assert_eq!(run(&p, prog(0), &[i(1), i(2), i(3)]), i(1));
    assert_eq!(run(&p, prog(0), &[n, i(2), i(3)]), i(2));
    assert_eq!(run(&p, prog(0), &[n, n, i(3)]), i(3));
    assert_eq!(run(&p, prog(1), &[n, n, i(20)]), i(21));
    assert_eq!(run(&p, prog(1), &[n, n, i(5)]), i(50));
    assert_eq!(run(&p, prog(1), &[n, n, i(7)]), i(6));
    assert_eq!(run(&p, prog(2), &[n, n, i(20)]), i(20));
    assert_eq!(run(&p, prog(2), &[n, n, i(7)]), n);
    // Jump chains have no length of their own: a case of 70 arms and a
    // coalesce of 70 values.
    let arms: Vec<String> = (0..70)
        .map(|n| format!("when $c = {n} then $c + {n}"))
        .collect();
    let values = vec!["$a"; 69].join(", ");
    let src = format!(
        "store s version 1; role r; table t {{ id u8, primary key (id), }}
        query q(a u64?, c u64) for r {{
            select case {} end as x, coalesce({values}, $c) as y from t where id = 1 }}",
        arms.join(" ")
    );
    let s = schema(&src);
    let p = plans(&s);
    let Body::Query(sel) = plan_of(&s, &p, "q").body else {
        panic!()
    };
    let items = p.selects()[sel as usize].items;
    let prog = |k: u32| p.items()[(items.start + k) as usize];
    assert_eq!(run(&p, prog(0), &[n, i(69)]), i(138));
    assert_eq!(run(&p, prog(0), &[n, i(0)]), i(0));
    assert_eq!(run(&p, prog(0), &[n, i(70)]), n);
    assert_eq!(run(&p, prog(1), &[n, i(7)]), i(7));
    assert_eq!(run(&p, prog(1), &[i(3), i(7)]), i(3));
    // Literals land decoded in the pool.
    let src = "store s version 1; role r;
        table t { id u8, s text(9), primary key (id), }
        query q() for r { select id from t where id = 1 and s = 'it''s' }";
    let s = schema(src);
    let p = plans(&s);
    assert!(p.instrs().iter().any(|i| matches!(
        i,
        Instr::Literal { at, len: 4, .. } if &p.literals()[*at as usize..][..4] == b"it's"
    )));
}

#[test]
fn planning_allocates_only_at_setup() {
    for src in [EXAMPLE, MTA] {
        let s = schema(src);
        let mut admitted = 0;
        loop {
            let b = limited_budget(admitted);
            match Plans::new(&s, &b) {
                Ok(_) => break,
                Err(e) => {
                    assert_eq!(e.kind, ErrorKind::Alloc);
                    assert_eq!((e.offset, e.line, e.column), (0, 1, 1));
                }
            }
            assert_eq!(b.used(), Budget::metadata_bytes());
            admitted += 1;
            assert!(admitted < 64);
        }
        assert!(admitted > 0);
        let b = limited_budget(admitted);
        let mut p = Plans::allocate(&s, &b).unwrap();
        assert_eq!(
            td_alloc::Reservations::admit_allocation(&b),
            Err(td_alloc::Error)
        );
        p.plan(&s).unwrap();
        p.plan(&s).unwrap();
        drop(p);
        assert_eq!(b.used(), Budget::metadata_bytes());
        assert!(Plans::new(&s, &budget()).is_ok());
    }
}

/// The scratch's bytes for `s`, counted apart from the planner.
fn scratch_bytes(s: &Schema<'_>) -> usize {
    std::mem::size_of::<Conj>() * Counts::of(s).exprs
        + std::mem::size_of::<u16>() * s.steps().len()
        + std::mem::size_of::<u64>() * (s.tables().len() + s.indexes().len())
}

#[test]
fn the_plans_are_charged_to_the_callers_budget() {
    let s = schema(MTA);
    let size = Plans::size(&s);
    let kept = size - scratch_bytes(&s);
    let b = budget();
    let before = b.used();
    let p = Plans::new(&s, &b).unwrap();
    assert_eq!(b.used() - before, kept, "the arenas, the scratch returned");
    assert_eq!(p.bytes(), kept);
    drop(p);
    assert_eq!(b.used(), before, "dropping the plans returns their charge");
    // Planning holds the scratch too: a budget of exactly the size
    // suffices, and one a byte short refuses as an allocation does,
    // with nothing left charged.
    let meta = Budget::metadata_bytes();
    let short = Budget::new(meta + size - 1).unwrap();
    let e = Plans::new(&s, &short).err().unwrap();
    assert_eq!(
        (e.kind, e.offset, e.line, e.column),
        (ErrorKind::Alloc, 0, 1, 1)
    );
    assert_eq!(short.used(), meta);
    let exact = Budget::new(meta + size).unwrap();
    let mut p = Plans::new(&s, &exact).unwrap();
    assert_eq!(exact.used(), meta + kept);
    // Without its scratch it does not plan again.
    let e = p.plan(&s).err().unwrap();
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Limit, "the planner's scratch is released")
    );
}

/// xorshift64*, as the schema fuzz uses.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// Fragments inserted between words: bounds, paths, predicates.
const FRAGMENTS: &[&str] = &[
    "limit 1",
    "limit 4096",
    "scan 1",
    "scan 65536",
    "order by key",
    "order by key desc",
    "and 1 = 1",
    "using by_parent",
    "using by_mailbox",
    "using due",
    "using by_role",
    "using by_text",
    "cascade(4096)",
    "on conflict ignore",
    "for x in $ids {",
    "}",
];

const NUMBERS: &[&str] = &["1", "2", "64", "1024", "4096", "65536"];
const OPERATORS: &[&str] = &["=", "!=", "<", "<=", ">", ">="];

/// Mutate a source word by word, so that it often still validates and
/// changes what planning sees: a word or two dropped, a number or an
/// operator swapped, a clause inserted.
fn mutate(rng: &mut Rng, base: &str) -> String {
    let mut words: Vec<String> = base.split(' ').map(str::to_string).collect();
    for _ in 0..1 + rng.below(3) {
        let at = rng.below(words.len());
        match rng.below(5) {
            0 => {
                let n = (1 + rng.below(2)).min(words.len() - at);
                words.drain(at..at + n);
            }
            1 if words[at].chars().all(|c| c.is_ascii_digit()) && !words[at].is_empty() => {
                words[at] = NUMBERS[rng.below(NUMBERS.len())].to_string();
            }
            2 if OPERATORS.contains(&words[at].as_str()) => {
                words[at] = OPERATORS[rng.below(OPERATORS.len())].to_string();
            }
            _ => words.insert(at, FRAGMENTS[rng.below(FRAGMENTS.len())].to_string()),
        }
        if words.is_empty() {
            break;
        }
    }
    words.join(" ")
}

/// Plan a source if it validates: no panic, and a refusal located in
/// the source with a message.
fn probe(input: &[u8]) -> Option<bool> {
    let b = budget();
    let s = Schema::parse(input, &b).ok()?;
    match Plans::new(&s, &b) {
        Ok(p) => {
            for i in 0..s.statements().len() {
                let mut text = String::new();
                p.explain(&s, i as u16, &mut text).unwrap();
            }
            Some(true)
        }
        Err(e) => {
            assert!(e.offset as usize <= input.len(), "{e:?}");
            assert!(e.line >= 1 && e.column >= 1 && !e.message.is_empty());
            assert_ne!(e.kind, ErrorKind::Tree, "{e:?}");
            // Arenas are sized so that none fills, and every refusal
            // but a reservation's names where in the source.
            assert_ne!(e.message, "a plan arena is full", "{e:?}");
            assert!(e.kind == ErrorKind::Alloc || e.offset > 0, "{e:?}");
            Some(false)
        }
    }
}

#[test]
fn seeded_mutations_of_valid_schemas_never_panic() {
    let mut rng = Rng(0x0b5e_55ed_d0bb_1a11);
    let (mut planned, mut refused, mut validated) = (0, 0, 0);
    for round in 0..4000 {
        let base = if round % 3 == 0 { EXAMPLE } else { MTA };
        let input = mutate(&mut rng, base);
        let input = input.as_bytes();
        match probe(input) {
            Some(true) => planned += 1,
            Some(false) => refused += 1,
            None => {}
        }
        validated += usize::from(Schema::parse(input, &budget()).is_ok());
    }
    assert!(
        planned > 0 && refused > 0,
        "{planned} {refused} {validated}"
    );
    // Under reservation limits, planning refuses with a located Alloc.
    let s = schema(MTA);
    let mut refused_alloc = 0;
    for admitted in 0..40 {
        let b = limited_budget(admitted);
        let r = Plans::new(&s, &b).err();
        assert_eq!(b.used(), Budget::metadata_bytes());
        if let Some(e) = r {
            assert_eq!(e.kind, ErrorKind::Alloc);
            refused_alloc += 1;
        }
    }
    assert!(refused_alloc > 0);
}

#[test]
fn every_probe_is_a_visit_and_a_lookup_makes_at_most_1024() {
    let src = with(
        "query rows(x bytes(16), ys [u32; 8]) for r {
            select c from t where a = $x and b in $ys limit 5 }
        command first(x bytes(16), ys [u32; 8]) for r {
            require one t where a = $x and b in $ys else a; }
        query joined(x bytes(16)) for r {
            select t.c from u join t limit 4 on t.a = u.id and t.b in (1, 2, 3)
            where u.id = $x }
        query most(x bytes(16), ys [u32; 1024]) for r {
            select c from t where a = $x and b in $ys limit 5 }",
    );
    let s = schema(&src);
    let p = plans(&s);
    // Five rows over eight probes: each probe is a cursor whose end is
    // a visit, but for the one the limit stops in, so 5 + 8 - 1.
    let l = first_lookup(&s, &p, "rows");
    assert_eq!((l.probes, l.rows, l.visits), (8, 5, 5 + 8 - 1));
    assert_eq!(plan_of(&s, &p, "rows").bounds.visits, 12);
    // The first row over eight probes: seven ends, then the row.
    assert_eq!(plan_of(&s, &p, "first").bounds.visits, 1 + 8 - 1);
    // Under a unique outer row, the inner lookup's 4 rows and 3 probes.
    assert_eq!(plan_of(&s, &p, "joined").bounds.visits, 1 + (4 + 3 - 1));
    assert_eq!(first_lookup(&s, &p, "most").probes, 1024);
    // A list's length is bounded by probes alone.
    let list: Vec<String> = (0..100).map(|n| n.to_string()).collect();
    let src = with(&format!(
        "query q(x bytes(16)) for r {{ select c from t where a = $x and b in ({}) limit 5 }}",
        list.join(", ")
    ));
    let s = schema(&src);
    let p = plans(&s);
    let l = first_lookup(&s, &p, "q");
    assert_eq!((l.probes, l.visits), (100, 5 + 100 - 1));
    assert!(matches!(
        p.keys()[l.fixed.start as usize + 1].value,
        KeyValue::List(Run { len: 100, .. })
    ));
    // 1,024 × 2 probes, refused at the conjunct that crosses.
    let decl = "query q(x bytes(16), ys [u32; 1024]) for r {
            select d from t where a = $x and b in $ys and c in (1, 2) limit 5 }";
    let e = refuses(
        decl,
        ErrorKind::Bounds,
        "a lookup makes at most 1,024 probes, its `in` lists multiplied",
    );
    assert!(with(decl)[..e.offset as usize].ends_with("and c "));
}

#[test]
fn a_row_equality_fixes_the_path_columns_it_names() {
    let src = with(
        "query whole(x bytes(16), y u32, z u64) for r {
            select d from t where (a, b, c) = ($x, $y, $z) }
        query shuffled(x bytes(16), y u32, z u64) for r {
            select d from t where ($z, $x, $y) = (c, a, b) }
        query prefix(x bytes(16), y u32) for r {
            select d from t where (a, b) = ($x, $y) limit 5 }
        query skips(x bytes(16), z u64) for r {
            select d from t where (a, c) = ($x, $z) limit 5 scan 9 }",
    );
    let s = schema(&src);
    let p = plans(&s);
    for name in ["whole", "shuffled"] {
        let l = first_lookup(&s, &p, name);
        assert!(l.unique, "{name}");
        assert_eq!(fixed(&s, &p, &l), ["a", "b", "c"], "{name}");
        assert_eq!((l.lo.kind, l.hi.kind), (BoundKind::Open, BoundKind::Open));
        assert_eq!((l.rows, l.visits, l.residual.len), (1, 1, 0));
    }
    let l = first_lookup(&s, &p, "prefix");
    assert!(!l.unique);
    assert_eq!(fixed(&s, &p, &l), ["a", "b"]);
    // Not consecutive path columns: a residual.
    let l = first_lookup(&s, &p, "skips");
    assert_eq!((l.fixed.len, l.residual.len), (0, 1));
}

#[test]
fn a_partial_index_predicate_may_fix_its_column() {
    let src = with(
        "table w { a bytes(16), k u32, primary key (a), unique index uk (a, k) where k = 3, }
        query q(x bytes(16)) for r { select a from w using uk where a = $x and k = 3 }",
    );
    let s = schema(&src);
    let p = plans(&s);
    let l = first_lookup(&s, &p, "q");
    assert!(l.unique && l.partial != NONE && l.residual.len == 0);
    assert_eq!(fixed(&s, &p, &l), ["a", "k"]);
}

#[test]
fn a_bare_write_has_no_returning() {
    for decl in [
        "command q(x bytes(16)) for r { update u set v = 1 where id = $x returning v; }",
        "command q(x bytes(16)) for r { delete from u where id = $x returning v; }",
        "command q(x bytes(16)) for r { insert u (id, t, v, w) values ($x, $x, 1, '') returning v; }",
    ] {
        refuses(
            decl,
            ErrorKind::Let,
            "a write's `returning` is read through a let: `let name = ...`",
        );
    }
}

#[test]
fn working_memory_counts_registers_probe_keys_and_nested_lookups() {
    // u: key 16, row 2 + 1 + 16 + 8 + 2 + 100 = 129; its index by_t's
    // key 16 and a 16-byte suffix.
    let src = with(
        "query q(x bytes(16), ys [bytes(16); 64]) for r {
            select v from u where id = $x
            and exists(select k.id from u as k using by_t where k.t = u.id and k.id in $ys) }",
    );
    let s = schema(&src);
    let p = plans(&s);
    // The outer register (row, a key scratch and two bounds); the
    // exists' register on by_t: its row and key scratch, the index's
    // two bounds, its entry and the entry's scratch, by_t's value
    // empty; its 64 sorted probe keys of 32 bytes, and its key
    // program's one value.
    assert_eq!(
        plan_of(&s, &p, "q").bounds.work_bytes,
        (145 + 3 * 16) + (145 + 16 + 4 * 32) + 64 * 32 + VALUE_BYTES
    );
    // Four registers of nearly 64 KiB rows pass the execution arena.
    let e = refuses(
        "table wide { id text(1100), w text(65000), primary key (id), }
        query q(x text(1100)) for r { select a.w from wide as a join wide as b on b.id = a.id
            join wide as c on c.id = a.id join wide as d on d.id = a.id where a.id = $x }",
        ErrorKind::Bounds,
        "over 256 KiB of working memory",
    );
    assert!(e.statement.is_some());
    // Three are within.
    let src = with(
        "table wide { id text(1100), w text(65000), primary key (id), }
        query q(x text(1100)) for r { select a.w from wide as a join wide as b on b.id = a.id
            join wide as c on c.id = a.id where a.id = $x }",
    );
    let s = schema(&src);
    plans(&s);
}

#[test]
fn and_and_or_decide_without_their_right_operand() {
    let src = "store s version 1; role r;
        table t { id u8, primary key (id), }
        query q(a u64?, c u64?) for r {
            select ($c > 10 and $a > 1) as x, ($c > 10 or $a > 1) as y
            from t where id = 1
        }";
    let s = schema(src);
    let p = plans(&s);
    let Body::Query(sel) = plan_of(&s, &p, "q").body else {
        panic!()
    };
    let items = p.selects()[sel as usize].items;
    let and = p.items()[items.start as usize];
    let or = p.items()[items.start as usize + 1];
    let (n, i) = (V::Null, V::Int);
    let mut read = Vec::new();
    // `false and $a`: $a is not read.
    assert_eq!(
        run_reading(&p, and, &[i(2), i(5)], &mut read),
        V::Bool(false)
    );
    assert_eq!(read, [1]);
    read.clear();
    // `true or $a`: nor here.
    assert_eq!(
        run_reading(&p, or, &[i(2), i(50)], &mut read),
        V::Bool(true)
    );
    assert_eq!(read, [1]);
    // Otherwise both are read, under three-valued logic.
    read.clear();
    assert_eq!(
        run_reading(&p, and, &[i(2), i(50)], &mut read),
        V::Bool(true)
    );
    assert_eq!(read, [1, 0]);
    assert_eq!(run(&p, and, &[i(0), n]), V::Bool(false));
    assert_eq!(run(&p, and, &[i(2), n]), n);
    assert_eq!(run(&p, or, &[i(2), n]), V::Bool(true));
    assert_eq!(run(&p, or, &[i(0), n]), n);
    assert_eq!(run(&p, or, &[i(0), i(5)]), V::Bool(false));
}

/// The plan bytes one expression reserves: a program, three
/// instructions, a condition, a key part and a conjunct.
const EXPR_BYTES: usize = 108;

#[test]
fn plans_past_4_mib_are_refused_before_reserving() {
    // Sized from counts, the reservation is what the arenas hold.
    for src in [EXAMPLE, MTA] {
        let s = schema(src);
        assert_eq!(
            Plans::size(&s),
            Plans::allocate(&s, &budget()).unwrap().bytes()
        );
    }
    let per = std::mem::size_of::<Program>()
        + 3 * std::mem::size_of::<Instr>()
        + std::mem::size_of::<u32>()
        + std::mem::size_of::<KeyPart>()
        + std::mem::size_of::<Conj>();
    assert_eq!(per, EXPR_BYTES);
    // Statements of 62 equalities, about 250 expressions each, until
    // their plans pass 4 MiB.
    let mut src = String::from("store s version 1; role r; table t { id u8, primary key (id), }\n");
    let conjuncts = vec!["id = $x"; 62].join(" and ");
    let mut n = 0;
    loop {
        src.push_str(&format!(
            "query q{n}(x u8) for r {{ select id from t where {conjuncts} scan 1 }}\n"
        ));
        n += 1;
        if n % 16 == 0 && Plans::size(&schema(&src)) > PLAN_BYTES {
            break;
        }
    }
    let s = schema(&src);
    let b = limited_budget(0);
    let e = Plans::allocate(&s, &b).err().unwrap();
    assert_eq!(b.used(), Budget::metadata_bytes());
    assert_eq!(
        (e.kind, e.message),
        (ErrorKind::Limit, "a schema's plans take at most 4 MiB")
    );
    assert!(e.offset > 0);
    // Expressions take nearly all of it.
    assert!(s.exprs().len() * per > PLAN_BYTES * 9 / 10);
}

#[test]
fn explain_shows_exists_lookups_and_insert_duties() {
    let s = schema(MTA);
    let p = plans(&s);
    let text = explain(&s, &p, "recipient_replies");
    assert!(text.contains("    exists\n"), "{text}");
    assert!(text.contains("first row)"), "{text}");
    assert!(text.contains("lookup submissions as s"), "{text}");
    let s = schema(EXAMPLE);
    let p = plans(&s);
    let text = explain(&s, &p, "rename");
    assert!(
        text.contains("probes primary key; entries none; checks 0; parent checks 1; blob links 0"),
        "{text}"
    );
    let src = with(
        "table x { a bytes(16), k u32, d text(64)?, primary key (a), index by_k (k),
                   unique index by_d (k, d) where d is not null, check (k > 0), }
         command q(x bytes(16), y text(64)) for r {
            insert x (a, k, d) values ($x, 1, $y) on conflict ignore; }",
    );
    let s = schema(&src);
    let p = plans(&s);
    let text = explain(&s, &p, "q");
    assert!(
        text.contains("probes primary key; entries by_k by_d (unique, probed) (partial); checks 1; parent checks 0; blob links 0"),
        "{text}"
    );
}
