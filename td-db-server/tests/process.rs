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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db_client::client::{
    Client, Continuation, Error, Outcome, Refusal, Resolved, Transport, TransportError,
};
use td_db_client::schema::Schema;
use td_db_client::wire::{self, Admin, Arg, CallIn, Kind, Resolve, TxnHead, BUF, HEAD};
use td_db_server::catalog::digest;
use td_db_server::server::admin::{self as adm, Reply};
use td_db_types::Value;
use td_fs::TempDir;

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
        + "query byv(v u32) for app { select id from t where v = $v limit 64 scan 64 }\n"
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_td-db-server")
}

fn gid() -> u32 {
    std::fs::metadata("/proc/self").unwrap().gid()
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
fn trusted_root() -> Option<PathBuf> {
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

fn short_root() -> PathBuf {
    trusted_root().unwrap_or_else(|| {
        panic!(
            "no directory for sockets that td-fs trusts: XDG_RUNTIME_DIR, HOME, the \
             temporary directory and the worktree's .td-build-cache all fail its checks"
        )
    })
}

/// A store and its run directory in a fresh directory under the
/// target's, on the worktree's filesystem; its run directory under a
/// short private parent (`short_root`).
struct Fixture {
    _dir: TempDir,
    _run_dir: TempDir,
    store: PathBuf,
    run: PathBuf,
    config: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(schema: Option<&str>, config: &str) -> Self {
        let dir = TempDir::new_in(Path::new(env!("CARGO_TARGET_TMPDIR")), "p").unwrap();
        let run_dir = TempDir::new_in(&short_root(), "tddb").unwrap();
        let root = dir.path().to_path_buf();
        let f = Fixture {
            store: root.join("store"),
            run: run_dir.path().join("run"),
            config: root.join("config"),
            log: root.join("log"),
            _dir: dir,
            _run_dir: run_dir,
        };
        std::fs::create_dir(&f.run).unwrap();
        std::fs::write(&f.config, config).unwrap();
        let mut c = Command::new(bin());
        c.args(["create", "--store"])
            .arg(&f.store)
            .args(["--size", "64M"]);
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
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let child = Command::new(bin())
            .args(["serve", "--store"])
            .arg(&self.store)
            .arg("--run")
            .arg(&self.run)
            .arg("--config")
            .arg(&self.config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let mut child = Server(child);
        let until = Instant::now() + Duration::from_secs(20);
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
        let s = Command::new(bin())
            .arg("stop")
            .arg("--run")
            .arg(&self.run)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(s.success(), "stop: {}", self.log_text());
        wait(&mut child, Duration::from_secs(20))
    }

    fn admin(&self) -> UnixStream {
        let s = UnixStream::connect(self.socket("admin")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s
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

fn wait(child: &mut Child, limit: Duration) -> ExitStatus {
    let until = Instant::now() + limit;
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
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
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

fn put(c: &mut Client<'_, Sock>, epoch: [u8; 16], id: u32, v: u32) -> Result<u64, String> {
    let st = c.statement("put").unwrap();
    let args = [
        Arg::Value(Value::Uint(id.into())),
        Arg::Value(Value::Uint(v.into())),
    ];
    let h = head(c, epoch, op_id(1));
    match c.txn(
        &h,
        &[CallIn {
            statement: st,
            args: &args,
        }],
    ) {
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
    // finds what became of it.
    let id = op_id(7);
    {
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
        assert!(matches!(r, Resolved::Committed { .. }), "{r:?}");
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
    let start = Instant::now();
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
    app.wait(&[(0, since)], 10_000, &mut counters).unwrap();
    assert_eq!(counters[0], since + 1);
    assert!(start.elapsed() < Duration::from_secs(5));
    writer.join().unwrap();

    // A blob: uploaded, linked by a transaction, read in a snapshot.
    let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7) as u8).collect();
    let bid = digest(&data);
    app.blob_begin(data.len() as u64, &bid, 60_000).unwrap();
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
    let h = head(&mut app, epoch, op_id(2));
    let o = app.txn(
        &h,
        &[CallIn {
            statement: pb,
            args: &args,
        }],
    );
    assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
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
    second
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut frame = vec![];
    second.read_to_end(&mut frame).unwrap();
    let (h, body) = wire::split(&frame).unwrap();
    assert_eq!(h.kind, Kind::Busy);
    assert_eq!(frame.len(), HEAD + body.len());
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
    let mut a3 = f.admin();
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
    activate(&mut a, adm::BEGIN).unwrap();
    // Clients write while the index builds, until the schema changes.
    let path = f.socket("app");
    let writer = std::thread::spawn(move || {
        let b = budget();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = UnixStream::connect(path).unwrap();
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
        let mut n = 0;
        for id in 1000.. {
            match put(&mut c, e, id, 3) {
                Ok(_) => n += 1,
                Err(o) => {
                    assert_eq!(o, "Refused(SchemaChanged)");
                    return n;
                }
            }
        }
        n
    });
    std::thread::sleep(Duration::from_millis(100));
    let until = Instant::now() + Duration::from_secs(30);
    let done = loop {
        match activate(&mut a, adm::ACTIVATE) {
            Ok(fields) => break fields,
            Err(m) => assert!(Instant::now() < until, "never activated: {m}"),
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(adm::u64_at(&done, 8), Some(2));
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
fn busy_writer(f: &Fixture, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let path = f.socket("app");
    std::thread::spawn(move || {
        let b = budget();
        let s = Schema::parse(V1.as_bytes(), &b).unwrap();
        let stream = UnixStream::connect(path).unwrap();
        let mut c = Client::new(Sock(stream), &s, &b).unwrap();
        let e = c.hello(&digest(V1.as_bytes()), "w").unwrap().store_epoch;
        let mut id = 10_000;
        while !stop.load(Ordering::Relaxed) {
            put(&mut c, e, id, 1).unwrap();
            id += 1;
        }
    })
}

#[test]
fn concurrent_admin_requests_are_each_answered_and_a_stop_ends_the_server() {
    let f = Fixture::new(Some(V1), &config(""));
    let child = f.start();
    let stop = Arc::new(AtomicBool::new(false));
    let w = busy_writer(&f, stop.clone());
    // Both admin slots queue checkpoints together, many times: each is
    // answered, whichever pop takes them. No barrier: one lost answer
    // must fail its own thread, not hold the other's.
    let admins: Vec<_> = (0..2)
        .map(|_| {
            let mut a = f.admin();
            a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; BUF];
                for _ in 0..300 {
                    let r = adm::call(&mut a, Admin::Checkpoint, &[0], &mut buf, &mut |_| {});
                    assert!(matches!(r, Ok(Reply::Status(_))), "{r:?}");
                }
            })
        })
        .collect();
    let mut lost = false;
    for a in admins {
        lost |= a.join().is_err();
    }
    stop.store(true, Ordering::Relaxed);
    w.join().unwrap();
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

#[test]
fn uploads_are_bounded_by_grant_connection_and_role() {
    let g = gid();
    let f = Fixture::new(
        Some(V1),
        &format!(
            "connections 6\nupload-timeout-ms 300\n\
             role app group {g} uploads 3\nrole ro group {g}\n"
        ),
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
    upload(&mut a, b"one", 60_000).unwrap();
    let two = upload(&mut a, b"two", 60_000).unwrap();
    assert_eq!(
        a.blob_begin(5, &digest(b"three"), 60_000).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    upload(&mut a2, b"four", 60_000).unwrap();
    assert_eq!(
        a2.blob_begin(4, &digest(b"five"), 60_000).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    // A ticket linked by a commit returns its share.
    let pb = s.statement("putb").unwrap();
    let args = [Arg::Value(Value::Uint(1)), Arg::Value(Value::Blob(&two))];
    let h = head(&mut a, e, op_id(3));
    let o = a.txn(
        &h,
        &[CallIn {
            statement: pb,
            args: &args,
        }],
    );
    assert!(matches!(o, Outcome::Committed { .. }), "{o:?}");
    let five = upload(&mut a2, b"five", 60_000).unwrap();
    // A closed connection returns its own.
    drop(a);
    let mut a3 = connect(&f, "app", &s, &b);
    a3.hello(&dg, "a3").unwrap();
    let mut late = Err(Error::Closed);
    for _ in 0..50 {
        late = upload(&mut a3, b"six", 60_000);
        if late.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    late.unwrap();
    // The configured upload timeout bounds the client's: a ticket held
    // past it no longer links.
    std::thread::sleep(Duration::from_millis(600));
    let args = [Arg::Value(Value::Uint(2)), Arg::Value(Value::Blob(&five))];
    let h = head(&mut a2, e, op_id(4));
    let o = a2.txn(
        &h,
        &[CallIn {
            statement: pb,
            args: &args,
        }],
    );
    assert!(!matches!(o, Outcome::Committed { .. }), "{o:?}");
    // A snapshot's blob reads keep its age limit.
    a3.begin(150).unwrap();
    let bl = s.statement("blobs").unwrap();
    let mut ids = vec![];
    a3.query(bl, &[], &mut Continuation::new(), &mut |r| {
        if let Some(Value::Blob(id)) = r.get(1) {
            ids.push(*id);
        }
    })
    .unwrap();
    assert_eq!(ids, [two]);
    let mut out = [0u8; 16];
    assert_eq!(a3.blob_read(&two, 0, &mut out).unwrap(), 3);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        a3.blob_read(&two, 0, &mut out).err(),
        Some(Error::Refused(Refusal::Busy))
    );
    drop((ro, a2, a3));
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
        let status = wait(&mut c, Duration::from_secs(20));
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
    assert!(f.run.join("app").exists());
    assert!(!f.socket("app").exists() && !f.socket("ro").exists());
    std::fs::remove_file(f.run.join("admin")).unwrap();
    // A role the configuration no longer names: its socket is removed.
    std::fs::create_dir(f.run.join("gone")).unwrap();
    drop(std::os::unix::net::UnixListener::bind(f.socket("gone")).unwrap());
    let child = f.start();
    assert!(!f.run.join("gone").exists());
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
