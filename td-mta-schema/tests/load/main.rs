//! td-db at td-mta's production shape and load (the PostgreSQL-to-td-db
//! plan's landing 5), harness-free: a generated production-shaped
//! store built through td-mta's statements and a mixed workload over
//! the server's role sockets, the store verified after it.
//!
//! The default run is small and quick, a smoke run whose timings mean
//! nothing; the environment scales it:
//!
//! ```text
//! TD_MTA_LOAD_FULL=1        33,000 messages, bodies to 32 MiB, 120 s
//!                           of workload
//! TD_MTA_LOAD_MESSAGES=N    the generated store's messages
//! TD_MTA_LOAD_CAP_KIB=N     the largest body drawn
//! TD_MTA_LOAD_SECONDS=N     the mixed workload's duration
//! TD_MTA_LOAD_SEED=N        the seed (else the clock's, printed)
//! TD_MTA_LOAD_DIR=DIR       where stores go (an ext4 mount, say)
//! ```
//!
//! On ext4 without root, a fuse2fs image serves; it is userspace ext4,
//! so its sync latency is FUSE's, not the kernel driver's. As root, a
//! loop mount of the same image (`mount -o loop`) measures the kernel's.
//!
//! ```text
//! truncate -s 16G ext4.img
//! mkfs.ext4 -q -F -E root_owner=$(id -u):$(id -g) ext4.img
//! mkdir mnt && fuse2fs ext4.img mnt
//! TD_MTA_LOAD_DIR=$PWD/mnt cargo test --release --test load
//! fusermount -u mnt
//! ```
//!
//! Stores live in a `td_fs::TempDir` under the directory, removed on
//! return and on unwinding. Timings are reported, never asserted; the
//! store's verify is asserted.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod conn;
mod gen;
mod mail;
mod server;
mod stats;
mod work;

use conn::{Log, Role};
use gen::{Plan, KIB, MIB};
use mail::Shared;
use stats::Stats;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_db_client::schema::Schema;
use td_fs::TempDir;

fn source() -> String {
    td_mta_schema::SCHEMA.to_string()
}

struct Opts {
    seed: u64,
    dir: PathBuf,
    full: bool,
    messages: u64,
    cap: u64,
    load_seconds: u64,
}

fn env_u64(name: &str, default: u64) -> u64 {
    match std::env::var(name) {
        Ok(v) => v
            .parse()
            .unwrap_or_else(|_| panic!("{name}={v}: not a number")),
        Err(_) => default,
    }
}

impl Opts {
    fn from_env() -> Opts {
        let full = std::env::var("TD_MTA_LOAD_FULL").is_ok_and(|v| v == "1");
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs());
        Opts {
            seed: env_u64("TD_MTA_LOAD_SEED", clock),
            dir: std::env::var_os("TD_MTA_LOAD_DIR")
                .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from),
            full,
            messages: env_u64("TD_MTA_LOAD_MESSAGES", if full { 33_000 } else { 120 }),
            cap: env_u64("TD_MTA_LOAD_CAP_KIB", if full { 32 * 1024 } else { 192 }) * KIB,
            load_seconds: env_u64("TD_MTA_LOAD_SECONDS", if full { 120 } else { 3 }),
        }
    }
}

fn say(s: impl AsRef<str>) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "td-mta-load: {}", s.as_ref());
    let _ = o.flush();
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn mib(n: u64) -> String {
    format!("{:.1} MiB", n as f64 / MIB as f64)
}

/// The file system holding `dir`, from `/proc/self/mountinfo`'s longest
/// mount point above it.
fn filesystem(dir: &Path) -> String {
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mut best = (0, String::from("unknown"));
    for l in info.lines() {
        let f: Vec<&str> = l.split(' ').collect();
        let Some(dash) = f.iter().position(|x| *x == "-") else {
            continue;
        };
        let (Some(mp), Some(fs)) = (f.get(4), f.get(dash + 1)) else {
            continue;
        };
        if dir.starts_with(mp) && mp.len() >= best.0 {
            best = (mp.len(), format!("{fs} at {mp}"));
        }
    }
    best.1
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("__serve") {
        return server::serve_main(&args[2..]);
    }
    let o = Opts::from_env();
    say(format!(
        "seed {} (TD_MTA_LOAD_SEED={} replays it); stores under {} ({})",
        o.seed,
        o.seed,
        o.dir.display(),
        filesystem(&o.dir)
    ));
    prefixes(o.seed);
    load_phase(&o);
    say("done");
    ExitCode::SUCCESS
}

/// Email/get checks a body read by its prefix alone: a message's first
/// bytes made to a limit are its whole bytes' first.
fn prefixes(seed: u64) {
    let (mut whole, mut part) = (Vec::new(), Vec::new());
    for len in [1u64, 300, 5_000, 17_000, 200_000] {
        let b = gen::Body::Message { seed, n: 7, len };
        b.bytes(&mut whole);
        for limit in [0usize, 64, 4_096, 16_500, 100_000, 300_000] {
            b.prefix(limit, &mut part);
            assert!(
                part[..] == whole[..whole.len().min(limit)],
                "a {len}-byte message's prefix to {limit} is not its bytes' first"
            );
        }
    }
}

struct Fixture {
    _dir: TempDir,
    _run: TempDir,
    store: server::Store,
}

fn fixture(o: &Opts, tag: &str, size: u64, max: u64) -> Fixture {
    std::fs::create_dir_all(&o.dir).unwrap_or_else(|e| panic!("{}: {e}", o.dir.display()));
    let dir = TempDir::new_in(&o.dir, tag).unwrap_or_else(|e| panic!("{}: {e}", o.dir.display()));
    let root = server::short_root().expect("no directory for sockets that td-fs trusts");
    let run = TempDir::new_in(&root, "mtal").unwrap_or_else(|e| panic!("{}: {e}", root.display()));
    let store = server::create(dir.path(), run.path(), &source(), size, max);
    Fixture {
        _dir: dir,
        _run: run,
        store,
    }
}

/// The bytes of the bodies a plan draws.
fn planned(seed: u64, count: u64, cap: u64) -> u64 {
    let mut p = Plan::new(seed, count, cap, 0);
    (0..count).map(|n| p.draw(n).size).sum()
}

/// A store for `bytes` of bodies: three times them and 128 MiB, whole
/// MiB, at least 96 MiB: room for their search texts, the workload's
/// mail, block rounding and the log.
fn store_size(bytes: u64) -> u64 {
    (3 * bytes + 128 * MIB).div_ceil(MIB).max(96) * MIB
}

fn budget() -> td_alloc::Budget {
    td_alloc::Budget::new(256 << 20).unwrap()
}

/// The production-shaped store and the mixed workload.
fn load_phase(o: &Opts) {
    // Room for the planned bodies (`store_size`); a full run's store
    // grows past it as a served store does.
    let size = store_size(planned(o.seed, o.messages, o.cap));
    let max = if o.full { 4 * size } else { 0 };
    let fx = fixture(o, "mta-load", size, max);
    let src = source();
    let b = budget();
    let schema = Schema::parse(src.as_bytes(), &b).unwrap();
    let digest = td_db_server::catalog::digest(src.as_bytes());
    let server = server::Server::start(&fx.store);
    let log = Log::new();
    let plan = Plan::new(o.seed, o.messages, o.cap, now_ms());
    let sh = Shared::new(o.seed, plan);
    let stats = Stats::default();
    let stop = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let ctx = work::Ctx {
        run: &fx.store.run,
        schema: &schema,
        digest,
        log: log.clone(),
        sh: &sh,
        stats: &stats,
        stop: &stop,
        failure: &failure,
        budget: &b,
    };
    let mut owner = ctx.conn(Role::Owner).unwrap();
    let mut front = ctx.conn(Role::Frontend).unwrap();
    let t0 = Instant::now();
    mail::setup(&mut owner, &mut front, &sh).unwrap();
    let msgs = mail::generate(&ctx, &mut front, &|n| {
        say(format!(
            "generated {n} messages in {:.0} s",
            t0.elapsed().as_secs_f64()
        ))
    })
    .unwrap_or_else(|e| {
        panic!(
            "generation (seed {}): {e}\nthe server's log:\n{}",
            o.seed,
            server::tail(&fx.store.log)
        )
    });
    let gen_s = t0.elapsed().as_secs_f64();
    let bodies: u64 = msgs.iter().map(|m| m.size).sum();
    let largest = msgs.iter().map(|m| m.size).max().unwrap_or(0);
    let inbox = msgs.iter().filter(|m| m.mailbox == 0).count();
    let threads = msgs.iter().filter(|m| m.new_thread).count();
    say(format!(
        "generated {} messages ({} in the Inbox, {} threads, {} of bodies, largest {}) in {gen_s:.1} s: {} commits, {} Busy answers, {} Budget retries",
        msgs.len(),
        inbox,
        threads,
        mib(bodies),
        mib(largest),
        log.commits.load(Ordering::Relaxed),
        log.busy.load(Ordering::Relaxed),
        log.budget_retries.load(Ordering::Relaxed),
    ));
    let (len, alloc) = server::footprint(&fx.store.path);
    say(format!(
        "store after generation: file {}, allocated {}",
        mib(len),
        mib(alloc)
    ));
    drop(owner);
    shape(&mut front);
    drop(front);
    // The mixed workload.
    let mix = work::Mix {
        readers: 3,
        reader_pause: 20,
        writer_pause: 150,
        receive_pause: 250,
        relay_pause: 200,
    };
    let commits0 = log.commits.load(Ordering::Relaxed);
    let busy0 = log.busy.load(Ordering::Relaxed);
    let budget0 = log.budget_retries.load(Ordering::Relaxed);
    let abandoned0 = log.abandoned.load(Ordering::Relaxed);
    // The workload's own longest wait, not generation's.
    log.longest_busy_ms.store(0, Ordering::Relaxed);
    let t1 = Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| work::run(&ctx, mix, o.seed));
        while t1.elapsed() < Duration::from_secs(o.load_seconds) && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, Ordering::Relaxed);
    });
    if let Some(f) = failure.lock().unwrap().take() {
        panic!(
            "the mixed workload failed (seed {}): {f}\nthe server's log:\n{}",
            o.seed,
            server::tail(&fx.store.log)
        );
    }
    say(format!(
        "mixed workload, {:.0} s, 3 readers, a writer, a receiver, a relay: {} commits, {} Busy answers, longest Busy wait {} ms, {} Budget retries, {} connections replaced to drop abandoned uploads",
        t1.elapsed().as_secs_f64(),
        log.commits.load(Ordering::Relaxed) - commits0,
        log.busy.load(Ordering::Relaxed) - busy0,
        log.longest_busy_ms.load(Ordering::Relaxed),
        log.budget_retries.load(Ordering::Relaxed) - budget0,
        log.abandoned.load(Ordering::Relaxed) - abandoned0,
    ));
    for l in stats.report("  ") {
        say(l);
    }
    if let Some((rss, hwm)) = server.memory() {
        say(format!("server resident {}, peak {}", mib(rss), mib(hwm)));
    }
    assert!(
        server.stop(),
        "the server did not stop cleanly (seed {})\nthe server's log:\n{}",
        o.seed,
        server::tail(&fx.store.log)
    );
    let t2 = Instant::now();
    let v = server::verify(&fx.store).unwrap_or_else(|e| panic!("verify (seed {}): {e}", o.seed));
    let (len, alloc) = server::footprint(&fx.store.path);
    say(format!(
        "verify after the workload: clean at commit {} in {:.1} s; store file {}, allocated {}",
        v.commit_seq,
        t2.elapsed().as_secs_f64(),
        mib(len),
        mib(alloc)
    ));
}

/// The generated store's mailboxes as Mailbox/get counts them (option
/// 1): what a membership fold pages, and each mailbox's counts.
fn shape(c: &mut conn::Conn<'_>) {
    c.begin().unwrap();
    let seq = c
        .rows("account_state", &[conn::by(&gen::ACCOUNT)])
        .unwrap()
        .first()
        .and_then(|r| r.first())
        .map_or(0, |v| v.u());
    let t = mail::mailbox_get(c, seq).unwrap();
    walk(c, &t);
    c.end().unwrap();
    say(format!(
        "Mailbox/get pages {} memberships and {} read keyword rows in {} pages",
        t.memberships, t.keywords, t.pages
    ));
    for (i, (name, _, _)) in gen::MAILBOXES.iter().enumerate() {
        if let Some(c) = t.counts.get(&gen::mailbox(i)) {
            say(format!(
                "  {name:<9} total {:>6} unread {:>5} threads {:>6} unread threads {:>5}",
                c.total, c.unread, c.threads, c.unread_threads
            ));
        }
    }
}

/// Email/query over the whole Inbox, in the caller's snapshot: every
/// membership Mailbox/get counted, once each, newest first. A third of
/// the generated messages share their receipt time with the one before,
/// so pages end inside runs of ties.
fn walk(c: &mut conn::Conn<'_>, t: &mail::Tally) {
    let all = mail::email_query(c, gen::mailbox(0), 0, usize::MAX).unwrap();
    let total = t.counts.get(&gen::mailbox(0)).map_or(0, |c| c.total);
    assert_eq!(
        all.len() as u64,
        total,
        "Email/query walked {} of the Inbox's {total} emails",
        all.len()
    );
    let ids: std::collections::HashSet<[u8; 16]> = all.iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), all.len(), "Email/query returned an email twice");
    assert!(
        all.windows(2).all(|w| w[0].1 >= w[1].1),
        "Email/query's order is not newest first"
    );
}
