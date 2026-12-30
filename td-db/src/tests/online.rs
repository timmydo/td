//! Online growth (DESIGN.md §6, §16 "Growth"): the engine's growth
//! state, its triggers, pacing, backoff and wait, the revocation rule
//! under a hold, and the sync gate between a slice and uploads.

use crate::blob::{BlobChange, Ticket};
use crate::btree::OP_BLOCKS;
use crate::cache::Cache;
use crate::checksum::sha256;
use crate::db::{need_tag, Db, DbConfig, Need, Sweep, SLICE_BLOCKS};
use crate::engine::{
    Engine, Grow, GrowState, Outcome, Request, TxnRequest, Why, BACKOFF_MAX_NS, BACKOFF_MIN_NS,
    TAIL_WAIT_NS,
};
use crate::error::{Error, BUSY_LOG_FULL, BUSY_SPACE_WAIT};
use crate::freeset::{FreeSet, Layout};
use crate::growth_tests::{commit, opts, restart, verified, SIZE, SLICE, TREE};
use crate::io::{Clock, IoError, Storage};
use crate::layout::BLOCK64;
use crate::log::Op;
use crate::pace::GROW_WAIT_NS;
use crate::sim::{Fate, SimClock, SimStorage};
use crate::store::CreateOptions;
use crate::txn::Ops;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use std::sync::{Mutex, MutexGuard, PoisonError};

/// The store's blocks.
const BLOCKS: u64 = SIZE / BLOCK64;
const MS: u64 = 1_000_000;

/// How a test's `Db` grows.
#[derive(Clone, Copy)]
struct Growth {
    max: u64,
    step: u64,
    below: u64,
    tail: bool,
    slice: u64,
    layout: Layout,
}

const GROWS: Growth = Growth {
    max: 4096,
    step: SLICE,
    below: 0,
    tail: false,
    slice: SLICE,
    layout: Layout::REAL,
};

fn gdb<S: Storage + Copy>(
    s: S,
    clock: &SimClock,
    g: Growth,
    expect: Option<u64>,
) -> Db<S, &SimClock> {
    let config = DbConfig {
        max_blocks: g.max,
        expect_blocks: expect,
        grow_step: g.step,
        grow_below: g.below,
        tail: g.tail,
        ..DbConfig::default()
    };
    Db::new(Cache::small(s, 256).unwrap(), clock, &config)
        .unwrap()
        .with_slice(g.slice)
        .with_layout(g.layout)
}

/// A blob of `blocks` blocks, its bytes a function of `seed`.
fn blob(blocks: u64, seed: u8) -> Vec<u8> {
    (0..blocks * BLOCK64)
        .map(|i| (i as u8).wrapping_mul(31) ^ seed)
        .collect()
}

fn upload<'d, S: Storage, C: Clock>(
    d: &'d Db<S, C>,
    data: &[u8],
) -> Result<Ticket<'d, S, C>, Error> {
    let mut u = d.begin_upload(data.len() as u64, &sha256(data), 60_000)?;
    for part in data.chunks(1 << 16) {
        u.write(part)?;
    }
    u.end()
}

fn link<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, t: Ticket<'_, S, C>) {
    let o = commit(e, &[], &[BlobChange::Add(t.add())]);
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

fn new_tree<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>) {
    let o = commit(
        e,
        &[Op::TreeNew {
            tree: TREE,
            kind: 0,
        }],
        &[],
    );
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

/// A row of 3,000 bytes: two to a leaf.
fn put_row<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, i: u32, tag: u8) -> Outcome {
    let k = i.to_be_bytes();
    let v = [tag; 3000];
    commit(
        e,
        &[Op::Put {
            tree: TREE,
            key: &k,
            value: &v,
        }],
        &[],
    )
}

/// Delete rows `from..to` in one transaction.
fn del_rows<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, from: u32, to: u32) {
    let keys: Vec<[u8; 4]> = (from..to).map(u32::to_be_bytes).collect();
    let ops: Vec<Op<'_>> = keys
        .iter()
        .map(|k| Op::Delete { tree: TREE, key: k })
        .collect();
    let o = commit(e, &ops, &[]);
    assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
}

/// Put rows from 0, a checkpoint before each so no release waits,
/// until one is refused: the rows put and the refusal.
fn fill_rows<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>) -> (u32, Outcome) {
    let mut i = 0;
    loop {
        e.checkpoint().unwrap();
        match put_row(e, i, 1) {
            Outcome::Committed(_) => i += 1,
            o => return (i, o),
        }
    }
}

fn available<S: Storage + Copy, C: Clock>(e: &Engine<'_, S, C>) -> u64 {
    e.free_set().unwrap().available()
}

/// A writer's passes, as the server's loop makes them: the growth's
/// step, then a checkpoint when due, until the growth is idle and
/// nothing is due. The steps it took.
fn drive<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>) -> Vec<Grow> {
    let mut seen = Vec::new();
    for _ in 0..10_000 {
        let g = e.grow_step().unwrap();
        seen.push(g);
        let due = e.needs_checkpoint();
        if due {
            e.checkpoint().unwrap();
        }
        if g == Grow::Idle && e.grow_state() == GrowState::Idle && !due {
            return seen;
        }
    }
    let last = &seen[seen.len() - 5..];
    panic!("the growth did not settle: {last:?}, {:?}", e.grow_state());
}

/// Fill slices, publishing none, until the storage has `blocks`.
fn fill_past<C: Clock>(e: &mut Engine<'_, &SimStorage, C>, s: &SimStorage, blocks: u64) {
    while s.size().unwrap() / BLOCK64 < blocks {
        assert_eq!(e.grow_step(), Ok(Grow::Slice));
    }
}

fn started(g: Grow) -> (u64, u64, Why) {
    match g {
        Grow::Started { from, target, why } => (from, target, why),
        g => panic!("no growth started: {g:?}"),
    }
}

/// Review M1: an upload larger than the room of a store above its
/// threshold is refused `Space`; the next step starts a growth of at
/// least what it lacked, and the same upload then succeeds. None with
/// no step configured or at the maximum.
#[test]
fn a_refused_upload_starts_a_growth_that_lets_it_pass() {
    let data = blob(400, 1);
    for (max, step, grows) in [(4096, SLICE, true), (4096, 0, false), (0, SLICE, false)] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let g = Growth { max, step, ..GROWS };
        let d = gdb(&s, &clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        assert_eq!(upload(&d, &data).err(), Some(Error::Space));
        let first = e.grow_step().unwrap();
        if !grows {
            assert_eq!(first, Grow::Idle);
            assert_eq!(e.superblock().block_count, BLOCKS);
            continue;
        }
        let (from, target, why) = started(first);
        assert_eq!((from, why), (BLOCKS, Why::Need));
        // More than the threshold's growth: what it lacked, which the
        // engine reports for the caller's log line.
        assert!(target > BLOCKS + SLICE, "{target}");
        let lacked = e.lacked().unwrap();
        assert!(!lacked.waited && lacked.blocks > 0, "{lacked:?}");
        assert!(target - from >= lacked.blocks, "{lacked:?} {target}");
        drive(&mut e);
        assert_eq!(e.superblock().block_count, target);
        let t = upload(&d, &data).unwrap();
        link(&mut e, t);
        assert_eq!(s.stats().unwrap().unpreallocated_writes, 0);
    }
}

/// Reserve the whole highest free run.
pub(crate) fn reserve_highest(free: &mut FreeSet) -> Range<u64> {
    let mut end = free.blocks();
    while free.is_busy(end - 1) {
        end -= 1;
    }
    let mut first = end - 1;
    while !free.is_busy(first - 1) {
        first -= 1;
    }
    free.reserve_run(first, u32::try_from(end - first).unwrap())
        .unwrap();
    first..end
}

/// Hold every second free block, so that an upload finds only runs of
/// one, but leave `top` blocks free at the grid's end.
fn scatter<S: Storage + Copy, C: Clock>(d: &Db<S, C>, top: u64) {
    let mut free = d.free_set().unwrap();
    let highest = reserve_highest(&mut free);
    let (first, end) = (highest.start, highest.end - top);
    if top > 0 {
        free.unreserve(end, u32::try_from(top).unwrap()).unwrap();
    }
    for block in (first..end - 1).step_by(2) {
        free.unreserve(block, 1).unwrap();
    }
}

/// An upload that finds its blocks in too many runs starts a growth by
/// all of it, once, though the threshold asks for none; none with no step
/// configured or at the maximum, nor in an engine opened after it.
#[test]
fn an_upload_refused_for_scattered_blocks_starts_a_growth_that_holds_it() {
    let size = 2048;
    for (max, step, grows) in [(4096, SLICE, true), (4096, 0, false), (size, SLICE, false)] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let d = gdb(&s, &clock, Growth { max, step, ..GROWS }, None);
        let mut options = opts();
        options.size = size * BLOCK64;
        let mut e = Engine::create(&d, &options).unwrap();
        scatter(&d, 0);
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        let data = blob(100, 7);
        assert_eq!(upload(&d, &data).err(), Some(Error::Space));
        assert!(d.scattered_recorded() && !d.need_recorded());
        let first = e.grow_step().unwrap();
        assert!(!d.scattered_recorded());
        if !grows {
            assert_eq!(first, Grow::Idle);
            continue;
        }
        let (from, target, why) = started(first);
        assert_eq!((from, why), (size, Why::Scattered));
        assert!(target >= from + 100, "{target}");
        drive(&mut e);
        assert_eq!(e.superblock().block_count, target);
        let t = upload(&d, &data).unwrap();
        link(&mut e, t);
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        assert_eq!(e.superblock().block_count, target);

        scatter(&d, 0);
        assert_eq!(upload(&d, &data).err(), Some(Error::Space));
        drop(e);
        assert!(!d.scattered_recorded());
    }
}

/// What a test saw while uploads were sent again and again.
struct Seen {
    growths: usize,
    /// Targets raised while a growth filled.
    raises: usize,
    /// Refusals while a growth filled.
    refused: usize,
    /// Blocks uploaded meanwhile, one an upload, given up or not.
    small: u64,
    /// Uploads not stored.
    left: usize,
}

/// Send each of `wants` before every pass of the writer until all are
/// stored, or for `passes`, with `small` uploads of one block before and
/// after every step: every second one is given up again.
fn insist<S: Storage + Copy, C: Clock>(
    d: &Db<S, C>,
    e: &mut Engine<'_, S, C>,
    wants: &[Vec<u8>],
    small: usize,
    passes: u32,
) -> Seen {
    let mut left: Vec<_> = wants.iter().map(|w| (w, sha256(w))).collect();
    let mut seen = Seen {
        growths: 0,
        raises: 0,
        refused: 0,
        small: 0,
        left: 0,
    };
    let mut target = 0;
    let mut one = vec![0u8; BLOCK64 as usize];
    let mut others = |e: &mut Engine<'_, S, C>, seen: &mut Seen| {
        let mut tickets = Vec::new();
        for _ in 0..small {
            // Unlike any other of this store: its size and commits only rise.
            let at = e.superblock().block_count << 32 | seen.small;
            one[..8].copy_from_slice(&at.to_le_bytes());
            one[8..16].copy_from_slice(&e.commit_seq().to_le_bytes());
            if let Ok(t) = upload(d, &one) {
                tickets.push(t);
                seen.small += 1;
            }
        }
        for t in tickets.into_iter().step_by(2) {
            link(e, t);
        }
    };
    for _ in 0..passes {
        left.retain(
            |(data, digest)| match d.begin_upload(data.len() as u64, digest, 60_000) {
                Ok(mut u) => {
                    for part in data.chunks(1 << 16) {
                        u.write(part).unwrap();
                    }
                    let t = u.end().unwrap();
                    link(e, t);
                    false
                }
                Err(err) => {
                    assert!(
                        matches!(err, Error::Space | Error::Busy(BUSY_SPACE_WAIT)),
                        "{err:?}"
                    );
                    let filling = matches!(e.grow_state(), GrowState::Filling { .. });
                    seen.refused += usize::from(filling);
                    true
                }
            },
        );
        if left.is_empty() {
            break;
        }
        others(e, &mut seen);
        if let Grow::Started { target: t, .. } = e.grow_step().unwrap() {
            seen.growths += 1;
            target = t;
        }
        if let GrowState::Filling { target: t } = e.grow_state() {
            seen.raises += usize::from(t != target);
            target = t;
        }
        others(e, &mut seen);
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
        }
    }
    drive(e);
    seen.left = left.len();
    seen
}

/// The blocks of an upload as large to [`WIDE`]s slices as one of 20 MiB is
/// to those of a store as shipped.
const LARGE: u64 = (5 << 20) / BLOCK64;

/// Room for several of them.
const WIDE: Growth = Growth {
    max: 12_000,
    slice: 256,
    step: 256,
    ..GROWS
};

/// A store simulated here is held twice, up to 100 MiB each, and a test
/// binary has a limit (`td-builder run-capped`): one at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A store of `size` blocks whose free ones lie in runs of one, but for
/// `top` at its end; what [`insist`] sees there, and the blocks it grew.
fn insisted(
    g: Growth,
    (size, top): (u64, u64),
    sizes: &[u64],
    small: usize,
    passes: u32,
) -> (Seen, u64) {
    let _alone = alone();
    let s = SimStorage::new(0, (g.max + 64) * BLOCK64, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, g, None);
    let mut options = opts();
    options.size = size * BLOCK64;
    let mut e = Engine::create(&d, &options).unwrap();
    scatter(&d, top);
    let wants: Vec<Vec<u8>> = sizes.iter().zip(1..).map(|(b, i)| blob(*b, i)).collect();
    let seen = insist(&d, &mut e, &wants, small, passes);
    (seen, e.superblock().block_count - size)
}

/// Whether `grown` blocks are what the bound allows scattered uploads
/// (DESIGN.md §16, "Growth") of at most `large` blocks each, `stored` of
/// them and others meanwhile.
fn bounded(g: Growth, large: u64, stored: u64, grown: u64) -> bool {
    let window = 64 * g.slice;
    let beside = 2 * large + g.slice + g.layout.need(g.max);
    grown * (window - large) <= (stored + beside) * window
}

/// An upload sent again after every slice asks for nothing more while the
/// growth for it goes on: one growth, its target never raised.
#[test]
fn an_upload_sent_again_during_its_growth_asks_for_no_more() {
    for top in [0, 250] {
        let (seen, grown) = insisted(WIDE, (4096, top), &[LARGE], 0, 1000);
        assert_eq!((seen.left, seen.growths, seen.raises), (0, 1, 0), "{top}");
        assert!(seen.refused > 1, "refused {} times", seen.refused);
        let most = (LARGE + WIDE.layout.need(WIDE.max)).next_multiple_of(WIDE.slice);
        assert!((LARGE..=most).contains(&grown), "{top}: {grown}");
    }
}

/// Uploads of one block come between all steps, and take the top of
/// whatever is published, some to leave it in holes: a large upload is
/// stored all the same, and one of an eighth of 64 slices, which 64 MiB
/// are in a store as shipped.
#[test]
fn small_uploads_in_between_do_not_multiply_a_growth() {
    let small = Growth {
        slice: SLICE,
        step: SLICE,
        ..WIDE
    };
    for (g, blocks) in [(WIDE, LARGE), (small, SLICE * 5 / 2), (small, 8 * SLICE)] {
        for others in [1, 6] {
            let (seen, grown) = insisted(g, (4096, 0), &[blocks], others, 2000);
            assert_eq!(seen.left, 0, "{blocks}, {others}");
            assert!(seen.small > 1 && seen.refused > 1);
            assert!(
                bounded(g, blocks, blocks + seen.small, grown),
                "{blocks}, {others}: grown {grown}, {} small",
                seen.small
            );
        }
    }
}

/// Between a growth's end and the upload sent again, others cut the top of
/// it into more holes than an upload has runs: they do not hide what is
/// free below them, and the store grows once more at most.
#[test]
fn holes_at_the_top_of_a_growth_do_not_hide_what_lies_below() {
    let _alone = alone();
    let size = 4096;
    let blocks = 5 * WIDE.slice - 30;
    let s = SimStorage::new(0, (WIDE.max + 64) * BLOCK64, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, WIDE, None);
    let mut options = opts();
    options.size = size * BLOCK64;
    let mut e = Engine::create(&d, &options).unwrap();
    scatter(&d, 0);
    let data = blob(blocks, 1);
    let mut others = 0;
    let stored = loop {
        match upload(&d, &data) {
            Ok(t) => break t,
            Err(err) => assert_eq!(err, Error::Space),
        }
        let grown = e.superblock().block_count - size;
        assert!(
            bounded(WIDE, blocks, others, grown + blocks),
            "{grown} for {others}"
        );
        let (_, _, why) = started(e.grow_step().unwrap());
        assert_eq!(why, Why::Scattered);
        drive(&mut e);
        let mut free = d.free_set().unwrap();
        let top = free.blocks() - 128;
        free.reserve_run(top, 128).unwrap();
        for block in (top..free.blocks()).step_by(2) {
            free.unreserve(block, 1).unwrap();
        }
        others += 128;
    };
    link(&mut e, stored);
    assert_eq!(others, 256);
}

/// An upload refused once more while its growth waits for the checkpoint
/// that publishes it starts no other: it is granted after the checkpoint.
#[test]
fn an_upload_refused_before_its_growth_is_published_starts_no_other() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut options = opts();
    options.size = 16 << 20;
    let mut e = Engine::create(&d, &options).unwrap();
    scatter(&d, 0);
    let data = blob(100, 7);
    assert_eq!(upload(&d, &data).err(), Some(Error::Space));
    let (_, target, _) = started(e.grow_step().unwrap());
    // It waits for these blocks, though it lacks none, and is told once
    // they are there.
    assert!(e.holds_need());
    while e.grow_step().unwrap() != Grow::Filled {
        assert_eq!(e.take_turn(), Ok(false));
    }
    assert!(e.superblock().block_count < target);

    assert_eq!(upload(&d, &data).err(), Some(Error::Space));
    assert!(d.scattered_recorded());
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().block_count, target);
    assert_eq!(e.take_turn(), Ok(true));
    assert_eq!((e.take_turn(), e.holds_need()), (Ok(false), false));
    let t = upload(&d, &data).unwrap();
    link(&mut e, t);
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    // One refused after it is not forgotten.
    scatter(&d, 0);
    assert_eq!(upload(&d, &data).err(), Some(Error::Space));
    e.checkpoint().unwrap();
    assert_eq!(started(e.grow_step().unwrap()).2, Why::Scattered);
}

/// Over and over, uploads that find only scattered blocks, with others of
/// one block between all steps, half of them given up in some rounds, grow
/// a store by no more than the bound says after any round, also at half of
/// 64 slices.
#[test]
fn scattered_uploads_grow_a_store_by_little_more_than_they_store() {
    let _alone = alone();
    let size = 6144;
    for (large, rounds) in [(65, 100), (4 * 64, 20)] {
        let g = Growth {
            max: 16_000,
            slice: 8,
            step: 8,
            ..GROWS
        };
        let s = SimStorage::new(0, (g.max + 64) * BLOCK64, 1).unwrap();
        let clock = SimClock::new(1_000);
        let d = gdb(&s, &clock, g, None);
        let mut options = opts();
        options.size = size * BLOCK64;
        let mut e = Engine::create(&d, &options).unwrap();
        scatter(&d, 0);
        let (mut stored, mut growths) = (0, 0);
        for round in 0..rounds {
            let mut data = blob(large, 1);
            data[..4].copy_from_slice(&u32::to_le_bytes(round));
            let others = [0, 1, 2][round as usize % 3];
            let seen = insist(&d, &mut e, &[data], others, 1000);
            assert_eq!(seen.left, 0, "round {round}");
            stored += large + seen.small;
            growths += seen.growths;
            let grown = e.superblock().block_count - size;
            assert!(
                bounded(g, large, stored, grown),
                "{large}, round {round}: {grown} for {stored}"
            );
        }
        assert!(growths >= rounds as usize / 4, "{growths}");
    }
}

/// An upload of more than 64 slices less a block each may find no 64 runs
/// that hold it however far the store grows, while others come between all
/// steps: it is stored once they pause, and the store keeps its maximum.
#[test]
fn an_upload_of_more_than_64_slices_waits_for_a_pause() {
    let _alone = alone();
    let g = Growth {
        slice: 8,
        step: 8,
        ..WIDE
    };
    let blocks = 64 * 7 + 1;
    let s = SimStorage::new(0, (g.max + 64) * BLOCK64, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, g, None);
    let mut options = opts();
    options.size = 4096 * BLOCK64;
    let mut e = Engine::create(&d, &options).unwrap();
    scatter(&d, 0);
    let data = [blob(blocks, 1)];
    let seen = insist(&d, &mut e, &data, 1, 500);
    assert!(seen.small > 500);
    assert_eq!(seen.left, 1);
    assert_eq!(insist(&d, &mut e, &data, 0, 500).left, 0);
}

/// Near its maximum the store grows to it at most, and an upload that
/// finds no room even there is refused without end, not the others.
#[test]
fn an_upload_too_large_for_the_maximum_leaves_the_store_usable() {
    for (over, fits) in [(1024 + 256, true), (512, false)] {
        let g = Growth {
            max: 4096 + over,
            slice: 128,
            step: 128,
            ..GROWS
        };
        let (seen, grown) = insisted(g, (4096, 0), &[1024], 1, 300);
        assert_eq!(seen.left, usize::from(!fits), "{over}");
        assert!(grown <= over, "{over}: {grown}");
        assert!(seen.growths <= 2 && seen.small >= 2, "{}", seen.growths);
    }
}

/// Several large uploads refused at once share the growth for the
/// largest, and those that find its room taken ask again.
#[test]
fn several_uploads_refused_together_are_all_stored_within_the_bound() {
    let sizes = [LARGE, 400, LARGE, 260];
    for small in [0, 1, 6] {
        let (seen, grown) = insisted(WIDE, (4096, 0), &sizes, small, 1000);

        assert_eq!(seen.left, 0);
        let stored = sizes.iter().sum::<u64>() + seen.small;
        assert!(bounded(WIDE, LARGE, stored, grown), "{grown} for {stored}");
    }
}

/// A larger upload refused while the growth for a smaller one fills
/// changes nothing of it, and starts its own when sent again afterwards.
#[test]
fn a_larger_upload_refused_during_a_growth_asks_again_after_it() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut options = opts();
    options.size = 16 << 20;
    let mut e = Engine::create(&d, &options).unwrap();
    scatter(&d, 0);
    let (little, large) = (blob(65, 1), blob(400, 2));
    assert_eq!(upload(&d, &little).err(), Some(Error::Space));
    let (_, target, why) = started(e.grow_step().unwrap());
    assert_eq!(why, Why::Scattered);
    assert_eq!(upload(&d, &large).err(), Some(Error::Space));
    drive(&mut e);
    assert_eq!(e.superblock().block_count, target);
    assert!(!d.scattered_recorded());
    assert_eq!(upload(&d, &large).err(), Some(Error::Space));
    let (from, larger, why) = started(e.grow_step().unwrap());
    assert_eq!((from, why), (target, Why::Scattered));
    assert!(larger >= from + 400);
    drive(&mut e);
    assert_eq!(e.superblock().block_count, larger);
    for data in [large, little] {
        let t = upload(&d, &data).unwrap();
        link(&mut e, t);
    }
}

/// A transaction refused for blocks is served as without any scattered
/// upload: first, when both wait for the step, and by a higher target,
/// when the growth for the upload already fills.
#[test]
fn a_transaction_refused_beside_a_scattered_upload_is_served_as_ever() {
    for filling in [false, true] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let d = gdb(&s, &clock, GROWS, None);
        let mut options = opts();
        options.size = 8 << 20;
        let mut e = Engine::create(&d, &options).unwrap();
        new_tree(&mut e);
        // Blobs of one block as far as they go, then every second removed.
        let mut every = Vec::new();
        for i in 0u32.. {
            let mut one = blob(1, 9);
            one[..4].copy_from_slice(&i.to_le_bytes());
            let Ok(t) = upload(&d, &one) else { break };
            link(&mut e, t);
            e.checkpoint().unwrap();
            every.push(sha256(&one));
        }
        d.take_need().unwrap();
        for id in every.iter().step_by(2) {
            let o = commit(&mut e, &[], &[BlobChange::Remove(*id)]);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            e.checkpoint().unwrap();
        }
        // Rows take the lowest blocks, until only single ones are left.
        let mut row = 1000;
        let data = blob(100, 3);
        while d.begin_upload(100 * BLOCK64, &sha256(&data), 1000).is_ok() {
            assert!(matches!(put_row(&mut e, row, 1), Outcome::Committed(_)));
            e.checkpoint().unwrap();
            row += 1;
        }
        assert!(d.scattered_recorded() && !d.need_recorded());
        let mut at = 0;
        if filling {
            let (_, target, why) = started(e.grow_step().unwrap());
            assert_eq!(why, Why::Scattered);
            at = target;
        }
        while available(&e) >= e.space_reserve() + 45 {
            assert!(matches!(put_row(&mut e, row, 1), Outcome::Committed(_)));
            e.checkpoint().unwrap();
            row += 1;
        }
        let refusal = big_puts(&mut e, 0);
        assert_eq!(refusal, Outcome::Rejected(Error::Space));
        let g = e.grow_step().unwrap();
        if filling {
            assert!(matches!(e.grow_state(), GrowState::Filling { target } if target > at));
        } else {
            assert_eq!(started(g).2, Why::Need);
        }
        let steps = drive(&mut e);
        assert!(!steps.iter().any(|g| matches!(g, Grow::Started { .. })));
        assert!(matches!(big_puts(&mut e, 0), Outcome::Committed(_)));
        assert_eq!(insist(&d, &mut e, &[data], 0, 1000).left, 0);
    }
}

/// The same for a transaction refused `Space`; a refusal `Busy("space
/// awaits a checkpoint")` starts none at once, and none after a
/// checkpoint that meets its need.
#[test]
fn a_refused_transaction_starts_a_growth_and_a_met_need_none() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let (rows, o) = fill_rows(&mut e);
    assert_eq!(o, Outcome::Rejected(Error::Space));
    let (_, target, why) = started(e.grow_step().unwrap());
    assert_eq!(why, Why::Need);
    assert!(target >= BLOCKS + e.least_growth());
    drive(&mut e);
    assert_eq!(e.superblock().block_count, target);
    assert!(matches!(put_row(&mut e, rows, 1), Outcome::Committed(_)));

    // Nearly full still, then most rows deleted: the next puts wait
    // for the checkpoint that reclaims them, which meets their need.
    let rows = fill_to(&mut e, rows + 1, 40);
    del_rows(&mut e, 0, rows * 3 / 4);
    let o = big_puts(&mut e, rows);
    assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT)));
    let held = e.held_need().unwrap();
    assert!(held.1 && !held.2, "{held:?}");
    let size = e.superblock().block_count;
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    e.checkpoint().unwrap();
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    assert_eq!(e.held_need(), None);
    assert_eq!(e.superblock().block_count, size);
    assert!(matches!(big_puts(&mut e, rows), Outcome::Committed(_)));
}

/// A hundred puts of 3,900 bytes in one transaction, from row `from`:
/// more than a nearly full store has.
fn big_puts<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, from: u32) -> Outcome {
    let big = [9u8; 3900];
    let keys: Vec<[u8; 4]> = (from..from + 100).map(u32::to_be_bytes).collect();
    let puts: Vec<Op<'_>> = keys
        .iter()
        .map(|k| Op::Put {
            tree: TREE,
            key: k,
            value: &big,
        })
        .collect();
    commit(e, &puts, &[])
}

/// Review 3, M-A: with a second writer committing deletes under a plain
/// snapshot while inserts are told to wait for a checkpoint, the
/// inserts' need stays unmet: the store grows at the first step after
/// the first checkpoint that follows the need, whatever that checkpoint
/// reclaimed.
#[test]
fn a_waiting_need_a_checkpoint_does_not_meet_grows_the_store() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let rows = fill_to(&mut e, 0, 40);
    // The second writer's deletes under a snapshot: their releases
    // pinned, so the threshold, which counts them free, does not fire.
    let pin = d.snapshot().unwrap();
    del_rows(&mut e, 0, rows / 2);
    let o = big_puts(&mut e, rows);
    assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT)));
    let size = e.superblock().block_count;
    // Not before a checkpoint.
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    del_rows(&mut e, rows / 2, rows / 2 + 4);
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    e.checkpoint().unwrap();
    let (from, target, why) = started(e.grow_step().unwrap());
    assert_eq!((from, why), (size, Why::Need));
    drive(&mut e);
    assert_eq!(e.superblock().block_count, target);
    assert!(matches!(big_puts(&mut e, rows), Outcome::Committed(_)));
    drop(pin);
}

/// Put rows from `from` until the free blocks are under `under` plus
/// twice the reserve, none refused: the row after the last.
fn fill_to<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, from: u32, under: u64) -> u32 {
    let mut i = from;
    while available(e) >= 2 * e.space_reserve() + under {
        e.checkpoint().unwrap();
        assert!(matches!(put_row(e, i, 1), Outcome::Committed(_)));
        i += 1;
    }
    e.checkpoint().unwrap();
    i
}

/// Rewrite rows `0..rows` under a hold until the free blocks are under
/// twice the reserve: the releases pinned, the room the threshold reads
/// unchanged.
fn churn<S: Storage + Copy, C: Clock>(e: &mut Engine<'_, S, C>, rows: u32) {
    let mut i = 0;
    while available(e) >= 2 * e.space_reserve() {
        assert!(matches!(put_row(e, i % rows, 3), Outcome::Committed(_)));
        i += 1;
    }
}

/// Review 2, M-2: a store driven under a hold to where today's rule
/// revokes takes one checkpoint, then grows by the shortfall, and the
/// hold reads its checkpoint throughout. At the maximum, with no step,
/// waiting, or when the step is never called (review 3, L-7: after that
/// one checkpoint), the hold is revoked as today.
#[test]
fn a_pin_grows_the_store_before_it_revokes() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Grows,
        AtMax,
        NoStep,
        Waiting,
        NeverStepped,
    }
    for case in [
        Case::Grows,
        Case::AtMax,
        Case::NoStep,
        Case::Waiting,
        Case::NeverStepped,
    ] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let g = match case {
            Case::AtMax => Growth { max: 0, ..GROWS },
            Case::NoStep => Growth { step: 0, ..GROWS },
            _ => GROWS,
        };
        let d = gdb(&s, &clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        new_tree(&mut e);
        let rows = fill_to(&mut e, 0, 40);
        let (hold, sb) = e.hold(60_000).unwrap();
        churn(&mut e, rows);
        if case == Case::Waiting {
            // A slice refused for space: waiting.
            s.set_capacity(SIZE).unwrap();
            e.grow_to(BLOCKS + SLICE).unwrap();
            assert!(matches!(e.grow_step(), Ok(Grow::NoSpace { .. })));
        }
        if case != Case::NeverStepped && case != Case::Waiting {
            assert_eq!(e.grow_step(), Ok(Grow::Idle), "{case:?}");
        }
        assert!(e.needs_checkpoint());
        if case != Case::Grows && case != Case::NeverStepped {
            assert!(hold.revoked_for_space(), "{case:?}");
            continue;
        }
        assert!(hold.valid(), "{case:?}");
        e.checkpoint().unwrap();
        if case == Case::NeverStepped {
            assert!(e.needs_checkpoint());
            assert!(hold.revoked_for_space());
            assert_eq!(e.grow_state(), GrowState::Idle);
            continue;
        }
        let (from, target, why) = started(e.grow_step().unwrap());
        assert_eq!((from, why), (BLOCKS, Why::Need));
        // One growth of the shortfall, not a step's.
        assert!(target <= BLOCKS + 3 * SLICE, "{target}");
        // A commit under space pressure while it fills revokes nothing.
        assert!(matches!(e.grow_state(), GrowState::Filling { .. }));
        assert!(available(&e) < 2 * e.space_reserve());
        assert!(matches!(put_row(&mut e, 0, 3), Outcome::Committed(_)));
        e.needs_checkpoint();
        assert!(hold.valid());
        for _ in 0..1000 {
            let g = e.grow_step().unwrap();
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
            assert!(hold.valid());
            if g == Grow::Filled {
                break;
            }
        }
        while e.superblock().block_count < target {
            assert!(e.needs_checkpoint());
            e.checkpoint().unwrap();
        }
        assert!(available(&e) >= 2 * e.space_reserve());
        assert!(!e.needs_checkpoint() || hold.valid());
        assert!(hold.valid());
        assert_eq!(hold.commit_seq(), sb.commit_seq);
        drop(hold);
    }
}

/// Review 3, L-3 and review 2, L-2: needs whose shortfall falls either
/// side of a slice's edge and of a bitmap page's end, on grids where
/// the reserve is a sixteenth, with and without a hold: the request
/// passes after its one growth, the publish's own pages counted.
#[test]
fn the_target_fits_at_a_slice_edge() {
    let layout = Layout::SCALED;
    let g = Growth {
        max: layout.max_blocks(),
        step: 8,
        slice: 8,
        layout,
        ..GROWS
    };
    for held in [false, true] {
        for blocks in (190..206).chain(740..756) {
            let s = SimStorage::new(0, 64 << 20, 1).unwrap();
            let clock = SimClock::new(1_000);
            let d = gdb(&s, &clock, g, None);
            let mut e = Engine::create(&d, &opts()).unwrap();
            let hold = held.then(|| e.hold(60_000).unwrap());
            let data = blob(blocks, blocks as u8);
            assert_eq!(upload(&d, &data).err(), Some(Error::Space), "{blocks}");
            let (_, target, why) = started(e.grow_step().unwrap());
            assert_eq!(why, Why::Need);
            assert_eq!(target % 8, 0);
            drive(&mut e);
            assert_eq!(e.superblock().block_count, target, "{blocks}");
            match upload(&d, &data) {
                Ok(t) => link(&mut e, t),
                Err(err) => panic!("{blocks} blocks at {target}: {err:?}"),
            }
            drop(hold);
        }
    }
}

/// Review M5: slices start small and rise to the largest on a disk that
/// writes them in time, paced by their own duration, never closer; a
/// refused slice waits 1 s doubling to 60 s, then resumes the same
/// target, small again, and a slice that succeeds resets the wait. What
/// was filled before the refusal is published.
#[test]
fn slices_are_paced_and_refusals_back_off() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    s.set_extend_cost(MS);
    let clock = s.clock();
    let d = gdb(&s, clock, Growth { step: 0, ..GROWS }, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let target = BLOCKS + 8 * SLICE;
    assert!(matches!(e.grow_to(target), Ok(Grow::Started { .. })));
    let mut filled = BLOCKS;
    for slice in [1, 4, 16, SLICE, SLICE] {
        let t0 = clock.monotonic_ns();
        assert_eq!(e.grow_step(), Ok(Grow::Slice));
        let end = clock.monotonic_ns();
        assert_eq!(end - t0, slice * MS);
        assert_eq!(e.grow_due_ns(), Some(end + slice * MS));
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        clock.advance_ns(slice * MS - 1);
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        clock.advance_ns(1);
        filled += slice;
    }
    // The filesystem full past them.
    s.set_capacity(filled * BLOCK64).unwrap();
    let mut want = BACKOFF_MIN_NS;
    for _ in 0..9 {
        match e.grow_step().unwrap() {
            Grow::NoSpace {
                filled: f,
                target: t,
                retry_ns,
            } => {
                assert_eq!((f, t, retry_ns), (filled, target, want));
            }
            g => panic!("{g:?}"),
        }
        assert!(
            matches!(e.grow_state(), GrowState::Waiting { target: Some(t), .. } if t == target)
        );
        // What was filled is published meanwhile.
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
        }
        assert_eq!(e.superblock().block_count, filled);
        let until = e.grow_due_ns().unwrap();
        clock.advance_ns(until - clock.monotonic_ns() - 1);
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        clock.advance_ns(1);
        assert_eq!(e.grow_step(), Ok(Grow::Resumed));
        want = (want * 2).min(BACKOFF_MAX_NS);
    }
    assert_eq!(want, BACKOFF_MAX_NS);
    // Room again: the same target, and the wait reset.
    s.set_capacity(64 << 20).unwrap();
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    s.set_capacity((filled + 1) * BLOCK64).unwrap();
    clock.advance_ns(MS);
    assert!(matches!(
        e.grow_step(),
        Ok(Grow::NoSpace { retry_ns, .. }) if retry_ns == BACKOFF_MIN_NS
    ));
    s.set_capacity(64 << 20).unwrap();
    s.set_extend_cost(0);
    clock.advance_ns(BACKOFF_MIN_NS);
    drive(&mut e);
    assert_eq!(e.superblock().block_count, target);
}

/// While a request refused for space waits for the room, the pause after
/// a slice is an eighth of the slice's time, not all of it, and whole
/// again once the published blocks meet the need.
#[test]
fn a_request_that_waits_for_the_room_shortens_the_pauses() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    s.set_extend_cost(MS);
    let clock = s.clock();
    let d = gdb(&s, clock, Growth { step: 0, ..GROWS }, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    e.grow_to(BLOCKS + 32 * SLICE).unwrap();
    let mut whole = Vec::new();
    for round in 0..40 {
        let t0 = clock.monotonic_ns();
        assert_eq!(e.grow_step(), Ok(Grow::Slice));
        let end = clock.monotonic_ns();
        if round == 1 {
            let t = upload(&d, &blob(500, 9));
            assert_eq!(t.err(), Some(Error::Space));
            assert_eq!(e.grow_step(), Ok(Grow::Idle));
        }
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
            assert_eq!(e.grow_step(), Ok(Grow::Idle));
        }
        let due = e.grow_due_ns().unwrap();
        let took = end - t0;
        assert!(due == end + took || due == end + took / 8, "{took} {due}");
        whole.push(due == end + took);
        clock.advance_ns(due - clock.monotonic_ns());
        if round > 1 && due == end + took {
            break;
        }
    }
    assert!(whole.len() > 4, "{whole:?}");
    let short = whole.iter().filter(|w| !**w).count();
    assert_eq!(short, whole.len() - 2, "{whole:?}");
    assert_eq!((whole.first(), whole.last()), (Some(&true), Some(&true)));
    assert_eq!(e.held_need(), None);
    upload(&d, &blob(500, 9)).unwrap();
}

/// A request told to wait for a checkpoint shortens them too, before that
/// checkpoint: it may not give the room.
#[test]
fn a_request_that_waits_for_a_checkpoint_shortens_the_pauses() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    s.set_extend_cost(MS);
    let clock = s.clock();
    let d = gdb(&s, clock, Growth { step: 0, ..GROWS }, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let rows = fill_to(&mut e, 0, 40);
    del_rows(&mut e, 0, rows * 3 / 4);
    e.grow_to(BLOCKS + 32 * SLICE).unwrap();
    let t0 = clock.monotonic_ns();
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    let end = clock.monotonic_ns();
    assert_eq!(e.grow_due_ns(), Some(end + (end - t0)));
    let o = big_puts(&mut e, rows);
    assert_eq!(o, Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT)));
    let held = e.held_need().unwrap();
    assert!(held.1 && !held.2, "{held:?}");
    assert_eq!(e.grow_due_ns(), Some(end + (end - t0) / 8));
}

/// A disk whose every sync takes simulated time: a latency, and the
/// time of the bytes written since the last one.
struct Disk {
    inner: SimStorage,
    block_ns: u64,
    latency_ns: u64,
    /// Blocks written and not synced.
    dirty: AtomicU64,
    /// What the next extension takes besides, once.
    stall_ns: AtomicU64,
    /// The longest extension's time.
    longest_ns: AtomicU64,
}

impl Disk {
    /// A disk that writes `kb` KB/s and takes 5 ms a sync.
    fn new(kb: u64) -> Self {
        Self {
            inner: SimStorage::new(0, 128 << 20, 1).unwrap(),
            block_ns: BLOCK64 * 1_000_000 / kb,
            latency_ns: 5 * MS,
            dirty: AtomicU64::new(0),
            stall_ns: AtomicU64::new(0),
            longest_ns: AtomicU64::new(0),
        }
    }

    fn clock(&self) -> &SimClock {
        self.inner.clock()
    }

    /// The dirty blocks and `blocks` more are written and synced.
    fn written(&self, blocks: u64) -> u64 {
        let blocks = blocks + self.dirty.swap(0, Ordering::SeqCst);
        let ns = self.latency_ns + blocks * self.block_ns;
        self.clock().advance_ns(ns);
        ns
    }
}

impl Storage for Disk {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        let blocks = (buf.len() as u64).div_ceil(BLOCK64);
        self.dirty.fetch_add(blocks, Ordering::SeqCst);
        self.inner.write_at(buf, offset)
    }
    fn sync(&self) -> Result<(), IoError> {
        self.written(0);
        self.inner.sync()
    }
    fn size(&self) -> Result<u64, IoError> {
        self.inner.size()
    }
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        let from = self.inner.size()?;
        self.inner.extend_to(new_size)?;
        let stall = self.stall_ns.swap(0, Ordering::SeqCst);
        self.clock().advance_ns(stall);
        let ns = stall + self.written((new_size - from) / BLOCK64);
        self.longest_ns.fetch_max(ns, Ordering::SeqCst);
        Ok(())
    }
}

/// Slices as served stores have them, up to 128 MiB, by the admin only.
const SERVED: Growth = Growth {
    max: 16_384,
    step: 0,
    below: 0,
    tail: false,
    slice: SLICE_BLOCKS,
    layout: Layout::REAL,
};

/// A client that commits a row every 200 ms beside a growth of `slices`
/// largest slices on `disk`, whose fourth slice stalls for `stall` ns.
/// A pass is the server's: the growth's step, a due checkpoint, then the
/// commits that came meanwhile. The longest a commit waited for its
/// answer, and how long the growth took, both in ns.
fn commits_beside(disk: &Disk, slices: u64, stall: u64) -> (u64, u64) {
    const EVERY: u64 = 200 * MS;
    let clock = disk.clock();
    let d = gdb(disk, clock, SERVED, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    disk.longest_ns.store(0, Ordering::SeqCst);
    let began = clock.monotonic_ns();
    let target = BLOCKS + slices * SLICE_BLOCKS;
    e.grow_to(target).unwrap();
    let (mut next, mut longest, mut took, mut steps, mut row) = (began, 0, 0, 0, 0);
    while clock.monotonic_ns() - began < 10_000 * MS || e.superblock().block_count < target {
        let due = e.grow_due_ns().map_or(next, |g| g.min(next));
        clock.advance_ns(due.saturating_sub(clock.monotonic_ns()));
        if steps == 3 {
            disk.stall_ns.store(stall, Ordering::SeqCst);
        }
        match e.grow_step().unwrap() {
            Grow::Slice => steps += 1,
            Grow::Filled => took = clock.monotonic_ns() - began,
            _ => {}
        }
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
        }
        while next <= clock.monotonic_ns() {
            match put_row(&mut e, row % 64, 1) {
                Outcome::Committed(_) => {}
                // Sent again after the checkpoint it waits for.
                Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT)) => break,
                o => panic!("{o:?}"),
            }
            longest = longest.max(clock.monotonic_ns() - next);
            (next, row) = (next + EVERY, row + 1);
        }
    }
    (longest, took)
}

/// On a disk of any speed td is likely to meet, a commit waits behind a
/// growth's bytes at most `GROW_WAIT_NS`, from the first slice on, and
/// the growth still has two fifths of the disk.
#[test]
fn a_slow_disk_holds_no_commit_behind_a_slice_longer_than_the_wait() {
    for kb in [1_000, 2_000, 4_000, 8_000, 100_000] {
        let still = commits_beside(&Disk::new(kb), 0, 0).0;
        let disk = Disk::new(kb);
        let (longest, took) = commits_beside(&disk, 6, 0);
        let slice = disk.longest_ns.load(Ordering::SeqCst);
        println!("{kb} KB/s: {still} still, {longest} beside {slice}, filled in {took}");
        assert!(slice <= GROW_WAIT_NS, "{kb} KB/s: a slice of {slice} ns");
        assert!(
            longest <= still + GROW_WAIT_NS,
            "{kb} KB/s: {longest} ns beside a growth, {still} without"
        );
        let bytes = 6 * SLICE_BLOCKS * disk.block_ns;
        assert!(
            took <= bytes * 5 / 2 + 1_000 * MS,
            "{kb} KB/s: {took} ns for {bytes}"
        );
    }
}

/// One sync that stalls for 16 s costs the growth that, and at most the
/// wait and a few small slices more.
#[test]
fn a_stalled_sync_does_not_slow_a_growth_for_long() {
    for kb in [2_000, 100_000] {
        let (_, even) = commits_beside(&Disk::new(kb), 6, 0);
        let (_, stalled) = commits_beside(&Disk::new(kb), 6, 16_000 * MS);
        println!("{kb} KB/s: {even} even, {stalled} stalled");
        assert!(stalled <= even + 20_000 * MS, "{kb} KB/s: {even} {stalled}");
    }
}

/// A client that commits a row every 200 ms, as soon as the writer is
/// free.
struct Client {
    next: u64,
    row: u32,
    /// The longest a commit waited for its answer, in ns.
    longest: u64,
}

impl Client {
    const EVERY: u64 = 200 * MS;

    fn new(clock: &SimClock) -> Self {
        Self {
            next: clock.monotonic_ns(),
            row: 0,
            longest: 0,
        }
    }

    /// The commits that came until now.
    fn catch_up(&mut self, e: &mut Engine<'_, &Disk, &SimClock>, clock: &SimClock) {
        while self.next <= clock.monotonic_ns() {
            let o = put_row(e, self.row % 64, 1);
            assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
            self.longest = self.longest.max(clock.monotonic_ns() - self.next);
            (self.next, self.row) = (self.next + Self::EVERY, self.row + 1);
        }
    }

    /// `ns` pass with nothing but the client's commits.
    fn pass(&mut self, e: &mut Engine<'_, &Disk, &SimClock>, clock: &SimClock, ns: u64) {
        let end = clock.monotonic_ns() + ns;
        while self.next < end {
            clock.advance_ns(self.next.saturating_sub(clock.monotonic_ns()));
            self.catch_up(e, clock);
        }
        clock.advance_ns(end.saturating_sub(clock.monotonic_ns()));
    }
}

/// A store with room for what these tests write, on `disk`.
fn roomy(cache: usize, disk: &Disk) -> Db<&Disk, &SimClock> {
    let cache = Cache::small(disk, cache).unwrap();
    Db::new(cache, disk.clock(), &DbConfig::default()).unwrap()
}

fn roomy_opts() -> CreateOptions {
    CreateOptions {
        size: 112 << 20,
        log_bytes: 24 << 20,
        ..opts()
    }
}

/// A mail of 25 MB is synced in parts beside commits on a slow disk: none
/// waits longer for them than for a growth's slice, no frame of the upload
/// longer than for one part, and the upload takes little more than its
/// bytes' time.
#[test]
fn a_large_upload_holds_no_commit_longer_than_the_wait() {
    for kb in [1_000, 2_000, 8_000, 100_000] {
        let disk = Disk::new(kb);
        let clock = disk.clock();
        let d = roomy(256, &disk);
        let mut e = Engine::create(&d, &roomy_opts()).unwrap();
        new_tree(&mut e);
        let mut client = Client::new(clock);
        client.pass(&mut e, clock, 1_000 * MS);
        let still = client.longest;
        let data = blob(25_000_000 / BLOCK64, 7);
        let began = clock.monotonic_ns();
        let mut u = d
            .begin_upload(data.len() as u64, &sha256(&data), 600_000)
            .unwrap();
        let mut frame = 0;
        for part in data.chunks(1 << 16) {
            let sent = clock.monotonic_ns();
            u.write(part).unwrap();
            frame = frame.max(clock.monotonic_ns() - sent);
            client.catch_up(&mut e, clock);
        }
        let sent = clock.monotonic_ns();
        let t = u.end().unwrap();
        let end = clock.monotonic_ns() - sent;
        client.catch_up(&mut e, clock);
        let took = clock.monotonic_ns() - began;
        link(&mut e, t);
        let longest = client.longest;
        println!("{kb} KB/s: {still} still, {longest} beside, frame {frame}, end {end}, {took}");
        assert!(
            longest <= still + GROW_WAIT_NS,
            "{kb} KB/s: {longest} ns beside an upload, {still} without"
        );
        assert!(frame.max(end) <= GROW_WAIT_NS, "{kb} KB/s: {frame} {end}");
        let bytes = data.len() as u64 / BLOCK64 * disk.block_ns;
        assert!(
            took <= bytes * 5 / 4 + 1_000 * MS,
            "{kb} KB/s: {took} ns for {bytes}"
        );
    }
}

/// The checkpoint that a minute makes due has 14 MiB of pages to write:
/// they are written in parts beside commits, of which none waits longer
/// than for a growth's slice, and the checkpoint has at most a part left.
#[test]
fn a_large_checkpoint_holds_no_commit_longer_than_the_wait() {
    const LEAVES: u32 = 1_800;
    for kb in [1_000, 2_000, 8_000, 100_000] {
        let disk = Disk::new(kb);
        let clock = disk.clock();
        let d = roomy(4_096, &disk);
        let mut e = Engine::create(&d, &roomy_opts()).unwrap();
        new_tree(&mut e);
        // Every leaf anew, twice: made, and changed after a checkpoint.
        let mut fill = |step: usize, len: usize| {
            for from in (0..2 * LEAVES).step_by(40) {
                let keys: Vec<[u8; 4]> = (from..from + 40)
                    .step_by(step)
                    .map(u32::to_be_bytes)
                    .collect();
                let value = vec![1; len];
                let puts: Vec<Op<'_>> = keys
                    .iter()
                    .map(|key| Op::Put {
                        tree: TREE,
                        key,
                        value: &value,
                    })
                    .collect();
                let o = commit(&mut e, &puts, &[]);
                assert!(matches!(o, Outcome::Committed(_)), "{o:?}");
                if step == 1 {
                    e.checkpoint().unwrap();
                }
            }
        };
        fill(1, 3_000);
        fill(2, 1_000);
        let dirty = d.cache().dirty() as u64;
        assert!(dirty * BLOCK64 >= 14 << 20, "{dirty} pages");
        clock.advance_ns(60_000 * MS);
        let mut client = Client::new(clock);
        assert!(e.needs_checkpoint() && e.may_write_first());
        let began = clock.monotonic_ns();
        let (mut sweep, mut parts) = (Sweep::default(), 0);
        while let Some(pause) = d.write_part(&mut sweep).unwrap() {
            parts += 1;
            client.catch_up(&mut e, clock);
            client.pass(&mut e, clock, pause);
        }
        client.catch_up(&mut e, clock);
        let last = clock.monotonic_ns();
        e.checkpoint().unwrap();
        let last = clock.monotonic_ns() - last;
        client.catch_up(&mut e, clock);
        let took = clock.monotonic_ns() - began;
        let longest = client.longest;
        println!("{kb} KB/s: {longest} beside {parts} parts and {last}, {took} in all");
        assert!(longest <= GROW_WAIT_NS * 5 / 4, "{kb} KB/s: {longest} ns");
        assert!(last <= GROW_WAIT_NS, "{kb} KB/s: the checkpoint {last} ns");
        let bytes = dirty * disk.block_ns;
        assert!(
            took <= bytes * 3 / 2 + 1_000 * MS,
            "{kb} KB/s: {took} ns for {bytes}"
        );
        assert!(!e.needs_checkpoint());
    }
}

/// Uploads one after another as fast as a slow disk takes them, each
/// sent once and, refused for space, held as the server holds it: asked
/// again only when the engine says so.
/// The growth can always still give it room, and does: a client that
/// never asks twice is not refused. It makes that room without its whole
/// pauses, so all take little more than their bytes twice, once as the
/// growth's zeros.
#[test]
fn growth_keeps_up_with_a_fast_client_on_a_slow_disk() {
    for kb in [1_000, 2_000, 8_000, 100_000] {
        let disk = Disk::new(kb);
        let clock = disk.clock();
        let g = Growth {
            step: SLICE_BLOCKS,
            ..SERVED
        };
        let d = gdb(&disk, clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        let began = clock.monotonic_ns();
        let (mut stored, mut asked, mut longest) = (0, 0, 0);
        let (mut held, mut turn) = (None, true);
        while stored < 48 {
            if turn {
                asked += 1;
                match upload(&d, &blob(128, stored)) {
                    Ok(t) => {
                        link(&mut e, t);
                        stored += 1;
                        if let Some(since) = held.take() {
                            longest = longest.max(clock.monotonic_ns() - since);
                        }
                    }
                    Err(Error::Space | Error::Busy(BUSY_SPACE_WAIT)) => {
                        held = held.or(Some(clock.monotonic_ns()));
                    }
                    Err(err) => panic!("{err:?}"),
                }
            }
            e.grow_step().unwrap();
            if e.needs_checkpoint() {
                e.checkpoint().unwrap();
            }
            turn = e.take_turn().unwrap() || held.is_none();
            if !turn {
                assert!(e.gives_room(), "{kb} KB/s: upload {stored} refused");
                let now = clock.monotonic_ns();
                let due = e.grow_due_ns().unwrap_or(now);
                clock.advance_ns(due.saturating_sub(now).clamp(MS, 100 * MS));
            }
        }
        let took = clock.monotonic_ns() - began;
        let bytes = 48 * 128 * disk.block_ns;
        println!("{kb} KB/s: {took} ns for {bytes}, asked {asked}, held {longest} at most");
        // The least growth, which is a largest slice, must be filled to
        // be published, beside a pause of an eighth.
        let room = SLICE_BLOCKS * disk.block_ns;
        assert!(
            longest <= room * 5 / 4 + 1_000 * MS,
            "{kb} KB/s: held {longest} ns, {room} for the room"
        );
        assert!(
            took <= bytes * 5 / 2 + 3_000 * MS,
            "{kb} KB/s: {took} ns for {bytes}"
        );
    }
}

/// Two uploads refused for space, one much larger, held as the server
/// holds them: they ask again only when a checkpoint gave blocks, though
/// the writer passes far more often. While the growth waits for its
/// filesystem each has its refusal, and its client sends it anew after a
/// second. In the end nothing is held for them.
#[test]
fn refused_uploads_ask_again_only_when_one_may_go_on() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = s.clock();
    let d = gdb(&s, clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    s.set_capacity(SIZE + SLICE * BLOCK64).unwrap();
    let mut waiting = vec![blob(300, 4), blob(900, 5)];
    let (mut turn, mut turns, mut passes, mut publishes) = (true, 0, 0, 0);
    let mut anew = None;
    while !waiting.is_empty() {
        if turn || anew == Some(passes) {
            anew = None;
            waiting.retain(|data| match upload(&d, data) {
                Ok(t) => {
                    link(&mut e, t);
                    false
                }
                Err(err) => {
                    assert!(matches!(err, Error::Space | Error::Busy(BUSY_SPACE_WAIT)));
                    true
                }
            });
        }
        let size = e.superblock().block_count;
        e.grow_step().unwrap();
        if e.needs_checkpoint() {
            e.checkpoint().unwrap();
            publishes += u32::from(e.superblock().block_count != size || e.reclaimed() > 0);
        }
        turn = e.take_turn().unwrap();
        turns += u32::from(turn);
        // Told once, and not again while nothing changes.
        assert_eq!(e.take_turn(), Ok(false));
        if !e.gives_room() {
            assert!(!e.holds_need());
            anew = anew.or(Some(passes + 50));
        }
        passes += 1;
        if passes == 50 {
            assert_eq!((turns, publishes), (0, 0));
            s.set_capacity(64 << 20).unwrap();
        }
        assert!(passes < 5_000, "{:?}", e.grow_state());
        clock.advance_ms(20);
    }
    println!("{passes} passes, {publishes} publishes, {turns} turns");
    assert!(turns >= 1 && turns <= publishes, "{turns} {publishes}");
    drive(&mut e);
    e.take_turn().unwrap();
    assert!(!e.holds_need());
}

/// A growth that goes on after its filesystem refused it, or the admin's
/// on a store with no step, is paced for nobody: whoever was refused for
/// room before has had that answer.
#[test]
fn a_growth_that_goes_on_is_paced_for_nobody() {
    for step in [SLICE, 0] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        s.set_extend_cost(MS);
        let clock = s.clock();
        let d = gdb(&s, clock, Growth { step, ..GROWS }, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        s.set_capacity(SIZE).unwrap();
        let refused = upload(&d, &blob(500, 9)).err();
        assert_eq!(refused, Some(Error::Space));
        let mut steps = 0;
        while e.gives_room() {
            e.grow_step().unwrap();
            steps += 1;
            assert!(steps < 10);
        }
        e.grow_step().unwrap();
        assert_eq!(
            (e.take_turn(), e.holds_need()),
            (Ok(false), false),
            "{step}"
        );
        s.set_capacity(64 << 20).unwrap();
        e.grow_to(BLOCKS + 8 * SLICE).unwrap();
        let t0 = clock.monotonic_ns().max(e.grow_due_ns().unwrap());
        clock.advance_ns(t0 - clock.monotonic_ns());
        assert_eq!(e.grow_step(), Ok(Grow::Slice));
        let end = clock.monotonic_ns();
        assert_eq!(e.grow_due_ns(), Some(end + (end - t0)), "{step}");
    }
}

/// Of two uploads of one blob, one is refused as a checkpoint gives room
/// and notes its need after it, and the other is granted before the
/// engine took that need, which is then forgotten. The first is told to
/// ask again, as nothing is kept for it.
#[test]
fn a_need_forgotten_untaken_tells_the_others_of_it() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = s.clock();
    let d = gdb(&s, clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let data = blob(100, 4);
    let need = Need {
        from: need_tag(&sha256(&data)),
        ..Need::whole(5_000)
    };
    d.record_need(need, 0).unwrap();
    let ticket = upload(&d, &data).unwrap();
    assert!(!d.need_recorded());
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    assert_eq!(e.take_turn(), Ok(true));
    assert!(!e.holds_need());
    drop(ticket);
}

/// A write told to wait for a checkpoint while a snapshot pins all that
/// one could give back: one is due all the same, once, and after it the
/// store grows, though nothing else would make one due for a minute.
#[test]
fn a_need_that_a_snapshot_pins_is_judged_at_once() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let rows = fill_to(&mut e, 0, 120);
    let pin = d.snapshot().unwrap();
    e.checkpoint().unwrap();
    e.checkpoint().unwrap();
    del_rows(&mut e, 0, rows / 2);
    let mut next = rows;
    let refused = loop {
        match big_puts(&mut e, next) {
            Outcome::Committed(_) => next += 100,
            Outcome::Rejected(Error::Busy(BUSY_LOG_FULL)) => e.checkpoint().unwrap(),
            o => break o,
        }
    };
    assert_eq!(refused, Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT)));
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    assert!(e.needs_checkpoint());
    e.checkpoint().unwrap();
    assert_eq!(e.take_turn(), Ok(false));
    assert!(!e.needs_checkpoint());
    let (_, _, why) = started(e.grow_step().unwrap());
    assert_eq!(why, Why::Need);
    drive(&mut e);
    assert_eq!(e.take_turn(), Ok(true));
    assert!(matches!(big_puts(&mut e, next), Outcome::Committed(_)));
    drop(pin);
}

/// Review M3 and review 2, L-4, L-9: a start that finds a tail waits
/// 60 s before any automatic growth, whatever the triggers, then grows;
/// `grow_to` ends the wait. No wait without a tail, nor for an engine
/// that cannot grow; a wait that ends with no target is idle.
#[test]
fn a_tail_starts_growth_in_a_wait() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = s.clock();
    {
        let d = gdb(&s, clock, GROWS, None);
        Engine::create(&d, &opts()).unwrap();
    }
    let data = blob(400, 2);
    for g in [
        Growth {
            tail: true,
            ..GROWS
        },
        Growth {
            tail: true,
            step: 0,
            ..GROWS
        },
        Growth {
            tail: true,
            max: 0,
            ..GROWS
        },
        GROWS,
    ] {
        // A tail past the count.
        let size = s.size().unwrap();
        s.extend_to(size + 10 * BLOCK64).unwrap();
        s.crash_with(|_| Fate::Keep).unwrap();
        assert_eq!(restart(&s) * BLOCK64, size);
        let d = gdb(&s, clock, g, Some(size / BLOCK64));
        let (mut e, _) = Engine::open(&d).unwrap();
        let waits = g.tail && g.step != 0 && g.max != 0;
        let now = clock.monotonic_ns();
        if !waits {
            assert_eq!(e.grow_state(), GrowState::Idle);
            continue;
        }
        assert_eq!(
            e.grow_state(),
            GrowState::Waiting {
                target: None,
                until_ns: now + TAIL_WAIT_NS
            }
        );
        assert_eq!(upload(&d, &data).err(), Some(Error::Space));
        for _ in 0..59 {
            assert_eq!(e.grow_step(), Ok(Grow::Idle));
            clock.advance_ms(1_000);
        }
        clock.advance_ms(999);
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        clock.advance_ms(1);
        let (_, target, why) = started(e.grow_step().unwrap());
        assert_eq!(why, Why::Need);
        drive(&mut e);
        assert_eq!(e.superblock().block_count, target);
        assert_eq!(s.stats().unwrap().unpreallocated_writes, 0);
    }
    verified(&s);
    // A wait that ends with nothing to do is idle; `grow_to` ends one.
    s.extend_to((s.size().unwrap() / BLOCK64 + 10) * BLOCK64)
        .unwrap();
    s.crash_with(|_| Fate::Keep).unwrap();
    let count = restart(&s);
    let d = gdb(
        &s,
        clock,
        Growth {
            tail: true,
            ..GROWS
        },
        Some(count),
    );
    let (mut e, _) = Engine::open(&d).unwrap();
    clock.advance_ns(TAIL_WAIT_NS);
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    assert_eq!(e.grow_state(), GrowState::Idle);
    drop(e);
    drop(d);
    let d = gdb(
        &s,
        clock,
        Growth {
            tail: true,
            ..GROWS
        },
        Some(count),
    );
    let (mut e, _) = Engine::open(&d).unwrap();
    assert!(matches!(e.grow_state(), GrowState::Waiting { .. }));
    let (_, _, why) = started(e.grow_to(count + SLICE).unwrap());
    assert_eq!(why, Why::Admin);
    drive(&mut e);
    assert_eq!(e.superblock().block_count, count + SLICE);
}

/// A disk that fails every slice's sync: each restart finds a tail and
/// waits, so attempts come at most once a simulated minute however
/// many restarts there are.
#[test]
fn a_failing_fill_is_tried_once_a_minute_across_restarts() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = s.clock();
    {
        let d = gdb(&s, clock, GROWS, None);
        Engine::create(&d, &opts()).unwrap();
    }
    let data = blob(400, 3);
    let mut attempts: Vec<u64> = Vec::new();
    for round in 0..4 {
        let count = restart(&s);
        // What an earlier round's failed slice left: the one before it,
        // synced, past the count.
        let tail = s.file_len().unwrap() > count * BLOCK64;
        assert_eq!(tail, round > 0);
        let d = gdb(&s, clock, Growth { tail, ..GROWS }, Some(count));
        let (mut e, _) = Engine::open(&d).unwrap();
        assert_eq!(upload(&d, &data).err(), Some(Error::Space));
        // One slice synced, the next one's sync failing: what the first
        // wrote stays as a tail.
        loop {
            match e.grow_step() {
                Ok(Grow::Idle) => clock.advance_ms(500),
                Ok(Grow::Started { .. }) => attempts.push(clock.monotonic_ns()),
                Ok(Grow::Slice) => s.fail_next_sync().unwrap(),
                Ok(g) => panic!("{g:?}"),
                Err(_) => break,
            }
        }
        assert!(e.failed());
        drop(e);
        drop(d);
        s.crash_with(|_| Fate::Keep).unwrap();
    }
    for w in attempts.windows(2) {
        assert!(w[1] - w[0] >= TAIL_WAIT_NS, "{attempts:?}");
    }
    assert_eq!(attempts.len(), 4);
}

/// Review 2, L-1 and review 3, L-4: a need met by the growth it started
/// or by one filling starts no second growth; a larger need during a
/// fill raises its target; one read while waiting is judged when the
/// wait ends; a new engine on the same `Db` starts with no need.
#[test]
fn a_stale_need_starts_no_growth() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = s.clock();
    let d = gdb(&s, clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    let small = blob(300, 4);
    assert_eq!(upload(&d, &small).err(), Some(Error::Space));
    let (_, target, _) = started(e.grow_step().unwrap());
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    // Refused again during the fill: kept, met by the publish.
    assert_eq!(upload(&d, &small).err(), Some(Error::Space));
    let steps = drive(&mut e);
    assert!(!steps.iter().any(|g| matches!(g, Grow::Started { .. })));
    assert_eq!(e.superblock().block_count, target);
    assert_eq!(e.held_need(), None);
    link(&mut e, upload(&d, &small).unwrap());

    // A larger need during a fill raises its target.
    let large = blob(600, 5);
    assert_eq!(upload(&d, &large).err(), Some(Error::Space));
    let (_, first, _) = started(e.grow_step().unwrap());
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    let larger = blob(900, 6);
    assert_eq!(upload(&d, &larger).err(), Some(Error::Space));
    assert!(matches!(e.grow_step(), Ok(Grow::Slice | Grow::Filled)));
    let GrowState::Filling { target: raised } = e.grow_state() else {
        panic!("{:?}", e.grow_state());
    };
    assert!(raised > first, "{raised} {first}");
    drive(&mut e);
    assert_eq!(e.superblock().block_count, raised);
    link(&mut e, upload(&d, &larger).unwrap());

    // A need read while waiting is judged when the wait ends.
    let size = e.superblock().block_count;
    s.set_capacity((size + SLICE) * BLOCK64).unwrap();
    e.grow_to(size + 2 * SLICE).unwrap();
    while e.grow_step() == Ok(Grow::Slice) {}
    assert!(matches!(
        e.grow_state(),
        GrowState::Waiting {
            target: Some(_),
            ..
        }
    ));
    let huge = blob(size + 500, 7);
    assert_eq!(upload(&d, &huge).err(), Some(Error::Space));
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    assert!(e.held_need().is_some());
    s.set_capacity(64 << 20).unwrap();
    clock.advance_ns(BACKOFF_MIN_NS);
    assert_eq!(e.grow_step(), Ok(Grow::Resumed));
    let _ = e.grow_step().unwrap();
    let GrowState::Filling { target: judged } = e.grow_state() else {
        panic!("{:?}", e.grow_state());
    };
    assert!(judged > size + 2 * SLICE, "{judged}");

    // A new engine on the same `Db` inherits no need.
    assert_eq!(upload(&d, &huge).err(), Some(Error::Space));
    drop(e);
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.held_need(), None);
    assert_eq!(e.grow_state(), GrowState::Idle);
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
}

/// Review 2, L-3: `max_blocks` raised on a store with fewer free blocks
/// than the new floor: it opens and checkpoints, refuses guarded
/// writes, deletes among them, grows by the least growth and then
/// accepts them. Lowered, the floor falls.
#[test]
fn the_maximum_raised_across_a_restart_grows_the_store() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let fixed = Growth {
        max: 0,
        step: 0,
        ..GROWS
    };
    let rows = {
        let d = gdb(&s, &clock, fixed, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        new_tree(&mut e);
        let (rows, _) = fill_rows(&mut e);
        e.checkpoint().unwrap();
        rows
    };
    s.crash_with(|_| Fate::Keep).unwrap();
    // A maximum whose floor is 248 blocks: about 120 GiB.
    let max = 16_000_000;
    let raised = Growth {
        max,
        step: 1,
        ..GROWS
    };
    let d = gdb(&s, &clock, raised, Some(restart(&s)));
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.checkpoint_need(), Layout::REAL.need(max));
    assert!(available(&e) < e.checkpoint_need());
    e.checkpoint().unwrap();
    let key = 0u32.to_be_bytes();
    let delete = [Op::Delete {
        tree: TREE,
        key: &key,
    }];
    assert_eq!(
        commit(&mut e, &delete, &[]),
        Outcome::Rejected(Error::Space)
    );
    let (_, target, _) = started(e.grow_step().unwrap());
    assert_eq!(target, BLOCKS + e.least_growth());
    drive(&mut e);
    // The threshold may add more: the raised floor leaves little room.
    assert!(e.superblock().block_count >= target);
    assert!(matches!(
        commit(&mut e, &delete, &[]),
        Outcome::Committed(_)
    ));
    assert!(matches!(put_row(&mut e, rows, 1), Outcome::Committed(_)));
    drop(e);
    drop(d);
    s.crash_with(|_| Fate::Keep).unwrap();
    let count = restart(&s);
    let d = gdb(&s, &clock, fixed, Some(count));
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.checkpoint_need(), Layout::REAL.need(count));
    assert!(matches!(
        put_row(&mut e, rows + 1, 1),
        Outcome::Committed(_)
    ));
}

/// Review 2, L-8 and review 3, L-5: an engine opened again in one
/// process after growths, with blocks filled and unpublished and a
/// lower maximum than what was filled: on the same `Db` and on a new
/// `Db` over the same storage it finds what was filled, on new storage
/// over the same disk the count; idle, with the new maximum's floor.
#[test]
fn an_engine_opened_again_in_one_process_is_idle() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let d = gdb(&s, &clock, GROWS, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    assert!(matches!(put_row(&mut e, 0, 1), Outcome::Committed(_)));
    e.grow_to(BLOCKS + 4 * SLICE).unwrap();
    drive(&mut e);
    e.grow_to(BLOCKS + 8 * SLICE).unwrap();
    fill_past(&mut e, &s, BLOCKS + 5 * SLICE);
    let filled = s.size().unwrap() / BLOCK64;
    drop(e);
    // The same `Db`.
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.grow_state(), GrowState::Idle);
    assert_eq!(e.superblock().block_count, filled);
    assert!(matches!(put_row(&mut e, 1, 1), Outcome::Committed(_)));
    e.grow_to(BLOCKS + 8 * SLICE).unwrap();
    fill_past(&mut e, &s, filled + SLICE);
    drop(e);
    drop(d);
    // A new `Db` on the same storage, its maximum under what is filled.
    let filled = s.size().unwrap() / BLOCK64;
    let low = Growth { max: 0, ..GROWS };
    let d = gdb(&s, &clock, low, None);
    let (mut e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.grow_state(), GrowState::Idle);
    assert_eq!(e.max_blocks(), filled);
    assert_eq!(e.checkpoint_need(), Layout::REAL.need(filled));
    assert_eq!(e.superblock().block_count, filled);
    e.grow_to(filled).unwrap();
    drop(e);
    drop(d);
    // New storage over the same disk: the count, what lies past a tail.
    s.extend_to((filled + SLICE) * BLOCK64).unwrap();
    s.crash_with(|_| Fate::Keep).unwrap();
    let count = restart(&s);
    assert_eq!(count, filled);
    let d = gdb(&s, &clock, GROWS, Some(count));
    let (e, _) = Engine::open(&d).unwrap();
    assert_eq!(e.unpublished(), Ok(0));
    assert_eq!(e.grow_state(), GrowState::Idle);
    let snap = e.snapshot().unwrap();
    assert!(snap
        .get(TREE, &1u32.to_be_bytes(), |_| ())
        .unwrap()
        .is_some());
}

/// Growth to the maximum online allocates nothing: the reservation
/// allowance is exhausted after open.
#[test]
fn online_growth_allocates_nothing() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    let memory = crate::cache::tests::setup_budget();
    let config = DbConfig {
        max_blocks: 2048,
        grow_step: SLICE,
        ..DbConfig::default()
    };
    let d = Db::new(
        Cache::with_frames(&memory, &s, 256).unwrap(),
        &clock,
        &config,
    )
    .unwrap()
    .with_slice(SLICE);
    let mut e = Engine::create(&d, &opts()).unwrap();
    crate::cache::tests::exhaust_setup(&memory);
    assert_eq!(
        e.grow_to(2049),
        Err(Error::Invalid("a growth past the store's maximum"))
    );
    e.grow_to(2048).unwrap();
    drive(&mut e);
    assert_eq!(e.superblock().block_count, 2048);
    let t = upload(&d, &blob(1000, 8)).unwrap();
    link(&mut e, t);
}

/// Storage whose syncs, an extension's among them, fail once when
/// armed, and that counts any sync or extension the store makes after
/// one failed. A failed sync returns only after a while, so that a
/// slice outside the sync gate would run meanwhile; an extension takes
/// a while too, so that uploads run beside the fill.
struct Gate {
    inner: SimStorage,
    armed: AtomicBool,
    /// Only a sync takes the armed failure, not an extension's.
    sync_only: bool,
    failed: AtomicBool,
    after: AtomicU64,
    /// The largest size an extension reached.
    extended: AtomicU64,
}

impl Gate {
    fn fails(&self) -> bool {
        self.armed.swap(false, Ordering::SeqCst)
    }

    fn enter(&self) {
        if self.failed.load(Ordering::SeqCst) {
            self.after.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Storage for Gate {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        self.inner.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        self.inner.write_at(buf, offset)
    }
    fn sync(&self) -> Result<(), IoError> {
        self.enter();
        if self.fails() {
            self.inner.fail_next_sync()?;
        }
        let r = self.inner.sync();
        if r.is_err() {
            self.failed.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        r
    }
    fn size(&self) -> Result<u64, IoError> {
        self.inner.size()
    }
    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        self.enter();
        std::thread::sleep(std::time::Duration::from_micros(500));
        if !self.sync_only && self.fails() {
            self.inner.fail_next_sync()?;
        }
        let r = self.inner.extend_to(new_size);
        match r {
            Ok(()) => {
                self.extended.fetch_max(new_size, Ordering::SeqCst);
            }
            Err(_) => self.failed.store(true, Ordering::SeqCst),
        }
        r
    }
}

/// Review 2: the sync gate between a slice's sync and uploads' syncs on
/// other threads. Whichever thread's sync takes the one failure, the
/// store is failed before the gate opens: no sync or extension follows
/// it, no ticket is issued after it, and the block count never passes
/// what a successful extension covered. Each round arms the failure
/// only once an upload has been issued its ticket, so uploads race the
/// slices in every round, whatever the threads' timing; odd rounds give
/// it to a sync, an upload's while the writer fills, never to the
/// slice's own.
#[test]
fn a_failed_sync_fails_the_store_before_the_gate_opens() {
    for round in 0..12u64 {
        let gate = Gate {
            inner: SimStorage::new(0, 64 << 20, round).unwrap(),
            armed: AtomicBool::new(false),
            sync_only: round % 2 == 1,
            failed: AtomicBool::new(false),
            after: AtomicU64::new(0),
            extended: AtomicU64::new(SIZE),
        };
        let clock = SimClock::new(1_000);
        let g = Growth {
            max: 2048,
            slice: 8,
            ..GROWS
        };
        let d = gdb(&gate, &clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        e.grow_to(2048).unwrap();
        let tickets = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for t in 0..3u8 {
                let (d, tickets) = (&d, &tickets);
                scope.spawn(move || {
                    let data = blob(2, t);
                    for _ in 0..10_000 {
                        match upload(d, &data) {
                            Ok(ticket) => {
                                tickets.fetch_add(1, Ordering::SeqCst);
                                drop(ticket);
                            }
                            Err(Error::Failed | Error::Io(_)) => return,
                            Err(_) => {}
                        }
                    }
                });
            }
            let arm = scope.spawn(|| {
                let start = std::time::Instant::now();
                while tickets.load(Ordering::SeqCst) == 0
                    && start.elapsed() < std::time::Duration::from_secs(30)
                {
                    std::thread::yield_now();
                }
                let before = tickets.load(Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(round % 4));
                gate.armed.store(true, Ordering::SeqCst);
                before
            });
            // The writer: slices, and checkpoints once filled, until the
            // store fails.
            loop {
                let r = match e.grow_step() {
                    Ok(Grow::Idle | Grow::Filled) if e.grow_state() == GrowState::Idle => {
                        e.checkpoint()
                    }
                    r => r.map(drop),
                };
                if r.is_err() || d.failed() {
                    break;
                }
            }
            // Armed after a ticket: uploads ran beside the fill.
            assert!(arm.join().unwrap() > 0, "round {round}");
        });
        assert!(d.failed(), "round {round}");
        assert!(gate.failed.load(Ordering::SeqCst));
        assert_eq!(gate.after.load(Ordering::SeqCst), 0, "round {round}");
        let covered = gate.extended.load(Ordering::SeqCst);
        drop(e);
        drop(d);
        gate.inner.crash_with(|_| Fate::Keep).unwrap();
        let count = restart(&gate.inner);
        assert!(count * BLOCK64 <= covered, "round {round}");
    }
}

/// [`commit`] as a client with op id `id`, its receipt written.
fn commit_as<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    ops: &[Op<'_>],
    id: u8,
) -> Outcome {
    let program = Ops {
        ops,
        blobs: &[],
        result: &[],
    };
    let r = TxnRequest {
        role: 1,
        op_id: [id; 16],
        epoch: e.superblock().store_epoch,
        expires_ms: u64::try_from(e.db().clock().wall_ms()).unwrap() + 3_600_000,
        schema_version: 0,
        statements: &[],
        request: &[1],
        deadline_ns: u64::MAX,
        program: &program,
    };
    e.run_group(&[Request::Txn(r)]).unwrap().results()[0]
}

/// A hundred puts of 3,900 bytes from row `from`, as client `id`.
fn big_puts_as<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    from: u32,
    id: u8,
) -> Outcome {
    puts_as(e, from, id, 3900)
}

/// A hundred puts of `len` bytes from row `from`, as client `id`.
fn puts_as<S: Storage + Copy, C: Clock>(
    e: &mut Engine<'_, S, C>,
    from: u32,
    id: u8,
    len: usize,
) -> Outcome {
    let big = vec![9u8; len];
    let keys: Vec<[u8; 4]> = (from..from + 100).map(u32::to_be_bytes).collect();
    let puts: Vec<Op<'_>> = keys
        .iter()
        .map(|k| Op::Put {
            tree: TREE,
            key: k,
            value: &big,
        })
        .collect();
    commit_as(e, &puts, id)
}

/// Review 4, M1: a client retries its refused upload on every writer
/// pass while the growth it asked for fills under a hold. The hold
/// outlives the fill, its last part's publish and what follows,
/// whatever the upload's size, and the upload passes: in slices of the
/// least growth, and in slices under it, where a publish during the
/// fill, by the trigger or by any checkpoint (confirmation review, L1),
/// leaves the least growth to publish at its end.
#[test]
fn a_hold_outlives_a_fill_its_retries_ran_beside() {
    // (slice, blocks, a checkpoint on every pass)
    let cases = (10..140u64)
        .map(|k| (8, k, false))
        .chain((10..140u64).step_by(9).map(|k| (1, k, false)))
        .chain((10..140u64).step_by(3).map(|k| (1, k, true)));
    for (slice, k, forced) in cases {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let d = gdb(&s, &clock, Growth { slice, ..GROWS }, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        new_tree(&mut e);
        let rows = fill_to(&mut e, 0, 40);
        let (hold, _) = e.hold(60_000).unwrap();
        churn(&mut e, rows);
        let data = blob(k, k as u8);
        let mut passed = false;
        for pass in 0..1000 {
            passed |= upload(&d, &data).is_ok();
            let g = e.grow_step().unwrap();
            let due = e.needs_checkpoint();
            assert!(
                hold.valid(),
                "{k} blocks, slice {slice}, pass {pass}: {g:?}"
            );
            if due || forced {
                e.checkpoint().unwrap();
            }
            if passed && e.grow_state() == GrowState::Idle && !due {
                break;
            }
        }
        assert!(passed, "{k}");
        // Nothing filled left unpublished: no remainder stranded.
        assert_eq!(
            s.size().unwrap() / BLOCK64,
            e.superblock().block_count,
            "{k}, {slice}"
        );
        assert!(hold.valid(), "{k}");
    }
}

/// Review 4, M2: a transaction whose shortfall is many slices asks
/// for the ops after the one refused as well, and passes after its one
/// growth.
#[test]
fn a_transaction_short_by_slices_passes_after_one_growth() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    let clock = SimClock::new(1_000);
    // A step of a slice: the threshold's growth covers none of it.
    let g = Growth {
        step: 8,
        slice: 8,
        ..GROWS
    };
    let d = gdb(&s, &clock, g, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let rows = fill_to(&mut e, 0, 40);
    assert_eq!(big_puts(&mut e, rows), Outcome::Rejected(Error::Space));
    let (from, target, why) = started(e.grow_step().unwrap());
    assert_eq!(why, Why::Need);
    assert!(target - from > e.least_growth() + 8, "{from} {target}");
    let steps = drive(&mut e);
    assert!(!steps.iter().any(|g| matches!(g, Grow::Started { .. })));
    assert_eq!(e.superblock().block_count, target);
    assert!(matches!(big_puts(&mut e, rows), Outcome::Committed(_)));
}

/// Review 4, L1: a need whose request is served before the step
/// judges it starts no growth: a transaction told to wait that commits
/// when sent again, by its op id, and an upload granted, by its blob.
#[test]
fn a_served_need_starts_no_growth() {
    for upload_first in [false, true] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let d = gdb(&s, &clock, GROWS, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        new_tree(&mut e);
        let rows = fill_to(&mut e, 0, if upload_first { 160 } else { 40 });
        // Releases a checkpoint reclaims: the request waits for it.
        // An upload's, fewer than it takes, so that once granted the
        // free blocks are under its need again; room for its floor.
        del_rows(&mut e, 0, if upload_first { 10 } else { rows * 3 / 4 });
        let size = e.superblock().block_count;
        // Granted, held past the step.
        let mut ticket = None;
        if upload_first {
            // The first size refused, told to wait.
            let mut k = 1;
            let data = loop {
                let data = blob(k, 3);
                match upload(&d, &data) {
                    Ok(_) => k += 1,
                    Err(err) => {
                        assert_eq!(err, Error::Busy(BUSY_SPACE_WAIT));
                        break data;
                    }
                }
            };
            e.checkpoint().unwrap();
            assert!(e.held_need().is_some_and(|n| n.2));
            ticket = Some(upload(&d, &data).unwrap());
            assert!(available(&e) < e.held_need().unwrap().0);
        } else {
            assert_eq!(
                big_puts_as(&mut e, rows, 7),
                Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT))
            );
            e.checkpoint().unwrap();
            let need = e.held_need().unwrap();
            assert!(need.2);
            assert!(matches!(
                big_puts_as(&mut e, rows, 7),
                Outcome::Committed(_)
            ));
            assert!(available(&e) < need.0);
            assert_eq!(e.held_need(), None);
        }
        assert_eq!(e.grow_step(), Ok(Grow::Idle), "{upload_first}");
        assert_eq!(e.held_need(), None);
        assert_eq!(e.superblock().block_count, size);
        drop(ticket);
    }
}

/// Review 4, L2, L3 and L5: while a growth fills under a hold and space
/// pressure, a checkpoint is due only by its own triggers; a growth
/// the step never moves spares the hold for at most the longest wait;
/// and a growth started after another is paced from the other's last
/// slice.
#[test]
fn a_growth_under_a_hold_is_paced_and_bounded() {
    let s = SimStorage::new(0, 64 << 20, 1).unwrap();
    s.set_extend_cost(MS);
    let clock = s.clock();
    // Slices under the least growth: none publishes alone.
    let g = Growth {
        step: 0,
        slice: 1,
        ..GROWS
    };
    let d = gdb(&s, clock, g, None);
    let mut e = Engine::create(&d, &opts()).unwrap();
    new_tree(&mut e);
    let rows = fill_to(&mut e, 0, 40);
    let (hold, _) = e.hold(3_600_000).unwrap();
    churn(&mut e, rows);
    let least = e.least_growth();
    assert!(matches!(
        e.grow_to(BLOCKS + least),
        Ok(Grow::Started { .. })
    ));
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    // L2: once a checkpoint has run, none due again, the space
    // pressure held and nothing to publish yet.
    e.checkpoint().unwrap();
    assert!(available(&e) < 2 * e.space_reserve());
    assert!(!e.needs_checkpoint());
    assert!(hold.valid());
    // L3: the step not called, the hold spared for the longest wait.
    clock.advance_ns(BACKOFF_MAX_NS);
    assert!(!e.needs_checkpoint());
    assert!(hold.valid());
    // L5: the rest filled, then the next growth's first slice waits
    // out the last one's.
    let (t2, after) = loop {
        let due = e.grow_due_ns().unwrap();
        clock.advance_ns(due.saturating_sub(clock.monotonic_ns()));
        let t2 = clock.monotonic_ns();
        let g = e.grow_step().unwrap();
        let after = clock.monotonic_ns();
        if g == Grow::Filled {
            break (t2, after);
        }
        assert_eq!(g, Grow::Slice);
    };
    assert!(after > t2);
    e.checkpoint().unwrap();
    assert_eq!(e.superblock().block_count, BLOCKS + least);
    let next = BLOCKS + 2 * least;
    assert!(matches!(e.grow_to(next), Ok(Grow::Started { .. })));
    assert_eq!(e.grow_due_ns(), Some(after + (after - t2)));
    assert_eq!(e.grow_step(), Ok(Grow::Idle));
    clock.advance_ns(e.grow_due_ns().unwrap() - clock.monotonic_ns());
    assert_eq!(e.grow_step(), Ok(Grow::Slice));
    assert!(hold.valid());
    // L3: a growth the step no longer moves revokes the hold after the
    // longest wait.
    clock.advance_ns(BACKOFF_MAX_NS + 1);
    churn(&mut e, rows);
    e.needs_checkpoint();
    assert!(hold.revoked_for_space());
}

/// Confirmation review, M: a transaction refused at its first op asks
/// for that op alone. Told to wait, a checkpoint that frees enough for
/// it starts no growth. Sent again, small rows commit; large ones are
/// refused at a later op, and grow the store once, by the rate the
/// admitted ops took, then pass.
#[test]
fn a_first_op_refusal_asks_for_its_op() {
    for len in [100, 3900] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = SimClock::new(1_000);
        let g = Growth {
            max: 1 << 20,
            ..GROWS
        };
        let d = gdb(&s, &clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        new_tree(&mut e);
        // At the edge: the next put is refused.
        let (rows, o) = fill_rows(&mut e);
        assert_eq!(o, Outcome::Rejected(Error::Space));
        // A new engine, without that refusal's need.
        drop(e);
        let (mut e, _) = Engine::open(&d).unwrap();
        del_rows(&mut e, 0, rows / 2);
        assert_eq!(
            puts_as(&mut e, rows, 9, len),
            Outcome::Rejected(Error::Busy(BUSY_SPACE_WAIT))
        );
        let (need, waiting, _) = e.held_need().unwrap();
        assert!(waiting);
        // The refused op's alone: under what the 99 after it could take.
        assert!(need < 99 * OP_BLOCKS, "{need}");
        let size = e.superblock().block_count;
        e.checkpoint().unwrap();
        assert_eq!(e.grow_step(), Ok(Grow::Idle));
        assert_eq!(e.held_need(), None);
        assert_eq!(e.superblock().block_count, size);
        let mut growths = 0;
        for tries in 1.. {
            assert!(tries <= 2, "{len}: {tries} tries");
            match puts_as(&mut e, rows, 9, len) {
                Outcome::Committed(_) => break,
                Outcome::Rejected(Error::Space | Error::Busy(BUSY_SPACE_WAIT)) => {}
                o => panic!("{o:?}"),
            }
            e.checkpoint().unwrap();
            let (_, _, why) = started(e.grow_step().unwrap());
            assert_eq!(why, Why::Need);
            growths += 1;
            let steps = drive(&mut e);
            assert!(!steps.iter().any(|g| matches!(g, Grow::Started { .. })));
        }
        assert_eq!(growths, usize::from(len > 100), "{len}");
    }
}

/// A fill refused for space waits, and meanwhile a checkpoint
/// publishes what is filled up to its target less the least growth,
/// when that is the least growth past the count: one block short of a
/// target past twice the least growth publishes, a target under it
/// publishes nothing, and an admin's `grow_to` with no step publishes
/// all but the least growth. Nothing more is due while it waits; once
/// it resumes and ends, the rest publishes and nothing is left
/// unpublished.
#[test]
fn a_waiting_fill_strands_no_remainder() {
    let probe = SimStorage::new(0, 64 << 20, 1).unwrap();
    let least = {
        let d = gdb(&probe, probe.clock(), Growth { slice: 1, ..GROWS }, None);
        let e = Engine::create(&d, &opts()).unwrap();
        e.least_growth()
    };
    assert!(least >= 2, "{least}");
    // (the target past the size, the filesystem's room past it)
    for (add, room) in [
        (least + 4, least + 3),
        (2 * least - 1, 2 * least - 2),
        (200, 100),
    ] {
        let s = SimStorage::new(0, 64 << 20, 1).unwrap();
        let clock = s.clock();
        let g = Growth {
            step: 0,
            slice: 1,
            ..GROWS
        };
        let d = gdb(&s, clock, g, None);
        let mut e = Engine::create(&d, &opts()).unwrap();
        let target = BLOCKS + add;
        s.set_capacity((BLOCKS + room) * BLOCK64).unwrap();
        assert!(matches!(e.grow_to(target), Ok(Grow::Started { .. })));
        let mut refused = false;
        for _ in 0..1000 {
            match e.grow_step().unwrap() {
                Grow::NoSpace { filled, .. } => {
                    assert_eq!(filled, BLOCKS + room);
                    refused = true;
                    break;
                }
                g => assert_eq!(g, Grow::Slice),
            }
        }
        assert!(refused);
        // Waiting: up to the target less the least growth publishes,
        // once.
        let most = (BLOCKS + room).min(target - least);
        let publishes = most >= BLOCKS + least;
        assert_eq!(publishes, add != 2 * least - 1, "{add} {room}");
        assert_eq!(e.needs_checkpoint(), publishes, "{add} {room}");
        e.checkpoint().unwrap();
        let count = if publishes { most } else { BLOCKS };
        assert_eq!(e.superblock().block_count, count, "{add} {room}");
        assert!(!e.needs_checkpoint());
        e.checkpoint().unwrap();
        assert_eq!(e.superblock().block_count, count);
        s.set_capacity(64 << 20).unwrap();
        clock.advance_ns(BACKOFF_MIN_NS);
        assert_eq!(e.grow_step(), Ok(Grow::Resumed));
        drive(&mut e);
        assert_eq!(e.superblock().block_count, target, "{add} {room}");
        assert_eq!(s.size().unwrap() / BLOCK64, target);
    }
}
