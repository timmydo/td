use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};
use td_db_client::wire::{Admin, BUF};
use td_db_server::config::Config;
use td_db_server::file::{self, NewStore};
use td_db_server::server::{self, admin, Exit, Options};
use td_fs::TempDir;

#[allow(clippy::panic)]
#[path = "../../../td-db-server/tests/support/mod.rs"]
mod sockets;

// Bound server memory and concurrent store writes even with more test threads.
static FREE_SLOTS: Mutex<usize> = Mutex::new(2);
static SLOT_AVAILABLE: Condvar = Condvar::new();

struct ServerSlot;

impl ServerSlot {
    fn acquire() -> Self {
        let free = FREE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut free = SLOT_AVAILABLE
            .wait_while(free, |n| *n == 0)
            .unwrap_or_else(|e| e.into_inner());
        *free -= 1;
        Self
    }
}

impl Drop for ServerSlot {
    fn drop(&mut self) {
        let mut free = FREE_SLOTS.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        SLOT_AVAILABLE.notify_one();
    }
}

// Even two overlapping servers can exhaust the harness's data limit as
// allocator arenas accumulate. Each child inherits the same limit.
#[test]
#[ignore = "private database child"]
fn database_server() {
    let Some(store) = env::var_os("TD_FORGE_TEST_STORE") else {
        return;
    };
    let path = Path::new(&store);
    let run = env::var_os("TD_FORGE_TEST_RUN").unwrap();
    // A killed harness cannot run the fixture's destructor.
    let _watch = thread::spawn(|| {
        let _ = std::io::stdin().read(&mut [0]);
        std::process::exit(1);
    });
    if env::var_os("TD_FORGE_TEST_CREATE").is_some() {
        let size = 64 << 20;
        file::create(
            path,
            &NewStore {
                size,
                log_bytes: file::default_log(size),
                schema: Some(include_bytes!("../../forge.tdb")),
            },
        )
        .unwrap();
    }
    let group = fs::metadata("/proc/self").unwrap().gid();
    let config = Config::parse(&format!(
        "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {group} quota 8\n"
    ))
    .unwrap();
    let opts = Options {
        store: path,
        run: Path::new(&run),
        config,
    };
    // A concurrent fork during restore can hold the lock until exec.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        match server::serve(&opts) {
            Err(server::Fail::File(file::FileError::Locked)) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(10));
            }
            result => {
                assert_eq!(result.unwrap(), Exit::Stopped);
                return;
            }
        }
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        // A startup or shutdown assertion can leave a live child.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Database {
    server: Option<Server>,
    store: TempDir,
    run: TempDir,
    _slot: ServerSlot,
}

impl Database {
    pub fn start() -> Self {
        let slot = ServerSlot::acquire();
        // On a memory filesystem: a loaded host's disk writeback can hold a
        // commit's sync past a transaction's five-second deadline, or the
        // store's creation past the 30 seconds `serve` waits for it.
        let store = TempDir::new_in(Path::new("/dev/shm"), "forge-db").unwrap();
        let run = TempDir::new_in(&sockets::short_root(), "forge").unwrap();
        Self {
            server: Some(Self::serve(&store, &run, true)),
            store,
            run,
            _slot: slot,
        }
    }

    fn serve(store: &Path, run: &Path, create: bool) -> Server {
        let mut cmd = Command::new(env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "support::database_server",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env("TD_FORGE_TEST_STORE", store.join("db"))
        .env("TD_FORGE_TEST_RUN", run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
        if create {
            cmd.env("TD_FORGE_TEST_CREATE", "1");
        }
        let mut server = Server(cmd.spawn().unwrap());
        let until = Instant::now() + Duration::from_secs(30);
        while UnixStream::connect(run.join("admin/socket")).is_err() {
            assert!(
                server.0.try_wait().unwrap().is_none() && Instant::now() < until,
                "database unavailable"
            );
            thread::sleep(Duration::from_millis(10));
        }
        server
    }

    pub fn restart(&mut self) {
        self.stop();
        self.server = Some(Self::serve(&self.store, &self.run, false));
    }
    // Rehearse a cold cutover in the disposable fixture. No cache files
    // or live database handles cross the restore.
    pub fn restore(&mut self, root: &Path) {
        use std::os::unix::fs::DirBuilderExt;
        use td_db_server::logical;
        self.stop();
        let backup = TempDir::new_in(self.store.path(), "backup").unwrap();
        let export = backup.join("metadata.export");
        let restored = self.store.join("db");
        logical::export_store(&restored, &export, &mut |_| true).unwrap();
        fs::rename(&restored, backup.join("original.db")).unwrap();
        let repo = root.join("repo");
        let prior = TempDir::new_in(root, "old").unwrap();
        let original = prior.join("original");
        let objects = super::repo_entry(root, "objects-");
        let name = objects.file_name().unwrap();
        fs::rename(&repo, &original).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&repo).unwrap();
        let copy = repo.join(name);
        let count =
            logical::objects(&export, &original.join(name), Some(&copy), &mut |_| true).unwrap();
        assert!(count > 0);
        assert_eq!(
            logical::objects(&export, &copy, None, &mut |_| true).unwrap(),
            count
        );
        let size = 64 << 20;
        logical::import(
            &logical::ImportOptions {
                input: &export,
                store: &restored,
                schema: None,
                schema_path: None,
                drop: "",
                size,
                log: file::default_log(size),
            },
            &mut |_| true,
        )
        .unwrap();
        self.server = Some(Self::serve(&self.store, &self.run, false));
        let denied = std::process::Command::new(super::SERVER)
            .env("TD_FORGE_RUN", self.run())
            .current_dir(root)
            .args(["show-ref", "repo"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&denied.stderr);
        assert!(
            !denied.status.success() && denied.stdout.is_empty() && err.contains("Barrier"),
            "{err}"
        );
        let mut stream = UnixStream::connect(self.run.join("admin/socket")).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut buf = vec![0; BUF];
        assert!(matches!(
            admin::call(&mut stream, Admin::SetBarrier, &[0], &mut buf, &mut |_| {}).unwrap(),
            admin::Reply::Status(n) if admin::status(buf.get(..n).unwrap()).is_ok()
        ));
    }

    pub fn run(&self) -> &Path {
        self.run.path()
    }

    fn stop(&mut self) {
        let mut buf = vec![0; BUF];
        if let Ok(mut s) = UnixStream::connect(self.run.join("admin/socket")) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
            if matches!(
                admin::call(
                    &mut s,
                    Admin::Checkpoint,
                    &[admin::STOP],
                    &mut buf,
                    &mut |_| {}
                ),
                Ok(admin::Reply::Status(_))
            ) {
                let mut server = self.server.take().unwrap();
                // Child::wait closes stdin before waiting by default.
                let _keep_alive = server.0.stdin.take();
                let result = server.0.wait();
                if !thread::panicking() {
                    assert!(result.unwrap().success());
                }
                return;
            }
        }
        assert!(thread::panicking(), "could not stop database");
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.server.is_some() {
            self.stop();
        }
    }
}

#[test]
#[ignore = "requires a trusted socket root"]
fn database_exits_when_its_parent_pipe_closes() {
    let mut db = Database::start();
    let mut server = db.server.take().unwrap();
    drop(server.0.stdin.take().unwrap());
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert_eq!(status.code(), Some(1));
            return;
        }
        assert!(Instant::now() < until, "orphaned database still running");
        thread::sleep(Duration::from_millis(10));
    }
}
