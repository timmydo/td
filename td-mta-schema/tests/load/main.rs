//! td-db at td-mta's production shape and load (the PostgreSQL-to-td-db
//! plan's landing 5), harness-free: a generated production-shaped
//! store built through td-mta's statements, a mixed workload over the
//! server's role sockets, Mailbox/get's counters timed and held to a
//! recount by paging that ports PostgreSQL's aggregate, commit and sync
//! latency, and a crash soak that SIGKILLs the serving process under
//! the workload, verifies the store, holds its state digest to a model
//! of what committed and its counters to the recount.
//!
//! The default run is small and quick, a smoke run whose timings mean
//! nothing; the environment scales it:
//!
//! ```text
//! TD_MTA_LOAD_FULL=1        33,000 messages, bodies to 32 MiB, 120 s
//!                           of workload, 200 timing samples
//! TD_MTA_LOAD_MESSAGES=N    the generated store's messages
//! TD_MTA_LOAD_CAP_KIB=N     the largest body drawn
//! TD_MTA_LOAD_SECONDS=N     the mixed workload's duration
//! TD_MTA_LOAD_SAMPLES=N     timing samples
//! TD_MTA_SOAK_SECONDS=N     the crash soak's duration
//! TD_MTA_SOAK_MESSAGES=N    the soak store's generated messages
//! TD_MTA_SOAK_CAP_KIB=N     the soak's largest body
//! TD_MTA_SOAK_STORE_MIB=N   the soak store's least size (it is fixed)
//! TD_MTA_SOAK_KILL_MS=N     the longest run before a kill
//! TD_MTA_LOAD_PHASES=load,soak   which phases run
//! TD_MTA_LOAD_PHASES=deployment  fixed two-hour load and crash checks.
//!                                Only seed and directory are adjustable.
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
//! return and on unwinding. Latencies are reported. The crash soak
//! checks verification and digests. Deployment also checks progress
//! every ten minutes and total submission and delivery counts.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

mod conn;
mod gen;
mod mail;
mod model;
mod server;
mod stats;
mod work;

use conn::{Committed, Log, Role};
use gen::{Plan, Rng, KIB, MIB};
use mail::Shared;
use stats::{line, summarize, Stats};
use std::io::Write as _;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use td_db_client::schema::Schema;
use td_fs::TempDir;

/// The harness's statements beside td-mta's: the clock every logged
/// Txn ends with, which the model replays it at, and Mailbox/get's
/// counts by paging, the recount the counters are held to (td-mta reads
/// the counters, mailbox_count_list): every membership of
/// the account with its email's thread, and the `$seen` and `$draft`
/// keyword rows, each by key from (`after_email`, the second column's
/// successor).
const LOAD: &str = "
command load_clock() for frontend, receive, relay, owner {
    return now();
}
query mailbox_tally(account bytes(16), seq u64, after_email bytes(16),
                    after_mailbox bytes(16))
        for frontend, owner {
    select m.mailbox_id, m.email_id, e.thread_id,
        m.changed <= $seq and e.changed <= $seq and t.changed <= $seq
            as valid
    from memberships as m
        join emails as e on e.account = m.account and e.id = m.email_id
        join threads as t on t.account = e.account and t.id = e.thread_id
    where m.account = $account
        and (m.email_id, m.mailbox_id) >= ($after_email, $after_mailbox)
    order by key limit 4096
}
query keyword_tally(account bytes(16), after_email bytes(16),
                    after_keyword text(255))
        for frontend, owner {
    select email_id, keyword, changed from keywords
    where account = $account
        and (email_id, keyword) >= ($after_email, $after_keyword)
        and keyword in ('$seen', '$draft')
    order by key limit 4096 scan 4096
}
";

fn source() -> String {
    format!("{}{LOAD}", td_mta_schema::SCHEMA)
}

struct Opts {
    seed: u64,
    dir: PathBuf,
    load: bool,
    soak: bool,
    full: bool,
    deployment: bool,
    messages: u64,
    cap: u64,
    load_seconds: u64,
    samples: usize,
    soak_seconds: u64,
    soak_messages: u64,
    soak_cap: u64,
    soak_store: u64,
    kill_ms: u64,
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
        let phases = std::env::var("TD_MTA_LOAD_PHASES").unwrap_or_else(|_| "load,soak".into());
        let deployment = phases == "deployment";
        if !deployment {
            if let Some(bad) = phases.split(',').find(|p| !matches!(*p, "load" | "soak")) {
                panic!("TD_MTA_LOAD_PHASES: no phase {bad:?}; the phases are load and soak, or deployment alone");
            }
        }
        let clock = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_secs());
        let seed = env_u64("TD_MTA_LOAD_SEED", clock);
        let dir = std::env::var_os("TD_MTA_LOAD_DIR")
            .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from);
        if deployment {
            return Opts {
                seed,
                dir,
                deployment,
                full: true,
                load: true,
                soak: true,
                messages: 33_000,
                cap: 32 * MIB,
                load_seconds: 7200,
                samples: 200,
                soak_seconds: 60,
                soak_messages: 120,
                soak_cap: 128 * KIB,
                soak_store: 256 * MIB,
                kill_ms: 1500,
            };
        }
        Opts {
            seed,
            dir,
            deployment,
            load: phases.split(',').any(|p| p == "load"),
            soak: phases.split(',').any(|p| p == "soak"),
            full,
            messages: env_u64("TD_MTA_LOAD_MESSAGES", if full { 33_000 } else { 120 }),
            cap: env_u64("TD_MTA_LOAD_CAP_KIB", if full { 32 * 1024 } else { 192 }) * KIB,
            load_seconds: env_u64("TD_MTA_LOAD_SECONDS", if full { 120 } else { 3 }),
            samples: env_u64("TD_MTA_LOAD_SAMPLES", if full { 200 } else { 10 }) as usize,
            soak_seconds: env_u64("TD_MTA_SOAK_SECONDS", 8),
            soak_messages: env_u64("TD_MTA_SOAK_MESSAGES", 60),
            soak_cap: env_u64("TD_MTA_SOAK_CAP_KIB", 128) * KIB,
            soak_store: env_u64("TD_MTA_SOAK_STORE_MIB", 96) * MIB,
            kill_ms: env_u64("TD_MTA_SOAK_KILL_MS", 1500),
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
    std::fs::create_dir_all(&o.dir).unwrap_or_else(|e| panic!("{}: {e}", o.dir.display()));
    if o.deployment {
        say("deployment uses fixed settings and ignores load and soak overrides except seed and directory");
    }
    say(format!(
        "seed {} (TD_MTA_LOAD_SEED={} replays it); stores under {} ({})",
        o.seed,
        o.seed,
        o.dir.display(),
        filesystem(&o.dir)
    ));
    prefixes(o.seed);
    if o.load {
        load_phase(&o);
    }
    if o.soak {
        soak_phase(&o);
    }
    if o.deployment {
        say(format!("deployment soak passed for seed {}", o.seed));
    }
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
    path: PathBuf,
}

fn fixture(o: &Opts, tag: &str, size: u64, max: u64) -> Fixture {
    let dir = TempDir::new_in(&o.dir, tag).unwrap_or_else(|e| panic!("{}: {e}", o.dir.display()));
    let root = server::short_root().expect("no directory for sockets that td-fs trusts");
    let run = TempDir::new_in(&root, "mtal").unwrap_or_else(|e| panic!("{}: {e}", root.display()));
    let store = server::create(dir.path(), run.path(), &source(), size, max);
    Fixture {
        path: dir.path().to_path_buf(),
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

/// The production-shaped store, its timings and the mixed workload.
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
    let log = Log::new(false);
    let plan = Plan::new(o.seed, o.messages, o.cap, now_ms());
    let sh = Shared::new(o.seed, plan);
    let stats = Stats::default();
    let stop = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let never = AtomicBool::new(false);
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
        killing: &never,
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
        "generated {} messages ({} in the Inbox, {} threads, {} of bodies, largest {}) in {gen_s:.1} s: {} commits, {} Busy answers, {} ReadBudget retries",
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
    mailbox_timing(o, &mut front);
    commit_timing(o, &mut front, &sh, &fx.path);
    drop(front);
    // The mixed workload.
    let mix = if o.deployment {
        // 16 peer keys at 120 messages per hour each (PRODUCTION.md).
        // Add a frontend writer, polling relay and three active readers.
        work::Mix {
            readers: 3,
            reader_pause: 500,
            writer_pause: 400,
            receive_pause: 1875,
            relay_pause: 500,
            paced_receive: true,
        }
    } else {
        work::Mix {
            readers: 3,
            paced_receive: false,
            reader_pause: 20,
            writer_pause: 150,
            receive_pause: 250,
            relay_pause: 200,
        }
    };
    let commits0 = log.commits.load(Ordering::Relaxed);
    let busy0 = log.busy.load(Ordering::Relaxed);
    let budget0 = log.budget_retries.load(Ordering::Relaxed);
    let abandoned0 = log.abandoned.load(Ordering::Relaxed);
    // The workload's own longest wait, not generation's.
    log.longest_busy_ms.store(0, Ordering::Relaxed);
    let mut windows = 0u64;
    let mut totals = [0; 4];
    let mut stalled = None;
    let t1 = Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| work::run(&ctx, mix, o.seed));
        while !stop.load(Ordering::Relaxed) {
            // Decide whether to sample and stop on the same reading.
            let elapsed = t1.elapsed().as_secs();
            if o.deployment && elapsed >= 600 * (windows + 1) {
                windows += 1;
                let before = totals;
                totals = stats.sample_counts(["receive", "send", "relay delivery", "Email/get"]);
                say(format!("deployment after {elapsed} s, cumulative receives, sends, deliveries, reads: {totals:?}"));
                let [received, sent, relayed, read] =
                    std::array::from_fn(|i| totals[i] - before[i]);
                // Require 90% of the 320 offered receives and sustained
                // frontend and relay progress in every ten-minute window.
                if received < 288 || sent < 40 || relayed < 40 || read < 100 {
                    stalled = Some(before);
                    break;
                }
            }
            if elapsed >= o.load_seconds {
                break;
            }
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
        "mixed workload, {:.0} s, 3 readers, a writer, a receiver, a relay: {} commits, {} Busy answers, longest Busy wait {} ms, {} ReadBudget retries, {} connections replaced to drop abandoned uploads",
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
    if o.deployment {
        let fail = |reason: String| {
            panic!(
                "{reason} (seed {})\nthe server's log:\n{}",
                o.seed,
                server::tail(&fx.store.log)
            )
        };
        if let Some(before) = stalled {
            fail(format!(
                "deployment window {windows} stalled: {before:?} to {totals:?}"
            ));
        }
        if windows != 12 {
            fail(format!(
                "deployment sampled {windows} windows instead of 12"
            ));
        }
        if totals[1] <= 1024 || totals[2] <= 1024 {
            fail(format!(
                "deployment needs over 1,024 submissions and deliveries each, got {} and {}",
                totals[1], totals[2]
            ));
        }
    }
    counted(
        &mut ctx.conn(Role::Frontend).unwrap(),
        &format!("seed {}: after the workload", o.seed),
    );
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

/// The account's sequence, in the caller's snapshot.
fn account_seq(c: &mut conn::Conn<'_>) -> u64 {
    c.rows("account_state", &[conn::by(&gen::ACCOUNT)])
        .unwrap()
        .first()
        .and_then(|r| r.first())
        .map_or(0, |v| v.u())
}

/// The counters Mailbox/get reads held to the recount by paging that
/// ports PostgreSQL's aggregate, in one snapshot; the recount.
fn counted(c: &mut conn::Conn<'_>, what: &str) -> mail::Tally {
    c.begin().unwrap();
    let seq = account_seq(c);
    let have = mail::mailbox_get(c).unwrap();
    let want = mail::mailbox_recount(c, seq).unwrap();
    c.end().unwrap();
    assert_eq!(
        have, want.counts,
        "{what}: the counters are not the recount"
    );
    want
}

/// Mailbox/get on a quiet writer as td-mta reads it, the state and the
/// counter rows in one snapshot; then the recount by paging it
/// replaced, timed beside it, and the two held equal.
fn mailbox_timing(o: &Opts, c: &mut conn::Conn<'_>) {
    let mut times = Vec::with_capacity(o.samples);
    for _ in 0..o.samples.max(1) {
        let start = Instant::now();
        c.begin().unwrap();
        account_seq(c);
        mail::mailbox_get(c).unwrap();
        c.end().unwrap();
        times.push(start.elapsed().as_nanos() as u64);
    }
    say(line(
        "Mailbox/get counts (counters), quiet",
        &summarize(&mut times),
    ));
    let mut times = Vec::new();
    for _ in 0..o.samples.clamp(1, 20) {
        let start = Instant::now();
        c.begin().unwrap();
        let seq = account_seq(c);
        mail::mailbox_recount(c, seq).unwrap();
        c.end().unwrap();
        times.push(start.elapsed().as_nanos() as u64);
    }
    say(line(
        "Mailbox/get counts by paging (the model), quiet",
        &summarize(&mut times),
    ));
    let t = counted(c, &format!("seed {}: after generation", o.seed));
    // Email/query held to the counts, in one snapshot, untimed.
    c.begin().unwrap();
    let counts = mail::mailbox_get(c).unwrap();
    walk(c, counts.get(&gen::mailbox(0)).map_or(0, |c| c.total));
    c.end().unwrap();
    say(format!(
        "  the recount pages {} memberships and {} read keyword rows in {} pages",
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

/// Commit latency as td-mta sees it, a one-email flag publication on a
/// quiet writer, and the device's 4 KiB `fdatasync` beside the store.
fn commit_timing(o: &Opts, c: &mut conn::Conn<'_>, sh: &Shared, dir: &Path) {
    let stats = Stats::default();
    let mut r = Rng::new(o.seed);
    let flags = o.samples.max(1);
    for _ in 0..flags {
        mail::flag_one(c, sh, &mut r, &stats).unwrap();
    }
    say(line(
        "commit: a one-email flag Txn",
        &stats.summary("one flag"),
    ));
    // Overwrites in place, as td-db's log writes are: the probe's 64
    // blocks are written and synced first, so that no timed write
    // extends the file, and each write stamps its block anew.
    let probe = dir.join("sync-probe");
    let f = std::fs::File::options()
        .create_new(true)
        .write(true)
        .open(&probe)
        .unwrap();
    let mut block = [0x5au8; 4096];
    for i in 0..64u64 {
        f.write_all_at(&block, i * 4096).unwrap();
    }
    f.sync_all().unwrap();
    let mut times = Vec::new();
    for i in 0..o.samples.max(1) as u64 {
        block[..8].copy_from_slice(&i.to_le_bytes());
        let start = Instant::now();
        f.write_all_at(&block, (i % 64) * 4096).unwrap();
        f.sync_data().unwrap();
        times.push(start.elapsed().as_nanos() as u64);
    }
    say(line(
        "device sync, 4 KiB write + fdatasync",
        &summarize(&mut times),
    ));
    drop(f);
    let _ = std::fs::remove_file(&probe);
}

/// The crash soak: the workload, the server SIGKILLed at a random
/// point, the store verified, restarted, the unknown operations
/// resolved, and the state digest held to the model's.
fn soak_phase(o: &Opts) {
    let size = o
        .soak_store
        .max(store_size(planned(o.seed, o.soak_messages, o.soak_cap)));
    let fx = fixture(o, "mta-soak", size, 0);
    let src = source();
    let b = budget();
    let schema = Schema::parse(src.as_bytes(), &b).unwrap();
    let digest = td_db_server::catalog::digest(src.as_bytes());
    let model_path = fx.path.join("model.store");
    let r = model::with_model(&model_path, &src, size, |m| {
        soak(o, &fx, &schema, digest, &b, m)
    });
    r.unwrap_or_else(|e| panic!("the model (seed {}): {e}", o.seed));
}

fn soak(
    o: &Opts,
    fx: &Fixture,
    schema: &Schema<'_>,
    digest: [u8; 32],
    b: &td_alloc::Budget,
    m: &mut model::Model<'_>,
) {
    let seed = o.seed;
    let log = Log::new(true);
    let plan = Plan::new(seed, o.soak_messages, o.soak_cap, now_ms());
    let sh = Shared::new(seed, plan);
    let stats = Stats::default();
    let stop = AtomicBool::new(false);
    let failure = Mutex::new(None);
    let killing = AtomicBool::new(false);
    let ctx = work::Ctx {
        run: &fx.store.run,
        schema,
        digest,
        log: log.clone(),
        sh: &sh,
        stats: &stats,
        stop: &stop,
        failure: &failure,
        budget: b,
        killing: &killing,
    };
    let mut server = server::Server::start(&fx.store);
    {
        let mut owner = ctx.conn(Role::Owner).unwrap();
        let mut front = ctx.conn(Role::Frontend).unwrap();
        mail::setup(&mut owner, &mut front, &sh).unwrap();
        mail::generate(&ctx, &mut front, &|_| {})
            .unwrap_or_else(|e| panic!("soak generation (seed {seed}): {e}"));
    }
    let mut base: Vec<Committed> = std::mem::take(&mut *log.committed.lock().unwrap());
    base.sort_by_key(|c| c.seq);
    for c in &base {
        m.apply(c)
            .unwrap_or_else(|e| panic!("seed {seed}: generation's replay: {e}"));
    }
    say(format!(
        "soak: {} messages generated, {} commits replayed into the model; {} s of cycles",
        o.soak_messages,
        base.len(),
        o.soak_seconds
    ));
    let mix = work::Mix {
        readers: 2,
        paced_receive: false,
        reader_pause: 20,
        writer_pause: 60,
        receive_pause: 80,
        relay_pause: 100,
    };
    let mut r = Rng::new(gen::derive(seed, 20, 0));
    let start = Instant::now();
    let mut cycles = 0u64;
    let (mut resolved_in, mut resolved_out) = (0u64, 0u64);
    // Even cycles verify the crashed store offline, then serve it; odd
    // ones serve it as it is, the server recovering its log, and verify
    // it after an orderly stop.
    let mut verify_times = Vec::new();
    let mut start_times = Vec::new();
    let mut recover_times = Vec::new();
    while start.elapsed() < Duration::from_secs(o.soak_seconds) || cycles < 2 {
        cycles += 1;
        let kill_after = Duration::from_millis(100 + r.below(o.kill_ms.max(101) - 100));
        stop.store(false, Ordering::Relaxed);
        killing.store(false, Ordering::Release);
        let t = Instant::now();
        let mut killed = Ok(());
        std::thread::scope(|sc| {
            sc.spawn(|| work::run(&ctx, mix, gen::derive(seed, 21, cycles)));
            while t.elapsed() < kill_after && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
            // SIGKILL to the pid recorded at the spawn. A server lost
            // before this is a failure.
            killing.store(true, Ordering::Release);
            killed = std::mem::replace(&mut server, server::Server::dead()).kill();
            stop.store(true, Ordering::Relaxed);
        });
        if let Err(e) = killed {
            panic!("seed {seed}, cycle {cycles}: {e}");
        }
        if let Some(f) = failure.lock().unwrap().take() {
            panic!(
                "seed {seed}, cycle {cycles}: the workload failed: {f}\nthe server's log:\n{}",
                server::tail(&fx.store.log)
            );
        }
        let direct = cycles % 2 == 1;
        // The recovered store's last commit, before Resolve fences any
        // operation with a commit of its own.
        let (verified, recovered) = if direct {
            let ts = Instant::now();
            server = server::Server::start(&fx.store);
            recover_times.push(ts.elapsed().as_nanos() as u64);
            let seq = ctx
                .conn(Role::Frontend)
                .and_then(|mut c| c.commit_seq())
                .unwrap_or_else(|e| {
                    panic!("seed {seed}, cycle {cycles}: the recovered commit: {e}")
                });
            (None, seq)
        } else {
            let tv = Instant::now();
            let v = server::verify(&fx.store)
                .unwrap_or_else(|e| panic!("seed {seed}, cycle {cycles}: verify: {e}"));
            verify_times.push(tv.elapsed().as_nanos() as u64);
            let ts = Instant::now();
            server = server::Server::start(&fx.store);
            start_times.push(ts.elapsed().as_nanos() as u64);
            let seq = v.commit_seq;
            (Some(v), seq)
        };
        // Resolve what the kill left unknown, by role.
        let in_flight = std::mem::take(&mut *log.in_flight.lock().unwrap());
        let mut commits = std::mem::take(&mut *log.committed.lock().unwrap());
        let mut resolved = 0u64;
        for role in Role::ALL {
            let mine: Vec<_> = in_flight.iter().filter(|f| f.txn.role == *role).collect();
            if mine.is_empty() {
                continue;
            }
            let mut c = ctx.conn(*role).unwrap();
            for f in mine {
                match c
                    .resolve(f)
                    .unwrap_or_else(|e| panic!("seed {seed}, cycle {cycles}: resolve: {e}"))
                {
                    Some(done) => {
                        resolved += 1;
                        commits.push(done);
                    }
                    None => resolved_out += 1,
                }
            }
        }
        resolved_in += resolved;
        let v = match verified {
            Some(v) => v,
            None => {
                let stopped = std::mem::replace(&mut server, server::Server::dead()).stop();
                assert!(
                    stopped,
                    "seed {seed}, cycle {cycles}: the recovered server did not stop cleanly; its log:\n{}",
                    server::tail(&fx.store.log)
                );
                let v = server::verify(&fx.store)
                    .unwrap_or_else(|e| panic!("seed {seed}, cycle {cycles}: verify: {e}"));
                server = server::Server::start(&fx.store);
                v
            }
        };
        commits.sort_by_key(|c| c.seq);
        if let Some(late) = commits.iter().find(|c| c.seq > recovered) {
            panic!(
                "seed {seed}, cycle {cycles}: commit {} ({}) was acknowledged but the recovered store ends at commit {recovered}",
                late.seq,
                late.txn.calls.first().map_or("", |c| c.0),
            );
        }
        assert!(
            v.commit_seq >= recovered,
            "seed {seed}, cycle {cycles}: the store went back from commit {recovered} to {}",
            v.commit_seq
        );
        for c in &commits {
            m.apply(c)
                .unwrap_or_else(|e| panic!("seed {seed}, cycle {cycles}: {e}"));
        }
        let want = m.digest().unwrap();
        assert!(
            want == v.state,
            "seed {seed}, cycle {cycles}: the recovered store's state digest differs from the model's \
             after {} replayed commits (store at commit {})",
            m.applied,
            v.commit_seq
        );
        counted(
            &mut ctx.conn(Role::Frontend).unwrap(),
            &format!("seed {seed}, cycle {cycles}: the recovered store"),
        );
        if cycles % 10 == 1 || o.soak_seconds <= 30 {
            say(format!(
                "soak cycle {cycles}: killed after {} ms, {} commits ({resolved} resolved committed of {} unknown), {}, store at commit {}, digest matches",
                kill_after.as_millis(),
                commits.len(),
                in_flight.len(),
                if direct {
                    "recovered by the server"
                } else {
                    "verified offline first"
                },
                v.commit_seq
            ));
        }
    }
    // A last stretch with no kill: the workload, an orderly stop, and
    // the store held to the model once more.
    killing.store(false, Ordering::Release);
    stop.store(false, Ordering::Relaxed);
    let t = Instant::now();
    std::thread::scope(|sc| {
        sc.spawn(|| work::run(&ctx, mix, gen::derive(seed, 22, 0)));
        while t.elapsed() < Duration::from_secs(2) && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
    });
    if let Some(f) = failure.lock().unwrap().take() {
        panic!(
            "seed {seed}: the last workload failed: {f}; the server's log:\n{}",
            server::tail(&fx.store.log)
        );
    }
    counted(
        &mut ctx.conn(Role::Frontend).unwrap(),
        &format!("seed {seed}: after the soak"),
    );
    assert!(
        server.stop(),
        "seed {seed}: the server did not stop cleanly; its log:\n{}",
        server::tail(&fx.store.log)
    );
    let v = server::verify(&fx.store).unwrap_or_else(|e| panic!("seed {seed}: final verify: {e}"));
    let mut rest = std::mem::take(&mut *log.committed.lock().unwrap());
    assert!(
        log.in_flight.lock().unwrap().is_empty(),
        "seed {seed}: an operation unknown with no kill"
    );
    rest.sort_by_key(|c| c.seq);
    for c in &rest {
        m.apply(c).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
    }
    assert!(
        m.digest().unwrap() == v.state,
        "seed {seed}: the final state digest differs from the model's"
    );
    let (len, alloc) = server::footprint(&fx.store.path);
    say(format!(
        "soak: {cycles} kills in {:.0} s, then {} commits with none, {} commits replayed in all, {resolved_in} unknown operations resolved committed and {resolved_out} fenced; every verify clean and every digest the model's; {} Busy answers, longest Busy wait {} ms, {} stale retries; store {} ({} allocated)",
        start.elapsed().as_secs_f64(),
        rest.len(),
        m.applied,
        log.busy.load(Ordering::Relaxed),
        log.longest_busy_ms.load(Ordering::Relaxed),
        stats_count(&stats, "stale retries"),
        mib(len),
        mib(alloc),
    ));
    say(line(
        "soak: offline verify of a crashed store",
        &summarize(&mut verify_times),
    ));
    say(line(
        "soak: start of the verified store to serving",
        &summarize(&mut start_times),
    ));
    say(line(
        "soak: recovery of the crashed store to serving",
        &summarize(&mut recover_times),
    ));
    for l in stats.report("  soak ") {
        say(l);
    }
}

fn stats_count(s: &Stats, what: &str) -> String {
    s.report("")
        .into_iter()
        .find(|l| l.starts_with(what))
        .and_then(|l| l.split_whitespace().last().map(str::to_string))
        .unwrap_or_else(|| "0".into())
}

/// Email/query over the whole Inbox, in the caller's snapshot: every
/// membership Mailbox/get counted, once each, newest first. A third of
/// the generated messages share their receipt time with the one before,
/// so pages end inside runs of ties.
fn walk(c: &mut conn::Conn<'_>, total: u64) {
    let all = mail::email_query(c, gen::mailbox(0), 0, usize::MAX).unwrap();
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
