//! The server in process (DESIGN.md §15, §16, §17), for what a process
//! test cannot induce: a builder that fails after its `Begin` committed,
//! a pending migration a restarted server cannot resume, and an upload
//! whose copy into the archive fails.

use super::{Hook, Watch};
use crate::catalog::digest;
use crate::config::Config;
use crate::file::{self, NewStore};
use crate::server::admin::{self as adm, Reply};
use crate::server::{serve, Exit, Fail, Options, FAIL_BUILDER, PAUSE};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db::io::{Clock, SystemClock};
use td_db_client::client::{Client, Outcome, Refusal, Transport, TransportError};
use td_db_client::schema::Schema;
use td_db_client::wire::{AbortReason, Admin, Arg, CallIn, Kind, TxnHead, BUF};
use td_db_types::Value;
use td_primitives::sha::Digest;

const V1: &str = "store p version 1;
role app;
table t { id u32, v u32, primary key (id), }
command put(id u32, v u32) for app { insert t (id, v) values ($id, $v); }
";

fn v2() -> String {
    V1.replace("version 1", "version 2")
        .replace("primary key (id), }", "primary key (id), index by_v (v), }")
}

pub(super) struct Sock(pub(super) UnixStream);

impl Transport for Sock {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.0
            .write_all(bytes)
            .map_err(|e| TransportError::Failed(e.raw_os_error().unwrap_or(0)))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.0.read_exact(buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => TransportError::Closed,
            _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
        })
    }
}

/// How long a test waits on one read or write of a server's socket.
const SOCKET_WAIT: Duration = Duration::from_secs(20);

/// How long a server may take to end once its test has asked it to
/// stop, a loaded host's checkpoint and archive syncs included.
const SERVER_END: Duration = Duration::from_secs(300);

/// A connection to the socket at `path`, each read and write on it
/// failing past [`SOCKET_WAIT`].
fn connected(path: &Path) -> UnixStream {
    connected_with(path, SOCKET_WAIT)
}

/// A connection to the socket at `path`, each read and write on it
/// failing past `wait`: a write as well as a read, so a server that
/// stops reading fails the test rather than holding it.
pub(super) fn connected_with(path: &Path, wait: Duration) -> UnixStream {
    let s = UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(wait)).unwrap();
    s.set_write_timeout(Some(wait)).unwrap();
    s
}

pub(super) fn admin(run: &Path) -> UnixStream {
    connected(&run.join("admin/socket"))
}

/// A connection to the `app` role's socket at `run`.
fn app(run: &Path) -> UnixStream {
    connected(&run.join("app/socket"))
}

/// An admin request's status: its fields, or the refusal's message;
/// again while a generation swaps (`Busy`).
pub(super) fn call(a: &mut UnixStream, kind: Admin, body: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; BUF];
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match adm::call(a, kind, body, &mut buf, &mut |_| {}).unwrap() {
            Reply::Status(n) => {
                return adm::status(&buf[..n])
                    .map(<[u8]>::to_vec)
                    .map_err(str::to_string)
            }
            Reply::Other(Kind::Busy, _) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(10));
            }
            r => return Err(format!("{r:?}")),
        }
    }
}

pub(super) fn prepare(a: &mut UnixStream, source: &str) -> Result<Vec<u8>, String> {
    let mut body = vec![1u8];
    body.extend_from_slice(source.as_bytes());
    call(a, Admin::Prepare, &body)
}

pub(super) fn activate(a: &mut UnixStream, op: u8) -> Result<Vec<u8>, String> {
    let mut body = vec![op];
    let mut id = [0u8; 16];
    td_primitives::random::fill(&mut id).unwrap();
    body.extend_from_slice(&id);
    call(a, Admin::Activate, &body)
}

pub(super) fn stats(a: &mut UnixStream) -> String {
    let mut buf = vec![0u8; BUF];
    let mut text = vec![];
    adm::call(a, Admin::Stats, &[], &mut buf, &mut |b| {
        text.extend_from_slice(b)
    })
    .unwrap();
    String::from_utf8(text).unwrap()
}

/// `put(id, 1)`, again while a generation swaps: whether it committed.
fn put_soon(run: &Path, id: u32) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if put(run, id) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// `put(id, 1)` on a new connection: whether it committed.
fn put(run: &Path, id: u32) -> bool {
    let b = Budget::new(16 << 20).unwrap();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let stream = app(run);
    let mut c = Client::new(Sock(stream), &s, &b).unwrap();
    let epoch = c.hello(&digest(V1.as_bytes()), "t").unwrap().store_epoch;
    let st = c.statement("put").unwrap();
    let mut op_id = [0u8; 16];
    td_primitives::random::fill(&mut op_id).unwrap();
    let h = TxnHead {
        op_id,
        epoch,
        expires_ms: c.now().unwrap() + 3_600_000,
        deadline_ms: 5_000,
    };
    let args = [
        Arg::Value(Value::Uint(id.into())),
        Arg::Value(Value::Uint(1)),
    ];
    matches!(
        c.txn(
            &h,
            &[CallIn {
                statement: st,
                args: &args,
            }],
        ),
        Outcome::Committed { .. }
    )
}

/// A short parent for run directories, so that socket paths fit 107
/// bytes and pass td-fs's socket checks however long the checkout's
/// path is: the test user's, and it and every directory above it owned
/// by root or the test user and written by neither group nor others, as
/// `check_server_socket` requires of a shared socket's ancestors. Tried
/// in turn: `XDG_RUNTIME_DIR`, `HOME`, the temporary directory, and the
/// worktree's `.td-build-cache/t`, made 0700. In the check host's user
/// namespace root's directories read as the overflow UID, so none
/// qualifies there; the gate runs these tests in its private trusted
/// root (the manifest's `trusted-test-root`), whose `/` and `/tmp` are
/// the test user's.
pub(super) fn short_root() -> Option<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let trusted = |p: &Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_dir() && m.uid() == uid)
            && p.ancestors().all(|a| {
                std::fs::symlink_metadata(a).is_ok_and(|m| {
                    m.is_dir() && (m.uid() == 0 || m.uid() == uid) && m.mode() & 0o022 == 0
                })
            })
    };
    let env = ["XDG_RUNTIME_DIR", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain([std::env::temp_dir()]);
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.td-build-cache/t");
    let made = || {
        if std::fs::create_dir_all(&own).is_ok() {
            let _ = std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o700));
        }
        own.clone()
    };
    for p in env.chain(std::iter::once_with(made)) {
        if !p.is_absolute() {
            continue;
        }
        let Ok(p) = std::fs::canonicalize(&p) else {
            continue;
        };
        if p.as_os_str().len() <= 64 && trusted(&p) {
            return Some(p);
        }
    }
    None
}

/// Serve `store` while `f` runs, then stop it orderly.
fn served(store: &Path, run: &Path, f: impl FnOnce()) {
    served_with(store, run, "", f);
}

/// [`served`], `extra` added to the configuration.
fn served_with(store: &Path, run: &Path, extra: &str, f: impl FnOnce()) {
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    // Room to grow: twice the store.
    let max = 2 * std::fs::metadata(store).unwrap().len();
    let config = Config::parse(&format!(
        "connections 4\nmax-size {max}\nrole app group {g}\n{extra}"
    ))
    .unwrap();
    let opts = Options { store, run, config };
    let (exit, ()) = serving(&opts, || {
        f();
        call(&mut admin(run), Admin::Checkpoint, &[adm::STOP]).unwrap();
    });
    assert_eq!(exit, Exit::Stopped);
}

/// Serve with `opts` while `f` runs, once the admin socket answers: `f`
/// ends the server, by a stop or a failure it arms, and what it returns
/// is dropped only after the server has ended. A failed assertion, in
/// `f` or while the server starts, still stops the server and comes out
/// as itself. A server that does not end within [`SERVER_END`] fails
/// the test, as [`ended`] says.
pub(super) fn serving<T>(opts: &Options<'_>, f: impl FnOnce() -> T) -> (Exit, T) {
    serving_using(opts, serve, f)
}

fn serving_using<T>(
    opts: &Options<'_>,
    start: impl FnOnce(&Options<'_>) -> Result<Exit, Fail> + Send + 'static,
    f: impl FnOnce() -> T,
) -> (Exit, T) {
    let server = spawn_server(opts, start);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(opts.run.join("admin/socket")).is_err() {
            assert!(
                !server.is_finished() && Instant::now() < until,
                "never ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        f()
    }));
    if r.is_err() {
        stop_quietly(opts.run, || server.is_finished());
    }
    let exit = ended(server);
    let t = match r {
        Ok(t) => t,
        Err(p) => std::panic::resume_unwind(p),
    };
    assert!(
        exit.is_some(),
        "the server did not end within {SERVER_END:?} of its test's end: \
         its threads' waits are printed above"
    );
    (exit.unwrap().unwrap(), t)
}

/// `start` on a thread of its own over a copy of `opts`, not a scoped
/// one: a test can give up on a server that never ends, where a scope
/// would wait on it forever; none starts once one was given up on.
fn spawn_server(
    opts: &Options<'_>,
    start: impl FnOnce(&Options<'_>) -> Result<Exit, Fail> + Send + 'static,
) -> JoinHandle<Result<Exit, Fail>> {
    assert!(
        !super::ABANDONED.load(Ordering::SeqCst),
        "an earlier server was given up on and may still run"
    );
    let (store, run, config) = (
        opts.store.to_path_buf(),
        opts.run.to_path_buf(),
        opts.config,
    );
    std::thread::Builder::new()
        .name("td-db-test-serve".into())
        .spawn(move || {
            start(&Options {
                store: &store,
                run: &run,
                config,
            })
        })
        .unwrap()
}

/// What the server on `server` returned once it ended, within
/// [`SERVER_END`]. Past that, `None`: each of the process's threads and
/// the kernel wait it sleeps in are printed, and the server is left
/// running, so the test fails naming where it is stuck rather than
/// waiting on it, and holding every test behind it, forever. Later
/// tests that serve fail at once (`tests::ABANDONED`) rather than run
/// beside it.
fn ended(server: JoinHandle<Result<Exit, Fail>>) -> Option<Result<Exit, Fail>> {
    ended_within(server, SERVER_END)
        .map_err(|t| {
            super::ABANDONED.store(true, Ordering::SeqCst);
            eprintln!("{t}");
        })
        .ok()
}

/// What `thread` returned, once it ends within `bound`; else what
/// [`ended`] prints, the thread left running.
fn ended_within<R>(thread: JoinHandle<R>, bound: Duration) -> Result<R, String> {
    let until = Instant::now() + bound;
    while !thread.is_finished() {
        if Instant::now() >= until {
            return Err(format!(
                "the server did not end within {bound:?}; the process's threads \
                 (tid, name, state, wait):{}",
                threads()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(thread.join().unwrap())
}

/// A server that never ends is given up on at its bound, which names
/// each thread and its wait: one blocked on a lock as a deadlocked
/// server's would be is listed by name, asleep on a futex.
#[test]
fn a_server_that_never_ends_is_given_up_on_naming_its_waits() {
    let held = std::sync::Arc::new(std::sync::Mutex::new(()));
    let guard = held.lock().unwrap();
    let blocked = std::sync::Arc::clone(&held);
    let thread = std::thread::Builder::new()
        .name("td-db-stuck".into())
        .spawn(move || drop(blocked.lock()))
        .unwrap();
    let stuck = |said: &str| {
        said.lines()
            .any(|l| l.contains(" td-db-stuck S ") && l.contains("futex"))
    };
    // Asleep on the lock first, however loaded the host.
    let until = Instant::now() + Duration::from_secs(20);
    while !stuck(&threads()) {
        assert!(Instant::now() < until, "never blocked:{}", threads());
        std::thread::sleep(Duration::from_millis(10));
    }
    let said = ended_within(thread, Duration::from_millis(50)).unwrap_err();
    assert!(stuck(&said), "{said}");
    drop(guard);
}

/// Each of the process's threads, a line each: its id, name, state and
/// the kernel function it waits in (`/proc/self/task`).
fn threads() -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
        return " /proc/self/task unreadable".to_string();
    };
    for t in dir.flatten() {
        let read = |f: &str| std::fs::read_to_string(t.path().join(f)).unwrap_or_default();
        let stat = read("stat");
        // The state follows the name's closing parenthesis.
        let state = stat
            .rsplit_once(") ")
            .and_then(|(_, r)| r.split(' ').next())
            .unwrap_or("?");
        let _ = write!(
            out,
            "\n  {} {} {state} {}",
            t.file_name().to_string_lossy(),
            read("comm").trim(),
            read("wchan").trim()
        );
    }
    out
}

/// Ask the server at `run` to stop until `done`, for a while, panicking
/// at nothing: a failed assertion's path out of [`serving`].
fn stop_quietly(run: &Path, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    let mut buf = vec![0u8; BUF];
    while !done() && Instant::now() < until {
        if let Ok(mut a) = UnixStream::connect(run.join("admin/socket")) {
            let _ = a.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = a.set_write_timeout(Some(Duration::from_secs(5)));
            let _ = adm::call(
                &mut a,
                Admin::Checkpoint,
                &[adm::STOP],
                &mut buf,
                &mut |_| {},
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_recovered_store_admits_its_generations_on_the_service_root() {
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdsr").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let gid = std::fs::metadata("/proc/self").unwrap().gid();
    let opts = Options {
        store: &store,
        run: &run,
        config: Config::parse(&format!(
            "connections 2\nexecutors 1\nmax-size 128M\nrole app group {gid}\n"
        ))
        .unwrap(),
    };
    let limit = crate::server::budget_limit(&opts.config, 0);
    let root = |attempts| Budget::with_reservation_limit(limit, attempts).unwrap();
    // Measure the engine's startup cost on this store, then exercise both
    // sides of the handoff to the service with a single finite root.
    let engine_attempts = {
        let budget = root(8192);
        let disk = file::open_store(&store).unwrap().storage;
        let cache =
            td_db::cache::Cache::new(&budget, &disk, opts.config.cache_frames as usize).unwrap();
        let db =
            td_db::db::Db::new(cache, td_db::io::SystemClock::new(), &Default::default()).unwrap();
        let (_engine, _report) = td_db::engine::Engine::open_retrying(&db).unwrap();
        let mut used = 8192;
        while td_alloc::Reservations::admit_allocation(&budget).is_ok() {
            used -= 1;
        }
        used
    };
    let cache_attempts = 2 + 2 * td_db::cache::SHARDS;
    // The uploads' trigram sets and their free list.
    let sets_attempts = 1 + crate::server::upload_sets(&opts.config);
    let hub_attempts = 6 + 4 * opts.config.slots() + crate::config::ADMIN_SLOTS as usize;
    for (attempts, stage) in [
        (0, "the cache"),
        (cache_attempts, "open"),
        (cache_attempts + 2 + td_db::blob::MAX_UPLOADS, "recovery"),
        (engine_attempts, "memory"),
        (engine_attempts + sets_attempts + hub_attempts, "generation"),
    ] {
        let budget = root(attempts);
        let server = spawn_server(&opts, move |o| crate::server::serve_with_budget(o, budget));
        stop_quietly(&run, || server.is_finished());
        let result = ended(server);
        assert!(
            result.is_some(),
            "the {stage} server did not end within {SERVER_END:?}"
        );
        let result = result.unwrap();
        let observed = match &result {
            Err(Fail::Store(at, td_db::error::Error::Alloc)) | Err(Fail::Io(at, _)) => Some(*at),
            Ok(Exit::Failed) => Some("generation"),
            _ => None,
        };
        assert_eq!(observed, Some(stage), "{result:?}");
    }
    let budget = root(8192);
    let (exit, ()) = serving_using(
        &opts,
        move |o| crate::server::serve_with_budget(o, budget),
        || {
            assert!(put_soon(&run, 71));
            call(&mut admin(&run), Admin::Checkpoint, &[adm::STOP]).unwrap();
        },
    );
    assert_eq!(exit, Exit::Stopped);
}

/// A failed assertion while served stops the server and comes out as
/// the panic it was, rather than a scope waiting on the server: the
/// store then serves again.
#[test]
fn a_failed_assertion_while_served_stops_the_server() {
    // A server of the process's: none runs beside a test's hooks.
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdsf").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let r = std::panic::catch_unwind(|| {
        served(&store, &run, || {
            assert!(put(&run, 1));
            let up = UnixStream::connect(run.join("admin/socket")).is_ok();
            assert!(!up, "an assertion that fails while served");
        });
    });
    assert!(r.is_err());
    served(&store, &run, || assert!(put(&run, 2)));
}

/// A server told to stops when the wall clock jumps ahead, and nothing
/// it wrote has the time from after the jump. One that is not follows.
#[test]
fn a_clock_that_jumps_ahead_ends_the_server_and_is_not_written() {
    const JUMP: i64 = 7_200_000;
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdcj").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let new = NewStore {
        size: 64 << 20,
        log_bytes: file::default_log(64 << 20),
        schema: Some(V1.as_bytes()),
    };
    file::create(&store, &new).unwrap();
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let options = |extra: &str| Options {
        store: &store,
        run: &run,
        config: Config::parse(&format!("connections 4\nrole app group {g}\n{extra}")).unwrap(),
    };
    let with = |ahead: &'static AtomicI64| {
        move |o: &Options<'_>| {
            crate::server::AHEAD_MS.set(ahead);
            serve(o)
        }
    };
    // How far the store's clock is ahead.
    let ahead = || {
        let mut now = 0u64;
        served(&store, &run, || {
            let b = Budget::new(16 << 20).unwrap();
            let s = Schema::parse(V1.as_bytes(), &b).unwrap();
            let mut c = Client::new(Sock(app(&run)), &s, &b).unwrap();
            c.hello(&digest(V1.as_bytes()), "t").unwrap();
            now = c.now().unwrap();
        });
        i64::try_from(now).unwrap() - SystemClock::new().wall_ms()
    };
    static AHEAD: AtomicI64 = AtomicI64::new(0);
    let opts = options("clock-jump-ms 300000\n");
    let (exit, ()) = serving_using(&opts, with(&AHEAD), || {
        assert!(put(&run, 1));
        AHEAD.store(JUMP, Ordering::SeqCst);
        // Nobody asks it to end.
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(run.join("admin/socket")).is_ok() {
            assert!(Instant::now() < until, "it goes on");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    assert_eq!(exit, Exit::Stopped);
    assert!(ahead() < 60_000);
    static FOLLOWED: AtomicI64 = AtomicI64::new(0);
    let (exit, ()) = serving_using(&options(""), with(&FOLLOWED), || {
        FOLLOWED.store(JUMP, Ordering::SeqCst);
        assert!(put(&run, 1_000_000));
        call(&mut admin(&run), Admin::Checkpoint, &[adm::STOP]).unwrap();
    });
    assert_eq!(exit, Exit::Stopped);
    assert!(ahead() > 6_000_000);
}

/// Review L4: a start whose file layer could not read the newest
/// superblock pair and whose engine then could selects and opens
/// again, and serves the newer count (DESIGN.md §3).
#[test]
fn a_start_whose_engine_selects_another_superblock_opens_again() {
    use super::growth::{between_selections, hook_ran, newest_pair_damaged, put_back};
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdsr").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    file::grow(&store, 72 << 20).unwrap();
    let saved = newest_pair_damaged(&store);
    let p = store.clone();
    between_selections(&store, move || put_back(&p, &saved));
    served(&store, &run, || assert!(put(&run, 1)));
    assert!(hook_ran(&store));
    assert_eq!(file::open_store(&store).unwrap().blocks, (72 << 20) / 8192);
}

#[test]
fn a_failed_builder_cancels_its_begin_and_a_cancel_reads_the_store() {
    // `FAIL_BUILDER` has no archive to be scoped to: no other server
    // runs while it may be armed.
    let _serial = super::hooks();
    // Short and private: `TMPDIR` may be neither under a check run.
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdsv").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let src2 = v2();
    served(&store, &run, || {
        assert!(put(&run, 1));
        let mut a = admin(&run);
        prepare(&mut a, &src2).unwrap();
        // Begun, its builder failing: cancelled at once, not left
        // pending with every write `Busy`.
        let _fail = Hook::armed(&FAIL_BUILDER);
        let e = activate(&mut a, adm::BEGIN).unwrap_err();
        assert!(e.contains("begun and cancelled"), "{e}");
        assert!(stats(&mut a).contains("migration none\n"));
        assert!(put_soon(&run, 2));
        // A `Prepare` abandoned before its last frame starts over.
        let half = &src2.as_bytes()[..src2.len() / 2];
        let mut body = vec![0u8];
        body.extend_from_slice(half);
        call(&mut a, Admin::Prepare, &body).unwrap();
        stats(&mut a);
        prepare(&mut a, &src2).unwrap();
        activate(&mut a, adm::BEGIN).unwrap();
        // A `Prepare` refused while one is pending leaves nothing behind.
        let e = prepare(&mut a, &src2).unwrap_err();
        assert!(e.contains("pending"), "{e}");
        activate(&mut a, adm::CANCEL).unwrap();
        prepare(&mut a, &src2).unwrap();
        activate(&mut a, adm::BEGIN).unwrap();
    });
    // Restarted with the migration pending and a builder that fails:
    // writes wait on it, and the admin's cancel ends it from the store's
    // record, nothing prepared in this process.
    let fail = Hook::armed(&FAIL_BUILDER);
    served(&store, &run, || {
        let mut a = admin(&run);
        let until = Instant::now() + Duration::from_secs(10);
        while !stats(&mut a).contains("migration failed\n") {
            assert!(Instant::now() < until, "the resume never failed");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!put(&run, 3));
        activate(&mut a, adm::CANCEL).unwrap();
        assert!(stats(&mut a).contains("migration none\n"));
        assert!(put_soon(&run, 3));
    });
    drop(fail);
}

const VB: &str = "store p version 1;
role app;
table t { id u32, b blob, primary key (id), }
command putb(id u32, b blob) for app { insert t (id, b) values ($id, $b); }
";

/// Upload `data` on `c`: the ticket's id, or the refusal.
fn upload(c: &mut Client<'_, Sock>, data: &[u8]) -> Result<[u8; 32], td_db_client::client::Error> {
    let id: [u8; 32] = td_primitives::sha::Sha256::digest(data);
    c.blob_begin(data.len() as u64, &id, 60_000)?;
    for part in data.chunks(64 << 10) {
        c.blob_data(part)?;
    }
    c.blob_end()
}

/// Link the blob `id` as row `row`'s: whether it committed.
fn link(c: &mut Client<'_, Sock>, epoch: [u8; 16], row: u32, id: &[u8; 32]) -> bool {
    let st = c.statement("putb").unwrap();
    let mut op_id = [0u8; 16];
    td_primitives::random::fill(&mut op_id).unwrap();
    let h = TxnHead {
        op_id,
        epoch,
        expires_ms: c.now().unwrap() + 3_600_000,
        deadline_ms: 5_000,
    };
    let args = [
        Arg::Value(Value::Uint(row.into())),
        Arg::Value(Value::Blob(id)),
    ];
    matches!(
        c.txn(
            &h,
            &[CallIn {
                statement: st,
                args: &args,
            }],
        ),
        Outcome::Committed { .. }
    )
}

/// The failure hooks act on the archive a test watches alone: armed,
/// every one, while another directory is watched, a server of its own
/// archive uploads into it, copies its log and stops as if none were.
#[test]
fn hooks_armed_for_another_archive_are_not_seen() {
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdho").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(VB.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let extra = format!("archive {}\n", parent.display());
    let _serial = super::hooks();
    let other = crate::archive::At::of(&dir.path().join("elsewhere"), b"", b"").unwrap();
    let _watch = Watch::on(other);
    let _hooks = [
        &crate::archive::FAIL_TEE,
        &crate::server::FAIL_GENERATION,
        &crate::server::FAIL_SEGMENT_SYNC,
        &crate::server::PAUSE_FLAGS,
        &PAUSE,
    ]
    .map(Hook::armed);
    served_with(&store, &run, &extra, || {
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(VB.as_bytes(), &b).unwrap();
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let epoch = c.hello(&digest(VB.as_bytes()), "t").unwrap().store_epoch;
        let data = [5u8; 40_000];
        let id = upload(&mut c, &data).unwrap();
        assert!(link(&mut c, epoch, 1, &id));
        let mut a = admin(&run);
        let until = Instant::now() + Duration::from_secs(10);
        while stat_of(&stats(&mut a), "archive_behind_bytes") != 0 {
            assert!(Instant::now() < until, "never copied");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(stat_of(&stats(&mut a), "archive_stalled"), 0);
    });
    let r = crate::archive::verify_archive(on.dir.path(), &mut |_| true).unwrap();
    assert_eq!((r.links, r.findings), (1, 0));
    // None was taken by this server: each still armed for its own.
    for h in [
        &crate::archive::FAIL_TEE,
        &crate::server::FAIL_GENERATION,
        &crate::server::FAIL_SEGMENT_SYNC,
        &crate::server::PAUSE_FLAGS,
        &PAUSE,
    ] {
        assert!(h.load(Ordering::SeqCst));
    }
    assert!(!crate::server::PAUSED_FLAGS.load(Ordering::SeqCst));
}

/// Under an archive an upload's bytes are its blob's file in the
/// archive, synced, when its ticket is answered (DESIGN.md §17); one
/// whose copy fails is answered `Busy`, its ticket dropped with its
/// extents, so nothing links it, and nothing of it is left in the
/// archive.
#[test]
fn an_upload_is_in_the_archive_before_its_ticket_or_busy() {
    use td_db_client::client::Error as CError;
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdup").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(VB.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let epoch_dir = on.dir.path().to_path_buf();
    let extra = format!("archive {}\n", parent.display());
    let _serial = super::hooks();
    // The hooks act on this server's archive alone.
    let _watch = Watch::on(on.dir);
    let blob_file = |id: &[u8; 32]| {
        epoch_dir.join(std::str::from_utf8(&td_db::archive::blob_name(id)).unwrap())
    };
    let uploads_left = || {
        std::fs::read_dir(&epoch_dir)
            .unwrap()
            .filter(|e| {
                let n = e.as_ref().unwrap().file_name();
                n.to_str().unwrap().starts_with("upload-")
            })
            .count()
    };
    let linked = std::cell::Cell::new([[0u8; 32]; 4]);
    served_with(&store, &run, &extra, || {
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(VB.as_bytes(), &b).unwrap();
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let epoch = c.hello(&digest(VB.as_bytes()), "t").unwrap().store_epoch;
        let data: Vec<u8> = (0..150_000u32).map(|i| (i % 249) as u8).collect();
        let id = upload(&mut c, &data).unwrap();
        // There as the ticket is: no wait.
        assert_eq!(std::fs::read(blob_file(&id)).unwrap(), data);
        assert_eq!(uploads_left(), 0);
        assert!(link(&mut c, epoch, 1, &id));
        // The copy's publication fails: Busy, and no ticket.
        let other: Vec<u8> = data.iter().map(|b| b ^ 0x55).collect();
        let other_id: [u8; 32] = td_primitives::sha::Sha256::digest(&other);
        let fail = Hook::armed(&crate::archive::FAIL_TEE);
        let r = upload(&mut c, &other);
        assert!(!crate::archive::FAIL_TEE.load(Ordering::SeqCst));
        drop(fail);
        assert!(matches!(r, Err(CError::Refused(Refusal::Busy))), "{r:?}");
        assert!(!blob_file(&other_id).exists());
        assert_eq!(uploads_left(), 0);
        assert!(!link(&mut c, epoch, 2, &other_id), "a ticket was kept");
        // The next upload of the same bytes goes through.
        assert_eq!(upload(&mut c, &other).unwrap(), other_id);
        assert!(blob_file(&other_id).exists());
        assert!(link(&mut c, epoch, 2, &other_id));
        // Two more, linked by one transaction: an entry of two links.
        let pair = [data.len() + 1, data.len() + 2].map(|n| {
            let d: Vec<u8> = (0..n as u32).map(|i| (i % 241) as u8).collect();
            upload(&mut c, &d).unwrap()
        });
        let st = c.statement("putb").unwrap();
        let mut op_id = [0u8; 16];
        td_primitives::random::fill(&mut op_id).unwrap();
        let h = TxnHead {
            op_id,
            epoch,
            expires_ms: c.now().unwrap() + 3_600_000,
            deadline_ms: 5_000,
        };
        let args = [3u32, 4].map(|row| row.into());
        let a3 = [
            Arg::Value(Value::Uint(args[0])),
            Arg::Value(Value::Blob(&pair[0])),
        ];
        let a4 = [
            Arg::Value(Value::Uint(args[1])),
            Arg::Value(Value::Blob(&pair[1])),
        ];
        let calls = [
            CallIn {
                statement: st,
                args: &a3,
            },
            CallIn {
                statement: st,
                args: &a4,
            },
        ];
        assert!(matches!(c.txn(&h, &calls), Outcome::Committed { .. }));
        linked.set([id, other_id, pair[0], pair[1]]);
    });
    // The dropped ticket's extents went back: the store verifies whole.
    let v = file::verify(&store, &mut |_| true).unwrap();
    assert_eq!(v.findings, 0);
    // `verify-archive` reads no more once its report is lost: not past
    // a header line it could not write, nor a blob past the finding it
    // could not write about the one before.
    use crate::archive::{verify_archive, BLOBS_CHECKED};
    let checked = |line: &mut dyn FnMut(std::fmt::Arguments<'_>) -> bool| {
        BLOBS_CHECKED.with(|n| n.set(0));
        let r = verify_archive(&epoch_dir, line);
        (r, BLOBS_CHECKED.with(std::cell::Cell::get))
    };
    let (r, n) = checked(&mut |_| true);
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(n, 4);
    let mut at_blob = |a: std::fmt::Arguments<'_>| {
        let mut b = [0u8; 512];
        let _ = std::io::Write::write_fmt(&mut &mut b[..], a);
        !b.starts_with(b"blob ")
    };
    let ids = linked.get();
    // Within an entry: its first link's finding lost, not its second.
    for id in &ids[2..] {
        std::fs::remove_file(blob_file(id)).unwrap();
    }
    let (r, n) = checked(&mut at_blob);
    assert!(
        matches!(
            r,
            Err(file::FileError::Verify(crate::audit::VerifyError::Gone))
        ),
        "{r:?}"
    );
    assert_eq!(n, 3);
    for id in &ids[..2] {
        std::fs::remove_file(blob_file(id)).unwrap();
    }
    let (r, n) = checked(&mut |_| false);
    assert!(
        matches!(
            r,
            Err(file::FileError::Verify(crate::audit::VerifyError::Gone))
        ),
        "{r:?}"
    );
    assert_eq!(n, 0);
    // Across entries: the first entry's finding lost, no later read.
    let (r, n) = checked(&mut at_blob);
    assert!(
        matches!(
            r,
            Err(file::FileError::Verify(crate::audit::VerifyError::Gone))
        ),
        "{r:?}"
    );
    assert_eq!(n, 1);
}

/// A segment renamed into place whose directory sync fails does not
/// wedge the archiver (DESIGN.md §17): the next step syncs again and
/// goes on, no segment written twice; the stop drains and exits as
/// stopped; the archive verifies, holding every commit.
#[test]
fn a_failed_directory_sync_after_a_segments_rename_is_retried() {
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdbq").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let extra = format!("archive {}\n", parent.display());
    let mut last = 0;
    let _serial = super::hooks();
    // The hooks act on this server's archive alone.
    let _watch = Watch::on(on.dir);
    served_with(&store, &run, &extra, || {
        let mut a = admin(&run);
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let epoch = c.hello(&digest(V1.as_bytes()), "t").unwrap().store_epoch;
        let st = c.statement("put").unwrap();
        let mut put_on = |id: u32| {
            let mut op_id = [0u8; 16];
            td_primitives::random::fill(&mut op_id).unwrap();
            let h = TxnHead {
                op_id,
                epoch,
                expires_ms: c.now().unwrap() + 3_600_000,
                deadline_ms: 5_000,
            };
            let args = [
                Arg::Value(Value::Uint(id.into())),
                Arg::Value(Value::Uint(1)),
            ];
            let calls = [CallIn {
                statement: st,
                args: &args,
            }];
            let o = c.txn(&h, &calls);
            let committed = match o {
                Outcome::Committed { commit_seq, .. } => Some(commit_seq),
                _ => None,
            };
            assert!(committed.is_some(), "{o:?}");
            committed.unwrap_or_default()
        };
        put_on(1);
        let until = Instant::now() + Duration::from_secs(10);
        while stat_of(&stats(&mut a), "archive_behind_bytes") != 0 {
            assert!(Instant::now() < until, "never copied");
            std::thread::sleep(Duration::from_millis(20));
        }
        let fail = Hook::armed(&crate::server::FAIL_SEGMENT_SYNC);
        put_on(2);
        let until = Instant::now() + Duration::from_secs(5);
        while stat_of(&stats(&mut a), "archive_stalled") == 0 {
            assert!(Instant::now() < until, "the sync never failed");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!crate::server::FAIL_SEGMENT_SYNC.load(Ordering::SeqCst));
        drop(fail);
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let t = stats(&mut a);
            if stat_of(&t, "archive_stalled") == 0 && stat_of(&t, "archive_behind_bytes") == 0 {
                break;
            }
            assert!(Instant::now() < until, "never copying again: {t}");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The acknowledged commit: the stats publish it only after the
        // writer's maintenance step that follows the reply.
        last = put_on(3);
    });
    let r = crate::archive::verify_archive(on.dir.path(), &mut |_| true).unwrap();
    assert_eq!((r.findings, r.end.pos.seq), (0, last), "{r:?}");
    assert!(!on.dir.path().join("running").exists());
}

/// `archive-enable` again over the header it would write, a crash's or
/// a failed sync's, syncs the epoch directory before it sets the flag:
/// the header's rename is durable first.
#[test]
fn an_enable_again_over_its_own_header_syncs_its_directory() {
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdbr").unwrap();
    let store = dir.path().join("s");
    let parent = dir.path().join("a");
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    assert!(crate::archive::disable(&store).unwrap());
    crate::archive::LAST_SYNCED.with(|s| s.set(None));
    let again = crate::archive::enable(&store, &parent).unwrap();
    assert_eq!(again.start, on.start);
    let last = crate::archive::LAST_SYNCED.with(|s| s.get()).unwrap();
    assert_eq!(last.path(), on.dir.path());
}

/// The named stat's value in `text`.
pub(super) fn stat_of(text: &str, name: &str) -> u64 {
    let v = text
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse().ok());
    assert!(v.is_some(), "no {name} in {text}");
    v.unwrap_or_default()
}

/// A stalled archive holds the ring (DESIGN.md §6, §17): writes are
/// refused once the ring is full of what it has not copied, never
/// overwriting it, and go on once it copies again and a checkpoint frees
/// the ring. Nothing is lost: the archive verifies, and holds every
/// commit.
#[test]
fn a_stalled_archive_holds_the_ring_and_writes_wait_for_it() {
    // A bound that only fails a hang: the archive's segments, the
    // checkpoints and so the writer's answers are synced writes, which a
    // loaded disk can stretch for tens of seconds. Even a transaction's
    // answer can come later than its deadline: the writer judges that
    // when it takes the transaction from its queue (DESIGN.md section
    // 16), not while it syncs.
    const HANG: Duration = Duration::from_secs(120);
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdbp").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let extra = format!("archive {}\n", parent.display());
    let mut last = 0;
    let _serial = super::hooks();
    // The hooks act on this server's archive alone.
    let _watch = Watch::on(on.dir);
    served_with(&store, &run, &extra, || {
        let mut a = admin(&run);
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = connected_with(&run.join("app/socket"), HANG);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let epoch = c.hello(&digest(V1.as_bytes()), "t").unwrap().store_epoch;
        let st = c.statement("put").unwrap();
        // One connection's `put`: committed at its sequence, or refused
        // `Busy`. One the writer held queued past its deadline, as a
        // checkpoint's syncs on a loaded disk can, it drops unrun
        // (DESIGN.md section 12), so it is sent again under a new id;
        // the tenth in a row, 50 s with nothing run, fails.
        let mut put_on = |id: u32| -> Option<u64> {
            let args = [
                Arg::Value(Value::Uint(id.into())),
                Arg::Value(Value::Uint(1)),
            ];
            let calls = [CallIn {
                statement: st,
                args: &args,
            }];
            let mut late = 0;
            let o = loop {
                late += 1;
                let mut op_id = [0u8; 16];
                td_primitives::random::fill(&mut op_id).unwrap();
                let h = TxnHead {
                    op_id,
                    epoch,
                    expires_ms: c.now().unwrap() + 3_600_000,
                    deadline_ms: 5_000,
                };
                match c.txn(&h, &calls) {
                    Outcome::Aborted {
                        reason: AbortReason::Deadline,
                        ..
                    } if late < 10 => {}
                    o => break o,
                }
            };
            let busy = matches!(o, Outcome::Refused(Refusal::Busy));
            let committed = match o {
                Outcome::Committed { commit_seq, .. } => Some(commit_seq),
                _ => None,
            };
            assert!(committed.is_some() || busy, "{o:?}");
            committed
        };
        assert!(put_on(1).is_some());
        let pause = Hook::armed(&PAUSE);
        // Its next step fails, once any segment it is syncing is done.
        let until = Instant::now() + HANG;
        while stat_of(&stats(&mut a), "archive_stalled") == 0 {
            assert!(Instant::now() < until, "never stalled");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Refused once the ring is full of what the archive has not
        // copied: a checkpoint may first free what it had, then nothing
        // more, a checkpoint's while later or not.
        let mut id = 2;
        loop {
            while put_on(id).is_some() {
                id += 1;
                assert!(id < 5_000, "the ring never filled");
            }
            std::thread::sleep(Duration::from_millis(300));
            if put_on(id).is_none() {
                break;
            }
            id += 1;
        }
        let t = stats(&mut a);
        assert!(
            stat_of(&t, "archive_behind_bytes") > 256 << 10,
            "refused before the ring was full: {t}"
        );
        std::thread::sleep(Duration::from_millis(300));
        assert!(put_on(id).is_none());
        drop(pause);
        // The archive copies again, its next try at most a second away,
        // and then a checkpoint frees the ring. DESIGN.md times neither:
        // each wait ends on its event, the stall's end in `Stats` and then
        // a commit.
        let until = Instant::now() + HANG;
        while stat_of(&stats(&mut a), "archive_stalled") == 1 {
            assert!(Instant::now() < until, "never copied again");
            std::thread::sleep(Duration::from_millis(20));
        }
        let until = Instant::now() + HANG;
        // The last commit's own sequence: the stats' counter is published
        // after the writer's maintenance, so a sample may not have it yet.
        last = loop {
            if let Some(seq) = put_on(id) {
                break seq;
            }
            assert!(Instant::now() < until, "never went on: {}", stats(&mut a));
            std::thread::sleep(Duration::from_millis(20));
        };
    });
    let r = crate::archive::verify_archive(on.dir.path(), &mut |_| true).unwrap();
    assert_eq!((r.findings, r.end.pos.seq), (0, last), "{r:?}");
}

/// §10's budget figures (DESIGN.md) are the code's: each part, and the
/// whole with the defaults, rounded up to the KiB or MiB it states.
#[test]
fn the_budget_is_the_documented_one() {
    use crate::server::{
        audit_bytes, budget_limit, upload_sets, ARCHIVER_BYTES, EXEC_BYTES, SET_BYTES, SLOT_BYTES,
    };
    let kib = |b: usize| b.div_ceil(1 << 10);
    let gib = |n: u64| (n << 30) / td_db::layout::BLOCK64;
    assert_eq!(kib(SLOT_BYTES), 821);
    // An audit's: the same up to 481 GiB, 63,111,168 blocks, which its
    // bitmap's 8 MiB floor covers; past it 16 KiB a GiB more.
    for max in [0, gib(8), gib(64), gib(128), 63_111_168] {
        assert_eq!(kib(audit_bytes(max)), 19_915, "{max}");
    }
    assert!(audit_bytes(63_111_169) > audit_bytes(0));
    assert_eq!(kib(audit_bytes(gib(1024))), 28_595);
    // Section 16's "an executor and 11,723 KiB more".
    assert_eq!(kib(audit_bytes(0) - EXEC_BYTES), 11_723);
    // The offline commands' verify is for the ceiling, as is the
    // audit's part of a server under max-size 1T.
    let top = td_db::store::ceiling(td_db::freeset::Layout::REAL);
    assert_eq!(
        crate::file::VERIFY_BUDGET + crate::exec::EXPORT_EXTRA,
        crate::file::SCHEMA_BUDGET + audit_bytes(top)
    );
    assert_eq!(kib(ARCHIVER_BYTES), 8_196);
    assert_eq!(kib(SET_BYTES), 352);
    for (text, slots, mib) in [("", 130, 335), ("archive /a\n", 130, 343)] {
        let cfg = Config::parse(text).unwrap();
        assert_eq!((cfg.connections, cfg.executors), (128, 16));
        assert_eq!(cfg.slots(), slots, "{text:?}");
        assert_eq!(upload_sets(&cfg), 0, "{text:?}");
        assert_eq!(budget_limit(&cfg, 0).div_ceil(1 << 20), mib, "{text:?}");
    }
    // The audit's part is for the larger of max-size and the store.
    let at_most = Config::parse("max-size 1T\n").unwrap();
    assert_eq!(budget_limit(&at_most, 0).div_ceil(1 << 20), 344);
    let base = Config::parse("").unwrap();
    assert_eq!(budget_limit(&base, gib(1024)), budget_limit(&at_most, 0));
    assert_eq!(budget_limit(&base, gib(64)), budget_limit(&base, 0));
    // A trigram set for each upload the roles may hold, four a role by
    // default, and no more than the connections may: 1.4 MiB a role.
    let base = budget_limit(&Config::parse("").unwrap(), 0);
    for (text, sets) in [
        ("role a group 1\n", 4),
        ("role a group 1\nrole b group 1 uploads 16\n", 20),
        ("role a group 1 uploads 0\n", 0),
        (
            "connections 3\nuploads-per-connection 2\nrole a group 1 uploads 16\n",
            6,
        ),
    ] {
        let cfg = Config::parse(text).unwrap();
        assert_eq!(upload_sets(&cfg), sets, "{text:?}");
        if cfg.connections == 128 {
            assert_eq!(budget_limit(&cfg, 0) - base, sets * SET_BYTES, "{text:?}");
        }
    }
}

/// An upload still open when the server stops, orderly or failed: a
/// connection that sees its generation end before the server fails
/// leaves its slot, and the upload's unfinished copy in the archive,
/// to be dropped with the slots after the archiver is gone. The epoch
/// directory's lock is still held then, as for anything a server does
/// in the archive, and the copy's temporary is gone.
#[test]
fn an_upload_open_at_the_end_is_removed_under_the_archives_lock() {
    for (failed, paused) in [(false, false), (true, false), (false, true)] {
        upload_open_at_the_end(failed, paused);
    }
}

/// An upload open as the server stops, or fails, has its copy removed
/// with the archive's lock held, and at a stop before the archiver's
/// drain: `paused`, the connection's thread waits between its loads of
/// the hub's flags until the generation has ended, as one preempted
/// there would, and still closes its slot.
fn upload_open_at_the_end(failed: bool, paused: bool) {
    use crate::archive::{TEE_DROPS, TEE_LATE};
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdul").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(VB.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let _serial = super::hooks();
    let watch = Watch::on(on.dir);
    let uploads_left = || {
        std::fs::read_dir(on.dir.path())
            .unwrap()
            .filter(|e| {
                let n = e.as_ref().unwrap().file_name();
                n.to_str().unwrap().starts_with("upload-")
            })
            .count()
    };
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!(
        "connections 4\nmax-size 128M\nrole app group {g}\narchive {}\n",
        parent.display()
    ))
    .unwrap();
    let opts = Options {
        store: &store,
        run: &run,
        config,
    };
    let b = Budget::new(16 << 20).unwrap();
    let s = Schema::parse(VB.as_bytes(), &b).unwrap();
    // Armed, if at all, while the upload is open: reset only once the
    // server has ended, as an unwinding assertion resets it.
    let fail = Hook::unarmed(&crate::server::FAIL_GENERATION);
    let pause = Hook::unarmed(&crate::server::PAUSE_FLAGS);
    let paused_at = Hook::unarmed(&crate::server::PAUSED_FLAGS);
    let (exit, c) = serving(&opts, || {
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        c.hello(&digest(VB.as_bytes()), "t").unwrap();
        let data = [7u8; 1 << 17];
        let id: [u8; 32] = td_primitives::sha::Sha256::digest(&data);
        c.blob_begin(data.len() as u64, &id, 60_000).unwrap();
        c.blob_data(&data[..1 << 16]).unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while uploads_left() == 0 {
            assert!(Instant::now() < until, "no copy begun");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The upload's thread past its first load before the stop.
        if paused {
            pause.arm();
            let until = Instant::now() + Duration::from_secs(10);
            while !crate::server::PAUSED_FLAGS.load(Ordering::SeqCst) {
                assert!(Instant::now() < until, "never paused");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if failed {
            fail.arm();
        } else {
            call(&mut admin(&run), Admin::Checkpoint, &[adm::STOP]).unwrap();
        }
        // Open, the upload with it, until the server has ended.
        c
    });
    drop((c, fail, pause, paused_at));
    let late = TEE_LATE.load(Ordering::SeqCst);
    drop(watch);
    let want = if failed { Exit::Failed } else { Exit::Stopped };
    assert_eq!(exit, want);
    let unlocked = TEE_DROPS[0].load(Ordering::SeqCst);
    let locked = TEE_DROPS[1].load(Ordering::SeqCst);
    assert_eq!((unlocked, locked, late), (0, 1, 0), "paused {paused}");
    assert_eq!(uploads_left(), 0);
}

/// `VB` with rows of a size.
const VR: &str = "store p version 1;
role app;
table t { id u32, v bytes(..1000), b blob?, primary key (id), }
command put(id u32, v bytes(..1000)) for app { insert t (id, v) values ($id, $v); }
command putb(id u32, v bytes(..1000), b blob) for app { insert t (id, v, b) values ($id, $v, $b); }
";

/// A store of 8 MiB, growing to `max`, that fails with a transaction
/// queued, sent by what `f` returns once the writer runs nothing more:
/// what the transaction was answered.
fn failed_with_one_queued<T>(
    max: &str,
    f: impl FnOnce(&Path, &mut Client<'_, Sock>, [u8; 16]) -> T,
    held: impl FnOnce(&Path, T, &mut dyn FnMut()),
) {
    use td_db_client::client::Error as CError;
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdfq").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 8 << 20,
            log_bytes: 1 << 20,
            schema: Some(VR.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let _serial = super::hooks();
    // The hook acts on this server's archive alone.
    let _watch = Watch::on(on.dir);
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!(
        "connections 4\nmax-size {max}\ngrow-below 0\nrole app group {g}\narchive {}\n",
        parent.display()
    ))
    .unwrap();
    let opts = Options {
        store: &store,
        run: &run,
        config,
    };
    let b = Budget::new(16 << 20).unwrap();
    let s = Schema::parse(VR.as_bytes(), &b).unwrap();
    let fail = Hook::unarmed(&crate::server::FAIL_QUEUED);
    let (exit, ()) = serving(&opts, || {
        let mut c = Client::new(Sock(app(&run)), &s, &b).unwrap();
        let epoch = c.hello(&digest(VR.as_bytes()), "t").unwrap().store_epoch;
        let t = f(&run, &mut c, epoch);
        fail.arm();
        let until = Instant::now() + Duration::from_secs(20);
        while crate::server::FAIL_QUEUED.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "the writer never waited");
            std::thread::sleep(Duration::from_millis(5));
        }
        held(&run, t, &mut || {
            let o = put_rows(&mut c, epoch, u32::MAX - 1, 1);
            assert!(
                matches!(o, Outcome::Unknown(CError::Refused(Refusal::Fatal))),
                "{o:?}"
            );
        });
    });
    assert_eq!(exit, Exit::Failed);
}

/// `n` rows of 1,000 bytes from `id` on, as one transaction sent once.
fn put_rows(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: u32, n: u32) -> Outcome<'static> {
    let statement = c.statement("put").unwrap();
    let mut op_id = [0u8; 16];
    td_primitives::random::fill(&mut op_id).unwrap();
    let h = TxnHead {
        op_id,
        epoch,
        expires_ms: c.now().unwrap() + 3_600_000,
        deadline_ms: 5_000,
    };
    let v = [5u8; 1000];
    let args: Vec<_> = (id..id + n)
        .map(|id| {
            [
                Arg::Value(Value::Uint(id.into())),
                Arg::Value(Value::Bytes(&v)),
            ]
        })
        .collect();
    let calls: Vec<_> = args.iter().map(|args| CallIn { statement, args }).collect();
    match c.txn(&h, &calls) {
        Outcome::Committed { commit_seq, .. } => Outcome::Committed {
            commit_seq,
            result: &[],
        },
        Outcome::Aborted { reason, call } => Outcome::Aborted { reason, call },
        Outcome::Refused(r) => Outcome::Refused(r),
        Outcome::NotSent(e) => Outcome::NotSent(e),
        Outcome::Unknown(e) => Outcome::Unknown(e),
    }
}

/// A transaction queued as the store fails is answered `Fatal`, which
/// says that its outcome is not known, also on a connection whose last
/// one was refused for want of room: no refusal outlives its request.
#[test]
fn a_store_that_fails_says_so_after_a_refusal_for_room() {
    failed_with_one_queued(
        "0",
        |_, c, epoch| {
            let mut id = 0;
            let refused = loop {
                match put_rows(c, epoch, id, 64) {
                    Outcome::Committed { .. } => id += 64,
                    o => break o,
                }
            };
            let short = matches!(
                refused,
                Outcome::Refused(Refusal::Busy)
                    | Outcome::Aborted {
                        reason: AbortReason::Space,
                        ..
                    }
            );
            assert!(short, "{refused:?}");
        },
        |_, (), queued| queued(),
    );
}

/// A request held for room as the store fails is told that it was not
/// done; one queued beside it, `Fatal`.
#[test]
fn a_store_that_fails_ends_a_hold_for_room() {
    use td_db_client::client::Error as CError;
    failed_with_one_queued(
        "64M",
        |_, _, _| (),
        |run, (), queued| {
            std::thread::scope(|sc| {
                let h = sc.spawn(|| {
                    let b = Budget::new(16 << 20).unwrap();
                    let s = Schema::parse(VR.as_bytes(), &b).unwrap();
                    let mut c = Client::new(Sock(app(run)), &s, &b).unwrap();
                    c.hello(&digest(VR.as_bytes()), "h").unwrap();
                    c.blob_begin(9 << 20, &[7; 32], 60_000)
                });
                let until = Instant::now() + Duration::from_secs(8);
                while crate::server::HELD.load(Ordering::SeqCst) == 0 {
                    assert!(Instant::now() < until, "never held");
                    std::thread::sleep(Duration::from_millis(1));
                }
                queued();
                let r = h.join().unwrap();
                assert!(matches!(r, Err(CError::Refused(Refusal::Busy))), "{r:?}");
            });
        },
    );
}

/// `VB` with a query of the blobs.
const VBQ: &str = "store p version 1;
role app;
table t { id u32, b blob, primary key (id), }
command putb(id u32, b blob) for app { insert t (id, b) values ($id, $b); }
query blobs() for app { select id, b from t limit 16 scan 64 }
";

/// A `Begin` snapshot that expires during a blob read on it, past the
/// read's check and before its chunks are read, is answered `Busy`
/// once and ended there: `Stats` shows no snapshot age, and the next
/// query reads a new snapshot.
#[test]
fn a_snapshot_expired_mid_blob_read_ends_with_its_busy() {
    use td_db_client::client::{Continuation, Error as CError};
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdbx").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: 1 << 20,
            schema: Some(VBQ.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let extra = format!("archive {}\nsnapshot-max-ms 300\n", parent.display());
    let _serial = super::hooks();
    // The hook acts on this server's archive alone.
    let _watch = Watch::on(on.dir);
    let _expire = Hook::armed(&crate::server::EXPIRE_READ);
    served_with(&store, &run, &extra, || {
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(VBQ.as_bytes(), &b).unwrap();
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let epoch = c.hello(&digest(VBQ.as_bytes()), "t").unwrap().store_epoch;
        let data: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
        let id = upload(&mut c, &data).unwrap();
        assert!(link(&mut c, epoch, 1, &id));
        let blobs = c.statement("blobs").unwrap();
        let mut found = 0;
        c.begin(300_000).unwrap();
        c.query(blobs, &[], &mut Continuation::new(), &mut |_| found += 1)
            .unwrap();
        assert_eq!(found, 1);
        let mut out = vec![0u8; data.len()];
        let r = c.blob_read(&id, 0, &mut out);
        assert!(matches!(r, Err(CError::Refused(Refusal::Busy))), "{r:?}");
        assert_eq!(c.message(), "snapshot expired");
        let ages: Vec<u64> = stats(&mut admin(&run))
            .lines()
            .filter_map(|l| l.split("snapshot_age_ms ").nth(1))
            .map(|n| n.trim().parse().unwrap())
            .collect();
        assert!(!ages.is_empty() && ages.iter().all(|&a| a == 0), "{ages:?}");
        found = 0;
        c.query(blobs, &[], &mut Continuation::new(), &mut |_| found += 1)
            .unwrap();
        assert_eq!(found, 1);
    });
}

/// A backup's `Status` is sent with its hold and the generation's
/// `Audit` released: an export asked for once it is read, on another
/// admin connection, is served, though the backup's thread has yet to
/// go on, as one preempted there would.
#[test]
fn an_export_asked_once_a_backup_has_answered_is_served() {
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdbx").unwrap();
    let (store, run) = (dir.path().join("s"), dir.path().join("r"));
    let parent = dir.path().join("a");
    std::fs::create_dir(&run).unwrap();
    td_fs::private_dir(&parent).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 16 << 20,
            log_bytes: 1 << 20,
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let on = crate::archive::enable(&store, &parent).unwrap();
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!(
        "connections 4\nmax-size {}\nrole app group {g}\narchive {}\n",
        32 << 20,
        parent.display()
    ))
    .unwrap();
    let opts = Options {
        store: &store,
        run: &run,
        config,
    };
    let _serial = super::hooks();
    // The hooks act on this server's archive alone.
    let _watch = Watch::on(on.dir);
    let _pause = Hook::armed(&crate::server::PAUSE_STATUS);
    let paused = Hook::unarmed(&crate::server::PAUSED_STATUS);
    let (exit, ()) = serving(&opts, || {
        let mut a = admin(&run);
        assert!(put(&run, 1));
        call(&mut a, Admin::Backup, &[]).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !crate::server::PAUSED_STATUS.load(Ordering::SeqCst) {
            assert!(Instant::now() < until, "the backup's thread never paused");
            std::thread::sleep(Duration::from_millis(1));
        }
        let export = call(&mut admin(&run), Admin::Export, &[]);
        drop(paused);
        export.unwrap();
        drop(a);
        // Both admin slots may still be held as their threads see the
        // connections close: a stop refused for them is sent again.
        let mut buf = vec![0u8; BUF];
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let mut a = admin(&run);
            match adm::call(
                &mut a,
                Admin::Checkpoint,
                &[adm::STOP],
                &mut buf,
                &mut |_| {},
            ) {
                Ok(Reply::Status(n)) if adm::status(&buf[..n]).is_ok() => break,
                r => assert!(Instant::now() < until, "{r:?}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    assert_eq!(exit, Exit::Stopped);
}

/// A server running as root is refused before it opens the store or
/// makes anything: every client refuses a socket root owns.
#[test]
fn a_server_running_as_root_is_refused() {
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdrt").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    file::create(
        &store,
        &NewStore {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            schema: Some(V1.as_bytes()),
        },
    )
    .unwrap();
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let opts = Options {
        store: &store,
        run: &run,
        config: Config::parse(&format!(
            "connections 2\nmax-size 128M\nrole app group {g}\n"
        ))
        .unwrap(),
    };
    let _root = Hook::armed(&crate::server::AS_ROOT);
    let e = serve(&opts).unwrap_err().to_string();
    assert!(e.contains("must not run as root"), "{e}");
    assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0);
}

/// The effective UID a not dumpable server's `/proc/self/status`
/// names, where `/proc/self` reads as root's.
#[test]
fn the_effective_uid_is_the_status_uid_lines_second() {
    use crate::server::effective_uid;
    let status = b"Name:\ttd-db-server\nUid:\t1000\t1001\t1000\t1001\nGid:\t5\t5\t5\t5\n";
    assert_eq!(effective_uid(status), Some(1001));
    assert_eq!(effective_uid(b"Uid:\t0\t0\t0\t0\n"), Some(0));
    assert_eq!(effective_uid(b"Name:\tx\n"), None);
    assert_eq!(effective_uid(b"Uid:\t1000\n"), None);
    let own = std::fs::read("/proc/self/status").unwrap();
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    assert_eq!(effective_uid(&own), Some(uid));
}

/// `Now` answers the store clock, not the wall clock: on a store whose
/// clock stands a day ahead of the wall's, as an import's floor can,
/// it answers at least that, and a transaction whose expiry it based
/// commits instead of aborting `Expired` (DESIGN.md §16).
#[test]
fn now_answers_the_store_clock_ahead_of_the_wall() {
    use std::os::unix::fs::OpenOptionsExt;
    use td_db::io::Clock;
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new_in(&short_root().unwrap(), "tdnw").unwrap();
    let store = dir.path().join("store");
    let run = dir.path().join("run");
    std::fs::create_dir(&run).unwrap();
    let clock = td_db::io::SystemClock::new();
    let ahead = clock.wall_ms() + 86_400_000;
    {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&store)
            .unwrap();
        file::prepare_new(&f).unwrap();
        let disk = td_db::io::FileStorage::with_size(f, 0).unwrap();
        let budget = Budget::new(file::SCHEMA_BUDGET).unwrap();
        let cache = td_db::cache::Cache::new(&budget, &disk, td_db::cache::MIN_FRAMES).unwrap();
        let db = td_db::db::Db::new(cache, clock, &Default::default()).unwrap();
        let opts = td_db::store::CreateOptions {
            size: 64 << 20,
            log_bytes: file::default_log(64 << 20),
            store_id: [1; 16],
            store_epoch: [2; 16],
            now_ms: ahead,
        };
        let mut e = td_db::engine::Engine::create(&db, &opts).unwrap();
        file::bootstrap(&mut e, V1.as_bytes(), &budget).unwrap();
        e.checkpoint().unwrap();
    }
    served(&store, &run, || {
        let b = Budget::new(16 << 20).unwrap();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = app(&run);
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let now = c.now().unwrap();
        assert!(now >= u64::try_from(ahead).unwrap(), "{now} < {ahead}");
        assert!(put(&run, 1));
        // A served commit with the wall behind keeps the floor.
        let after = c.now().unwrap();
        assert!(after >= now, "{after} < {now}");
    });
}
