//! The simulation soak's gate (DESIGN.md §19, "Soak"): fixed seeds,
//! a few fresh ones per run, and the model and workload the engine's
//! own tests share.

use super::*;
use crate::db::DbConfig;
use std::time::{SystemTime, UNIX_EPOCH};

fn budget() -> Budget {
    Budget::with_reservation_limit(RUN_BUDGET, usize::MAX).unwrap()
}

#[test]
fn a_fragmented_upload_fits_exactly_64_runs() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let b = budget();
    let mut sim = Sim::new(&Config { seed: 1, steps: 1 }, &b).unwrap();
    let config = DbConfig {
        max_blocks: (64 << 20) / BLOCK64,
        grow_step: crate::growth_tests::SLICE,
        grow_below: 0,
        ..DbConfig::default()
    };
    let d = Db::new(Cache::small(&s, 256).unwrap(), &clock, &config).unwrap();
    let mut options = crate::growth_tests::opts();
    options.size = 16 << 20;
    let mut engine = Engine::create(&d, &options).unwrap();
    assert!(sim.upload_noted(&d, 65 * BLOCK64, &Error::Space).is_err());
    // Leave only isolated blocks and plenty of room for linking.
    let held = {
        let mut free = d.free_set().unwrap();
        let (first, count) = free.reserve_high(u32::MAX, u64::MAX).unwrap();
        assert_eq!(free.available(), 0);
        for block in (first..first + u64::from(count)).step_by(2) {
            free.unreserve(block, 1).unwrap();
        }
        free.reserved()
    };
    assert!(sim.upload_noted(&d, 64 * BLOCK64, &Error::Space).is_err());
    assert!(sim.upload_noted(&d, options.size, &Error::Space).is_err());
    assert!(sim
        .upload_noted(&d, 65 * BLOCK64, &Error::Busy(BUSY_SPACE_WAIT))
        .is_err());
    for _ in 0..3 {
        assert_eq!(
            d.begin_upload(65 * BLOCK64, &[1; 32], 1000).err(),
            Some(Error::Space)
        );
        assert!(!d.need_recorded());
        assert_eq!(engine.grow_step(), Ok(Grow::Idle));
        assert!(sim.upload_noted(&d, 65 * BLOCK64, &Error::Space).is_ok());
        assert_eq!(d.free_set().unwrap().reserved(), held);
        let upload = d.begin_upload(64 * BLOCK64, &[2; 32], 1000).unwrap();
        assert_eq!(d.free_set().unwrap().reserved(), held + 64);
        drop(upload);
        assert_eq!(d.free_set().unwrap().reserved(), held);
    }
}

/// Steps a gate run takes: the binary's default, so that a failing
/// seed replays with `td-db-sim --seed N` alone.
const GATE_STEPS: u64 = DEFAULT_STEPS;

/// Run `seed`, printing it first so a failure names it twice.
fn run_seed(seed: u64, steps: u64) -> Summary {
    println!("simulate: seed {seed}, {steps} steps");
    match run(&Config { seed, steps }, &budget()) {
        Ok(s) => {
            println!("simulate: {s}");
            s
        }
        Err(f) => panic!("simulation failed: {f}"),
    }
}

fn fixed(seeds: &[u64]) -> Summary {
    let mut total = Summary::default();
    for &seed in seeds {
        let s = run_seed(seed, GATE_STEPS);
        total.commits += s.commits;
        total.crashes += s.crashes;
        total.recovery_cuts += s.recovery_cuts;
        total.flaky_opens += s.flaky_opens;
        total.power_cuts += s.power_cuts;
        total.sync_faults += s.sync_faults;
        total.write_faults += s.write_faults;
        total.tolerated_damage += s.tolerated_damage;
        total.blob_adds += s.blob_adds;
        total.splits += s.splits;
        total.merges += s.merges;
        total.snapshots_expired += s.snapshots_expired;
        total.read_refusals += s.read_refusals;
        total.online_growths += s.online_growths;
        total.admin_growths += s.admin_growths;
        total.slices += s.slices;
        total.slice_refusals += s.slice_refusals;
        total.tail_waits += s.tail_waits;
        total.holds += s.holds;
        total.ring_wrapped |= s.ring_wrapped;
        total.damaged |= s.damaged;
    }
    total
}

/// Each fixed set meets crashes with their recovery cut, failed syncs
/// and writes, tolerated damage, a ring come round, splits and merges,
/// blobs, online growth, and damage past tolerance.
fn covers(t: &Summary) {
    assert!(t.damaged, "{t:?}");
    assert!(
        t.flaky_opens > 0 && t.read_refusals > 0 && t.snapshots_expired > 0,
        "{t:?}"
    );
    assert!(t.crashes > 10 && t.recovery_cuts > 0, "{t:?}");
    assert!(
        t.power_cuts > 0 && t.sync_faults > 0 && t.write_faults > 0,
        "{t:?}"
    );
    assert!(t.tolerated_damage > 0 && t.ring_wrapped, "{t:?}");
    assert!(t.splits > 0 && t.merges > 0 && t.blob_adds > 0, "{t:?}");
    // Online growth by a trigger and by the admin's target, its slices
    // refused for space, a tail's wait, and holds beside it.
    assert!(t.online_growths > 0 && t.admin_growths > 0, "{t:?}");
    assert!(t.slices > 0 && t.slice_refusals > 0, "{t:?}");
    assert!(t.tail_waits > 0 && t.holds > 0, "{t:?}");
}

/// Fixed seeds, in three tests that run beside each other.
const FIXED: &[&[u64]] = &[
    &[1, 2, 3, 4, 5, 21],
    &[7, 8, 9, 10, 11, 12],
    &[13, 14, 15, 16, 17, 18],
];

#[test]
fn fixed_seeds_first() {
    let before = crate::btree::overflow_discards();
    let t = fixed(FIXED.first().copied().unwrap_or_default());
    covers(&t);
    // A group discarded after it installed overflow pages.
    assert!(crate::btree::overflow_discards() > before, "{t:?}");
}

#[test]
fn fixed_seeds_second() {
    let before = crate::btree::overflow_discards();
    let t = fixed(FIXED.get(1).copied().unwrap_or_default());
    covers(&t);
    // A group discarded after it installed overflow pages.
    assert!(crate::btree::overflow_discards() > before, "{t:?}");
}

#[test]
fn fixed_seeds_third() {
    let before = crate::btree::overflow_discards();
    let t = fixed(FIXED.get(2).copied().unwrap_or_default());
    covers(&t);
    // A group discarded after it installed overflow pages.
    assert!(crate::btree::overflow_discards() > before, "{t:?}");
}

/// Fresh seeds each gate run, from the clock. A failure prints the
/// seed and the `td-db-sim` command that replays it.
#[test]
fn fresh_seeds() {
    const FRESH: u64 = 4;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let from = Rng::new(t).next_u64();
    for i in 0..FRESH {
        run_seed(from.wrapping_add(i), GATE_STEPS);
    }
}

#[test]
fn a_seed_replays_exactly() {
    let a = run(
        &Config {
            seed: 31,
            steps: 120,
        },
        &budget(),
    )
    .unwrap();
    let b = run(
        &Config {
            seed: 31,
            steps: 120,
        },
        &budget(),
    )
    .unwrap();
    assert_eq!(a, b);
    let c = run(
        &Config {
            seed: 32,
            steps: 120,
        },
        &budget(),
    )
    .unwrap();
    assert_ne!(a, Summary { seed: 32, ..c });
}

#[test]
fn a_failure_names_its_replay() {
    let f = Failure {
        seed: 42,
        steps: 99,
        step: 7,
        oracle: Oracle::Durability,
        what: "an acknowledged commit was lost",
        error: None,
        numbers: Some((3, 5)),
    };
    assert_eq!(
        f.to_string(),
        "seed 42 step 7: durability oracle: an acknowledged commit was lost \
         (got 3, want 5); replay: td-db-sim --seed 42 --steps 99"
    );
    let f = Failure {
        steps: DEFAULT_STEPS,
        error: Some(Error::Space),
        numbers: None,
        ..f
    };
    assert!(f
        .to_string()
        .ends_with("lost: no space in the store; replay: td-db-sim --seed 42"));
}

/// Past tolerance, a failure of an oracle on what the store answered
/// is the damage oracle's, however it is reached; the engine's and the
/// harness's keep their own.
#[test]
fn past_tolerance_an_answer_breaks_the_damage_oracle() {
    let b = budget();
    let mut sim = Sim::new(&Config { seed: 1, steps: 1 }, &b).unwrap();
    let label = |sim: &Sim<'_>, o| match sim.fail_numbers(o, "x", 1, 0) {
        End::Fail(f) => f.oracle,
        End::Refused => panic!("refused"),
    };
    let answers = [
        Oracle::Model,
        Oracle::Query,
        Oracle::Durability,
        Oracle::Receipts,
        Oracle::Structure,
    ];
    for o in answers.into_iter().chain([Oracle::Engine, Oracle::Harness]) {
        assert_eq!(label(&sim, o), o);
    }
    sim.damaged = true;
    for o in answers {
        assert_eq!(label(&sim, o), Oracle::Damage, "{o:?}");
    }
    for o in [Oracle::Engine, Oracle::Harness] {
        assert_eq!(label(&sim, o), o);
    }
}

/// The model applies operations as the engine does, keeps its
/// order-free digest current, and refuses what no commit could hold.
/// Commit `groups` generated groups, checkpointing when the engine
/// asks and every `every` groups; with `every` `None`, never.
fn commit_groups(
    e: &mut SimEngine<'_>,
    model: &mut Model,
    rng: &mut Rng,
    groups: u32,
    every: Option<u32>,
) {
    let b = budget();
    let mut w = Workload::new(Shape::SMALL, &b).unwrap();
    let mut batch = Batch::new(&b).unwrap();
    for g in 0..groups {
        w.group(rng, model, &mut batch).unwrap();
        for txn in 0..batch.txns() {
            let ops: Vec<Op<'_>> = batch
                .ops(txn)
                .filter_map(|(_, op)| match op {
                    SimOp::Tree(op) => Some(op),
                    _ => None,
                })
                .collect();
            let program = Ops {
                ops: &ops,
                ..Ops::EMPTY
            };
            let req = Request::Txn(TxnRequest {
                role: ROLE,
                op_id: receipt::NO_OP_ID,
                epoch: e.superblock().store_epoch,
                expires_ms: 3_600_000,
                schema_version: 0,
                statements: &[],
                request: &[],
                deadline_ns: u64::MAX,
                program: &program,
            });
            if every.is_some() && e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
            let o = e.run_group(&[req]).unwrap();
            assert!(matches!(o.results(), [Outcome::Committed(_)]), "{o:?}");
            batch.apply(txn, model).unwrap();
        }
        if every.is_some_and(|n| g % n == n - 1) {
            e.checkpoint().unwrap();
        }
    }
}

/// A store cut in recovery after its first rewrite of the live
/// superblock pair, that copy crashed to garbage: the storage, the
/// model, the last commit acknowledged and the pair's slots.
fn cut_in_the_pair_rewrite() -> (SimStorage, Model, u64, [u32; 2]) {
    let b = budget();
    let s = SimStorage::new(0, 32 << 20, 5).unwrap();
    let clock = SimClock::new(1);
    let opts = CreateOptions {
        size: 32 << 20,
        log_bytes: 1 << 20,
        store_id: [1; 16],
        store_epoch: [2; 16],
        now_ms: 1,
    };
    let mut model = Model::new(&b).unwrap();
    let mut rng = Rng::new(17);
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    let mut e = Engine::create(&db, &opts).unwrap();
    // Checkpoint N - 1, commit, checkpoint N, and commit without
    // another until the ring has come round over the log N - 1 needs
    // (blocks N freed are written again on the way).
    commit_groups(&mut e, &mut model, &mut rng, 50, Some(25));
    e.checkpoint().unwrap();
    let before = *e.superblock();
    commit_groups(&mut e, &mut model, &mut rng, 30, None);
    e.checkpoint().unwrap();
    let last = *e.superblock();
    let ring = e.log_capacity();
    while e.log_end().lsn - before.log_lsn <= ring + (64 << 10) {
        commit_groups(&mut e, &mut model, &mut rng, 1, None);
    }
    assert_eq!(
        e.superblock().sequence,
        last.sequence,
        "no checkpoint since N"
    );
    let acked = e.commit_seq();
    let slots = pair_slots(last.sequence);
    drop(e);
    drop(db);
    // Recovery's first write is the pair's first copy; the power goes
    // before its sync.
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    s.power_off_after(1).unwrap();
    assert!(Engine::open(&db).is_err());
    drop(db);
    let mut torn = Vec::new();
    s.each_unsynced(|u| torn.push(u.unit)).unwrap();
    let first = slots.first().copied().unwrap_or(0);
    let unit = crate::sim::UNIT as u64;
    let copy =
        u64::from(first) * BLOCK64 / unit..(u64::from(first) * BLOCK64 + SECTOR as u64) / unit;
    assert!(
        !torn.is_empty() && torn.iter().all(|u| copy.contains(u)),
        "{torn:?}"
    );
    s.crash_with(|_| Fate::Garbage).unwrap();
    (s, model, acked, slots)
}

/// The two faults `may_flake` keeps apart: a cut open, then a flaky
/// one. The cut alone is tolerated, the pair's twin serving; with the
/// twin's read failing too no copy of the pair is seen, and the store
/// opens at an older checkpoint whose log is gone, or refuses. The
/// driver must never draw them together.
#[test]
fn a_cut_open_then_an_unread_twin_is_two_faults() {
    let b = budget();
    let clock = SimClock::new(1);
    let snap_of = |e: &SimEngine<'_>| Model::of(&e.snapshot().unwrap(), &b).unwrap();

    let (s, model, acked, _) = cut_in_the_pair_rewrite();
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    let (e, _) = Engine::open(&db).unwrap();
    assert_eq!(e.commit_seq(), acked);
    assert_eq!(snap_of(&e), model);
    drop(e);
    drop(db);

    let (s, model, acked, [_, twin]) = cut_in_the_pair_rewrite();
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    s.fail_read_after(u64::from(twin)).unwrap();
    match Engine::open(&db) {
        Ok((e, _)) => assert!(e.commit_seq() < acked || snap_of(&e) != model),
        Err(err) => assert!(matches!(err, Error::Corrupt(_)), "{err:?}"),
    }
    assert_eq!(s.stats().unwrap().scheduled_read_failures, 1);

    assert!(!may_flake(false, 1, 0, false));
    assert!(may_flake(false, 0, 0, false));
    assert!(!may_flake(true, 0, 0, false) && !may_flake(false, 0, 0, true));
    assert!(!may_flake(false, 0, FLAKY_OPENS, false));
}

/// A tracked model's kept digest is the one computed from its trees
/// after `remove_tree`, and after an apply its budget refused.
#[test]
fn a_tracked_digest_stays_the_computed_one() {
    let b = budget();
    let mut m = Model::tracked(&b).unwrap();
    for tree in [16, 17] {
        m.apply(&Op::TreeNew { tree, kind: 1 }).unwrap();
        for k in [&b"a"[..], b"b", b"c"] {
            m.apply(&Op::Put {
                tree,
                key: k,
                value: b"v",
            })
            .unwrap();
        }
    }
    m.apply(&Op::BlobRef {
        id: &[3; 32],
        delta: 2,
    })
    .unwrap();
    assert_eq!(m.set_digest(), m.computed_set_digest());
    m.remove_tree(17);
    m.remove_tree(99);
    assert_eq!(m.set_digest(), m.computed_set_digest());
    assert!(m.tree(17).is_none());

    // A budget too small for the next copy: the failed apply leaves
    // model and digest as they were, whichever copy failed.
    let small = Budget::with_reservation_limit(16 << 10, usize::MAX).unwrap();
    let mut m = Model::tracked(&small).unwrap();
    m.apply(&Op::TreeNew { tree: 16, kind: 1 }).unwrap();
    m.apply(&Op::Put {
        tree: 16,
        key: b"k",
        value: b"small",
    })
    .unwrap();
    let big = [7u8; 64 << 10];
    let mut failed = 0;
    for key in [&b"k"[..], b"new"] {
        let before = (m.set_digest(), m.digest());
        let r = m.apply(&Op::Put {
            tree: 16,
            key,
            value: &big,
        });
        assert_eq!(r, Err(Error::Alloc), "{key:?}");
        failed += 1;
        assert_eq!((m.set_digest(), m.digest()), before);
        assert_eq!(m.set_digest(), m.computed_set_digest());
    }
    assert_eq!(failed, 2);
    assert_eq!(m.tree(16).unwrap().get(b"k"), Some(&b"small"[..]));
}

#[test]
fn the_model_applies_as_the_engine_commits() {
    let b = budget();
    let mut m = Model::new(&b).unwrap();
    let empty = (m.digest(), m.set_digest());
    let put = |tree, key: &'static [u8], value: &'static [u8]| Op::Put { tree, key, value };
    assert_eq!(m.apply(&put(16, b"a", b"1")), Err(UNKNOWN_TREE));
    m.apply(&Op::TreeNew { tree: 16, kind: 3 }).unwrap();
    assert!(m.apply(&Op::TreeNew { tree: 16, kind: 3 }).is_err());
    m.apply(&put(16, b"b", b"2")).unwrap();
    m.apply(&put(16, b"a", b"1")).unwrap();
    let one = (m.digest(), m.set_digest());
    m.apply(&put(16, b"a", b"9")).unwrap();
    assert_eq!(m.tree(16).unwrap().get(b"a"), Some(&b"9"[..]));
    m.apply(&put(16, b"a", b"1")).unwrap();
    assert_eq!((m.digest(), m.set_digest()), one);
    let t = m.tree(16).unwrap();
    assert_eq!(t.kind(), 3);
    assert_eq!(
        t.rows().collect::<Vec<_>>(),
        vec![(&b"a"[..], &b"1"[..]), (&b"b"[..], &b"2"[..])]
    );
    assert_eq!(
        (
            t.lower_bound(b"a"),
            t.lower_bound(b"aa"),
            t.lower_bound(b"c")
        ),
        (0, 1, 2)
    );
    m.apply(&Op::Delete {
        tree: 16,
        key: b"zz",
    })
    .unwrap();
    m.apply(&Op::Delete {
        tree: 16,
        key: b"b",
    })
    .unwrap();
    let copy = m.try_copy().unwrap();
    assert_eq!(copy, m);
    assert_eq!(copy.set_digest(), m.set_digest());
    let id = [5u8; 32];
    assert!(m.apply(&Op::BlobRef { id: &id, delta: -1 }).is_err());
    m.apply(&Op::BlobRef { id: &id, delta: 1 }).unwrap();
    m.apply(&Op::BlobRef { id: &id, delta: 1 }).unwrap();
    assert_eq!(m.blob_refs(&id), 2);
    assert_ne!(copy, m);
    m.apply(&Op::BlobRef { id: &id, delta: -1 }).unwrap();
    m.apply(&Op::BlobRef { id: &id, delta: -1 }).unwrap();
    assert_eq!(m.blobs().len(), 0);
    assert_eq!(copy, m);
    m.apply(&Op::TreeDrop { tree: 16 }).unwrap();
    assert!(m.apply(&Op::TreeDrop { tree: 16 }).is_err());
    assert_eq!((m.digest(), m.set_digest()), empty);
}

/// A snapshot's digests are the model's: both of an engine that
/// committed what the model applied, through a reopen.
#[test]
fn a_snapshot_digests_as_its_model() {
    let b = budget();
    let s = SimStorage::new(0, 8 << 20, 3).unwrap();
    let clock = SimClock::new(1);
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    let opts = CreateOptions {
        size: 8 << 20,
        log_bytes: 1 << 20,
        store_id: [1; 16],
        store_epoch: [2; 16],
        now_ms: 1,
    };
    let mut e = Engine::create(&db, &opts).unwrap();
    // Tracked: its kept order-free digest is checked against the one
    // an untracked copy of the snapshot computes when asked.
    let mut model = Model::tracked(&b).unwrap();
    let mut w = Workload::new(Shape::SMALL, &b).unwrap();
    let mut batch = Batch::new(&b).unwrap();
    let mut rng = Rng::new(9);
    for _ in 0..40 {
        w.group(&mut rng, &model, &mut batch).unwrap();
        for txn in 0..batch.txns() {
            let ops: Vec<Op<'_>> = batch
                .ops(txn)
                .filter_map(|(_, op)| match op {
                    SimOp::Tree(op) => Some(op),
                    _ => None,
                })
                .collect();
            let program = Ops {
                ops: &ops,
                ..Ops::EMPTY
            };
            let req = Request::Txn(TxnRequest {
                role: ROLE,
                op_id: receipt::NO_OP_ID,
                epoch: e.superblock().store_epoch,
                expires_ms: 3_600_000,
                schema_version: 0,
                statements: &[],
                request: &[],
                deadline_ns: u64::MAX,
                program: &program,
            });
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
            let o = e.run_group(&[req]).unwrap();
            assert!(matches!(o.results(), [Outcome::Committed(_)]), "{o:?}");
            batch.apply(txn, &mut model).unwrap();
        }
    }
    let check = |e: &SimEngine<'_>| {
        let snap = e.snapshot().unwrap();
        let d = digests(&snap, &b).unwrap();
        assert_eq!(d.ordered, model.digest());
        assert_eq!(d.set, model.set_digest());
        let of = Model::of(&snap, &b).unwrap();
        assert_eq!(of, model);
        assert_eq!(of.set_digest(), model.set_digest());
    };
    check(&e);
    assert!(model.trees().len() > 1);
    drop(e);
    let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &DbConfig::default()).unwrap();
    let (e, _) = Engine::open(&db).unwrap();
    check(&e);
}

/// Generated groups apply to the model whatever the shape, keys and
/// values within the engine's bounds; blob removals only of blobs
/// held.
#[test]
fn generated_groups_are_valid() {
    let b = budget();
    let mut overflows = 0;
    for seed in 0..40 {
        let mut rng = Rng::new(seed);
        let shape = Shape::draw(&mut rng, 8 << 20);
        let mut w = Workload::new(shape, &b).unwrap();
        let mut batch = Batch::new(&b).unwrap();
        let mut model = Model::new(&b).unwrap();
        for _ in 0..60 {
            w.group(&mut rng, &model, &mut batch).unwrap();
            assert!(batch.txns() >= 1 && batch.txns() as u64 <= shape.txns_max);
            for txn in 0..batch.txns() {
                let mut overflow = 0;
                for (_, op) in batch.ops(txn) {
                    if let SimOp::Tree(Op::Put { key, value, .. }) = op {
                        assert!(key.len() <= KEY_MAX && value.len() <= VALUE_MAX);
                        if key.len() + value.len() > INLINE_MAX {
                            overflow += 1;
                            overflows += 1;
                        }
                    }
                    if let SimOp::BlobAdd(spec) = op {
                        assert_eq!(BlobSpec::new(spec.len, spec.seed), spec);
                        assert_eq!(w.spec(&spec.id), Some(spec));
                    }
                }
                // One a transaction, within the smallest log's ring.
                assert!(overflow <= 1);
                batch.apply(txn, &mut model).unwrap();
            }
        }
    }
    // The workloads reach values in overflow pages.
    assert!(overflows > 0);
}

#[test]
fn blob_bytes_are_a_function_of_their_spec() {
    let spec = BlobSpec::new(70_000, 4);
    let mut whole = vec![0u8; 70_000];
    spec.fill(0, &mut whole);
    assert_eq!(crate::checksum::sha256(&whole), spec.id);
    assert!(spec.matches(12_345, &whole[12_345..40_000]));
    whole[20_000] ^= 1;
    assert!(!spec.matches(12_345, &whole[12_345..40_000]));
    assert_ne!(BlobSpec::new(70_000, 5).id, spec.id);
    assert_eq!(BlobSpec::new(0, 5).id, crate::checksum::sha256(&[]));
}

#[test]
fn keys_are_distinct_and_bounded() {
    let mut seen = std::collections::BTreeSet::new();
    let shape = Shape {
        key_pad: 40,
        alphabet: 2,
        ..Shape::SMALL
    };
    let mut k = [0u8; KEY_BUF];
    for i in 0..5_000 {
        let n = shape.key(i, &mut k);
        assert!(n <= KEY_MAX && n > 1);
        seen.insert(k[..n].to_vec());
    }
    assert_eq!(seen.len(), 5_000);
}
