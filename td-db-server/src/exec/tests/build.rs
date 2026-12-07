//! Maintenance build oracles (DESIGN.md §15, §19): each build kind over
//! a populated table, with an active schema's writes between the steps,
//! ends equal to the reference's fresh build and answers its queries;
//! a violation, met before Prepare or by a write during the build,
//! fails the migration naming its row; a cancel drops the pending
//! trees; an activation waits for the builds; a crash at any write of
//! the steps, the program or the activation reopens consistent and
//! resumes, the program run once; steps are held to their bounds; the
//! step paths allocate nothing; a preparation a cancel made stale never
//! activates; a failed migration is maintained no more; a program
//! writes no table the new schema loosens; verdicts judge the state a
//! transaction leaves; a cancel refuses a damaged record.

use super::migrate::{act, activate, create, db, disk, ledger, maps, stored};
use super::*;
use crate::catalog::{Begin, Cancel, Pending, ViolationKind};
use crate::exec::build::{TAIL_LOG, TAIL_OPS};
use td_db::engine::{Abort, CATALOG};
use td_db::error::Error;
use td_db::sim::Fate;
use td_db::txn::{Stop, Tx, Write};
use td_db_plan::{COMMAND_VISITS_MAX, LOG_MAX, TREE_OPS_MAX};

const B1: &str = "store b version 1; role r;
table p { id u32, primary key (id), }
table t { id u32, v u32, k u32?, w text(64)?, pid u32?, primary key (id), index by_w (w), }
command putp(id u32) for r { insert p (id) values ($id); }
command delp(id u32) for r { delete from p where id = $id; }
command put(id u32, v u32, k u32?, w text(64)?, pid u32?) for r {
    insert t (id, v, k, w, pid) values ($id, $v, $k, $w, $pid); }
command setv(id u32, v u32) for r { update t set v = $v where id = $id; }
command setw(id u32, w text(64)?) for r { update t set w = $w where id = $id; }
command setk(id u32, k u32?) for r { update t set k = $k where id = $id; }
command setp(id u32, pid u32?) for r { update t set pid = $pid where id = $id; }
command del(id u32) for r { delete from t where id = $id; }
query get(id u32) for r { select v, k, w, pid from t where id = $id }
query by_w(w text(64)) for r { select id from t where w = $w limit 4096 scan 20000 }
";

/// Every kind at once: the changed index (now partial), a plain, a
/// unique and a trigram index, a check and a foreign key.
const ALL: &str = "index by_w (w) where w is not null, index by_v (v), \
    unique index by_k (k), trigram index tw (v; w), index by_pid (pid), \
    check (v < 1000), foreign key (pid) references p,";
const ALL_QUERIES: &str = "
query by_v(v u32) for r { select id from t where v = $v limit 4096 scan 20000 }
query by_k(k u32) for r { select id from t where k = $k limit 4096 scan 20000 }
query find(v u32, term text(64)) for r {
    select id from t where v = $v and w contains $term limit 4096 scan 20000 }
";

/// Version 2 of [`B1`]: table `t`'s indexes, checks and foreign keys
/// `items`, then `statements`.
fn v2(items: &str, statements: &str) -> String {
    B1.replace("version 1", "version 2")
        .replace("index by_w (w), }", &format!("{items} }}"))
        + statements
}

const WORDS: &[&str] = &["alpha", "beta", "gamma", "delta", "epsilon", "zeta"];

fn text(rng: &mut Rng) -> MArg {
    let a = WORDS[rng.below(WORDS.len() as u64) as usize];
    let b = WORDS[rng.below(WORDS.len() as u64) as usize];
    t(&format!("{a} {b}"))
}

/// Run an admin's transaction: its outcome, `None` if the store failed.
fn try_run(e: &mut Eng<'_>, p: &dyn Program, request: &[u8]) -> Option<Outcome> {
    let r = TxnRequest {
        role: ADMIN_ROLE,
        request,
        ..req(e, p)
    };
    e.run_group(&[Request::Txn(r)]).ok().map(|o| o.results()[0])
}

fn run(e: &mut Eng<'_>, p: &dyn Program, request: &[u8]) -> Outcome {
    try_run(e, p, request).unwrap()
}

pub(super) fn begin(e: &mut Eng<'_>, next: &Prepared, s2: &Schema<'_>) -> Outcome {
    let b = Begin {
        next,
        source: s2.source(),
    };
    run(e, &b, &b.request())
}

fn work(e: &Eng<'_>, b: &Builder<'_>) -> Work {
    b.work(&e.snapshot().unwrap()).unwrap()
}

/// Run work other than build steps until a build step is due or none
/// is left: what [`Builder::work`] says last.
fn settle(e: &mut Eng<'_>, b: &mut Builder<'_>) -> Work {
    for _ in 0..1_000 {
        let w = work(e, b);
        let o = match w {
            Work::Merge(i) => run(e, &b.merge(i, MERGE_SLICE), &[]),
            Work::Program => run(e, &b.program_step("admin"), &[]),
            _ => return w,
        };
        assert!(matches!(o, Outcome::Committed(_)), "{w:?}: {o:?}");
    }
    panic!("no end of merges and commands")
}

/// Every step to the end and the activation: whether each committed.
pub(super) fn finish(
    e: &mut Eng<'_>,
    b: &mut Builder<'_>,
    next: &Prepared,
    s2: &Schema<'_>,
) -> bool {
    for _ in 0..1_000 {
        let w = match e.snapshot().ok().map(|s| b.work(&s)) {
            Some(Ok(w)) => w,
            _ => return false,
        };
        let o = match w {
            Work::Build => try_run(e, &b.build_step(8), &[]),
            Work::Program => try_run(e, &b.program_step("admin"), &[]),
            Work::Merge(i) => try_run(e, &b.merge(i, MERGE_SLICE), &[]),
            Work::Ready => {
                let a = act(next, s2);
                return matches!(try_run(e, &a, &a.request()), Some(Outcome::Committed(_)));
            }
            Work::Failed(v) => panic!("{v:?}"),
        };
        if !matches!(o, Some(Outcome::Committed(_))) {
            return false;
        }
    }
    panic!("no end of the migration's work")
}

/// An active schema's random write through the builder's hook.
fn churn(
    rng: &mut Rng,
    w: &mut World<'_>,
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    b: &mut Builder<'_>,
) {
    let n = rng.below(330);
    let id = u(n);
    let pid = |rng: &mut Rng| match rng.below(6) {
        0 => null(),
        n => u(n),
    };
    let call: Vec<(&str, Vec<MArg>)> = match rng.below(8) {
        0 | 1 => {
            let v = u(rng.below(1000));
            let wv = if rng.below(2) == 0 { null() } else { text(rng) };
            vec![("put", vec![id, v, u(n), wv, pid(rng)])]
        }
        2 => vec![("setv", vec![id, u(rng.below(1000))])],
        3 => vec![("setw", vec![id, text(rng)])],
        4 => {
            let k = if rng.below(2) == 0 {
                null()
            } else {
                u(n + 10_000)
            };
            vec![("setk", vec![id, k])]
        }
        5 => vec![("setp", vec![id, pid(rng)])],
        6 => vec![("del", vec![id])],
        _ => vec![("putp", vec![u(6)]), ("delp", vec![u(6)])],
    };
    let _ = w.both_with(e, ex, "r", &call, &[], Some(b));
}

/// The trigram index `ii` of `m`'s store adopted from the numbers the
/// build gave its rows.
fn adopt(e: &Eng<'_>, m: &mut Model<'_>, cat: &Catalog, ii: usize) {
    let back = dump(e, cat.indexes()[ii] + 1);
    let be = |v: &[u8]| u32::from_be_bytes(v[..4].try_into().unwrap());
    let nums = back
        .iter()
        .filter(|(k, _)| !k.is_empty())
        .map(|(k, v)| (k.clone(), be(v)))
        .collect();
    m.adopt(ii, &nums, back.get(&vec![]).map_or(0, |v| be(v)));
}

fn index_named(s: &Schema<'_>, name: &str) -> usize {
    (0..s.indexes().len())
        .find(|&i| s.text(s.indexes()[i].name) == name)
        .unwrap()
}

/// Seed `p` with 1 to 5 and `t` with 150 rows of even ids.
fn seed(w: &mut World<'_>, e: &mut Eng<'_>, ex: &mut Executor<'_>, rng: &mut Rng) {
    let ps: Vec<(&str, Vec<MArg>)> = (1..=5).map(|i| ("putp", vec![u(i)])).collect();
    w.both(e, ex, "r", &ps, &[]).unwrap();
    for chunk in (0..150u64).collect::<Vec<_>>().chunks(50) {
        let calls: Vec<(&str, Vec<MArg>)> = chunk
            .iter()
            .map(|&i| {
                let wv = if i % 3 == 0 { text(rng) } else { null() };
                let pid = if i % 4 == 0 { null() } else { u(1 + i % 5) };
                ("put", vec![u(2 * i), u(i * 7 % 100), u(2 * i), wv, pid])
            })
            .collect();
        w.both(e, ex, "r", &calls, &[]).unwrap();
    }
}

/// Every kind built over a populated table while the active schema
/// writes between the steps, rows below and above the cursor alike:
/// the store ends as the reference's fresh build of the final rows,
/// the active schema's queries answer as the reference all along and
/// never read a pending tree, and the new schema's answer as its
/// reference once active.
#[test]
fn every_build_kind_with_writes_between_steps_ends_as_a_fresh_build() {
    let src2 = v2(ALL, ALL_QUERIES);
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut rng = Rng(7);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        seed(&mut w1, e, &mut ex1, &mut rng);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let ch = n2.changes();
        assert_eq!(
            (ch.indexes_built, ch.indexes_removed, ch.checks_validated),
            (5, 1, 1)
        );
        assert_eq!(ch.foreign_keys_validated, 1);
        let first = n2.build().unwrap().first_tree;
        // The active schema's statements read no tree the build makes.
        assert!(c1.trees().all(|(t, _)| t < first));
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        // Without the hook, the active schema's command is Busy.
        let put = w1.st("put");
        let (o, _) = command(
            e,
            &mut ex1,
            "r",
            &[(put, &[u(999), u(1), null(), null(), null()], &[])],
        );
        assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_MIGRATION)));
        let mut steps = 0;
        loop {
            match settle(e, &mut b) {
                Work::Build => {}
                Work::Ready => break,
                w => panic!("{w:?}"),
            }
            let o = run(e, &b.build_step(23), &[]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            // The row at the cursor, the last the step read, rewritten.
            let pass = crate::catalog::pass_key(c1.tables()[1]);
            let at = dump(e, CATALOG)
                .get(pass.as_slice())
                .and_then(|v| w1.m.st.tables[1].get(v.get(1..)?))
                .map(|row| row[0].clone());
            if let Some(id) = at {
                let call = vec![MArg::V(id), text(&mut rng)];
                w1.both_with(e, &mut ex1, "r", &[("setw", call)], &[], Some(&mut b))
                    .unwrap();
            }
            for _ in 0..10 {
                churn(&mut rng, &mut w1, e, &mut ex1, &mut b);
            }
            for id in [0, 4, 160, 298] {
                w1.query(e, &mut ex1, "r", "get", vec![u(id)]);
            }
            w1.query(e, &mut ex1, "r", "by_w", vec![t("alpha beta")]);
            steps += 1;
            assert!(steps < 100);
        }
        assert!(steps > 5, "{steps} steps");
        assert!(matches!(
            activate(e, &act(&n2, &s2), [9; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        // The changed index's old tree is dropped.
        let old_by_w = c1.indexes()[index_named(&s1, "by_w")];
        assert!(e.tree_info(old_by_w).unwrap().is_none());
        let (tm, im, cm) = maps(&c1, &s1, &s2);
        let mut m2 = w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
        let tw = index_named(&s2, "tw");
        adopt(e, &mut m2, &c2, tw);
        check_state(e, &m2, &c2);
        let mut ex2 = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
        let mut w2 = World {
            s: &s2,
            cat: &c2,
            m: m2,
        };
        let search = |w: &World<'_>, e: &Eng<'_>, ex: &mut Executor<'_>| {
            for v in 0..100 {
                w.query(e, ex, "r", "by_v", vec![u(v)]);
            }
            for k in [0, 2, 10_002, 296] {
                w.query(e, ex, "r", "by_k", vec![u(k)]);
            }
            for v in [0, 7, 14, 21] {
                w.query(e, ex, "r", "find", vec![u(v), t("alp")]);
            }
            w.query(e, ex, "r", "by_w", vec![t("alpha beta")]);
        };
        search(&w2, e, &mut ex2);
        trigram::merge_all(e, &mut ex2, &mut w2, tw, MERGE_SLICE);
        search(&w2, e, &mut ex2);
        // The new schema's constraints hold from here.
        let dup = vec![u(1001), u(1), u(2), null(), null()];
        w2.both(e, &mut ex2, "r", &[("put", dup)], &[]).unwrap_err();
    });
}

/// td-mta's store gains an index and a check on its mailboxes while
/// mailboxes are added between the steps.
#[test]
fn td_mtas_mailboxes_gain_an_index_and_a_check() {
    let src1 = format!("{MTA}{MTA_SEED}");
    let src2 = src1
        .replace("store mail version 1;", "store mail version 2;")
        .replacen(
            "check (len(name) >= 1),",
            "check (len(name) >= 1),\n    check (sort_order < 1000),\n    \
         index by_name (account, name),",
            1,
        );
    let (s1, s2) = (schema(&src1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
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
            w1.both(e, &mut ex1, mt, &[("seed_account", vec![id(a), u(1)])], &[])
                .unwrap();
            for m in 0..12u8 {
                let name = t(&format!("box {}", (m * 5 + a) % 7));
                let call = vec![id(a), id(10 * a + m), name, null(), null()];
                w1.both(e, &mut ex1, mt, &[("seed_mailbox", call)], &[])
                    .unwrap();
            }
        }
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        let mut m = 100u8;
        while settle(e, &mut b) == Work::Build {
            let o = run(e, &b.build_step(5), &[]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            for a in 1..=3u8 {
                let call = vec![id(a), id(m), t("late"), null(), null()];
                w1.both_with(
                    e,
                    &mut ex1,
                    mt,
                    &[("seed_mailbox", call)],
                    &[],
                    Some(&mut b),
                )
                .unwrap();
                m += 1;
            }
        }
        assert_eq!(work(e, &b), Work::Ready);
        assert!(matches!(
            activate(e, &act(&n2, &s2), [9; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        let (tm, im, cm) = maps(&c1, &s1, &s2);
        let m2 = w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
        check_state(e, &m2, &c2);
    });
}

/// The pk of `t`'s row `id` as the reference encodes it.
fn pk_of(m: &Model<'_>, id: u64) -> Vec<u8> {
    m.st.tables[1]
        .iter()
        .find(|(_, r)| r[0] == O::Uint(id))
        .map(|(k, _)| k.clone())
        .unwrap()
}

/// Each violation fails the migration naming its row: a duplicate
/// unique key met by the pass and one written below the cursor, a check
/// false for a row, a child without its parent and a parent deleted
/// under a covered child. The writing transaction commits; an
/// activation of the failed migration is refused; a cancel drops what
/// it built, and the store serves on at its version.
#[test]
fn a_violation_fails_the_migration_naming_its_row() {
    let s1 = schema(B1);
    let p1 = plans(&s1);
    let unique = v2("index by_w (w), unique index by_k (k),", "");
    let check = v2("index by_w (w), check (v < 100),", "");
    let fk = v2(
        "index by_w (w), index by_pid (pid), foreign key (pid) references p,",
        "",
    );
    type Hook<'a> = &'a dyn Fn(&mut World<'_>, &mut Eng<'_>, &mut Executor<'_>, &mut Builder<'_>);
    let none: Hook<'_> = &|_, _, _, _| {};
    let dup_below: Hook<'_> = &|w, e, ex, b| {
        let call = vec![u(1), u(1), u(4), null(), null()];
        w.both_with(e, ex, "r", &[("put", call)], &[], Some(b))
            .unwrap();
    };
    let del_parent: Hook<'_> = &|w, e, ex, b| {
        w.both_with(e, ex, "r", &[("delp", vec![u(1)])], &[], Some(b))
            .unwrap();
    };
    // Each case: its source, the row unlike the rest (id, v, k, pid),
    // what runs after the first step, and the violation's kind, item
    // (an index's name, else 0) and row (a `t` id, else `p`'s).
    type Case<'a> = (
        &'a str,
        (u64, u64, u64, u64),
        Hook<'a>,
        ViolationKind,
        &'a str,
        Result<u64, u64>,
    );
    let cases: &[Case<'_>] = &[
        (
            &unique,
            (21, 1, 4, 1),
            none,
            ViolationKind::Unique,
            "by_k",
            Ok(21),
        ),
        (
            &unique,
            (2, 2, 2, 1),
            dup_below,
            ViolationKind::Unique,
            "by_k",
            Ok(1),
        ),
        (
            &check,
            (30, 500, 30, 1),
            none,
            ViolationKind::Check,
            "",
            Ok(30),
        ),
        (
            &fk,
            (12, 1, 12, 9),
            none,
            ViolationKind::ForeignKey,
            "",
            Ok(12),
        ),
        (
            &fk,
            (2, 2, 2, 1),
            del_parent,
            ViolationKind::ForeignKey,
            "",
            Err(1),
        ),
    ];
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        let ps: Vec<(&str, Vec<MArg>)> = (1..=2).map(|i| ("putp", vec![u(i)])).collect();
        w1.both(e, &mut ex1, "r", &ps, &[]).unwrap();
        let p_key = |m: &Model<'_>, id: u64| {
            m.st.tables[0]
                .iter()
                .find(|(_, r)| r[0] == O::Uint(id))
                .map(|(k, _)| k.clone())
                .unwrap()
        };
        let parent_one = p_key(&w1.m, 1);
        for (src, odd, between, kind, item, row) in cases {
            let s2 = schema(src);
            let p2 = plans(&s2);
            let (i, v, k, pid) = *odd;
            let mut calls: Vec<(&str, Vec<MArg>)> = (0..20u64)
                .filter(|&j| 2 * j != i)
                .map(|j| ("put", vec![u(2 * j), u(j), u(2 * j), null(), u(1 + j % 2)]))
                .collect();
            calls.push(("put", vec![u(i), u(v), u(k), null(), u(pid)]));
            w1.both(e, &mut ex1, "r", &calls, &[]).unwrap();
            let c = stored(e, &s1);
            let n2 = Prepared::next(&c, &s1, &s2, &budget()).unwrap();
            assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
            let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
            let o = run(e, &b.build_step(5), &[]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            between(&mut w1, e, &mut ex1, &mut b);
            while settle(e, &mut b) == Work::Build {
                let o = run(e, &b.build_step(5), &[]);
                assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            }
            let Work::Failed(got) = work(e, &b) else {
                panic!("{src}: not failed")
            };
            let item = if item.is_empty() {
                0
            } else {
                index_named(&s2, item) as u32
            };
            let (tree, key) = match row {
                Ok(id) => (c.tables()[1], pk_of(&w1.m, *id)),
                Err(_) => (c.tables()[0], parent_one.clone()),
            };
            assert_eq!(
                (got.kind, got.item, got.tree, got.key()),
                (*kind, item, tree, key.as_slice()),
                "{src}"
            );
            let snap = e.snapshot().unwrap();
            let mut text = td_alloc::BudgetVec::new(&budget()).unwrap();
            let pending = Pending::read(&snap, &mut text).unwrap().unwrap();
            drop(snap);
            assert_eq!(pending.failed, Some(got));
            // Refused while failed; cancelled, its trees dropped.
            let a = act(&n2, &s2);
            assert!(matches!(
                run(e, &a, &a.request()),
                Outcome::Rejected(Error::Invalid(_))
            ));
            let first = n2.build().unwrap().first_tree;
            let next_tree = n2.catalog().next_tree();
            assert!((first..next_tree).all(|t| e.tree_info(t).unwrap().is_some()));
            let cancel = Cancel {
                digest: *n2.catalog().digest(),
                active: &c,
            };
            assert!(matches!(
                run(e, &cancel, &cancel.request()),
                Outcome::Committed(_)
            ));
            assert!((first..next_tree).all(|t| e.tree_info(t).unwrap().is_none()));
            let snap = e.snapshot().unwrap();
            assert_eq!(Pending::read(&snap, &mut text).unwrap(), None);
            drop(snap);
            // The store serves on at version 1, without the hook.
            let back = stored(e, &s1);
            assert_eq!((back.version(), back.next_tree()), (1, next_tree));
            let del: Vec<(&str, Vec<MArg>)> = w1.m.st.tables[1]
                .values()
                .map(|r| {
                    let O::Uint(id) = r[0] else { panic!() };
                    ("del", vec![u(id)])
                })
                .collect();
            w1.both(e, &mut ex1, "r", &del, &[]).unwrap();
            if w1.m.st.tables[0].len() < 2 {
                w1.both(e, &mut ex1, "r", &[("putp", vec![u(1)])], &[])
                    .unwrap();
            }
        }
    });
}

/// An activation is refused while a build is pending; the active
/// schema's command is `Busy` without the hook and with a hook of a
/// cancelled migration; a cancel drops the trees and their ids stay
/// taken; a migration prepared again builds and activates.
#[test]
fn activate_waits_for_the_builds_and_a_cancel_drops_them() {
    let src2 = v2(ALL, ALL_QUERIES);
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut rng = Rng(11);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        seed(&mut w1, e, &mut ex1, &mut rng);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        let a = act(&n2, &s2);
        // Not begun: refused.
        assert!(matches!(
            run(e, &a, &a.request()),
            Outcome::Rejected(Error::Invalid(_))
        ));
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        // Begun again: refused.
        assert!(matches!(
            begin(e, &n2, &s2),
            Outcome::Rejected(Error::Invalid(_))
        ));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        let o = run(e, &b.build_step(40), &[]);
        assert!(matches!(o, Outcome::Committed(_)));
        assert!(matches!(
            run(e, &a, &a.request()),
            Outcome::Rejected(Error::Invalid(_))
        ));
        let seq = e.commit_seq();
        let cancel = Cancel {
            digest: *n2.catalog().digest(),
            active: &c1,
        };
        assert!(matches!(
            run(e, &cancel, &cancel.request()),
            Outcome::Committed(_)
        ));
        assert_eq!(e.commit_seq(), seq + 1);
        let first = n2.build().unwrap().first_tree;
        assert!((first..n2.catalog().next_tree()).all(|t| e.tree_info(t).unwrap().is_none()));
        // A hook of the cancelled migration is Busy; none commits.
        let call = vec![u(999), u(1), null(), null(), null()];
        let put = w1.st("put");
        let (o, _) = command_with(e, &mut ex1, "r", &[(put, &call, &[])], Some(&mut b));
        assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_MIGRATION)));
        w1.both(e, &mut ex1, "r", &[("put", call)], &[]).unwrap();
        // Begun from the old base: its trees are taken.
        assert_eq!(begin(e, &n2, &s2), Outcome::Aborted(Abort::SchemaChanged));
        let c1b = stored(e, &s1);
        let n2b = Prepared::next(&c1b, &s1, &s2, &budget()).unwrap();
        assert_eq!(n2b.build().unwrap().first_tree, n2.catalog().next_tree());
        assert!(matches!(begin(e, &n2b, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2b, &key(), &budget()).unwrap();
        assert!(finish(e, &mut b, &n2b, &s2));
        let c2 = stored(e, &s2);
        let (tm, im, cm) = maps(&c1b, &s1, &s2);
        let mut m2 = w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
        adopt(e, &mut m2, &c2, index_named(&s2, "tw"));
        check_state(e, &m2, &c2);
    });
}

const PROGRAM: &str = "
command bump() for migration { update t set v = v + 1 where id = 4; }
command add() for migration { insert t (id, v) values (1001, 5); }
";

/// A store with a migration begun at every cut of its steps', its
/// program's and its activation's writes and syncs, crashed: it reopens
/// at version 1 with the migration pending, resumed by a server's
/// `Pending::read` and `Prepared::resume` to its end, or at version 2;
/// either way the store is the reference's and the program ran once.
#[test]
fn a_build_and_its_program_resume_through_a_crash() {
    let _slot = Slot::take();
    let src2 = v2("index by_w (w), index by_v (v),", PROGRAM);
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let st = |n: &str| s1.statement(n).unwrap();
    let calls: Vec<(u16, Vec<MArg>)> = (0..30u64)
        .map(|i| (st("put"), vec![u(i), u(i), u(i), null(), null()]))
        .collect();
    let mut cut = 0u64;
    let mut resumed = 0;
    loop {
        let d = disk();
        let (acked, c1) = {
            let db = db(&d);
            let mut e = create(&db);
            let c1 = bootstrap(&mut e, &s1);
            let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
            let ec: Vec<(u16, &[MArg], &[Upload<'_>])> = calls
                .iter()
                .map(|(s, a)| (*s, a.as_slice(), &[][..]))
                .collect();
            assert!(matches!(
                command(&mut e, &mut ex1, "r", &ec).0,
                Outcome::Committed(_)
            ));
            let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
            assert!(matches!(begin(&mut e, &n2, &s2), Outcome::Committed(_)));
            d.s.power_off_after(cut).unwrap();
            let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
            (
                finish(&mut e, &mut b, &n2, &s2) && d.s.powered().unwrap(),
                c1,
            )
        };
        let fates: &[fn(td_db::sim::Unsynced) -> Fate] =
            &[|_| Fate::Keep, |_| Fate::Drop, |_| Fate::Garbage];
        d.s.crash_with(fates[(cut % 3) as usize]).unwrap();
        let db = db(&d);
        let (mut e, _) = Engine::open(&db).unwrap();
        let snap = e.snapshot().unwrap();
        let mut text = td_alloc::BudgetVec::new(&budget()).unwrap();
        let pending = Pending::read(&snap, &mut text).unwrap();
        drop(snap);
        let n2 = match pending {
            Some(p) => {
                assert!(!acked, "cut {cut}: acknowledged and pending");
                assert_eq!(text.as_slice(), s2.source());
                let c = stored(&e, &s1);
                let n2 = Prepared::resume(&c, &s1, &s2, &p, &budget()).unwrap();
                let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
                assert!(finish(&mut e, &mut b, &n2, &s2), "cut {cut}");
                resumed += 1;
                n2
            }
            None => Prepared::next(&c1, &s1, &s2, &budget()).unwrap(),
        };
        // Version 2, the program run once, the index built.
        let c2 = stored(&e, &s2);
        let row = ledger(&e, 2).unwrap();
        assert_eq!(&row.program, n2.build().unwrap().program_digest());
        assert_ne!(row.program, [0; 32]);
        let mut m = Model::new(&s1, NOW);
        m.transaction(&calls, "r").unwrap();
        m.transaction(&[(st("setv"), vec![u(4), u(5)])], "r")
            .unwrap();
        m.transaction(
            &[(st("put"), vec![u(1001), u(5), null(), null(), null()])],
            "r",
        )
        .unwrap();
        let (tm, im, cm) = maps(&c1, &s1, &s2);
        let m2 = m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
        check_state(&e, &m2, &c2);
        if acked {
            break;
        }
        cut += 1;
        assert!(cut < 400, "the migration never completed");
    }
    assert!(resumed > 10, "{resumed} resumed");
}

/// The program's refusals: before the builds are done, a column the
/// active schema's rows lack set to other than its default, a table
/// that loses an index the active schema reads, and a program that has
/// run; each changes nothing.
#[test]
fn a_programs_refusals_change_nothing() {
    let s1 = schema(B1);
    let p1 = plans(&s1);
    let added = B1
        .replace("version 1", "version 2")
        .replace("pid u32?, primary", "pid u32?, x u32 default 3, primary")
        + "command fill() for migration { update t set x = 4 where id = 1; }";
    let frozen = v2(
        "index by_w (w) where w is not null,",
        "command fill() for migration { update t set v = 4 where id = 1; }",
    );
    let built = v2(
        "index by_w (w), index by_v (v),",
        "command fill() for migration { update t set v = 4 where id = 1; }",
    );
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        let row = vec![u(1), u(1), null(), null(), null()];
        w1.both(e, &mut ex1, "r", &[("put", row)], &[]).unwrap();
        for (src, why) in [
            (
                &added,
                "a migration command sets a column the active schema's rows lack",
            ),
            (&frozen, FROZEN),
            (&built, "a build is pending"),
        ] {
            let s2 = schema(src);
            let p2 = plans(&s2);
            let c = stored(e, &s1);
            let n2 = Prepared::next(&c, &s1, &s2, &budget()).unwrap();
            assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
            let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
            while src != &built && work(e, &b) == Work::Build {
                run(e, &b.build_step(BUILD_SLICE), &[]);
            }
            let seq = e.commit_seq();
            let o = run(e, &b.program_step("admin"), &[]);
            assert_eq!(o, Outcome::Rejected(Error::Invalid(why)), "{src}");
            assert_eq!(e.commit_seq(), seq);
            check_state(e, &w1.m, &c1);
            let cancel = Cancel {
                digest: *n2.catalog().digest(),
                active: &c,
            };
            assert!(matches!(
                run(e, &cancel, &cancel.request()),
                Outcome::Committed(_)
            ));
        }
        // Run once, then refused.
        let s2 = schema(&built);
        let p2 = plans(&s2);
        let c = stored(e, &s1);
        let n2 = Prepared::next(&c, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        while settle(e, &mut b) == Work::Build {
            run(e, &b.build_step(BUILD_SLICE), &[]);
        }
        assert_eq!(work(e, &b), Work::Ready);
        let o = run(e, &b.program_step("admin"), &[]);
        assert_eq!(
            o,
            Outcome::Rejected(Error::Invalid("the migration's program has run"))
        );
        // Active, its commands are no one's to call.
        assert!(matches!(
            activate(e, &act(&n2, &s2), [9; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        let mut ex2 = Executor::new(&s2, &p2, &c2, &key(), &budget()).unwrap();
        let fill = s2.statement("fill").unwrap();
        let (o, _) = command(e, &mut ex2, "admin", &[(fill, &[], &[])]);
        let why = "a migration command runs only as its migration's program";
        assert_eq!(o, Outcome::Rejected(Error::Invalid(why)));
    });
}

/// A step reads the rows whose worst case its bounds hold and no more:
/// at a bound one row's short, none; at the defaults, the slice.
#[test]
fn a_step_is_held_to_its_bounds() {
    let src2 = v2("index by_w (w), index by_v (v), unique index by_k (k),", "");
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut rng = Rng(3);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        seed(&mut w1, e, &mut ex1, &mut rng);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        let ib = p2.tables()[1].insert;
        let pass = crate::catalog::pass_key(c1.tables()[1]);
        let cursor = |e: &Eng<'_>| dump(e, CATALOG).get(pass.as_slice()).cloned();
        let rooms = [
            [2 + 4 * (1 + ib.visits), TREE_OPS_MAX, LOG_MAX],
            [COMMAND_VISITS_MAX, TAIL_OPS + 3 * ib.tree_ops, LOG_MAX],
            [
                COMMAND_VISITS_MAX,
                TREE_OPS_MAX,
                TAIL_LOG + 5 * ib.log_bytes,
            ],
        ];
        for room in rooms {
            b.room = Some(room);
            let o = run(e, &b.build_step(BUILD_SLICE), &[]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            let (v, ops, log, rows) = b.seen;
            assert!(rows > 0 && rows < BUILD_SLICE, "{room:?}: {rows}");
            assert!(v <= room[0] && ops + TAIL_OPS <= room[1] && log + TAIL_LOG <= room[2]);
            // The next row's worst case would not have fit.
            let next = v + 1 + ib.visits > room[0]
                || ops + ib.tree_ops + TAIL_OPS > room[1]
                || log + ib.log_bytes + TAIL_LOG > room[2];
            assert!(next, "{room:?}: stopped early at {rows}");
            // One row's short: nothing read, the cursor where it was.
            let before = cursor(e);
            b.room = Some([room[0].min(2 + ib.visits), room[1], room[2]]);
            assert!(matches!(
                run(e, &b.build_step(BUILD_SLICE), &[]),
                Outcome::Committed(_)
            ));
            assert_eq!(b.seen.3, 0);
            assert_eq!(cursor(e), before);
        }
        b.room = None;
        let o = run(e, &b.build_step(BUILD_SLICE), &[]);
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        assert!(b.seen.3 > 100, "{}", b.seen.3);
    });
}

/// Build steps, the hook's maintenance, a merge of a pending trigram
/// index and the program's commands allocate nothing.
#[test]
fn build_steps_and_maintenance_allocate_nothing() {
    // The program writes `t`: its active indexes are all kept.
    let items = ALL.replace("index by_w (w) where w is not null", "index by_w (w)");
    let src2 = v2(&items, &format!("{ALL_QUERIES}{PROGRAM}"));
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut rng = Rng(5);
    with_store(|_, e| {
        let memory = setup_budget();
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &memory).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        seed(&mut w1, e, &mut ex1, &mut rng);
        let n2 = Prepared::next(&c1, &s1, &s2, &memory).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &memory).unwrap();
        let tw = index_named(&s2, "tw") as u32;
        exhaust_setup(&memory);
        td_alloc::with_reservation_limit(0, || {
            while settle(e, &mut b) == Work::Build {
                run(e, &b.build_step(30), &[]);
                churn(&mut rng, &mut w1, e, &mut ex1, &mut b);
                run(e, &b.merge(tw, MERGE_SLICE), &[]);
            }
        });
        assert_eq!(work(e, &b), Work::Ready);
    });
}

/// Commit `calls` of the active schema through `b`'s hook, in the store
/// only: the outcome.
fn hooked(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    b: &mut Builder<'_>,
    s: &Schema<'_>,
    calls: &[(&str, Vec<MArg>)],
) -> Outcome {
    let numbered: Vec<(u16, Vec<MArg>)> = calls
        .iter()
        .map(|(n, a)| (s.statement(n).unwrap(), a.clone()))
        .collect();
    let ec: Vec<(u16, &[MArg], &[Upload<'_>])> = numbered
        .iter()
        .map(|(st, a)| (*st, a.as_slice(), &[][..]))
        .collect();
    command_with(e, ex, "r", &ec, Some(b)).0
}

/// A preparation made stale by a cancel, its version and digest still
/// the store's, never activates nor builds: one begun again after the
/// cancel (whose trees are the new Begin's), and an instant one
/// prepared before another was begun and cancelled (whose new table
/// would take a cancelled tree's id).
#[test]
fn a_stale_preparation_never_activates() {
    let src2 = v2("index by_w (w), index by_v (v),", "");
    let inst = B1.replace("version 1", "version 2") + "table u { id u32, primary key (id), }\n";
    let (s1, s2, s2i) = (schema(B1), schema(&src2), schema(&inst));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let mut rng = Rng(13);
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        seed(&mut w1, e, &mut ex1, &mut rng);
        // An instant migration prepared first, then another begun and
        // cancelled: its tree ids are taken.
        let ia = Prepared::next(&c1, &s1, &s2i, &budget()).unwrap();
        let n1 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n1, &s2), Outcome::Committed(_)));
        let cancel = Cancel {
            digest: *n1.catalog().digest(),
            active: &c1,
        };
        assert!(matches!(
            run(e, &cancel, &cancel.request()),
            Outcome::Committed(_)
        ));
        assert_eq!(
            activate(e, &act(&ia, &s2i), [1; 16]),
            Outcome::Aborted(Abort::SchemaChanged)
        );
        // The same source begun again from the store's catalog.
        let c1b = stored(e, &s1);
        let n2 = Prepared::next(&c1b, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut stale = Builder::new(&s2, &p2, &n1, &key(), &budget()).unwrap();
        let o = run(e, &stale.build_step(BUILD_SLICE), &[]);
        assert_eq!(o, Outcome::Aborted(Abort::SchemaChanged));
        let row = vec![("put", vec![u(1), u(1), null(), null(), null()])];
        let o = hooked(e, &mut ex1, &mut stale, &s1, &row);
        assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_MIGRATION)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        while settle(e, &mut b) == Work::Build {
            run(e, &b.build_step(BUILD_SLICE), &[]);
        }
        assert_eq!(
            activate(e, &act(&n1, &s2), [2; 16]),
            Outcome::Aborted(Abort::SchemaChanged)
        );
        assert!(matches!(
            activate(e, &act(&n2, &s2), [3; 16]),
            Outcome::Committed(_)
        ));
        let c2 = stored(e, &s2);
        assert!(c2.trees().all(|(t, _)| e.tree_info(t).unwrap().is_some()));
        let (tm, im, cm) = maps(&c1, &s1, &s2);
        let m2 = w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
        check_state(e, &m2, &c2);
    });
}

/// A failed migration's hook keeps nothing more: writes of rows its
/// pass covered commit past the pending trigram rows' cap.
#[test]
fn a_failed_migration_is_maintained_no_more() {
    let src2 = v2(
        "index by_w (w), unique index by_k (k), trigram index tw (v; w),",
        "",
    );
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        // The pass reads every row and fails at the last, a duplicate.
        let mut rows: Vec<(&str, Vec<MArg>)> = (0..40u64)
            .map(|i| ("put", vec![u(10_000 + i), u(1), u(i), null(), null()]))
            .collect();
        rows.push(("put", vec![u(10_040), u(1), u(3), null(), null()]));
        assert!(matches!(
            hooked_none(e, &mut ex1, &s1, &rows),
            Outcome::Committed(_)
        ));
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
        run(e, &b.build_step(BUILD_SLICE), &[]);
        assert!(matches!(work(e, &b), Work::Failed(_)));
        for batch in 0..22u64 {
            let calls: Vec<(&str, Vec<MArg>)> = (0..50u64)
                .map(|i| {
                    let id = batch * 50 + i;
                    ("put", vec![u(id), u(1), null(), t("some words"), null()])
                })
                .collect();
            let o = hooked(e, &mut ex1, &mut b, &s1, &calls);
            assert!(matches!(o, Outcome::Committed(_)), "batch {batch}: {o:?}");
        }
    });
}

/// The same without a hook.
fn hooked_none(
    e: &mut Eng<'_>,
    ex: &mut Executor<'_>,
    s: &Schema<'_>,
    calls: &[(&str, Vec<MArg>)],
) -> Outcome {
    let numbered: Vec<(u16, Vec<MArg>)> = calls
        .iter()
        .map(|(n, a)| (s.statement(n).unwrap(), a.clone()))
        .collect();
    let ec: Vec<(u16, &[MArg], &[Upload<'_>])> = numbered
        .iter()
        .map(|(st, a)| (*st, a.as_slice(), &[][..]))
        .collect();
    command(e, ex, "r", &ec).0
}

const LOOSE_V1: &str = "store c version 1; role r;
table p { id u32, primary key (id), }
table t { id u32, v u32, pid u32?, primary key (id), index by_pid (pid),
          check (v < 100), foreign key (pid) references p, }
table u { id u32, primary key (id), }
command putp(id u32) for r { insert p (id) values ($id); }
command put(id u32, v u32, pid u32?) for r { insert t (id, v, pid) values ($id, $v, $pid); }
command putu(id u32) for r { insert u (id) values ($id); }
";

/// A program writes no table whose check or foreign key the new schema
/// drops, as child or parent, so a cancel leaves the active schema's
/// rules held; a table it keeps whole it writes.
#[test]
fn a_program_writes_no_table_the_new_schema_loosens() {
    let s1 = schema(LOOSE_V1);
    let p1 = plans(&s1);
    let v2 = |table: &str, program: &str| {
        LOOSE_V1.replace("version 1", "version 2").replace(
            "          check (v < 100), foreign key (pid) references p, }",
            table,
        ) + &format!("command go() for migration {{ {program} }}\n")
    };
    let no_check = "          foreign key (pid) references p, }";
    let no_fk = "          check (v < 100), }";
    let cases: &[(String, Option<&str>)] = &[
        (
            v2(no_check, "update t set v = 500 where id = 1;"),
            Some(FROZEN),
        ),
        (
            v2(no_fk, "insert t (id, v, pid) values (9, 1, 77);"),
            Some(FROZEN),
        ),
        (v2(no_fk, "delete from p where id = 1;"), Some(FROZEN)),
        (v2(no_fk, "insert u (id) values (9);"), None),
    ];
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mut w1 = World {
            s: &s1,
            cat: &c1,
            m: Model::new(&s1, NOW),
        };
        w1.both(e, &mut ex1, "r", &[("putp", vec![u(1)])], &[])
            .unwrap();
        let row = vec![u(1), u(5), u(1)];
        w1.both(e, &mut ex1, "r", &[("put", row)], &[]).unwrap();
        for (src, why) in cases {
            let s2 = schema(src);
            let p2 = plans(&s2);
            let c = stored(e, &s1);
            let n2 = Prepared::next(&c, &s1, &s2, &budget()).unwrap();
            assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
            let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
            while work(e, &b) == Work::Build {
                run(e, &b.build_step(BUILD_SLICE), &[]);
            }
            let o = run(e, &b.program_step("admin"), &[]);
            match why {
                Some(m) => {
                    assert_eq!(o, Outcome::Rejected(Error::Invalid(m)), "{src}");
                    check_state(e, &w1.m, &c1);
                }
                None => {
                    assert!(matches!(o, Outcome::Committed(_)), "{src}: {o:?}");
                    let st = s1.statement("putu").unwrap();
                    w1.m.transaction(&[(st, vec![u(9)])], "r").unwrap();
                    check_state(e, &w1.m, &c1);
                }
            }
            let cancel = Cancel {
                digest: *n2.catalog().digest(),
                active: &c,
            };
            assert!(matches!(
                run(e, &cancel, &cancel.request()),
                Outcome::Committed(_)
            ));
        }
    });
}

/// A write's unique key or check violated mid-transaction and holding
/// at its end does not fail the migration: two rows swapping a unique
/// key in one transaction, a row's value false for a check and then
/// true; the index ends as the reference's. A duplicate the
/// transaction leaves fails it, naming its row.
#[test]
fn verdicts_judge_the_state_a_transaction_leaves() {
    let src2 = v2(
        "index by_w (w), unique index by_k (k), check (v < 100),",
        "",
    );
    let (s1, s2) = (schema(B1), schema(&src2));
    let (p1, p2) = (plans(&s1), plans(&s2));
    let seed10 = |w: &mut World<'_>, e: &mut Eng<'_>, ex: &mut Executor<'_>| {
        let calls: Vec<(&str, Vec<MArg>)> = (0..10u64)
            .map(|i| ("put", vec![u(i), u(i), u(i), null(), null()]))
            .collect();
        w.both(e, ex, "r", &calls, &[]).unwrap();
    };
    for duplicate in [false, true] {
        with_store(|_, e| {
            let c1 = bootstrap(e, &s1);
            let mut ex1 = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
            let mut w1 = World {
                s: &s1,
                cat: &c1,
                m: Model::new(&s1, NOW),
            };
            seed10(&mut w1, e, &mut ex1);
            let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
            assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
            let mut b = Builder::new(&s2, &p2, &n2, &key(), &budget()).unwrap();
            while settle(e, &mut b) == Work::Build {
                run(e, &b.build_step(4), &[]);
            }
            if duplicate {
                let dup = [("setk", vec![u(5), u(6)]), ("setv", vec![u(5), u(7)])];
                w1.both_with(e, &mut ex1, "r", &dup, &[], Some(&mut b))
                    .unwrap();
                let Work::Failed(v) = work(e, &b) else {
                    panic!("not failed")
                };
                let by_k = index_named(&s2, "by_k") as u32;
                let row = pk_of(&w1.m, 5);
                assert_eq!(
                    (v.kind, v.item, v.key()),
                    (ViolationKind::Unique, by_k, row.as_slice())
                );
                return;
            }
            let swap = [("setk", vec![u(2), u(1)]), ("setk", vec![u(1), u(2)])];
            w1.both_with(e, &mut ex1, "r", &swap, &[], Some(&mut b))
                .unwrap();
            let flip = [("setv", vec![u(4), u(500)]), ("setv", vec![u(4), u(5)])];
            w1.both_with(e, &mut ex1, "r", &flip, &[], Some(&mut b))
                .unwrap();
            // A key taken then left: the entry under it stays row 0's.
            let left = [("setk", vec![u(3), u(0)]), ("setk", vec![u(3), u(30)])];
            w1.both_with(e, &mut ex1, "r", &left, &[], Some(&mut b))
                .unwrap();
            assert_eq!(work(e, &b), Work::Ready);
            assert!(matches!(
                activate(e, &act(&n2, &s2), [9; 16]),
                Outcome::Committed(_)
            ));
            let c2 = stored(e, &s2);
            let (tm, im, cm) = maps(&c1, &s1, &s2);
            let m2 = w1.m.carry(&s2, c2.formats(), c2.since(), &tm, &im, &cm);
            check_state(e, &m2, &c2);
        });
    }
}

/// What damages the pending record or a pass row.
type Damager = fn(&mut Tx<'_>) -> Result<(), Stop>;

/// A program running one.
struct Damage(Damager);

impl Program for Damage {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        (self.0)(tx)
    }
}

fn first_tree_at(tx: &mut Tx<'_>, first: u32) -> Result<(), Stop> {
    let mut r = crate::catalog::Record::get(tx)?;
    r.first_tree = first;
    r.store(tx)
}

/// A cancel refuses a record whose trees reach below the first user
/// tree, into the active schema's or past the head's, and a pass row of
/// another key's shape, dropping nothing; repaired, it cancels.
#[test]
fn a_cancel_refuses_a_damaged_record() {
    let src2 = v2("index by_w (w), index by_v (v),", "");
    let (s1, s2) = (schema(B1), schema(&src2));
    with_store(|_, e| {
        let c1 = bootstrap(e, &s1);
        let n2 = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
        assert!(matches!(begin(e, &n2, &s2), Outcome::Committed(_)));
        let first = n2.build().unwrap().first_tree;
        // The active schema's trees end at 18: two tables and by_w.
        assert_eq!(c1.trees().map(|(t, _)| t).max(), Some(18));
        assert_eq!(first, 19);
        let set = |e: &mut Eng<'_>, f: Damager| {
            assert!(matches!(run(e, &Damage(f), &[]), Outcome::Committed(_)));
        };
        let damaged: &[Damager] = &[
            |tx| first_tree_at(tx, 15),
            |tx| first_tree_at(tx, 18),
            |tx| first_tree_at(tx, 1_000),
        ];
        let cancel = Cancel {
            digest: *n2.catalog().digest(),
            active: &c1,
        };
        for f in damaged {
            set(e, *f);
            assert!(matches!(
                run(e, &cancel, &cancel.request()),
                Outcome::Rejected(Error::Invalid(_))
            ));
            assert!(c1.trees().all(|(t, _)| e.tree_info(t).unwrap().is_some()));
            assert!(e.tree_info(first).unwrap().is_some());
        }
        set(e, |tx| {
            first_tree_at(tx, 19)?;
            tx.put(Write::Entry, CATALOG, &[crate::catalog::PASS, 0], &[1])
        });
        assert_eq!(
            run(e, &cancel, &cancel.request()),
            Outcome::Rejected(Error::Invalid("a pass row's key"))
        );
        set(e, |tx| {
            tx.delete(Write::Entry, CATALOG, &[crate::catalog::PASS, 0])
        });
        assert!(matches!(
            run(e, &cancel, &cancel.request()),
            Outcome::Committed(_)
        ));
        assert!(e.tree_info(first).unwrap().is_none());
        assert!(c1.trees().all(|(t, _)| e.tree_info(t).unwrap().is_some()));
    });
}
