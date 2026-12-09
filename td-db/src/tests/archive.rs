//! The log archive over simulated stores (DESIGN.md §17): what an
//! archived store keeps of its ring, the flag that says so, an archived
//! entry's offline replay, and the archive's formats.

use crate::archive::{
    self, ArchiveError, ArchiveHeader, Header, Item, Place, Reader, Seal, SECTOR,
};
use crate::blob::{BlobChange, Ticket};
use crate::cache::Cache;
use crate::checksum::{sha256, H128};
use crate::db::{Db, DbConfig, Snapshot};
use crate::digest;
use crate::engine::{read_logged, Engine, Outcome, Request, TxnRequest, BLOBS, DIRECTORY};
use crate::error::{Error, BUSY_CACHE, BUSY_LOG_FULL};
use crate::io::{Clock, Storage};
use crate::layout::BLOCK64;
use crate::log::{Op, MAX_ENTRY};
use crate::sim::{SimClock, SimStorage};
use crate::store::CreateOptions;
use crate::superblock::{LogPos, FLAG_ARCHIVE, FLAG_BARRIER};
use crate::txn::Ops;
use std::collections::BTreeMap;

type SimDb<'a> = Db<&'a SimStorage, &'a SimClock>;
type Sim<'a> = Engine<'a, &'a SimStorage, &'a SimClock>;
type Snap<'a> = Snapshot<'a, &'a SimStorage, &'a SimClock>;

const SIZE: u64 = 16 << 20;
const TREE: u32 = 16;

fn db_of<'a>(s: &'a SimStorage, clock: &'a SimClock, frames: usize) -> SimDb<'a> {
    Db::new(
        Cache::small(s, frames).unwrap(),
        clock,
        &DbConfig::default(),
    )
    .unwrap()
}

fn new_db<'a>(s: &'a SimStorage, clock: &'a SimClock) -> SimDb<'a> {
    db_of(s, clock, 256)
}

fn opts() -> CreateOptions {
    CreateOptions {
        size: SIZE,
        log_bytes: 1 << 20,
        store_id: [7; 16],
        store_epoch: [8; 16],
        now_ms: 1_000,
    }
}

/// A store created and its archive taken up at once, as `archive-enable`
/// does.
fn archived<'d>(db: &'d SimDb<'d>, o: &CreateOptions) -> Sim<'d> {
    let mut e = Engine::create(db, o).unwrap();
    e.set_archive(true).unwrap();
    e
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

fn txn<'r>(e: &Sim<'_>, program: &'r Ops<'r>) -> TxnRequest<'r> {
    TxnRequest {
        role: 1,
        op_id: [0; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: u64::try_from(e.db().clock().wall_ms()).unwrap_or(0) + 3_600_000,
        schema_version: 0,
        statements: &[],
        request: &[],
        deadline_ns: u64::MAX,
        program,
    }
}

fn try_commit(e: &mut Sim<'_>, ops: &[Op<'_>], blobs: &[BlobChange]) -> Outcome {
    let program = Ops {
        ops,
        blobs,
        result: &[],
    };
    let r = txn(e, &program);
    e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
}

fn commit(e: &mut Sim<'_>, ops: &[Op<'_>], blobs: &[BlobChange]) {
    let o = try_commit(e, ops, blobs);
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

fn new_tree(e: &mut Sim<'_>) {
    commit(
        e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
    );
}

/// One transaction of `n` rows of 3,000 bytes from `from`.
fn rows(e: &mut Sim<'_>, from: u32, n: u32, tag: u8) -> Outcome {
    let keys: Vec<[u8; 4]> = (from..from + n).map(u32::to_be_bytes).collect();
    let value = vec![tag; 3_000];
    let ops: Vec<Op<'_>> = keys
        .iter()
        .map(|k| Op::Put {
            tree: TREE,
            key: k,
            value: &value,
        })
        .collect();
    try_commit(e, &ops, &[])
}

fn blob_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(seed) ^ seed ^ (i >> 9) as u8)
        .collect()
}

/// What the archiver does, at once: read every durable entry past the
/// archived LSN from the ring, check each follows the one before, and
/// report it copied. The entries, each whole.
fn archive_all(db: &SimDb<'_>) -> Vec<Vec<u8>> {
    let st = db.log_state().unwrap();
    let mut buf = vec![0u8; MAX_ENTRY];
    let mut lsn = st.archived_lsn;
    let mut before: Option<(u64, H128)> = None;
    let mut out = Vec::new();
    while lsn < st.end.lsn {
        let h = read_logged(*db.cache().storage(), &st, lsn, &mut buf).unwrap();
        assert!(h.is_some(), "an entry the archive needs was overwritten");
        let h = h.unwrap();
        if let Some((seq, chain)) = before {
            assert_eq!((h.prev, h.first_seq), (chain, seq + 1));
        }
        before = Some((h.last_seq(), h.checksum));
        out.push(buf[..h.size()].to_vec());
        lsn += h.size64();
        assert!(db.archived_to(st.life, lsn).unwrap());
    }
    out
}

/// Copy the next durable entry past the archived LSN, as the archiver
/// does one at a time: its size.
fn archive_one(db: &SimDb<'_>) -> u64 {
    let st = db.log_state().unwrap();
    let mut buf = vec![0u8; MAX_ENTRY];
    let h = read_logged(*db.cache().storage(), &st, st.archived_lsn, &mut buf)
        .unwrap()
        .unwrap();
    assert!(db
        .archived_to(st.life, st.archived_lsn + h.size64())
        .unwrap());
    h.size64()
}

/// `read_logged` reads only below the durable end of the state it is
/// given: an entry written after that state was taken is not read at
/// its end, an entry the end cuts short is not one, and nothing at or
/// past it is read. Within it, the entry reads.
#[test]
fn read_logged_stops_at_the_states_durable_end() {
    let (s, clock) = (SimStorage::new(0, SIZE, 5).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    let before = db.log_state().unwrap();
    assert!(matches!(rows(&mut e, 0, 5, 1), Outcome::Committed(_)));
    let after = db.log_state().unwrap();
    assert!(after.end.lsn > before.end.lsn);
    let storage = *db.cache().storage();
    let mut buf = vec![0u8; MAX_ENTRY];
    let h = read_logged(storage, &after, before.end.lsn, &mut buf)
        .unwrap()
        .unwrap();
    assert_eq!(before.end.lsn + h.size64(), after.end.lsn);
    // Taken before the entry, the state reads nothing at its end.
    assert_eq!(
        read_logged(storage, &before, before.end.lsn, &mut buf),
        Ok(None)
    );
    assert_eq!(
        read_logged(storage, &before, after.end.lsn, &mut buf),
        Ok(None)
    );
    // An end a sector short of the entry's cuts it.
    let mut short = after;
    short.end.lsn -= crate::log::SECTOR64;
    assert_eq!(
        read_logged(storage, &short, before.end.lsn, &mut buf),
        Ok(None)
    );
}

/// The archived LSN moves only to an entry's end: one off a sector is
/// refused and moves nothing, and a checkpoint after still succeeds.
#[test]
fn archived_to_refuses_an_lsn_off_a_sector() {
    let (s, clock) = (SimStorage::new(0, SIZE, 5).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    let st = db.log_state().unwrap();
    assert!(st.end.lsn > st.archived_lsn + 1);
    assert_eq!(
        db.archived_to(st.life, st.end.lsn - 1),
        Err(Error::Invalid("an archived LSN off a sector"))
    );
    assert_eq!(db.log_state().unwrap().archived_lsn, st.archived_lsn);
    e.checkpoint().unwrap();
    assert!(db.archived_to(st.life, st.end.lsn).unwrap());
}

/// Checkpoint as the writer's loop does when one is due.
fn maintain(e: &mut Sim<'_>) -> bool {
    let due = e.needs_checkpoint();
    if due {
        e.checkpoint().unwrap();
    }
    due
}

#[test]
fn an_archive_keeps_the_log_it_has_not_copied() {
    let (s, clock) = (SimStorage::new(0, SIZE, 1).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    let sb = *e.superblock();
    assert_ne!(sb.flags & FLAG_ARCHIVE, 0);
    assert_eq!(sb.archived_lsn, e.log_end().lsn);
    new_tree(&mut e);
    // Writes until the ring is full of what the archive has not copied:
    // checkpoints along the way free none of it.
    let mut id = 0;
    let full = loop {
        match rows(&mut e, id, 20, 1) {
            Outcome::Committed(_) => id += 20,
            o => break o,
        }
        maintain(&mut e);
        assert!(id < 10_000, "the ring never filled");
    };
    assert_eq!(full, Outcome::Rejected(Error::Busy(BUSY_LOG_FULL)));
    assert!(e.log_used() + 20 * 3_100 > e.log_capacity());
    // Every entry since the archived LSN still reads, and chains.
    let copied = archive_all(&db);
    assert!(copied.len() > 5);
    // The archive's progress makes a checkpoint due, which records it
    // and frees the ring.
    assert!(maintain(&mut e));
    let sb = *e.superblock();
    assert_eq!(sb.archived_lsn, db.log_state().unwrap().end.lsn);
    assert!(e.log_used() < e.log_capacity() / 4);
    assert!(matches!(rows(&mut e, id, 20, 1), Outcome::Committed(_)));
    // A restart keeps the archived LSN the checkpoint recorded.
    drop(e);
    let db = new_db(&s, &clock);
    let (e, _) = Engine::open(&db).unwrap();
    assert_eq!(db.log_state().unwrap().archived_lsn, sb.archived_lsn);
    assert_eq!(e.superblock().archived_lsn, sb.archived_lsn);
}

/// A full ring the archive holds: a write refused, then the archive's
/// step of one small entry, far under the ring's sixteenth, is enough
/// to make a checkpoint due, which frees room for the write.
#[test]
fn a_small_archive_step_frees_a_full_ring() {
    let (s, clock) = (SimStorage::new(0, SIZE, 12).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    archive_all(&db);
    e.checkpoint().unwrap();
    let mut id = 0;
    let full = loop {
        match rows(&mut e, id, 5, 1) {
            Outcome::Committed(_) => id += 5,
            o => break o,
        }
        assert!(id < 10_000, "the ring never filled");
    };
    assert_eq!(full, Outcome::Rejected(Error::Busy(BUSY_LOG_FULL)));
    // A checkpoint that frees none of the ring: none is due after it,
    // and the refused write still waits for one that does, without
    // being refused again.
    e.checkpoint().unwrap();
    assert!(!e.needs_checkpoint());
    let step = archive_one(&db);
    assert!(step * 16 < e.log_capacity(), "{step}");
    assert!(e.needs_checkpoint(), "the archive's step frees the ring");
    e.checkpoint().unwrap();
    assert!(matches!(rows(&mut e, id, 5, 1), Outcome::Committed(_)));
}

/// A ring filled to the last sector behind an archive that lags its
/// checkpoint: the live log begins at the archived LSN, before the
/// checkpoint's `log_lsn`, and pass one stops at the full ring there
/// instead of reading on into it (DESIGN.md §5, §7). With one copy of
/// the oldest entry the archive has not copied unreadable, the store
/// still opens, and the offline log check agrees.
#[test]
fn a_full_ring_behind_a_lagging_archive_opens_with_one_copy_unreadable() {
    let (s, clock) = (SimStorage::new(0, SIZE, 14).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    archive_all(&db);
    e.checkpoint().unwrap();
    // Commits the archive does not copy, and a checkpoint past them.
    let mut id = 0;
    for _ in 0..3 {
        assert!(matches!(rows(&mut e, id, 5, 1), Outcome::Committed(_)));
        id += 5;
    }
    e.checkpoint().unwrap();
    let sb = *e.superblock();
    assert!(sb.archived_lsn < sb.log_lsn);
    // Full to the last sector: large entries, then one-sector ones.
    while matches!(rows(&mut e, id, 5, 1), Outcome::Committed(_)) {
        id += 5;
        assert!(id < 10_000, "the ring never filled");
    }
    let small = [1u8; 8];
    loop {
        let k = id.to_be_bytes();
        let put = [Op::Put {
            tree: TREE,
            key: &k,
            value: &small,
        }];
        if !matches!(try_commit(&mut e, &put, &[]), Outcome::Committed(_)) {
            break;
        }
        id += 1;
    }
    assert_eq!(e.log_used(), e.log_capacity());
    assert_eq!(e.superblock(), &sb, "no checkpoint since");
    let end = e.log_end();
    drop(e);
    // Copy A of the oldest entry the archive has not copied fails.
    let ring = sb.log_blocks / 2 * BLOCK64;
    s.fail_reads(sb.log_first * BLOCK64 + sb.archived_lsn % ring, 4096)
        .unwrap();
    let budget = td_alloc::Budget::new(2 * MAX_ENTRY).unwrap();
    let log = crate::verify::log(&s, &sb, &budget).unwrap();
    assert!(
        matches!(log, crate::verify::Log::Ends { torn: false, .. }),
        "{log:?}"
    );
    let db = new_db(&s, &clock);
    let (e, _) = Engine::open(&db).unwrap();
    assert_eq!(e.log_end(), end);
}

/// Without the flag the ring keeps nothing for an archive: what an
/// archive would have read first is overwritten.
#[test]
fn without_the_flag_the_ring_keeps_nothing() {
    let (s, clock) = (SimStorage::new(0, SIZE, 2).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    let first = e.log_end().lsn;
    new_tree(&mut e);
    for i in 0..200 {
        let o = rows(&mut e, (i % 10) * 20, 20, 2);
        assert!(matches!(o, Outcome::Committed(_)), "{i}: {o:?}");
        maintain(&mut e);
    }
    let sb = *e.superblock();
    assert_eq!((sb.flags & FLAG_ARCHIVE, sb.archived_lsn), (0, 0));
    let st = db.log_state().unwrap();
    let mut buf = vec![0u8; MAX_ENTRY];
    assert_eq!(read_logged(&s, &st, first, &mut buf).unwrap(), None);
}

/// The flag is the store's: a checkpoint, the barrier's included, keeps
/// it as it is, whatever flags it is given; only `set_archive` sets or
/// clears it, recording the archive copied to the log's end. An open
/// with no archiver keeps the archived LSN where it was recorded.
#[test]
fn the_archive_flag_changes_only_explicitly() {
    let (s, clock) = (SimStorage::new(0, SIZE, 3).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = Engine::create(&db, &opts()).unwrap();
    new_tree(&mut e);
    e.checkpoint_flags(FLAG_ARCHIVE).unwrap();
    assert_eq!(e.superblock().flags & FLAG_ARCHIVE, 0);
    e.set_archive(true).unwrap();
    let at = e.log_end().lsn;
    assert_eq!(e.superblock().archived_lsn, at);
    assert!(matches!(rows(&mut e, 0, 5, 1), Outcome::Committed(_)));
    e.checkpoint_flags(FLAG_BARRIER).unwrap();
    e.checkpoint_flags(0).unwrap();
    let sb = *e.superblock();
    assert_eq!(sb.flags & FLAG_ARCHIVE, FLAG_ARCHIVE);
    assert_eq!(sb.archived_lsn, at);
    drop(e);
    // Reopened, written to and checkpointed: still where it was.
    let db = new_db(&s, &clock);
    let (mut e, _) = Engine::open(&db).unwrap();
    assert!(matches!(rows(&mut e, 5, 5, 1), Outcome::Committed(_)));
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().archived_lsn, at);
    e.set_archive(false).unwrap();
    let sb = *e.superblock();
    assert_eq!((sb.flags & FLAG_ARCHIVE, sb.archived_lsn), (0, 0));
    e.set_archive(true).unwrap();
    assert_eq!(e.superblock().archived_lsn, e.log_end().lsn);
}

/// `set_archive(true)` on a store archived already is refused, the
/// archive's place kept where it lags; a `set_archive` whose checkpoint
/// fails leaves what the archiver reads as it was; a failed engine
/// refuses it before anything.
#[test]
fn set_archive_moves_the_archives_place_only_by_a_durable_checkpoint() {
    let (s, clock) = (SimStorage::new(0, SIZE, 3).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    assert!(matches!(rows(&mut e, 0, 5, 1), Outcome::Committed(_)));
    let sb = *e.superblock();
    let at = db.log_state().unwrap().archived_lsn;
    assert!(at < e.log_end().lsn);
    assert_eq!(
        e.set_archive(true),
        Err(Error::Invalid("the store's log is archived already"))
    );
    assert_eq!(db.log_state().unwrap().archived_lsn, at);
    assert_eq!(e.superblock(), &sb);
    s.fail_next_sync().unwrap();
    assert!(e.set_archive(false).is_err());
    assert!(e.failed());
    assert_eq!(db.log_state().unwrap().archived_lsn, at);
    assert_eq!(e.set_archive(false), Err(Error::Failed));
    assert_eq!(db.log_state().unwrap().archived_lsn, at);
}

// ---- an archived entry's offline replay ----

type Dump = BTreeMap<u32, Vec<(Vec<u8>, Vec<u8>)>>;
/// Each blob's id, references and bytes.
type Blobs = Vec<([u8; 32], u64, Vec<u8>)>;

/// Every row of every tree but the blobs', whose manifests name each
/// store's own extents, and every blob's id, references and bytes.
fn logical(snap: &Snap<'_>) -> (Dump, Blobs) {
    let mut out = Dump::new();
    let mut trees = vec![];
    digest::each_row(snap, DIRECTORY, |k, _| {
        trees.push(u32::from_be_bytes(k.try_into().unwrap()));
        Ok(())
    })
    .unwrap();
    let mut blobs = vec![];
    for t in trees {
        let mut rows = Vec::new();
        digest::each_row(snap, t, |k, v| {
            rows.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        if t == BLOBS {
            for (k, _) in &rows {
                if k[32] == 0 {
                    blobs.push(k[..32].try_into().unwrap());
                }
            }
        } else {
            out.insert(t, rows);
        }
    }
    let blobs = blobs
        .into_iter()
        .map(|id: [u8; 32]| {
            let r = snap.blob(&id).unwrap().unwrap();
            let mut b = vec![0u8; r.len() as usize];
            let mut at = 0;
            while at < b.len() {
                let to = (at + (256 << 10)).min(b.len());
                let n = r.read(at as u64, &mut b[at..to]).unwrap();
                at += n;
            }
            (id, r.refs(), b)
        })
        .collect();
    (out, blobs)
}

/// The store's file as it is now: a base's, as a restore makes it.
fn image(s: &SimStorage) -> Vec<u8> {
    let mut b = vec![0u8; s.size().unwrap() as usize];
    s.read_at(&mut b, 0).unwrap();
    b
}

/// A store of `image`'s bytes, opened and checkpointed as a restore
/// leaves it: without the archive flag, which `replay` refuses.
fn replica(image: &[u8], seed: u64) -> SimStorage {
    let r = SimStorage::new(0, image.len() as u64, seed).unwrap();
    r.extend_to(image.len() as u64).unwrap();
    r.write_at(image, 0).unwrap();
    r.sync().unwrap();
    let clock = SimClock::new(1_000);
    let db = new_db(&r, &clock);
    let (mut e, _) = Engine::open(&db).unwrap();
    assert_eq!(
        replay(&mut e, &[], &BTreeMap::new()),
        Err(Error::Invalid("an archived store replays no archive"))
    );
    e.set_archive(false).unwrap();
    drop(e);
    r
}

/// Replay `entry` into `e`, each blob it links from `bytes`, as
/// point-in-time recovery does.
fn replay(e: &mut Sim<'_>, entry: &[u8], bytes: &BTreeMap<[u8; 32], Vec<u8>>) -> Result<(), Error> {
    e.replay_archived(entry, &mut |id, _, sink| {
        let d = bytes.get(id).ok_or(Error::Invalid("no such blob"))?;
        for frame in d.chunks(crate::blob::MAX_FRAME) {
            sink(frame)?;
        }
        Ok(())
    })
}

/// Replay `entries`, checkpointing for room and when due, as recovery
/// does.
fn replay_all(e: &mut Sim<'_>, entries: &[Vec<u8>], bytes: &BTreeMap<[u8; 32], Vec<u8>>) {
    for entry in entries {
        match replay(e, entry, bytes) {
            Err(Error::Space | Error::Busy(_)) => {
                e.checkpoint().unwrap();
                replay(e, entry, bytes).unwrap();
            }
            r => r.unwrap(),
        }
        maintain(e);
    }
}

/// A long archive replayed with no checkpoint between entries, as one
/// that crosses many of its primary's checkpoints may be: the releases
/// pile up until an entry would leave less than a checkpoint's room.
/// That entry is refused whole (`Space` or `Busy`) rather than eating
/// the reserve, so the checkpoint the caller then takes succeeds and the
/// entry replays after it; the replica reaches the primary's state.
#[test]
fn a_replayed_entry_keeps_the_checkpoints_reserve() {
    let (s, clock) = (SimStorage::new(0, SIZE, 7).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    assert!(matches!(rows(&mut e, 0, 50, 0), Outcome::Committed(_)));
    e.checkpoint().unwrap();
    archive_all(&db);
    let base = image(&s);
    let mut entries = Vec::new();
    for k in 0..240u32 {
        assert!(matches!(
            rows(&mut e, 0, 50, (k % 250) as u8 + 1),
            Outcome::Committed(_)
        ));
        entries.extend(archive_all(&db));
        maintain(&mut e);
    }
    let want = logical(&e.snapshot().unwrap());
    drop(e);
    let r = replica(&base, 8);
    let clock = SimClock::new(1_000);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    let none = BTreeMap::new();
    let mut refused = 0;
    for entry in &entries {
        match replay(&mut re, entry, &none) {
            Ok(()) => {}
            Err(Error::Space | Error::Busy(_)) => {
                refused += 1;
                re.checkpoint().unwrap();
                replay(&mut re, entry, &none).unwrap();
            }
            r => r.unwrap(),
        }
        let f = re.free_set().unwrap();
        assert!(f.available() >= re.checkpoint_need());
        assert!(f.release_room() as u64 >= re.checkpoint_need());
    }
    assert!(refused > 0, "the reserve was never reached");
    re.checkpoint().unwrap();
    assert_eq!(logical(&re.snapshot().unwrap()), want);
}

/// The condition itself. The tree writer admits each op only with its
/// worst case free and the directory's puts come last, so a real group
/// ends with more than a checkpoint's few blocks to spare; the test
/// raises what the engine holds a checkpoint to need instead. A group
/// that would end under it is refused `Space` and undone whole, and
/// one that ends exactly at it replays.
#[test]
fn a_replayed_group_that_would_take_the_checkpoints_room_is_undone() {
    let (s, clock) = (SimStorage::new(0, SIZE, 9).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    assert!(matches!(rows(&mut e, 0, 50, 0), Outcome::Committed(_)));
    e.checkpoint().unwrap();
    archive_all(&db);
    let base = image(&s);
    assert!(matches!(rows(&mut e, 0, 20, 1), Outcome::Committed(_)));
    let entries = archive_all(&db);
    assert_eq!(entries.len(), 1);
    drop(e);
    let none = BTreeMap::new();
    let clock = SimClock::new(1_000);
    // What the entry allocates, replayed with room.
    let r = replica(&base, 10);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    let before = re.free_set().unwrap().available();
    replay(&mut re, &entries[0], &none).unwrap();
    let cost = before - re.free_set().unwrap().available();
    assert!(cost > re.checkpoint_need());
    drop(re);
    // Again, a checkpoint needing one block more than it would leave.
    let r = replica(&base, 11);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    let free = re.free_set().unwrap().available();
    assert_eq!(free, before);
    let end = re.log_end();
    re.set_checkpoint_need(free - cost + 1);
    assert_eq!(replay(&mut re, &entries[0], &none), Err(Error::Space));
    assert_eq!(re.free_set().unwrap().available(), free);
    assert_eq!(re.log_end(), end);
    re.set_checkpoint_need(free - cost);
    replay(&mut re, &entries[0], &none).unwrap();
    assert_eq!(re.free_set().unwrap().available(), re.checkpoint_need());
}

#[test]
fn archived_entries_replay_to_the_same_logical_state() {
    let (s, clock) = (SimStorage::new(0, SIZE, 5).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    assert!(matches!(rows(&mut e, 0, 50, 1), Outcome::Committed(_)));
    e.checkpoint().unwrap();
    archive_all(&db);
    let base = image(&s);
    // The store goes on: rows, blobs linked twice and unlinked, a tree
    // dropped.
    let mut bytes = BTreeMap::new();
    for (k, len) in [(1u8, 150_000usize), (2, 70_000), (3, 3)] {
        let d = blob_bytes(k, len);
        let t = upload(&db, &d);
        bytes.insert(sha256(&d), d);
        commit(&mut e, &[], &[BlobChange::Add(t.add())]);
        assert!(matches!(
            rows(&mut e, 100 * u32::from(k), 30, k),
            Outcome::Committed(_)
        ));
    }
    let gone = sha256(&blob_bytes(2, 70_000));
    commit(&mut e, &[], &[BlobChange::Remove(gone)]);
    let again = upload(&db, &blob_bytes(2, 70_000));
    commit(&mut e, &[], &[BlobChange::Add(again.add())]);
    commit(
        &mut e,
        &[Op::TreeNew {
            tree: TREE + 1,
            kind: 0,
        }],
        &[],
    );
    commit(&mut e, &[Op::TreeDrop { tree: TREE + 1 }], &[]);
    let entries = archive_all(&db);
    let want = logical(&e.snapshot().unwrap());
    let end = e.log_end();
    drop(e);

    let r = replica(&base, 6);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    // A replay syncs nothing: the checkpoint after it does.
    let syncs = r.stats().unwrap().syncs;
    for entry in &entries {
        replay(&mut re, entry, &bytes).unwrap();
    }
    assert_eq!(r.stats().unwrap().syncs, syncs);
    assert_eq!(re.log_end(), end);
    assert_eq!(logical(&re.snapshot().unwrap()), want);
    // An entry again, or out of its place, is refused, changing nothing.
    assert_eq!(
        replay(&mut re, &entries[0], &bytes),
        Err(Error::Invalid("an entry that does not follow the log"))
    );
    assert_eq!(logical(&re.snapshot().unwrap()), want);
    // Durable at the next checkpoint: reopened, the replica's log ends
    // where the entries did, and its own ring holds none of them.
    re.checkpoint().unwrap();
    drop(re);
    let rdb = new_db(&r, &clock);
    let (re, report) = Engine::open(&rdb).unwrap();
    assert_eq!(report.entries_replayed, 0);
    assert_eq!(re.log_end(), end);
    assert_eq!(logical(&re.snapshot().unwrap()), want);
}

#[test]
fn a_link_without_its_bytes_applies_nothing() {
    let (s, clock) = (SimStorage::new(0, SIZE, 7).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    e.checkpoint().unwrap();
    let base = image(&s);
    let d = blob_bytes(9, 100_000);
    let t = upload(&db, &d);
    commit(&mut e, &[], &[BlobChange::Add(t.add())]);
    let entries = archive_all(&db);
    let r = replica(&base, 8);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    let before = re.log_end();
    let none = BTreeMap::new();
    assert_eq!(
        replay(&mut re, &entries[0], &none),
        Err(Error::Invalid("no such blob"))
    );
    // Other bytes: not the id's.
    let mut other = d.clone();
    other[70_000] ^= 1;
    let wrong = BTreeMap::from([(sha256(&d), other)]);
    assert!(replay(&mut re, &entries[0], &wrong).is_err());
    // Short: the upload ends short of its length.
    let short = BTreeMap::from([(sha256(&d), d[..d.len() - 1].to_vec())]);
    assert!(replay(&mut re, &entries[0], &short).is_err());
    assert_eq!(re.log_end(), before);
    assert_eq!(rdb.uploads_in_progress().unwrap(), 0);
    // Truncated: refused before anything.
    let whole = BTreeMap::from([(sha256(&d), d.clone())]);
    assert!(replay(&mut re, &entries[0][..entries[0].len() - 1], &whole).is_err());
    replay(&mut re, &entries[0], &whole).unwrap();
    assert_eq!(re.log_end(), db.log_state().unwrap().end);
    assert_eq!(rdb.uploads_in_progress().unwrap(), 0);
}

/// One group of three transactions, each rewriting rows in a third of
/// a tree's leaves, from a store whose cache let it pin them all: in a
/// replica's smaller cache the entry is refused `Busy("cache")`, undone
/// whole, and replays once the cache is larger, as recovery grows it.
#[test]
fn a_group_larger_than_the_cache_replays_in_a_larger_one() {
    let o = CreateOptions {
        log_bytes: 4 << 20,
        ..opts()
    };
    let (s, clock) = (SimStorage::new(0, SIZE, 31).unwrap(), SimClock::new(1_000));
    let db = db_of(&s, &clock, 4096);
    let mut e = archived(&db, &o);
    new_tree(&mut e);
    let value = vec![1u8; 1_000];
    let keys: Vec<[u8; 4]> = (0..1_500u32).map(u32::to_be_bytes).collect();
    for part in keys.chunks(500) {
        let ops: Vec<Op<'_>> = part
            .iter()
            .map(|k| Op::Put {
                tree: TREE,
                key: k,
                value: &value,
            })
            .collect();
        commit(&mut e, &ops, &[]);
    }
    e.checkpoint().unwrap();
    archive_all(&db);
    e.checkpoint().unwrap();
    let base = image(&s);
    let changed = vec![2u8; 1_000];
    let thirds: Vec<Vec<Op<'_>>> = keys
        .chunks(500)
        .map(|part| {
            part.iter()
                .step_by(3)
                .map(|k| Op::Put {
                    tree: TREE,
                    key: k,
                    value: &changed,
                })
                .collect()
        })
        .collect();
    let programs: Vec<Ops<'_>> = thirds
        .iter()
        .map(|ops| Ops {
            ops,
            blobs: &[],
            result: &[],
        })
        .collect();
    let reqs: Vec<Request<'_>> = programs.iter().map(|p| Request::Txn(txn(&e, p))).collect();
    let out = e.run_group(&reqs).unwrap();
    assert!(out
        .results()
        .iter()
        .all(|o| matches!(o, Outcome::Committed(_))));
    let entries = archive_all(&db);
    assert_eq!(entries.len(), 1, "one group");
    let want = logical(&e.snapshot().unwrap());
    drop(e);

    let r = replica(&base, 32);
    {
        let rdb = new_db(&r, &clock);
        let (mut re, _) = Engine::open(&rdb).unwrap();
        let before = logical(&re.snapshot().unwrap());
        let end = re.log_end();
        let none = BTreeMap::new();
        assert_eq!(
            replay(&mut re, &entries[0], &none),
            Err(Error::Busy(BUSY_CACHE))
        );
        assert_eq!(re.log_end(), end);
        assert_eq!(logical(&re.snapshot().unwrap()), before);
        re.checkpoint().unwrap();
    }
    let rdb = db_of(&r, &clock, 1024);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    replay(&mut re, &entries[0], &BTreeMap::new()).unwrap();
    assert_eq!(logical(&re.snapshot().unwrap()), want);
}

/// A blob whose upload began early, other commits then filling the
/// store until a write is refused, its link committed last: the
/// store's history kept no client's reserve or link margin for it.
/// Replayed into a store of the same size, the blob's upload leaves
/// only what a checkpoint needs, as the entry does, and the whole
/// history applies, checkpointing for room as recovery does.
#[test]
fn an_archived_blob_needs_only_a_checkpoints_room() {
    let (s, clock) = (SimStorage::new(0, SIZE, 23).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    new_tree(&mut e);
    archive_all(&db);
    e.checkpoint().unwrap();
    let base = image(&s);
    let data = blob_bytes(9, 1 << 20);
    let blob = sha256(&data);
    let bytes = BTreeMap::from([(blob, data.clone())]);
    let early = upload(&db, &data);
    let mut entries = vec![];
    let mut id = 0;
    loop {
        let o = rows(&mut e, id, 20, 1);
        if matches!(o, Outcome::Rejected(Error::Space | Error::Busy(_))) {
            break;
        }
        assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
        id += 20;
        entries.extend(archive_all(&db));
        maintain(&mut e);
        assert!(id < 100_000, "the store never filled");
    }
    commit(&mut e, &[], &[BlobChange::Add(early.add())]);
    entries.extend(archive_all(&db));
    // A client's upload of it now is refused: what the history kept.
    assert!(matches!(
        db.begin_upload(data.len() as u64, &blob, 60_000).err(),
        Some(Error::Space)
    ));
    let want = logical(&e.snapshot().unwrap());
    let end = e.log_end();
    drop(e);

    let r = replica(&base, 24);
    let rdb = new_db(&r, &clock);
    let (mut re, _) = Engine::open(&rdb).unwrap();
    replay_all(&mut re, &entries, &bytes);
    assert_eq!(re.log_end(), end);
    assert_eq!(logical(&re.snapshot().unwrap()), want);
}

// ---- the formats ----

fn place(pos: LogPos, now_ms: i64) -> Place {
    Place { pos, now_ms }
}

/// A segment of `entries` from `first`, sealed.
fn segment(first: Place, entries: &[Vec<u8>]) -> Vec<u8> {
    let mut seal = Seal {
        end: first,
        entries: entries.len() as u64,
        header: H128::default(),
    };
    for e in entries {
        let v = crate::log::verify(e).unwrap();
        seal.end = place(
            LogPos {
                lsn: v.lsn + v.size64(),
                seq: v.last_seq(),
                chain: v.checksum,
            },
            v.now_ms,
        );
    }
    crafted(first, entries, Some(seal))
}

/// A segment from `first` holding `entries` as they are, then `seal`
/// over its header.
fn crafted(first: Place, entries: &[Vec<u8>], seal: Option<Seal>) -> Vec<u8> {
    let h = Header {
        store_id: [7; 16],
        store_epoch: [8; 16],
        first,
    };
    let mut head = [0u8; SECTOR];
    h.encode(&mut head);
    let mut out = head.to_vec();
    for e in entries {
        out.extend_from_slice(e);
    }
    if let Some(s) = seal {
        let mut b = [0u8; SECTOR];
        Seal {
            header: H128(head[..16].try_into().unwrap()),
            ..s
        }
        .encode(&mut b);
        out.extend_from_slice(&b);
    }
    out
}

/// Read a segment whole: its entries' LSNs and its seal.
fn read(seg: &[u8]) -> Result<(Vec<u64>, Seal), ArchiveError> {
    let mut buf = vec![0u8; MAX_ENTRY];
    let mut r = Reader::open(seg, &mut buf)?;
    let mut lsns = vec![];
    loop {
        match r.next(&mut buf)? {
            Item::Entry(h) => lsns.push(h.lsn),
            Item::Sealed(s) => return Ok((lsns, s)),
        }
    }
}

/// Entries of a store's first commits, and the place before them.
fn some_entries() -> (Place, Vec<Vec<u8>>) {
    let (s, clock) = (SimStorage::new(0, SIZE, 9).unwrap(), SimClock::new(1_000));
    let db = new_db(&s, &clock);
    let mut e = archived(&db, &opts());
    let first = place(e.log_end(), e.superblock().now_ms);
    new_tree(&mut e);
    for i in 0..4 {
        clock.advance_ms(5);
        assert!(matches!(rows(&mut e, i * 3, 3, 4), Outcome::Committed(_)));
    }
    (first, archive_all(&db))
}

#[test]
fn a_segment_reads_back_and_refuses_damage() {
    let (first, entries) = some_entries();
    let lsns: Vec<u64> = entries
        .iter()
        .map(|e| crate::log::verify(e).unwrap().lsn)
        .collect();
    let sealed = segment(first, &entries);
    let (got, seal) = read(&sealed).unwrap();
    assert_eq!(got, lsns);
    assert_eq!(seal.entries, 5);
    // Cut anywhere: refused, never an entry it is not.
    for cut in (0..sealed.len()).step_by(997) {
        let r = read(&sealed[..cut]);
        assert!(
            matches!(
                r,
                Err(ArchiveError::Truncated | ArchiveError::Header | ArchiveError::Malformed(_))
            ),
            "cut {cut}: {r:?}"
        );
    }
    assert_eq!(
        read(&sealed[..sealed.len() - SECTOR]).err(),
        Some(ArchiveError::Truncated)
    );
    // A flipped byte in an entry, its seal or its header.
    for (at, want) in [
        (SECTOR + entries[0].len() + 200, None),
        (sealed.len() - SECTOR + 30, None),
        (70, Some(ArchiveError::Header)),
    ] {
        let mut bad = sealed.clone();
        bad[at] ^= 1;
        let r = read(&bad);
        match want {
            Some(w) => assert_eq!(r.err(), Some(w)),
            None => assert!(matches!(r, Err(ArchiveError::Malformed(_))), "{at}: {r:?}"),
        }
    }
    // Entries swapped, or one dropped: out of sequence.
    let mut swapped = entries.clone();
    swapped.swap(1, 2);
    assert!(matches!(
        read(&segment(first, &swapped)),
        Err(ArchiveError::Malformed(_))
    ));
    let mut dropped = entries.clone();
    dropped.remove(1);
    assert!(matches!(
        read(&segment(first, &dropped)),
        Err(ArchiveError::Malformed(_))
    ));
    // A seal of other contents, one of no entries, and bytes after one.
    let mut short = crafted(first, &entries[..4], None);
    short.extend_from_slice(&sealed[sealed.len() - SECTOR..]);
    assert!(matches!(read(&short), Err(ArchiveError::Malformed(_))));
    assert_eq!(
        read(&segment(first, &[])).err(),
        Some(ArchiveError::Malformed("a seal that does not verify"))
    );
    // The seal alone: of no entries, or off a sector, it does not
    // decode; it ends its segment only at the length, commits and
    // clock its first and last sectors say.
    let tail: [u8; SECTOR] = sealed[sealed.len() - SECTOR..].try_into().unwrap();
    let seal = Seal::decode(&tail).unwrap();
    for bad in [
        Seal { entries: 0, ..seal },
        Seal {
            end: Place {
                pos: LogPos {
                    lsn: seal.end.pos.lsn + 1,
                    ..seal.end.pos
                },
                ..seal.end
            },
            ..seal
        },
    ] {
        let mut b = [0u8; SECTOR];
        bad.encode(&mut b);
        assert_eq!(Seal::decode(&b), None, "{bad:?}");
    }
    let (head, sum) = Header::decode(&sealed[..SECTOR]).unwrap();
    let len = sealed.len() as u64;
    assert!(seal.ends(&head, sum, len));
    assert!(!seal.ends(&head, sum, len - SECTOR as u64));
    assert!(!seal.ends(&head, H128::default(), len));
    let behind = Seal {
        end: Place {
            now_ms: head.first.now_ms - 1,
            ..seal.end
        },
        ..seal
    };
    assert!(!behind.ends(&head, sum, len));
    let few = Seal {
        end: Place {
            pos: LogPos {
                seq: head.first.pos.seq + seal.entries - 1,
                ..seal.end.pos
            },
            ..seal.end
        },
        ..seal
    };
    assert!(!few.ends(&head, sum, len));
    // No entries, more than a sector each would fill, none between the
    // header and the seal, or entries off a sector: none end it, the
    // commits and the LSNs agreeing with each.
    let s64 = SECTOR as u64;
    let with = |entries: u64, lsn: u64| Seal {
        end: Place {
            pos: LogPos {
                lsn,
                seq: head.first.pos.seq + entries,
                ..seal.end.pos
            },
            ..seal.end
        },
        entries,
        ..seal
    };
    let fits = (len - 2 * s64) / s64;
    assert!(with(fits, seal.end.pos.lsn).ends(&head, sum, len));
    assert!(!with(0, seal.end.pos.lsn).ends(&head, sum, len));
    assert!(!with(fits + 1, seal.end.pos.lsn).ends(&head, sum, len));
    assert!(!with(1, head.first.pos.lsn).ends(&head, sum, 2 * s64));
    let odd = Header {
        first: Place {
            pos: LogPos {
                lsn: head.first.pos.lsn + 1,
                ..head.first.pos
            },
            ..head.first
        },
        ..head
    };
    assert!(!seal.ends(&odd, sum, len - 1));
    let mut trailing = sealed.clone();
    trailing.push(0);
    assert_eq!(read(&trailing).err(), Some(ArchiveError::Trailing));
    // Seeded mutations never panic.
    let mut rng = crate::sim::Rng::new(11);
    for _ in 0..300 {
        let mut m = sealed.clone();
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(m.len() as u64) as usize;
            m[i] = rng.next_u64() as u8;
        }
        let cut = rng.below(m.len() as u64 + 1) as usize;
        let _ = read(&m[..cut]);
    }
}

/// `e` moved to `lsn`, its first commit `seq` and its chain `prev`,
/// its checksum made again: an entry a crafted segment holds.
fn moved(e: &[u8], lsn: u64, seq: u64, prev: H128) -> Vec<u8> {
    let mut e = e.to_vec();
    let len = crate::log::verify(&e).unwrap().payload_len();
    e[24..32].copy_from_slice(&lsn.to_le_bytes());
    e[32..48].copy_from_slice(&prev.0);
    e[64..72].copy_from_slice(&seq.to_le_bytes());
    let sum = crate::log::entry_checksum(&e, len).unwrap();
    e[..16].copy_from_slice(&sum.0);
    e
}

/// Places and commits at the top of their range: a commit after the
/// last there is, an entry whose end would wrap past the last place,
/// and the seal a wrap would make verify, are refused, and nothing
/// panics.
#[test]
fn boundary_places_and_commits_are_refused() {
    let (_, entries) = some_entries();
    let e = &entries[1];
    let chain = H128([5; 16]);
    // The next commit after the last there is: it wraps to zero.
    let top = place(
        LogPos {
            lsn: 0,
            seq: u64::MAX,
            chain,
        },
        0,
    );
    let seg = crafted(top, &[moved(e, 0, 0, chain)], None);
    assert!(matches!(read(&seg), Err(ArchiveError::Malformed(_))));
    // An entry at the last sector: its end wraps.
    let last = u64::MAX - (SECTOR as u64 - 1);
    let at = place(
        LogPos {
            lsn: last,
            seq: 5,
            chain,
        },
        0,
    );
    let entry = moved(e, last, 6, chain);
    let wrapped = Seal {
        end: place(
            LogPos {
                lsn: last.wrapping_add(entry.len() as u64),
                seq: 6,
                chain: H128(entry[..16].try_into().unwrap()),
            },
            0,
        ),
        entries: 1,
        header: H128::default(),
    };
    let seg = crafted(at, std::slice::from_ref(&entry), Some(wrapped));
    assert!(matches!(read(&seg), Err(ArchiveError::Malformed(_))));
    assert!(crate::log::verify(&entry).is_none());
}

/// A segment's header carries format 1, the one its reader takes; a
/// header of any other format word does not decode, however its
/// checksum reads.
#[test]
fn a_segment_header_is_format_one() {
    let (first, entries) = some_entries();
    let sealed = segment(first, &entries);
    assert_eq!(&sealed[24..28], &1u32.to_le_bytes());
    let head: [u8; SECTOR] = sealed[..SECTOR].try_into().unwrap();
    assert!(Header::decode(&head).is_some());
    for format in [0u32, 2, 3] {
        let mut other = head;
        other[24..28].copy_from_slice(&format.to_le_bytes());
        let sum = H128::of(&other[16..]);
        other[..16].copy_from_slice(&sum.0);
        assert_eq!(Header::decode(&other), None, "format {format}");
    }
}

#[test]
fn the_archive_header_reads_back_and_refuses_damage() {
    let h = ArchiveHeader {
        store_id: [1; 16],
        store_epoch: [2; 16],
        start: place(
            LogPos {
                lsn: 8192,
                seq: 7,
                chain: H128([3; 16]),
            },
            -4,
        ),
    };
    let mut b = [0u8; SECTOR];
    h.encode(&mut b);
    assert_eq!(ArchiveHeader::decode(&b), Some(h));
    assert_eq!(Header::decode(&b), None, "not a segment's");
    for i in (0..SECTOR).step_by(7) {
        let mut bad = b;
        bad[i] ^= 1;
        assert_eq!(ArchiveHeader::decode(&bad), None, "byte {i}");
    }
    let off = ArchiveHeader {
        start: place(
            LogPos {
                lsn: 100,
                ..h.start.pos
            },
            0,
        ),
        ..h
    };
    off.encode(&mut b);
    assert_eq!(ArchiveHeader::decode(&b), None, "off a sector");
}

#[test]
fn names_round_trip() {
    let n = archive::segment_name(0x1234);
    assert_eq!(std::str::from_utf8(&n).unwrap(), "seg-0000000000001234");
    assert_eq!(archive::parse_segment_name(&n), Some(0x1234));
    assert_eq!(archive::parse_segment_name(b"seg-x"), None);
    assert_eq!(archive::parse_segment_name(b"seg-000000000000123G"), None);
    let id = sha256(b"x");
    let b = archive::blob_name(&id);
    assert_eq!(archive::parse_blob_name(&b), Some(id));
    let mut upper = b;
    upper[6] = b'A';
    assert_eq!(archive::parse_blob_name(&upper), None);
    let d = archive::epoch_name(&[0xab; 16], &[0x01; 16]);
    assert_eq!(
        std::str::from_utf8(&d).unwrap(),
        "abababababababababababababababab-01010101010101010101010101010101"
    );
}
