//! The engine's cases, on store files of their own (DESIGN.md §20):
//! commit latency and throughput against group size, what a group
//! seals, device sync latency, the cache's hit path for a program and
//! a snapshot, the writer's stall from cache misses, checkpoint
//! throughput, recovery time against log volume, and a
//! growth's fill against its slice and the commits beside it.

use super::{at, per_second, ps, Bench, Capacity, Fail, Ps, Rng, Samples, Summary};
use crate::file::{self, NewStore};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use td_db::cache::{Cache, DEFAULT_FRAMES, MIN_FRAMES};
use td_db::db::{Db, DbConfig, SLICE_BLOCKS};
use td_db::engine::{min_grow, Abort, Engine, GroupOutcome, Grow, Outcome, Request, TxnRequest};
use td_db::freeset::Layout;
use td_db::io::{Clock, FileStorage, IoError, Storage, SystemClock};
use td_db::layout::BLOCK;
use td_db::log::Op;
use td_db::page::INLINE_MAX;
use td_db::txn::{Ops, Program, Stop, Tx};

/// The bench's one tree.
const TREE: u32 = td_db::engine::FIRST_USER_TREE;
const ROLE: u16 = 1;
const GROUP_MAX: usize = 64;
/// Puts a transaction makes at most.
const PUTS_MAX: usize = 16;
const KEY: usize = 16;

/// A store file's storage, counting and timing what passes through it.
pub(crate) struct Metered {
    file: FileStorage,
    /// The block count the file layer selected: what every open states.
    blocks: u64,
    reads: AtomicU64,
    read_ns: AtomicU64,
    writes: AtomicU64,
    written: AtomicU64,
    syncs: AtomicU64,
    sync_ns: AtomicU64,
}

/// [`Metered`]'s counters at a moment.
#[derive(Clone, Copy, Debug, Default)]
struct Meter {
    reads: u64,
    read_ns: u64,
    writes: u64,
    written: u64,
    syncs: u64,
    sync_ns: u64,
}

impl Meter {
    fn since(self, then: Meter) -> Meter {
        Meter {
            reads: self.reads - then.reads,
            read_ns: self.read_ns - then.read_ns,
            writes: self.writes - then.writes,
            written: self.written - then.written,
            syncs: self.syncs - then.syncs,
            sync_ns: self.sync_ns - then.sync_ns,
        }
    }
}

fn add(c: &AtomicU64, v: u64) {
    c.fetch_add(v, Ordering::Relaxed);
}

impl Metered {
    fn now(&self) -> Meter {
        let r = Ordering::Relaxed;
        Meter {
            reads: self.reads.load(r),
            read_ns: self.read_ns.load(r),
            writes: self.writes.load(r),
            written: self.written.load(r),
            syncs: self.syncs.load(r),
            sync_ns: self.sync_ns.load(r),
        }
    }
}

fn nanos(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl Storage for Metered {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<(), IoError> {
        let t = Instant::now();
        let r = self.file.read_at(buf, offset);
        add(&self.read_ns, nanos(t));
        add(&self.reads, 1);
        r
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<(), IoError> {
        add(&self.writes, 1);
        add(&self.written, buf.len() as u64);
        self.file.write_at(buf, offset)
    }

    fn sync(&self) -> Result<(), IoError> {
        let t = Instant::now();
        let r = self.file.sync();
        add(&self.sync_ns, nanos(t));
        add(&self.syncs, 1);
        r
    }

    fn size(&self) -> Result<u64, IoError> {
        self.file.size()
    }

    fn extend_to(&self, new_size: u64) -> Result<(), IoError> {
        self.file.extend_to(new_size)
    }
}

/// A new store file at `path`, made as `td-db-server create` makes one
/// (no-copy-on-write on btrfs, zero-filled), opened.
pub(crate) fn new_store(path: &Path, size: u64, log: u64) -> Result<Metered, Fail> {
    let new = NewStore {
        size,
        log_bytes: log,
        schema: None,
    };
    file::create(path, &new).map_err(|e| Fail::File("create a store", e))?;
    let opened = file::open_store(path).map_err(|e| Fail::File("open a store", e))?;
    Ok(Metered {
        file: opened.storage,
        blocks: opened.blocks,
        reads: AtomicU64::new(0),
        read_ns: AtomicU64::new(0),
        writes: AtomicU64::new(0),
        written: AtomicU64::new(0),
        syncs: AtomicU64::new(0),
        sync_ns: AtomicU64::new(0),
    })
}

pub(crate) type Eng<'d> = Engine<'d, &'d Metered, SystemClock>;

fn db<'m>(
    budget: &td_alloc::Budget,
    m: &'m Metered,
    frames: usize,
) -> Result<Db<&'m Metered, SystemClock>, Fail> {
    growing(budget, m, frames, 0, SLICE_BLOCKS)
}

/// [`db`] for a store that may grow to `max` blocks in slices of at
/// most `slice`.
pub(crate) fn growing<'m>(
    budget: &td_alloc::Budget,
    m: &'m Metered,
    frames: usize,
    max: u64,
    slice: u64,
) -> Result<Db<&'m Metered, SystemClock>, Fail> {
    let cache = Cache::new(budget, m, frames).map_err(|e| Fail::Store("the cache", e))?;
    let config = DbConfig {
        expect_blocks: Some(m.blocks),
        max_blocks: max,
        ..DbConfig::default()
    };
    Ok(Db::new(cache, SystemClock::new(), &config)
        .map_err(|e| Fail::Store("open", e))?
        .with_slice(slice))
}

pub(crate) fn open<'d>(db: &'d Db<&'d Metered, SystemClock>) -> Result<Eng<'d>, Fail> {
    recovered(db, "open").map(|(e, _)| e)
}

/// The bench's one open of a store, `db` made by [`db`], which states
/// the count the file layer selected; a failure is `what`'s.
fn recovered<'d>(
    db: &'d Db<&'d Metered, SystemClock>,
    what: &'static str,
) -> Result<(Eng<'d>, td_db::engine::RecoveryReport), Fail> {
    Engine::open(db).map_err(|e| Fail::Store(what, e))
}

/// Numbers at or past this make keys in their number's order, kept
/// together at the tree's end; below it keys are scattered.
const CLUSTERED: u64 = 1 << 48;

/// A key of the key space: a half that spreads keys over the tree (or,
/// for a clustered number, the number again), then the number.
fn key(k: u64) -> [u8; KEY] {
    let mut out = [0u8; KEY];
    let h = if k >= CLUSTERED {
        k
    } else {
        k.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(17) >> 16
    };
    let (a, b) = out.split_at_mut(8);
    a.copy_from_slice(&h.to_be_bytes());
    b.copy_from_slice(&k.to_be_bytes());
    out
}

/// Where the next transaction's operation id comes from: every
/// transaction takes a receipt, as td-mta's do.
struct Ids(u64);

/// One group of `g` transactions, each `puts` puts of `value` at keys
/// `pick` chooses: what `run_group` answered and how long it took.
fn group(
    e: &mut Eng<'_>,
    ids: &mut Ids,
    g: usize,
    puts: usize,
    value: &[u8],
    pick: &mut dyn FnMut() -> u64,
) -> Result<(GroupOutcome, u64), Fail> {
    let g = g.min(GROUP_MAX);
    let puts = puts.min(PUTS_MAX);
    let mut keys = [[0u8; KEY]; GROUP_MAX * PUTS_MAX];
    for k in keys.iter_mut().take(g * puts) {
        *k = key(pick());
    }
    let filler = Op::Put {
        tree: TREE,
        key: &[],
        value: &[],
    };
    let mut ops = [filler; GROUP_MAX * PUTS_MAX];
    for (o, k) in ops.iter_mut().zip(keys.iter()).take(g * puts) {
        *o = Op::Put {
            tree: TREE,
            key: k,
            value,
        };
    }
    let mut progs = [Ops::EMPTY; GROUP_MAX];
    for (i, p) in progs.iter_mut().enumerate().take(g) {
        *p = Ops {
            ops: ops.get(i * puts..(i + 1) * puts).unwrap_or_default(),
            blobs: &[],
            result: &[],
        };
    }
    let mut op_ids = [[0u8; 16]; GROUP_MAX];
    for id in op_ids.iter_mut().take(g) {
        ids.0 += 1;
        let (n, rest) = id.split_at_mut(8);
        n.copy_from_slice(&ids.0.to_be_bytes());
        rest.fill(1);
    }
    let now = e.db().clock().wall_ms().max(e.published().now_ms);
    let expires_ms = u64::try_from(now).unwrap_or(0) + 3_600_000;
    let epoch = e.superblock().store_epoch;
    let req = |i: usize| {
        let id = op_ids.get(i).copied().unwrap_or_default();
        Request::Txn(TxnRequest {
            role: ROLE,
            op_id: id,
            epoch,
            expires_ms,
            schema_version: 0,
            statements: &[],
            request: &[],
            deadline_ns: u64::MAX,
            program: progs.get(i).unwrap_or(&Ops::EMPTY),
        })
    };
    let reqs: [Request<'_>; GROUP_MAX] = std::array::from_fn(req);
    let t = Instant::now();
    let r = e
        .run_group(reqs.get(..g).unwrap_or_default())
        .map_err(|e| Fail::Store("a group", e))?;
    let took = super::ps(t.elapsed());
    for o in r.results() {
        match o {
            Outcome::Committed(_) => {}
            Outcome::Rejected(e) => return Err(Fail::Store("a bench group refused", *e)),
            _ => return Err(Fail::Wrong("a bench transaction did not commit")),
        }
    }
    Ok((r, took))
}

/// Make the tree, then fill `rows` keys of it in large groups.
fn populate(
    e: &mut Eng<'_>,
    ids: &mut Ids,
    rows: u64,
    value: &[u8],
    checkpoints: bool,
) -> Result<(), Fail> {
    let new = [Op::TreeNew {
        tree: TREE,
        kind: 0,
    }];
    let prog = Ops {
        ops: &new,
        blobs: &[],
        result: &[],
    };
    let epoch = e.superblock().store_epoch;
    let now = e.db().clock().wall_ms().max(e.published().now_ms);
    let r = e
        .run_group(&[Request::Txn(TxnRequest {
            role: ROLE,
            op_id: [0; 16],
            epoch,
            expires_ms: u64::try_from(now).unwrap_or(0) + 3_600_000,
            schema_version: 0,
            statements: &[],
            request: &[],
            deadline_ns: u64::MAX,
            program: &prog,
        })])
        .map_err(|e| Fail::Store("make the tree", e))?;
    if !matches!(r.results(), [Outcome::Committed(_)]) {
        return Err(Fail::Wrong("making the bench tree"));
    }
    let mut next = 0u64;
    while next < rows {
        let mut pick = || {
            let k = next;
            next += 1;
            k % rows
        };
        group(e, ids, GROUP_MAX, PUTS_MAX, value, &mut pick)?;
        if checkpoints && e.needs_checkpoint() {
            e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
        }
    }
    e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))
}

/// The group sizes a commit is measured at.
const GROUPS: &[usize] = &[1, 4, 16, 64];

pub(crate) fn commit(b: &mut Bench<'_>) -> Result<(), Fail> {
    let path = at(b.dir, "commit")?;
    let path = path.as_path();
    let m = new_store(path, b.pick(256 << 20, 8 << 20), b.pick(32 << 20, 2 << 20))?;
    let frames = b.pick(DEFAULT_FRAMES, MIN_FRAMES);
    let rows = b.pick(50_000u64, 500);
    let value = [0x61u8; 100];
    let mut rng = Rng::new(4);
    let mut ids = Ids(0);
    let h128 = h128_block(b)?;
    {
        let db = db(b.budget, &m, frames)?;
        let mut e = open(&db)?;
        populate(&mut e, &mut ids, rows, &value, true)?;
        let mut commit_ms = Summary::default();
        let mut sync_g1 = Summary::default();
        for &g in GROUPS {
            let samples = b.pick(if g == 1 { 1000 } else { 300 }, 2);
            let mut lat = Samples::new(b.budget, samples)?;
            let mut over = Samples::new(b.budget, samples)?;
            let mut syncs = Samples::new(b.budget, samples)?;
            let mut sealed = Samples::new(b.budget, samples)?;
            for _ in 0..samples {
                let before = m.now();
                let dirty = e.cache().dirty();
                let mut pick = || rng.below(rows);
                let (_, took) = group(&mut e, &mut ids, g, 1, &value, &mut pick)?;
                let d = m.now().since(before);
                lat.ps(took)?;
                syncs.ps(d.sync_ns.saturating_mul(1000))?;
                over.ps(took.saturating_sub(d.sync_ns.saturating_mul(1000)))?;
                // Pages the group sealed: each new page is a new dirty
                // frame until the next checkpoint writes it.
                sealed.ps(e.cache().dirty().saturating_sub(dirty) as u64)?;
                if e.needs_checkpoint() {
                    e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
                }
            }
            let (l, o, s, p) = (
                lat.summary(),
                over.summary(),
                syncs.summary(),
                sealed.summary(),
            );
            b.report.row(
                format_args!("commit/group of {g}"),
                &l,
                format_args!(
                    "{:.0} txn/s; one 100-byte put and a receipt each",
                    per_second(g as f64, l.median)
                ),
            )?;
            b.report.row(
                format_args!("commit/group of {g}, its sync"),
                &s,
                format_args!("sync_data of the log entry, both copies"),
            )?;
            // Sealing: each page's H128, measured in `checksum`, over the
            // pages a group sealed.
            let seal = (p.median as f64 * h128) as u64;
            let mut target = super::Line::new();
            if g == 1 {
                commit_ms = o;
                sync_g1 = s;
                let met = b.report.target(&super::COMMIT, o.median);
                let _ = std::fmt::Write::write_fmt(
                    &mut target,
                    format_args!("; beside the sync, {met}"),
                );
            }
            b.report.row(
                format_args!("commit/group of {g}, beside its sync"),
                &o,
                format_args!(
                    "seals {} pages, {} of H128{}",
                    p.median,
                    Ps(seal),
                    target.as_str()
                ),
            )?;
        }
        b.report.say(format_args!(
            "a one-transaction commit: {} of sync, {} beside it",
            Ps(sync_g1.median),
            Ps(commit_ms.median)
        ))?;
        // Checkpoints: what a group of scattered puts left dirty,
        // written out and the superblock pair synced.
        let samples = b.pick(30, 1);
        let mut cp = Samples::new(b.budget, samples)?;
        let mut pages = 0u64;
        for _ in 0..samples {
            let mut pick = || rng.below(rows);
            for _ in 0..b.pick(4, 1) {
                group(&mut e, &mut ids, GROUP_MAX, PUTS_MAX, &value, &mut pick)?;
            }
            let dirty = e.cache().dirty() as u64;
            let t = Instant::now();
            e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
            let took = ps(t.elapsed());
            cp.ps(took)?;
            pages += dirty;
        }
        let c = cp.summary();
        let mib = pages as f64 * BLOCK as f64 / f64::from(1u32 << 20) / samples as f64;
        b.report.row(
            format_args!("commit/checkpoint"),
            &c,
            format_args!(
                "{:.0} pages each: {:.0} MiB/s",
                pages as f64 / samples as f64,
                per_second(mib, c.median)
            ),
        )?;
        hits(b, &mut e, &m, &mut rng, rows, value.len())?;
    }
    drop(m);
    remove(path);
    sync(b)?;
    stall(b, h128)
}

/// Gets one hit-path sample makes.
const GETS: usize = 4096;

/// A program of gets of cached rows that aborts at its end, so its
/// group commits nothing and syncs nothing: the writer's hit path.
struct Gets<'k> {
    keys: &'k [[u8; KEY]],
    len: usize,
}

impl Program for Gets<'_> {
    fn run(&self, tx: &mut Tx<'_>) -> Result<(), Stop> {
        let mut found = 0u64;
        for k in self.keys {
            if tx.get(TREE, k, |v| v.len())? == Some(self.len) {
                found += 1;
            }
        }
        if found != self.keys.len() as u64 {
            return Err(Stop::Abort(Abort::Constraint { call: 0, code: 2 }));
        }
        Err(Stop::Abort(Abort::Constraint { call: 0, code: 1 }))
    }
}

/// [`GETS`] gets of `keys`, each `len` bytes, through one snapshot as a
/// query's page reads (its age judged once, the tree's root read once,
/// each value copied into the caller's `buf`): how long they took.
fn snapshot_gets(e: &Eng<'_>, keys: &[[u8; KEY]], len: usize, buf: &mut [u8]) -> Result<u64, Fail> {
    let snap = e.snapshot().map_err(|e| Fail::Store("a snapshot", e))?;
    let reader = snap.within().map_err(|e| Fail::Store("a reader", e))?;
    let tree = reader
        .tree(TREE)
        .map_err(|e| Fail::Store("the tree", e))?
        .ok_or(Fail::Wrong("the bench tree"))?;
    let t = Instant::now();
    let mut found = 0usize;
    for k in keys {
        let got = reader
            .get_into(&tree, k, buf)
            .map_err(|e| Fail::Store("a snapshot get", e))?;
        found += usize::from(got == Some(len));
    }
    let took = ps(t.elapsed());
    if found != keys.len() {
        return Err(Fail::Wrong("a snapshot's cached gets"));
    }
    Ok(took)
}

/// The cache's hit path, per get: a program's (the writer's) and a
/// snapshot's, over [`GETS`] rows of `len` bytes of the populated tree,
/// all cached by an untimed snapshot pass first; a storage read while
/// either is timed fails the run.
fn hits(
    b: &mut Bench<'_>,
    e: &mut Eng<'_>,
    m: &Metered,
    rng: &mut Rng,
    rows: u64,
    len: usize,
) -> Result<(), Fail> {
    let mut keys = [[0u8; KEY]; GETS];
    for k in keys.iter_mut() {
        *k = key(rng.below(rows));
    }
    // The server's query reads into a buffer of its own, as here.
    let mut buf = [0u8; INLINE_MAX];
    snapshot_gets(e, &keys, len, &mut buf)?;
    let prog = Gets { keys: &keys, len };
    let epoch = e.superblock().store_epoch;
    let samples = b.pick(300, 2);
    let mut writer = Samples::new(b.budget, samples)?;
    let before = m.now();
    for _ in 0..samples {
        let now = e.db().clock().wall_ms().max(e.published().now_ms);
        let req = Request::Txn(TxnRequest {
            role: ROLE,
            op_id: [0; 16],
            epoch,
            expires_ms: u64::try_from(now).unwrap_or(0) + 3_600_000,
            schema_version: 0,
            statements: &[],
            request: &[],
            deadline_ns: u64::MAX,
            program: &prog,
        });
        let t = Instant::now();
        let r = e
            .run_group(&[req])
            .map_err(|e| Fail::Store("a group of gets", e))?;
        let took = ps(t.elapsed());
        if r.results() != [Outcome::Aborted(Abort::Constraint { call: 0, code: 1 })] {
            return Err(Fail::Wrong("a program of cached gets"));
        }
        writer.ps(took / GETS as u64)?;
    }
    if m.now().since(before).reads != 0 {
        return Err(Fail::Wrong("a program's cached gets read storage"));
    }
    let w = writer.summary();
    b.report.row(
        format_args!("commit/a program's cached get"),
        &w,
        format_args!("{GETS} gets in one program, which aborts"),
    )?;
    let mut reader = Samples::new(b.budget, samples)?;
    let before = m.now();
    for _ in 0..samples {
        // A snapshot a sample, taken untimed: one lives a pass, far
        // inside its age limit.
        reader.ps(snapshot_gets(e, &keys, len, &mut buf)? / GETS as u64)?;
    }
    if m.now().since(before).reads != 0 {
        return Err(Fail::Wrong("a snapshot's cached gets read storage"));
    }
    let r = reader.summary();
    b.report.row(
        format_args!("commit/a snapshot's cached get"),
        &r,
        format_args!("{GETS} gets through one snapshot's reader"),
    )
}

/// H128 of one block, in picoseconds, for the sealing estimate.
fn h128_block(b: &Bench<'_>) -> Result<f64, Fail> {
    let block = [0x33u8; BLOCK];
    let n = b.pick(2000u32, 4);
    let t = Instant::now();
    for _ in 0..n {
        std::hint::black_box(td_db::checksum::H128::of(std::hint::black_box(&block)));
    }
    Ok(ps(t.elapsed()) as f64 / f64::from(n))
}

pub(crate) fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// The device's own sync: a 4 KiB write and `sync_data` on a file made
/// as a store is.
fn sync(b: &mut Bench<'_>) -> Result<(), Fail> {
    use std::os::unix::fs::FileExt as _;
    let path = at(b.dir, "sync")?;
    let path = path.as_path();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| Fail::Io("a sync file", e))?;
    file::prepare_new(&f).map_err(|e| Fail::File("a sync file", e))?;
    let zeros = [0u8; 1 << 16];
    for i in 0..16u64 {
        f.write_all_at(&zeros, i << 16)
            .map_err(|e| Fail::Io("a sync file", e))?;
    }
    f.sync_all().map_err(|e| Fail::Io("a sync file", e))?;
    let samples = b.pick(1000, 3);
    let mut s = Samples::new(b.budget, samples)?;
    let page = [0x5au8; 4096];
    for i in 0..samples as u64 {
        f.write_all_at(&page, (i % 256) * 4096)
            .map_err(|e| Fail::Io("a sync file", e))?;
        let t = Instant::now();
        f.sync_data().map_err(|e| Fail::Io("a sync file", e))?;
        s.time(t.elapsed(), 1)?;
    }
    drop(f);
    remove(path);
    let s = s.summary();
    b.report.row(
        format_args!("commit/device sync"),
        &s,
        format_args!("a 4 KiB overwrite, then sync_data"),
    )
}

/// The writer's stall from cache misses: transactions of scattered puts
/// over a tree eight times the cache, against the same over a few keys
/// the cache holds.
fn stall(b: &mut Bench<'_>, h128: f64) -> Result<(), Fail> {
    let path = at(b.dir, "stall")?;
    let path = path.as_path();
    let m = new_store(path, b.pick(256 << 20, 8 << 20), b.pick(16 << 20, 2 << 20))?;
    let rows = b.pick(400_000u64, 500);
    let value = [0x62u8; 100];
    let mut ids = Ids(0);
    let mut rng = Rng::new(5);
    {
        let db = db(b.budget, &m, MIN_FRAMES)?;
        let mut e = open(&db)?;
        populate(&mut e, &mut ids, rows, &value, true)?;
        let pages = e
            .tree_info(TREE)
            .map_err(|e| Fail::Store("tree info", e))?
            .map_or(0, |i| i.pages);
        let samples = b.pick(500, 2);
        let mut cold = Samples::new(b.budget, samples)?;
        let mut hot = Samples::new(b.budget, samples)?;
        let mut miss = Samples::new(b.budget, samples)?;
        let mut misses = 0u64;
        let hot_keys = 16u64;
        for _ in 0..samples {
            let before = m.now();
            let mut pick = || rng.below(rows);
            let (_, took) = group(&mut e, &mut ids, 1, PUTS_MAX, &value, &mut pick)?;
            let d = m.now().since(before);
            cold.ps(took)?;
            misses += d.reads;
            if let Some(per) = d.read_ns.saturating_mul(1000).checked_div(d.reads) {
                miss.ps(per)?;
            }
            let mut pick = || rng.below(hot_keys);
            let (_, took) = group(&mut e, &mut ids, 1, PUTS_MAX, &value, &mut pick)?;
            hot.ps(took)?;
            if e.needs_checkpoint() {
                e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
            }
        }
        let (c, h, r) = (cold.summary(), hot.summary(), miss.summary());
        let per = misses as f64 / samples as f64;
        b.report.row(
            format_args!("commit/16 puts, cached"),
            &h,
            format_args!("one transaction over {hot_keys} hot keys"),
        )?;
        b.report.row(
            format_args!("commit/16 puts, scattered"),
            &c,
            format_args!(
                "{per:.1} misses each over a {pages}-page tree, {} frames",
                MIN_FRAMES
            ),
        )?;
        b.report.row(
            format_args!("commit/a writer's miss"),
            &r,
            format_args!(
                "its pread, from the kernel's cache; its H128 check adds {}",
                Ps(h128 as u64)
            ),
        )?;
    }
    drop(m);
    remove(path);
    Ok(())
}

/// A recovery workload: transactions of `puts` puts of `value` bytes
/// over `keys` keys, logged up to each of `volumes` MiB.
struct Load {
    name: &'static str,
    /// The first key number: scattered below [`CLUSTERED`].
    base: u64,
    keys: u64,
    puts: usize,
    value: usize,
    volumes: &'static [u64],
    /// Its full-ring target (DESIGN.md §20).
    target: &'static super::Target,
}

/// Small rows scattered over a tree of 40,000, as td-mta's random ids
/// scatter them; small rows over a few hundred pages; and values near
/// the inline limit, as a trigram merge's posting blocks are. Replay
/// rebuilds a leaf per scattered put, so the first is the slowest per
/// byte, and dirties pages fastest: its volumes stop where the free
/// blocks a store of this size holds would run out uncheckpointed.
const LOADS: &[Load] = &[
    Load {
        name: "scattered rows",
        base: 0,
        keys: 40_000,
        puts: 8,
        value: 120,
        volumes: &[2, 4, 8],
        target: &super::RECOVERY,
    },
    Load {
        name: "clustered rows",
        base: CLUSTERED,
        keys: 4_000,
        puts: 16,
        value: 200,
        volumes: &[8, 16, 32],
        target: &super::RECOVERY,
    },
    Load {
        name: "large values",
        base: 2 * CLUSTERED,
        keys: 256,
        puts: 1,
        value: 3_800,
        volumes: &[8, 16, 32],
        target: &super::RECOVERY,
    },
];

pub(crate) fn recovery(b: &mut Bench<'_>) -> Result<(), Fail> {
    let path = at(b.dir, "recovery")?;
    let path = path.as_path();
    // A 128 MiB log area, its ring half of it: half the default ring,
    // in a 512 MiB file.
    let log = b.pick(128u64 << 20, 1 << 20);
    let ring = log / 2;
    let m = new_store(path, b.pick(512 << 20, 8 << 20), log)?;
    let frames = b.pick(DEFAULT_FRAMES, MIN_FRAMES);
    let mut ids = Ids(0);
    let mut rng = Rng::new(6);
    let mut value = [0x63u8; 3_800];
    rng.fill(&mut value);
    {
        let db = db(b.budget, &m, frames)?;
        let mut e = open(&db)?;
        populate(
            &mut e,
            &mut ids,
            0,
            value.get(..120).unwrap_or_default(),
            true,
        )?;
    }
    for load in LOADS {
        let v = value.get(..load.value).unwrap_or_default();
        let keys = b.pick(load.keys, load.keys.min(200));
        {
            // Every key of the load once, checkpointed.
            let db = db(b.budget, &m, frames)?;
            let mut e = open(&db)?;
            let mut next = 0u64;
            while next < keys {
                let mut pick = || {
                    next += 1;
                    load.base + (next - 1) % keys
                };
                group(
                    &mut e,
                    &mut ids,
                    b.pick(GROUP_MAX, 8),
                    load.puts,
                    v,
                    &mut pick,
                )?;
                if e.needs_checkpoint() {
                    e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
                }
            }
            e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
        }
        let volumes = if b.quick { &[1][..] } else { load.volumes };
        let mut points = [(0u64, 0u64); 4];
        // The log a server would have written before its writer found a
        // checkpoint due (DESIGN.md section 6): what it replays at most.
        let mut due = None;
        for (slot, &vol) in points.iter_mut().zip(volumes) {
            let vol = if b.quick { 16 << 10 } else { vol << 20 };
            // Fill the ring to the volume with no checkpoint, then stop
            // as a crash would: the cache's dirty pages are lost.
            let (seq, used) = {
                let db = db(b.budget, &m, frames)?;
                let mut e = open(&db)?;
                while e.log_used() < vol {
                    let mut pick = || load.base + rng.below(keys);
                    group(
                        &mut e,
                        &mut ids,
                        b.pick(GROUP_MAX, 8),
                        load.puts,
                        v,
                        &mut pick,
                    )?;
                    if due.is_none() && e.needs_checkpoint() {
                        due = Some(e.log_used());
                    }
                }
                (e.commit_seq(), e.log_used())
            };
            let db = db(b.budget, &m, frames)?;
            let before = m.now();
            let t = Instant::now();
            let (_, report) = recovered(&db, "recover")?;
            let took = ps(t.elapsed());
            let io = m.now().since(before);
            if report.commit_seq != seq {
                return Err(Fail::Wrong("recovery ended at another commit"));
            }
            let mut s = Samples::new(b.budget, 1)?;
            s.ps(took)?;
            let mib = used as f64 / f64::from(1u32 << 20);
            b.report.row(
                format_args!("recovery/{}, {} of log", load.name, super::Size(used)),
                &s.summary(),
                format_args!(
                    "{} txns, replay groups {}; {:.1} MiB/s; reads {}, syncs {} in {}",
                    report.transactions_replayed,
                    report.groups_replayed,
                    per_second(mib, took),
                    Ps(io.read_ns.saturating_mul(1000)),
                    io.syncs,
                    Ps(io.sync_ns.saturating_mul(1000))
                ),
            )?;
            *slot = (used, took);
        }
        // A full default ring by the slope of the two largest volumes:
        // recovery reads both copies and replays every entry, linear in
        // the log. Where jitter leaves no rising slope (or one volume
        // was measured), the largest volume's own rate stands in.
        let n = volumes.len().min(points.len());
        let (Some(&(v1, t1)), Some(&(v2, t2))) = (
            points.get(n.saturating_sub(2)),
            points.get(n.saturating_sub(1)),
        ) else {
            continue;
        };
        let default_ring = (file::DEFAULT_LOG / 2) as f64;
        let rate = t2 as f64 / v2.max(1) as f64;
        let slope = if v2 > v1 && t2 > t1 {
            (t2 - t1) as f64 / (v2 - v1) as f64
        } else {
            rate
        };
        let full = (t2 as f64 + slope * (default_ring - v2 as f64)).max(0.0) as u64;
        let met = b.report.target(load.target, full);
        let mut s = Samples::new(b.budget, 1)?;
        s.ps(full)?;
        let (due_note, due_at) = match due {
            Some(d) => ("a checkpoint was due at", d),
            None => ("no checkpoint was due by", v2),
        };
        b.report.row(
            format_args!("recovery/{}, a full default ring", load.name),
            &s.summary(),
            format_args!(
                "128 MiB, extrapolated from {}; {met}; {due_note} {}",
                super::Size(v2),
                super::Size(due_at)
            ),
        )?;
    }
    b.report.say(format_args!(
        "recovery read a log the kernel still cached ({} ring): no device reads",
        super::Size(ring)
    ))?;
    drop(m);
    remove(path);
    Ok(())
}

/// Slices a fill is measured at, in MiB.
const SLICES_MIB: &[u64] = &[1, 2, 4, 8, 16, 32];
/// Slices the commits beside a fill are measured at, in MiB.
const BESIDE_MIB: &[u64] = &[1, 8, 32];
const MIB_BLOCKS: u64 = (1 << 20) / BLOCK as u64;

/// Wait until the growth's step can next act.
fn until_due(e: &Eng<'_>) {
    if let Some(due) = e.grow_due_ns() {
        let now = e.db().clock().monotonic_ns();
        std::thread::sleep(std::time::Duration::from_nanos(due.saturating_sub(now)));
    }
}

/// The store's size in blocks.
fn blocks(m: &Metered) -> Result<u64, Fail> {
    Ok(m.size().map_err(|e| Fail::Store("size", e.into()))? / BLOCK as u64)
}

/// A growth's two costs (DESIGN.md §16, "Growth"): what a fill appends
/// a second against its largest slice, each written and synced, and a
/// commit's wait on the writer beside a paced fill, against none.
pub(crate) fn grow(b: &mut Bench<'_>) -> Result<(), Fail> {
    let path = at(b.dir, "grow")?;
    let path = path.as_path();
    let fill = b.pick(128u64 << 20, 2 << 20) / BLOCK as u64;
    for &mib in SLICES_MIB {
        let slice = mib * MIB_BLOCKS;
        let m = new_store(path, b.pick(16 << 20, 4 << 20), 1 << 20)?;
        // At least a slice: a growth is at least the least increment.
        let fill = fill.max(slice);
        let target = m.blocks + fill;
        {
            let db = growing(b.budget, &m, MIN_FRAMES, target, slice)?;
            let mut e = open(&db)?;
            let mut s = Samples::new(b.budget, fill.div_ceil(slice) as usize + 1)?;
            e.grow_to(target).map_err(|e| Fail::Store("grow_to", e))?;
            let t = Instant::now();
            let mut spent = 0u64;
            loop {
                let before = blocks(&m)?;
                let t = Instant::now();
                let g = e.grow_step().map_err(|e| Fail::Store("a slice", e))?;
                let took = ps(t.elapsed());
                if blocks(&m)? > before {
                    s.ps(took)?;
                    spent += took;
                }
                match g {
                    Grow::Filled => break,
                    Grow::NoSpace { .. } => return Err(Fail::Msg("the filesystem is full")),
                    _ => until_due(&e),
                }
            }
            let wall = t.elapsed();
            e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
            if e.superblock().block_count != target {
                return Err(Fail::Wrong("a fill not published"));
            }
            let mibs = (fill / MIB_BLOCKS) as f64;
            let r = s.summary();
            b.report.row(
                format_args!("grow/fill, slice {mib} MiB"),
                &r,
                format_args!(
                    "{:.0} MiB/s writing and syncing; {:.0} MiB/s paced",
                    per_second(mibs, spent),
                    mibs / wall.as_secs_f64().max(1e-9)
                ),
            )?;
        }
        drop(m);
        remove(path);
    }
    beside(b, path)?;
    publish(b, path)
}

/// The checkpoint that publishes a growth (DESIGN.md §6) against the
/// increment and the maximum: the free set lengthened within the
/// capacity admitted at open, and the pages it adds written.
fn publish(b: &mut Bench<'_>, path: &Path) -> Result<(), Fail> {
    let gib = |n: u64| (n << 30) / BLOCK as u64;
    let reps = b.pick(3, 1);
    for max in [gib(64), td_db::store::ceiling(Layout::REAL)] {
        let least = min_grow(Layout::REAL, max, SLICE_BLOCKS);
        for inc in [least, b.pick(128 * MIB_BLOCKS, least)] {
            let m = new_store(path, 16 << 20, 1 << 20)?;
            {
                let db = growing(b.budget, &m, MIN_FRAMES, max, SLICE_BLOCKS)?;
                let mut e = open(&db)?;
                let mut s = Samples::new(b.budget, reps)?;
                for _ in 0..reps {
                    let target = e.superblock().block_count + inc;
                    e.grow_to(target).map_err(|e| Fail::Store("grow_to", e))?;
                    loop {
                        match e.grow_step().map_err(|e| Fail::Store("a slice", e))? {
                            Grow::Filled => break,
                            Grow::NoSpace { .. } => {
                                return Err(Fail::Msg("the filesystem is full"))
                            }
                            _ => until_due(&e),
                        }
                    }
                    let t = Instant::now();
                    e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
                    s.ps(ps(t.elapsed()))?;
                    if e.superblock().block_count != target {
                        return Err(Fail::Wrong("a growth not published"));
                    }
                }
                let r = s.summary();
                b.report.row(
                    format_args!(
                        "grow/publish +{} MiB, max {}",
                        inc / MIB_BLOCKS,
                        Capacity(max * BLOCK as u64)
                    ),
                    &r,
                    format_args!(
                        "the publishing checkpoint; least growth {} MiB",
                        least / MIB_BLOCKS
                    ),
                )?;
            }
            drop(m);
            remove(path);
            if inc == least && b.quick {
                break;
            }
        }
    }
    Ok(())
}

/// One writer pass after another, each the growth's step and a group
/// of one put, as the server's writer makes them: the time a commit
/// that arrived as the pass began waits, with no fill, and beside a
/// paced fill in slices of at most each size.
fn beside(b: &mut Bench<'_>, path: &Path) -> Result<(), Fail> {
    let rows = b.pick(20_000u64, 500);
    let passes = b.pick(2000usize, 20);
    let value = [0x64u8; 100];
    let mut rng = Rng::new(7);
    let room = b.pick(384u64 << 20, 4 << 20) / BLOCK as u64;
    let mut none = 0u64;
    for mib in std::iter::once(0).chain(BESIDE_MIB.iter().copied()) {
        let m = new_store(path, b.pick(32 << 20, 8 << 20), b.pick(2 << 20, 1 << 20))?;
        let slice = (mib * MIB_BLOCKS).max(1);
        // At least 64 slices, so that the tail counts as many.
        let max = m.blocks + room.max(b.pick(64, 2) * slice);
        {
            let db = growing(b.budget, &m, DEFAULT_FRAMES, max, slice)?;
            let mut e = open(&db)?;
            let mut ids = Ids(0);
            populate(&mut e, &mut ids, rows, &value, true)?;
            let mut s = Samples::new(b.budget, passes)?;
            if mib > 0 {
                e.grow_to(max).map_err(|e| Fail::Store("grow_to", e))?;
            }
            let mut slices = 0;
            for _ in 0..passes {
                let before = blocks(&m)?;
                let t = Instant::now();
                let g = e.grow_step().map_err(|e| Fail::Store("a slice", e))?;
                let mut pick = || rng.below(rows);
                group(&mut e, &mut ids, 1, 1, &value, &mut pick)?;
                s.ps(ps(t.elapsed()))?;
                slices += u64::from(blocks(&m)? > before);
                if e.needs_checkpoint() {
                    e.checkpoint().map_err(|e| Fail::Store("checkpoint", e))?;
                }
                if matches!(g, Grow::Filled | Grow::NoSpace { .. }) {
                    break;
                }
            }
            let r = s.summary();
            if mib == 0 {
                none = r.median;
                b.report.row(
                    format_args!("grow/commit, no fill"),
                    &r,
                    format_args!("a writer pass: the growth's step and one put"),
                )?;
            } else {
                b.report.row(
                    format_args!("grow/commit beside a fill, slice {mib} MiB"),
                    &r,
                    format_args!(
                        "{slices} slices; median {:.1}x without",
                        r.median as f64 / none.max(1) as f64
                    ),
                )?;
            }
        }
        drop(m);
        remove(path);
    }
    Ok(())
}
