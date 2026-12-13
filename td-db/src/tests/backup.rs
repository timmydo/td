//! Verify, holds and the backup stream over simulated stores
//! (DESIGN.md §17).

use crate::backup::{self, StreamError, FRAME_MAX, HEAD, LINK};
use crate::blob::{BlobChange, Ticket};
use crate::cache::Cache;
use crate::checksum::sha256;
use crate::db::{Db, DbConfig, Snapshot};
use crate::digest;
use crate::engine::{Engine, Outcome, Request, TxnRequest, BLOBS, DIRECTORY};
use crate::freeset::Layout;
use crate::io::{Clock, Storage};
use crate::layout::{read_block, Block, Header, Kind, BLOCK, BLOCK64};
use crate::log::Op;
use crate::sim::{SimClock, SimStorage};
use crate::store::CreateOptions;
use crate::superblock::{self, Superblock, FLAG_BARRIER};
use crate::txn::Ops;
use crate::verify::{self, Finding, Note, Report};
use std::collections::BTreeMap;
use td_alloc::Budget;
use td_primitives::sha::{Digest, Sha256};

type SimDb<'a> = Db<&'a SimStorage, &'a SimClock>;
type Sim<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;
type Snap<'a> = Snapshot<'a, &'a SimStorage, &'a SimClock>;
type Dump = BTreeMap<u32, Vec<(Vec<u8>, Vec<u8>)>>;

const SIZE: u64 = 16 << 20;
const TREE: u32 = 16;

fn new_db<'a>(s: &'a SimStorage, clock: &'a SimClock) -> SimDb<'a> {
    Db::new(Cache::small(s, 256).unwrap(), clock, &DbConfig::default()).unwrap()
}

fn opts() -> CreateOptions {
    CreateOptions {
        size: SIZE,
        log_bytes: 2 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    }
}

fn upload<'d>(db: &'d SimDb<'d>, data: &[u8]) -> Ticket<'d, &'d SimStorage, &'d SimClock> {
    let mut u = db
        .begin_upload(data.len() as u64, &sha256(data), 60_000)
        .unwrap();
    for frame in data.chunks(crate::blob::MAX_FRAME) {
        u.write(frame).unwrap();
    }
    u.end().unwrap()
}

/// Commit `ops` and `blobs` as one transaction with a receipt under
/// `op`, or none when `op` is zero.
fn commit(e: &mut Sim<'_>, ops: &[Op<'_>], blobs: &[BlobChange], op: u8) {
    let mut op_id = [0u8; 16];
    op_id[0] = op;
    let program = Ops {
        ops,
        blobs,
        result: &[],
    };
    let r = TxnRequest {
        role: 1,
        op_id,
        epoch: e.superblock().store_epoch,
        expires_ms: u64::try_from(e.db().clock().wall_ms()).unwrap() + 3_600_000,
        schema_version: 0,
        statements: &[],
        request: &[op],
        deadline_ns: u64::MAX,
        program: &program,
    };
    let o = e.run_group(&[Request::Txn(r)]).unwrap();
    assert!(
        matches!(o.results(), [Outcome::Committed(_)]),
        "{:?}",
        o.results()
    );
}

fn put(e: &mut Sim<'_>, from: u32, to: u32, tag: u8) {
    let rows: Vec<([u8; 4], Vec<u8>)> = (from..to)
        .map(|i| (i.to_be_bytes(), vec![tag; 40 + (i % 50) as usize]))
        .collect();
    for chunk in rows.chunks(200) {
        let ops: Vec<Op<'_>> = chunk
            .iter()
            .map(|(k, v)| Op::Put {
                tree: TREE,
                key: k,
                value: v,
            })
            .collect();
        commit(e, &ops, &[], 0);
    }
}

fn del(e: &mut Sim<'_>, from: u32, to: u32) {
    let keys: Vec<[u8; 4]> = (from..to).map(u32::to_be_bytes).collect();
    for chunk in keys.chunks(200) {
        let ops: Vec<Op<'_>> = chunk
            .iter()
            .map(|k| Op::Delete { tree: TREE, key: k })
            .collect();
        commit(e, &ops, &[], 0);
    }
}

fn blob_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(seed) ^ seed)
        .collect()
}

/// A store with a tree of several levels, blobs of several chunks and
/// receipts, checkpointed.
fn populate<'d>(e: &mut Sim<'d>, db: &'d SimDb<'d>) {
    commit(
        e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
        0,
    );
    put(e, 0, 3000, 1);
    for (i, len) in [(1u8, 200_000usize), (2, 70_000), (3, 5)] {
        let t = upload(db, &blob_bytes(i, len));
        commit(e, &[], &[BlobChange::Add(t.add())], 10 + i);
    }
    e.checkpoint().unwrap();
}

fn report(s: &SimStorage, sb: &Superblock) -> (Report, Vec<Finding>) {
    let budget = Budget::new(verify::budget_for(sb.block_count)).unwrap();
    let mut found = Vec::new();
    let r = verify::store(&s, sb, &budget, &|| true, &mut |n| {
        if let Note::Finding(f) = n {
            found.push(*f);
        }
        true
    })
    .unwrap();
    (r, found)
}

fn current(s: &SimStorage) -> Superblock {
    superblock::select(&s).unwrap().superblock
}

/// Every row of every tree the snapshot reaches.
fn dump(snap: &Snap<'_>) -> Dump {
    let mut out = Dump::new();
    let mut trees = vec![DIRECTORY];
    digest::each_row(snap, DIRECTORY, |k, _| {
        trees.push(u32::from_be_bytes(k.try_into().unwrap()));
        Ok(())
    })
    .unwrap();
    for t in trees {
        let mut rows = Vec::new();
        digest::each_row(snap, t, |k, v| {
            rows.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        out.insert(t, rows);
    }
    out
}

/// The whole stream of `sb`'s checkpoint, through a buffer of `buf`.
fn stream(storage: &SimStorage, sb: &Superblock, buf: usize) -> Vec<u8> {
    let budget = Budget::new(4 * BLOCK).unwrap();
    let mut p = backup::Producer::new(&storage, sb, &budget).unwrap();
    let mut out = Vec::new();
    let mut b = vec![0u8; buf];
    while !p.done() {
        let n = p.fill(&mut b).unwrap();
        out.extend_from_slice(&b[..n]);
    }
    assert_eq!(p.fill(&mut b).unwrap(), 0);
    out
}

/// The frames of a stream, whole.
fn frames(s: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < s.len() {
        let len = u32::from_le_bytes(s[at + 4..at + 8].try_into().unwrap()) as usize;
        let end = (at + HEAD + len + LINK).min(s.len());
        assert!(HEAD + len + LINK <= FRAME_MAX);
        out.push(&s[at..end]);
        at = end;
    }
    out
}

/// The address of the user tree's first leaf, and the device offset of
/// byte 70,000 of the large blob.
fn targets(e: &Sim<'_>) -> (u64, u64) {
    let snap = e.snapshot().unwrap();
    let root = snap.tree_info(TREE).unwrap().unwrap().root;
    let s = *e.store().storage();
    let mut b: Block = [0; BLOCK];
    let mut ptr = root.ptr;
    let mut level = root.height - 1;
    while level > 0 {
        read_block(s, ptr, Kind::Internal, &mut b).unwrap();
        ptr = crate::page::Node::decode(&b).unwrap().child(0).unwrap();
        level -= 1;
    }
    let id = sha256(&blob_bytes(1, 200_000));
    let head = snap
        .get(BLOBS, &crate::blob::key(&id, 0), |v| {
            crate::blob::Head::decode(v).unwrap()
        })
        .unwrap()
        .unwrap();
    (
        ptr.address,
        crate::blob::locate(head.runs(), 70_000).unwrap().0,
    )
}

#[test]
fn verify_finds_a_healthy_store_clean() {
    let (s, clock) = (SimStorage::new(0, SIZE, 1).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let sb = current(&s);
    let (r, found) = report(&s, &sb);
    assert_eq!(found, vec![]);
    assert_eq!((r.findings, r.blobs, r.receipts), (0, 3, 3));
    assert_eq!(r.blob_bytes, 270_005);
    assert!(r.rows >= 3000 && r.pages > 10, "{r:?}");
    assert_eq!(r.reached, sb.blocks_used);
}

#[test]
fn verify_finds_each_physical_damage() {
    let (s, clock) = (SimStorage::new(0, SIZE, 2).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (leaf, blob_at) = targets(&e);
    drop(e);
    let sb = current(&s);
    let mut image = vec![0u8; (sb.block_count * BLOCK64) as usize];
    s.read_at(&mut image, 0).unwrap();
    let restore = |s: &SimStorage| s.write_at(&image, 0).unwrap();

    // A corrupt page: one byte of a leaf of the user tree.
    s.write_at(&[0xEE], leaf * BLOCK64 + 100).unwrap();
    let (_, found) = report(&s, &sb);
    assert!(
        found
            .iter()
            .any(|f| matches!(f, Finding::Page { tree: TREE, address, .. } if *address == leaf)),
        "{found:?}"
    );
    // The leaf's rows go uncounted.
    assert!(found
        .iter()
        .any(|f| matches!(f, Finding::Count { tree: TREE, .. })));
    restore(&s);
    assert_eq!(report(&s, &sb).1, vec![]);

    // A free-set lie: a free block marked used, its page, the index
    // page and the root resealed, so that only reachability can tell.
    // The store is one bitmap page; the lie is its last free block.
    assert!(sb.block_count <= crate::freeset::BITS_PER_PAGE);
    let mut lie = 0;
    let new_root = crate::freeset::rewrite_page(
        &s,
        crate::freeset::Layout::REAL,
        sb.free_set_root,
        sb.block_count,
        0,
        |page| {
            let is_set = |b: u64| page[Header::LEN + (b / 8) as usize] & (1 << (b % 8)) != 0;
            lie = (0..sb.block_count).rev().find(|&b| !is_set(b)).unwrap();
            page[Header::LEN + (lie / 8) as usize] |= 1 << (lie % 8);
        },
    )
    .unwrap();
    let lying = Superblock {
        free_set_root: new_root,
        blocks_used: sb.blocks_used + 1,
        ..sb
    };
    let (_, found) = report(&s, &lying);
    assert_eq!(
        found,
        vec![Finding::Free {
            address: lie,
            live: true
        }]
    );
    restore(&s);

    // A blob chunk: a byte of the large blob's second chunk.
    let id = sha256(&blob_bytes(1, 200_000));
    s.write_at(&[0x5A], blob_at).unwrap();
    let (_, found) = report(&s, &sb);
    assert_eq!(
        found,
        vec![Finding::Blob {
            id,
            chunk: 1,
            what: "a chunk that does not hash to its manifest"
        }]
    );
    restore(&s);
    assert_eq!(report(&s, &sb).1, vec![]);
}

#[test]
fn a_hold_keeps_its_checkpoint_while_the_writer_goes_on() {
    let (s, clock) = (SimStorage::new(0, SIZE, 3).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (hold, sb) = e.hold(60_000).unwrap();
    assert_eq!((db.holds(), hold.commit_seq()), (1, sb.commit_seq));
    let before = stream(&s, &sb, 64 << 10);
    let state = dump(&hold);
    let receipts = digest::receipts(&hold).unwrap();
    // The writer rewrites everything, the free set's pages included,
    // over many checkpoints, a blob dropped and another added.
    for round in 0..6u8 {
        del(&mut e, 0, 3000);
        put(&mut e, 0, 3000, 20 + round);
        e.checkpoint().unwrap();
    }
    let t = upload(&db, &blob_bytes(9, 100_000));
    commit(&mut e, &[], &[BlobChange::Add(t.add())], 40);
    let gone = sha256(&blob_bytes(2, 70_000));
    commit(&mut e, &[], &[BlobChange::Remove(gone)], 41);
    e.checkpoint().unwrap();
    e.checkpoint().unwrap();
    assert!(hold.valid());
    // Every block the checkpoint's bitmap marks kept its bytes.
    assert_eq!(stream(&s, &sb, 64 << 10), before);
    assert_eq!(dump(&hold), state);
    assert_eq!(digest::receipts(&hold).unwrap(), receipts);
    // Past its limit the next checkpoint revokes it, and what it kept
    // is reclaimed and reused.
    clock.advance_ms(60_001);
    e.checkpoint().unwrap();
    assert!(!hold.valid());
    drop(hold);
    assert_eq!(db.holds(), 0);
    for round in 0..4u8 {
        del(&mut e, 0, 3000);
        put(&mut e, 0, 3000, 60 + round);
        e.checkpoint().unwrap();
    }
    assert_ne!(stream_lenient(&s, &sb), Some(before));
}

/// The stream of `sb`, `None` if it no longer reads.
fn stream_lenient(storage: &SimStorage, sb: &Superblock) -> Option<Vec<u8>> {
    let budget = Budget::new(4 * BLOCK).unwrap();
    let mut p = backup::Producer::new(&storage, sb, &budget).ok()?;
    let mut out = Vec::new();
    let mut b = vec![0u8; 64 << 10];
    while !p.done() {
        let n = p.fill(&mut b).ok()?;
        out.extend_from_slice(&b[..n]);
    }
    Some(out)
}

/// A restored store: its storage, sized as the source.
fn restored(bytes: &[u8], size: u64) -> Result<(SimStorage, Superblock), StreamError> {
    let s = SimStorage::new(size, size, 5).unwrap();
    let (_, sb) = backup::restore(&s, bytes, [0x42; 16], None)?;
    Ok((s, sb))
}

#[test]
fn a_backup_restores_the_held_state() {
    let (s, clock) = (SimStorage::new(0, SIZE, 4).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (hold, sb) = e.hold(60_000).unwrap();
    let state = dump(&hold);
    let receipts = digest::receipts(&hold).unwrap();
    // Produced a piece at a time while the writer goes on.
    let budget = Budget::new(4 * BLOCK).unwrap();
    let mut p = backup::Producer::new(&s, &sb, &budget).unwrap();
    let mut bytes = Vec::new();
    let mut buf = vec![0u8; 40 << 10];
    let mut round = 0u8;
    while !p.done() {
        let n = p.fill(&mut buf).unwrap();
        assert!(hold.valid());
        bytes.extend_from_slice(&buf[..n]);
        round = round.wrapping_add(1);
        put(&mut e, 0, 400, round);
        e.checkpoint().unwrap();
    }
    let (frames_n, runs, blocks) = p.counts();
    drop(hold);
    // Its frames: the chain read whole.
    let summary = backup::read(&bytes[..], &mut |_| Ok(())).unwrap();
    assert_eq!(
        (summary.frames, summary.runs, summary.blocks),
        (frames_n, runs, blocks)
    );
    assert_eq!(summary.superblock, sb);
    assert_eq!(
        blocks + sb.log_blocks + crate::layout::LOG_FIRST,
        sb.blocks_used
    );
    assert!(frames(&bytes).iter().all(|f| f.len() <= FRAME_MAX));

    let (r, rsb) = restored(&bytes, sb.block_count * BLOCK64).unwrap();
    assert_eq!(rsb.store_epoch, [0x42; 16]);
    assert_eq!(rsb.flags & FLAG_BARRIER, FLAG_BARRIER);
    assert_eq!((rsb.commit_seq, rsb.sequence), (sb.commit_seq, sb.sequence));
    assert_eq!(current(&r), rsb);
    assert_eq!(report(&r, &rsb).1, vec![]);
    let rclock = SimClock::new(1_000_000);
    let rdb = new_db(&r, &rclock);
    let (re, _) = Engine::open(&rdb).unwrap();
    assert_eq!(re.superblock().store_epoch, [0x42; 16]);
    assert_eq!(re.superblock().flags & FLAG_BARRIER, FLAG_BARRIER);
    let snap = re.snapshot().unwrap();
    assert_eq!(dump(&snap), state);
    assert_eq!(digest::receipts(&snap).unwrap(), receipts);
}

/// The user tree's rows, values in overflow pages read whole.
fn user_rows(snap: &Snap<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut c = snap
        .cursor(
            TREE,
            crate::btree::Direction::Forward,
            crate::btree::Start::Edge,
        )
        .unwrap();
    let mut value = vec![0u8; crate::page::VALUE_MAX];
    let mut rows = Vec::new();
    loop {
        let mut b = crate::btree::Budget { rows: 5, pages: 3 };
        let step = c
            .next_into(&mut b, &mut value, |k, v| {
                rows.push((k.to_vec(), v.to_vec()));
                true
            })
            .unwrap();
        if step == crate::btree::Step::Done {
            return rows;
        }
    }
}

/// Every overflow page the user tree's leaves name, in key order.
fn overflow_pages_of(e: &Sim<'_>) -> Vec<u64> {
    let root = e.snapshot().unwrap().tree_info(TREE).unwrap().unwrap().root;
    let s = *e.store().storage();
    let mut out = Vec::new();
    let mut stack = vec![(root.ptr, root.height - 1)];
    while let Some((ptr, level)) = stack.pop() {
        let mut b: Block = [0; BLOCK];
        let kind = if level == 0 {
            Kind::Leaf
        } else {
            Kind::Internal
        };
        read_block(s, ptr, kind, &mut b).unwrap();
        let n = crate::page::Node::decode(&b).unwrap();
        if level > 0 {
            // Pushed last to first, so popped first to last.
            for i in (0..n.count()).rev() {
                stack.push((n.child(i).unwrap(), level - 1));
            }
            continue;
        }
        for i in 0..n.count() {
            if let crate::page::Entry::Overflow(o) = n.entry(i).unwrap() {
                for j in 0..o.pages() {
                    out.push(o.page(j).unwrap().address);
                }
            }
        }
    }
    out
}

/// Values in overflow pages, the largest 64 KiB: verify reaches each
/// page once and counts them, finds one damaged or written over by
/// another, and a backup restores them whole.
#[test]
fn overflow_values_verify_and_restore_whole() {
    let (s, clock) = (SimStorage::new(0, SIZE, 31).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    let new = [Op::TreeNew {
        tree: TREE,
        kind: 0,
    }];
    commit(&mut e, &new, &[], 0);
    let sizes = [
        3,
        3_995,
        3_996,
        9_000,
        16_384,
        crate::page::VALUE_MAX,
        70,
        40_000,
    ];
    let rows: Vec<([u8; 4], Vec<u8>)> = (0..24u32)
        .map(|i| {
            (
                i.to_be_bytes(),
                blob_bytes(i as u8 + 1, sizes[i as usize % sizes.len()]),
            )
        })
        .collect();
    for chunk in rows.chunks(4) {
        let ops: Vec<Op<'_>> = chunk
            .iter()
            .map(|(k, v)| Op::Put {
                tree: TREE,
                key: k,
                value: v,
            })
            .collect();
        commit(&mut e, &ops, &[], 0);
    }
    e.checkpoint().unwrap();
    let want: Vec<(Vec<u8>, Vec<u8>)> = rows.iter().map(|(k, v)| (k.to_vec(), v.clone())).collect();
    assert_eq!(user_rows(&e.snapshot().unwrap()), want);
    let pages = overflow_pages_of(&e);
    let info = e.tree_info(TREE).unwrap().unwrap();
    assert_eq!(info.overflow, pages.len() as u64);
    assert!(pages.len() > 40, "{}", pages.len());
    drop(e);
    let sb = current(&s);
    let (r, found) = report(&s, &sb);
    assert_eq!(found, vec![]);
    assert_eq!(r.reached, sb.blocks_used);
    assert!(r.pages >= info.pages, "{r:?}");
    let mut image = vec![0u8; (sb.block_count * BLOCK64) as usize];
    s.read_at(&mut image, 0).unwrap();
    let restore = |s: &SimStorage| s.write_at(&image, 0).unwrap();

    // A byte of an overflow page: its page is a finding, and so are the
    // counts that leave it out.
    let victim = pages[pages.len() / 2];
    s.write_at(&[0xEE], victim * BLOCK64 + 3_000).unwrap();
    let (_, found) = report(&s, &sb);
    assert!(
        found.contains(&Finding::Page {
            tree: TREE,
            address: victim,
            what: "block checksum"
        }),
        "{found:?}"
    );
    assert!(found.iter().any(|f| matches!(
        f,
        Finding::Count {
            tree: TREE,
            what: "overflow pages",
            ..
        }
    )));
    restore(&s);
    assert_eq!(report(&s, &sb).1, vec![]);
    // Another overflow page written over it, as a misdirected write.
    let other = pages[0];
    s.write_at(
        &image[(other * BLOCK64) as usize..][..BLOCK],
        victim * BLOCK64,
    )
    .unwrap();
    let (_, found) = report(&s, &sb);
    assert!(
        found
            .iter()
            .any(|f| matches!(f, Finding::Page { tree: TREE, address, .. } if *address == victim)),
        "{found:?}"
    );
    restore(&s);

    // A backup restores every value whole.
    let bytes = stream(&s, &sb, 40 << 10);
    let (r, rsb) = restored(&bytes, sb.block_count * BLOCK64).unwrap();
    assert_eq!(report(&r, &rsb).1, vec![]);
    let rclock = SimClock::new(1_000_000);
    let rdb = new_db(&r, &rclock);
    let (re, _) = Engine::open(&rdb).unwrap();
    assert_eq!(user_rows(&re.snapshot().unwrap()), want);
}

/// A value in overflow pages where the engine keeps only inline rows,
/// here a directory leaf rebuilt with one more cell, is a finding of
/// that leaf, not a row passed over.
#[test]
fn verify_finds_an_overflow_value_in_an_engine_tree() {
    use crate::page::{self, Body, Cell, Key, Node, Seq, Shape};
    let (s, clock) = (SimStorage::new(0, SIZE, 32).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    // Two blocks taken, for the overflow page and the rebuilt leaf.
    let (at_page, at_leaf) = {
        let mut free = db.free_set().unwrap();
        (free.alloc_low().unwrap(), free.alloc_low().unwrap())
    };
    e.checkpoint().unwrap();
    drop(e);
    let sb = current(&s);
    let mut leaf: Block = [0; BLOCK];
    read_block(&s, sb.directory_root, Kind::Leaf, &mut leaf).unwrap();
    let n = Node::decode(&leaf).unwrap();
    let key = [0xff, 0xff, 0xff, 0xfe];
    let value = vec![7u8; 5_000];
    assert_eq!(page::overflow_pages(key.len(), value.len()), 1);
    let mut b: Block = [0; BLOCK];
    let rest = &value[page::overflow_head(key.len())..];
    page::build_overflow(&mut b, DIRECTORY, 1, rest).unwrap();
    page::set_address(&mut b, at_page);
    let ptr = crate::layout::seal(&mut b);
    crate::layout::write_block(&s, &b).unwrap();
    let mut desc = [0u8; page::INLINE_MAX];
    let len = page::encode_overflow(key.len(), &value, &[ptr], &mut desc).unwrap();
    let mut seq = Seq::new();
    seq.node(n, 0, n.count()).unwrap();
    seq.one(Cell {
        key: Key::new(&key),
        body: Body::Overflow(&desc[..len]),
    })
    .unwrap();
    let shape = Shape {
        kind: Kind::Leaf,
        level: 0,
        tree: DIRECTORY,
        birth_seq: 1,
    };
    page::build(&mut b, &shape, &seq, 0, n.count() + 1)
        .unwrap()
        .unwrap();
    page::set_address(&mut b, at_leaf);
    let lying = Superblock {
        directory_root: crate::layout::seal(&mut b),
        ..sb
    };
    crate::layout::write_block(&s, &b).unwrap();
    // Beside it the old leaf, unreached, is a free-set finding; no
    // block is reached twice.
    let (_, found) = report(&s, &lying);
    assert!(
        found.contains(&Finding::Page {
            tree: DIRECTORY,
            address: at_leaf,
            what: "a value in overflow pages"
        }),
        "{found:?}"
    );
    assert!(
        !found.iter().any(|f| matches!(f, Finding::Twice { .. })),
        "{found:?}"
    );
}

#[test]
fn a_damaged_stream_is_refused() {
    let (s, clock) = (SimStorage::new(0, SIZE, 6).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (_hold, sb) = e.hold(60_000).unwrap();
    let good = stream(&s, &sb, 1 << 20);
    let size = sb.block_count * BLOCK64;
    assert!(restored(&good, size).is_ok());
    let fs = frames(&good);
    assert!(fs.len() > 6);
    let join = |fs: &[&[u8]]| fs.concat();
    let refused = |bytes: &[u8]| {
        let e = backup::read(bytes, &mut |_| Ok(())).unwrap_err();
        // A refused restore leaves no store: no superblock selects.
        let r = SimStorage::new(size, size, 8).unwrap();
        assert_eq!(backup::restore(&r, bytes, [1; 16], None).unwrap_err(), e);
        assert!(superblock::select(&&r).is_err());
        e
    };
    // A flipped byte anywhere: in a block, a head, a link.
    for at in [HEAD + 3, good.len() / 2, good.len() - 1, fs[0].len() + 5] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        assert!(
            matches!(
                refused(&bad),
                StreamError::Chain(_) | StreamError::Malformed(_)
            ),
            "{at}"
        );
    }
    // A dropped frame, two swapped, one repeated.
    let mut dropped = fs.clone();
    dropped.remove(3);
    assert_eq!(refused(&join(&dropped)), StreamError::Chain(3));
    let mut swapped = fs.clone();
    swapped.swap(3, 4);
    assert_eq!(refused(&join(&swapped)), StreamError::Chain(3));
    let mut repeated = fs.clone();
    repeated.insert(4, fs[3]);
    assert_eq!(refused(&join(&repeated)), StreamError::Chain(4));
    // A truncated trailer, a missing one, bytes after it.
    assert_eq!(refused(&good[..good.len() - 7]), StreamError::Truncated);
    let last = fs.len() - 1;
    assert_eq!(refused(&join(&fs[..last])), StreamError::Truncated);
    let mut more = good.clone();
    more.push(0);
    assert_eq!(refused(&more), StreamError::Trailing);
    // A restore into empty storage extends it to the source's size.
    let empty = SimStorage::new(0, size, 8).unwrap();
    backup::restore(&empty, &good[..], [1; 16], None).unwrap();
    assert_eq!(empty.size().unwrap(), size);
    assert_eq!(report(&empty, &current(&empty)).1, vec![]);
}

/// A stream of `frames`, each a kind and a body, numbered and chained
/// afresh, as one that was edited and had its links redone would be.
fn rechain(frames: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut link = [0u8; 16];
    for (i, (kind, body)) in frames.iter().enumerate() {
        let mut head = [0u8; HEAD];
        head[0] = *kind;
        head[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
        head[8..16].copy_from_slice(&(i as u64).to_le_bytes());
        let mut h = Sha256::new();
        h.update(&link);
        h.update(&head);
        h.update(body);
        link.copy_from_slice(&h.finalize()[..16]);
        out.extend_from_slice(&head);
        out.extend_from_slice(body);
        out.extend_from_slice(&link);
    }
    out
}

/// A stream's frames as kinds and bodies, the trailer left out.
fn unchained(s: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut v: Vec<(u8, Vec<u8>)> = frames(s)
        .iter()
        .map(|f| (f[0], f[HEAD..f.len() - LINK].to_vec()))
        .collect();
    assert_eq!(v.pop().unwrap().0, backup::KIND_TRAILER);
    v
}

/// `frames` with a trailer whose counts and chain are theirs, and
/// `extra` bytes after its body.
fn with_trailer(mut fs: Vec<(u8, Vec<u8>)>, extra: usize) -> Vec<u8> {
    let chained = rechain(&fs);
    let chain = &chained[chained.len() - LINK..];
    let runs = fs.iter().filter(|f| f.0 == backup::KIND_RUN).count() as u64;
    let blocks: u64 = fs
        .iter()
        .filter(|f| f.0 == backup::KIND_RUN)
        .map(|f| ((f.1.len() - 16) / BLOCK) as u64)
        .sum();
    let mut t = Vec::new();
    t.extend_from_slice(&(fs.len() as u64).to_le_bytes());
    t.extend_from_slice(&runs.to_le_bytes());
    t.extend_from_slice(&blocks.to_le_bytes());
    t.extend_from_slice(chain);
    t.extend(std::iter::repeat_n(0u8, extra));
    fs.push((backup::KIND_TRAILER, t));
    rechain(&fs)
}

#[test]
fn a_stream_rechained_after_an_edit_is_refused() {
    let (s, clock) = (SimStorage::new(0, SIZE, 11).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (_hold, sb) = e.hold(60_000).unwrap();
    let good = stream(&s, &sb, 1 << 20);
    let size = sb.block_count * BLOCK64;
    let fs = unchained(&good);
    // Rechained whole it is the stream itself, which restores.
    assert_eq!(with_trailer(fs.clone(), 0), good);
    let refused = |bytes: &[u8], want: StreamError| {
        assert_eq!(backup::read(bytes, &mut |_| Ok(())).unwrap_err(), want);
        let r = SimStorage::new(size, size, 12).unwrap();
        assert_eq!(backup::restore(&r, bytes, [1; 16], None).unwrap_err(), want);
        assert!(superblock::select(&&r).is_err());
    };
    // A trailer with bytes past its fields.
    refused(
        &with_trailer(fs.clone(), 8),
        StreamError::Malformed("a frame of another length"),
    );
    let short = StreamError::Malformed("blocks other than the superblock's in use");
    // Every run gone, the counts and chain redone.
    let none: Vec<_> = fs.iter().take(2).cloned().collect();
    refused(&with_trailer(none, 0), short);
    // One run gone, likewise.
    let mut one = fs.clone();
    assert_eq!(one[3].0, backup::KIND_RUN);
    one.remove(3);
    refused(&with_trailer(one, 0), short);
}

#[test]
fn a_backup_of_another_store_format_is_refused_as_such() {
    let (s, clock) = (SimStorage::new(0, SIZE, 17).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (_hold, sb) = e.hold(60_000).unwrap();
    let good = stream(&s, &sb, 1 << 20);
    let size = sb.block_count * BLOCK64;
    for format in [superblock::FORMAT - 1, superblock::FORMAT + 1] {
        let mut fs = unchained(&good);
        let f = fs
            .iter_mut()
            .find(|f| f.0 == backup::KIND_SUPERBLOCK)
            .unwrap();
        f.1[24..28].copy_from_slice(&format.to_le_bytes());
        let checksum = crate::checksum::H128::of(&f.1[16..]);
        f.1[..16].copy_from_slice(&checksum.0);
        let bytes = with_trailer(fs, 0);
        let want = StreamError::Malformed("a superblock of another store format");
        assert_eq!(backup::read(&bytes[..], &mut |_| Ok(())).unwrap_err(), want);
        let r = SimStorage::new(size, size, 18).unwrap();
        assert_eq!(
            backup::restore(&r, &bytes[..], [1; 16], None).unwrap_err(),
            want
        );
        assert!(superblock::select(&&r).is_err());
    }
}

#[test]
fn a_size_under_the_source_is_refused_before_anything_is_written() {
    let (s, clock) = (SimStorage::new(0, SIZE, 13).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    populate(&mut e, &db);
    let (_hold, sb) = e.hold(60_000).unwrap();
    let good = stream(&s, &sb, 1 << 20);
    let size = sb.block_count * BLOCK64;
    let r = SimStorage::new(0, size, 14).unwrap();
    assert_eq!(
        backup::restore(&r, &good[..], [1; 16], Some(size - BLOCK64)).unwrap_err(),
        StreamError::Size {
            asked: size - BLOCK64,
            store: size
        }
    );
    assert_eq!((r.size().unwrap(), r.stats().unwrap().writes), (0, 0));
    // Review L7: a size the growth after the restore would refuse,
    // under the least growth past the store or off a block, is refused
    // as early.
    let least = crate::engine::min_grow(
        crate::freeset::Layout::REAL,
        (size + BLOCK64) / BLOCK64,
        crate::db::SLICE_BLOCKS,
    ) * BLOCK64;
    for asked in [size + BLOCK64, size + least - BLOCK64, size + least + 1] {
        assert!(
            matches!(
                backup::restore(&r, &good[..], [1; 16], Some(asked)),
                Err(StreamError::Growth { asked: a, store, .. }) if a == asked && store == size
            ),
            "{asked}"
        );
    }
    // Confirmation L-b: a size past the ceiling is refused as early.
    let most = crate::store::ceiling(crate::freeset::Layout::REAL) * BLOCK64;
    assert!(matches!(
        backup::restore(&r, &good[..], [1; 16], Some(most + BLOCK64)),
        Err(StreamError::Ceiling { asked, most: m }) if asked == most + BLOCK64 && m == most
    ));
    assert_eq!((r.size().unwrap(), r.stats().unwrap().writes), (0, 0));
    backup::restore(&r, &good[..], [1; 16], Some(size)).unwrap();
}

/// The grid's blocks and those an allocation could take.
fn space(db: &SimDb<'_>) -> (u64, u64) {
    let f = db.free_set().unwrap();
    (f.blocks() - f.grid_first(), f.available())
}

#[test]
fn a_hold_leaves_no_checkpoint_due_once_one_has_run() {
    let (s, clock) = (SimStorage::new(0, SIZE, 15).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    commit(
        &mut e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
        0,
    );
    put(&mut e, 0, 300, 1);
    e.checkpoint().unwrap();
    // Over three quarters full, a blob taking the room, yet clear of the
    // reserve's pressure.
    let (grid, avail) = space(&db);
    let target = grid / 4 - 60;
    assert!(
        target > 2 * e.space_reserve() + 40,
        "{grid} {}",
        e.space_reserve()
    );
    let t = upload(&db, &blob_bytes(5, ((avail - target) * BLOCK64) as usize));
    commit(&mut e, &[], &[BlobChange::Add(t.add())], 0);
    e.checkpoint().unwrap();
    let (_, avail) = space(&db);
    assert!(
        avail * 4 < grid && avail > 2 * e.space_reserve(),
        "{avail} of {grid}"
    );
    let (hold, _) = e.hold(600_000).unwrap();
    // One commit under the hold: its releases are pinned.
    put(&mut e, 0, 1, 2);
    e.checkpoint().unwrap();
    assert!(db.free_set().unwrap().pending_releases() > 0);
    // A checkpoint now would reclaim nothing: none is due.
    assert!(!e.needs_checkpoint());
    assert!(hold.valid());
}

#[test]
fn commits_under_a_hold_neither_checkpoint_each_nor_meet_busy() {
    let (s, clock) = (SimStorage::new(0, SIZE, 16).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    commit(
        &mut e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
        0,
    );
    put(&mut e, 0, 2000, 1);
    e.checkpoint().unwrap();
    let (hold, _) = e.hold(600_000).unwrap();
    let (mut checkpoints, mut revoked) = (0u64, None);
    let commits = 2000u32;
    for i in 0..commits {
        // `commit` asserts each commits: a `Busy` fails the test.
        let from = (i * 37) % 1950;
        put(&mut e, from, from + 50, (i % 200) as u8 + 2);
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
            if revoked.is_none() {
                checkpoints += 1;
            }
        }
        // Maintenance is never starved of its turn.
        e.maintain(&[]).unwrap();
        if revoked.is_none() && !hold.valid() {
            assert!(hold.revoked_for_space());
            revoked = Some(i);
        }
    }
    assert!(revoked.is_some(), "space pressure never revoked the hold");
    let at = revoked.unwrap();
    // While it held, checkpoints came for the cache, not each commit.
    assert!(checkpoints * 4 < u64::from(at), "{checkpoints} in {at}");
    // Past the revocation what it kept was reclaimed.
    drop(hold);
    e.checkpoint().unwrap();
    let (grid, avail) = space(&db);
    assert!(avail * 2 > grid, "{avail} of {grid}");
}

#[test]
fn a_stop_inside_the_blobs_walk_ends_verify_within_a_chunk() {
    let (s, clock) = (SimStorage::new(0, SIZE, 17).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    let t = upload(&db, &blob_bytes(7, 4 << 20));
    commit(&mut e, &[], &[BlobChange::Add(t.add())], 0);
    e.checkpoint().unwrap();
    let sb = current(&s);
    let reads = || s.stats().unwrap().reads;
    let start = reads();
    let (whole, found) = report(&s, &sb);
    assert_eq!((found, whole.blobs), (vec![], 1));
    let total = reads() - start;
    assert!(total > 500, "{total}");
    // Stopped 40 reads into the blobs tree's walk.
    let blobs_from = std::cell::Cell::new(None);
    let stopped_at = std::cell::Cell::new(None);
    let alive = || {
        let r = reads();
        match blobs_from.get() {
            Some(b) if r >= b + 40 => {
                if stopped_at.get().is_none() {
                    stopped_at.set(Some(r));
                }
                false
            }
            _ => true,
        }
    };
    let budget = Budget::new(verify::budget_for(sb.block_count)).unwrap();
    let r = verify::store(&s, &sb, &budget, &alive, &mut |n| {
        if let Note::Tree {
            tree: DIRECTORY, ..
        } = n
        {
            blobs_from.set(Some(reads()));
        }
        true
    });
    assert!(r.is_err());
    let at = stopped_at.get().unwrap();
    // At most the rest of one 64 KiB chunk was read after the stop.
    let after = reads() - at;
    assert!(
        after <= (crate::blob::CHUNK / BLOCK64),
        "{after} reads past it"
    );
    assert!(reads() - start - total < total / 4);
}

/// The log past `s`'s durable checkpoint, as verify judges it.
fn log_of(s: &SimStorage) -> verify::Log {
    let sb = superblock::select_read_only(&s).unwrap().superblock;
    let budget = Budget::new(crate::log::MAX_ENTRY + BLOCK).unwrap();
    verify::log(&s, &sb, &budget).unwrap()
}

#[test]
fn the_log_is_judged_as_an_open_judges_it_without_a_write() {
    use crate::log::{EntryHeader, Mirror, Ring, SECTOR64};
    use verify::Log;
    let (s, clock) = (SimStorage::new(0, SIZE, 18).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    commit(
        &mut e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
        0,
    );
    e.checkpoint().unwrap();
    let clean = Log::Ends {
        entries: 0,
        torn: false,
    };
    assert_eq!(log_of(&s), clean);
    let sb = current(&s);
    let ring = Ring::new(sb.log_first, sb.log_blocks).unwrap();
    // One unreadable copy beside an empty one fails an open.
    let a_at = sb.log_first * BLOCK64 + sb.log_lsn % ring.bytes();
    s.fail_reads(a_at, 1).unwrap();
    assert_eq!(
        log_of(&s),
        Log::Damaged(Finding::Log { what: "unreadable" })
    );
    drop(e);
    drop(db);
    let s = SimStorage::new(0, SIZE, 19).unwrap();
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    commit(
        &mut e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
        0,
    );
    e.checkpoint().unwrap();
    let sb = current(&s);
    // Two entries past it, to replay; judging them writes nothing.
    put(&mut e, 0, 10, 1);
    put(&mut e, 10, 20, 1);
    drop(e);
    let writes = s.stats().unwrap().writes;
    assert_eq!(
        log_of(&s),
        Log::Ends {
            entries: 2,
            torn: false
        }
    );
    assert_eq!(s.stats().unwrap().writes, writes);
    let mut head = [0u8; SECTOR64 as usize];
    ring.read(&s, Mirror::A, sb.log_lsn, &mut head).unwrap();
    let first = EntryHeader::parse(&head).unwrap();
    let second_at = sb.log_lsn + first.size64();
    let entry = |lsn: u64| {
        let mut h = [0u8; SECTOR64 as usize];
        ring.read(&s, Mirror::A, lsn, &mut h).unwrap();
        let size = EntryHeader::parse(&h).unwrap().size();
        let mut b = vec![0u8; size];
        ring.read(&s, Mirror::A, lsn, &mut b).unwrap();
        b
    };
    let (one, two) = (entry(sb.log_lsn), entry(second_at));
    // The last entry torn in both copies: one to replay, and a torn end
    // recovery drops.
    let mut torn = two.clone();
    torn[crate::log::HEADER + 3] ^= 1;
    ring.write(&s, second_at, &torn).unwrap();
    assert_eq!(
        log_of(&s),
        Log::Ends {
            entries: 1,
            torn: true
        }
    );
    ring.write(&s, second_at, &two).unwrap();
    // The first header unreadable as one, the second entry valid: damage
    // before the tail, which fails an open.
    let mut gone = one.clone();
    gone[16] ^= 0xFF;
    ring.write(&s, sb.log_lsn, &gone).unwrap();
    assert_eq!(
        log_of(&s),
        Log::Damaged(Finding::Log {
            what: "log entry damaged before the tail"
        })
    );
    ring.write(&s, sb.log_lsn, &one).unwrap();
    assert_eq!(
        log_of(&s),
        Log::Ends {
            entries: 2,
            torn: false
        }
    );
    // An open replays them; then nothing is left.
    let (_e, _) = Engine::open(&db).unwrap();
    assert_eq!(log_of(&s), clean);
}

#[test]
fn every_lost_superblock_copy_is_a_finding() {
    let (s, clock) = (SimStorage::new(0, SIZE, 20).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    let copies = |s: &SimStorage| {
        let sb = superblock::select_read_only(&s).unwrap().superblock;
        let mut found = Vec::new();
        verify::superblock_copies(&s, &sb, &mut |f| found.push(f));
        found
    };
    // A new store: the other pair never written.
    assert_eq!(copies(&s), vec![]);
    e.checkpoint().unwrap();
    e.checkpoint().unwrap();
    drop(e);
    assert_eq!(current(&s).sequence, 2);
    assert_eq!(copies(&s), vec![]);
    let damage = |block: u64| s.write_at(&[0x77; 8], block * BLOCK64 + 100).unwrap();
    // A copy of the current pair (0, 2), then of the older (1, 3).
    damage(2);
    damage(1);
    assert_eq!(
        copies(&s),
        vec![
            Finding::Superblock {
                block: 2,
                what: "a copy that does not verify"
            },
            Finding::Superblock {
                block: 1,
                what: "a copy that does not verify"
            },
        ]
    );
    // Nothing written in the looking.
    let writes = s.stats().unwrap().writes;
    copies(&s);
    assert_eq!(s.stats().unwrap().writes, writes);
}

/// A `Db` whose stores take the scaled free-set layout: several index
/// pages in a store of a few MiB.
fn scaled_db<'a>(s: &'a SimStorage, clock: &'a SimClock) -> SimDb<'a> {
    new_db(s, clock).with_layout(Layout::SCALED)
}

fn sized(size: u64) -> CreateOptions {
    CreateOptions { size, ..opts() }
}

/// Verify and back up `sb`'s checkpoint of a scaled-layout store,
/// through the free set's one reader, and what the backup restores.
fn held_image(s: &SimStorage, sb: &Superblock) -> Dump {
    let budget = Budget::new(verify::budget_for(sb.block_count)).unwrap();
    let mut found = Vec::new();
    verify::store_in(&s, sb, Layout::SCALED, &budget, &|| true, &mut |n| {
        if let Note::Finding(f) = n {
            found.push(*f);
        }
        true
    })
    .unwrap();
    assert_eq!(found, vec![]);
    let budget = Budget::new(4 * BLOCK).unwrap();
    let mut p = backup::Producer::in_layout(&s, sb, Layout::SCALED, &budget).unwrap();
    let mut bytes = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    while !p.done() {
        let n = p.fill(&mut buf).unwrap();
        bytes.extend_from_slice(&buf[..n]);
    }
    let (r, _) = restored(&bytes, sb.block_count * BLOCK64).unwrap();
    let clock = SimClock::new(1_000_000);
    let db = scaled_db(&r, &clock);
    let (re, _) = Engine::open(&db).unwrap();
    let snap = re.snapshot().unwrap();
    dump(&snap)
}

/// A bitmap page marking a block past the store, or a byte past the
/// blocks it describes, is a free-set finding of verify's: in the real
/// layout bit `blocks`, in the scaled one a byte after a page's word.
#[test]
fn verify_finds_a_bitmap_past_the_end() {
    for layout in [Layout::REAL, Layout::SCALED] {
        let (s, clock) = (
            SimStorage::new(0, 4 << 20, 4).unwrap(),
            SimClock::new(1_000),
        );
        let db = new_db(&s, &clock).with_layout(layout);
        let e = Engine::create(
            &db,
            &CreateOptions {
                log_bytes: 1 << 20,
                ..sized(4 << 20)
            },
        )
        .unwrap();
        drop(e);
        let sb = current(&s);
        let blocks = sb.block_count;
        let last = layout.pages(blocks) - 1;
        let root = crate::freeset::rewrite_page(&s, layout, sb.free_set_root, blocks, last, |p| {
            if layout == Layout::REAL {
                p[Header::LEN + (blocks / 8) as usize] |= 1 << (blocks % 8);
            } else {
                p[Header::LEN + 8] = 1;
            }
        })
        .unwrap();
        let lying = Superblock {
            free_set_root: root,
            ..sb
        };
        let budget = Budget::new(verify::budget_for(blocks)).unwrap();
        let mut found = Vec::new();
        verify::store_in(&s, &lying, layout, &budget, &|| true, &mut |n| {
            if let Note::Finding(f) = n {
                found.push(*f);
            }
            true
        })
        .unwrap();
        assert!(
            found.iter().any(|f| matches!(
                f,
                Finding::FreeSet {
                    what: "a bitmap page marking past the store's end",
                    ..
                }
            )),
            "{layout:?}: {found:?}"
        );
    }
}

/// A checkpoint needs a block and a release for every free-set page:
/// each bitmap page, each index page and the root, which a new store
/// has all written.
#[test]
fn a_checkpoint_needs_every_free_set_page() {
    for (layout, size, need) in [
        (Layout::REAL, 4 << 20, 1 + 1 + 1),
        (Layout::SCALED, 4 << 20, 8 + 2 + 1),
        (Layout::SCALED, 16 << 20, 32 + 6 + 1),
    ] {
        let (s, clock) = (SimStorage::new(0, size, 4).unwrap(), SimClock::new(1_000));
        let db = new_db(&s, &clock).with_layout(layout);
        let e = Engine::create(
            &db,
            &CreateOptions {
                log_bytes: 1 << 20,
                ..sized(size)
            },
        )
        .unwrap();
        assert_eq!(e.checkpoint_need(), need);
        let sb = e.superblock();
        let grid_first = crate::layout::LOG_FIRST + sb.log_blocks;
        assert_eq!(sb.blocks_used, grid_first + need);
    }
}

/// Churn under a hold over checkpoints that rewrite much of the free
/// set: it queues at most `need` of the free set's pages, and its
/// verify and backup read its own checkpoint.
fn churn_under_a_hold<'d>(e: &mut Sim<'d>, db: &'d SimDb<'d>) {
    let (hold, sb) = e.hold(60_000).unwrap();
    let state = dump(&hold);
    let need = Layout::SCALED.need(sb.block_count);
    assert!(Layout::SCALED.index_pages(sb.block_count) >= 3);
    for round in 0..20u8 {
        put(e, 0, 400, round);
        e.checkpoint().unwrap();
        assert!(hold.valid(), "round {round}");
        let own = db.free_set().unwrap().own_pending();
        assert!(
            own <= need,
            "{own} free-set pages queued for a hold of {need}"
        );
    }
    assert_eq!(held_image(e.store().storage(), &sb), state);
    drop(hold);
    e.checkpoint().unwrap();
    assert_eq!(db.free_set().unwrap().own_pending(), 0);
}

/// Holds over a store of several index pages read their own
/// checkpoint: one begun on a created store, one begun straight after
/// a restart, when every page's birth is the opened superblock's, and
/// one after a growth that added an index page.
#[test]
fn holds_read_their_own_checkpoint_over_several_index_pages() {
    let s = SimStorage::new(0, 16 << 20, 4).unwrap();
    let clock = SimClock::new(1_000);
    {
        let db = scaled_db(&s, &clock);
        let mut e = Engine::create(&db, &sized(8 << 20)).unwrap();
        populate(&mut e, &db);
        churn_under_a_hold(&mut e, &db);
    }
    {
        let db = scaled_db(&s, &clock);
        let (mut e, _) = Engine::open(&db).unwrap();
        churn_under_a_hold(&mut e, &db);
    }
    {
        let config = DbConfig {
            max_blocks: (10 << 20) / BLOCK64,
            ..DbConfig::default()
        };
        let db = Db::new(Cache::small(&s, 256).unwrap(), &clock, &config)
            .unwrap()
            .with_layout(Layout::SCALED)
            .with_slice(16);
        let (mut e, _) = Engine::open(&db).unwrap();
        let before = Layout::SCALED.index_pages(e.superblock().block_count);
        assert_eq!(
            e.grow_blocking((10 << 20) / BLOCK64, 0),
            Ok(crate::engine::Grown::Published)
        );
        let after = Layout::SCALED.index_pages(e.superblock().block_count);
        assert_eq!((before, after), (3, 4));
    }
    let db = scaled_db(&s, &clock);
    let (mut e, _) = Engine::open(&db).unwrap();
    churn_under_a_hold(&mut e, &db);
}

/// Three holds at different checkpoints, ended in every order: those
/// left each still verify and back up their own checkpoint, and the
/// queue keeps at most `need` free-set pages a live hold.
#[test]
fn three_holds_each_read_their_own_in_any_order() {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let s = SimStorage::new(0, 8 << 20, 4).unwrap();
        let clock = SimClock::new(1_000);
        let db = scaled_db(&s, &clock);
        let mut e = Engine::create(&db, &sized(8 << 20)).unwrap();
        populate(&mut e, &db);
        let need = Layout::SCALED.need(e.store().superblock().block_count);
        // Each live hold keeps at most `need` of the free set's pages.
        let bounded = |db: &SimDb<'_>, held: usize| {
            let own = db.free_set().unwrap().own_pending();
            let most = held as u64 * need;
            assert!(own <= most, "{own} free-set pages queued for {held} holds");
        };
        let mut holds = Vec::new();
        for round in 0..3u8 {
            let (hold, sb) = e.hold(60_000).unwrap();
            let state = dump(&hold);
            holds.push(Some((hold, sb, state)));
            put(&mut e, 0, 400, 10 + round);
            e.checkpoint().unwrap();
            bounded(&db, holds.iter().flatten().count());
        }
        let mut tag = 20;
        for i in order {
            holds[i] = None;
            for _ in 0..2 {
                tag += 1;
                put(&mut e, 0, 400, tag);
                e.checkpoint().unwrap();
                bounded(&db, holds.iter().flatten().count());
            }
            for (hold, sb, state) in holds.iter().flatten() {
                assert!(hold.valid());
                assert_eq!(&held_image(&s, sb), state, "{order:?}");
            }
        }
    }
}
