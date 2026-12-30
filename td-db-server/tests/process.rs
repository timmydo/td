//! The serving process end to end (DESIGN.md §16, §19): the built
//! `td-db-server` binary in a temporary directory, its store created by
//! the binary, reached by td-db-client's `Client` over its role sockets
//! and by admin frames over the admin socket. Roles here share the test
//! user's group: separating two UIDs needs a second account, so the
//! sockets' owners, groups and modes are what is checked of it.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unreachable
)]

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db::{
    cache::{Cache, MIN_FRAMES},
    db::{Db, DbConfig},
    engine::Engine,
    io::{Clock, FileStorage, SystemClock},
    store::CreateOptions,
};
use td_db_client::client::{
    Client, Continuation, Error, Outcome, Refusal, Resolved, Transport, TransportError,
};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, Admin, Arg, CallIn, Kind, Resolve, TxnHead, BUF, HEAD};
use td_db_server::catalog::digest;
use td_db_server::server::admin::{self as adm, Reply};
use td_db_types::Value;
use td_fs::TempDir;

mod support;
use support::short_root;

/// Only a hang lasts this long, however slow the disk and busy the
/// processors are: one sync on a loaded disk has taken over 15 s. A wait
/// ends as soon as what it waits for comes, so the length costs time only
/// when a test fails.
const HANG: Duration = Duration::from_secs(600);

/// What an upload asks for: all the server gives, so that the disk's
/// speed does not end one.
const UPLOAD_MS: u32 = wire::UPLOAD_TIMEOUT_MAX_MS;

const V1: &str = "store p version 1;
role app;
role ro;
channel c;
table t { id u32, v u32, b blob?, primary key (id), }
command put(id u32, v u32) for app notify c { insert t (id, v) values ($id, $v); }
command putb(id u32, b blob) for app { insert t (id, v, b) values ($id, 0, $b); }
query get(id u32) for app, ro { select v from t where id = $id }
query all() for app, ro { select id, v from t limit 4096 scan 3 }
query blobs() for app { select id, b from t where b is not null limit 16 scan 64 }
";

/// `V1` with an index built over the existing rows and a query on it.
fn v2() -> String {
    V1.replace("version 1", "version 2")
        .replace("primary key (id), }", "primary key (id), index by_v (v), }")
        + "query byv(v u32) for app { select id from t where v = $v limit 256 scan 64 }\n"
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_td-db-server")
}

fn gid() -> u32 {
    std::fs::metadata("/proc/self").unwrap().gid()
}

/// A private directory for import destinations that passes the
/// importer's own directory rule (DESIGN.md §17): the destination's
/// directory the test user's and written by no group or other, each
/// directory above it root's or the test user's and written by group or
/// others only if sticky. Tried in turn: the temporary directory (on a
/// host a sticky root-owned `/tmp`, in the gate's private trusted root
/// the test user's own, where `/home` reads as the overflow UID and the
/// checkout fails), then the checkout's `.td-build-cache/t`.
fn import_dir() -> TempDir {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    let fits = |p: &Path| {
        p.ancestors().all(|a| {
            std::fs::symlink_metadata(a).is_ok_and(|m| {
                m.is_dir()
                    && (m.uid() == 0 || m.uid() == uid)
                    && (m.mode() & 0o022 == 0 || m.mode() & 0o1000 != 0)
            })
        })
    };
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("../.td-build-cache/t");
    let _ = std::fs::create_dir_all(&own);
    for p in [std::env::temp_dir(), own] {
        let Ok(p) = std::fs::canonicalize(p) else {
            continue;
        };
        if !fits(&p) {
            continue;
        }
        let Ok(d) = TempDir::new_in(&p, "tddb-import") else {
            continue;
        };
        if std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).is_ok() {
            return d;
        }
    }
    panic!(
        "no directory for import destinations: the temporary directory and the \
         checkout's .td-build-cache fail the importer's directory rule"
    )
}

/// A store and its run directory in a fresh directory under the
/// target's, on the worktree's filesystem; its run directory under a
/// short private parent (`short_root`); import destinations in a
/// private directory (`import_dir`).
struct Fixture {
    _dir: TempDir,
    _run_dir: TempDir,
    _import_dir: TempDir,
    import: PathBuf,
    store: PathBuf,
    run: PathBuf,
    config: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(schema: Option<&str>, config: &str) -> Self {
        Self::with_args(schema, config, &[])
    }

    /// A fixture whose store `create` makes with `args` besides, of 16 MiB
    /// unless they say, which grows only if `config` does ([`stated`]).
    fn with_args(schema: Option<&str>, config: &str, args: &[&str]) -> Self {
        let dir = TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "p").unwrap();
        let run_dir = TempDir::new_in(&short_root(), "tddb").unwrap();
        let import_dir = import_dir();
        let root = dir.path().to_path_buf();
        let f = Fixture {
            import: import_dir.path().to_path_buf(),
            _import_dir: import_dir,
            store: root.join("store"),
            run: run_dir.path().join("run"),
            config: root.join("config"),
            log: root.join("log"),
            _dir: dir,
            _run_dir: run_dir,
        };
        std::fs::create_dir(&f.run).unwrap();
        std::fs::write(&f.config, stated(config)).unwrap();
        let mut c = Command::new(bin());
        c.args(["create", "--store"]).arg(&f.store);
        if !args.contains(&"--size") {
            // Small: a new store is written whole and synced.
            c.args(["--size", "16M"]);
        }
        c.args(args);
        if let Some(s) = schema {
            let p = root.join("schema");
            std::fs::write(&p, s).unwrap();
            c.arg("--schema").arg(p);
        }
        assert!(c.status().unwrap().success());
        f
    }

    fn socket(&self, role: &str) -> PathBuf {
        self.run.join(role).join("socket")
    }

    /// Start serving and wait until the admin socket answers.
    fn start(&self) -> Server {
        self.start_store(&self.store)
    }

    /// `serve` on `store` with this fixture's run directory and config.
    fn start_store(&self, store: &Path) -> Server {
        let mut c = Command::new(bin());
        c.args(["serve", "--store"])
            .arg(store)
            .arg("--run")
            .arg(&self.run)
            .arg("--config")
            .arg(&self.config);
        self.spawn(c)
    }

    /// `start`, under a file-size limit of `limit` bytes with `SIGXFSZ`
    /// ignored, so that a write past it fails `EFBIG` as a filesystem's
    /// own maximum does: `sh` sets both, and an ignored signal stays
    /// ignored across its `exec` of the server. The host needs `sh` and
    /// `/proc`, and nothing else: the limit is checked in the server's
    /// `/proc/PID/limits`.
    fn start_limited(&self, limit: u64) -> Server {
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!(
                "ulimit -f {} && trap '' XFSZ && exec \"$0\" \"$@\"",
                limit / fsize_unit()
            ))
            .arg(bin())
            .args(["serve", "--store"])
            .arg(&self.store)
            .arg("--run")
            .arg(&self.run)
            .arg("--config")
            .arg(&self.config);
        let child = self.spawn(c);
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", child.id())).unwrap();
        assert!(
            limits.lines().any(|l| l.starts_with("Max file size")
                && l.split_whitespace().nth(3) == Some(&limit.to_string())),
            "{limits}"
        );
        child
    }

    /// Spawn `c`, its standard error to the log, and wait until the
    /// admin socket answers.
    fn spawn(&self, mut c: Command) -> Server {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let child = c
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut child = Server(child);
        let until = Instant::now() + HANG;
        loop {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("the server exited {s}: {}", self.log_text());
            }
            if let Ok(mut s) = UnixStream::connect(self.socket("admin")) {
                let mut buf = vec![0u8; BUF];
                if let Ok(Reply::Status(_)) =
                    adm::call(&mut s, Admin::Stats, &[], &mut buf, &mut |_| {})
                {
                    return child;
                }
            }
            assert!(Instant::now() < until, "never ready: {}", self.log_text());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// `td-db-server stop`, and the server's exit.
    fn stop(&self, mut child: Server) -> ExitStatus {
        let o = cli(&[
            std::ffi::OsStr::new("stop"),
            std::ffi::OsStr::new("--run"),
            self.run.as_os_str(),
        ]);
        assert!(o.status.success(), "stop: {}", self.log_text());
        wait(&mut child)
    }

    /// An admin connection the server admitted. A slot is freed when its
    /// connection's thread sees the close, so one this test, or `start`'s
    /// probe, closed a moment ago may still hold one of the two: a
    /// `Busy` is the server's answer then, and the connection is made
    /// again.
    fn admin(&self) -> UnixStream {
        let until = Instant::now() + HANG;
        let mut buf = vec![0u8; BUF];
        loop {
            let mut s = self.admin_once();
            match adm::call(&mut s, Admin::Stats, &[], &mut buf, &mut |_| {}) {
                Ok(Reply::Status(_)) => return s,
                Ok(Reply::Other(Kind::Busy, _)) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                r => panic!("no admin slot: {r:?}"),
            }
        }
    }

    /// An admin connection, admitted or not.
    fn admin_once(&self) -> UnixStream {
        let s = UnixStream::connect(self.socket("admin")).unwrap();
        s.set_read_timeout(Some(HANG)).unwrap();
        s
    }
}

/// Run the binary with `args`, made again while the admin socket
/// answers `Busy` (`Fixture::admin` says why): its output, its standard
/// error passed on.
fn cli(args: &[&std::ffi::OsStr]) -> std::process::Output {
    let until = Instant::now() + HANG;
    loop {
        let o = Command::new(bin()).args(args).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        if o.status.code() == Some(1) && err.contains("Busy: connections") && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        eprint!("{err}");
        return o;
    }
}

/// A served child, killed and reaped if a failed test leaves it
/// running: the pid this test spawned, never one matched by name.
struct Server(Child);

impl std::ops::Deref for Server {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Once reaped, std's kill signals nothing.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait(child: &mut Child) -> ExitStatus {
    let until = Instant::now() + HANG;
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < until, "the server did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The client's transport over a role socket.
struct Sock(UnixStream);

impl Transport for Sock {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.0
            .write_all(bytes)
            .map_err(|e| TransportError::Failed(e.raw_os_error().unwrap_or(0)))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TransportError> {
        self.0.read_exact(buf).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => TransportError::Closed,
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
                TransportError::TimedOut
            }
            _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
        })
    }
}

fn budget() -> Budget {
    Budget::new(64 << 20).unwrap()
}

fn connect<'s>(f: &Fixture, role: &str, s: &'s Schema<'s>, b: &Budget) -> Client<'s, Sock> {
    let stream = UnixStream::connect(f.socket(role)).unwrap();
    stream.set_read_timeout(Some(HANG)).unwrap();
    Client::new(Sock(stream), s, b).unwrap()
}

fn op_id(n: u8) -> [u8; 16] {
    let mut id = [0u8; 16];
    td_primitives::random::fill(&mut id).unwrap();
    id[0] = n;
    id
}

fn head(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: [u8; 16]) -> TxnHead {
    TxnHead {
        op_id: id,
        epoch,
        expires_ms: c.now().unwrap() + 3_600_000,
        deadline_ms: 5_000,
    }
}

/// `calls` as one transaction under `head`'s deadline, its result
/// dropped, sent again under a new id while it is answered `Aborted`
/// `Deadline`. On a loaded disk a checkpoint's or a growth's syncs can
/// hold the writer's queue past a transaction's deadline, and the engine
/// drops it unrun, or aborts it at its next call if the deadline passes
/// as it runs (DESIGN.md section 12): either way a first send's abort
/// applied nothing (section 16, "Protocol"). One answered so for `HANG`
/// is returned: a writer that answers transactions but never runs them.
/// Every other outcome is returned as it is.
fn txn_run(
    c: &mut Client<'_, Sock>,
    epoch: [u8; 16],
    tag: u8,
    calls: &[CallIn<'_>],
) -> Outcome<'static> {
    let until = Instant::now() + HANG;
    loop {
        let h = head(c, epoch, op_id(tag));
        let o = match c.txn(&h, calls) {
            Outcome::Committed { commit_seq, .. } => Outcome::Committed {
                commit_seq,
                result: &[],
            },
            Outcome::Aborted { reason, call } => Outcome::Aborted { reason, call },
            Outcome::Refused(r) => Outcome::Refused(r),
            Outcome::NotSent(e) => Outcome::NotSent(e),
            Outcome::Unknown(e) => Outcome::Unknown(e),
        };
        match o {
            Outcome::Aborted {
                reason: wire::AbortReason::Deadline,
                ..
            } if Instant::now() < until => {}
            o => return o,
        }
    }
}

/// `calls` committed as one transaction, as [`txn_run`] sends it.
#[track_caller]
fn commit(c: &mut Client<'_, Sock>, epoch: [u8; 16], tag: u8, calls: &[CallIn<'_>]) {
    let o = txn_run(c, epoch, tag, calls);
    assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
}

fn put(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: u32, v: u32) -> Result<u64, String> {
    let st = c.statement("put").unwrap();
    let args = [
        Arg::Value(Value::Uint(id.into())),
        Arg::Value(Value::Uint(v.into())),
    ];
    let calls = [CallIn {
        statement: st,
        args: &args,
    }];
    match txn_run(c, epoch, 1, &calls) {
        Outcome::Committed { commit_seq, .. } => Ok(commit_seq),
        o => Err(format!("{o:?}")),
    }
}

/// Every `(id, v)` of `all()`, paged to its end.
fn all(c: &mut Client<'_, Sock>) -> Vec<(u64, u64)> {
    let st = c.statement("all").unwrap();
    let mut cont = Continuation::new();
    let mut out = vec![];
    let mut pages = 0;
    loop {
        let d = c
            .query(st, &[], &mut cont, &mut |r| {
                let (Some(Value::Uint(id)), Some(Value::Uint(v))) = (r.get(0), r.get(1)) else {
                    panic!("a row of another shape");
                };
                out.push((id, v));
            })
            .unwrap();
        pages += 1;
        if !d.partial {
            break;
        }
        assert!(pages < 10_000);
    }
    out
}

/// `config`, and `max-size 0` unless it names a `max-size`: a store grows
/// only in a test that says so. A growth writes, syncs and checkpoints in
/// the background of what a test counts and times. A test that needs its
/// store fixed names `max-size 0` itself, and says why.
fn stated(config: &str) -> String {
    if config
        .lines()
        .any(|l| l.split_whitespace().next() == Some("max-size"))
    {
        config.to_owned()
    } else {
        format!("{config}\nmax-size 0\n")
    }
}

fn config(extra: &str) -> String {
    let g = gid();
    format!(
        "connections 8\ncache-frames 2048\nrole app group {g} quota 6\nrole ro group {g}\n{extra}"
    )
}

#[test]
fn a_store_serves_its_roles_over_their_sockets() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    // The sockets: each role's group-shared, the admin's private.
    let g = gid();
    for role in ["app", "ro"] {
        let d = std::fs::metadata(f.run.join(role)).unwrap();
        let s = std::fs::symlink_metadata(f.socket(role)).unwrap();
        assert_eq!((d.mode() & 0o7777, d.gid()), (0o750, g), "{role}");
        assert_eq!((s.mode() & 0o7777, s.gid()), (0o660, g), "{role}");
        td_fs::check_server_socket(&f.socket(role)).unwrap();
    }
    let d = std::fs::metadata(f.run.join("admin")).unwrap();
    assert_eq!(d.mode() & 0o7777, 0o700);
    td_fs::check_private_socket(&f.socket("admin")).unwrap();

    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let ready = app.hello(&dg, "t").unwrap();
    assert_eq!(ready.schema_version, 1);
    assert_eq!(ready.limits.statement_deadline_ms, 5_000);
    // Half the configured 2,048 frames (DESIGN.md §12).
    assert_eq!(ready.limits.txn_pages, 1_024);
    let epoch = ready.store_epoch;
    for id in 1..=10 {
        put(&mut app, epoch, id, id * 10).unwrap();
    }
    // `scan 3`: pages of at most three rows, to the end.
    let rows = all(&mut app);
    assert_eq!(
        rows,
        (1..=10u32)
            .map(|i| (u64::from(i), u64::from(i) * 10))
            .collect::<Vec<_>>()
    );

    // A role holds only its grants.
    let mut ro = connect(&f, "ro", &s, &b);
    ro.hello(&dg, "r").unwrap();
    assert_eq!(all(&mut ro).len(), 10);
    assert_eq!(put(&mut ro, epoch, 99, 0), Err("Refused(Denied)".into()));
    let mut wrong = connect(&f, "ro", &s, &b);
    assert_eq!(
        wrong.hello(&digest(b"another"), "w").err(),
        Some(Error::Refused(Refusal::SchemaChanged))
    );

    // A connection lost right after its `Txn` was sent: `Resolve`
    // finds what became of it. One dropped past its deadline, or not yet
    // begun, is absent, and never commits later: `Resolve` fenced its id.
    // So another is sent, under a new id.
    let until = Instant::now() + HANG;
    loop {
        let id = op_id(7);
        let st = s.statement("put").unwrap();
        let args = [Arg::Value(Value::Uint(500)), Arg::Value(Value::Uint(5))];
        let h = TxnHead {
            op_id: id,
            epoch,
            expires_ms: app.now().unwrap() + 3_600_000,
            deadline_ms: 5_000,
        };
        let mut buf = vec![0u8; BUF];
        let n = wire::encode_txn(
            &mut buf,
            &s,
            &h,
            &[CallIn {
                statement: st,
                args: &args,
            }],
        )
        .unwrap();
        let mut raw = UnixStream::connect(f.socket("app")).unwrap();
        let mut hb = vec![0u8; BUF];
        let hn = wire::Request::Hello {
            protocol: wire::PROTOCOL,
            digest: &dg,
            name: "lost",
        }
        .encode(&mut hb)
        .unwrap();
        raw.write_all(&hb[..hn]).unwrap();
        raw.read_exact(&mut hb[..HEAD]).unwrap();
        raw.write_all(&buf[..n]).unwrap();
        drop(raw);
        std::thread::sleep(Duration::from_millis(300));
        let expires_ms = h.expires_ms;
        let r = app.resolve(&Resolve {
            op_id: id,
            epoch,
            expires_ms,
        });
        match r {
            Resolved::Committed { .. } => break,
            Resolved::Absent if Instant::now() < until => {}
            r => panic!("{r:?}"),
        }
    }
    let v = app.statement("get").unwrap();
    let mut got = vec![];
    app.query(
        v,
        &[Arg::Value(Value::Uint(500))],
        &mut Continuation::new(),
        &mut |r| {
            got.push(match r.get(0) {
                Some(Value::Uint(x)) => x,
                _ => u64::MAX,
            })
        },
    )
    .unwrap();
    assert_eq!(got, [5]);

    // Wait: woken by a commit that notifies its channel.
    let mut counters = [0u64; 1];
    app.wait(&[(0, 0)], 1_000, &mut counters).unwrap();
    let since = counters[0];
    let writer = std::thread::spawn({
        let path = f.socket("app");
        move || {
            std::thread::sleep(Duration::from_millis(200));
            let b = budget();
            let s = Schema::parse(V1.as_bytes(), &b).unwrap();
            let stream = UnixStream::connect(path).unwrap();
            let mut c = Client::new(Sock(stream), &s, &b).unwrap();
            let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
            put(&mut c, e, 600, 6).unwrap();
        }
    });
    // The commit may take longer than a wait lasts; the wait that sees it
    // ends before its time.
    let until = Instant::now() + HANG;
    let took = loop {
        let start = Instant::now();
        let most = wire::WAIT_MAX_MS;
        app.wait(&[(0, since)], most, &mut counters).unwrap();
        if counters[0] != since {
            break start.elapsed();
        }
        assert!(Instant::now() < until, "never woken");
    };
    assert_eq!(counters[0], since + 1);
    assert!(took < Duration::from_millis(wire::WAIT_MAX_MS.into()));
    writer.join().unwrap();

    // A blob: uploaded, linked by a transaction, read in a snapshot.
    let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7) as u8).collect();
    let bid = digest(&data);
    app.blob_begin(data.len() as u64, &bid, UPLOAD_MS).unwrap();
    for c in data.chunks(wire::BLOB_DATA_MAX) {
        app.blob_data(c).unwrap();
    }
    let ticket = app.blob_end().unwrap();
    assert_eq!(ticket, bid);
    let pb = s.statement("putb").unwrap();
    let args = [
        Arg::Value(Value::Uint(700)),
        Arg::Value(Value::Blob(&ticket)),
    ];
    let calls = [CallIn {
        statement: pb,
        args: &args,
    }];
    commit(&mut app, epoch, 2, &calls);
    let mut out = vec![0u8; 200_000];
    // Outside a snapshot no handle is held.
    assert_eq!(
        app.blob_read(&bid, 0, &mut out).err(),
        Some(Error::Aborted(wire::AbortReason::Invalid))
    );
    app.begin(10_000).unwrap();
    let bl = s.statement("blobs").unwrap();
    let mut ids = vec![];
    app.query(bl, &[], &mut Continuation::new(), &mut |r| {
        if let Some(Value::Blob(id)) = r.get(1) {
            ids.push(*id);
        }
    })
    .unwrap();
    assert_eq!(ids, [bid]);
    let n = app.blob_read(&bid, 0, &mut out).unwrap();
    assert_eq!(&out[..n], &data[..n]);
    app.end().unwrap();

    // Stats over the admin socket.
    let mut a = f.admin();
    let mut buf = vec![0u8; BUF];
    let mut text = vec![];
    let r = adm::call(&mut a, Admin::Stats, &[], &mut buf, &mut |b| {
        text.extend_from_slice(b)
    })
    .unwrap();
    assert_eq!(r, Reply::Status(1));
    let text = String::from_utf8(text).unwrap();
    assert!(text.contains("version 1\n"), "{text}");
    assert!(text.contains("connections app "), "{text}");
    // An admin request on a role socket, and a role's on the admin's.
    let mut raw = UnixStream::connect(f.socket("ro")).unwrap();
    assert_eq!(
        adm::call(&mut raw, Admin::Stats, &[], &mut buf, &mut |_| {}).unwrap(),
        Reply::Other(Kind::Denied, "the admin socket's".len())
    );
    drop((app, ro, wrong));
    assert!(f.stop(child).success());
}

#[test]
fn a_role_past_its_quota_is_busy_and_idle_connections_close() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!(
            "connections 3\nrole app group {g} quota 1\n\
             role ro group {g} idle-ms 300\nrole ghost group {g}\n"
        ),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut first = connect(&f, "app", &s, &b);
    first.hello(&dg, "1").unwrap();
    // The second of a role with a quota of one: one `Busy`, then closed.
    let mut second = UnixStream::connect(f.socket("app")).unwrap();
    second.set_read_timeout(Some(HANG)).unwrap();
    let mut frame = vec![];
    second.read_to_end(&mut frame).unwrap();
    let (h, body) = wire::split(&frame).unwrap();
    assert_eq!(h.kind, Kind::Busy);
    assert_eq!(frame.len(), HEAD + body.len());
    // A client is told so, also if the server had closed when it asked.
    for pause in [100, 100, 0, 0, 0, 0] {
        let mut more = connect(&f, "app", &s, &b);
        std::thread::sleep(Duration::from_millis(pause));
        assert_eq!(
            more.hello(&dg, "2").err(),
            Some(Error::Refused(Refusal::Busy))
        );
        assert_eq!(more.message(), "connections");
        assert!(more.now().is_err());
    }
    // The admin's two slots are its own.
    let mut a1 = f.admin();
    let mut a2 = f.admin();
    let mut buf = vec![0u8; BUF];
    for a in [&mut a1, &mut a2] {
        assert!(matches!(
            adm::call(a, Admin::Stats, &[], &mut buf, &mut |_| {}),
            Ok(Reply::Status(_))
        ));
    }
    let mut a3 = f.admin_once();
    let mut frame = vec![];
    a3.read_to_end(&mut frame).unwrap();
    assert_eq!(wire::split(&frame).unwrap().0.kind, Kind::Busy);
    drop((a1, a2));
    // A connection idle past its role's limit is closed.
    let mut idle = connect(&f, "ro", &s, &b);
    idle.hello(&dg, "i").unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert!(idle.now().is_err());
    // A role the schema does not declare.
    let mut ghost = connect(&f, "ghost", &s, &b);
    assert_eq!(
        ghost.hello(&dg, "g").err(),
        Some(Error::Refused(Refusal::Denied))
    );
    drop((first, ghost));
    assert!(f.stop(child).success());
}

/// Send `source` as `Prepare` frames of `chunk` bytes; the last answer's
/// status fields.
fn prepare(a: &mut UnixStream, source: &[u8], chunk: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; BUF];
    let parts: Vec<&[u8]> = source.chunks(chunk).collect();
    for (i, p) in parts.iter().enumerate() {
        let mut body = vec![u8::from(i + 1 == parts.len())];
        body.extend_from_slice(p);
        let r = adm::call(a, Admin::Prepare, &body, &mut buf, &mut |_| {}).unwrap();
        let Reply::Status(n) = r else {
            return Err(format!("{r:?}"));
        };
        let fields = adm::status(&buf[..n]).map_err(str::to_string)?.to_vec();
        if i + 1 == parts.len() {
            return Ok(fields);
        }
        assert_eq!(adm::u32_at(&fields, 0), Some(((i + 1) * chunk) as u32));
    }
    unreachable!()
}

fn activate(a: &mut UnixStream, op: u8) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; BUF];
    let mut body = vec![op];
    body.extend_from_slice(&op_id(op));
    match adm::call(a, Admin::Activate, &body, &mut buf, &mut |_| {}).unwrap() {
        Reply::Status(n) => adm::status(&buf[..n])
            .map(<[u8]>::to_vec)
            .map_err(str::to_string),
        r => Err(format!("{r:?}")),
    }
}

#[test]
fn an_admin_migration_builds_while_clients_write_and_activates() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s1 = Schema::parse(V1.as_bytes(), &b).unwrap();
    let d1 = digest(V1.as_bytes());
    let mut c = connect(&f, "app", &s1, &b);
    let epoch = c.hello(&d1, "c").unwrap().store_epoch;
    for id in 1..=300 {
        put(&mut c, epoch, id, id % 7).unwrap();
    }
    let src2 = v2();
    let mut a = f.admin();
    assert_eq!(
        activate(&mut a, adm::ACTIVATE),
        Err("nothing is prepared".into())
    );
    let fields = prepare(&mut a, src2.as_bytes(), 300).unwrap();
    assert_eq!(fields[0], 1, "an index over existing rows is built");
    assert_eq!(adm::u64_at(&fields, 1), Some(2));
    assert_eq!(adm::u32_at(&fields, 9 + 4 * 3), Some(1), "indexes_built");
    assert_eq!(
        activate(&mut a, adm::ACTIVATE),
        Err("begin it first".into())
    );
    let before = stat(&f, "migration_idle_ms");
    activate(&mut a, adm::BEGIN).unwrap();
    assert_eq!(stat(&f, "migration_rows_most"), 300);
    // Wait for real progress before activation. Bound successful writes
    // so even a fast writer fits byv's limit alongside the 43 old hits.
    let (started, first) = std::sync::mpsc::channel();
    let (activated, changed) = std::sync::mpsc::channel();
    let path = f.socket("app");
    let writer = std::thread::spawn(move || {
        let b = budget();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = UnixStream::connect(path).unwrap();
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
        let mut n = 0;
        for id in 1000.. {
            if n == 128 {
                changed.recv_timeout(HANG).unwrap();
            }
            match put(&mut c, e, id, 3) {
                Ok(_) => {
                    n += 1;
                    assert!(n <= 128);
                    if n == 1 {
                        started.send(()).unwrap();
                    }
                }
                Err(o) => {
                    assert_eq!(o, "Refused(SchemaChanged)");
                    return n;
                }
            }
        }
        n
    });
    first.recv_timeout(HANG).unwrap();
    let until = Instant::now() + HANG;
    let done = loop {
        match activate(&mut a, adm::ACTIVATE) {
            Ok(fields) => break fields,
            Err(m) => assert!(Instant::now() < until, "never activated: {m}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(adm::u64_at(&done, 8), Some(2));
    // Every row there was, and some of those written since.
    assert!(stat(&f, "migration_rows") >= 300);
    assert!(stat(&f, "migration_rows_most") >= stat(&f, "migration_rows"));
    // It idled for all the writes before it began.
    assert!(before > 0);
    // A writer already refused by the new schema has dropped its receiver.
    let _ = activated.send(());
    let written = writer.join().unwrap();
    assert!(written > 0);
    // The old schema's connection is told; a new one binds version 2.
    assert_eq!(
        put(&mut c, epoch, 5000, 1),
        Err("Refused(SchemaChanged)".into())
    );
    let s2 = Schema::parse(src2.as_bytes(), &b).unwrap();
    let mut c2 = connect(&f, "app", &s2, &b);
    assert_eq!(
        c2.hello(&d1, "old").err(),
        Some(Error::Refused(Refusal::SchemaChanged))
    );
    let mut c2 = connect(&f, "app", &s2, &b);
    assert_eq!(
        c2.hello(&digest(src2.as_bytes()), "new")
            .unwrap()
            .schema_version,
        2
    );
    let q = c2.statement("byv").unwrap();
    let mut hits = 0u64;
    let mut cont = Continuation::new();
    loop {
        let d = c2
            .query(q, &[Arg::Value(Value::Uint(3))], &mut cont, &mut |_| {
                hits += 1
            })
            .unwrap();
        if !d.partial {
            break;
        }
    }
    // Rows of v 3 from before (id % 7 == 3) and every one written
    // during the build.
    let before = (1..=300).filter(|i| i % 7 == 3).count() as u64;
    assert_eq!(hits, before + written);
    drop((c, c2));
    assert!(f.stop(child).success());
}

/// A migration whose index may not fit is refused before it begins, and
/// the store takes writes as before; once the store may grow it begins.
/// `migration_idle_ms` runs until then and starts again.
#[test]
fn a_migration_without_room_for_its_index_does_not_begin() {
    let v1 = "store p version 1;\nrole app;\n\
        table t { id u32, v text(1000), primary key (id), }\n\
        command put(id u32, v text(1000)) for app \
        { insert t (id, v) values ($id, $v); }\n";
    let v2 = v1
        .replace("version 1", "version 2")
        .replace("primary key (id), }", "primary key (id), index by_v (v), }");
    let small = config("max-size 0\n");
    let f = Fixture::with_args(Some(v1), &small, &["--size", "16M"]);
    let mut child = f.start();
    let b = budget();
    let s = Schema::parse(v1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let epoch = c.hello(&digest(v1.as_bytes()), "c").unwrap().store_epoch;
    let st = s.statement("put").unwrap();
    let text = "x".repeat(1000);
    let mut rows = 0;
    let mut put = |c: &mut Client<'_, Sock>| {
        let args: Vec<_> = (rows..rows + 16)
            .map(|id| [Value::Uint(id), Value::Text(&text)].map(Arg::Value))
            .collect();
        let calls: Vec<_> = args
            .iter()
            .map(|args| CallIn {
                statement: st,
                args,
            })
            .collect();
        rows += 16;
        txn_run(c, epoch, 1, &calls)
    };
    let most = stat(&f, "usable_bytes");
    while stat(&f, "usable_bytes") > most / 5 {
        assert!(matches!(put(&mut c), Outcome::Committed { .. }));
    }
    let mut a = f.admin();
    prepare(&mut a, v2.as_bytes(), 4096).unwrap();
    // Nobody was asked to begin yet.
    assert_eq!(field(&stats(&f), "migration"), "prepared");
    let refused = activate(&mut a, adm::BEGIN).unwrap_err();
    assert!(
        refused.starts_with("no room: its indexes may take "),
        "{refused}"
    );
    let left = stat(&f, "usable_bytes");
    assert!(
        refused.ends_with(&format!(" and the store and its disk have {left}")),
        "{refused}"
    );
    assert_eq!(field(&stats(&f), "migration"), "refused");
    assert_eq!(stat(&f, "migration_rows_most"), 0);
    let needs = refused.split_ascii_whitespace().nth(6).unwrap();
    let needs: u64 = needs.parse().unwrap();
    assert_eq!(stat(&f, "migration_short_bytes"), needs - left);
    assert!(matches!(put(&mut c), Outcome::Committed { .. }));
    let idle = stat(&f, "migration_idle_ms");
    assert!(idle <= stat(&f, "uptime_ms"));
    // Whoever asks again prepares again, and nobody reads meanwhile that
    // nothing is or was refused.
    std::thread::scope(|scope| {
        let asks = scope.spawn(|| {
            for _ in 0..200 {
                prepare(&mut a, v2.as_bytes(), 4096).unwrap();
            }
        });
        while !asks.is_finished() {
            let now = stats(&f);
            assert_eq!(field(&now, "migration"), "refused");
            assert_ne!(field(&now, "migration_short_bytes"), "0");
        }
    });
    // What it lacked goes with what was prepared.
    prepare(&mut a, b"store q", 4096).unwrap_err();
    assert_eq!(field(&stats(&f), "migration"), "none");
    assert_eq!(stat(&f, "migration_short_bytes"), 0);
    drop((c, a));
    assert!(f.stop(child).success());

    std::fs::write(&f.config, config("max-size 64M\n")).unwrap();
    child = f.start();
    let mut a = f.admin();
    prepare(&mut a, v2.as_bytes(), 4096).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(stat(&f, "migration_idle_ms") >= 50);
    activate(&mut a, adm::BEGIN).unwrap();
    assert_eq!(stat(&f, "migration_rows_most"), rows);
    drop(a);
    child.kill().unwrap();
    child.wait().unwrap();
    // A server that takes it up never says that there is none.
    child = f.start();
    assert_ne!(field(&stats(&f), "migration"), "none");
    let mut a = f.admin();
    until("its builds", || activate(&mut a, adm::ACTIVATE).is_ok());
    assert_eq!(stat(&f, "version"), 2);
    assert!(stat(&f, "migration_rows") <= rows);
    assert_eq!(stat(&f, "migration_short_bytes"), 0);
    assert!(f.stop(child).success());
}

/// A `Txn` carries at most 520 calls (DESIGN.md §12): that many
/// commit through the writer, their resend is answered from a receipt
/// listing each, an abort names a call past 255, and one more is not
/// sent.
#[test]
fn a_txn_of_its_most_calls_commits_and_names_each() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let epoch = c.hello(&digest(V1.as_bytes()), "t").unwrap().store_epoch;
    let st = s.statement("put").unwrap();
    let most = wire::CALLS_MAX as u32;
    let args = |ids: &mut dyn Iterator<Item = u32>| -> Vec<[Arg<'static>; 2]> {
        ids.map(|id| {
            [
                Arg::Value(Value::Uint(id.into())),
                Arg::Value(Value::Uint(1)),
            ]
        })
        .collect()
    };
    fn calls_of<'a>(st: u16, args: &'a [[Arg<'static>; 2]]) -> Vec<CallIn<'a>> {
        args.iter()
            .map(|a| CallIn {
                statement: st,
                args: a,
            })
            .collect()
    }
    let rows = args(&mut (0..most));
    let until = Instant::now() + HANG;
    let (h, seq) = loop {
        let h = head(&mut c, epoch, op_id(1));
        match c.txn(&h, &calls_of(st, &rows)) {
            Outcome::Committed { commit_seq, .. } => break (h, commit_seq),
            // As `txn_run` does.
            Outcome::Aborted {
                reason: wire::AbortReason::Deadline,
                ..
            } if Instant::now() < until => {}
            o => panic!("{o:?}"),
        }
    };
    match c.txn(&h, &calls_of(st, &rows)) {
        Outcome::Committed { commit_seq, .. } => assert_eq!(commit_seq, seq),
        o => panic!("{o:?}"),
    }
    assert_eq!(all(&mut c).len(), wire::CALLS_MAX);
    // The last call puts row 0 again: the conflict names it.
    let last = args(&mut (most..2 * most - 1).chain([0]));
    assert_eq!(
        txn_run(&mut c, epoch, 2, &calls_of(st, &last)),
        Outcome::Aborted {
            reason: wire::AbortReason::Constraint(0),
            call: most as u16 - 1,
        }
    );
    let over = args(&mut (most..=2 * most));
    let h = head(&mut c, epoch, op_id(3));
    assert!(matches!(
        c.txn(&h, &calls_of(st, &over)),
        Outcome::NotSent(Error::Request(_))
    ));
    assert_eq!(all(&mut c).len(), wire::CALLS_MAX);
    drop(c);
    assert!(f.stop(child).success());
}

/// Protocol 4 cannot decode ReadBudget. Refuse it at Hello.
#[test]
fn a_hello_of_the_previous_protocol_is_denied() {
    assert_eq!(wire::PROTOCOL, 5);
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let dg = digest(V1.as_bytes());
    let mut raw = UnixStream::connect(f.socket("app")).unwrap();
    raw.set_read_timeout(Some(HANG)).unwrap();
    let mut b = vec![0u8; BUF];
    let n = wire::Request::Hello {
        protocol: 4,
        digest: &dg,
        name: "old",
    }
    .encode(&mut b)
    .unwrap();
    raw.write_all(&b[..n]).unwrap();
    raw.read_exact(&mut b[..HEAD]).unwrap();
    let head = wire::Head::parse(&b[..HEAD]).unwrap();
    let mut body = vec![0u8; head.body];
    raw.read_exact(&mut body).unwrap();
    assert_eq!(
        wire::Answer::decode(head, &body),
        Ok(wire::Answer::Denied("protocol"))
    );
    drop(raw);
    assert!(f.stop(child).success());
}

#[test]
fn a_stop_is_orderly_and_a_kill_recovers() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    // A second server on the same store is refused.
    let second = Command::new(bin())
        .args(["serve", "--store"])
        .arg(&f.store)
        .arg("--run")
        .arg(&f.run)
        .arg("--config")
        .arg(&f.config)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(second.code(), Some(1));
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    {
        let mut c = connect(&f, "app", &s, &b);
        let e = c.hello(&dg, "c").unwrap().store_epoch;
        for id in 1..=5 {
            put(&mut c, e, id, id).unwrap();
        }
    }
    assert_eq!(f.stop(child).code(), Some(0));
    assert!(!f.socket("app").exists());
    let mut child = f.start();
    {
        let mut c = connect(&f, "app", &s, &b);
        let e = c.hello(&dg, "c").unwrap().store_epoch;
        assert_eq!(all(&mut c).len(), 5);
        for id in 6..=10 {
            put(&mut c, e, id, id).unwrap();
        }
    }
    // SIGKILL to the pid this test spawned: what was acknowledged
    // survives.
    child.kill().unwrap();
    child.wait().unwrap();
    let child = f.start();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&dg, "c").unwrap();
    assert_eq!(all(&mut c).len(), 10);
    drop(c);
    assert!(f.stop(child).success());
}

#[test]
fn a_store_without_a_schema_takes_its_first_online() {
    let f = Fixture::new(None, &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    assert_eq!(
        c.hello(&digest(V1.as_bytes()), "c").err(),
        Some(Error::Refused(Refusal::SchemaChanged))
    );
    let mut a = f.admin();
    let fields = prepare(&mut a, V1.as_bytes(), 4096).unwrap();
    assert_eq!(fields[0], 0, "a first version builds nothing");
    activate(&mut a, adm::ACTIVATE).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(V1.as_bytes()), "c").unwrap().store_epoch;
    put(&mut c, e, 1, 1).unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// A clock that was two hours ahead when it made a store.
struct Ahead(SystemClock);
impl Clock for Ahead {
    fn wall_ms(&self) -> i64 {
        self.0.wall_ms() + 7_200_000
    }
    fn monotonic_ns(&self) -> u64 {
        self.0.monotonic_ns()
    }
}

#[test]
fn a_store_whose_clock_is_ahead_is_still_maintained() {
    let f = Fixture::new(None, &config(""));
    {
        // Over the file `create` made, which has the flag btrfs needs.
        let mut open = std::fs::OpenOptions::new();
        let file = open.read(true).write(true).open(&f.store).unwrap();
        let storage = FileStorage::with_size(file, 0).unwrap();
        let clock = Ahead(SystemClock::new());
        let opts = CreateOptions {
            size: 64 * MIB,
            log_bytes: 16 * MIB,
            store_id: [1; 16],
            store_epoch: [2; 16],
            now_ms: clock.wall_ms(),
        };
        let cache = Cache::new(&budget(), &storage, MIN_FRAMES).unwrap();
        let db = Db::new(cache, clock, &DbConfig::default()).unwrap();
        Engine::create(&db, &opts).unwrap().checkpoint().unwrap();
    }
    let child = f.start();
    let mut a = f.admin();
    prepare(&mut a, V1.as_bytes(), 4096).unwrap();
    activate(&mut a, adm::ACTIVATE).unwrap();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&digest(V1.as_bytes()), "c").unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// `V1` as version 2 with a query no bound holds.
fn unbounded() -> String {
    V1.replace("version 1", "version 2") + "query every() for app { select id from t }\n"
}

/// `prepare --run` of `src`, written beside the fixture's store.
fn prepare_cli(f: &Fixture, src: &str) -> std::process::Output {
    let p = f._dir.path().join("next.tdb");
    std::fs::write(&p, src).unwrap();
    cli(&[
        os("prepare"),
        os("--run"),
        f.run.as_os_str(),
        os("--schema"),
        p.as_os_str(),
    ])
}

/// `create --schema` says why a source is refused: its step, the kind
/// of rule, its line and column, and the message.
#[test]
fn create_names_where_and_why_a_schema_is_refused() {
    let dir = TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "s").unwrap();
    let create = |name: &str, src: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, src).unwrap();
        let o = Command::new(bin())
            .args(["create", "--size", "8M", "--store"])
            .arg(dir.path().join(format!("{name}.store")))
            .arg("--schema")
            .arg(&p)
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1));
        String::from_utf8_lossy(&o.stderr).into_owned()
    };
    let err = create("bad", "store x version 1; table");
    assert!(
        err.contains("schema: does not validate at 1:25 (Syntax): expected a table name"),
        "{err}"
    );
    let err = create("unbounded", &unbounded());
    assert!(
        err.contains(
            "schema: does not plan at 11:40 (Unbounded): a lookup that is not a full \
             unique key needs `limit N`"
        ),
        "{err}"
    );
    // One the catalog refuses says why, with no place to name.
    let program =
        format!("{V1}command fill() for migration {{ update t set v = 1 where id = 1; }}\n");
    let err = create("program", &program);
    assert!(
        err.contains("schema: a store's first version declares no migration command"),
        "{err}"
    );
}

/// `prepare` says why a source is refused as `create` does, and which
/// difference a classification refuses (DESIGN.md §15, §16).
#[test]
fn prepare_names_where_and_why_a_migration_is_refused() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let refused = |src: &str, said: &str| {
        let o = prepare_cli(&f, src);
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{err}");
        assert!(err.contains(said), "{said}: {err}");
    };
    refused(
        "store p version 2; table",
        "refused: the source does not validate at 1:25 (Syntax): expected a table name",
    );
    refused(
        &unbounded(),
        "refused: the source does not plan at 11:40 (Unbounded): a lookup that is not a \
         full unique key needs `limit N`",
    );
    let dropped: String = V1
        .replace("version 1", "version 2")
        .replace(" b blob?,", "")
        .lines()
        .filter(|l| !l.contains("putb") && !l.contains("blobs"))
        .map(|l| format!("{l}\n"))
        .collect();
    refused(
        &dropped,
        "refused: the migration is refused at 5:1 (Offline): removing a column is not online",
    );
    refused(
        &format!("{V1}-- again\n"),
        "refused: the migration is refused (Lineage): the active version again: \
         declare the next",
    );
    assert!(f.stop(child).success());
}

/// `prepare` names each count of what a migration changes.
#[test]
fn prepare_names_its_changes() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let o = prepare_cli(&f, &v2());
    assert!(o.status.success());
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "prepared version 2, to begin; changes: indexes built 1, statements added 1\n"
    );
    assert!(f.stop(child).success());
}

#[test]
fn the_command_line_refuses_what_it_cannot_do() {
    let dir = TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "c").unwrap();
    let store = dir.path().join("store");
    let bad = dir.path().join("bad.tdb");
    std::fs::write(&bad, "store x version 1; table").unwrap();
    // A schema that does not validate leaves no file behind.
    let s = Command::new(bin())
        .args(["create", "--size", "64M", "--store"])
        .arg(&store)
        .arg("--schema")
        .arg(&bad)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(s.code(), Some(1));
    assert!(!store.exists());
    let s = Command::new(bin())
        .args(["create", "--size", "64M", "--store"])
        .arg(&store)
        .status()
        .unwrap();
    assert!(s.success());
    // An existing store is never overwritten.
    let before = std::fs::metadata(&store).unwrap().len();
    let s = Command::new(bin())
        .args(["create", "--size", "128M", "--store"])
        .arg(&store)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(s.code(), Some(1));
    assert_eq!(std::fs::metadata(&store).unwrap().len(), before);
    // Grown offline.
    let s = Command::new(bin())
        .args(["grow", "--to", "96M", "--store"])
        .arg(&store)
        .status()
        .unwrap();
    assert!(s.success());
    assert_eq!(std::fs::metadata(&store).unwrap().len(), 96 << 20);
    // A configuration it cannot parse, and usage.
    let config = dir.path().join("config");
    std::fs::write(&config, "connections 0\n").unwrap();
    let s = Command::new(bin())
        .args(["serve", "--store"])
        .arg(&store)
        .arg("--run")
        .arg(dir.path())
        .arg("--config")
        .arg(&config)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(s.code(), Some(2));
    let s = Command::new(bin())
        .arg("bogus")
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(s.code(), Some(2));
}

/// `put`'s commits from another connection until `stop` is set, so that
/// the writer is busy between pops.
fn busy_writer(
    f: &Fixture,
    stop: Arc<AtomicBool>,
    commits: Arc<AtomicU64>,
) -> std::thread::JoinHandle<()> {
    let path = f.socket("app");
    std::thread::spawn(move || {
        let b = budget();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = UnixStream::connect(path).unwrap();
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
        let mut id = 10_000;
        // On a loaded host a put can wait out its deadline behind the
        // admins' checkpoints, and `put` sends it again.
        while !stop.load(Ordering::Relaxed) {
            put(&mut c, e, id, 1).unwrap();
            id += 1;
            commits.fetch_add(1, Ordering::Relaxed);
        }
    })
}

#[test]
fn concurrent_admin_requests_are_each_answered_and_a_stop_ends_the_server() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let stop = Arc::new(AtomicBool::new(false));
    let commits = Arc::new(AtomicU64::new(0));
    let w = busy_writer(&f, stop.clone(), commits.clone());
    // Both admin slots queue checkpoints together, many times: each is
    // answered, whichever pop takes them. No barrier: one lost answer
    // must fail its own thread, not hold the other's. The read timeout
    // leaves room for a loaded host while still catching a lost answer.
    // Each thread samples the writer's commits after its first answer
    // and before its last request: (first, last).
    let admins: Vec<_> = (0..2)
        .map(|_| {
            let mut a = f.admin();
            a.set_read_timeout(Some(HANG)).unwrap();
            let commits = commits.clone();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; BUF];
                let (mut first, mut last) = (0, 0);
                for i in 0..300 {
                    if i == 299 {
                        last = commits.load(Ordering::Relaxed);
                    }
                    let r = adm::call(&mut a, Admin::Checkpoint, &[0], &mut buf, &mut |_| {});
                    assert!(matches!(r, Ok(Reply::Status(_))), "{r:?}");
                    if i == 0 {
                        first = commits.load(Ordering::Relaxed);
                    }
                }
                (first, last)
            })
        })
        .collect();
    let mut lost = false;
    let (mut first, mut last) = (0, u64::MAX);
    for a in admins {
        match a.join() {
            Ok((f, l)) => (first, last) = (first.max(f), last.min(l)),
            Err(_) => lost = true,
        }
    }
    stop.store(true, Ordering::Relaxed);
    w.join().unwrap();
    // Groups went on committing while both admins' checkpoints queued.
    assert!(
        lost || last > first,
        "no put committed among the checkpoints"
    );
    // A lost answer would also hold its connection's thread: the stop
    // must still end the server.
    assert!(f.stop(child).success());
    assert!(!lost, "an admin request went unanswered");
}

#[test]
fn a_request_longer_than_the_idle_limit_leaves_the_connection_open() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!("connections 4\nrole app group {g} idle-ms 300\nrole ro group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&digest(V1.as_bytes()), "c").unwrap();
    let mut counters = [0u64; 1];
    c.wait(&[(0, 0)], 1, &mut counters).unwrap();
    // A wait of five idle limits, answered, then a pause of half of one:
    // idle time runs from the answer, not from the request's last byte.
    c.wait(&[(0, counters[0])], 1_500, &mut counters).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    c.now().unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// Upload `data` on `c`: its ticket, or the refusal.
fn upload(c: &mut Client<'_, Sock>, data: &[u8], timeout_ms: u32) -> Result<[u8; 32], Error> {
    c.blob_begin(data.len() as u64, &digest(data), timeout_ms)?;
    c.blob_data(data)?;
    c.blob_end()
}

/// Blobs of `data(row)`, each linked as its row, sixteen a commit: the
/// most uploads a configuration lets a connection hold.
fn put_blobs(
    c: &mut Client<'_, Sock>,
    epoch: [u8; 16],
    rows: std::ops::Range<u32>,
    data: impl Fn(u32) -> Vec<u8>,
) -> Vec<[u8; 32]> {
    let statement = c.statement("putb").unwrap();
    let mut all = vec![];
    for some in rows.collect::<Vec<_>>().chunks(16) {
        let first = all.len();
        for &row in some {
            all.push(upload_retrying(c, &data(row)).unwrap());
        }
        let args: Vec<_> = some
            .iter()
            .zip(&all[first..])
            .map(|(&row, id)| [Value::Uint(row.into()), Value::Blob(id)].map(Arg::Value))
            .collect();
        let calls: Vec<_> = args.iter().map(|args| CallIn { statement, args }).collect();
        commit(c, epoch, 24, &calls);
    }
    all
}

/// Rows deleted by `del`, 64 a commit.
fn delete_rows(c: &mut Client<'_, Sock>, epoch: [u8; 16], rows: impl Iterator<Item = u32>) {
    let statement = c.statement("del").unwrap();
    let args: Vec<_> = rows
        .map(|row| [Arg::Value(Value::Uint(row.into()))])
        .collect();
    let calls: Vec<_> = args.iter().map(|args| CallIn { statement, args }).collect();
    for some in calls.chunks(64) {
        commit(c, epoch, 25, some);
    }
}

#[test]
fn a_snapshot_refuses_a_page_beyond_its_handle_limit() {
    let source = format!("{V1}query page(lo u32, hi u32) for app {{ select b from t where id >= $lo and id < $hi limit 1025 scan 1026 }}
        query wide() for app {{ select b,b,b,b,b,b,b,b,b from t order by key limit 1025 }}");
    let g = gid();
    let cfg = format!(
        "connections 4\nuploads-per-connection 16\nrole app group {g} uploads 16\n\
         role ro group {g}\n"
    );
    let f = Fixture::with_args(Some(&source), &cfg, &["--size", "32M"]);
    let child = f.start();
    let b = budget();
    let s = Schema::parse(source.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let epoch = c
        .hello(&digest(source.as_bytes()), "c")
        .unwrap()
        .store_epoch;
    let page = s.statement("page").unwrap();
    let handles = put_blobs(&mut c, epoch, 0..1025, |n| {
        u64::from(n).to_le_bytes().to_vec()
    });
    let query = |c: &mut Client<'_, Sock>, lo, hi| {
        let args = [Arg::Value(Value::Uint(lo)), Arg::Value(Value::Uint(hi))];
        c.query(page, &args, &mut Continuation::new(), &mut |_| {})
            .map(|d| d.rows)
    };
    let mut out = [0; 8];
    c.begin(10_000).unwrap();
    // Nine projections force an earlier Rows frame onto the wire.
    // Even a handle delivered in that frame must remain ungranted.
    let mut seen = 0;
    assert_eq!(
        c.query(
            s.statement("wide").unwrap(),
            &[],
            &mut Continuation::new(),
            &mut |_| seen += 1
        ),
        Err(Error::Aborted(wire::AbortReason::Handles))
    );
    assert!(seen > 0);
    assert_eq!(
        c.blob_read(&handles[0], 0, &mut out),
        Err(Error::Aborted(wire::AbortReason::Invalid))
    );
    assert_eq!(query(&mut c, 0, 1023), Ok(1023));
    assert_eq!(
        query(&mut c, 1023, 1025),
        Err(Error::Aborted(wire::AbortReason::Handles))
    );
    // Neither new handle was granted. Previous grants remain valid.
    for id in &handles[1023..] {
        assert_eq!(
            c.blob_read(id, 0, &mut out),
            Err(Error::Aborted(wire::AbortReason::Invalid))
        );
    }
    assert_eq!(c.blob_read(&handles[0], 0, &mut out), Ok(8));
    assert_eq!(query(&mut c, 1023, 1024), Ok(1));
    assert_eq!(query(&mut c, 0, 1024), Ok(1024));
    assert_eq!(c.blob_read(&handles[1023], 0, &mut out), Ok(8));
    c.end().unwrap();
    assert_eq!(query(&mut c, 0, 1025), Ok(1025));
    c.begin(10_000).unwrap();
    assert_eq!(query(&mut c, 1024, 1025), Ok(1));
    assert_eq!(c.blob_read(&handles[1024], 0, &mut out), Ok(8));
    c.end().unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// An upload the store has no room for, and that nothing held would
/// free, aborts `Space`, not `Busy`, which a caller would retry for
/// ever; a smaller one still fits. Room another upload holds is `Busy`
/// until it ends. The store does not grow (`max-size 0`).
#[test]
fn an_upload_past_the_free_space_aborts_space() {
    let f = Fixture::with_args(Some(V1), &config("max-size 0\n"), &["--size", "8M"]);
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&digest(V1.as_bytes()), "c").unwrap();
    assert_eq!(
        c.blob_begin(7 << 20, &[7; 32], UPLOAD_MS).err(),
        Some(Error::Aborted(wire::AbortReason::Space))
    );
    upload(&mut c, b"small", UPLOAD_MS).unwrap();
    c.blob_begin(3 << 20, &[3; 32], UPLOAD_MS).unwrap();
    let mut d = connect(&f, "app", &s, &b);
    d.hello(&digest(V1.as_bytes()), "d").unwrap();
    assert_eq!(
        d.blob_begin(3 << 20, &[4; 32], UPLOAD_MS).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    assert_eq!(d.message(), "the uploads hold the room");
    drop(c);
    // c's thread gives its reservation back once it sees the close.
    let start = Instant::now();
    while let Err(err) = d.blob_begin(3 << 20, &[4; 32], UPLOAD_MS) {
        assert_eq!(err, Error::Refused(Refusal::Busy));
        assert!(start.elapsed() < HANG, "{}", d.message());
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(d);
    assert!(f.stop(child).success());
}

/// An upload refused for room a delete's release holds presses the
/// writer to checkpoint: sent again it is taken well inside the 60 s
/// checkpoint interval, with no admin checkpoint (DESIGN.md §6). The
/// store does not grow (`max-size 0`), so the checkpoint alone makes
/// the room.
#[test]
fn an_upload_waiting_on_a_checkpoint_presses_for_one() {
    const BLOBS: &str = "store p version 1;
role app;
table t { id u32, b blob, primary key (id), }
command putb(id u32, b blob) for app { insert t (id, b) values ($id, $b); }
command del(id u32) for app { delete from t where id = $id; }
";
    let g = gid();
    let f = Fixture::with_args(
        Some(BLOBS),
        &format!("connections 4\nmax-size 0\nrole app group {g}\n"),
        &["--size", "8M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(BLOBS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(BLOBS.as_bytes()), "c").unwrap().store_epoch;
    let blob = |n: u8| vec![n; 2 << 20];
    put_blob(&mut c, e, 1, &blob(1));
    put_blob(&mut c, e, 2, &blob(2));
    let del = c.statement("del").unwrap();
    let args = [Arg::Value(Value::Uint(1))];
    let calls = [CallIn {
        statement: del,
        args: &args,
    }];
    commit(&mut c, e, 5, &calls);
    // Room only once the delete's release is reclaimed.
    let want = 1 << 20;
    assert_eq!(
        c.blob_begin(want, &[3; 32], UPLOAD_MS).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    assert_eq!(c.message(), "space awaits a checkpoint");
    let start = Instant::now();
    while let Err(err) = c.blob_begin(want, &[3; 32], UPLOAD_MS) {
        assert_eq!(err, Error::Refused(Refusal::Busy));
        assert!(start.elapsed() < HANG, "no checkpoint took the release");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(c);
    assert!(f.stop(child).success());
}

/// A schema whose rows take 1000 bytes, with blobs beside them.
const ROOM: &str = "store r version 1;
role app;
table t { id u32, v bytes(..1000), b blob?, primary key (id), }
command put(id u32, v bytes(..1000)) for app { insert t (id, v) values ($id, $v); }
command putb(id u32, v bytes(..1000), b blob) for app { insert t (id, v, b) values ($id, $v, $b); }
";

/// The `Stats` space lines, in their order after `barrier`.
const SPACE_LINES: &[&str] = &[
    "size_bytes",
    "size_max_bytes",
    "prefix_bytes",
    "used_bytes",
    "pending_bytes",
    "upload_bytes",
    "free_bytes",
    "reserve_bytes",
    "usable_bytes",
    "space_refusals",
    "grow_state",
    "grow_target_bytes",
    "grow_filled_bytes",
    "grows",
    "grow_failures",
    "disk_free_bytes",
];

/// `grow_state`'s values, by the number `space` gives each.
const GROW_STATES: &[&str] = &["off", "idle", "filling", "waiting", "at-max"];

/// The space lines of a `Stats` report, checked to add up: the size is
/// the prefix, used, pending, upload and free bytes, and what is usable
/// the free bytes less the reserve.
fn space(f: &Fixture) -> std::collections::BTreeMap<&'static str, u64> {
    let text = stats(f);
    let lines: Vec<&str> = text.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with("barrier "))
        .unwrap_or_else(|| panic!("no barrier in {text}"));
    let v: std::collections::BTreeMap<&'static str, u64> = SPACE_LINES
        .iter()
        .enumerate()
        .map(|(i, &k)| {
            let line = lines.get(at + 1 + i).copied().unwrap_or_default();
            let v = line.strip_prefix(k).and_then(|r| r.strip_prefix(' '));
            let n: u64 = match k {
                "grow_state" => v
                    .and_then(|v| GROW_STATES.iter().position(|&s| s == v))
                    .map(|i| i as u64),
                _ => v.and_then(|n| n.parse().ok()),
            }
            .unwrap_or_else(|| panic!("{k} after barrier in {text}"));
            (k, n)
        })
        .collect();
    assert_eq!(
        v["size_bytes"],
        v["prefix_bytes"]
            + v["used_bytes"]
            + v["pending_bytes"]
            + v["upload_bytes"]
            + v["free_bytes"],
        "{text}"
    );
    assert!(v["size_max_bytes"] >= v["size_bytes"], "{text}");
    // A target only while filling or waiting, and nothing filled past
    // the maximum.
    let state = GROW_STATES[v["grow_state"] as usize];
    assert_eq!(
        v["grow_target_bytes"] > 0,
        state == "filling" || (state == "waiting" && v["grow_target_bytes"] > 0),
        "{text}"
    );
    assert!(
        v["size_bytes"] + v["grow_filled_bytes"] <= v["size_max_bytes"],
        "{text}"
    );
    if state == "off" {
        assert_eq!(v["size_max_bytes"], v["size_bytes"], "{text}");
    }
    assert_eq!(
        v["usable_bytes"],
        v["free_bytes"].saturating_sub(v["reserve_bytes"]),
        "{text}"
    );
    v
}

/// `ROOM`'s `put` of 1000-byte rows, `rows` calls from `id` in one
/// transaction: its outcome, sent again while dropped past
/// its deadline (`txn_run`).
fn put_rows(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: u32, rows: u32) -> Outcome<'static> {
    let st = c.statement("put").unwrap();
    let v = vec![5u8; 1000];
    let args: Vec<[Arg<'_>; 2]> = (id..id + rows)
        .map(|id| {
            [
                Arg::Value(Value::Uint(id.into())),
                Arg::Value(Value::Bytes(&v)),
            ]
        })
        .collect();
    let calls: Vec<CallIn<'_>> = args
        .iter()
        .map(|a| CallIn {
            statement: st,
            args: a,
        })
        .collect();
    txn_run(c, epoch, 7, &calls)
}

/// `Stats`'s space lines add up while uploads, some in progress and
/// some linked, and commits run beside each other.
#[test]
fn the_stats_space_lines_add_up_under_uploads_and_commits() {
    let g = gid();
    let f = Fixture::with_args(
        Some(ROOM),
        &format!("connections 4\nmax-size 16M\nrole app group {g}\n"),
        &["--size", "8M"],
    );
    let child = f.start();
    let dg = digest(ROOM.as_bytes());
    let first = space(&f);
    assert_eq!(first["size_bytes"], 8 << 20);
    // The store may grow, to twice its size, and has no need to.
    assert_eq!(
        (
            GROW_STATES[first["grow_state"] as usize],
            first["size_max_bytes"]
        ),
        ("idle", 16 << 20)
    );
    assert_eq!(first["space_refusals"], 0);
    assert!(first["usable_bytes"] > 0, "{first:?}");
    let (mut reads, mut uploading, mut grew) = (0, false, false);
    std::thread::scope(|sc| {
        let writer = sc.spawn(|| {
            let b = budget();
            let s = Schema::parse(ROOM.as_bytes(), &b).unwrap();
            let mut c = connect(&f, "app", &s, &b);
            let e = c.hello(&dg, "w").unwrap().store_epoch;
            for id in 0..200 {
                let o = put_rows(&mut c, e, id, 1);
                assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
            }
        });
        let uploader = sc.spawn(|| {
            let b = budget();
            let s = Schema::parse(ROOM.as_bytes(), &b).unwrap();
            let mut c = connect(&f, "app", &s, &b);
            let e = c.hello(&dg, "u").unwrap().store_epoch;
            let pb = c.statement("putb").unwrap();
            let v = vec![6u8; 10];
            for n in 0..6u32 {
                let data: Vec<u8> = (0..256u32 << 10).map(|i| (i ^ n) as u8).collect();
                // The parallel writer may hold space until a checkpoint.
                begin_upload_retrying(&mut c, &data).unwrap();
                // Slowly, so that `Stats` finds it in progress.
                for part in data.chunks(64 << 10) {
                    c.blob_data(part).unwrap();
                    std::thread::sleep(Duration::from_millis(30));
                }
                let id = c.blob_end().unwrap();
                let args = [
                    Arg::Value(Value::Uint((10_000 + n).into())),
                    Arg::Value(Value::Bytes(&v)),
                    Arg::Value(Value::Blob(&id)),
                ];
                // A transaction aborted `Deadline` leaves its ticket unspent,
                // so `txn_run` can send it again, while the ticket lasts: the
                // server's five minutes from `BlobBegin`, past which a resend
                // fails the test `Invalid`.
                let calls = [CallIn {
                    statement: pb,
                    args: &args,
                }];
                let o = txn_run(&mut c, e, 8, &calls);
                assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
            }
        });
        // Let the scope propagate a worker panic instead of polling forever.
        while !writer.is_finished() || !uploader.is_finished() {
            let now = space(&f);
            uploading |= now["upload_bytes"] > 0;
            grew |= now["used_bytes"] > first["used_bytes"];
            reads += 1;
        }
    });
    let last = space(&f);
    assert!(reads > 10 && uploading && grew, "{reads} reads, {last:?}");
    // Six 256 KiB blobs and 200 rows are live; no upload is left.
    assert!(
        last["used_bytes"] >= first["used_bytes"] + (6 << 18),
        "{last:?}"
    );
    assert_eq!(last["upload_bytes"], 0, "{last:?}");
    assert_eq!(last["space_refusals"], 0, "{last:?}");
    assert!(f.stop(child).success());
}

/// `space_refusals` counts each transaction aborted `Space` and each
/// upload refused for space, once, on a store that does not grow.
#[test]
fn space_refusals_rise_on_a_full_store() {
    let g = gid();
    let f = Fixture::with_args(
        Some(ROOM),
        &format!("connections 4\nmax-size 0\nrole app group {g}\n"),
        &["--size", "4M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(ROOM.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(ROOM.as_bytes()), "c").unwrap().store_epoch;
    assert_eq!(space(&f)["space_refusals"], 0);
    assert_eq!(
        c.blob_begin(4 << 20, &[4; 32], UPLOAD_MS).err(),
        Some(Error::Aborted(wire::AbortReason::Space))
    );
    assert_eq!(space(&f)["space_refusals"], 1);
    // Rows until transactions are refused for space: sixteen at a time,
    // then one; one refused for room a checkpoint frees is sent again.
    let start = Instant::now();
    let mut id = 0;
    let mut refused = 0;
    while refused < 2 {
        assert!(start.elapsed() < HANG, "never full");
        let rows = if refused == 0 { 16 } else { 1 };
        match put_rows(&mut c, e, id, rows) {
            Outcome::Committed { .. } => id += rows,
            Outcome::Refused(Refusal::Busy) => std::thread::sleep(Duration::from_millis(20)),
            Outcome::Aborted {
                reason: wire::AbortReason::Space,
                ..
            } => {
                refused += 1;
                let now = space(&f);
                assert_eq!(now["space_refusals"], 1 + refused, "{now:?}");
            }
            o => panic!("{o:?}"),
        }
    }
    assert!(id > 0);
    // An admin's transaction refused for space counts too: an
    // activation, whose catalog rows the full store has no room for.
    let mut a = f.admin();
    let src2 = ROOM.replace("version 1", "version 2")
        + "query get(id u32) for app { select v from t where id = $id }\n";
    prepare(&mut a, src2.as_bytes(), 1 << 16).unwrap();
    let start = Instant::now();
    loop {
        match activate(&mut a, adm::ACTIVATE) {
            Err(m) if m == "no space" => break,
            Err(m) if m == "space awaits a checkpoint" => {
                assert!(start.elapsed() < HANG, "{m}");
                std::thread::sleep(Duration::from_millis(20));
            }
            r => panic!("{r:?}"),
        }
    }
    assert_eq!(space(&f)["space_refusals"], 4);
    drop((a, c));
    assert!(f.stop(child).success());
}

#[test]
fn uploads_are_bounded_by_grant_connection_and_role() {
    let g = gid();
    // The default upload timeout: a ticket expiring returns its share,
    // so a short one could free a bound below while a loaded host runs
    // this; `the_upload_timeout_bounds_the_clients` tests a short one.
    let f = Fixture::new(
        Some(V1),
        &format!("connections 6\nrole app group {g} uploads 3\nrole ro group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    // A role with no statement to link a blob takes no upload.
    let mut ro = connect(&f, "ro", &s, &b);
    ro.hello(&dg, "ro").unwrap();
    assert_eq!(
        ro.blob_begin(1, &digest(b"x"), 1_000).err(),
        Some(Error::Refused(Refusal::Denied))
    );
    // Two a connection by default; three the role, as configured.
    let mut a = connect(&f, "app", &s, &b);
    let e = a.hello(&dg, "a").unwrap().store_epoch;
    let mut a2 = connect(&f, "app", &s, &b);
    a2.hello(&dg, "a2").unwrap();
    upload(&mut a, b"one", UPLOAD_MS).unwrap();
    let two = upload(&mut a, b"two", UPLOAD_MS).unwrap();
    assert_eq!(
        a.blob_begin(5, &digest(b"three"), UPLOAD_MS).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    upload(&mut a2, b"four", UPLOAD_MS).unwrap();
    assert_eq!(
        a2.blob_begin(4, &digest(b"five"), UPLOAD_MS).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    // A ticket linked by a commit returns its share.
    let pb = s.statement("putb").unwrap();
    let args = [Arg::Value(Value::Uint(1)), Arg::Value(Value::Blob(&two))];
    let calls = [CallIn {
        statement: pb,
        args: &args,
    }];
    commit(&mut a, e, 3, &calls);
    upload(&mut a2, b"five", UPLOAD_MS).unwrap();
    // A closed connection returns its own.
    drop(a);
    let mut a3 = connect(&f, "app", &s, &b);
    a3.hello(&dg, "a3").unwrap();
    let until = Instant::now() + HANG;
    while let Err(err) = upload(&mut a3, b"six", UPLOAD_MS) {
        assert_eq!(err, Error::Refused(Refusal::Busy));
        assert!(Instant::now() < until, "never returned");
        std::thread::sleep(Duration::from_millis(20));
    }
    // A snapshot's blob reads keep its age limit. A loaded host can age
    // one past it before its query or first read, whose refusal is then
    // the limit's; a fresh snapshot tries again.
    let bl = s.statement("blobs").unwrap();
    let mut out = [0u8; 16];
    let deadline = Instant::now() + HANG;
    loop {
        let begun = Instant::now();
        a3.begin(150).unwrap();
        let mut ids = vec![];
        let read = a3
            .query(bl, &[], &mut Continuation::new(), &mut |r| {
                if let Some(Value::Blob(id)) = r.get(1) {
                    ids.push(*id);
                }
            })
            .and_then(|_| a3.blob_read(&two, 0, &mut out));
        match read {
            Ok(n) => {
                assert_eq!(ids, [two]);
                assert_eq!(n, 3);
                break;
            }
            Err(Error::Refused(Refusal::Busy))
                if a3.message() == "snapshot expired"
                    && begun.elapsed() >= Duration::from_millis(150)
                    && Instant::now() < deadline => {}
            r => panic!("{r:?}"),
        }
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        a3.blob_read(&two, 0, &mut out).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    drop((ro, a2, a3));
    assert!(f.stop(child).success());
}

/// The configured upload timeout bounds the client's: a ticket held past
/// it no longer links.
#[test]
fn the_upload_timeout_bounds_the_clients() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!("connections 2\nupload-timeout-ms 300\nrole app group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut a = connect(&f, "app", &s, &b);
    let e = a.hello(&digest(V1.as_bytes()), "a").unwrap().store_epoch;
    // The 300 ms run from the upload's begin: a loaded host can expire it
    // before its end, which then refuses it, and a new upload tries again.
    let deadline = Instant::now() + HANG;
    let held = loop {
        let begun = Instant::now();
        match upload(&mut a, b"held", UPLOAD_MS) {
            Ok(ticket) => break ticket,
            Err(Error::Aborted(wire::AbortReason::Invalid))
                if begun.elapsed() >= Duration::from_millis(300) && Instant::now() < deadline => {}
            r => panic!("{r:?}"),
        }
    };
    std::thread::sleep(Duration::from_millis(600));
    let args = [Arg::Value(Value::Uint(2)), Arg::Value(Value::Blob(&held))];
    let calls = [CallIn {
        statement: s.statement("putb").unwrap(),
        args: &args,
    }];
    let o = txn_run(&mut a, e, 4, &calls);
    assert!(
        matches!(
            o,
            Outcome::Aborted {
                reason: wire::AbortReason::Invalid,
                ..
            }
        ),
        "{o:?}"
    );
    drop(a);
    assert!(f.stop(child).success());
}

#[test]
fn the_run_directory_is_checked_and_no_stale_socket_is_left() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(Some(V1), &config(""));
    // Its exit status and stderr; one that serves instead is killed.
    let serve = || {
        let mut c = Server(
            Command::new(bin())
                .args(["serve", "--store"])
                .arg(&f.store)
                .arg("--run")
                .arg(&f.run)
                .arg("--config")
                .arg(&f.config)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let status = wait(&mut c);
        let mut stderr = String::new();
        c.stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status, stderr)
    };
    // A run directory others may write is refused, named.
    std::fs::set_permissions(&f.run, std::fs::Permissions::from_mode(0o777)).unwrap();
    let (status, err) = serve();
    std::fs::set_permissions(&f.run, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(err.contains(f.run.to_str().unwrap()), "{err}");
    // A later bind that fails leaves none of the earlier sockets.
    std::fs::write(f.run.join("admin"), "").unwrap();
    let (status, err) = serve();
    assert_eq!(status.code(), Some(1));
    assert!(err.contains(f.run.join("admin").to_str().unwrap()), "{err}");
    // Nor the directories it made for them.
    assert!(!f.run.join("app").exists() && !f.run.join("ro").exists());
    std::fs::remove_file(f.run.join("admin")).unwrap();
    // A role the configuration no longer names: its socket is removed.
    std::fs::create_dir(f.run.join("gone")).unwrap();
    drop(std::os::unix::net::UnixListener::bind(f.socket("gone")).unwrap());
    let child = f.start();
    assert!(!f.run.join("gone").exists());
    assert!(f.stop(child).success());
}

/// `stop` returns once the server has let the store go, so an offline
/// command straight after it finds the store free.
#[test]
fn a_stop_returns_once_the_server_has_let_the_store_go() {
    let f = Fixture::new(Some(V1), &config(""));
    let mut child = f.start();
    let (status, out) = run(&[os("stop"), os("--run"), f.run.as_os_str()]);
    assert!(status.success());
    let o = cli(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(out, "the store is free at commit 1\n");
    assert!(wait(&mut child).success());
}

/// A checkpoint that the ring makes due, with less than a quarter of the
/// cache dirty, has its pages written before it, in parts.
#[test]
fn a_due_checkpoint_has_its_pages_written_first() {
    let g = gid();
    let f = Fixture::new(Some(WIDE), &format!("connections 4\nrole app group {g}\n"));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(WIDE.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(WIDE.as_bytes()), "c").unwrap().store_epoch;
    let before = stat(&f, "checkpoints");
    let start = Instant::now();
    put_wide(&mut c, e, 1_600);
    while stat(&f, "checkpoints") == before {
        assert!(start.elapsed() < HANG, "no checkpoint");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(stat(&f, "checkpoint_parts") > 0);
    drop(c);
    assert!(f.stop(child).success());
}

/// A backup's pages are written first too, and it takes one checkpoint.
#[test]
fn a_backup_has_its_pages_written_first() {
    let g = gid();
    let f = Fixture::new(Some(WIDE), &format!("connections 4\nrole app group {g}\n"));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(WIDE.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(WIDE.as_bytes()), "c").unwrap().store_epoch;
    // More than one part, and too little for a checkpoint to be due.
    put_wide(&mut c, e, 200);
    let before = stat(&f, "checkpoints");
    assert_eq!(stat(&f, "checkpoint_parts"), 0);
    let out = f.store.with_file_name("backup");
    let (st, said) = run(&[
        os("backup"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    assert!(st.success(), "{said}{}", f.log_text());
    assert_eq!(stat(&f, "checkpoints"), before + 1);
    assert!(stat(&f, "checkpoint_parts") > 0);
    drop(c);
    assert!(f.stop(child).success());
}

/// `checkpoint` has the writer checkpoint now and says at which commit.
#[test]
fn checkpoint_forces_one_and_names_its_commit() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(V1.as_bytes()), "c").unwrap().store_epoch;
    put(&mut c, e, 1, 1).unwrap();
    drop(c);
    let before = stat(&f, "checkpoints");
    let (status, out) = run(&[os("checkpoint"), os("--run"), f.run.as_os_str()]);
    assert!(status.success());
    assert_eq!(out, "checkpointed at commit 2\n");
    assert_eq!(stat(&f, "checkpoints"), before + 1);
    assert!(f.stop(child).success());
}

/// A schema role named with capitals, as the grammar allows, is served.
#[test]
fn a_role_named_with_capitals_is_served() {
    const MAIL: &str = "store m version 1;
role Mail;
table t { id u32, primary key (id), }
query get(id u32) for Mail { select id from t where id = $id }
";
    let f = Fixture::new(Some(MAIL), &format!("role Mail group {}\n", gid()));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(MAIL.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "Mail", &s, &b);
    c.hello(&digest(MAIL.as_bytes()), "c").unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// A start refuses, before it opens the store, a run directory not
/// spelled plainly, and after binding one whose ancestors would make
/// clients refuse its sockets; neither leaves a directory it made.
#[test]
fn a_run_directory_clients_would_refuse_is_refused_at_start() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(Some(V1), &config(""));
    let serve = |run: &std::ffi::OsStr, cwd: &Path| {
        let mut c = Server(
            Command::new(bin())
                .current_dir(cwd)
                .args(["serve", "--store"])
                .arg(&f.store)
                .arg("--run")
                .arg(run)
                .arg("--config")
                .arg(&f.config)
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let status = wait(&mut c);
        let mut stderr = String::new();
        c.stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        (status, stderr)
    };
    let parent = f.run.parent().unwrap();
    let spelled = [
        PathBuf::from("run"),
        f.run.join("../run"),
        PathBuf::from(format!("{}/", f.run.display())),
    ];
    for run in &spelled {
        let (status, err) = serve(run.as_os_str(), parent);
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(err.contains("must be absolute, with no . or .."), "{err}");
        assert!(!err.contains("recovered"), "{err}");
        assert_eq!(std::fs::read_dir(&f.run).unwrap().count(), 0, "{err}");
    }
    // Under a directory that is not there: the I/O error, not a trust
    // refusal, and nothing made.
    let gone = parent.join("gone");
    let (status, err) = serve(gone.join("run").as_os_str(), parent);
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(
        err.contains("gone/run: a directory above the run directory: No such file or directory"),
        "{err}"
    );
    assert!(!err.contains("clients would refuse it"), "{err}");
    assert!(!err.contains("recovered"), "{err}");
    assert!(!gone.exists());
    // A run directory whose sockets would pass 107 bytes.
    let long = parent.join("l".repeat(99 - parent.as_os_str().len()));
    assert_eq!(long.as_os_str().len(), 100);
    std::fs::create_dir(&long).unwrap();
    std::fs::set_permissions(&long, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (status, err) = serve(long.as_os_str(), parent);
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(
        err.contains("past the 107 bytes a socket path takes"),
        "{err}"
    );
    assert!(!err.contains("recovered"), "{err}");
    assert_eq!(std::fs::read_dir(&long).unwrap().count(), 0, "{err}");
    // Under a directory anyone may write, sticky or not: refused before
    // the store is opened or anything under it touched, a stale
    // socket of the server's included.
    for (name, mode) in [("sticky", 0o1777), ("open", 0o777)] {
        let open = parent.join(name);
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(mode)).unwrap();
        let run = open.join("run");
        std::fs::create_dir(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        let app = run.join("app");
        std::fs::create_dir(&app).unwrap();
        drop(std::os::unix::net::UnixListener::bind(app.join("socket")).unwrap());
        let (status, err) = serve(run.as_os_str(), parent);
        assert_eq!(status.code(), Some(1), "{err}");
        assert!(err.contains("clients would refuse it"), "{err}");
        assert!(!err.contains("recovered"), "{err}");
        let left: Vec<_> = std::fs::read_dir(&run)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["app"], "{err}");
        assert!(app.join("socket").exists(), "{err}");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// A start whose second socket's directory it cannot give its group
/// removes that directory, which it made, as well as the first's.
#[test]
fn a_bind_that_fails_removes_the_directory_it_made() {
    let g = gid();
    // A group the test user is not in: chown to it is refused.
    let other = u32::MAX - 2;
    let f = Fixture::new(
        Some(V1),
        &format!("connections 8\nrole app group {g}\nrole ro group {other}\n"),
    );
    let mut c = Server(
        Command::new(bin())
            .args(["serve", "--store"])
            .arg(&f.store)
            .arg("--run")
            .arg(&f.run)
            .arg("--config")
            .arg(&f.config)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let status = wait(&mut c);
    let mut err = String::new();
    c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    assert_eq!(status.code(), Some(1), "{err}");
    assert!(err.contains("the socket directory's group"), "{err}");
    assert_eq!(std::fs::read_dir(&f.run).unwrap().count(), 0, "{err}");
}

/// Queries finding the pool's one executor taken wait for it, within
/// their deadline and `EXEC_WAIT`, instead of being answered `Busy`.
#[test]
fn queries_wait_for_an_executor_in_use() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!("connections 6\nexecutors 1\nrole app group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    for id in 1..=50 {
        put(&mut app, e, id, id).unwrap();
    }
    drop(app);
    let all = s.statement("all").unwrap();
    let (ok, busy) = std::thread::scope(|sc| {
        let each: Vec<_> = (0..4)
            .map(|_| {
                sc.spawn(|| {
                    let b = budget();
                    let mut c = connect(&f, "app", &s, &b);
                    c.hello(&dg, "app").unwrap();
                    let until = Instant::now() + Duration::from_millis(500);
                    let (mut ok, mut busy) = (0u32, 0u32);
                    while Instant::now() < until {
                        match c.query(all, &[], &mut Continuation::new(), &mut |_| {}) {
                            Ok(_) => ok += 1,
                            Err(Error::Refused(Refusal::Busy)) => busy += 1,
                            Err(e) => panic!("{e:?}"),
                        }
                    }
                    (ok, busy)
                })
            })
            .collect();
        each.into_iter()
            .map(|h| h.join().unwrap())
            .fold((0, 0), |(a, b), (c, d)| (a + c, b + d))
    });
    // A wait past 100 ms is a stall of the host, not of the pool.
    assert!(ok > 100 && busy * 1000 <= ok, "{ok} answered, {busy} busy");
    assert!(f.stop(child).success());
}

#[test]
fn a_role_whose_peer_reads_nothing_holds_no_other_roles_executor() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!("connections 8\nexecutors 2\nrole app group {g} quota 6\nrole ro group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    for id in 1..=200 {
        put(&mut app, e, id, id).unwrap();
    }
    // Two `ro` connections send a thousand queries each and read none
    // of the answers: their writes block, the server's soon after.
    let all = s.statement("all").unwrap();
    let mut frame = vec![0u8; BUF];
    let n = wire::encode_query(&mut frame, &s, all, &[], None).unwrap();
    frame.truncate(n);
    let stalls: Vec<_> = (0..2)
        .map(|_| {
            let mut c = connect(&f, "ro", &s, &b);
            c.hello(&dg, "ro").unwrap();
            let mut sock = c.into_transport().0;
            let frame = frame.clone();
            std::thread::spawn(move || {
                sock.set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                for _ in 0..1000 {
                    if sock.write_all(&frame).is_err() {
                        break;
                    }
                }
                sock
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    // Meanwhile `app`'s queries always find an executor.
    let get = s.statement("get").unwrap();
    let args = [Arg::Value(Value::Uint(1))];
    let until = Instant::now() + Duration::from_secs(4);
    let (mut ok, mut busy) = (0, 0);
    while Instant::now() < until {
        match app.query(get, &args, &mut Continuation::new(), &mut |_| {}) {
            Ok(_) => ok += 1,
            Err(Error::Refused(Refusal::Busy)) => busy += 1,
            Err(e) => panic!("{e:?}"),
        }
    }
    assert_eq!(busy, 0, "{ok} answered");
    for t in stalls {
        drop(t.join().unwrap());
    }
    drop(app);
    assert!(f.stop(child).success());
}

/// A store whose `all()` page is several frames: a peer that reads
/// none of it holds its executor for a frame's write, `HELD_WRITE`
/// (1 s). Nothing notifies channel `c`.
const WIDE: &str = "store w version 1;
role app;
channel c;
table t { id u32, v bytes(..1000), primary key (id), }
command put(id u32, v bytes(..1000)) for app { insert t (id, v) values ($id, $v); }
query all() for app { select id, v from t limit 4096 scan 4096 }
query get(id u32) for app { select id from t where id = $id }
";

/// `rows` rows of `WIDE`, sixteen to a transaction, each committed
/// (`txn_run` sends one dropped past its deadline again).
fn put_wide(c: &mut Client<'_, Sock>, epoch: [u8; 16], rows: u32) {
    let st = c.statement("put").unwrap();
    let v = vec![7u8; 1000];
    for at in (0..rows).step_by(16) {
        let args: Vec<[Arg<'_>; 2]> = (at..rows.min(at + 16))
            .map(|id| {
                [
                    Arg::Value(Value::Uint(id.into())),
                    Arg::Value(Value::Bytes(&v)),
                ]
            })
            .collect();
        let calls: Vec<CallIn<'_>> = args
            .iter()
            .map(|a| CallIn {
                statement: st,
                args: a,
            })
            .collect();
        let o = txn_run(c, epoch, 2, &calls);
        assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
    }
}

/// `get(1)` on `c`: whether it was refused `Busy`, and how long it
/// took.
fn get_busy(c: &mut Client<'_, Sock>, get: u16) -> (bool, Duration) {
    let args = [Arg::Value(Value::Uint(1))];
    let t = Instant::now();
    let r = c.query(get, &args, &mut Continuation::new(), &mut |_| {});
    match r {
        Ok(_) => (false, t.elapsed()),
        Err(Error::Refused(Refusal::Busy)) => (true, t.elapsed()),
        Err(e) => panic!("{e:?}"),
    }
}

/// Sets its flag when dropped, so a thread looping until it is set ends
/// when the test does, by a failure or not.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A query on a `Begin` snapshot past its age is refused before it
/// waits for an executor: it takes none, nor a wake a live query waits
/// for. The one executor is held by a page whose peer reads nothing.
#[test]
fn an_expired_snapshot_is_refused_without_waiting_for_an_executor() {
    let g = gid();
    let f = Fixture::new(
        Some(WIDE),
        &format!("connections 6\nexecutors 1\nrole app group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(WIDE.as_bytes(), &b).unwrap();
    let dg = digest(WIDE.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    put_wide(&mut app, e, 800);
    let mut old = connect(&f, "app", &s, &b);
    old.hello(&dg, "app").unwrap();
    old.begin(1).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let mut stall = connect(&f, "app", &s, &b);
    stall.hello(&dg, "app").unwrap();
    let mut stall = stall.into_transport().0;
    let mut frame = vec![0u8; BUF];
    let n = wire::encode_query(&mut frame, &s, s.statement("all").unwrap(), &[], None).unwrap();
    stall.write_all(&frame[..n]).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    // `app` waits out the 100 ms wait before and after: the stalled page
    // holds the executor throughout.
    let get = s.statement("get").unwrap();
    let (before, w1) = get_busy(&mut app, get);
    let (expired, waited) = get_busy(&mut old, get);
    let (after, w2) = get_busy(&mut app, get);
    let wait = Duration::from_millis(100);
    assert!(
        before && after && w1 >= wait && w2 >= wait,
        "the stall held no executor: {before} {w1:?}, {after} {w2:?}"
    );
    assert!(expired && waited < wait, "{expired} after {waited:?}");
    assert_eq!(old.message(), "snapshot expired");
    // Past the stall the snapshot is gone and a query reads a new one.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!get_busy(&mut old, get).0);
    drop(stall);
    assert!(f.stop(child).success());
}

/// The ages `Stats` gives the slots' snapshots, in ms.
fn snapshot_ages(f: &Fixture) -> Vec<u64> {
    let mut a = f.admin();
    let mut buf = vec![0u8; BUF];
    let mut text = vec![];
    let r = adm::call(&mut a, Admin::Stats, &[], &mut buf, &mut |b| {
        text.extend_from_slice(b)
    })
    .unwrap();
    assert_eq!(r, Reply::Status(1));
    String::from_utf8(text)
        .unwrap()
        .lines()
        .filter_map(|l| l.split("snapshot_age_ms ").nth(1))
        .map(|n| n.trim().parse().unwrap())
        .collect()
}

/// A `Begin` snapshot dropped once expired, by a query or a blob read
/// on it, is gone from `Stats` as one ended is.
#[test]
fn a_snapshot_dropped_expired_leaves_no_age_in_stats() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let get = s.statement("get").unwrap();
    let mut app = connect(&f, "app", &s, &b);
    app.hello(&dg, "app").unwrap();
    for read in [false, true] {
        app.begin(1).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            snapshot_ages(&f).iter().any(|&a| a >= 20),
            "{:?}",
            snapshot_ages(&f)
        );
        let r = if read {
            app.blob_read(&[0; 32], 0, &mut [0; 1]).map(drop)
        } else {
            let args = [Arg::Value(Value::Uint(1))];
            app.query(get, &args, &mut Continuation::new(), &mut |_| {})
                .map(drop)
        };
        assert!(matches!(r, Err(Error::Refused(Refusal::Busy))), "{r:?}");
        assert_eq!(app.message(), "snapshot expired");
        assert!(
            snapshot_ages(&f).iter().all(|&a| a == 0),
            "{:?}",
            snapshot_ages(&f)
        );
    }
    drop(app);
    assert!(f.stop(child).success());
}

/// A `Begin` snapshot a checkpoint revokes while a query's page is
/// read, rows having reached the sink, is answered `Busy` once and
/// ended there: `Stats` shows no snapshot age, and the next query reads
/// a new snapshot.
#[test]
fn a_snapshot_revoked_mid_query_ends_with_its_busy() {
    let g = gid();
    let f = Fixture::new(
        Some(WIDE),
        &format!("connections 6\nsnapshot-max-ms 200\nrole app group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(WIDE.as_bytes(), &b).unwrap();
    let dg = digest(WIDE.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    put_wide(&mut app, e, 2400);
    let all = s.statement("all").unwrap();
    let mut a = f.admin();
    // The first frame's rows arrive while the page's next frames wait
    // for room, its executor held. The page judged its snapshot's age
    // once, at its start; only a revocation ends it at a later read
    // (DESIGN.md section 10). Past the snapshot's age a checkpoint
    // revokes it, after flushing the cache and before it is answered,
    // so its answer proves the revocation. The reader waits for that
    // answer, but reads on by 800 ms from `Begin` whatever it is: a
    // frame held past 1 s closes the connection (`HELD_WRITE`), and a
    // loaded disk can stretch the checkpoint's flush past that. A page
    // read on before the answer may end either way; one that reads to
    // its end proves nothing, and a new snapshot is tried.
    let mut proven = false;
    for _ in 0..10 {
        app.begin(200).unwrap();
        let begun = Instant::now();
        let mut rows = 0u32;
        let mut answered = false;
        let mut admin = Some(&mut a);
        let (r, checkpoint) = std::thread::scope(|sc| {
            let mut checkpoint = None;
            let r = app.query(all, &[], &mut Continuation::new(), &mut |_| {
                if let Some(a) = admin.take() {
                    std::thread::sleep(Duration::from_millis(250).saturating_sub(begun.elapsed()));
                    let (done, came) = std::sync::mpsc::channel();
                    checkpoint = Some(sc.spawn(move || {
                        let mut buf = vec![0u8; BUF];
                        let r = adm::call(a, Admin::Checkpoint, &[0], &mut buf, &mut |_| {});
                        let _ = done.send(());
                        r
                    }));
                    let wait = Duration::from_millis(800).saturating_sub(begun.elapsed());
                    answered = came.recv_timeout(wait).is_ok();
                }
                rows += 1;
            });
            (r, checkpoint.map(|c| c.join().unwrap()))
        });
        assert!(
            matches!(checkpoint, Some(Ok(Reply::Status(_)))),
            "{checkpoint:?}"
        );
        if r.is_ok() && !answered {
            app.end().unwrap();
            continue;
        }
        assert!(
            matches!(r, Err(Error::Refused(Refusal::Busy))) && rows > 0 && rows < 2400,
            "{r:?} after {rows} rows"
        );
        proven = true;
        break;
    }
    assert!(proven, "no checkpoint revoked the snapshot mid-page");
    assert_eq!(app.message(), "snapshot expired");
    assert!(
        snapshot_ages(&f).iter().all(|&a| a == 0),
        "{:?}",
        snapshot_ages(&f)
    );
    assert!(!get_busy(&mut app, s.statement("get").unwrap()).0);
    drop(app);
    assert!(f.stop(child).success());
}

/// Send `query` on `sock`, read nothing for 10 ms, then read its page
/// to its end: whether the connection is still whole.
fn slow_page(sock: &mut UnixStream, query: &[u8], frame: &mut [u8]) -> bool {
    if sock.write_all(query).is_err() {
        return false;
    }
    std::thread::sleep(Duration::from_millis(10));
    loop {
        if sock.read_exact(&mut frame[..HEAD]).is_err() {
            return false;
        }
        let Ok(h) = wire::Head::parse(&frame[..HEAD]) else {
            return false;
        };
        if sock.read_exact(&mut frame[HEAD..HEAD + h.body]).is_err() {
            return false;
        }
        if h.kind != Kind::Rows {
            return true;
        }
    }
}

/// Peers that read nothing, each asking again and again for a
/// snapshot and a query on it: some `Wait` past the snapshot's age
/// between, so it has expired when the query comes; the rest do not,
/// and it expires while the query waits for the executor a slowly read
/// `all()` page holds. Whichever answer finds the socket full, the
/// query's refusal among them, waits holding no executor, so another
/// connection's queries find the one executor free once they stall.
#[test]
fn a_peer_that_reads_nothing_holds_no_executor_for_an_expired_snapshot() {
    let g = gid();
    let f = Fixture::new(
        Some(WIDE),
        &format!("connections 20\nexecutors 1\nrole app group {g}\n"),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(WIDE.as_bytes(), &b).unwrap();
    let dg = digest(WIDE.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    put_wide(&mut app, e, 800);
    let mut counter = [0u64; 1];
    app.wait(&[(0, u64::MAX)], 0, &mut counter).unwrap();
    let get = s.statement("get").unwrap();
    let all = s.statement("all").unwrap();
    let mut frame = vec![0u8; BUF];
    let n = wire::Request::Begin { max_age_ms: 1 }
        .encode(&mut frame)
        .unwrap();
    let begin = frame[..n].to_vec();
    let n = wire::encode_wait(&mut frame, &[(0, counter[0])], 5).unwrap();
    let wait = frame[..n].to_vec();
    let args = [Arg::Value(Value::Uint(1))];
    let n = wire::encode_query(&mut frame, &s, get, &args, None).unwrap();
    let query = frame[..n].to_vec();
    let n = wire::Request::Now.encode(&mut frame).unwrap();
    let now = frame[..n].to_vec();
    // A `Wait` of 5 ms after `Begin`, so the query comes past the
    // snapshot's age, or before it, so it comes within.
    let kinds = [
        [&begin, &wait, &query]
            .map(|f| f.as_slice())
            .concat()
            .repeat(1000),
        [&wait, &begin, &query]
            .map(|f| f.as_slice())
            .concat()
            .repeat(1000),
    ];
    let stop = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let stopping = Stop(&stop);
        // `all()`'s pages, one after another: each full frame is written
        // holding the executor, the first waiting 10 ms for its reader.
        // A stall of this host past `HELD_WRITE` closes the connection,
        // and the pages go on over a new one.
        sc.spawn(|| {
            let mut query = vec![0u8; BUF];
            let n = wire::encode_query(&mut query, &s, all, &[], None).unwrap();
            let mut frame = vec![0u8; BUF];
            while !stop.load(Ordering::Relaxed) {
                let mut c = connect(&f, "app", &s, &b);
                if c.hello(&dg, "app").is_err() {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                let mut sock = c.into_transport().0;
                while !stop.load(Ordering::Relaxed) {
                    if !slow_page(&mut sock, &query[..n], &mut frame) {
                        break;
                    }
                }
            }
        });
        let stalls: Vec<_> = (0..16)
            .map(|i| {
                let mut c = connect(&f, "app", &s, &b);
                c.hello(&dg, "app").unwrap();
                let mut sock = c.into_transport().0;
                // Answers of one size each, so a peer's socket fills at
                // the same place in its cycle; a `Now` or two first
                // shifts the place.
                let kind = &kinds[usize::from(i % 4 != 0)];
                let frames = [now.repeat(i % 3), kind.clone()].concat();
                sc.spawn(move || {
                    sock.set_write_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let _ = sock.write_all(&frames);
                    sock
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(1500));
        drop(stopping);
        std::thread::sleep(Duration::from_millis(100));
        let until = Instant::now() + Duration::from_secs(3);
        let (mut ok, mut busy) = (0u32, 0u32);
        while Instant::now() < until {
            match get_busy(&mut app, get) {
                (false, _) => ok += 1,
                (true, _) => busy += 1,
            }
        }
        assert!(ok > 0 && busy * 100 <= ok, "{ok} answered, {busy} busy");
        for t in stalls {
            drop(t.join().unwrap());
        }
    });
    drop(app);
    assert!(f.stop(child).success());
}

// Section 17: verify, backup, restore and the barrier.

/// Run the binary with `args`: its status and standard output.
fn run(args: &[&std::ffi::OsStr]) -> (ExitStatus, String) {
    let o = cli(args);
    (o.status, String::from_utf8_lossy(&o.stdout).into_owned())
}

fn os(s: &str) -> &std::ffi::OsStr {
    std::ffi::OsStr::new(s)
}

/// The value after `key ` on its line of a report.
fn field<'a>(report: &'a str, key: &str) -> &'a str {
    report
        .lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(' ')))
        .unwrap_or_else(|| panic!("no {key} in {report}"))
}

/// A client that writes until stopped, and records each committed id and
/// its commit sequence.
struct Recorder {
    stop: Arc<AtomicBool>,
    commits: Arc<AtomicU64>,
    writer: std::thread::JoinHandle<Vec<(u32, u64)>>,
}

impl Recorder {
    fn start(f: &Fixture) -> Self {
        let path = f.socket("app");
        let stop = Arc::new(AtomicBool::new(false));
        let commits = Arc::new(AtomicU64::new(0));
        let (stopped, count) = (stop.clone(), commits.clone());
        let writer = std::thread::spawn(move || {
            let b = budget();
            let s = Schema::parse(V1.as_bytes(), &b).unwrap();
            let stream = UnixStream::connect(path).unwrap();
            let mut c = Client::new(Sock(stream), &s, &b).unwrap();
            let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
            let mut done = vec![];
            let mut id = 10_000;
            while !stopped.load(Ordering::Relaxed) {
                done.push((id, put(&mut c, e, id, 1).unwrap()));
                count.fetch_add(1, Ordering::Relaxed);
                id += 1;
            }
            done
        });
        Recorder {
            stop,
            commits,
            writer,
        }
    }

    /// Wait for a commit sent after this call: of two answered, the
    /// second.
    fn another(&self) {
        let now = self.commits.load(Ordering::Relaxed);
        until("another commit", || {
            assert!(!self.writer.is_finished(), "the writer ended");
            self.commits.load(Ordering::Relaxed) >= now + 2
        });
    }

    fn end(self) -> std::thread::Result<Vec<(u32, u64)>> {
        self.stop.store(true, Ordering::Relaxed);
        self.writer.join()
    }
}

/// A served store's online verify: its report.
fn verify_online(f: &Fixture) -> String {
    let (s, out) = run(&[os("verify"), os("--run"), f.run.as_os_str()]);
    assert!(s.success(), "{out}{}", f.log_text());
    out
}

#[test]
fn a_backup_while_clients_write_restores_to_its_checkpoint() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    for id in 1..=300 {
        put(&mut app, e, id, id).unwrap();
    }
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let id = upload_big(&mut app, &data);
    let pb = s.statement("putb").unwrap();
    let args = [Arg::Value(Value::Uint(1000)), Arg::Value(Value::Blob(&id))];
    let calls = [CallIn {
        statement: pb,
        args: &args,
    }];
    commit(&mut app, e, 4, &calls);
    drop(app);
    let report = verify_online(&f);
    assert_eq!(field(&report, "findings"), "0", "{report}");

    // A backup while a client writes: what it holds is the checkpoint's.
    let w = Recorder::start(&f);
    w.another();
    let out = f.store.with_file_name("backup");
    let (st, said) = run(&[
        os("backup"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    assert!(st.success(), "{said}{}", f.log_text());
    w.another();
    let written = w.end().unwrap();
    let at: u64 = said
        .split_whitespace()
        .nth(3)
        .and_then(|x| x.trim_end_matches(':').parse().ok())
        .unwrap_or_else(|| panic!("{said}"));
    assert!(written.iter().any(|&(_, c)| c > at), "no write after it");
    assert!(written.iter().any(|&(_, c)| c <= at), "no write before it");
    let (st, said) = run(&[os("verify-backup"), os("--in"), out.as_os_str()]);
    assert!(st.success(), "{said}");
    assert!(said.contains(&format!("at commit {at}")), "{said}");

    // The source, quiet now, verified at its commit; then backed up
    // again with nothing between, restored and verified: one state.
    let report = verify_online(&f);
    let quiet = f.store.with_file_name("quiet");
    let (st, _) = run(&[
        os("backup"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        quiet.as_os_str(),
    ]);
    assert!(st.success());
    assert!(f.stop(child).success());
    let restored = f.store.with_file_name("restored");
    let (st, said) = run(&[
        os("restore"),
        os("--in"),
        quiet.as_os_str(),
        os("--store"),
        restored.as_os_str(),
    ]);
    assert!(st.success(), "{said}");
    let (st, offline) = run(&[os("verify"), os("--store"), restored.as_os_str()]);
    assert!(st.success(), "{offline}");
    assert_eq!(field(&offline, "state"), field(&report, "state"));
    assert_eq!(field(&offline, "receipts"), field(&report, "receipts"));
    assert_eq!(field(&offline, "commit"), field(&report, "commit"));
    // The restored file passes the no-copy-on-write check every open
    // makes.
    let file = std::fs::File::open(&restored).unwrap();
    assert!(td_db_server::file::check_open(&file).is_ok());
    drop(file);

    // The first backup restored, served: the barrier answers each role
    // until the admin clears it, and the rows are the checkpoint's.
    let second = f.store.with_file_name("second");
    let (st, said) = run(&[
        os("restore"),
        os("--in"),
        out.as_os_str(),
        os("--store"),
        second.as_os_str(),
        os("--size"),
        os("80M"),
    ]);
    assert!(st.success(), "{said}");
    assert_eq!(std::fs::metadata(&second).unwrap().len(), 80 << 20);
    std::fs::remove_file(&f.store).unwrap();
    std::fs::rename(&second, &f.store).unwrap();
    let child = f.start();
    let mut c = connect(&f, "app", &s, &b);
    assert_eq!(
        c.hello(&dg, "c").err(),
        Some(Error::Refused(Refusal::Barrier))
    );
    let (st, said) = run(&[os("barrier"), os("--run"), f.run.as_os_str(), os("--clear")]);
    assert!(st.success(), "{said}");
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&dg, "c").unwrap();
    let rows = all(&mut c);
    let mut want: Vec<(u64, u64)> = (1..=300).map(|i| (i, i)).collect();
    want.push((1000, 0));
    want.extend(
        written
            .iter()
            .filter(|&&(_, c)| c <= at)
            .map(|&(id, _)| (u64::from(id), 1)),
    );
    want.sort_unstable();
    assert_eq!(rows, want);
    drop(c);
    // Cleared durably: a restart serves the roles.
    assert!(f.stop(child).success());
    let child = f.start();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&dg, "c").unwrap();
    drop(c);
    assert!(f.stop(child).success());
}

/// The frames of a backup file.
fn frames_of(s: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < s.len() {
        let len = u32::from_le_bytes(s[at + 4..at + 8].try_into().unwrap()) as usize;
        let end = (at + 32 + len).min(s.len());
        out.push(&s[at..end]);
        at = end;
    }
    out
}

#[test]
fn a_tampered_backup_is_refused_by_verify_and_restore() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in 1..=50 {
        put(&mut app, e, id, id).unwrap();
    }
    drop(app);
    let out = f.store.with_file_name("backup");
    let (st, _) = run(&[
        os("backup"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    assert!(st.success());
    assert!(f.stop(child).success());
    let good = std::fs::read(&out).unwrap();
    let fs = frames_of(&good);
    assert!(fs.len() >= 4);
    let mut flipped = good.clone();
    let mid = good.len() / 2;
    flipped[mid] ^= 0x10;
    let mut dropped = fs.clone();
    dropped.remove(2);
    let mut swapped = fs.clone();
    swapped.swap(2, 3);
    let cases = [
        ("a flipped byte", flipped),
        ("a dropped frame", dropped.concat()),
        ("reordered frames", swapped.concat()),
        ("a truncated trailer", good[..good.len() - 5].to_vec()),
    ];
    let bad = f.store.with_file_name("bad");
    let target = f.store.with_file_name("target");
    for (what, bytes) in cases {
        std::fs::write(&bad, &bytes).unwrap();
        let (st, _) = run(&[os("verify-backup"), os("--in"), bad.as_os_str()]);
        assert_eq!(st.code(), Some(1), "{what}");
        let (st, _) = run(&[
            os("restore"),
            os("--in"),
            bad.as_os_str(),
            os("--store"),
            target.as_os_str(),
        ]);
        assert_eq!(st.code(), Some(1), "{what}");
        assert!(!target.exists(), "{what}");
    }
    std::fs::write(&bad, &good).unwrap();
    let (st, said) = run(&[os("verify-backup"), os("--in"), bad.as_os_str()]);
    assert!(st.success(), "{said}");
}

/// The address of the root page of the store's tree with `rows` rows,
/// read from its durable checkpoint through a read-only view.
fn root_of_rows(store: &Path, rows: u64) -> u64 {
    use td_db::cache::{Cache, DEFAULT_FRAMES};
    use td_db::db::{Db, DbConfig};
    use td_db::io::{FileStorage, SystemClock};
    let file = std::fs::File::open(store).unwrap();
    let len = file.metadata().unwrap().len();
    let storage = FileStorage::with_size(file, len).unwrap();
    let sb = td_db::superblock::select_read_only(&storage)
        .unwrap()
        .superblock;
    let db = Db::new(
        Cache::new(
            &td_alloc::Budget::new(usize::MAX).unwrap(),
            &storage,
            DEFAULT_FRAMES,
        )
        .unwrap(),
        SystemClock::new(),
        &DbConfig::default(),
    )
    .unwrap();
    let snap = db.view(&sb).unwrap();
    (td_db::engine::FIRST_USER_TREE..td_db::engine::FIRST_USER_TREE + 64)
        .find_map(|t| {
            let i = snap.tree_info(t).ok()??;
            (i.rows == rows && i.root.height == 1).then_some(i.root.ptr.address)
        })
        .unwrap()
}

#[test]
fn an_offline_verify_writes_nothing() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in 1..=40 {
        put(&mut app, e, id, id).unwrap();
    }
    drop(app);
    // A stop checkpoints: the log holds nothing past it.
    assert!(f.stop(child).success());
    let before = std::fs::read(&f.store).unwrap();
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert!(st.success(), "{out}");
    assert_eq!(field(&out, "findings"), "0", "{out}");
    assert!(std::fs::read(&f.store).unwrap() == before, "a verify wrote");
    // A byte flipped in a live page: a typed finding, and still nothing
    // written, though an open would recover and checkpoint.
    let leaf = root_of_rows(&f.store, 40);
    let mut flipped = before.clone();
    flipped[leaf as usize * 8192 + 300] ^= 0x40;
    std::fs::write(&f.store, &flipped).unwrap();
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert_eq!(st.code(), Some(1), "{out}");
    assert!(out.contains(&format!(" block {leaf}: ")), "{out}");
    assert!(
        std::fs::read(&f.store).unwrap() == flipped,
        "a verify wrote"
    );
    // The directory's root, which the schema's half reads first: the
    // physical pass runs first and finds it, and the schema's does not
    // run.
    let sb = {
        let file = std::fs::File::open(&f.store).unwrap();
        let len = file.metadata().unwrap().len();
        let storage = td_db::io::FileStorage::with_size(file, len).unwrap();
        td_db::superblock::select_read_only(&storage)
            .unwrap()
            .superblock
    };
    let dir = sb.directory_root.address;
    let mut flipped = before.clone();
    flipped[dir as usize * 8192 + 300] ^= 0x40;
    std::fs::write(&f.store, &flipped).unwrap();
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert_eq!(st.code(), Some(1), "{out}");
    let page = format!("page tree {} block {dir}: ", td_db::engine::DIRECTORY);
    assert!(out.contains(&page), "{out}");
    assert!(!out.contains("schema:"), "{out}");
    // A lost copy of the current superblock: a finding, not a notice.
    let twin = td_db::superblock::pair_slots(sb.sequence)[1] as usize;
    let mut lost = before.clone();
    lost[twin * 8192 + 100] ^= 0x01;
    std::fs::write(&f.store, &lost).unwrap();
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert_eq!(st.code(), Some(1), "{out}");
    assert!(
        out.contains(&format!("superblock copy block {twin}: ")),
        "{out}"
    );
    assert!(std::fs::read(&f.store).unwrap() == lost, "a verify wrote");
}

#[test]
fn a_stalled_backup_reader_fails_past_backup_max_and_releases_its_hold() {
    let g = gid();
    // The write's time does not end the stream before the backup's does.
    let f = Fixture::new(
        Some(V1),
        &format!(
            "connections 4\nbackup-max-ms 300\nwrite-timeout-ms 600000\n\
             role app group {g}\nrole ro group {g}\n"
        ),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    // More than the socket buffers hold.
    for n in 0..8u32 {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i ^ n) as u8).collect();
        let id = upload_big(&mut app, &data);
        let pb = s.statement("putb").unwrap();
        let args = [
            Arg::Value(Value::Uint(n.into())),
            Arg::Value(Value::Blob(&id)),
        ];
        let calls = [CallIn {
            statement: pb,
            args: &args,
        }];
        commit(&mut app, e, 5, &calls);
    }
    let mut a = f.admin();
    let mut frame = vec![0u8; BUF];
    let n = wire::Request::Admin {
        admin: Admin::Backup,
        body: &[],
    }
    .encode(&mut frame)
    .unwrap();
    a.write_all(&frame[..n]).unwrap();
    // Read one frame's head, then stall past backup-max-ms while the
    // writer commits and checkpoints.
    let mut h = [0u8; HEAD];
    a.read_exact(&mut h).unwrap();
    assert_eq!(wire::Head::parse(&h).unwrap().kind, Kind::Stream);
    let mut other = f.admin();
    let mut buf = vec![0u8; BUF];
    for id in 100..120 {
        put(&mut app, e, id, id).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let r = adm::call(&mut other, Admin::Checkpoint, &[], &mut buf, &mut |_| {});
        assert!(matches!(r, Ok(Reply::Status(_))));
    }
    // Read on: the stream ends refused, and nothing is held.
    let mut rest = vec![];
    let until = Instant::now() + HANG;
    let refusal = b"the backup passed backup-max-ms";
    let mut chunk = vec![0u8; 1 << 16];
    while Instant::now() < until && !rest.windows(refusal.len()).any(|w| w == refusal) {
        match a.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => rest.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    assert!(
        rest.windows(refusal.len()).any(|w| w == refusal),
        "{} bytes, no refusal",
        rest.len()
    );
    let mut text = String::new();
    let r = adm::call(&mut other, Admin::Stats, &[], &mut buf, &mut |b| {
        text.push_str(&String::from_utf8_lossy(b))
    });
    assert!(matches!(r, Ok(Reply::Status(_))));
    assert_eq!(field(&text, "holds"), "0", "{text}");
    drop((a, other, app));
    assert!(f.stop(child).success());
}

/// The store is fixed (`max-size 0`): one that can grow grows rather
/// than revoke the backup, which a_refused_write's snapshot case and
/// td-db's online tests cover.
#[test]
fn space_pressure_revokes_a_stalled_backup_rather_than_refusing_writes() {
    // Neither time ends the backup before the store is full.
    let f = Fixture::with_args(
        Some(V1),
        &config("backup-max-ms 3600000\nwrite-timeout-ms 600000\nmax-size 0\n"),
        &["--size", "64M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    let pb = s.statement("putb").unwrap();
    let putb = |app: &mut Client<'_, Sock>, n: u32| -> Result<(), String> {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i ^ n) as u8).collect();
        let id = upload_big(app, &data);
        let args = [
            Arg::Value(Value::Uint(n.into())),
            Arg::Value(Value::Blob(&id)),
        ];
        let calls = [CallIn {
            statement: pb,
            args: &args,
        }];
        match txn_run(app, e, 6, &calls) {
            Outcome::Committed { .. } => Ok(()),
            o => Err(format!("{o:?}")),
        }
    };
    // More than the socket buffers hold.
    for n in 0..4 {
        putb(&mut app, n).unwrap();
    }
    let mut a = f.admin();
    let mut frame = vec![0u8; BUF];
    let n = wire::Request::Admin {
        admin: Admin::Backup,
        body: &[],
    }
    .encode(&mut frame)
    .unwrap();
    a.write_all(&frame[..n]).unwrap();
    let mut h = [0u8; HEAD];
    a.read_exact(&mut h).unwrap();
    assert_eq!(wire::Head::parse(&h).unwrap().kind, Kind::Stream);
    // The reader stalls; writes fill the store under its hold. Each one
    // commits: the writer revokes the hold before it would refuse one.
    let mut other = f.admin();
    let mut buf = vec![0u8; BUF];
    let mut holds = || {
        let mut text = String::new();
        let r = adm::call(&mut other, Admin::Stats, &[], &mut buf, &mut |b| {
            text.push_str(&String::from_utf8_lossy(b))
        });
        assert!(matches!(r, Ok(Reply::Status(_))));
        field(&text, "holds").to_string()
    };
    assert_eq!(holds(), "1");
    let mut n = 4;
    while holds() == "1" {
        if let Err(o) = putb(&mut app, n) {
            panic!("write {n} under the hold: {o}");
        }
        n += 1;
        assert!(n < 64, "never revoked");
    }
    // The stream ends refused, for space.
    let refusal = b"the backup was revoked: space";
    let mut rest = vec![];
    let mut chunk = vec![0u8; 1 << 16];
    let until = Instant::now() + HANG;
    while Instant::now() < until && !rest.windows(refusal.len()).any(|w| w == refusal) {
        match a.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(k) => rest.extend_from_slice(&chunk[..k]),
        }
    }
    assert!(
        rest.windows(refusal.len()).any(|w| w == refusal),
        "{} bytes, no refusal",
        rest.len()
    );
    // What it kept is reclaimed: writes go on.
    for k in n..n + 3 {
        let mut c = connect(&f, "app", &s, &b);
        c.hello(&dg, "c").unwrap();
        assert!(put(&mut c, e, 1000 + k, k).is_ok());
    }
    drop((a, app));
    assert!(f.stop(child).success());
}

/// An upload of any size, a frame's worth of data at a time.
fn upload_big(c: &mut Client<'_, Sock>, data: &[u8]) -> [u8; 32] {
    c.blob_begin(data.len() as u64, &digest(data), UPLOAD_MS)
        .unwrap();
    for part in data.chunks(64 << 10) {
        c.blob_data(part).unwrap();
    }
    c.blob_end().unwrap()
}

/// Store `data` as the blob of row `id`.
fn put_blob(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: u32, data: &[u8]) {
    let blob = upload_big(c, data);
    let pb = c.statement("putb").unwrap();
    let args = [
        Arg::Value(Value::Uint(id.into())),
        Arg::Value(Value::Blob(&blob)),
    ];
    let calls = [CallIn {
        statement: pb,
        args: &args,
    }];
    commit(c, epoch, 4, &calls);
}

/// The ids of table `t` an export holds, read through its reader.
fn export_ids(path: &Path) -> Vec<u64> {
    let bytes = std::fs::read(path).unwrap();
    let mut ids = vec![];
    let mut buf = vec![0u8; td_db::export::BODY_MAX];
    td_db::export::read(&bytes[..], &mut buf, &mut |i| {
        if let td_db::export::Item::Row(v) = i {
            let Some(Value::Uint(id)) = v.first() else {
                panic!("a row of another shape");
            };
            ids.push(*id);
        }
        Ok(())
    })
    .unwrap();
    ids
}

/// `export --run` into `out`: its commit and its report.
fn export_online(f: &Fixture, out: &Path) -> (u64, String) {
    let (st, said) = run(&[
        os("export"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    assert!(st.success(), "{said}{}", f.log_text());
    let at = said
        .split_whitespace()
        .nth(3)
        .and_then(|x| x.trim_end_matches(':').parse().ok())
        .unwrap_or_else(|| panic!("{said}"));
    (at, said)
}

/// The value after `key ` anywhere in a report line.
fn after<'a>(report: &'a str, key: &str) -> &'a str {
    report
        .split(", ")
        .find_map(|p| p.trim().strip_prefix(key).and_then(|r| r.strip_prefix(' ')))
        .map(|v| v.split([',', ';', ' ', '\n']).next().unwrap_or(""))
        .unwrap_or_else(|| panic!("no {key} in {report}"))
}

#[test]
fn an_export_while_clients_write_holds_its_snapshot_and_imports() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    for id in 1..=300 {
        put(&mut app, e, id, id).unwrap();
    }
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    put_blob(&mut app, e, 1000, &data);
    drop(app);

    // An export while a client writes: what it holds is its snapshot's.
    let w = Recorder::start(&f);
    w.another();
    let out = f.store.with_file_name("export");
    let (at, said) = export_online(&f, &out);
    w.another();
    let written = w.end().unwrap();
    assert!(written.iter().any(|&(_, c)| c > at), "no write after it");
    assert!(written.iter().any(|&(_, c)| c <= at), "no write before it");
    let mut want: Vec<u64> = (1..=300).chain([1000]).collect();
    want.extend(
        written
            .iter()
            .filter(|&&(_, c)| c <= at)
            .map(|&(id, _)| u64::from(id)),
    );
    want.sort_unstable();
    assert_eq!(export_ids(&out), want);
    let (st, checked) = run(&[os("verify-export"), os("--in"), out.as_os_str()]);
    assert!(st.success(), "{checked}");
    assert!(checked.contains(&format!("at commit {at} ")), "{checked}");
    assert_eq!(after(&checked, "state"), after(&said, "state"));
    assert_eq!(after(&checked, "sha256"), after(&said, "sha256"));

    // Quiet, exported twice: the same bytes, and the state verify gives.
    let report = verify_online(&f);
    let one = f.store.with_file_name("one");
    let two = f.store.with_file_name("two");
    let (_, said) = export_online(&f, &one);
    export_online(&f, &two);
    assert!(std::fs::read(&one).unwrap() == std::fs::read(&two).unwrap());
    assert_eq!(after(&said, "state"), field(&report, "state"));
    assert!(f.stop(child).success());
    // Offline, from the stopped store: the same state.
    let three = f.store.with_file_name("three");
    let (st, offline) = run(&[
        os("export"),
        os("--store"),
        f.store.as_os_str(),
        os("--out"),
        three.as_os_str(),
    ]);
    assert!(st.success(), "{offline}");
    assert_eq!(after(&offline, "state"), field(&report, "state"));

    // Imported into its own version: its state, a new epoch, the
    // barrier set until the admin clears it, and the rows.
    let new = f.import.join("imported");
    let (st, said) = run(&[
        os("import"),
        os("--in"),
        out.as_os_str(),
        os("--store"),
        new.as_os_str(),
        os("--size"),
        os("64M"),
    ]);
    assert!(st.success(), "{said}");
    assert!(said.contains("the barrier is set"), "{said}");
    let (st, offline) = run(&[os("verify"), os("--store"), new.as_os_str()]);
    assert!(st.success(), "{offline}");
    assert_eq!(field(&offline, "state"), after(&checked, "state"));
    let file = std::fs::File::open(&new).unwrap();
    assert!(td_db_server::file::check_open(&file).is_ok());
    drop(file);
    // Served where it was made: the import's directory may be on another
    // filesystem than the fixture's (the gate's private /tmp).
    let child = f.start_store(&new);
    let mut c = connect(&f, "app", &s, &b);
    assert_eq!(
        c.hello(&dg, "c").err(),
        Some(Error::Refused(Refusal::Barrier))
    );
    let (st, said) = run(&[os("barrier"), os("--run"), f.run.as_os_str(), os("--clear")]);
    assert!(st.success(), "{said}");
    let mut c = connect(&f, "app", &s, &b);
    let ne = c.hello(&dg, "c").unwrap().store_epoch;
    assert_ne!(ne, e);
    let rows: Vec<u64> = all(&mut c).into_iter().map(|(id, _)| id).collect();
    assert_eq!(rows, want);
    drop(c);
    assert!(f.stop(child).success());
}

#[test]
fn a_tampered_export_is_refused_by_verify_export_and_import() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in 1..=50 {
        put(&mut app, e, id, id).unwrap();
    }
    put_blob(&mut app, e, 1000, b"a blob");
    drop(app);
    let out = f.store.with_file_name("export");
    export_online(&f, &out);
    assert!(f.stop(child).success());
    let good = std::fs::read(&out).unwrap();
    let fs = frames_of(&good);
    assert!(fs.len() >= 8);
    let mut flipped = good.clone();
    let mid = good.len() / 2;
    flipped[mid] ^= 0x10;
    let mut dropped = fs.clone();
    dropped.remove(2);
    let mut swapped = fs.clone();
    swapped.swap(2, 3);
    // The header's state digest, at its frame's body offset 100.
    let mut state = good.clone();
    state[16 + 100] ^= 1;
    let cases = [
        ("a flipped byte", flipped),
        ("a dropped frame", dropped.concat()),
        ("reordered frames", swapped.concat()),
        ("a truncated trailer", good[..good.len() - 5].to_vec()),
        ("a wrong state digest", state),
    ];
    let bad = f.store.with_file_name("bad");
    let target = f.import.join("target");
    let temp = f.import.join("target.importing");
    for (what, bytes) in cases {
        std::fs::write(&bad, &bytes).unwrap();
        let (st, _) = run(&[os("verify-export"), os("--in"), bad.as_os_str()]);
        assert_eq!(st.code(), Some(1), "{what}");
        let (st, _) = run(&[
            os("import"),
            os("--in"),
            bad.as_os_str(),
            os("--store"),
            target.as_os_str(),
            os("--size"),
            os("16M"),
        ]);
        assert_eq!(st.code(), Some(1), "{what}");
        assert!(!target.exists() && !temp.exists(), "{what}");
    }
    std::fs::write(&bad, &good).unwrap();
    let (st, said) = run(&[os("verify-export"), os("--in"), bad.as_os_str()]);
    assert!(st.success(), "{said}");
    // A relative store is resolved against the current directory, held
    // to the rule with every one above it: one its group can write
    // refuses it, though the directory the path names is private.
    use std::os::unix::fs::PermissionsExt;
    let shared = f.import.join("shared");
    let sub = shared.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
    mode(&shared, 0o770).unwrap();
    mode(&sub, 0o700).unwrap();
    let relative = || {
        Command::new(bin())
            .current_dir(&shared)
            .args([
                os("import"),
                os("--in"),
                bad.as_os_str(),
                os("--store"),
                os("sub/new"),
                os("--size"),
                os("16M"),
            ])
            .output()
            .unwrap()
    };
    let o = relative();
    let said = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(1), "{said}");
    assert!(said.contains("writable by group or others"), "{said}");
    assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 0);
    // Its own alone, the same import is published there.
    mode(&shared, 0o700).unwrap();
    let o = relative();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(sub.join("new").is_file());
}

#[test]
fn an_import_killed_midway_is_never_taken_for_its_store() {
    use std::os::unix::process::ExitStatusExt;
    let f = Fixture::with_args(Some(V1), &config(""), &["--size", "64M"]);
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in 1..=20 {
        put(&mut app, e, id, id).unwrap();
    }
    // Large enough that loading it outlasts the poll below.
    let data: Vec<u8> = (0..(20u32 << 20)).map(|i| (i % 249) as u8).collect();
    put_blob(&mut app, e, 1000, &data);
    drop(app);
    let out = f.store.with_file_name("export");
    let (_, said) = export_online(&f, &out);
    assert!(f.stop(child).success());

    let new = f.import.join("new");
    let temp = f.import.join("new.importing");
    let args = [
        os("import"),
        os("--in"),
        out.as_os_str(),
        os("--store"),
        new.as_os_str(),
        os("--size"),
        os("96M"),
    ];
    let mut import = Command::new(bin())
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let until = Instant::now() + HANG;
    while !temp.exists() {
        assert!(import.try_wait().unwrap().is_none(), "it ended first");
        assert!(Instant::now() < until, "no import file");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Killed by its pid, recorded at spawn.
    import.kill().unwrap();
    let st = wait(&mut import);
    assert_eq!(st.signal(), Some(9), "{st}");
    assert!(temp.exists() && !new.exists());
    // The next import refuses, naming both, and leaves them as found.
    let lock = f.import.join("new.importing.lock");
    let (st, again) = run(&args);
    assert_eq!(st.code(), Some(1), "{again}");
    assert!(
        again.contains("new.importing.lock: a leftover of an earlier import")
            && again.contains("new.importing); left as found"),
        "{again}"
    );
    assert!(temp.exists() && lock.exists() && !new.exists());
    // Removed by their human, the import finishes.
    std::fs::remove_file(&lock).unwrap();
    std::fs::remove_file(&temp).unwrap();
    let (st, again) = run(&args);
    assert!(st.success(), "{again}");
    assert!(new.exists() && !temp.exists() && !lock.exists());
    let (st, offline) = run(&[os("verify"), os("--store"), new.as_os_str()]);
    assert!(st.success(), "{offline}");
    assert_eq!(field(&offline, "state"), after(&said, "state"));
}

#[test]
fn an_offline_export_that_cannot_recover_leaves_no_file() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new(Some(V1), &config(""));
    let mut child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in 1..=5 {
        put(&mut app, e, id, id).unwrap();
    }
    drop(app);
    // SIGKILL to the pid this test spawned: the log holds commits the
    // checkpoint does not, which an export must recover, and the store
    // cannot be opened to write.
    child.kill().unwrap();
    child.wait().unwrap();
    let mode = |m| std::fs::set_permissions(&f.store, std::fs::Permissions::from_mode(m));
    mode(0o400).unwrap();
    let out = f.store.with_file_name("export");
    let o = cli(&[
        os("export"),
        os("--store"),
        f.store.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    mode(0o600).unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(!o.status.success(), "{said}");
    assert!(said.contains("needs recovery"), "{said}");
    assert!(!out.exists(), "{said}");
}

/// The `checkpoints` a server's stats count.
fn checkpoints(a: &mut UnixStream) -> u64 {
    let mut buf = vec![0u8; BUF];
    let mut text = String::new();
    let r = adm::call(a, Admin::Stats, &[], &mut buf, &mut |b| {
        text.push_str(&String::from_utf8_lossy(b))
    });
    assert!(matches!(r, Ok(Reply::Status(_))));
    field(&text, "checkpoints").parse().unwrap()
}

#[test]
fn a_second_backup_export_or_verify_is_refused_before_the_writer_holds() {
    let g = gid();
    // The backup streams until the test ends it.
    let f = Fixture::new(
        Some(V1),
        &format!(
            "connections 4\nwrite-timeout-ms 600000\n\
             role app group {g}\nrole ro group {g}\n"
        ),
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    // More than the socket buffers hold, so that the backup stalls.
    for n in 0..8u32 {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i ^ n) as u8).collect();
        put_blob(&mut app, e, n, &data);
    }
    // The two admin slots.
    let mut a = f.admin();
    let mut c = f.admin();
    let mut buf = vec![0u8; BUF];
    let r = adm::call(&mut a, Admin::Checkpoint, &[], &mut buf, &mut |_| {});
    assert!(matches!(r, Ok(Reply::Status(_))));
    let before = checkpoints(&mut a);
    // Two sent at once: one is held and streams, stalled by a reader
    // that reads no further; the other is refused before the writer
    // checkpoints and holds for it.
    let mut frame = vec![0u8; BUF];
    let n = wire::Request::Admin {
        admin: Admin::Backup,
        body: &[],
    }
    .encode(&mut frame)
    .unwrap();
    a.write_all(&frame[..n]).unwrap();
    c.write_all(&frame[..n]).unwrap();
    let mut refused = Vec::new();
    for (i, s) in [&mut a, &mut c].into_iter().enumerate() {
        let mut h = [0u8; HEAD];
        s.read_exact(&mut h).unwrap();
        let head = wire::Head::parse(&h).unwrap();
        if head.kind == Kind::Status {
            let mut body = vec![0u8; head.body];
            s.read_exact(&mut body).unwrap();
            assert_eq!(
                adm::status(&body),
                Err("a backup, export or verify is running")
            );
            refused.push(i);
        } else {
            assert_eq!(head.kind, Kind::Stream);
        }
    }
    assert_eq!(refused.len(), 1, "{refused:?}");
    let (held, mut other) = if refused == [0] { (c, a) } else { (a, c) };
    assert_eq!(checkpoints(&mut other), before + 1);
    // While it streams, each other is refused so too.
    for kind in [Admin::Backup, Admin::Export, Admin::Verify] {
        let r = adm::call(&mut other, kind, &[], &mut buf, &mut |_| {});
        let Ok(Reply::Status(n)) = r else {
            panic!("{kind:?}: {r:?}");
        };
        assert_eq!(
            adm::status(&buf[..n]),
            Err("a backup, export or verify is running"),
            "{kind:?}"
        );
    }
    assert_eq!(checkpoints(&mut other), before + 1);
    drop((held, other, app));
    assert!(f.stop(child).success());
}

// Section 17: the log archive and point-in-time recovery.

/// A private directory for archives: the server's, mode 0700.
fn archive_parent() -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "archive").unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// `archive-enable` on `f`'s store under `parent`: the epoch directory.
fn enable(f: &Fixture, parent: &Path) -> PathBuf {
    let (st, out) = run(&[
        os("archive-enable"),
        os("--store"),
        f.store.as_os_str(),
        os("--dir"),
        parent.as_os_str(),
    ]);
    assert!(st.success(), "{out}");
    let dir = PathBuf::from(out.trim().rsplit_once(" into ").unwrap().1);
    assert_eq!(dir.parent(), Some(parent));
    dir
}

/// `f`'s configuration, with `extra`.
fn configure(f: &Fixture, extra: &str) {
    std::fs::write(&f.config, stated(&config(extra))).unwrap();
}

fn stats(f: &Fixture) -> String {
    let (s, out) = run(&[os("stats"), os("--run"), f.run.as_os_str()]);
    assert!(s.success(), "{out}{}", f.log_text());
    out
}

fn stat(f: &Fixture, key: &str) -> u64 {
    let s = stats(f);
    field(&s, key)
        .parse()
        .unwrap_or_else(|_| panic!("{key} in {s}"))
}

/// Wait until `ok` holds.
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + HANG;
    while !ok() {
        assert!(Instant::now() < end, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// `recover` into `store` with `target`: its status and report.
fn recover(backup: &Path, archive: &Path, store: &Path, target: &[&str]) -> (ExitStatus, String) {
    let mut args = vec![
        os("recover"),
        os("--backup"),
        backup.as_os_str(),
        os("--archive"),
        archive.as_os_str(),
        os("--store"),
        store.as_os_str(),
    ];
    args.extend(target.iter().map(|t| os(t)));
    run(&args)
}

fn verify_offline(store: &Path) -> String {
    let (st, out) = run(&[os("verify"), os("--store"), store.as_os_str()]);
    assert!(st.success(), "{out}");
    out
}

fn verify_archive(dir: &Path) -> (ExitStatus, String) {
    run(&[os("verify-archive"), os("--dir"), dir.as_os_str()])
}

/// The state, receipts and commit of a verify's report.
fn digests(report: &str) -> (String, String, String) {
    (
        field(report, "state").to_string(),
        field(report, "receipts").to_string(),
        field(report, "commit").to_string(),
    )
}

/// The names in `dir` that start with `prefix`, in order.
fn named(dir: &Path, prefix: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(prefix))
        .collect();
    v.sort();
    v
}

/// A copy of the archive at `from`, its files whole, in a directory of
/// the same name under a parent of its own.
fn copy_archive(from: &Path) -> (TempDir, PathBuf) {
    let p = archive_parent();
    let d = p.path().join(from.file_name().unwrap());
    td_fs::private_dir(&d).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let path = e.unwrap().path();
        std::fs::copy(&path, d.join(path.file_name().unwrap())).unwrap();
    }
    (p, d)
}

/// `backup --run` of `f` into `out`: its commit.
fn backup(f: &Fixture, out: &Path) -> u64 {
    let (st, said) = run(&[
        os("backup"),
        os("--run"),
        f.run.as_os_str(),
        os("--out"),
        out.as_os_str(),
    ]);
    assert!(st.success(), "{said}");
    said.strip_prefix("backup of commit ")
        .and_then(|r| r.split(':').next())
        .unwrap()
        .parse()
        .unwrap()
}

/// `serve` of `f`'s store, which must refuse to start: its log.
fn start_fails(f: &Fixture) -> String {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&f.log)
        .unwrap();
    let before = f.log_text().len();
    let child = Command::new(bin())
        .args(["serve", "--store"])
        .arg(&f.store)
        .arg("--run")
        .arg(&f.run)
        .arg("--config")
        .arg(&f.config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    let mut child = Server(child);
    let st = wait(&mut child);
    assert!(!st.success(), "it started: {}", f.log_text());
    f.log_text()[before..].to_string()
}

/// `n` puts on one connection from `from`, value `v`.
fn puts(f: &Fixture, from: u32, n: u32, v: u32) {
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    for id in from..from + n {
        put(&mut app, e, id, v).unwrap();
    }
}

/// Re-encode the segment at `p` with its header changed by `f`, sealed
/// to match: a whole segment, of another store or epoch.
fn reheader(p: &Path, f: impl Fn(&mut td_db::archive::Header)) {
    use td_db::archive::{Header, Seal, SECTOR};
    let mut b = std::fs::read(p).unwrap();
    let (mut h, _) = Header::decode(&b[..SECTOR]).unwrap();
    f(&mut h);
    let mut head = [0u8; SECTOR];
    h.encode(&mut head);
    b[..SECTOR].copy_from_slice(&head);
    let n = b.len();
    let mut seal = Seal::decode(&b[n - SECTOR..]).unwrap();
    seal.header = td_db::checksum::H128(head[..16].try_into().unwrap());
    let mut tail = [0u8; SECTOR];
    seal.encode(&mut tail);
    b[n - SECTOR..].copy_from_slice(&tail);
    std::fs::write(p, b).unwrap();
}

#[test]
fn an_archive_recovers_a_backup_to_a_commit_a_time_and_its_end() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let dg = digest(V1.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    for id in 1..=50 {
        put(&mut app, e, id, id).unwrap();
    }
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    put_blob(&mut app, e, 1000, &data);
    let base = f.store.with_file_name("base");
    let base_commit = backup(&f, &base);

    // Clients write; a verify between their commits is the first point.
    let w = Recorder::start(&f);
    w.another();
    let first = digests(&verify_online(&f));
    w.another();
    let written = w.end().unwrap();
    let c1: u64 = first.2.parse().unwrap();
    assert!(written.iter().any(|&(_, c)| c > c1), "no write after it");
    // A blob after the backup, then quiet: the second point, and a time
    // between it and the next write.
    put_blob(&mut app, e, 1001, &data[..70_000]);
    let second = digests(&verify_online(&f));
    std::thread::sleep(Duration::from_millis(30));
    let t = now_ms();
    std::thread::sleep(Duration::from_millis(30));
    drop(app);
    assert!(f.stop(child).success());
    // Restarts go on where the archive ends.
    let child = f.start();
    puts(&f, 3000, 10, 7);
    // A blob of this run's own: the segment linking it is the one the
    // damage below is done to, so a count of its links is seen.
    let linked: Vec<u8> = (0..20_000u32).map(|i| (i % 241) as u8 ^ 0x3c).collect();
    {
        let mut app = connect(&f, "app", &s, &b);
        let e = app.hello(&dg, "app").unwrap().store_epoch;
        put_blob(&mut app, e, 3100, &linked);
    }
    let linked_commit: u64 = digests(&verify_online(&f)).2.parse().unwrap();
    assert!(f.stop(child).success());
    let child = f.start();
    puts(&f, 3010, 10, 7);
    let third = digests(&verify_online(&f));
    until("the archive copies the last commit", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(f.stop(child).success());
    // Nothing temporary, and the marker of a running server gone.
    let all = named(&archive, "");
    assert!(
        all.iter()
            .all(|n| n == "archive" || n.starts_with("seg-") || n.starts_with("blob-")),
        "{all:?}"
    );

    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
    assert!(out.contains("findings 0"), "{out}");

    // To the first point's commit, the second's time, and the end, from
    // the epoch directory or its parent.
    for (target, want, dir) in [
        (
            vec!["--to-commit".to_string(), first.2.clone()],
            &first,
            &archive,
        ),
        (
            vec!["--to-time".to_string(), t.to_string()],
            &second,
            &archive,
        ),
        (vec![], &third, &parent.path().to_path_buf()),
    ] {
        let store = f.import.join("pitr");
        let target: Vec<&str> = target.iter().map(String::as_str).collect();
        let (st, said) = recover(&base, dir, &store, &target);
        assert!(st.success(), "{target:?}: {said}");
        // The primary never grew, and neither does its recovery.
        assert!(!said.contains("past the store's room"), "{said}");
        assert_eq!(
            &digests(&verify_offline(&store)),
            want,
            "{target:?}: {said}"
        );
        std::fs::remove_file(&store).unwrap();
    }
    // A commit the archive never reached, and one before the backup.
    let store = f.import.join("past");
    let c3: u64 = third.2.parse().unwrap();
    let (st, said) = recover(
        &base,
        &archive,
        &store,
        &["--to-commit", &(c3 + 1000).to_string()],
    );
    assert!(!st.success(), "{said}");
    let (st, _) = recover(&base, &archive, &store, &["--to-commit", "1"]);
    assert!(!st.success());
    assert!(!store.exists());
    // The backup's own commit: the backup alone.
    let (st, out) = recover(
        &base,
        &archive,
        &store,
        &["--to-commit", &base_commit.to_string()],
    );
    assert!(st.success(), "{out}");
    assert_eq!(digests(&verify_offline(&store)).2, base_commit.to_string());
    std::fs::remove_file(&store).unwrap();

    // Another store's archive, to take a segment of.
    let other_parent = archive_parent();
    let other = Fixture::new(Some(V1), &config(""));
    let other_dir = enable(&other, other_parent.path());
    configure(
        &other,
        &format!("archive {}\n", other_parent.path().display()),
    );
    let child = other.start();
    puts(&other, 1, 5, 1);
    assert!(other.stop(child).success());
    let foreign = other_dir.join(&named(&other_dir, "seg-")[0]);

    // Damage: each refused by verify-archive, and by a recovery that
    // needs what was damaged, which then leaves nothing. The segment
    // damaged is after the backup and before the archive's last.
    let segs = named(&archive, "seg-");
    assert!(segs.len() >= 3, "{segs:?}");
    // The segment holding the commit that links `linked`: never the
    // last, which the run after it writes.
    let (_, whole) = verify_archive(&archive);
    let first_seg = whole
        .lines()
        .find_map(|l| {
            let (name, rest) = l.strip_prefix("segment ")?.split_once(": ")?;
            let (a, z) = rest.split(", commits ").nth(1)?.split_once(" to ")?;
            let (a, z): (u64, u64) = (a.parse().ok()?, z.parse().ok()?);
            (a < linked_commit && linked_commit <= z).then(|| name.to_string())
        })
        .unwrap();
    assert_ne!(Some(&first_seg), segs.last(), "{whole}");
    let small_blob = named(&archive, "blob-")
        .into_iter()
        .find(|n| std::fs::metadata(archive.join(n)).unwrap().len() == 70_000)
        .unwrap();
    type Damage<'a> = Box<dyn Fn(&Path) + 'a>;
    let flip = |p: &Path, at: usize| {
        let mut bytes = std::fs::read(p).unwrap();
        bytes[at] ^= 0x40;
        std::fs::write(p, bytes).unwrap();
    };
    let damages: Vec<(&str, Damage<'_>)> = vec![
        (
            "a flipped byte",
            Box::new(|d: &Path| {
                flip(&d.join(&first_seg), 4096 + 40);
            }),
        ),
        (
            "a truncated segment",
            Box::new(|d: &Path| {
                let p = d.join(&first_seg);
                let n = std::fs::metadata(&p).unwrap().len();
                let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(n - 5000).unwrap();
            }),
        ),
        (
            "a segment without its seal",
            Box::new(|d: &Path| {
                let p = d.join(&first_seg);
                let n = std::fs::metadata(&p).unwrap().len();
                let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
                f.set_len(n - 4096).unwrap();
            }),
        ),
        (
            "a missing segment",
            Box::new(|d: &Path| std::fs::remove_file(d.join(&first_seg)).unwrap()),
        ),
        (
            "a missing blob",
            Box::new(|d: &Path| std::fs::remove_file(d.join(&small_blob)).unwrap()),
        ),
        (
            "a damaged blob",
            Box::new(|d: &Path| flip(&d.join(&small_blob), 1234)),
        ),
        (
            "another epoch's segment",
            Box::new(|d: &Path| reheader(&d.join(&first_seg), |h| h.store_epoch[0] ^= 1)),
        ),
        (
            "another store's segment",
            Box::new(|d: &Path| reheader(&d.join(&first_seg), |h| h.store_id[0] ^= 1)),
        ),
        (
            "another store's segment under its name",
            Box::new(|d: &Path| {
                let n = std::fs::metadata(&foreign).unwrap().len();
                assert!(n > 0);
                std::fs::copy(&foreign, d.join(&first_seg)).unwrap();
            }),
        ),
    ];
    // The summary's entries and links: a segment that does not read
    // whole counts none of its own, as one missing counts none.
    let counted = |out: &str| {
        let summary = out.lines().rfind(|l| l.starts_with("segments ")).unwrap();
        let from = summary.find("entries ").unwrap();
        let to = summary.find(", to LSN").unwrap();
        summary[from..to].to_string()
    };
    let mut counts = Vec::new();
    for (what, damage) in &damages {
        let (_p, copy) = copy_archive(&archive);
        damage(&copy);
        let (st, out) = verify_archive(&copy);
        assert!(!st.success(), "{what}: {out}");
        counts.push((*what, counted(&out)));
        if what.starts_with("another") {
            // Found at its header, its entries and links unread, and
            // the archive's next segment not held to its end.
            assert!(out.contains(", findings 1\n"), "{what}: {out}");
            assert!(!out.contains("does not begin where"), "{what}: {out}");
        }
        let (st, said) = recover(&base, &copy, &store, &[]);
        assert!(!st.success(), "{what}: {said}");
        assert!(!store.exists(), "{what}");
        assert!(
            std::fs::read_dir(&f.import).unwrap().next().is_none(),
            "{what}: a file left"
        );
    }
    // A segment missing after the backup, replayed to the end: said as
    // missing, before the next one's entries are tried on the store.
    let (_p, copy) = copy_archive(&archive);
    std::fs::remove_file(copy.join(&first_seg)).unwrap();
    let o = cli(&[
        os("recover"),
        os("--backup"),
        base.as_os_str(),
        os("--archive"),
        copy.as_os_str(),
        os("--store"),
        store.as_os_str(),
    ]);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("a segment missing"), "{err}");
    assert!(!store.exists());
    let of = |what: &str| counts.iter().find(|c| c.0 == what).unwrap().1.clone();
    assert_ne!(of("a missing segment"), counted(&whole));
    for what in ["a truncated segment", "a segment without its seal"] {
        assert_eq!(of(what), of("a missing segment"), "{what}");
    }
    // A segment without its seal whose linked blob is gone too: the
    // blob's finding, said before the segment broke, counts with the
    // segment's own.
    let (_p, copy) = copy_archive(&archive);
    let linked_id: [u8; 32] = digest(&linked);
    let linked_name = String::from_utf8(td_db::archive::blob_name(&linked_id).to_vec()).unwrap();
    std::fs::remove_file(copy.join(&linked_name)).unwrap();
    let p = copy.join(&first_seg);
    let n = std::fs::metadata(&p).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(n - 4096)
        .unwrap();
    let (st, out) = verify_archive(&copy);
    assert!(!st.success(), "{out}");
    let summary = out.lines().rfind(|l| l.starts_with("segments ")).unwrap();
    assert!(summary.ends_with(", findings 2"), "{out}");
    // The last segment another store's: a recovery that stops before
    // it goes on, and names no end of the archive's from it.
    let (_p, copy) = copy_archive(&archive);
    reheader(&copy.join(segs.last().unwrap()), |h| h.store_id[0] ^= 1);
    let (st, said) = recover(
        &base,
        &copy,
        &store,
        &["--to-commit", &base_commit.to_string()],
    );
    assert!(st.success(), "{said}");
    assert!(!said.contains("ends at LSN"), "{said}");
    assert!(said.contains("not read as the archive's"), "{said}");
}

#[test]
fn serve_refuses_an_archive_flag_and_configuration_that_disagree() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let line = format!("archive {}\n", parent.path().display());
    // Configured, the store's log not archived: refused, nothing made.
    configure(&f, &line);
    let log = start_fails(&f);
    assert!(log.contains("archive-enable the store"), "{log}");
    assert!(named(parent.path(), "").is_empty());
    let dir = enable(&f, parent.path());
    assert_eq!(named(&dir, ""), vec!["archive"]);
    // Archived, not configured: refused.
    configure(&f, "");
    let log = start_fails(&f);
    assert!(log.contains("archive-disable the store"), "{log}");
    configure(&f, &line);
    let child = f.start();
    puts(&f, 1, 5, 1);
    // A second enable, and a disable, of a served store: refused.
    let (st, out) = run(&[os("archive-disable"), os("--store"), f.store.as_os_str()]);
    assert!(!st.success(), "{out}");
    assert!(f.stop(child).success());
    let (st, out) = run(&[
        os("archive-enable"),
        os("--store"),
        f.store.as_os_str(),
        os("--dir"),
        parent.path().as_os_str(),
    ]);
    assert!(!st.success(), "{out}");
    let (st, out) = run(&[os("archive-disable"), os("--store"), f.store.as_os_str()]);
    assert!(st.success() && out.contains("no longer archived"), "{out}");
    let log = start_fails(&f);
    assert!(log.contains("archive-enable the store"), "{log}");
    // The epoch's archive is left as it was, and a second history of
    // the epoch is refused.
    assert!(!named(&dir, "seg-").is_empty());
    let (st, out) = run(&[
        os("archive-enable"),
        os("--store"),
        f.store.as_os_str(),
        os("--dir"),
        parent.path().as_os_str(),
    ]);
    assert!(!st.success(), "{out}");
    configure(&f, "");
    let child = f.start();
    puts(&f, 10, 5, 1);
    assert!(f.stop(child).success());
    // A restore, an import and a recovery clear the flag: a backup of
    // an archived store restores to one served without an archive.
    configure(&f, &line);
    let other = archive_parent();
    let (st, out) = run(&[
        os("archive-enable"),
        os("--store"),
        f.store.as_os_str(),
        os("--dir"),
        other.path().as_os_str(),
    ]);
    assert!(st.success(), "{out}");
    configure(&f, &format!("archive {}\n", other.path().display()));
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    assert!(f.stop(child).success());
    let restored = f.import.join("restored");
    let (st, out) = run(&[
        os("restore"),
        os("--in"),
        base.as_os_str(),
        os("--store"),
        restored.as_os_str(),
    ]);
    assert!(st.success(), "{out}");
    configure(&f, "");
    let child = f.start_store(&restored);
    assert!(f.stop(child).success());
}

/// A killed server leaves its archive's temporaries, which the next
/// start removes, and no gap: the archive goes on from where it ended,
/// and recovers to the last commit.
#[test]
fn a_kill_leaves_temporaries_and_no_gap() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let mut child = f.start();
    puts(&f, 1, 20, 1);
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    let w = Recorder::start(&f);
    w.another();
    // Killed mid-write: the pid this test spawned.
    child.kill().unwrap();
    let _ = child.wait();
    let _ = w.end();
    // What a crash mid-copy leaves.
    std::fs::write(archive.join("seg.tmp"), vec![0x5a; 10_000]).unwrap();
    std::fs::write(archive.join("upload-3.tmp"), vec![0x5a; 10_000]).unwrap();
    assert!(archive.join("running").exists());
    // A prune is refused until a server drained the archive.
    let (st, out) = run(&[
        os("prune-archive"),
        os("--dir"),
        archive.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ]);
    assert!(!st.success() && out.is_empty(), "{out}");
    let child = f.start();
    // The restarted archiver catches up under its own `seg.tmp`; once it
    // has, nothing writes and neither name may exist.
    until("the archive copies", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(!archive.join("seg.tmp").exists());
    assert!(!archive.join("upload-3.tmp").exists());
    puts(&f, 5000, 10, 3);
    let last = digests(&verify_online(&f));
    assert!(f.stop(child).success());
    assert!(!archive.join("running").exists());
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
    let store = f.import.join("resumed");
    let (st, said) = recover(&base, &archive, &store, &[]);
    assert!(st.success(), "{said}");
    assert_eq!(digests(&verify_offline(&store)), last);
}

/// `prune-archive` keeps what recovery from its backup, and any later,
/// needs: the segments from the backup's place on and the blobs they
/// link. A crash part-way, after its header and before the files go,
/// leaves an archive that verifies and recovers, which a prune again
/// finishes; and a server goes on from it.
#[test]
fn a_pruned_archive_recovers_from_its_backup_on() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    let blob = |seed: u8, n: usize| -> Vec<u8> { (0..n).map(|i| (i as u8) ^ seed).collect() };
    put_blob(&mut app, e, 1, &blob(1, 100_000));
    let first = f.store.with_file_name("first");
    backup(&f, &first);
    put_blob(&mut app, e, 2, &blob(2, 110_000));
    puts(&f, 100, 20, 1);
    until("the archive copies", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    let second = f.store.with_file_name("second");
    backup(&f, &second);
    put_blob(&mut app, e, 3, &blob(3, 120_000));
    puts(&f, 200, 20, 1);
    let prune = |before: &Path| {
        run(&[
            os("prune-archive"),
            os("--dir"),
            archive.as_os_str(),
            os("--before"),
            before.as_os_str(),
        ])
    };
    // Not while a server holds it.
    let (st, out) = prune(&second);
    assert!(!st.success(), "{out}");
    let last = digests(&verify_online(&f));
    drop(app);
    assert!(f.stop(child).success());
    let (_whole_parent, whole) = copy_archive(&archive);
    let blobs = named(&archive, "blob-");
    assert_eq!(blobs.len(), 3);
    let (st, out) = prune(&second);
    assert!(st.success(), "{out}");
    let kept = named(&archive, "seg-");
    assert!(kept.len() < named(&whole, "seg-").len(), "{kept:?}");
    // Only the blob linked after the second backup stays.
    let after = named(&archive, "blob-");
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(
        std::fs::metadata(archive.join(&after[0])).unwrap().len(),
        120_000
    );
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
    let store = f.import.join("pruned");
    let (st, said) = recover(&second, &archive, &store, &[]);
    assert!(st.success(), "{said}");
    assert_eq!(digests(&verify_offline(&store)), last);
    std::fs::remove_file(&store).unwrap();
    // The first backup's history is gone.
    let (st, said) = recover(&first, &archive, &store, &[]);
    assert!(!st.success() && said.is_empty(), "{said}");
    assert!(!store.exists());
    // A crash after the header moved: the removed files back.
    for n in named(&whole, "") {
        if n != "archive" && !archive.join(&n).exists() {
            std::fs::copy(whole.join(&n), archive.join(&n)).unwrap();
        }
    }
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
    assert!(out.contains("before the archive's start"), "{out}");
    let (st, said) = recover(&second, &archive, &store, &[]);
    assert!(st.success(), "{said}");
    assert_eq!(digests(&verify_offline(&store)), last);
    std::fs::remove_file(&store).unwrap();
    let (st, out) = prune(&second);
    assert!(st.success(), "{out}");
    assert_eq!(named(&archive, "seg-"), kept);
    assert_eq!(named(&archive, "blob-"), after);
    // A server goes on from the pruned archive.
    let child = f.start();
    puts(&f, 300, 10, 2);
    let last = digests(&verify_online(&f));
    assert!(f.stop(child).success());
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
    let (st, said) = recover(&second, &archive, &store, &[]);
    assert!(st.success(), "{said}");
    assert_eq!(digests(&verify_offline(&store)), last);
}

/// Re-encode the seal of the segment at `p` as changed by `f`.
fn reseal(p: &Path, f: impl Fn(&mut td_db::archive::Seal)) {
    use td_db::archive::{Seal, SECTOR};
    let mut b = std::fs::read(p).unwrap();
    let n = b.len();
    let mut seal = Seal::decode(&b[n - SECTOR..]).unwrap();
    f(&mut seal);
    let mut tail = [0u8; SECTOR];
    seal.encode(&mut tail);
    b[n - SECTOR..].copy_from_slice(&tail);
    std::fs::write(p, b).unwrap();
}

/// Every file in `dir` and its bytes, by name: the archive as it is,
/// but for the empty `prune.lock` a prune or a recovery makes on demand,
/// which holds nothing of it.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    named(dir, "")
        .into_iter()
        .filter(|n| n != "prune.lock")
        .map(|n| {
            let b = std::fs::read(dir.join(&n)).unwrap();
            (n, b)
        })
        .collect()
}

/// The segments in `dir` beginning at `lsn` or after, by first LSN.
fn segments_from(dir: &Path, lsn: u64) -> Vec<(u64, String)> {
    named(dir, "seg-")
        .into_iter()
        .filter_map(|n| Some((td_db::archive::parse_segment_name(n.as_bytes())?, n)))
        .filter(|&(l, _)| l >= lsn)
        .collect()
}

/// What a prune keeps is read whole before it changes anything (DESIGN.md
/// §17): a segment missing just after the backup's place, or further
/// after, refuses it with the archive as it was, and so does an epoch
/// directory that is not private. Recovery checks the place itself
/// before a target can stop it: a backup of a fork, at the LSN where a
/// segment of the archive's history begins, is refused even to its own
/// commit. A server refuses an archive whose end's clock is past its
/// log's.
#[test]
fn a_prune_and_a_recovery_check_the_history_they_keep() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let copied = || {
        until("the archive copies", || {
            stat(&f, "archive_behind_bytes") == 0
        })
    };
    puts(&f, 0, 10, 1);
    copied();
    assert!(f.stop(child).success());
    // A fork of the store and its archive, stopped.
    let fork = f.import.join("fork");
    {
        let mut out = std::fs::File::create_new(&fork).unwrap();
        td_db_server::file::prepare_new(&out).unwrap();
        std::io::copy(&mut std::fs::File::open(&f.store).unwrap(), &mut out).unwrap();
        out.sync_all().unwrap();
    }
    let (fork_parent, _fork_archive) = copy_archive(&archive);
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    for k in 1..4 {
        puts(&f, 100 * k, 10, 1);
        copied();
    }
    assert!(f.stop(child).success());
    // The fork's first batch as long as the store's, other values.
    configure(&f, &format!("archive {}\n", fork_parent.path().display()));
    let child = f.start_store(&fork);
    puts(&f, 100, 10, 2);
    let forked = f.store.with_file_name("forked");
    let fork_commit = backup(&f, &forked);
    assert!(f.stop(child).success());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let sb = td_db::backup::read(&std::fs::File::open(&base).unwrap(), &mut |_| Ok(()))
        .unwrap()
        .superblock;
    let after = segments_from(&archive, sb.log_lsn);
    assert!(after.len() >= 3, "{after:?}");
    assert_eq!(after[0].0, sb.log_lsn, "the backup's place begins one");
    let prune = |dir: &Path| {
        run(&[
            os("prune-archive"),
            os("--dir"),
            dir.as_os_str(),
            os("--before"),
            base.as_os_str(),
        ])
    };
    // A segment missing just after the place, then one further after.
    for gone in [&after[0].1, &after[1].1] {
        let (_p, copy) = copy_archive(&archive);
        std::fs::remove_file(copy.join(gone)).unwrap();
        let was = contents(&copy);
        let (st, out) = prune(&copy);
        assert!(!st.success(), "{gone}: {out}");
        assert_eq!(contents(&copy), was, "{gone}");
        let (st, out) = verify_archive(&copy);
        assert!(!st.success(), "{gone}: {out}");
    }
    // An epoch directory others can read.
    {
        use std::os::unix::fs::PermissionsExt;
        let (_p, copy) = copy_archive(&archive);
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o750)).unwrap();
        let was = contents(&copy);
        let (st, out) = prune(&copy);
        assert!(!st.success(), "{out}");
        assert_eq!(contents(&copy), was);
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // The fork's place is where a segment of the store's history
    // begins, at another chain: refused though the target is the
    // fork's own commit, which no entry need be read to reach.
    let at = td_db::backup::read(&std::fs::File::open(&forked).unwrap(), &mut |_| Ok(()))
        .unwrap()
        .superblock;
    assert!(after.iter().any(|&(l, _)| l == at.log_lsn), "{after:?}");
    assert_ne!((at.log_lsn, at.log_chain), (sb.log_lsn, sb.log_chain));
    let store = f.import.join("recovered");
    let (st, said) = recover(
        &forked,
        &archive,
        &store,
        &["--to-commit", &fork_commit.to_string()],
    );
    assert!(!st.success(), "{said}");
    assert!(!store.exists());
    // The archive's end with a clock past the log's.
    let last = archive.join(&after[after.len() - 1].1);
    let whole = std::fs::read(&last).unwrap();
    reseal(&last, |s| s.end.now_ms += 1_000_000_000);
    let log = start_fails(&f);
    assert!(log.contains("another history"), "{log}");
    std::fs::write(&last, &whole).unwrap();
    let child = f.start();
    assert!(f.stop(child).success());
    // Whole, the prune goes through.
    let (st, out) = prune(&archive);
    assert!(st.success(), "{out}");
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
}

/// `args` run with standard output on `/dev/full`: its status and
/// standard error.
fn run_full(args: &[&std::ffi::OsStr]) -> (ExitStatus, String) {
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let o = Command::new(bin())
        .args(args)
        .stdout(Stdio::from(full))
        .output()
        .unwrap();
    (o.status, String::from_utf8_lossy(&o.stderr).into_owned())
}

fn enable_args<'a>(f: &'a Fixture, parent: &'a Path) -> [&'a std::ffi::OsStr; 5] {
    [
        os("archive-enable"),
        os("--store"),
        f.store.as_os_str(),
        os("--dir"),
        parent.as_os_str(),
    ]
}

/// `archive-enable` takes the epoch directory's lock before it looks in
/// it, and admits a header there only as the one it would write, at
/// the log's end: an enable again at the same place goes on, and one
/// after commits made unarchived, over a directory holding only the
/// header, is refused with the directory unchanged. A directory named
/// with a trailing slash through a link, an empty one and a 0755 one
/// are refused.
#[test]
fn archive_enable_admits_only_the_header_it_would_write() {
    use std::os::unix::fs::PermissionsExt;
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let disable = || run(&[os("archive-disable"), os("--store"), f.store.as_os_str()]);
    // Refused directories, nothing made.
    let link = f.import.join("link");
    std::os::unix::fs::symlink(parent.path(), &link).unwrap();
    let mut slashed = link.as_os_str().to_owned();
    slashed.push("/");
    let open = f.import.join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    for bad in [Path::new(&slashed), Path::new(""), &open] {
        let (st, out) = run(&enable_args(&f, bad));
        assert!(!st.success(), "{bad:?}: {out}");
    }
    assert!(named(parent.path(), "").is_empty());
    assert!(named(&open, "").is_empty());
    // `DIR` as a configuration could name it, or refused: a relative
    // path to a private directory, one past 512 bytes, and one with a
    // space, each leave the store unarchived and the directory empty.
    let private = |p: &Path| {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .unwrap();
    };
    let rel = f.import.join("rel");
    private(&rel);
    let o = Command::new(bin())
        .current_dir(&f.import)
        .args(enable_args(&f, Path::new("rel")))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(named(&rel, "").is_empty());
    let long = f
        .import
        .join("a".repeat(200))
        .join("b".repeat(200))
        .join("c".repeat(200));
    private(&long);
    let (st, out) = run(&enable_args(&f, &long));
    assert!(!st.success(), "{out}");
    assert!(named(&long, "").is_empty());
    // Nor one no configuration line can name: a space in it.
    let spaced = f.import.join("a b");
    private(&spaced);
    let (st, out) = run(&enable_args(&f, &spaced));
    assert!(!st.success(), "{out}");
    assert!(named(&spaced, "").is_empty());
    let (st, out) = disable();
    assert!(st.success() && out.contains("was not archived"), "{out}");
    // A copy of the store, its log not archived, for the lock below.
    let fork = f.import.join("fork");
    {
        let mut out = std::fs::File::create_new(&fork).unwrap();
        td_db_server::file::prepare_new(&out).unwrap();
        std::io::copy(&mut std::fs::File::open(&f.store).unwrap(), &mut out).unwrap();
        out.sync_all().unwrap();
    }
    let dir = enable(&f, parent.path());
    let header = std::fs::read(dir.join("archive")).unwrap();
    // Disabled and enabled again at the same place: the same header.
    let (st, out) = disable();
    assert!(st.success(), "{out}");
    let (st, out) = run(&enable_args(&f, parent.path()));
    assert!(st.success(), "{out}");
    assert_eq!(named(&dir, ""), vec!["archive"]);
    assert_eq!(std::fs::read(dir.join("archive")).unwrap(), header);
    // Beside its own header, a header's temporary that is not a file
    // refuses the enable, which leaves the store unarchived and the
    // directory as it was; a crash's, a file, is removed.
    let (st, out) = disable();
    assert!(st.success(), "{out}");
    let tmp = dir.join("archive.tmp");
    std::fs::create_dir(&tmp).unwrap();
    let o = cli(&enable_args(&f, parent.path()));
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("archive.tmp is not a file"), "{err}");
    assert_eq!(named(&dir, ""), vec!["archive", "archive.tmp"]);
    let (st, out) = disable();
    assert!(st.success() && out.contains("was not archived"), "{out}");
    std::fs::remove_dir(&tmp).unwrap();
    std::fs::write(&tmp, b"a crash's").unwrap();
    let (st, out) = run(&enable_args(&f, parent.path()));
    assert!(st.success(), "{out}");
    assert_eq!(named(&dir, ""), vec!["archive"]);
    assert_eq!(std::fs::read(dir.join("archive")).unwrap(), header);
    // A prune's or a recovery's lock beside it is admitted and kept, as
    // a file of this user's only: a symlink under its name refuses the
    // enable, which leaves the store unarchived.
    let (st, out) = disable();
    assert!(st.success(), "{out}");
    std::os::unix::fs::symlink("archive", dir.join("prune.lock")).unwrap();
    let o = cli(&enable_args(&f, parent.path()));
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(
        err.contains("prune.lock is not a file of this user's"),
        "{err}"
    );
    let (st, out) = disable();
    assert!(st.success() && out.contains("was not archived"), "{out}");
    std::fs::remove_file(dir.join("prune.lock")).unwrap();
    std::fs::write(dir.join("prune.lock"), b"").unwrap();
    let (st, out) = run(&enable_args(&f, parent.path()));
    assert!(st.success(), "{out}");
    assert_eq!(named(&dir, ""), vec!["archive", "prune.lock"]);
    std::fs::remove_file(dir.join("prune.lock")).unwrap();
    // Held by a server: an enable of the copy is refused for that,
    // before it looks at what the directory holds.
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let mut args = enable_args(&f, parent.path());
    args[2] = fork.as_os_str();
    let o = cli(&args);
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(!o.status.success(), "{err}");
    assert!(err.contains("another process holds the archive"), "{err}");
    assert!(f.stop(child).success());
    configure(&f, "");
    // Disabled, commits unarchived, enabled again: refused, unchanged.
    let (st, out) = disable();
    assert!(st.success(), "{out}");
    let child = f.start();
    puts(&f, 1, 5, 1);
    assert!(f.stop(child).success());
    let was = contents(&dir);
    assert_eq!(named(&dir, ""), vec!["archive"]);
    let (st, out) = run(&enable_args(&f, parent.path()));
    assert!(!st.success(), "{out}");
    assert_eq!(contents(&dir), was);
}

/// The archive's commands fail, status 1 with a diagnostic, when their
/// report cannot be written, saying what they did: an enable and a
/// disable done, a prune stopped once its start moved (prune again
/// finishes it), and a recovery that leaves nothing.
#[test]
fn archive_commands_fail_when_their_report_cannot_be_written() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let (st, err) = run_full(&enable_args(&f, parent.path()));
    assert_eq!(st.code(), Some(1), "{err}");
    assert!(err.contains("archived now"), "{err}");
    let disable = [os("archive-disable"), os("--store"), f.store.as_os_str()];
    let (st, err) = run_full(&disable);
    assert_eq!(st.code(), Some(1), "{err}");
    assert!(
        err.contains("no longer archived, but standard output failed"),
        "{err}"
    );
    let (st, out) = run(&disable);
    assert!(st.success() && out.contains("was not archived"), "{out}");
    let dir = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    // A session's segment, then a backup where the next begins: the
    // prune then moves the archive's start, whatever a segment holds.
    let child = f.start();
    puts(&f, 0, 10, 1);
    assert!(f.stop(child).success());
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    puts(&f, 100, 10, 1);
    assert!(f.stop(child).success());
    let prune = [
        os("prune-archive"),
        os("--dir"),
        dir.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ];
    let segments = named(&dir, "seg-");
    let (st, err) = run_full(&prune);
    assert_eq!(st.code(), Some(1), "{err}");
    assert!(err.contains("once the new start was written"), "{err}");
    assert_eq!(named(&dir, "seg-"), segments);
    let (st, out) = verify_archive(&dir);
    assert!(
        st.success() && out.contains("before the archive's start"),
        "{out}"
    );
    let (st, out) = run(&prune);
    assert!(st.success(), "{out}");
    assert!(named(&dir, "seg-").len() < segments.len());
    let store = f.import.join("recovered");
    let (st, err) = run_full(&[
        os("recover"),
        os("--backup"),
        base.as_os_str(),
        os("--archive"),
        dir.as_os_str(),
        os("--store"),
        store.as_os_str(),
    ]);
    assert_eq!(st.code(), Some(1), "{err}");
    assert!(
        err.contains("standard output failed: nothing is made"),
        "{err}"
    );
    assert!(!store.exists());
    assert!(named(&f.import, "recovered").is_empty(), "{err}");
}

/// A server's refused start leaves the archive as it was, a crash's
/// temporaries included, and one whose `running` mark is not a file of
/// its own is refused; `verify-archive` holds what keeps a linked blob
/// from reading against the blob, reading on.
#[test]
fn a_refused_archiver_start_and_an_unreadable_blob_leave_and_say_what_they_should() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let dir = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let b = budget();
    let s = Schema::parse(V1.as_bytes(), &b).unwrap();
    let mut app = connect(&f, "app", &s, &b);
    let e = app
        .hello(&digest(V1.as_bytes()), "app")
        .unwrap()
        .store_epoch;
    let data: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
    put_blob(&mut app, e, 1, &data);
    drop(app);
    puts(&f, 100, 5, 1);
    assert!(f.stop(child).success());
    // A segment missing: refused, the temporaries left.
    let segs = named(&dir, "seg-");
    let last = dir.join(segs.last().unwrap());
    let whole = std::fs::read(&last).unwrap();
    std::fs::remove_file(&last).unwrap();
    for t in ["seg.tmp", "upload-3.tmp", "archive.tmp"] {
        std::fs::write(dir.join(t), b"left").unwrap();
    }
    let log = start_fails(&f);
    assert!(log.contains("segments are missing"), "{log}");
    assert_eq!(named(&dir, "seg.tmp"), vec!["seg.tmp"]);
    assert_eq!(named(&dir, "upload-"), vec!["upload-3.tmp"]);
    assert_eq!(named(&dir, "archive.tmp"), vec!["archive.tmp"]);
    std::fs::write(&last, &whole).unwrap();
    // A `running` that is not the server's file: refused.
    std::fs::create_dir(dir.join("running")).unwrap();
    let log = start_fails(&f);
    assert!(log.contains("running mark"), "{log}");
    std::fs::remove_dir(dir.join("running")).unwrap();
    let child = f.start();
    assert!(f.stop(child).success());
    assert!(named(&dir, "").iter().all(|n| !n.ends_with(".tmp")));
    assert!(!dir.join("running").exists());
    // A directory under a linked blob's name.
    let blobs = named(&dir, "blob-");
    assert_eq!(blobs.len(), 1);
    let blob = dir.join(&blobs[0]);
    std::fs::remove_file(&blob).unwrap();
    std::fs::create_dir(&blob).unwrap();
    let (st, out) = verify_archive(&dir);
    assert!(!st.success(), "{out}");
    let id = blobs[0].strip_prefix("blob-").unwrap();
    assert!(
        out.lines().any(|l| l.starts_with(&format!("blob {id}: "))),
        "{out}"
    );
    assert!(out.contains("findings 1"), "{out}");
    assert!(!out.contains("does not begin"), "{out}");
    for seg in named(&dir, "seg-") {
        assert!(
            out.lines()
                .any(|l| l.starts_with(&format!("segment {seg}: ")) && l.contains("entries")),
            "{seg}: {out}"
        );
    }
}

/// Every command holds an archive directory to the server's check before
/// it reads anything there: `verify-archive` and `recover`, in either
/// of its forms, refuse a link to one and a 0755 one. A backup at the
/// archive's start is held to the start's clock by `prune-archive` and
/// `recover` alike. A server whose `running` mark is not its file at
/// the stop exits 1.
#[test]
fn archive_directories_clocks_and_marks_are_checked() {
    use std::os::unix::fs::PermissionsExt;
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let dir = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    assert!(f.stop(child).success());
    let store = f.import.join("recovered");
    let mode = |p: &Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    // Another command's flag is a usage error, never ignored: a
    // recovery with `grow`'s `--to`, and a prune with a recovery's
    // target, make and change nothing.
    let was = contents(&dir);
    let (st, said) = recover(&base, &dir, &store, &["--to", "5"]);
    assert_eq!(st.code(), Some(2), "{said}");
    assert!(!store.exists());
    let (st, out) = run(&[
        os("prune-archive"),
        os("--dir"),
        dir.as_os_str(),
        os("--before"),
        base.as_os_str(),
        os("--to-commit"),
        os("1"),
    ]);
    assert_eq!(st.code(), Some(2), "{out}");
    assert_eq!(contents(&dir), was);
    // Whole: both read it, both forms.
    let (st, out) = verify_archive(&dir);
    assert!(st.success(), "{out}");
    for a in [&dir, parent.path()] {
        let (st, said) = recover(&base, a, &store, &[]);
        assert!(st.success(), "{said}");
        std::fs::remove_file(&store).unwrap();
    }
    // Links to the epoch directory and to `DIR`.
    let to_dir = f.import.join("to-dir");
    let to_parent = f.import.join("to-parent");
    std::os::unix::fs::symlink(&dir, &to_dir).unwrap();
    std::os::unix::fs::symlink(parent.path(), &to_parent).unwrap();
    let (st, out) = verify_archive(&to_dir);
    assert!(!st.success(), "{out}");
    for a in [&to_dir, &to_parent] {
        let (st, said) = recover(&base, a, &store, &[]);
        assert!(!st.success(), "{a:?}: {said}");
        assert!(!store.exists());
    }
    // 0755: the epoch directory, then `DIR`.
    mode(&dir, 0o755);
    let (st, out) = verify_archive(&dir);
    assert!(!st.success(), "{out}");
    for a in [&dir, parent.path()] {
        let (st, said) = recover(&base, a, &store, &[]);
        assert!(!st.success(), "{a:?}: {said}");
        assert!(!store.exists());
    }
    mode(&dir, 0o700);
    mode(parent.path(), 0o755);
    let (st, said) = recover(&base, parent.path(), &store, &[]);
    assert!(!st.success(), "{said}");
    assert!(!store.exists());
    mode(parent.path(), 0o700);
    // The start's clock past the backup's: refused by both.
    let header = dir.join("archive");
    let whole = std::fs::read(&header).unwrap();
    let mut h = td_db::archive::ArchiveHeader::decode(&whole).unwrap();
    h.start.now_ms += 1_000_000_000;
    let mut b = [0u8; td_db::archive::SECTOR];
    h.encode(&mut b);
    std::fs::write(&header, b).unwrap();
    let (st, out) = run(&[
        os("prune-archive"),
        os("--dir"),
        dir.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ]);
    assert!(!st.success(), "{out}");
    let (st, said) = recover(&base, &dir, &store, &[]);
    assert!(!st.success(), "{said}");
    assert!(!store.exists());
    std::fs::write(&header, &whole).unwrap();
    // `running` replaced by a directory while served: the stop fails.
    let child = f.start();
    puts(&f, 0, 3, 1);
    std::fs::remove_file(dir.join("running")).unwrap();
    std::fs::create_dir(dir.join("running")).unwrap();
    assert!(!f.stop(child).success(), "{}", f.log_text());
    assert!(f.log_text().contains("running mark"), "{}", f.log_text());
    std::fs::remove_dir(dir.join("running")).unwrap();
    let child = f.start();
    assert!(f.stop(child).success());
    let (st, out) = verify_archive(&dir);
    assert!(st.success(), "{out}");
    // Segments now follow the start: with the start's clock a
    // millisecond past the backup's, in the header and the first
    // segment alike, a segment still whole and the archive's, both
    // still refuse.
    let segs = segments_from(&dir, 0);
    assert!(!segs.is_empty());
    let first = dir.join(&segs[0].1);
    let seg = std::fs::read(&first).unwrap();
    let mut h = td_db::archive::ArchiveHeader::decode(&whole).unwrap();
    h.start.now_ms += 1;
    h.encode(&mut b);
    std::fs::write(&header, b).unwrap();
    reheader(&first, |s| s.first.now_ms += 1);
    let (st, out) = verify_archive(&dir);
    assert!(st.success(), "{out}");
    let unheld = |args: &[&std::ffi::OsStr]| {
        let o = cli(args);
        let says = b"does not hold the backup's place";
        assert!(!o.status.success());
        assert!(o.stderr.windows(says.len()).any(|w| w == says), "{o:?}");
    };
    let prune = [
        os("prune-archive"),
        os("--dir"),
        dir.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ];
    let recovery = [
        os("recover"),
        os("--backup"),
        base.as_os_str(),
        os("--archive"),
        dir.as_os_str(),
        os("--store"),
        store.as_os_str(),
    ];
    unheld(&prune);
    unheld(&recovery);
    assert!(!store.exists());
    std::fs::write(&header, &whole).unwrap();
    std::fs::write(&first, &seg).unwrap();
    let (st, out) = run(&prune);
    assert!(st.success(), "{out}");
    let (st, said) = run(&recovery);
    assert!(st.success(), "{said}");
}

/// More than the rows of 850-byte pads an 8 KiB leaf holds: the stride
/// at which each row a transaction updates is on a leaf of its own.
const STRIDE: u32 = 10;
/// Rows each of the test's transactions writes, four calls of 1,024
/// (a statement writes 4,096 at most, a transaction 8,192, DESIGN.md
/// §18): two such transactions in a group touch 8,192 leaves.
const TXN_ROWS: u32 = 4096;

const VL: &str = "store p version 1;
role app;
table w { id u32, v u32, pad bytes(..850), primary key (id), }
command fill(ids [u32; 1024], pad bytes(..850)) for app {
    for i in $ids { insert w (id, v, pad) values (i, 0, $pad); }
}
command touch(ids [u32; 1024], v u32) for app {
    for i in $ids { update w set v = $v where id = i; }
}
query sweep(lo u32) for app { select id from w where id >= $lo limit 4096 scan 4096 }
";

/// Read every row of `w` once, below `total`, so that a transaction's
/// leaves are in the cache: one reads 256 from storage at most.
fn warm(c: &mut Client<'_, Sock>, total: u32) {
    let st = c.statement("sweep").unwrap();
    let mut lo = 0u32;
    while lo < total {
        let mut cont = Continuation::new();
        let args = [Arg::Value(Value::Uint(lo.into()))];
        let mut n = 0u32;
        c.query(st, &args, &mut cont, &mut |_| n += 1).unwrap();
        assert!(n > 0);
        lo += n;
    }
}

/// A transaction of `TXN_ROWS` rows from `from`, `step` apart: inserted
/// with `pad` when `v` is `None`, else set to `v`. An update may abort
/// `ReadBudget`, past a transaction's 256 storage reads should the cache
/// have let a leaf go, or `Deadline`: dropped unrun as its deadline
/// passed in the writer's queue, or aborted at its next call if it
/// passed as it ran. A burst's pair waits out the first's group and its
/// sync, which a loaded disk can hold for seconds. Either applied
/// nothing (DESIGN.md section 16, "Protocol") and is returned. A fill
/// so aborted `Deadline` is sent again, as `txn_run` sends one.
fn rows_txn(
    c: &mut Client<'_, Sock>,
    e: [u8; 16],
    from: u32,
    step: u32,
    v: Option<u32>,
) -> Result<(), wire::AbortReason> {
    let pad = [7u8; 850];
    let st = c
        .statement(if v.is_some() { "touch" } else { "fill" })
        .unwrap();
    let ids: Vec<Vec<Value<'_>>> = (0..TXN_ROWS / 1024)
        .map(|k| {
            (0..1024)
                .map(|i| Value::Uint((from + (k * 1024 + i) * step).into()))
                .collect()
        })
        .collect();
    let second = match v {
        Some(v) => Value::Uint(v.into()),
        None => Value::Bytes(&pad),
    };
    let args: Vec<[Arg<'_>; 2]> = ids
        .iter()
        .map(|a| [Arg::Array(a), Arg::Value(second)])
        .collect();
    let calls: Vec<CallIn<'_>> = args
        .iter()
        .map(|a| CallIn {
            statement: st,
            args: a,
        })
        .collect();
    let until = Instant::now() + HANG;
    loop {
        let h = TxnHead {
            deadline_ms: 10_000,
            ..head(c, e, op_id(9))
        };
        let o = c.txn(&h, &calls);
        let reason = match o {
            Outcome::Committed { .. } => return Ok(()),
            Outcome::Aborted { reason, .. } => reason,
            _ => panic!("{o:?}"),
        };
        match (reason, v) {
            (wire::AbortReason::Deadline, None) if Instant::now() < until => {}
            (wire::AbortReason::ReadBudget | wire::AbortReason::Deadline, Some(_)) => {
                return Err(reason)
            }
            _ => panic!("{o:?}"),
        }
    }
}

/// A transaction whose program reaches more distinct pages than half the
/// server's cache, the `txn_pages` its `Ready` reports, is answered
/// `Aborted(Footprint)` over the wire by the send that reads past them,
/// at most the second on a quiet store, and the same at every send after
/// (DESIGN.md §12, the resend contract).
#[test]
fn a_transaction_past_half_the_cache_is_aborted_footprint() {
    let g = gid();
    let cfg = format!("connections 8\ncache-frames 1024\nrole app group {g} quota 6\n");
    // The rows below take some 16 MiB.
    let f = Fixture::with_args(Some(VL), &cfg, &["--size", "32M"]);
    let child = f.start();
    let b = budget();
    let s = Schema::parse(VL.as_bytes(), &b).unwrap();
    let dg = digest(VL.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let ready = app.hello(&dg, "app").unwrap();
    assert_eq!(ready.limits.txn_pages, 512);
    let e = ready.store_epoch;
    let pad = [7u8; 850];
    let fill = app.statement("fill").unwrap();
    let touch = app.statement("touch").unwrap();
    // 10,240 rows of some 860 bytes, a call of 1,024 a transaction.
    for k in 0..10u32 {
        let ids: Vec<Value<'_>> = (k * 1024..(k + 1) * 1024)
            .map(|i| Value::Uint(i.into()))
            .collect();
        let args = [Arg::Array(&ids), Arg::Value(Value::Bytes(&pad))];
        let calls = [CallIn {
            statement: fill,
            args: &args,
        }];
        commit(&mut app, e, 1, &calls);
    }
    // Start cold so the first send must reach the read limit.
    drop(app);
    assert!(f.stop(child).success());
    let child = f.start();
    let mut app = connect(&f, "app", &s, &b);
    assert_eq!(app.hello(&dg, "app").unwrap().store_epoch, e);
    // 1,024 rows ten apart, each on a leaf of its own: past 512 pages.
    let ids: Vec<Value<'_>> = (0..1024u32)
        .map(|i| Value::Uint((i * STRIDE).into()))
        .collect();
    let args = [Arg::Array(&ids), Arg::Value(Value::Uint(1))];
    let mut ends = vec![];
    let mut late = false;
    let until = Instant::now() + HANG;
    while ends.len() < 4 {
        let h = TxnHead {
            deadline_ms: 10_000,
            ..head(&mut app, e, op_id(2))
        };
        let o = app.txn(
            &h,
            &[CallIn {
                statement: touch,
                args: &args,
            }],
        );
        let end = match o {
            // Dropped unrun, or stopped in its one call: the answers are
            // the same, and what it read until then stays cached.
            Outcome::Aborted {
                reason: wire::AbortReason::Deadline,
                call: 0,
            } if Instant::now() < until => {
                late = true;
                continue;
            }
            Outcome::Aborted { reason, call } => (reason, call),
            o => panic!("{o:?}"),
        };
        ends.push(end);
    }
    let footprint = (wire::AbortReason::Footprint, 0);
    let first = ends.iter().position(|e| *e == footprint).unwrap();
    // The second send that ends, or the first after ones that read some
    // of the pages before their deadline.
    assert!(first == 1 || late && first == 0, "late {late}: {ends:?}");
    assert!(
        ends[..first]
            .iter()
            .all(|e| *e == (wire::AbortReason::ReadBudget, 0)),
        "{ends:?}"
    );
    assert!(ends[first..].iter().all(|e| *e == footprint), "{ends:?}");
    drop(app);
    assert!(f.stop(child).success());
}

/// A primary whose cache is far larger than recovery's commits a group
/// that pins more pages than recovery's cache holds; recovery takes it
/// in a larger cache, and reaches the primary's state (DESIGN.md §17).
#[test]
fn recovery_replays_a_group_from_a_primary_with_a_far_larger_cache() {
    let parent = archive_parent();
    let g = gid();
    let cfg = format!("connections 8\ncache-frames 32768\nrole app group {g} quota 6\n");
    let f = Fixture::with_args(Some(VL), &cfg, &["--size", "512M"]);
    let archive = enable(&f, parent.path());
    std::fs::write(
        &f.config,
        stated(&format!("{cfg}archive {}\n", parent.path().display())),
    )
    .unwrap();
    let child = f.start();
    let b = budget();
    let s = Schema::parse(VL.as_bytes(), &b).unwrap();
    let dg = digest(VL.as_bytes());
    let mut app = connect(&f, "app", &s, &b);
    let e = app.hello(&dg, "app").unwrap().store_epoch;
    // Two transactions' rows, each on a leaf of its own.
    let total = 2 * TXN_ROWS * STRIDE;
    for k in 0..total / TXN_ROWS {
        rows_txn(&mut app, e, k * TXN_ROWS, 1, None).unwrap();
    }
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    drop(app);
    assert!(f.stop(child).success());
    // Both in one group: a first transaction holds the writer while the
    // two are queued behind it. A recovery that needed the larger cache
    // says so; else the burst is tried again. A burst not wholly
    // committed is tried again without a recovery, and one with a
    // transaction dropped past its deadline, which says nothing of the
    // grouping, under a bound of its own.
    let store = f.import.join("large");
    let mut v = 1;
    let mut tries = 0;
    let mut late = 0;
    let burst = |from: u32, v: u32| {
        let path = f.socket("app");
        std::thread::spawn(move || {
            let b = budget();
            let s = Schema::parse(VL.as_bytes(), &b).unwrap();
            let stream = UnixStream::connect(path).unwrap();
            stream.set_read_timeout(Some(HANG)).unwrap();
            let mut c = Client::new(Sock(stream), &s, &b).unwrap();
            let e = c.hello(&digest(VL.as_bytes()), "b").unwrap().store_epoch;
            rows_txn(&mut c, e, from, STRIDE, Some(v))
        })
    };
    loop {
        let child = f.start();
        let mut app = connect(&f, "app", &s, &b);
        app.hello(&dg, "app").unwrap();
        warm(&mut app, total);
        drop(app);
        let first = burst(0, v);
        std::thread::sleep(Duration::from_millis(5));
        let pair = [burst(0, v + 1), burst(TXN_ROWS * STRIDE, v + 2)];
        let mut ends = vec![first.join().unwrap()];
        for t in pair {
            ends.push(t.join().unwrap());
        }
        let all = ends.iter().all(Result::is_ok);
        assert!(f.stop(child).success());
        if all {
            // The stopped primary verified while recovery runs: each is
            // long in a debug build.
            let (want, (st, said)) = std::thread::scope(|sc| {
                let primary = sc.spawn(|| digests(&verify_offline(&f.store)));
                let r = recover(&base, &archive, &store, &[]);
                (primary.join().unwrap(), r)
            });
            assert!(st.success(), "{said}");
            assert_eq!(digests(&verify_offline(&store)), want);
            if said.contains("replaying in 16384 frames") {
                break;
            }
            std::fs::remove_file(&store).unwrap();
            tries += 1;
            assert!(tries < 4, "never one group: {said}");
        } else if ends.contains(&Err(wire::AbortReason::Deadline)) {
            late += 1;
            assert!(late < 10, "dropped past its deadline each time: {ends:?}");
        } else {
            tries += 1;
            assert!(tries < 4, "never wholly committed: {ends:?}");
        }
        v += 3;
    }
    // Such a group again, the server killed before any checkpoint: the
    // offline opens recover it in a grown cache, `archive-disable` on
    // the store and `verify` on a copy of it (DESIGN.md §16). A burst
    // not wholly committed is stopped and tried again, under a bound
    // of its own.
    let mut missed = 0;
    let child = loop {
        let child = f.start();
        let mut app = connect(&f, "app", &s, &b);
        app.hello(&dg, "app").unwrap();
        warm(&mut app, total);
        drop(app);
        v += 3;
        let first = burst(0, v);
        std::thread::sleep(Duration::from_millis(5));
        let pair = [burst(0, v + 1), burst(TXN_ROWS * STRIDE, v + 2)];
        let mut ends = vec![first.join().unwrap()];
        for t in pair {
            ends.push(t.join().unwrap());
        }
        if ends.iter().all(Result::is_ok) {
            break child;
        }
        assert!(f.stop(child).success());
        missed += 1;
        assert!(missed < 10, "never wholly committed: {ends:?}");
    };
    drop(child);
    let copy = f.import.join("killed");
    {
        let mut out = std::fs::File::create_new(&copy).unwrap();
        td_db_server::file::prepare_new(&out).unwrap();
        std::io::copy(&mut std::fs::File::open(&f.store).unwrap(), &mut out).unwrap();
        out.sync_all().unwrap();
    }
    // The two at once: each recovery is long in a debug build.
    std::thread::scope(|sc| {
        let verify = sc.spawn(|| verify_offline(&copy));
        let (st, out) = run(&[os("archive-disable"), os("--store"), f.store.as_os_str()]);
        assert!(st.success() && out.contains("no longer archived"), "{out}");
        let report = verify.join().unwrap();
        assert!(report.contains("entries past the checkpoint"), "{report}");
    });
}

/// A prune never moves the start over a gap, wherever it is: with the
/// archive's first segment there, the next missing and the ones after
/// it there up to one beginning at the backup's place, the prune is
/// refused for a segment missing before the backup and the archive is
/// unchanged; so it is with the first missing too, with every segment
/// to the place's own missing, and with the place's and the one before
/// it missing. A recovery needs none before the place's: with them gone
/// it recovers the same state, and it holds the directory's lock
/// shared, refused while one is held alone. Whole again, the prune goes
/// through, keeping the segments from the place on.
#[test]
fn a_prune_refuses_a_gap_before_the_backup() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    // Two sessions' segments, then a backup where the third begins.
    for k in 0..2 {
        let child = f.start();
        puts(&f, 100 * k, 5, 1);
        assert!(f.stop(child).success());
    }
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    puts(&f, 300, 5, 1);
    assert!(f.stop(child).success());
    let sb = td_db::backup::read(&std::fs::File::open(&base).unwrap(), &mut |_| Ok(()))
        .unwrap()
        .superblock;
    // At least a segment a session before the place, which begins one.
    let segs = segments_from(&archive, 0);
    let before = segs.iter().filter(|&&(l, _)| l < sb.log_lsn).count();
    assert!(before >= 2, "{segs:?}");
    assert!(
        segs.iter().any(|&(l, _)| l == sb.log_lsn),
        "the backup's place begins one: {segs:?}"
    );
    let prune = |dir: &Path| {
        let o = cli(&[
            os("prune-archive"),
            os("--dir"),
            dir.as_os_str(),
            os("--before"),
            base.as_os_str(),
        ]);
        let says = b"a segment missing or not the archive's before the backup";
        assert!(!o.status.success(), "{o:?}");
        assert!(o.stderr.windows(says.len()).any(|w| w == says), "{o:?}");
    };
    // The place's segment, the one before it and every one up to it:
    // so no segment begins at the place, and none or one before it ends
    // short of it.
    let at = segs.iter().position(|&(l, _)| l == sb.log_lsn).unwrap();
    let to_place: Vec<usize> = (0..=at).collect();
    for gone in [&[1][..], &[0, 1][..], &to_place[..], &[at - 1, at][..]] {
        let (_p, copy) = copy_archive(&archive);
        for &g in gone {
            std::fs::remove_file(copy.join(&segs[g].1)).unwrap();
        }
        let was = contents(&copy);
        prune(&copy);
        assert_eq!(contents(&copy), was, "{gone:?}");
        // To `verify-archive` a gap is one a segment follows; an
        // archive cut short at its end is whole, only shorter.
        let (st, out) = verify_archive(&copy);
        let followed = gone
            .iter()
            .any(|&g| g + 1 < segs.len() && !gone.contains(&(g + 1)));
        assert_eq!(st.success(), !followed, "{gone:?}: {out}");
    }
    // Recovery reads from the backup's segment on: every segment before
    // it gone, the start unmoved, it recovers the state the whole
    // archive recovers.
    let whole = f.import.join("whole");
    let (st, said) = recover(&base, &archive, &whole, &[]);
    assert!(st.success(), "{said}");
    let (_p, copy) = copy_archive(&archive);
    for (_, n) in &segs[..at] {
        std::fs::remove_file(copy.join(n)).unwrap();
    }
    let part = f.import.join("part");
    let (st, said) = recover(&base, &copy, &part, &[]);
    assert!(st.success(), "{said}");
    assert_eq!(
        digests(&verify_offline(&part)),
        digests(&verify_offline(&whole))
    );
    // The history's lock, `prune.lock`: held alone, as a prune holds
    // it, it refuses a recovery, which makes nothing; held shared, as a
    // recovery holds it, it refuses a prune, which changes nothing. The
    // directory's own lock, a server's, does not refuse the recovery.
    let history = |dir: &Path| {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("prune.lock"))
            .unwrap()
    };
    let says = |o: &std::process::Output, what: &[u8]| {
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(o.stderr.windows(what.len()).any(|w| w == what), "{o:?}");
    };
    let recovery = |to: &Path| {
        cli(&[
            os("recover"),
            os("--backup"),
            base.as_os_str(),
            os("--archive"),
            copy.as_os_str(),
            os("--store"),
            to.as_os_str(),
        ])
    };
    let locked = f.import.join("locked");
    // Anything but a file of this user's under its name is refused: a
    // symlink, even to a file of the archive's.
    let _ = std::fs::remove_file(copy.join("prune.lock"));
    std::os::unix::fs::symlink("archive", copy.join("prune.lock")).unwrap();
    says(
        &recovery(&locked),
        b"prune.lock is not a file of this user's",
    );
    assert!(!locked.exists());
    std::fs::remove_file(copy.join("prune.lock")).unwrap();
    let lock = history(&copy);
    lock.try_lock().unwrap();
    says(&recovery(&locked), b"a prune holds the archive");
    assert!(!locked.exists());
    lock.unlock().unwrap();
    // The prune below succeeds once this is let go.
    let shared = history(&archive);
    shared.try_lock_shared().unwrap();
    let was = contents(&archive);
    let o = cli(&[
        os("prune-archive"),
        os("--dir"),
        archive.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ]);
    says(&o, b"a recovery holds the archive");
    assert_eq!(contents(&archive), was);
    drop(shared);
    let dir_lock = std::fs::File::open(&copy).unwrap();
    dir_lock.try_lock().unwrap();
    let o = recovery(&locked);
    assert!(o.status.success(), "{o:?}");
    drop(dir_lock);
    drop(lock);
    let (st, out) = run(&[
        os("prune-archive"),
        os("--dir"),
        archive.as_os_str(),
        os("--before"),
        base.as_os_str(),
    ]);
    assert!(st.success(), "{out}");
    assert_eq!(
        segments_from(&archive, 0),
        segments_from(&archive, sb.log_lsn)
    );
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
}

/// A recovery runs beside a server of the archive's epoch that goes on
/// committing (DESIGN.md §17): the server holds the directory's lock,
/// the recovery only the history's, shared. One to the commit the
/// primary verified at a quiet point has the primary's state there;
/// one to the end replays the archive as it listed it, names where that
/// ends, and has the state a recovery to that commit from the archive
/// after the server stops has. The writer uploads and links blobs too,
/// one the recoveries read uploaded again and again as they run: a
/// duplicate leaves the blob's copy as it was, which they read.
#[test]
fn a_recovery_runs_beside_a_serving_server() {
    let parent = archive_parent();
    let f = Fixture::new(Some(V1), &config(""));
    let archive = enable(&f, parent.path());
    configure(&f, &format!("archive {}\n", parent.path().display()));
    let child = f.start();
    let copied = || {
        until("the archive copies", || {
            stat(&f, "archive_behind_bytes") == 0
        })
    };
    puts(&f, 0, 10, 1);
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    puts(&f, 100, 10, 1);
    let bytes = |seed: u8, n: usize| -> Vec<u8> { (0..n).map(|i| (i as u8) ^ seed).collect() };
    let same = bytes(7, 80_000);
    let b = budget();
    let schema = Schema::parse(V1.as_bytes(), &b).unwrap();
    let hello =
        |c: &mut Client<'_, Sock>| c.hello(&digest(V1.as_bytes()), "app").unwrap().store_epoch;
    {
        let mut app = connect(&f, "app", &schema, &b);
        let e = hello(&mut app);
        put_blob(&mut app, e, 9_000, &same);
        put_blob(&mut app, e, 9_001, &bytes(9, 40_000));
    }
    copied();
    let want = digests(&verify_online(&f));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let at = f.import.join("at");
    let end = f.import.join("end");
    // The writer stops before anything is judged, so a failure ends
    // the test rather than leaving it waiting on the writer.
    let (written, to_at, to_end) = std::thread::scope(|sc| {
        let writer = sc.spawn(|| {
            let mut app = connect(&f, "app", &schema, &b);
            let e = hello(&mut app);
            let mut k = 0u32;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                put(&mut app, e, 1000 + k, 2).unwrap();
                // The blob the recoveries read, again; now and then a
                // new one.
                put_blob(&mut app, e, 10_000 + k, &same);
                if k.is_multiple_of(4) {
                    put_blob(&mut app, e, 20_000 + k, &bytes(k as u8, 30_000));
                }
                k += 1;
            }
            k
        });
        let to_at = recover(&base, &archive, &at, &["--to-commit", want.2.as_str()]);
        let to_end = recover(&base, &archive, &end, &[]);
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        (writer.join().unwrap(), to_at, to_end)
    });
    assert!(to_at.0.success(), "{}", to_at.1);
    let (st, said) = to_end;
    assert!(st.success(), "{said}");
    assert!(written > 0);
    // The recovery made the history's lock: empty, private, its own.
    let m = std::fs::symlink_metadata(archive.join("prune.lock")).unwrap();
    assert!(m.file_type().is_file());
    assert_eq!((m.mode() & 0o7777, m.len()), (0o600, 0));
    assert!(
        said.contains("the archive as listed ends at LSN "),
        "{said}"
    );
    assert_eq!(digests(&verify_offline(&at)), want);
    let got = digests(&verify_offline(&end));
    assert!(got.2.parse::<u64>().unwrap() >= want.2.parse::<u64>().unwrap());
    assert!(f.stop(child).success(), "{}", f.log_text());
    // Again from the archive whole, its epoch directory 0500 as on
    // read-only media: the lock there is opened as it is.
    let again = f.import.join("again");
    let mode = |m: u32| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&archive, std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o500);
    let (st, said) = recover(&base, &archive, &again, &["--to-commit", got.2.as_str()]);
    mode(0o700);
    assert!(st.success(), "{said}");
    assert_eq!(digests(&verify_offline(&again)), got);
    let (st, out) = verify_archive(&archive);
    assert!(st.success(), "{out}");
}

// ---- growth (DESIGN.md §16, "Growth") ----

/// Rows of blobs, deleted again, and a query to keep a snapshot busy.
const GROWS: &str = "store g version 1;
role app;
table t { id u32, b blob, primary key (id), }
command putb(id u32, b blob) for app { insert t (id, b) values ($id, $b); }
command del(id u32) for app { delete from t where id = $id; }
query get(id u32) for app { select id from t where id = $id }
";

const MIB: u64 = 1 << 20;

/// Bytes a unit of `sh`'s `ulimit -f` is, read off the limit it sets
/// by the shell's own builtins: `sh` and `/proc` are all it needs.
fn fsize_unit() -> u64 {
    let o = Command::new("sh")
        .args([
            "-c",
            "ulimit -f 1 && while read -r l; do echo \"$l\"; done < /proc/self/limits",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    text.lines()
        .find(|l| l.starts_with("Max file size"))
        .and_then(|l| l.split_whitespace().nth(3))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no file size limit in {text}"))
}

/// A blob of `len` bytes no other call makes.
fn distinct(len: u64, n: u32) -> Vec<u8> {
    (0..len as u32)
        .map(|i| (i ^ n.wrapping_mul(7919)) as u8)
        .collect()
}

fn begin_upload_retrying(c: &mut Client<'_, Sock>, data: &[u8]) -> Result<(), Error> {
    let hash = digest(data);
    let start = Instant::now();
    loop {
        match c.blob_begin(data.len() as u64, &hash, UPLOAD_MS) {
            Err(Error::Refused(Refusal::Busy)) => {
                assert!(start.elapsed() < HANG, "{}", c.message());
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

fn upload_retrying(c: &mut Client<'_, Sock>, data: &[u8]) -> Result<[u8; 32], Error> {
    begin_upload_retrying(c, data)?;
    for part in data.chunks(64 << 10) {
        c.blob_data(part)?;
    }
    c.blob_end()
}

/// How long the server holds an upload for room, and a little less.
const HELD: Duration = Duration::from_millis(8_900);

/// Upload `data` to a store that can grow for it, refused only by a disk
/// so slow that the server held the request for as long as it holds one.
fn upload_held(f: &Fixture, c: &mut Client<'_, Sock>, data: &[u8]) -> [u8; 32] {
    let start = Instant::now();
    let hash = digest(data);
    loop {
        let asked = Instant::now();
        match c.blob_begin(data.len() as u64, &hash, UPLOAD_MS) {
            Ok(()) => break,
            Err(Error::Aborted(wire::AbortReason::Space) | Error::Refused(Refusal::Busy))
                if asked.elapsed() >= HELD =>
            {
                assert!(start.elapsed() < HANG, "never room: {}", f.log_text());
            }
            Err(e) => panic!("{e:?} {}: {}", c.message(), f.log_text()),
        }
    }
    for part in data.chunks(64 << 10) {
        c.blob_data(part).unwrap();
    }
    c.blob_end().unwrap()
}

/// Link blob `id` as row `row`.
fn link_row(c: &mut Client<'_, Sock>, epoch: [u8; 16], row: u32, id: &[u8; 32]) {
    let pb = c.statement("putb").unwrap();
    let args = [
        Arg::Value(Value::Uint(row.into())),
        Arg::Value(Value::Blob(id)),
    ];
    let calls = [CallIn {
        statement: pb,
        args: &args,
    }];
    commit(c, epoch, 20, &calls);
}

type Space = std::collections::BTreeMap<&'static str, u64>;

/// `line` said at least once in `log`, and at most once a minute since
/// `since`: the first time, then no more often, however slow the host.
fn once_a_minute(log: &str, line: &str, since: Instant) {
    let n = log.matches(line).count() as u64;
    let most = 1 + since.elapsed().as_secs() / 60;
    assert!(
        (1..=most).contains(&n),
        "{n} of {line:?}, at most {most}: {log}"
    );
}

/// The number after `before` where the log first has it.
fn logged(log: &str, before: &str) -> u64 {
    let (_, rest) = log
        .split_once(before)
        .unwrap_or_else(|| panic!("no {before:?}: {log}"));
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().unwrap()
}

/// The space and growth lines once `ok` holds of them.
fn space_when(f: &Fixture, what: &str, ok: impl Fn(&Space) -> bool) -> Space {
    let end = Instant::now() + HANG;
    loop {
        let v = space(f);
        if ok(&v) {
            return v;
        }
        assert!(
            Instant::now() < end,
            "never {what}: {v:?}\n{}",
            f.log_text()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `grow --run` with `args` besides: its status, output and error.
fn grow_run(f: &Fixture, args: &[&str]) -> (ExitStatus, String, String) {
    let mut all = vec![os("grow"), os("--run"), f.run.as_os_str()];
    all.extend(args.iter().map(|a| os(a)));
    let o = cli(&all);
    (
        o.status,
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn state(v: &Space) -> &'static str {
    GROW_STATES[v["grow_state"] as usize]
}

/// A server with only `max-size` set, small, grows its small store by
/// the defaults cut to its size: by its size each time, when under a
/// quarter of it is left, up to the maximum, and then says it is at its
/// maximum, that space is low and that a request was refused for space. Each publish
/// that raised the size is a `grows` and a "grew" line; a checkpoint
/// during a fill publishes what is filled, so there may be more than
/// the two growths.
#[test]
fn a_default_server_grows_its_store_to_its_maximum() {
    let since = Instant::now();
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\nrole app group {g}\n"),
        &["--size", "8M"],
    );
    let child = f.start();
    let first = space(&f);
    assert_eq!(
        (state(&first), first["size_bytes"], first["size_max_bytes"]),
        ("idle", 8 * MIB, 32 * MIB)
    );
    assert_eq!(first["grows"], 0);
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    // Half a MiB at a time until the store, at its maximum, is full.
    let mut sizes = vec![first["size_bytes"]];
    let mut row = 0;
    loop {
        assert!(since.elapsed() < HANG, "never full: {}", f.log_text());
        match upload_retrying(&mut c, &distinct(MIB / 2, row)) {
            Ok(id) => link_row(&mut c, e, row, &id),
            Err(Error::Aborted(wire::AbortReason::Space)) => {
                if space(&f)["size_bytes"] == 32 * MIB {
                    break;
                }
                // Refused before a growth: one starts for it.
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => panic!("{e:?}: {}", c.message()),
        }
        row += 1;
        let v = space(&f);
        if sizes.last() != Some(&v["size_bytes"]) {
            sizes.push(v["size_bytes"]);
        }
    }
    // grows is counted when the writer sees the publish, which can be a
    // pass after Stats shows the size: polled, not read once.
    let last = space_when(&f, "at its maximum, counted", |v| {
        state(v) == "at-max" && v["grows"] >= 2
    });
    let said = f.log_text();
    assert_eq!(sizes.first(), Some(&(8 * MIB)), "{said}");
    assert_eq!(sizes.last(), Some(&(32 * MIB)), "{said}");
    assert!(sizes.windows(2).all(|w| w[0] < w[1]), "{sizes:?}");
    assert!(sizes.contains(&(16 * MIB)), "{sizes:?}: {said}");
    assert_eq!(
        (last["size_bytes"], last["size_max_bytes"]),
        (32 * MIB, 32 * MIB)
    );
    assert_eq!(
        (
            last["grow_target_bytes"],
            last["grow_filled_bytes"],
            last["grow_failures"]
        ),
        (0, 0, 0)
    );
    assert!(last["space_refusals"] >= 1);
    assert!(f.stop(child).success());
    let log = f.log_text();
    for line in [
        "growing from 8388608 to 16777216 bytes: under grow-below",
        "grew to 16777216 bytes in ",
        "growing from 16777216 to 33554432 bytes: under grow-below",
        "grew to 33554432 bytes in ",
        "at max-size 33554432: the store will not grow again",
        "space is low: ",
        " bytes usable of 33554432; the store cannot grow",
        "a request was refused for space (",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
    assert_eq!(
        log.matches("grew to ").count() as u64,
        last["grows"],
        "{log}"
    );
    once_a_minute(&log, "a request was refused for space", since);
    assert!(!log.contains("stopping:"), "{log}");
    assert_eq!(std::fs::metadata(&f.store).unwrap().len(), 32 * MIB);
}

/// An upload the store lacks room for starts a growth of what it lacked
/// and is held until that gives it, so that a client that never sends one
/// again is not refused. So is one that awaits a checkpoint while a
/// snapshot pins the room a delete released: the checkpoint it presses
/// for leaves it short, and the store grows by what it still lacks.
#[test]
fn an_upload_is_held_until_the_growth_it_starts_gives_it_room() {
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!(
            "connections 4\nsnapshot-max-ms {}\nmax-size 64M\ngrow-below 0\nrole app group {g}\n",
            wire::SNAPSHOT_AGE_MAX_MS
        ),
        &["--size", "8M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    let id = upload_held(&f, &mut c, &distinct(6 * MIB, 1));
    // The least growth, 8 MiB, is all of this one: no checkpoint during
    // its fill publishes part of it.
    let grown = space_when(&f, "grown once for the upload", |v| {
        v["size_bytes"] > 8 * MIB && state(v) == "idle" && v["grows"] == 1
    });
    link_row(&mut c, e, 1, &id);
    let log = f.log_text();
    assert!(
        log.contains(&format!(
            "growing from 8388608 to {} bytes: a request lacked ",
            grown["size_bytes"]
        )),
        "{log}"
    );

    // A snapshot pins the 6 MiB a delete releases, until the upload that
    // needs them is stored.
    let mut r = connect(&f, "app", &s, &b);
    r.hello(&digest(GROWS.as_bytes()), "r").unwrap();
    r.begin(wire::SNAPSHOT_AGE_MAX_MS).unwrap();
    let del = c.statement("del").unwrap();
    let args = [Arg::Value(Value::Uint(1))];
    let calls = [CallIn {
        statement: del,
        args: &args,
    }];
    commit(&mut c, e, 21, &calls);
    let before = space(&f);
    let more = distinct(before["free_bytes"] + 2 * MIB, 2);
    let id = upload_held(&f, &mut c, &more);
    r.end().unwrap();
    link_row(&mut c, e, 2, &id);
    // Its growth whole and published: no line or count to come.
    let after = space_when(&f, "the growth published and counted", |v| {
        state(v) == "idle" && v["grow_filled_bytes"] == 0 && v["grows"] >= 2
    });
    assert!(after["size_bytes"] > before["size_bytes"]);
    drop((r, c));
    assert!(f.stop(child).success());
    let log = f.log_text();
    assert!(
        log.contains(&format!(
            "growing from {} to {} bytes: ",
            before["size_bytes"], after["size_bytes"]
        )) && log.contains(" still lacking after a checkpoint"),
        "{log}"
    );
    assert_eq!(log.matches("grew to ").count() as u64, after["grows"]);
}

/// Rows until the store has grown twice, each transaction sent once: one
/// that lacks room is held until the growth gives it, within its deadline
/// (5 s), and none is refused. Nothing starts a growth before one lacks.
#[test]
fn a_transaction_is_held_until_the_growth_it_starts_gives_it_room() {
    let g = gid();
    let f = Fixture::with_args(
        Some(ROOM),
        &format!("connections 4\nmax-size 64M\ngrow-below 0\nrole app group {g}\n"),
        &["--size", "4M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(ROOM.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(ROOM.as_bytes()), "c").unwrap().store_epoch;
    let start = Instant::now();
    let (mut id, mut slow) = (0, 0);
    while space(&f)["grows"] < 2 {
        assert!(start.elapsed() < HANG, "{}", f.log_text());
        let asked = Instant::now();
        match put_rows(&mut c, e, id, 16) {
            Outcome::Committed { .. } => id += 16,
            // A disk that takes longer than the deadline for the growth.
            Outcome::Aborted {
                reason: wire::AbortReason::Space | wire::AbortReason::Deadline,
                ..
            } if asked.elapsed() >= Duration::from_millis(4_900) => slow += 1,
            o => panic!("{o:?} {}: {}", c.message(), f.log_text()),
        }
    }
    let v = space(&f);
    assert!(v["space_refusals"] <= slow, "{v:?}");
    drop(c);
    assert!(f.stop(child).success());
    let log = f.log_text();
    assert!(log.contains("bytes: a request lacked "), "{log}");
}

/// Two clients held for room at once, while a snapshot pins all that a
/// checkpoint could give back and no growth fills yet: neither is
/// refused, but by a disk too slow for its deadline, and neither asks
/// again before something changed. Each time one asks is a group that
/// commits nothing.
#[test]
fn requests_held_beside_each_other_ask_again_only_when_something_changed() {
    const ROWS: u32 = 16;
    let source = format!("{ROOM}command del(id u32) for app {{ delete from t where id = $id; }}\n");
    let g = gid();
    let f = Fixture::with_args(
        Some(&source),
        &format!(
            "connections 4\nsnapshot-max-ms {}\nmax-size 64M\ngrow-below 0\nrole app group {g}\n",
            wire::SNAPSHOT_AGE_MAX_MS
        ),
        &["--size", "16M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(source.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c
        .hello(&digest(source.as_bytes()), "c")
        .unwrap()
        .store_epoch;
    let fill = |c: &mut Client<'_, Sock>, row: u32, bytes: u64| {
        let id = upload_held(&f, c, &distinct(bytes, row));
        let statement = c.statement("putb").unwrap();
        let args = [
            Arg::Value(Value::Uint(row.into())),
            Arg::Value(Value::Bytes(b"")),
            Arg::Value(Value::Blob(&id)),
        ];
        let calls = [CallIn {
            statement,
            args: &args,
        }];
        commit(c, e, 30, &calls);
    };
    // All but 2 MiB in two blobs, one of them deleted under a snapshot,
    // with nothing left that a checkpoint may free.
    fill(&mut c, 1, 6 * MIB);
    let left = space(&f)["free_bytes"];
    fill(&mut c, 2, left - 2 * MIB);
    let mut r = connect(&f, "app", &s, &b);
    r.hello(&digest(source.as_bytes()), "r").unwrap();
    r.begin(wire::SNAPSHOT_AGE_MAX_MS).unwrap();
    for _ in 0..2 {
        let (st, out) = run(&[os("checkpoint"), os("--run"), f.run.as_os_str()]);
        assert!(st.success(), "{out}");
    }
    delete_rows(&mut c, e, std::iter::once(1));

    let before = stat(&f, "groups");
    let client = |k: u32| {
        let b = budget();
        let s = Schema::parse(source.as_bytes(), &b).unwrap();
        let mut c = connect(&f, "app", &s, &b);
        c.hello(&digest(source.as_bytes()), "h").unwrap();
        let (mut refused, mut sent) = (vec![], 0);
        for n in 0..150 {
            sent += 1;
            let asked = Instant::now();
            match put_rows(&mut c, e, 10_000 * k + n * ROWS, ROWS) {
                Outcome::Committed { .. } => {}
                o => refused.push(format!("{o:?} {} {:?}", c.message(), asked.elapsed())),
            }
            if refused.len() == 4 {
                break;
            }
        }
        (refused, sent)
    };
    let (one, two) = std::thread::scope(|sc| {
        let h = sc.spawn(|| client(1));
        (client(2), h.join().unwrap())
    });
    let grows = stat(&f, "grows");
    let groups = stat(&f, "groups") - before;
    let again = groups.saturating_sub(one.1 + two.1);
    println!("{again} asked again, {grows} grows, {one:?} {two:?}");
    assert!(again <= 8 * (grows + 1), "{again}: {one:?} {two:?}");
    assert!(grows > 0, "{}", f.log_text());
    // On a disk so slow that the snapshot ended before the growth, a
    // checkpoint gives room and a deadline may pass.
    let pinned = r.end().is_ok();
    drop((r, c));
    assert!(f.stop(child).success());
    if pinned {
        assert!(one.0.is_empty() && two.0.is_empty(), "{one:?} {two:?}");
        let log = f.log_text();
        assert!(log.contains(" still lacking after a checkpoint"), "{log}");
    }
}

/// Room that no growth gives is not waited for: a request is refused
/// once the filesystem has refused the growth, and at once while the
/// growth waits for it, or when it could not fit at the maximum.
#[test]
fn a_request_is_not_held_for_room_no_growth_gives() {
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\ngrow-below 0\nrole app group {g}\n"),
        &["--size", "8M"],
    );
    let child = f.start_limited(10 * MIB);
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&digest(GROWS.as_bytes()), "c").unwrap();
    for (n, size) in [(1, 40), (2, 6), (3, 6)] {
        let asked = Instant::now();
        assert_eq!(
            upload(&mut c, &distinct(size * MIB, n), UPLOAD_MS).err(),
            Some(Error::Aborted(wire::AbortReason::Space))
        );
        assert!(asked.elapsed() < HELD, "{size} MiB: {}", f.log_text());
        let v = space(&f);
        assert_eq!(v["space_refusals"], u64::from(n), "{v:?}");
        assert_eq!(v["grow_failures"] >= 1, n > 1, "{v:?}");
    }
    drop(c);
    assert!(f.stop(child).success());
}

/// An upload whose free blocks lie in more pieces than it may have is
/// held while the store grows for it, and says so.
#[test]
fn an_upload_with_its_room_in_too_many_pieces_grows_the_store_for_itself() {
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!(
            "connections 4\nuploads-per-connection 16\nmax-size 64M\ngrow-below 0\n\
             role app group {g} uploads 16\n"
        ),
        &["--size", "16M"],
    );
    let child = f.start();
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    // Blobs of one block, until less than 3 MiB are left.
    let mut rows = 0u32;
    let left = |v: Space| v["free_bytes"] + v["pending_bytes"];
    while left(space(&f)) > 3 * MIB {
        put_blobs(&mut c, e, rows..rows + 16, |row| blob_of(8 << 10, row));
        rows += 16;
    }
    // Every second one gone again: runs of one block.
    delete_rows(&mut c, e, (0..rows).step_by(2));
    let (st, out) = run(&[os("checkpoint"), os("--run"), f.run.as_os_str()]);
    assert!(st.success(), "{out}");
    // All that is free but half the holes: 64 pieces hold less.
    let holes = u64::from(rows / 2) * (8 << 10);
    let big = distinct(space(&f)["free_bytes"] - holes / 2, 1);

    let id = upload_held(&f, &mut c, &big);
    let grown = space_when(&f, "grown once for the upload", |v| {
        v["size_bytes"] > 16 * MIB && state(v) == "idle" && v["grows"] == 1
    });
    link_row(&mut c, e, rows, &id);
    drop(c);
    assert!(f.stop(child).success());
    let log = f.log_text();
    assert!(
        log.contains(&format!(
            "growing from 16777216 to {} bytes: an upload found its room in too many pieces",
            grown["size_bytes"]
        )),
        "{log}"
    );
    assert_eq!(log.matches("growing from ").count(), 1, "{log}");
}

/// `max-size 0` keeps the store at its size: `Stats` says `off`, a
/// refused upload grows nothing and `Grow` is refused. A `max-size`
/// under the store's size serves it at its size, said once at start,
/// and `Grow` past it is refused. `grow-step 0` grows only by `Grow`,
/// which `grow --run --wait` sends and waits out, and whose refusals
/// say which rule refused it.
#[test]
fn growth_is_off_fixed_or_left_to_the_admin() {
    let g = gid();
    let roles = format!("connections 4\nrole app group {g}\n");
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("{roles}max-size 0\n"),
        &["--size", "8M"],
    );
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let big = distinct(7 * MIB, 3);
    let child = f.start();
    let v = space(&f);
    assert_eq!((state(&v), v["size_max_bytes"]), ("off", 8 * MIB));
    let mut c = connect(&f, "app", &s, &b);
    c.hello(&digest(GROWS.as_bytes()), "c").unwrap();
    assert_eq!(
        upload_retrying(&mut c, &big).err(),
        Some(Error::Aborted(wire::AbortReason::Space))
    );
    let (st, _, err) = grow_run(&f, &["--to", "16M"]);
    assert_eq!(st.code(), Some(1));
    assert!(err.contains("refused: growth is off: max-size 0"), "{err}");
    std::thread::sleep(Duration::from_millis(300));
    let v = space(&f);
    assert_eq!(
        (state(&v), v["size_bytes"], v["grows"]),
        ("off", 8 * MIB, 0)
    );
    drop(c);
    assert!(f.stop(child).success());
    assert!(!f.log_text().contains("growing"), "{}", f.log_text());

    std::fs::write(&f.config, format!("{roles}max-size 4M\n")).unwrap();
    let child = f.start();
    let v = space(&f);
    assert_eq!((state(&v), v["size_max_bytes"]), ("at-max", 8 * MIB));
    let (st, _, err) = grow_run(&f, &["--to", "16M"]);
    assert_eq!(st.code(), Some(1));
    assert!(
        err.contains("refused: past the maximum, 8388608 bytes"),
        "{err}"
    );
    assert!(f.stop(child).success());
    let log = f.log_text();
    assert!(
        log.contains("max-size 4194304 is under the store's 8388608: the store will not grow"),
        "{log}"
    );
    assert!(!log.contains("at max-size"), "{log}");

    std::fs::write(&f.config, format!("{roles}max-size 16M\ngrow-step 0\n")).unwrap();
    let child = f.start();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    assert_eq!(
        upload_retrying(&mut c, &big).err(),
        Some(Error::Aborted(wire::AbortReason::Space))
    );
    std::thread::sleep(Duration::from_millis(300));
    let v = space(&f);
    assert_eq!((state(&v), v["size_bytes"]), ("idle", 8 * MIB));
    for (to, why) in [
        ("16777217", "refused: a size in whole 8 KiB blocks"),
        (
            "8396800",
            "refused: less than the least growth: at least 16777216 bytes",
        ),
        ("24M", "refused: past the maximum, 16777216 bytes"),
    ] {
        let (st, _, err) = grow_run(&f, &["--to", to]);
        assert_eq!(st.code(), Some(1), "{to}");
        assert!(err.contains(why), "{to}: {err}");
    }
    let (st, out, err) = grow_run(&f, &["--to", "16M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    assert_eq!(
        out,
        "growing from 8388608 to 16777216 bytes, at most 16777216\ngrew to 16777216 bytes\n"
    );
    let v = space_when(&f, "at its maximum, counted", |v| {
        state(v) == "at-max" && v["grows"] >= 1
    });
    assert_eq!((v["size_bytes"], v["grows"]), (16 * MIB, 1));
    let id = upload_retrying(&mut c, &big).unwrap();
    link_row(&mut c, e, 1, &id);
    drop(c);
    assert!(f.stop(child).success());
    let log = f.log_text();
    for line in [
        "growing from 8388608 to 16777216 bytes: the admin's request",
        "grew to 16777216 bytes in ",
        "at max-size 16777216: the store will not grow again",
    ] {
        assert!(log.contains(line), "{line}: {log}");
    }
}

/// A fill the filesystem refuses (here a file-size limit past which a
/// write fails `EFBIG`) leaves the store serving at its size and the
/// growth waiting, said once; `grow --wait` says so. A stop then says
/// what growth it leaves, and the next start finds the refused slice's
/// bytes past the store's size, says so, and waits before growing
/// again; `Grow` ends that wait, and with room the store grows.
#[test]
fn a_refused_fill_waits_and_a_restart_waits_for_its_tail() {
    let since = Instant::now();
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\nrole app group {g}\n"),
        &["--size", "16M"],
    );
    let child = f.start_limited(20 * MIB);
    let (st, out, err) = grow_run(&f, &["--to", "32M", "--wait"]);
    assert_eq!(st.code(), Some(1), "{out}{err}");
    assert_eq!(
        out,
        "growing from 16777216 to 33554432 bytes, at most 33554432\n"
    );
    assert!(
        err.contains(
            "the growth waits: no space on the filesystem, at 16777216 bytes of the \
             33554432 asked for"
        ),
        "{err}"
    );
    // Waiting, or trying again between its waits, 1 s doubling.
    let v = space(&f);
    assert!(matches!(state(&v), "waiting" | "filling"), "{v:?}");
    assert_eq!(
        (v["size_bytes"], v["grow_target_bytes"]),
        (16 * MIB, 32 * MIB)
    );
    // The slices before the refused one, short of what publishes.
    assert!(v["grow_filled_bytes"] <= 4 * MIB, "{v:?}");
    assert!(v["grow_failures"] >= 1, "{v:?}");
    // It serves at its size meanwhile.
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    let id = upload_retrying(&mut c, &distinct(MIB, 4)).unwrap();
    link_row(&mut c, e, 1, &id);
    drop(c);
    assert!(f.stop(child).success());
    let log = f.log_text();
    let at = logged(&log, "growth stopped at ");
    assert!((16 * MIB..=20 * MIB).contains(&at), "{log}");
    assert!(
        log.contains(&format!(
            "growth stopped at {at} of 33554432 bytes: no space on the filesystem; again in 1 s"
        )),
        "{log}"
    );
    once_a_minute(&log, "growth stopped at ", since);
    let left = logged(&log, "stopping: growth to 33554432 left at ");
    assert!((at..=20 * MIB).contains(&left), "{log}");
    assert_eq!(std::fs::metadata(&f.store).unwrap().len(), 20 * MIB);

    let child = f.start();
    let v = space(&f);
    assert_eq!(
        (state(&v), v["size_bytes"], v["grow_target_bytes"]),
        ("waiting", 16 * MIB, 0)
    );
    assert!(
        f.log_text().contains(
            "4194304 bytes past the store's size, 16777216: a growth did not finish; \
             growth waits 60 s"
        ),
        "{}",
        f.log_text()
    );
    let (st, out, err) = grow_run(&f, &["--to", "32M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    assert!(out.ends_with("grew to 33554432 bytes\n"), "{out}");
    // At 24 MiB too, if a checkpoint fell during the fill; counted when
    // the writer sees it, perhaps a pass after the size.
    space_when(&f, "counted", |v| v["grows"] >= 1);
    assert!(f.stop(child).success());
    assert_eq!(std::fs::metadata(&f.store).unwrap().len(), 32 * MIB);
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert!(st.success(), "{out}");
}

/// With no `max-size` line a served store may grow to 64 GiB, by the
/// default step, and says nothing of its maximum at start.
#[test]
fn a_store_served_without_max_size_may_grow_to_64_gib() {
    let g = gid();
    let f = Fixture::with_args(Some(GROWS), "", &["--size", "8M"]);
    std::fs::write(&f.config, format!("connections 4\nrole app group {g}\n")).unwrap();
    let child = f.start();
    let v = space(&f);
    assert_eq!(
        (state(&v), v["size_bytes"], v["size_max_bytes"]),
        ("idle", 8 * MIB, 68_719_476_736)
    );
    assert!(f.stop(child).success());
    assert!(!f.log_text().contains("max-size"), "{}", f.log_text());
}

/// A server's `max-size` may be the ceiling, 1 TiB, and no more. Its
/// store is served for it: `Stats` names it, the least growth is that of
/// its floor, 2,069 blocks in whole slices, 24 MiB, and `Grow` past it
/// is refused. A small store under that floor grows by itself at once.
/// A `max-size` past the ceiling refuses to start, exit 2.
#[test]
fn a_store_served_for_the_ceiling_grows_by_its_floor() {
    let g = gid();
    let tib = 1u64 << 40;
    let roles = format!("connections 4\nrole app group {g}\n");
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("{roles}max-size 1T\ngrow-step 0\n"),
        &["--size", "8M"],
    );
    let child = f.start();
    let v = space(&f);
    assert_eq!(
        (state(&v), v["size_bytes"], v["size_max_bytes"]),
        ("idle", 8 * MIB, tib)
    );
    for (to, why) in [
        (
            "1099511635968",
            "refused: past the maximum, 1099511627776 bytes",
        ),
        ("2T", "refused: past the maximum, 1099511627776 bytes"),
        (
            "16M",
            "refused: less than the least growth: at least 33554432 bytes",
        ),
    ] {
        let (st, _, err) = grow_run(&f, &["--to", to]);
        assert_eq!(st.code(), Some(1), "{to}");
        assert!(err.contains(why), "{to}: {err}");
    }
    let (st, out, err) = grow_run(&f, &["--to", "32M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    let v = space_when(&f, "grown", |v| v["grows"] >= 1);
    assert_eq!((v["size_bytes"], v["size_max_bytes"]), (32 * MIB, tib));
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    let id = upload_retrying(&mut c, &distinct(MIB, 1)).unwrap();
    link_row(&mut c, e, 1, &id);
    drop(c);
    assert!(f.stop(child).success());

    // With growth by itself, an 8 MiB store, under the 16 MiB floor of a
    // 1 TiB maximum, grows at once by the least growth at least.
    let small = Fixture::with_args(
        Some(GROWS),
        &format!("{roles}max-size 1T\n"),
        &["--size", "8M"],
    );
    let child = small.start();
    let v = space_when(&small, "grown by itself", |v| v["grows"] >= 1);
    assert!(v["size_bytes"] >= 32 * MIB, "{v:?}");
    assert!(small.stop(child).success());
    assert!(
        small.log_text().contains("growing from 8388608 to "),
        "{}",
        small.log_text()
    );

    std::fs::write(&f.config, format!("{roles}max-size 1025G\n")).unwrap();
    let o = Command::new(bin())
        .args(["serve", "--store"])
        .arg(&f.store)
        .arg("--run")
        .arg(&f.run)
        .arg("--config")
        .arg(&f.config)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(
        err.contains("max-size: 0, or 4M to 1T, in whole 8K blocks"),
        "{err}"
    );
}

/// Fill a store's rows with half-MiB blobs until its growth has started.
fn fill_until_growing(f: &Fixture) {
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    for row in 0..64 {
        if state(&space(f)) != "idle" {
            return;
        }
        let id = upload_retrying(&mut c, &distinct(MIB / 2, row)).unwrap();
        link_row(&mut c, e, row, &id);
    }
    panic!("never growing: {}", f.log_text());
}

/// `Grow` to what is filled ends the growth under way, the filesystem
/// refusing its fill: the answer says it ended, the log says where, and
/// `Stats` has no target. The trigger still holds, so automatic growth
/// starts again, and its first refused fill is said again. A `Grow` to
/// no more than the size with nothing under way says the size.
#[test]
fn grow_ends_a_growth_and_automatic_growth_starts_again() {
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\nrole app group {g}\n"),
        &["--size", "16M"],
    );
    let child = f.start_limited(20 * MIB);
    fill_until_growing(&f);
    let v = space_when(&f, "refused a fill", |v| v["grow_failures"] >= 1);
    assert_eq!(v["size_bytes"], 16 * MIB);
    let (st, out, err) = grow_run(&f, &["--to", "16M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    assert!(
        out.starts_with(
            "the growth under way ended at what it filled, 16777216 bytes or more; the store \
             is 16777216 bytes"
        ),
        "{out}"
    );
    let log = f.log_text();
    let at = logged(&log, "growth ended at ");
    assert!((16 * MIB..=20 * MIB).contains(&at), "{log}");
    assert!(
        log.contains(&format!(
            "growth ended at {at} bytes by the admin's request"
        )),
        "{log}"
    );
    // Automatic growth starts again, and is refused again.
    let again = "growing from 16777216 to 33554432 bytes: under grow-below";
    let end = Instant::now() + HANG;
    while f.log_text().matches("growth stopped at ").count() < 2 {
        assert!(Instant::now() < end, "{}", f.log_text());
        std::thread::sleep(Duration::from_millis(50));
    }
    let log = f.log_text();
    assert_eq!(log.matches(again).count(), 2, "{log}");
    assert!(space(&f)["grow_failures"] >= 2);
    assert!(f.stop(child).success());

    // Nothing under way: the size, and no wait.
    std::fs::write(
        &f.config,
        format!("connections 4\nmax-size 32M\ngrow-step 0\nrole app group {g}\n"),
    )
    .unwrap();
    let child = f.start();
    let (st, out, err) = grow_run(&f, &["--to", "8M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    assert_eq!(out, "already 16777216 bytes, at most 33554432\n");
    assert!(f.stop(child).success());
}

/// A growth `Grow` asks for completes beside clients committing without
/// pause, and their commits go on while it fills. They stop once it has
/// ended, however long the host takes, or after `HANG`, so a growth
/// that waited for them to stop would fail; nothing here shows the
/// writer stepping it within a busy pass.
#[test]
fn a_growth_completes_beside_commits() {
    let f = Fixture::with_args(
        Some(V1),
        &config("grow-step 0\nmax-size 64M\n"),
        &["--size", "8M"],
    );
    let child = f.start();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let late = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let until = Instant::now() + HANG;
    let writers: Vec<_> = (0..2u32)
        .map(|w| {
            let path = f.socket("app");
            let (stop, late, done) = (stop.clone(), late.clone(), done.clone());
            std::thread::spawn(move || {
                let b = budget();
                let s = Schema::parse(V1.as_bytes(), &b).unwrap();
                let stream = UnixStream::connect(path).unwrap();
                let mut c = Client::new(Sock(stream), &s, &b).unwrap();
                let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
                let mut id = w * 1_000_000;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    if Instant::now() > until {
                        late.store(true, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    match put(&mut c, e, id, 1) {
                        Ok(_) => {
                            done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            id += 1;
                        }
                        // Full until it has grown.
                        Err(e) if e.contains("Space") || e.contains("Busy") => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => panic!("{e}"),
                    }
                }
            })
        })
        .collect();
    let count = || done.load(std::sync::atomic::Ordering::Relaxed);
    while count() < 50 {
        assert!(Instant::now() < until, "no commits: {}", f.log_text());
        std::thread::sleep(Duration::from_millis(10));
    }
    let before = count();
    let (st, out, err) = grow_run(&f, &["--to", "32M", "--wait"]);
    let during = count() - before;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for w in writers {
        w.join().unwrap();
    }
    assert!(st.success(), "{out}{err}");
    assert!(
        out.starts_with("growing from 8388608 to 33554432 bytes, at most 67108864\n")
            && out.ends_with("grew to 33554432 bytes\n"),
        "{out}"
    );
    assert!(during > 0, "no commits while it grew");
    assert!(
        !late.load(std::sync::atomic::Ordering::Relaxed),
        "grew only once commits stopped: {}",
        f.log_text()
    );
    assert_eq!(space(&f)["size_bytes"], 32 * MIB);
    assert!(f.stop(child).success());
    let (st, out) = run(&[os("verify"), os("--store"), f.store.as_os_str()]);
    assert!(st.success(), "{out}");
}

/// An activation while a growth's fill is refused leaves the growth as
/// it was, the engine's, and what was said of it, the server's: its
/// target and failures go on, and neither "growing from" nor "growth
/// stopped" is said again.
#[test]
fn an_activation_mid_fill_keeps_the_growth_and_what_was_said() {
    let since = Instant::now();
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\nrole app group {g}\n"),
        &["--size", "16M"],
    );
    let child = f.start_limited(20 * MIB);
    let (st, out, err) = grow_run(&f, &["--to", "32M"]);
    assert!(st.success(), "{out}{err}");
    let before = space_when(&f, "refused a fill", |v| v["grow_failures"] >= 1);
    let v2 = GROWS.replace("version 1", "version 2")
        + "query one(id u32) for app { select id from t where id = $id }\n";
    let mut a = f.admin();
    let fields = prepare(&mut a, v2.as_bytes(), 4096).unwrap();
    assert_eq!(fields[0], 0, "nothing to build");
    activate(&mut a, adm::ACTIVATE).unwrap();
    let after = space_when(&f, "refused again", |v| {
        v["grow_failures"] > before["grow_failures"]
    });
    assert_eq!(
        (after["size_bytes"], after["grow_target_bytes"]),
        (16 * MIB, 32 * MIB)
    );
    assert!(matches!(state(&after), "waiting" | "filling"), "{after:?}");
    assert!(f.stop(child).success());
    let log = f.log_text();
    assert_eq!(log.matches("growing from ").count(), 1, "{log}");
    once_a_minute(&log, "growth stopped at ", since);
    let left = logged(&log, "stopping: growth to 33554432 left at ");
    assert!((16 * MIB..=20 * MIB).contains(&left), "{log}");
}

/// A stop while a fill is refused short of its target, its remainder
/// under the least growth, ends the growth first: the last checkpoint
/// publishes all it filled, and only the refused slice's bytes are a
/// tail at the next start.
#[test]
fn a_stop_publishes_what_a_refused_fill_filled() {
    let g = gid();
    let f = Fixture::with_args(
        Some(GROWS),
        &format!("connections 4\nmax-size 32M\nrole app group {g}\n"),
        &["--size", "16M"],
    );
    // No whole slice ends at the limit, half the least one past 26 MiB.
    let limit = 26 * MIB + (64 << 10);
    let child = f.start_limited(limit);
    let (st, out, err) = grow_run(&f, &["--to", "28M"]);
    assert!(st.success(), "{out}{err}");
    // Each try fills some slices more, until the least growth is filled.
    let v = space_when(&f, "refused past the least growth", |v| {
        v["grow_failures"] >= 1 && v["grow_filled_bytes"] >= 8 * MIB
    });
    assert_eq!(v["size_bytes"], 16 * MIB, "{}", f.log_text());
    assert!(f.stop(child).success());
    let log = f.log_text();
    let left = logged(&log, "stopping: growth to 29360128 left at ");
    assert!((24 * MIB..limit).contains(&left), "{log}");
    let child = f.start();
    let v = space(&f);
    assert_eq!(v["size_bytes"], left, "{}", f.log_text());
    let tail = std::fs::metadata(&f.store).unwrap().len() - left;
    assert!(
        tail > 0
            && f.log_text()
                .contains(&format!("{tail} bytes past the store's size, {left}")),
        "{tail} {}",
        f.log_text()
    );
    assert!(f.stop(child).success());
}

// `recover` grows the new store as the replay needs room (DESIGN.md
// §17).

/// `recover` with `args` besides: its status, output and error.
fn recover_full(
    backup: &Path,
    archive: &Path,
    store: &Path,
    args: &[&str],
) -> (ExitStatus, String, String) {
    let mut all = vec![
        os("recover"),
        os("--backup"),
        backup.as_os_str(),
        os("--archive"),
        archive.as_os_str(),
        os("--store"),
        store.as_os_str(),
    ];
    all.extend(args.iter().map(|a| os(a)));
    let o = cli(&all);
    (
        o.status,
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// The growths a recovery's report says: from, to, and the maximum of
/// the pass that grows, in bytes.
fn recovery_growths(said: &str) -> Vec<(u64, u64, u64)> {
    said.lines()
        .filter_map(|l| l.strip_prefix("an entry past the store's room: growing it from "))
        .map(|r| {
            let (from, r) = r.split_once(" to ").unwrap();
            let (to, max) = r.split_once(" bytes, at most ").unwrap();
            (
                from.parse().unwrap(),
                to.parse().unwrap(),
                max.parse().unwrap(),
            )
        })
        .collect()
}

/// A blob of `len` bytes that no other `row` makes.
fn blob_of(len: u64, row: u32) -> Vec<u8> {
    let mut d = distinct(len, row);
    d[..4].copy_from_slice(&row.to_le_bytes());
    d
}

/// Upload `data` and link it as `row`, sent again while the store,
/// growing, refuses it for space.
fn put_growing(f: &Fixture, c: &mut Client<'_, Sock>, e: [u8; 16], row: u32, data: &[u8]) {
    let end = Instant::now() + HANG;
    loop {
        match upload_retrying(c, data) {
            Ok(id) => return link_row(c, e, row, &id),
            Err(Error::Aborted(wire::AbortReason::Space)) => {
                assert!(Instant::now() < end, "never room: {}", f.log_text());
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("{e:?}: {}", c.message()),
        }
    }
}

/// `f`'s configuration `cfg`, its archive under `parent`.
fn archived(f: &Fixture, cfg: &str, parent: &Path) {
    std::fs::write(&f.config, format!("{cfg}archive {}\n", parent.display())).unwrap();
}

/// A backup taken before its primary grew recovers through the archive
/// with no `--size`: an entry the new store has no room for, after a
/// checkpoint, ends the pass, and the next grows the store, said in a
/// line, to at most twice its size then and by the least growth at
/// least, as often as the replay needs, to the primary's state. The
/// backup alone grows nothing. A `--max-size` the replay needs more than
/// refuses, naming it, after the growths it allows, and makes nothing;
/// one off a block, past the ceiling or under `--size` is a usage error.
#[test]
fn a_backup_from_before_a_growth_recovers_by_growing() {
    let parent = archive_parent();
    let g = gid();
    let cfg = format!("connections 4\nmax-size 64M\nrole app group {g}\n");
    let f = Fixture::with_args(Some(GROWS), &cfg, &["--size", "8M"]);
    let archive = enable(&f, parent.path());
    archived(&f, &cfg, parent.path());
    let child = f.start();
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    put_growing(&f, &mut c, e, 0, &blob_of(MIB / 2, 0));
    let base = f.store.with_file_name("base");
    let base_commit = backup(&f, &base);
    // 15 MiB past the backup: past its 8 MiB, and past 16 MiB with the
    // log and the reserve.
    for row in 1..=30 {
        put_growing(&f, &mut c, e, row, &blob_of(MIB / 2, row));
    }
    drop(c);
    assert!(space(&f)["size_bytes"] > 16 * MIB);
    until("the archive copies the last commit", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(f.stop(child).success());
    let want = digests(&verify_offline(&f.store));

    let store = f.import.join("pitr");
    let (st, said, err) = recover_full(&base, &archive, &store, &[]);
    assert!(st.success(), "{said}{err}");
    assert_eq!(digests(&verify_offline(&store)), want, "{said}");
    let grew = recovery_growths(&said);
    // The first refused entry links a half-MiB blob, 64 blocks: the
    // store grows by them and the least growth, 8 MiB, past twice its
    // size, and its maximum with it.
    let first = 8 * MIB + (64 + 1024) * 8192;
    assert_eq!(grew.first(), Some(&(8 * MIB, first, first)), "{said}");
    assert!(grew.windows(2).all(|w| w[0].1 == w[1].0), "{grew:?}");
    // By the least growth at least, to the maximum at most, which is
    // twice the size or the target.
    assert!(
        grew.iter()
            .all(|&(a, b, m)| b >= a + 8 * MIB && b <= m && m <= (2 * a).max(b)),
        "{grew:?}"
    );
    assert_eq!(
        std::fs::metadata(&store).unwrap().len(),
        grew.last().unwrap().1
    );
    std::fs::remove_file(&store).unwrap();

    // The backup alone needs no room.
    let (st, said, err) = recover_full(
        &base,
        &archive,
        &store,
        &["--to-commit", &base_commit.to_string()],
    );
    assert!(st.success(), "{said}{err}");
    assert!(recovery_growths(&said).is_empty(), "{said}");
    std::fs::remove_file(&store).unwrap();

    // A maximum the replay needs more than: refused after the growths
    // it allows, nothing made. One at or under the backup's size, 0
    // among them, grows nothing, as a server's max-size does.
    for (max, named_max, at, grows) in [
        ("0", 0, 8 * MIB, 0),
        ("4M", 4 * MIB, 8 * MIB, 0),
        ("8M", 8 * MIB, 8 * MIB, 0),
        ("16M", 16 * MIB, 16 * MIB, 1),
    ] {
        let (st, said, err) = recover_full(&base, &archive, &store, &["--max-size", max]);
        assert_eq!(st.code(), Some(1), "{max}: {said}{err}");
        assert!(
            err.contains(&format!(
                "the replay needs more room than --max-size {named_max} allows, the store at \
                 {at} bytes: nothing is made; recover with a larger --max-size"
            )),
            "{max}: {err}"
        );
        assert_eq!(recovery_growths(&said).len(), grows, "{max}: {said}");
        assert!(named(&f.import, "").is_empty(), "{max}: {err}");
    }
    for (args, why) in [
        (
            &["--max-size", "8396801"][..],
            "--max-size 8396801: in whole 8 KiB blocks, at most 1099511627776 bytes",
        ),
        (
            &["--max-size", "1099511635968"][..],
            "--max-size 1099511635968: in whole 8 KiB blocks, at most 1099511627776 bytes",
        ),
        (
            &["--size", "16M", "--max-size", "8M"][..],
            "--size 16777216 is past --max-size 8388608",
        ),
    ] {
        let (st, said, err) = recover_full(&base, &archive, &store, args);
        assert_eq!(st.code(), Some(2), "{args:?}: {said}{err}");
        assert!(err.contains(why), "{args:?}: {err}");
        assert!(named(&f.import, "").is_empty(), "{args:?}: {err}");
    }
}

/// A store whose free blocks are scattered in many runs refuses a blob
/// that no 64 of them hold with `Space`, which no
/// checkpoint mends. Recovery from a backup of such a store, of a blob
/// its primary stored after growing, grows the new store for it.
#[test]
fn a_recovery_grows_a_store_too_fragmented_for_a_blob() {
    let parent = archive_parent();
    let g = gid();
    // Growth only by `Grow`, so the holes stay the primary's free space.
    let cfg = format!(
        "connections 4\nuploads-per-connection 16\nmax-size 64M\ngrow-step 0\n\
         role app group {g} uploads 16\n"
    );
    let f = Fixture::with_args(Some(GROWS), &cfg, &["--size", "16M"]);
    let archive = enable(&f, parent.path());
    archived(&f, &cfg, parent.path());
    let child = f.start();
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    // One-block blobs fill the top of the store from the top down; the
    // odd ones deleted leave as many one-block holes among the even.
    const HOLES: u32 = 400;
    put_blobs(&mut c, e, 0..2 * HOLES, |row| blob_of(8192, row));
    delete_rows(&mut c, e, (1..2 * HOLES).step_by(2));
    for _ in 0..2 {
        let (st, out) = run(&[os("checkpoint"), os("--run"), f.run.as_os_str()]);
        assert!(st.success(), "{out}");
    }
    let v = space_when(&f, "the deletes reclaimed", |v| v["pending_bytes"] == 0);
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    // A blob past the free blocks below the holes by more than the 63
    // holes above them, within all the free blocks less a checkpoint's
    // need: the backup's store has the blocks, in too many runs.
    let low = v["free_bytes"] / 8192 - u64::from(HOLES);
    let big = blob_of((low + 96) * 8192, 9999);
    // The blocks exist but cannot fit in one manifest. Repeated
    // refusals must return every extent and release the upload slot.
    let sha = digest(&big);
    for refused in 1..=2 {
        assert_eq!(
            c.blob_begin(big.len() as u64, &sha, UPLOAD_MS).err(),
            Some(Error::Aborted(wire::AbortReason::Space))
        );
        let after = space(&f);
        assert_eq!(after["free_bytes"], v["free_bytes"]);
        assert_eq!(after["space_refusals"], v["space_refusals"] + refused);
    }
    let (st, out, err) = grow_run(&f, &["--to", "32M", "--wait"]);
    assert!(st.success(), "{out}{err}");
    put_growing(&f, &mut c, e, 9999, &big);
    drop(c);
    until("the archive copies the last commit", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(f.stop(child).success());
    let want = digests(&verify_offline(&f.store));

    let store = f.import.join("pitr");
    let (st, said, err) = recover_full(&base, &archive, &store, &[]);
    assert!(st.success(), "{said}{err}");
    // One growth, by the blob and the least growth: its blocks in one
    // new run.
    let grew = recovery_growths(&said);
    assert_eq!(grew.len(), 1, "{said}");
    let (from, to, _) = grew[0];
    assert_eq!(from, 16 * MIB, "{said}");
    assert!(to >= from + big.len() as u64 + 8 * MIB, "{said}");
    assert_eq!(digests(&verify_offline(&store)), want, "{said}");
}

/// `recover` with `args` besides, under a file-size limit of `limit`
/// bytes with `SIGXFSZ` ignored, as `Fixture::start_limited` runs a
/// server: its status and error.
fn recover_limited(limit: u64, args: &[&std::ffi::OsStr]) -> (ExitStatus, String) {
    let o = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -f {} && trap '' XFSZ && exec \"$0\" \"$@\"",
            limit / fsize_unit()
        ))
        .arg(bin())
        .arg("recover")
        .args(args)
        .output()
        .unwrap();
    (o.status, String::from_utf8_lossy(&o.stderr).into_owned())
}

/// One blob three times the backup's store recovers in one growth, by
/// what the blob needs, not by eighths. A filesystem that refuses that
/// growth (here a file-size limit) refuses the recovery, and nothing
/// is made.
#[test]
fn a_blob_past_the_stores_size_recovers_in_one_growth() {
    let parent = archive_parent();
    let g = gid();
    let cfg = format!("connections 4\nmax-size 64M\nrole app group {g}\n");
    let f = Fixture::with_args(Some(GROWS), &cfg, &["--size", "8M"]);
    let archive = enable(&f, parent.path());
    archived(&f, &cfg, parent.path());
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    put_growing(&f, &mut c, e, 1, &blob_of(24 * MIB, 1));
    drop(c);
    until("the archive copies the last commit", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(f.stop(child).success());
    let want = digests(&verify_offline(&f.store));

    let store = f.import.join("pitr");
    let (st, err) = recover_limited(
        24 * MIB,
        &[
            os("--backup"),
            base.as_os_str(),
            os("--archive"),
            archive.as_os_str(),
            os("--store"),
            store.as_os_str(),
        ],
    );
    assert_eq!(st.code(), Some(1), "{err}");
    assert!(
        err.contains(
            "the filesystem refused space to grow the store for the replay: nothing is made"
        ),
        "{err}"
    );
    assert!(named(&f.import, "").is_empty(), "{err}");

    let (st, said, err) = recover_full(&base, &archive, &store, &[]);
    assert!(st.success(), "{said}{err}");
    // 3,072 blocks and the least growth, 1,024: 40 MiB, the maximum.
    assert_eq!(
        recovery_growths(&said),
        [(8 * MIB, 40 * MIB, 40 * MIB)],
        "{said}"
    );
    assert_eq!(digests(&verify_offline(&store)), want, "{said}");
}

/// A primary fixed at its size (`max-size 0`), filled to `Space` four
/// times with half its rows deleted and checkpointed between, recovers
/// at that size without growing: the recovery's engine is opened for
/// the store's own size, so its checkpoint floor is the primary's.
#[test]
fn a_primary_fixed_at_its_size_recovers_without_growing() {
    let parent = archive_parent();
    let g = gid();
    let cfg = format!("connections 4\nmax-size 0\nrole app group {g}\n");
    let f = Fixture::with_args(Some(GROWS), &cfg, &["--size", "8M"]);
    let archive = enable(&f, parent.path());
    archived(&f, &cfg, parent.path());
    let child = f.start();
    let base = f.store.with_file_name("base");
    backup(&f, &base);
    let b = budget();
    let s = Schema::parse(GROWS.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let e = c.hello(&digest(GROWS.as_bytes()), "c").unwrap().store_epoch;
    let mut row = 0;
    for _ in 0..4 {
        let mut rows = vec![];
        loop {
            match upload_retrying(&mut c, &blob_of(MIB / 2, row)) {
                Ok(id) => link_row(&mut c, e, row, &id),
                Err(Error::Aborted(wire::AbortReason::Space)) => break,
                Err(e) => panic!("{e:?}: {}", c.message()),
            }
            rows.push(row);
            row += 1;
        }
        assert!(!rows.is_empty(), "{row}");
        delete_rows(&mut c, e, rows.iter().copied().step_by(2));
        for _ in 0..2 {
            let (st, out) = run(&[os("checkpoint"), os("--run"), f.run.as_os_str()]);
            assert!(st.success(), "{out}");
        }
    }
    drop(c);
    until("the archive copies the last commit", || {
        stat(&f, "archive_behind_bytes") == 0
    });
    assert!(f.stop(child).success());
    let want = digests(&verify_offline(&f.store));

    let store = f.import.join("pitr");
    let (st, said, err) = recover_full(&base, &archive, &store, &[]);
    assert!(st.success(), "{said}{err}");
    assert!(recovery_growths(&said).is_empty(), "{said}");
    assert_eq!(std::fs::metadata(&store).unwrap().len(), 8 * MIB);
    assert_eq!(digests(&verify_offline(&store)), want, "{said}");
}

#[test]
fn external_objects_follow_the_export_and_publish_only_after_verification() {
    use std::os::unix::fs::PermissionsExt;
    use td_primitives::sha::{Digest, Sha256};
    let schema = "store objects version 1;
role app;
role ro;
table external_objects { digest bytes(32), size u64, primary key (digest), }
command register(d bytes(32), n u64) for app {
    insert external_objects (digest, size) values ($d, $n);
}
";
    let f = Fixture::new(Some(schema), &config(""));
    let child = f.start();
    let root = import_dir();
    let source = root.join("source");
    std::fs::create_dir(&source).unwrap();
    let file = root.join("store.export");
    let b = budget();
    let s = Schema::parse(schema.as_bytes(), &b).unwrap();
    let mut c = connect(&f, "app", &s, &b);
    let epoch = c
        .hello(&digest(schema.as_bytes()), "test")
        .unwrap()
        .store_epoch;
    let stmt = c.statement("register").unwrap();
    let mut register = |n, data: &[u8]| {
        let id = Sha256::digest(data);
        let path = source.join(format!("{}", td_db_server::audit::Hex(&id)));
        std::fs::write(&path, data).unwrap();
        let args = [
            Arg::Value(Value::Bytes(&id)),
            Arg::Value(Value::Uint(data.len() as u64)),
        ];
        let calls = [CallIn {
            statement: stmt,
            args: &args,
        }];
        commit(&mut c, epoch, n, &calls);
        path
    };
    let blob = vec![23; 131073];
    let first = register(1, &blob);
    let empty = register(2, b"");
    export_online(&f, &file);
    let later = register(3, b"later");
    drop(c);
    assert!(f.stop(child).success());
    let out = root.join("saved");
    let copy = || {
        run(&[
            os("copy-objects"),
            os("--in"),
            file.as_os_str(),
            os("--dir"),
            source.as_os_str(),
            os("--out"),
            out.as_os_str(),
        ])
    };
    let verify = || {
        run(&[
            os("verify-objects"),
            os("--in"),
            file.as_os_str(),
            os("--dir"),
            out.as_os_str(),
        ])
        .0
        .success()
    };
    let (st, said) = copy();
    assert!(st.success(), "{said}");
    assert!(!copy().0.success());
    assert!(verify());
    let saved = out.join(first.file_name().unwrap());
    assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        saved.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(std::fs::read(&saved).unwrap(), blob);
    assert!(out.join(empty.file_name().unwrap()).exists());
    assert!(!out.join(later.file_name().unwrap()).exists());
    std::fs::write(&saved, vec![1; blob.len()]).unwrap();
    assert!(!verify());
    std::fs::remove_dir_all(&out).unwrap();
    std::os::unix::fs::symlink(&source, &out).unwrap();
    assert!(!copy().0.success());
    assert!(out.is_symlink());
    std::fs::remove_file(&out).unwrap();
    for bad in [
        vec![1; blob.len()],
        vec![23; blob.len() - 1],
        vec![23; blob.len() + 1],
    ] {
        std::fs::write(&first, bad).unwrap();
        assert!(!copy().0.success());
        assert!(!out.exists());
    }
    std::fs::remove_file(&first).unwrap();
    assert!(!copy().0.success());
    std::os::unix::fs::symlink(&later, &first).unwrap();
    assert!(!copy().0.success());
    assert!(!out.exists());
    assert!(!root.read_dir().unwrap().any(|e| e
        .unwrap()
        .file_name()
        .as_encoded_bytes()
        .starts_with(b".objects-")));
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&later, &file).unwrap();
    assert!(!copy().0.success());
}
