//! The state digest and the schema's half of verify (DESIGN.md §17):
//! a store and its restored backup digest the same at one commit; the
//! digest moves with every logical change and with no physical one;
//! each logical damage is found.

use super::migrate::{act, activate, create, db, disk, mta_v2, stored, Disk};
use super::*;
use crate::exec::{Audited, Problem};
use td_db::backup;
use td_db::digest;
use td_db::superblock::FLAG_BARRIER;
use td_db::verify::{self, Note};

pub(super) fn audit(e: &Eng<'_>, ex: &mut Executor<'_>) -> (Audited, Vec<Problem>) {
    let snap = e.snapshot().unwrap();
    let mut found = Vec::new();
    let a = ex
        .audit(&snap, &budget(), true, &|| true, &mut |p| found.push(*p))
        .unwrap();
    (a, found)
}

fn state(e: &Eng<'_>, ex: &mut Executor<'_>) -> [u8; 32] {
    ex.state_digest(&e.snapshot().unwrap(), &budget()).unwrap()
}

/// Physical findings of the store's checkpoint.
fn physical(s: &SimStorage) -> Vec<String> {
    let sb = td_db::superblock::select(&s).unwrap().superblock;
    let b = td_alloc::Budget::new(verify::budget_for(sb.block_count)).unwrap();
    let mut out = Vec::new();
    verify::store(&s, &sb, &b, &|| true, &mut |n| {
        if let Note::Finding(f) = n {
            out.push(f.to_string());
        }
        true
    })
    .unwrap();
    out
}

pub(super) fn call(e: &mut Eng<'_>, ex: &mut Executor<'_>, role: &str, name: &str, a: Vec<MArg>) {
    let st = ex.s.statement(name).unwrap();
    let (o, _) = command(e, ex, role, &[(st, &a, &[])]);
    assert!(matches!(o, Outcome::Committed(_)), "{name}: {o:?}");
}

/// Raw operations on trees, past the executor: damage.
fn raw(e: &mut Eng<'_>, ops: &[Op<'_>]) {
    let p = Ops {
        ops,
        blobs: &[],
        result: &[],
    };
    let o = e.run_group(&[Request::Txn(req(e, &p))]).unwrap();
    assert!(matches!(o.results(), [Outcome::Committed(_)]));
}

pub(super) const BODIES: [&[u8]; 3] = [
    b"Subject: lunch on friday\r\n\r\nshall we meet at noon?",
    b"Subject: the quarterly report\r\n\r\nattached, as promised",
    b"no",
];

/// td-mta's store at version 1 with accounts, mailboxes and mail (its
/// blobs and trigram documents), migrated to version 2, then written
/// in both row formats. The version 2 schema and its catalog's store.
pub(super) fn populated(d: &Disk, f: impl FnOnce(&mut Eng<'_>, &Schema<'_>, &Catalog, &SDb<'_>)) {
    let src1 = format!("{MTA}{MTA_SEED}");
    let src2 = mta_v2();
    let s1 = schema(&src1);
    let s2 = schema(&src2);
    let p1 = plans(&s1);
    let database = db(d);
    let mut e = create(&database);
    let c1 = bootstrap(&mut e, &s1);
    {
        let mut ex = Executor::new(&s1, &p1, &c1, &key(), &budget()).unwrap();
        let mt = "maintenance";
        for a in 1..=3u8 {
            call(&mut e, &mut ex, mt, "seed_account", vec![id(a), u(0)]);
        }
        for (b, name) in [(10u8, "Inbox"), (11, "Archive"), (12, "Sub")] {
            let mb = vec![id(1), id(b), t(name), null(), null()];
            call(&mut e, &mut ex, mt, "seed_mailbox", mb);
        }
        let tickets: Vec<_> = BODIES.iter().map(|b| upload(&database, b)).collect();
        let sets: Vec<Option<Vec<u32>>> = BODIES.iter().map(|b| model::trigrams(b)).collect();
        let receive_st = s1.statement("receive").unwrap();
        for (n, (tk, set)) in tickets.iter().zip(&sets).enumerate() {
            let up = [Upload {
                add: tk.add(),
                trigrams: set.as_deref(),
            }];
            let n = n as u8;
            let a = receive(1, 1 + n, BODIES[n as usize], 50, &[10 + n % 2]);
            let (o, _) = command(&mut e, &mut ex, "relay", &[(receive_st, &a, &up)]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        }
    }
    let next = Prepared::next(&c1, &s1, &s2, &budget()).unwrap();
    let a = act(&next, &s2);
    assert!(matches!(
        activate(&mut e, &a, [2; 16]),
        Outcome::Committed(_)
    ));
    let c2 = stored(&e, &s2);
    f(&mut e, &s2, &c2, &database);
}

#[test]
fn a_restored_backup_digests_the_same_state() {
    let _slot = Slot::take();
    let d = disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut ex = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        // Rows of both formats: one rewritten in the new, one new.
        call(
            e,
            &mut ex,
            "maintenance",
            "set_quota",
            vec![id(2), u(9), t("big")],
        );
        call(e, &mut ex, "maintenance", "seed_account", vec![id(4), u(4)]);
        call(e, &mut ex, "frontend", "add_label", vec![id(1), t("x")]);
        let (a, found) = audit(e, &mut ex);
        assert_eq!(found, vec![]);
        assert_eq!((a.blobs, a.problems), (3, 0));
        assert!(a.rows > 20, "{a:?}");

        let (hold, sb) = e.hold(60_000).unwrap();
        let held = ex
            .audit(&hold, &budget(), true, &|| true, &mut |_| {})
            .unwrap();
        assert_eq!(held.state, a.state);
        let receipts = digest::receipts(&hold).unwrap();
        assert_eq!(physical(&d.s), Vec::<String>::new());
        let b = td_alloc::Budget::new(1 << 20).unwrap();
        let mut p = backup::Producer::new(&d.s, &sb, &b).unwrap();
        let mut bytes = Vec::new();
        let mut buf = vec![0u8; 256 << 10];
        let n = p.fill(&mut buf).unwrap();
        bytes.extend_from_slice(&buf[..n]);
        // The writer goes on, and its changes are not the backup's.
        call(e, &mut ex, "frontend", "add_label", vec![id(1), t("y")]);
        e.checkpoint().unwrap();
        while !p.done() {
            let n = p.fill(&mut buf).unwrap();
            bytes.extend_from_slice(&buf[..n]);
        }
        assert!(hold.valid());
        drop(hold);
        assert_ne!(state(e, &mut ex), a.state);

        let r = SimStorage::new(0, 36 << 20, 3).unwrap();
        let (_, rsb) = backup::restore(&r, &bytes[..], [0x55; 16], None).unwrap();
        assert_eq!(rsb.flags & FLAG_BARRIER, FLAG_BARRIER);
        assert_eq!(physical(&r), Vec::<String>::new());
        let clock = SimClock::new(NOW);
        let rdb = Db::new(
            Cache::new(&td_alloc::Budget::new(usize::MAX).unwrap(), &r, FRAMES).unwrap(),
            &clock,
            &DbConfig::default(),
        )
        .unwrap();
        let (re, _) = Engine::open(&rdb).unwrap();
        assert_eq!(re.commit_seq(), sb.commit_seq);
        let rc = stored(&re, s2);
        let mut rex = Executor::new(s2, &p2, &rc, &key(), &budget()).unwrap();
        let (ra, rfound) = audit(&re, &mut rex);
        assert_eq!(rfound, vec![]);
        assert_eq!(ra, a);
        assert_eq!(digest::receipts(&re.snapshot().unwrap()).unwrap(), receipts);
    });
}

#[test]
fn the_digest_follows_logical_changes_only() {
    let _slot = Slot::take();
    let d = disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut ex = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        let before = state(e, &mut ex);
        // Physical only: a checkpoint, and a format-0 row rewritten in
        // format 1 with the values it read.
        e.checkpoint().unwrap();
        assert_eq!(state(e, &mut ex), before);
        let fmt = |e: &Eng<'_>| {
            let accounts = c2.tables()[s2.table("accounts").unwrap() as usize];
            dump(e, accounts)
                .values()
                .map(|v| u16::from_le_bytes([v[0], v[1]]))
                .collect::<Vec<_>>()
        };
        assert_eq!(fmt(e), [0, 0, 0]);
        call(
            e,
            &mut ex,
            "maintenance",
            "set_quota",
            vec![id(2), u(5), null()],
        );
        assert_eq!(fmt(e), [0, 1, 0]);
        assert_eq!(state(e, &mut ex), before);
        // Logical: a value, a row, a blob's references.
        call(
            e,
            &mut ex,
            "maintenance",
            "set_quota",
            vec![id(2), u(6), null()],
        );
        let quota = state(e, &mut ex);
        assert_ne!(quota, before);
        call(e, &mut ex, "frontend", "add_label", vec![id(1), t("x")]);
        let label = state(e, &mut ex);
        assert_ne!(label, quota);
        call(
            e,
            &mut ex,
            "maintenance",
            "set_quota",
            vec![id(2), u(5), null()],
        );
        assert_ne!(state(e, &mut ex), label);
    });
}

/// The same rows inserted in two orders: other pages, one digest.
#[test]
fn another_insertion_order_digests_the_same() {
    let src = super::migrate::IDS_V1;
    let s = schema(src);
    let p = plans(&s);
    let mut digests = Vec::new();
    for reverse in [false, true] {
        let _slot = Slot::take();
        let d = disk();
        let database = db(&d);
        let mut e = create(&database);
        let c = bootstrap(&mut e, &s);
        let mut ex = Executor::new(&s, &p, &c, &key(), &budget()).unwrap();
        let mut ids: Vec<u64> = (0..600).collect();
        if reverse {
            ids.reverse();
        }
        for n in ids {
            call(&mut e, &mut ex, "r", "c", vec![u(n), u(n * 7)]);
        }
        let tree = c.tables()[0];
        let root = e.snapshot().unwrap().tree_info(tree).unwrap().unwrap();
        digests.push((state(&e, &mut ex), root.pages, root.root.ptr.checksum));
    }
    assert_eq!(digests[0].0, digests[1].0);
    assert_ne!(
        (digests[0].1, digests[0].2),
        (digests[1].1, digests[1].2),
        "the same pages"
    );
}

#[test]
fn verify_finds_each_logical_damage() {
    let _slot = Slot::take();
    let d = disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut ex = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        call(e, &mut ex, "frontend", "add_label", vec![id(2), t("x")]);
        assert_eq!(audit(e, &mut ex).1, vec![]);
        let tree_of = |t: &str| c2.tables()[s2.table(t).unwrap() as usize];
        let index = s2
            .indexes()
            .iter()
            .position(|ix| s2.text(ix.name) == "by_name")
            .unwrap();
        let by_name = c2.indexes()[index];
        let entries = dump(e, by_name);
        assert_eq!(entries.len(), 1);
        let (k, _) = entries.iter().next().unwrap();
        // A missing entry.
        raw(
            e,
            &[Op::Delete {
                tree: by_name,
                key: k,
            }],
        );
        let (_, found) = audit(e, &mut ex);
        let index = index as u32;
        assert!(found.contains(&Problem::Entries {
            index,
            stored: 0,
            found: 1
        }));
        assert!(found
            .iter()
            .any(|p| matches!(p, Problem::Entry { index: i, .. } if *i == index)));
        // An extra entry beside the restored one.
        let mut extra = k.clone();
        extra.push(0);
        raw(
            e,
            &[
                Op::Put {
                    tree: by_name,
                    key: k,
                    value: &[],
                },
                Op::Put {
                    tree: by_name,
                    key: &extra,
                    value: &[],
                },
            ],
        );
        let (_, found) = audit(e, &mut ex);
        assert_eq!(
            found,
            vec![Problem::Entries {
                index,
                stored: 2,
                found: 1
            }]
        );
        raw(
            e,
            &[Op::Delete {
                tree: by_name,
                key: &extra,
            }],
        );
        assert_eq!(audit(e, &mut ex).1, vec![]);
        // An orphan: the label's account gone under it.
        let accounts = dump(e, tree_of("accounts"));
        let (ak, av) = accounts.iter().nth(1).unwrap();
        raw(
            e,
            &[Op::Delete {
                tree: tree_of("accounts"),
                key: ak,
            }],
        );
        let (_, found) = audit(e, &mut ex);
        assert!(
            found.iter().any(|p| matches!(p, Problem::Orphan { .. })),
            "{found:?}"
        );
        raw(
            e,
            &[Op::Put {
                tree: tree_of("accounts"),
                key: ak,
                value: av,
            }],
        );
        assert_eq!(audit(e, &mut ex).1, vec![]);
        // A reference count: a blobs row gone, its blob's count kept.
        let blobs = dump(e, tree_of("blobs"));
        let (bk, _) = blobs.iter().next().unwrap();
        raw(
            e,
            &[Op::Delete {
                tree: tree_of("blobs"),
                key: bk,
            }],
        );
        let (_, found) = audit(e, &mut ex);
        assert!(
            found
                .iter()
                .any(|p| matches!(p, Problem::Refs { stored, found, .. } if *stored == found + 1)),
            "{found:?}"
        );
    });
}

#[test]
fn a_row_that_does_not_decode_fails_the_state_digest() {
    let _slot = Slot::take();
    let d = disk();
    populated(&d, |e, s2, c2, _| {
        let p2 = plans(s2);
        let mut ex = Executor::new(s2, &p2, c2, &key(), &budget()).unwrap();
        state(e, &mut ex);
        let tree = c2.tables()[s2.table("accounts").unwrap() as usize];
        let accounts = dump(e, tree);
        let (k, _) = accounts.iter().next().unwrap();
        raw(
            e,
            &[Op::Put {
                tree,
                key: k,
                value: &[0xFF; 3],
            }],
        );
        // Not a digest of the rows that are left.
        assert_eq!(
            ex.state_digest(&e.snapshot().unwrap(), &budget()),
            Err(crate::exec::UNDECODABLE)
        );
        let (_, found) = audit(e, &mut ex);
        assert!(found.iter().any(|p| matches!(p, Problem::Row { .. })));
    });
}
