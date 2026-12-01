//! The server in process (DESIGN.md §15, §16), for what a process test
//! cannot induce: a builder that fails after its `Begin` committed, and
//! a pending migration a restarted server cannot resume.

use crate::catalog::digest;
use crate::config::Config;
use crate::file::{self, NewStore};
use crate::server::admin::{self as adm, Reply};
use crate::server::{serve, Exit, Options, FAIL_BUILDER};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use td_alloc::Budget;
use td_db_client::client::{Client, Outcome, Transport, TransportError};
use td_db_client::schema::Schema;
use td_db_client::wire::{Admin, Arg, CallIn, Kind, TxnHead, BUF};
use td_db_types::Value;

const V1: &str = "store p version 1;
role app;
table t { id u32, v u32, primary key (id), }
command put(id u32, v u32) for app { insert t (id, v) values ($id, $v); }
";

fn v2() -> String {
    V1.replace("version 1", "version 2")
        .replace("primary key (id), }", "primary key (id), index by_v (v), }")
}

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
            _ => TransportError::Failed(e.raw_os_error().unwrap_or(0)),
        })
    }
}

fn admin(run: &Path) -> UnixStream {
    let s = UnixStream::connect(run.join("admin/socket")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    s
}

/// An admin request's status: its fields, or the refusal's message;
/// again while a generation swaps (`Busy`).
fn call(a: &mut UnixStream, kind: Admin, body: &[u8]) -> Result<Vec<u8>, String> {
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

fn prepare(a: &mut UnixStream, source: &str) -> Result<Vec<u8>, String> {
    let mut body = vec![1u8];
    body.extend_from_slice(source.as_bytes());
    call(a, Admin::Prepare, &body)
}

fn activate(a: &mut UnixStream, op: u8) -> Result<Vec<u8>, String> {
    let mut body = vec![op];
    let mut id = [0u8; 16];
    td_primitives::random::fill(&mut id).unwrap();
    body.extend_from_slice(&id);
    call(a, Admin::Activate, &body)
}

fn stats(a: &mut UnixStream) -> String {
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
    let stream = UnixStream::connect(run.join("app/socket")).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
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
fn short_root() -> Option<PathBuf> {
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
    let g = std::fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!("connections 4\nrole app group {g}\n")).unwrap();
    let opts = Options { store, run, config };
    std::thread::scope(|sc| {
        let server = sc.spawn(|| serve(&opts));
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(run.join("admin/socket")).is_err() {
            assert!(
                !server.is_finished() && Instant::now() < until,
                "never ready"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // A failed assertion still stops the server, or the scope waits
        // on it forever.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        call(&mut admin(run), Admin::Checkpoint, &[adm::STOP]).unwrap();
        let exit = server.join().unwrap();
        if let Err(p) = r {
            std::panic::resume_unwind(p);
        }
        assert_eq!(exit.unwrap(), Exit::Stopped);
    });
}

#[test]
fn a_failed_builder_cancels_its_begin_and_a_cancel_reads_the_store() {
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
        FAIL_BUILDER.store(true, Ordering::SeqCst);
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
    FAIL_BUILDER.store(true, Ordering::SeqCst);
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
}
