//! Catalog and migration oracles (DESIGN.md §15, §19): a store made
//! from its first version reopens to the same catalog and plans; each
//! instant difference applies and reads as the reference says, old
//! rows in their own format; persistent ids hold across versions and a
//! removed one is never taken again; refusals change nothing; an
//! activation is atomic through crashes and resolved when uncertain;
//! an executor of the old digest answers `SchemaChanged`; an unknown
//! catalog format is refused; budget refusals leave nothing charged.

use super::*;
use crate::catalog::{CatalogError, LedgerRow, CHUNK, HEAD_LEN};
use td_alloc::BudgetVec;
use td_db::engine::{Abort, ResolveRequest, CATALOG, SCHEMA_LEDGER};
use td_db::sim::Fate;
use td_db_client::schema::migrate::{self, Map, Refusal};

/// A store that outlives its engines.
pub(super) struct Disk {
    pub(super) s: SimStorage,
    pub(super) clock: SimClock,
}

pub(super) fn disk() -> Disk {
    Disk {
        s: SimStorage::new(0, 36 << 20, 1).unwrap(),
        clock: SimClock::new(NOW),
    }
}

pub(super) fn db(d: &Disk) -> SDb<'_> {
    Db::new(
        Cache::new(&td_alloc::Budget::new(usize::MAX).unwrap(), &d.s, FRAMES).unwrap(),
        &d.clock,
        &DbConfig::default(),
    )
    .unwrap()
}

pub(super) fn create<'a>(db: &'a SDb<'a>) -> Eng<'a> {
    let opts = CreateOptions {
        size: 32 << 20,
        log_bytes: 8 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    };
    Engine::create(db, &opts).unwrap()
}

/// Run `act` as the admin's transaction `op_id`.
pub(super) fn activate(e: &mut Eng<'_>, act: &Activation<'_>, op_id: [u8; 16]) -> Outcome {
    let request = act.request();
    let r = TxnRequest {
        role: ADMIN_ROLE,
        op_id,
        request: &request,
        schema_version: act.next.catalog().version(),
        ..req(e, act)
    };
    e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
}

pub(super) fn act<'a>(next: &'a Prepared, s: &'a Schema<'a>) -> Activation<'a> {
    Activation {
        next,
        source: s.source(),
    }
}

/// The store's catalog read back and bound to `s`.
pub(super) fn stored(e: &Eng<'_>, s: &Schema<'_>) -> Catalog {
    let b = budget();
    let snap = e.snapshot().unwrap();
    let mut src = BudgetVec::new(&b).unwrap();
    let mut c = Catalog::read(&snap, &mut src, &b).unwrap();
    assert_eq!(src.as_slice(), s.source());
    c.bind(s, &b).unwrap();
    c
}

/// The stored source, as a server reads it at open.
fn stored_source(e: &Eng<'_>) -> Result<Vec<u8>, CatalogError> {
    let b = budget();
    let snap = e.snapshot().unwrap();
    let mut src = BudgetVec::new(&b).unwrap();
    Catalog::read(&snap, &mut src, &b)?;
    Ok(src.as_slice().to_vec())
}

fn same(a: &Catalog, b: &Catalog) {
    assert_eq!(a.version(), b.version());
    assert_eq!(a.digest(), b.digest());
    assert_eq!(a.tables(), b.tables());
    assert_eq!(a.formats(), b.formats());
    assert_eq!(a.since(), b.since());
    assert_eq!(a.indexes(), b.indexes());
    assert_eq!(a.roles(), b.roles());
    assert_eq!(a.statements(), b.statements());
    assert_eq!(a.next_ids(), b.next_ids());
    assert_eq!(a.next_tree(), b.next_tree());
    assert_eq!(a.trees().collect::<Vec<_>>(), b.trees().collect::<Vec<_>>());
}

pub(super) fn ledger(e: &Eng<'_>, version: u64) -> Option<LedgerRow> {
    LedgerRow::read(&e.snapshot().unwrap(), version).unwrap()
}

#[test]
fn a_first_version_reopens_to_its_catalog_and_plans() {
    let _slot = Slot::take();
    let src = format!("{MTA}{MTA_SEED}");
    let s = schema(&src);
    let p = plans(&s);
    let d = disk();
    let (made, seq) = {
        let db = db(&d);
        let mut e = create(&db);
        let first = Prepared::first(&s, &budget()).unwrap();
        let a = act(&first, &s);
        let o = activate(&mut e, &a, [1; 16]);
        let Outcome::Committed(seq) = o else {
            panic!("{o:?}")
        };
        assert_eq!(e.answer_result(0).unwrap(), &1u64.to_le_bytes()[..]);
        e.checkpoint().unwrap();
        (first.into_catalog(), seq)
    };
    // Every tree from the first user tree, roles and statements from 1.
    let trees: Vec<(u32, u8)> = made.trees().collect();
    assert_eq!(trees.first().map(|t| t.0), Some(16));
    assert!(trees.windows(2).all(|w| w[1].0 == w[0].0 + 1));
    assert_eq!(made.next_tree(), 16 + trees.len() as u32);
    assert_eq!(made.roles(), [1, 2, 3]);
    let n = s.statements().len() as u32;
    assert_eq!(made.statements(), (1..=n).collect::<Vec<_>>());
    assert_eq!(made.next_ids(), (4, n + 1));
    assert!(made.formats().iter().all(|&f| f == 0));
    let db = db(&d);
    let (e, _) = Engine::open(&db).unwrap();
    for (tree, kind) in made.trees() {
        assert_eq!(e.tree_info(tree).unwrap().map(|i| i.kind), Some(kind));
    }
    // The source is stored once, in chunks, and plans again equal.
    let text = stored_source(&e).unwrap();
    assert_eq!(text, src.as_bytes());
    assert!(text.len() > 3 * CHUNK);
    let s2 = schema(std::str::from_utf8(&text).unwrap());
    let back = stored(&e, &s2);
    same(&back, &made);
    assert_eq!(format!("{:?}", plans(&s2)), format!("{p:?}"));
    let row = ledger(&e, 1).unwrap();
    assert_eq!(
        row,
        LedgerRow {
            version: 1,
            source: crate::catalog::digest(src.as_bytes()),
            program: [0; 32],
            store_epoch: [8; 16],
            commit_seq: seq,
            now_ms: NOW as u64,
            next_role: 4,
            next_statement: n + 1,
        }
    );
    assert_eq!(ledger(&e, 2), None);
    // An executor over the stored catalog serves.
    let mut ex = Executor::new(&s2, &p, &back, &key(), &budget()).unwrap();
    let mut w = World {
        s: &s2,
        cat: &back,
        m: Model::new(&s2, NOW),
    };
    let mut e = e;
    w.both(
        &mut e,
        &mut ex,
        "maintenance",
        &[("seed_account", vec![id(1), u(3)])],
        &[],
    )
    .unwrap();
}

/// td-mta's store at version 2: three columns on `accounts` (a number
/// and a text defaulted, one nullable), a new table with its index and foreign
/// key, a role, and statements reading and writing them.
pub(super) fn mta_v2() -> String {
    let src = format!("{MTA}{MTA_SEED}")
        .replace(
            "store mail version 1;",
            "store mail version 2;\nrole auditor;",
        )
        .replacen(
            "    floor u64,\n    primary key (id),",
            "    floor u64,\n    quota u64 default 5,\n    note text(32)?,\n    \
             plan text(16) default 'basic',\n    primary key (id),",
            1,
        );
    assert!(src.contains("quota u64"));
    src + "
table labels {
    account bytes(16), name text(64), primary key (account, name),
    foreign key (account) references accounts, index by_name (name),
}
command set_quota(id bytes(16), quota u64, note text(32)?) for maintenance {
    update accounts set quota = $quota, note = $note where id = $id;
}
query account_quota(id bytes(16)) for frontend, auditor {
    select sequence, quota, note, plan from accounts where id = $id
}
command add_label(account bytes(16), name text(64)) for frontend {
    insert labels (account, name) values ($account, $name);
}
query labels_of(account bytes(16)) for frontend {
    select name from labels where account = $account order by key limit 64
}
"
}

/// The new schema's tables, indexes and columns, each to the old's.
pub(super) fn maps(
    c1: &Catalog,
    s1: &Schema<'_>,
    s2: &Schema<'_>,
) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let mut t = vec![0; s2.tables().len()];
    let mut i = vec![0; s2.indexes().len()];
    let mut c = vec![0; s2.columns().len()];
    let mut k = vec![0; s2.checks().len()];
    let mut f = vec![0; s2.foreign_keys().len()];
    migrate::classify(
        s1,
        c1.since(),
        s2,
        Map {
            tables: &mut t,
            indexes: &mut i,
            columns: &mut c,
            checks: &mut k,
            foreign: &mut f,
        },
    )
    .unwrap();
    (t, i, c)
}

#[test]
fn instant_differences_apply_and_read_as_the_reference_says() {
    let src1 = format!("{MTA}{MTA_SEED}");
    let src2 = mta_v2();
    let s1 = schema(&src1);
    let s2 = schema(&src2);
    let p1 = plans(&s1);
    let p2 = plans(&s2);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        let mt = "maintenance";
        for a in 1..=3u8 {
            w1.both(
                e,
                &mut ex1,
                mt,
                &[("seed_account", vec![id(a), u(u64::from(a))])],
                &[],
            )
            .unwrap();
        }
        let next = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let ch = next.changes();
        assert_eq!(
            (
                ch.tables_added,
                ch.columns_added,
                ch.indexes_added,
                ch.roles_added
            ),
            (1, 3, 1, 1)
        );
        assert_eq!(ch.statements_added, 4);
        let a = act(&next, &s2);
        assert!(matches!(activate(e, &a, [2; 16]), Outcome::Committed(_)));
        // The old digest is answered SchemaChanged, a query and a
        // command alike.
        let page = s1.statement("changes_page").unwrap();
        let q = query(e, &mut ex1, "frontend", page, &[id(1), u(0), u(0)], None);
        assert_eq!(q.err(), Some(ExecError::SchemaChanged));
        let (o, _) = command(
            e,
            &mut ex1,
            mt,
            &[(w1.st("seed_account"), &[id(9), u(1)], &[])],
        );
        assert_eq!(o, Outcome::Aborted(Abort::SchemaChanged));
        // The new catalog, read from the store.
        let c2 = stored(e, &s2);
        same(&c2, next.catalog());
        let accounts = s2.table("accounts").unwrap() as usize;
        assert_eq!(c2.tables()[accounts], c1.tables()[accounts]);
        assert_eq!(c2.formats()[accounts], 1);
        let first = s2.tables()[accounts].columns.start as usize;
        assert_eq!(&c2.since()[first..first + 6], [0, 0, 0, 1, 1, 1]);
        let labels = s2.table("labels").unwrap() as usize;
        assert_eq!(c2.tables()[labels], c1.next_tree());
        assert_eq!(c2.formats()[labels], 0);
        assert_eq!(c2.roles(), [4, 1, 2, 3]);
        let (tm, im, cm) = maps(&c1, &s1, &s2);
        let mut ex2 = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
        let mut w2 = World {
            s: &s2,
            cat: &c2,
            m: w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm),
        };
        // Old rows keep their format and read the new columns' default
        // and null.
        check_state(e, &w2.m, &c2);
        let rows = w2.query(e, &mut ex2, "frontend", "account_quota", vec![id(2)]);
        assert_eq!(rows.len(), 1);
        let types = [Type::U64, Type::U64, Type::Text(32), Type::Text(16)];
        let want = [O::Uint(2), O::Uint(5), O::Null, O::Text("basic".into())];
        assert_eq!(rows[0], model::encode_row(&types, &want));
        let old_row = dump(e, c2.tables()[accounts]);
        assert!(old_row.values().all(|v| v[..2] == [0, 0]), "format 0 rows");
        // New statements write the new columns, in format 1.
        w2.both(
            e,
            &mut ex2,
            mt,
            &[("set_quota", vec![id(2), u(9), t("big")])],
            &[],
        )
        .unwrap();
        w2.both(e, &mut ex2, mt, &[("seed_account", vec![id(4), u(4)])], &[])
            .unwrap();
        let fmts: Vec<u16> = dump(e, c2.tables()[accounts])
            .values()
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .collect();
        assert_eq!(fmts, [0, 1, 0, 1]);
        for a in 1..=4u8 {
            w2.query(e, &mut ex2, "auditor", "account_quota", vec![id(a)]);
        }
        // A statement of both versions runs on: a duplicate refused.
        w2.both(e, &mut ex2, mt, &[("seed_account", vec![id(1), u(1)])], &[])
            .unwrap_err();
        w2.both(
            e,
            &mut ex2,
            "frontend",
            &[("add_label", vec![id(1), t("x")])],
            &[],
        )
        .unwrap();
        w2.both(
            e,
            &mut ex2,
            "frontend",
            &[("add_label", vec![id(7), t("x")])],
            &[],
        )
        .unwrap_err();
        w2.query(e, &mut ex2, "frontend", "labels_of", vec![id(1)]);
        // A reopened engine reads the same; checked against the model.
        check_state(e, &w2.m, &c2);
    });
}

pub(super) const IDS_V1: &str = "store s version 1; role r; role q;
table t { id u32, v u64, primary key (id), }
query a(id u32) for r { select v from t where id = $id }
query b(id u32) for q { select v from t where id = $id }
command c(id u32, v u64) for r { insert t (id, v) values ($id, $v); }
";

#[test]
fn ids_hold_across_versions_and_removed_ones_are_never_taken() {
    // v2: statement b and role q removed, d and z added.
    let v2 = "store s version 2; role z; role r;
table t { id u32, v u64, primary key (id), }
command c(id u32, v u64) for r, z { insert t (id, v) values ($id, $v); }
query d(id u32) for z { select v from t where id = $id }
query a(id u32) for r { select v from t where id = $id }
";
    // v3: b and q back, declared again: new ids.
    let v3 = "store s version 3; role q; role z; role r;
table t { id u32, v u64, primary key (id), }
query b(id u32) for q { select v from t where id = $id }
query a(id u32) for r { select v from t where id = $id }
command c(id u32, v u64) for r, z { insert t (id, v) values ($id, $v); }
query d(id u32) for z { select v from t where id = $id }
";
    let (s1, s2, s3) = (schema(IDS_V1), schema(v2), schema(v3));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        assert_eq!((c1.roles(), c1.statements()), (&[1, 2][..], &[1, 2, 3][..]));
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let ch = n2.changes();
        assert_eq!(
            (
                ch.statements_added,
                ch.statements_removed,
                ch.roles_added,
                ch.roles_removed
            ),
            (1, 1, 1, 1)
        );
        assert!(matches!(
            activate(e, &act(&n2, &s2), [0; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        // z is new: 3; r keeps 1. c keeps 3, d takes 4, a keeps 1.
        assert_eq!(c2.roles(), [3, 1]);
        assert_eq!(c2.statements(), [3, 4, 1]);
        assert_eq!(c2.next_ids(), (4, 5));
        let n3 = Prepared::next(&c2, &s2, &s3, &budget()).unwrap();
        assert!(matches!(
            activate(e, &act(&n3, &s3), [0; 16]),
            Outcome::Committed(_)
        ));
        let c3 = stored(e, &s3);
        // q and b, removed in v2, are new again: never 2 and 2.
        assert_eq!(c3.roles(), [4, 3, 1]);
        assert_eq!(c3.statements(), [5, 1, 3, 4]);
        assert_eq!(c3.next_ids(), (5, 6));
        let rows: Vec<_> = (1..=3).map(|v| ledger(e, v).unwrap()).collect();
        assert_eq!(
            rows.iter()
                .map(|r| (r.next_role, r.next_statement))
                .collect::<Vec<_>>(),
            [(3, 4), (4, 5), (5, 6)]
        );
        assert!(rows.windows(2).all(|w| w[0].commit_seq < w[1].commit_seq));
        assert_eq!(rows[2].source, crate::catalog::digest(v3.as_bytes()));
        // Its tree and format never moved.
        assert_eq!((c3.tables(), c3.formats()), (c1.tables(), c1.formats()));
    });
}

#[test]
fn refused_differences_name_themselves_and_change_nothing() {
    let s1 = schema(IDS_V1);
    let cases: &[(&str, Refusal, &str)] = &[
        (
            "table t { id u32, primary key (id), }",
            Refusal::Offline,
            "removing a column is not online",
        ),
        (
            "table t { id u32, v u32, primary key (id), }",
            Refusal::Offline,
            "changing a column's type is not online",
        ),
        (
            "table t { id u32, v u64, primary key (id desc), }",
            Refusal::Offline,
            "changing a primary key is not online",
        ),
        (
            "table t { id u32, v u64, b blob?, primary key (id), trigram index tb (id; b), }",
            Refusal::Build,
            "a trigram index built on an existing table indexes text, \
             not a blob, whose trigrams come with its upload",
        ),
    ];
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        for (table, kind, message) in cases {
            let src = format!(
                "store s version 2; role r; role q;\n{table}\n\
                 query a(id u32) for r {{ select id from t where id = $id }}"
            );
            let s2 = schema(&src);
            match Prepared::next(&c1, &s1, &s2, &budget()) {
                Err(e @ CatalogError::Refused(r)) => {
                    assert_eq!((r.kind, r.message), (*kind, *message), "{table}");
                    let said = format!(
                        "the migration is refused at {}:{} ({kind:?}): {message}",
                        r.line, r.column
                    );
                    assert_eq!(e.to_string(), said);
                }
                Err(x) => panic!("{table}: {x:?}"),
                Ok(_) => panic!("{table}: accepted"),
            }
        }
        // Not the next version.
        let v3 = IDS_V1.replace("version 1", "version 3");
        let s3 = schema(&v3);
        let Err(err @ CatalogError::Refused(r)) = Prepared::next(&c1, &s1, &s3, &budget()) else {
            panic!()
        };
        assert_eq!(r.kind, Refusal::Lineage);
        // Of the whole source: no place.
        assert_eq!(
            err.to_string(),
            "the migration is refused (Lineage): a version past the next: declare the next"
        );
        same(&stored(e, &s1), &c1);
        assert_eq!(ledger(e, 2), None);
    });
}

/// A source past a schema's memory names the step that ran out, with
/// no place to name (DESIGN.md §16).
#[test]
fn a_source_past_a_schemas_memory_names_its_step() {
    use crate::catalog::SourceError;
    // Every reservation refused.
    let none = td_alloc::Budget::with_reservation_limit(1 << 20, 0).unwrap();
    let e = Schema::parse(IDS_V1.as_bytes(), &none).map(|_| ());
    assert_eq!(
        SourceError::Parse(e.unwrap_err()).to_string(),
        "does not fit a schema's memory to validate"
    );
    let s1 = schema(IDS_V1);
    let e = Plans::new(&s1, &none).map(|_| ());
    assert_eq!(
        SourceError::Plan(e.unwrap_err()).to_string(),
        "does not fit a schema's memory to plan"
    );
    let e = Prepared::first(&s1, &none).map(|_| ());
    assert_eq!(
        SourceError::Catalog(e.unwrap_err()).to_string(),
        "the catalog does not fit a schema's memory"
    );
}

/// An activation made from a catalog that is no longer the store's
/// aborts `SchemaChanged` and leaves everything; one of a store that
/// has a catalog is refused as a first version.
#[test]
fn a_stale_activation_aborts_and_leaves_the_store() {
    let v2 = IDS_V1.replace("version 1", "version 2")
        + "query e(id u32) for r { select v from t where id = $id }\n";
    let v3 = v2.replace("version 2", "version 3")
        + "query f(id u32) for r { select v from t where id = $id }\n";
    let (s1, s2, s3) = (schema(IDS_V1), schema(&v2), schema(&v3));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let n2b = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(
            activate(e, &act(&n2, &s2), [0; 16]),
            Outcome::Committed(_)
        ));
        let seq = e.commit_seq();
        // The same migration again, from v1's catalog: v2 is active.
        let o = activate(e, &act(&n2b, &s2), [0; 16]);
        assert_eq!(o, Outcome::Aborted(Abort::SchemaChanged));
        // A first version on a store that has one.
        let f = Prepared::first(&s3, &budget()).unwrap();
        assert!(matches!(
            activate(e, &act(&f, &s3), [0; 16]),
            Outcome::Rejected(_)
        ));
        // The source the program carries must be the prepared one's.
        let c2 = stored(e, &s2);
        let n3 = Prepared::next(&c2, &s2, &s3, &budget()).unwrap();
        let wrong = Activation {
            source: s2.source(),
            ..act(&n3, &s3)
        };
        assert!(matches!(activate(e, &wrong, [0; 16]), Outcome::Rejected(_)));
        assert_eq!(e.commit_seq(), seq);
        same(&stored(e, &s2), n2.catalog());
        assert_eq!(ledger(e, 3), None);
    });
}

/// An activation sent and not answered is resolved by `Resolve`: once
/// committed, `Committed` with its version as the result, and a resend
/// is answered from its receipt; never arrived, `Absent`, and the late
/// one aborts `Abandoned`.
#[test]
fn an_uncertain_activation_is_resolved() {
    let v2 = IDS_V1.replace("version 1", "version 2")
        + "query e(id u32) for r { select v from t where id = $id }\n";
    let (s1, s2) = (schema(IDS_V1), schema(&v2));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let a = act(&n2, &s2);
        let req_bytes = a.request();
        let resolve = |e: &mut Eng<'_>, op: [u8; 16]| {
            let r = ResolveRequest {
                role: ADMIN_ROLE,
                op_id: op,
                epoch: e.superblock().store_epoch,
                expires_ms: NOW as u64 + 3_600_000,
                holds: &|_| true,
            };
            let o = e.run_group(&[Request::Resolve(r)]).unwrap().results()[0];
            (o, e.answer_result(0).map(<[u8]>::to_vec))
        };
        // Never sent: absent, fenced; the late send aborts.
        let (o, _) = resolve(e, [5; 16]);
        assert_eq!(o, Outcome::Absent);
        assert_eq!(activate(e, &a, [5; 16]), Outcome::Aborted(Abort::Abandoned));
        same(&stored(e, &s1), &c1);
        // Sent, committed, answer lost.
        let Outcome::Committed(seq) = activate(e, &a, [6; 16]) else {
            panic!()
        };
        let (o, result) = resolve(e, [6; 16]);
        assert_eq!(o, Outcome::Committed(seq));
        assert_eq!(result.unwrap(), 2u64.to_le_bytes());
        // A resend is answered from the receipt, applying nothing.
        let before = e.commit_seq();
        assert_eq!(activate(e, &a, [6; 16]), Outcome::Committed(seq));
        assert_eq!(e.commit_seq(), before);
        // Another activation under its op_id is another operation.
        let v2x = format!("{v2}query x(id u32) for r {{ select v from t where id = $id }}\n");
        let s2x = schema(&v2x);
        let n2x = Prepared::next(&c1, &s1, &s2x, &budget()).unwrap();
        let other = act(&n2x, &s2x);
        assert_ne!(other.request(), req_bytes);
        assert_eq!(
            activate(e, &other, [6; 16]),
            Outcome::Aborted(Abort::Mismatch)
        );
        assert_eq!(ledger(e, 2).unwrap().commit_seq, seq);
    });
}

/// An activation cut at every write and sync and the store crashed:
/// the store reopens wholly at the old version or wholly at the new,
/// and at the new once the activation was acknowledged.
#[test]
fn an_activation_is_atomic_through_a_crash() {
    let _slot = Slot::take();
    let src1 = format!("{MTA}{MTA_SEED}");
    let src2 = mta_v2();
    let (s1, s2) = (schema(&src1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut seen = [false; 2];
    let mut cut = 0u64;
    loop {
        let d = disk();
        let acked = {
            let db = db(&d);
            let mut e = create(&db);
            let c1 = bootstrap(&mut e, &s1);
            let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
            d.s.power_off_after(cut).unwrap();
            let a = act(&n2, &s2);
            let bytes = a.request();
            let r = TxnRequest {
                role: ADMIN_ROLE,
                op_id: [3; 16],
                request: &bytes,
                ..req(&e, &a)
            };
            matches!(
                e.run_group(&[Request::Txn(r)]).map(|o| o.results()[0]),
                Ok(Outcome::Committed(_))
            ) && d.s.powered().unwrap()
        };
        let fates: &[fn(td_db::sim::Unsynced) -> Fate] =
            &[|_| Fate::Keep, |_| Fate::Drop, |_| Fate::Garbage];
        let fate = fates[(cut % 3) as usize];
        d.s.crash_with(fate).unwrap();
        let db = db(&d);
        let (mut e, _) = Engine::open(&db).unwrap();
        let text = stored_source(&e).unwrap();
        let v2 = text == src2.as_bytes();
        assert!(v2 || text == src1.as_bytes(), "cut {cut}");
        assert!(!acked || v2, "cut {cut}: acknowledged and lost");
        seen[usize::from(v2)] = true;
        let (s, p) = if v2 { (&s2, &p2) } else { (&s1, &p1) };
        let c = stored(&e, s);
        assert_eq!(c.version(), 1 + u64::from(v2));
        assert_eq!(ledger(&e, 2).is_some(), v2);
        let labels = c1_next_tree(&c, s);
        assert_eq!(e.tree_info(labels).unwrap().is_some(), v2, "cut {cut}");
        // It serves at the version it holds.
        let mut ex = Executor::new(s, p, &c, &key(), &budget()).unwrap();
        let (o, _) = command(
            &mut e,
            &mut ex,
            "maintenance",
            &[(s.statement("seed_account").unwrap(), &[id(1), u(1)], &[])],
        );
        assert!(matches!(o, Outcome::Committed(_)), "cut {cut}: {o:?}");
        if acked && seen[0] {
            break;
        }
        cut += 1;
        assert!(cut < 200, "the activation never completed");
    }
    assert!(seen[0] && seen[1]);
}

/// The tree v2's new table takes: the first past v1's.
fn c1_next_tree(c: &Catalog, s: &Schema<'_>) -> u32 {
    match s.table("labels") {
        Some(t) => c.tables()[t as usize],
        None => c.next_tree(),
    }
}

/// An activation earlier in a group answers the commands after it
/// `SchemaChanged`; one later leaves the ones before committed.
#[test]
fn an_old_digest_is_answered_schema_changed_within_a_group() {
    let v2 = IDS_V1.replace("version 1", "version 2")
        + "query e(id u32) for r { select v from t where id = $id }\n";
    let (s1, s2) = (schema(IDS_V1), schema(&v2));
    let p1 = plans(&s1);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut ex_b = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let a = act(&n2, &s2);
        let ra = a.request();
        let c = s1.statement("c").unwrap();
        let one = wire_args(&s1, c, &[u(1), u(1)]);
        let two = wire_args(&s1, c, &[u(2), u(2)]);
        let before = [Call {
            statement: c,
            args: decoded(&s1, c, &one),
            uploads: &[],
        }];
        let after = [Call {
            statement: c,
            args: decoded(&s1, c, &two),
            uploads: &[],
        }];
        let old_snap = e.snapshot().unwrap();
        let p_before = ex.command("r", &before);
        let p_after = ex_b.command("r", &after);
        let reqs = [
            Request::Txn(req(e, &p_before)),
            Request::Txn(TxnRequest {
                role: ADMIN_ROLE,
                request: &ra,
                ..req(e, &a)
            }),
            Request::Txn(req(e, &p_after)),
        ];
        let o = e.run_group(&reqs).unwrap();
        let r = o.results();
        assert!(matches!(r[0], Outcome::Committed(_)), "{r:?}");
        assert!(matches!(r[1], Outcome::Committed(_)), "{r:?}");
        assert_eq!(r[2], Outcome::Aborted(Abort::SchemaChanged));
        let rows = dump(e, c1.tables()[0]);
        assert_eq!(rows.len(), 1);
        // A snapshot from before the activation holds the old schema
        // and serves its executor; a new one does not.
        let q = s1.statement("a").unwrap();
        let arg = wire_args(&s1, q, &[u(1)]);
        let call = Call {
            statement: q,
            args: decoded(&s1, q, &arg),
            uploads: &[],
        };
        let d = ex.query(&old_snap, "r", &call, None, &mut |_| Ok(()));
        assert_eq!(d.map(|d| d.rows), Ok(0));
        drop(old_snap);
        let now = query(e, &mut ex, "r", q, &[u(1)], None);
        assert_eq!(now.err(), Some(ExecError::SchemaChanged));
    });
}

/// Overwrite the catalog head through the engine.
fn put_head(e: &mut Eng<'_>, head: &[u8]) {
    let ops = [Op::Put {
        tree: CATALOG,
        key: &[0],
        value: head,
    }];
    let prog = Ops {
        ops: &ops,
        blobs: &[],
        result: &[],
    };
    let r = req(e, &prog);
    assert!(matches!(
        e.run_group(&[Request::Txn(r)]).unwrap().results()[0],
        Outcome::Committed(_)
    ));
}

#[test]
fn an_unknown_catalog_format_is_refused() {
    let s1 = schema(IDS_V1);
    let p1 = plans(&s1);
    with_store(|_, e| {
        assert_eq!(stored_source(e), Err(CatalogError::Absent));
        assert_eq!(
            LedgerRow::read(&e.snapshot().unwrap(), 1),
            Err(CatalogError::NoLedger)
        );
        let c1 = bootstrap(e, &s1);
        let mut ex = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut head = e
            .snapshot()
            .unwrap()
            .get(CATALOG, &[0], <[u8]>::to_vec)
            .unwrap()
            .unwrap();
        assert_eq!(head.len(), HEAD_LEN);
        head[..2].copy_from_slice(&2u16.to_le_bytes());
        put_head(e, &head);
        assert_eq!(stored_source(e), Err(CatalogError::Format(2)));
        // An executor bound to format 1 does not serve it either.
        let q = s1.statement("a").unwrap();
        assert_eq!(
            query(e, &mut ex, "r", q, &[u(1)], None).err(),
            Some(ExecError::SchemaChanged)
        );
        // A head whose source does not hash to its digest is damage.
        head[..2].copy_from_slice(&1u16.to_le_bytes());
        head[10] ^= 1;
        put_head(e, &head);
        assert_eq!(
            stored_source(e),
            Err(CatalogError::Corrupt("the source's digest"))
        );
        assert!(e.tree_info(SCHEMA_LEDGER).unwrap().is_some());
    });
}

/// Step a budget's limit from nothing: each refusal is `Alloc` and
/// leaves the budget as it was; then the operation succeeds.
fn stepped<T, E: std::fmt::Debug + PartialEq>(
    alloc: E,
    mut op: impl FnMut(&td_alloc::Budget) -> Result<T, E>,
) -> T {
    let mut limit = 0usize;
    loop {
        let root = td_alloc::Budget::new(64 << 20).unwrap();
        let Ok(b) = root.child(limit) else {
            limit += 64;
            continue;
        };
        let used = root.used();
        let base = b.used();
        match op(&b) {
            Ok(v) => return v,
            Err(e) => {
                assert_eq!(e, alloc);
                assert_eq!(b.used(), base, "limit {limit}");
                assert_eq!(root.used(), used, "limit {limit}");
            }
        }
        limit += if limit < 4096 { 64 } else { limit / 8 };
        assert!(limit < 64 << 20);
    }
}

#[test]
fn budget_refusals_leave_nothing_charged() {
    let src2 = mta_v2();
    let src1 = format!("{MTA}{MTA_SEED}");
    let (s1, s2) = (schema(&src1), schema(&src2));
    let p1 = plans(&s1);
    let memory = setup_budget();
    with_store_in(&memory, |db, e| {
        let first = stepped(CatalogError::Alloc, |b| Prepared::first(&s1, b));
        let a = act(&first, &s1);
        assert!(matches!(activate(e, &a, [0; 16]), Outcome::Committed(_)));
        let c1 = stepped(CatalogError::Alloc, |b| {
            let snap = e.snapshot().unwrap();
            let mut src = BudgetVec::new(b).map_err(|_| CatalogError::Alloc)?;
            let mut c = Catalog::read(&snap, &mut src, b)?;
            c.bind(&s1, b)?;
            Ok(c)
        });
        same(&c1, first.catalog());
        let next = stepped(CatalogError::Alloc, |b| Prepared::next(&c1, &s1, &s2, b));
        same(next.catalog(), &stored_next(&c1, &s1, &s2));
        let alloc = ExecError::Invalid("the executor's memory");
        stepped(alloc, |b| {
            Executor::new(&s1, &p1, &c1, &key(), b).map(|_| ())
        });
        let a = act(&next, &s2);
        let used = exhaust_setup(&memory, db);
        let o = activate(e, &a, [0; 16]);
        assert!(matches!(o, Outcome::Committed(_)));
        assert_eq!(memory.used(), used);
    });
}

fn stored_next(c1: &Catalog, s1: &Schema<'_>, s2: &Schema<'_>) -> Catalog {
    Prepared::next(c1, s1, s2, &budget())
        .unwrap()
        .into_catalog()
}

/// Removed indexes are instant: the activation drops their trees, a
/// trigram index's five, and the table serves on without them.
#[test]
fn a_removed_index_drops_its_trees() {
    let v1 = "store s version 1; role r;
table t { id u32, v u64, w text(64)?, primary key (id),
          index by_v (v), trigram index words (id; w), }
command put(id u32, v u64, w text(64)?) for r {
    insert t (id, v, w) values ($id, $v, $w);
}
";
    let v2 = "store s version 2; role r;
table t { id u32, v u64, w text(64)?, primary key (id), }
command put(id u32, v u64, w text(64)?) for r {
    insert t (id, v, w) values ($id, $v, $w);
}
";
    let (s1, s2) = (schema(v1), schema(v2));
    let p2 = plans(&s2);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let old: Vec<u32> = c1.trees().map(|(t, _)| t).skip(1).collect();
        assert_eq!(old.len(), 6);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert_eq!(n2.changes().indexes_removed, 2);
        let a = act(&n2, &s2);
        assert!(matches!(activate(e, &a, [0; 16]), Outcome::Committed(_)));
        for t in old {
            assert!(e.tree_info(t).unwrap().is_none(), "tree {t}");
        }
        let c2 = stored(e, &s2);
        assert_eq!(
            c2.trees().collect::<Vec<_>>(),
            [(c1.tables()[0], KIND_TABLE)]
        );
        assert_eq!(c2.next_tree(), c1.next_tree());
        let mut ex = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
        let mut w = World {
            s: &s2,
            cat: &c2,
            m: Model::new(&s2, NOW),
        };
        w.both(e, &mut ex, "r", &[("put", vec![u(1), u(2), t("x y")])], &[])
            .unwrap();
    });
}

const PAGE_V1: &str = "store s version 1; role r;
table t { id u32, v u64, primary key (id), }
command put(id u32, v u64) for r { insert t (id, v) values ($id, $v); }
query page(min u64) for r {
    select id from t where v >= $min order by key limit 100 scan 3 }
";

/// A continuation is the schema's: another version's statement of the
/// same index may read otherwise, here in the other order, so a token
/// of the old schema is refused by the new one's executor under the
/// same key, not resumed.
#[test]
fn a_continuation_of_another_schema_is_refused() {
    let v2 = PAGE_V1
        .replace("version 1", "version 2")
        .replace("order by key limit", "order by key desc limit");
    let (s1, s2) = (schema(PAGE_V1), schema(&v2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let k = key();
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &k, &budget()).unwrap();
        let put = s1.statement("put").unwrap();
        for i in 0..12u64 {
            let (o, _) = command(e, &mut ex1, "r", &[(put, &[u(i), u(1)], &[])]);
            assert!(matches!(o, Outcome::Committed(_)));
        }
        let page = s1.statement("page").unwrap();
        let (d, rows, cont) = query(e, &mut ex1, "r", page, &[u(1)], None).unwrap();
        assert!(d.partial && rows.len() == 3, "{d:?}");
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(
            activate(e, &act(&n2, &s2), [0; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        let mut ex2 = Executor::new(&s2, &p2, &c2, &k, &budget()).unwrap();
        assert_eq!(s2.statement("page"), Some(page));
        let r = query(e, &mut ex2, "r", page, &[u(1)], Some(&cont));
        assert!(matches!(r, Err(ExecError::Invalid(_))), "{r:?}");
        // From the start it pages the new order.
        let (_, rows, _) = query(e, &mut ex2, "r", page, &[u(1)], None).unwrap();
        assert_eq!(rows.len(), 3);
    });
}

const TRI_V1: &str = "store s version 1; role r;
table t { id u32, w text(64)?, primary key (id), trigram index words (id; w), }
command put(id u32, w text(64)?) for r { insert t (id, w) values ($id, $w); }
";

/// A trigram merge, vacuum and state read of the old schema's executor
/// are answered `SchemaChanged` after an activation, whether the index
/// is kept or removed, never run on the new store's trees.
#[test]
fn trigram_maintenance_of_an_old_digest_is_schema_changed() {
    let kept = TRI_V1.replace("version 1", "version 2") + "channel c;\n";
    let removed = "store s version 2; role r;
table t { id u32, w text(64)?, primary key (id), }
command put(id u32, w text(64)?) for r { insert t (id, w) values ($id, $w); }
";
    let s1 = schema(TRI_V1);
    let p1 = plans(&s1);
    for v2 in [kept.as_str(), removed] {
        let s2 = schema(v2);
        with_store(|_, e| {
            let c1 = bootstrap(e, &s1);
            let mut ex = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
            let put = s1.statement("put").unwrap();
            for i in 0..4u64 {
                let (o, _) = command(e, &mut ex, "r", &[(put, &[u(i), t("some words")], &[])]);
                assert!(matches!(o, Outcome::Committed(_)));
            }
            let snap = e.snapshot().unwrap();
            assert_eq!(ex.trigram_state(&snap, 0).unwrap().pending, 4);
            drop(snap);
            let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
            assert!(matches!(
                activate(e, &act(&n2, &s2), [0; 16]),
                Outcome::Committed(_)
            ));
            let snap = e.snapshot().unwrap();
            assert_eq!(
                ex.trigram_state(&snap, 0).err(),
                Some(ExecError::SchemaChanged)
            );
            drop(snap);
            let seq = e.commit_seq();
            for vacuum in [false, true] {
                let o = if vacuum {
                    let prog = ex.trigram_vacuum(0, 4);
                    e.run_group(&[Request::Txn(req(e, &prog))])
                        .unwrap()
                        .results()[0]
                } else {
                    let prog = ex.trigram_merge(0, 4);
                    e.run_group(&[Request::Txn(req(e, &prog))])
                        .unwrap()
                        .results()[0]
                };
                assert_eq!(o, Outcome::Aborted(Abort::SchemaChanged), "{v2}");
            }
            assert_eq!(e.commit_seq(), seq);
        });
    }
}

/// The head check fails only for a missing catalog or head: another
/// error of the read, an expired snapshot's, is the store's.
#[test]
fn a_failed_head_read_is_the_stores_error() {
    let s1 = schema(IDS_V1);
    let p1 = plans(&s1);
    with_store(|db, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let snap = e.snapshot().unwrap();
        db.clock().advance_ms(3_600_000);
        let q = s1.statement("a").unwrap();
        let arg = wire_args(&s1, q, &[u(1)]);
        let call = Call {
            statement: q,
            args: decoded(&s1, q, &arg),
            uploads: &[],
        };
        let r = ex.query(&snap, "r", &call, None, &mut |_| Ok(()));
        assert_eq!(
            r.err(),
            Some(ExecError::Store(td_db::error::Error::SnapshotExpired))
        );
    });
}

/// Rewrite the map's bytes through the engine, chunk 0 only: maps of
/// these schemas fit one chunk.
fn put_map(e: &mut Eng<'_>, map: &[u8]) {
    let key = [2u8, 0, 0, 0, 0];
    let ops = [Op::Put {
        tree: CATALOG,
        key: &key,
        value: map,
    }];
    let prog = Ops {
        ops: &ops,
        blobs: &[],
        result: &[],
    };
    let r = req(e, &prog);
    assert!(matches!(
        e.run_group(&[Request::Txn(r)]).unwrap().results()[0],
        Outcome::Committed(_)
    ));
}

/// A stored map whose values no activation writes is refused at read,
/// and one that reads but does not fit its schema at bind.
#[test]
fn a_damaged_map_is_refused() {
    let s1 = schema(IDS_V1);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let map = e
            .snapshot()
            .unwrap()
            .get(CATALOG, &[2, 0, 0, 0, 0], <[u8]>::to_vec)
            .unwrap()
            .unwrap();
        // IDS_V1: one table, one column... two columns, no index, two
        // roles, three statements: the table at 9, its format at 13,
        // the columns' formats at 15, roles at 19, statements at 23.
        assert_eq!(map.len(), 9 + 6 + 4 + 4 + 12);
        let read = |e: &Eng<'_>| {
            let b = budget();
            let snap = e.snapshot().unwrap();
            let mut src = BudgetVec::new(&b).unwrap();
            let mut c = Catalog::read(&snap, &mut src, &b)?;
            c.bind(&s1, &b).map(|()| c)
        };
        let cases: &[(usize, &[u8], CatalogError)] = &[
            (
                9,
                &5u32.to_le_bytes(),
                CatalogError::Corrupt("a tree outside the catalog's"),
            ),
            (
                9,
                &c1.next_tree().to_le_bytes(),
                CatalogError::Corrupt("a tree outside the catalog's"),
            ),
            (19, &0u16.to_le_bytes(), CatalogError::Corrupt("a role id")),
            (
                19,
                &ADMIN_ROLE.to_le_bytes(),
                CatalogError::Corrupt("a role id"),
            ),
            (19, &2u16.to_le_bytes(), CatalogError::Corrupt("a role id")),
            (21, &3u16.to_le_bytes(), CatalogError::Corrupt("a role id")),
            (
                23,
                &0u32.to_le_bytes(),
                CatalogError::Corrupt("a statement id"),
            ),
            (
                23,
                &2u32.to_le_bytes(),
                CatalogError::Corrupt("a statement id"),
            ),
            (
                31,
                &4u32.to_le_bytes(),
                CatalogError::Corrupt("a statement id"),
            ),
            (
                17,
                &1u16.to_le_bytes(),
                CatalogError::Corrupt("a column's row format"),
            ),
        ];
        for (at, bytes, want) in cases {
            let mut m = map.clone();
            m[*at..*at + bytes.len()].copy_from_slice(bytes);
            put_map(e, &m);
            assert_eq!(read(e).err(), Some(*want), "at {at}");
        }
        put_map(e, &map);
        same(&read(e).unwrap(), &c1);
        // A schema of another source, though it reads, does not bind.
        let spaced = IDS_V1.replace("role q;", "role q; ");
        let other = schema(&spaced);
        let b = budget();
        let snap = e.snapshot().unwrap();
        let mut src = BudgetVec::new(&b).unwrap();
        let mut c = Catalog::read(&snap, &mut src, &b).unwrap();
        assert_eq!(
            c.bind(&other, &b),
            Err(CatalogError::Mismatch("a source of another digest"))
        );
    });
}

/// A schema whose trees and the catalog's two pass the 4,093 a store's
/// transactions may hold is refused at Prepare, typed, a first version
/// and a migration alike; at 4,093 it prepares.
#[test]
fn a_schema_past_the_stores_trees_is_refused_at_prepare() {
    // A table of 16 trigram indexes owns 81 trees.
    let table = |n: usize, k: usize| {
        let ix: String = (0..k)
            .map(|i| format!(" trigram index i{i} (id; w),"))
            .collect();
        format!("table t{n} {{ id u32, w text(16)?, primary key (id),{ix} }}\n")
    };
    let src = |extra: usize| {
        let mut s = String::from("store s version 1; role r;\n");
        for n in 0..50 {
            s += &table(n, 16);
        }
        // 4,050 trees, then 41 or more, the catalog's two beside.
        s += &table(50, 8);
        for n in 0..extra {
            s += &format!("table x{n} {{ id u32, primary key (id), }}\n");
        }
        s
    };
    let (fits, past) = (src(0), src(1));
    let (s_fits, s_past) = (schema(&fits), schema(&past));
    assert_eq!(
        Prepared::first(&s_past, &budget()).err(),
        Some(CatalogError::Trees)
    );
    let first = Prepared::first(&s_fits, &budget()).unwrap();
    assert_eq!(first.catalog().trees().count(), 4_091);
    // A migration from it to the next version past it is refused too.
    let c1 = first.into_catalog();
    let next = past.replace("version 1", "version 2");
    let s2 = schema(&next);
    assert_eq!(
        Prepared::next(&c1, &s_fits, &s2, &budget()).err(),
        Some(CatalogError::Trees)
    );
}

/// Dropping an index reads its internal pages, never a leaf
/// (DESIGN.md §15): from a cold cache, an activation dropping an index
/// of 16,384 entries reads a small part of the blocks it holds.
#[test]
fn dropping_an_index_reads_only_its_internal_pages() {
    let _slot = Slot::take();
    let v1 = "store s version 1; role r;
table t { id u32, v u64, primary key (id), index by_v (v), }
";
    let v2 = "store s version 2; role r;
table t { id u32, v u64, primary key (id), }
";
    let (s1, s2) = (schema(v1), schema(v2));
    let d = disk();
    let index = {
        let db = db(&d);
        let mut e = create(&db);
        let c1 = bootstrap(&mut e, &s1);
        let tree = c1.indexes()[0];
        // The engine's rows stand in for the index's: a drop reads no
        // value.
        let keys: Vec<[u8; 12]> = (0..16_384u32)
            .map(|k| {
                let mut b = [0u8; 12];
                b[..8].copy_from_slice(&u64::from(k).to_be_bytes());
                b[8..].copy_from_slice(&k.to_be_bytes());
                b
            })
            .collect();
        for chunk in keys.chunks(2048) {
            let ops: Vec<Op<'_>> = chunk
                .iter()
                .map(|k| Op::Put {
                    tree,
                    key: k,
                    value: &[],
                })
                .collect();
            let prog = Ops {
                ops: &ops,
                blobs: &[],
                result: &[],
            };
            let o = e.run_group(&[Request::Txn(req(&e, &prog))]).unwrap();
            assert!(matches!(o.results()[0], Outcome::Committed(_)));
        }
        e.checkpoint().unwrap();
        e.tree_info(tree).unwrap().unwrap()
    };
    assert_eq!(index.rows, 16_384);
    let db = db(&d);
    let (mut e, _) = Engine::open(&db).unwrap();
    let c1 = stored(&e, &s1);
    let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    let before = d.s.stats().unwrap().reads;
    let o = activate(&mut e, &act(&n2, &s2), [0; 16]);
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
    let reads = d.s.stats().unwrap().reads - before;
    assert!(e.tree_info(c1.indexes()[0]).unwrap().is_none());
    // The index's internal pages, and the catalog's, the ledger's and
    // the directory's few.
    eprintln!("{reads} reads dropping {index:?}");
    assert!(index.pages > 40, "{index:?}");
    assert!(
        reads * 8 < index.pages,
        "{reads} reads of {} pages",
        index.pages
    );
}
