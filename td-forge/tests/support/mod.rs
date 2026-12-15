use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};
use td_db_client::wire::{Admin, BUF};
use td_db_server::config::Config;
use td_db_server::file::{self, NewStore};
use td_db_server::server::{self, admin, Exit, Options};
use td_fs::TempDir;

#[allow(clippy::panic)]
#[path = "../../../td-db-server/tests/support/mod.rs"]
mod sockets;

// In-process servers share the test binary's 1 GiB memory limit.
static SERVER: Mutex<()> = Mutex::new(());

pub struct Database {
    store: TempDir,
    run: TempDir,
    thread: Option<thread::JoinHandle<()>>,
    _slot: MutexGuard<'static, ()>,
}

impl Database {
    pub fn start() -> Self {
        let slot = SERVER.lock().unwrap_or_else(|e| e.into_inner());
        let store = TempDir::new("forge-db").unwrap();
        let run = TempDir::new_in(&sockets::short_root(), "forge").unwrap();
        let path = store.join("db");
        let size = 64 << 20;
        file::create(
            &path,
            &NewStore {
                size,
                log_bytes: file::default_log(size),
                schema: Some(include_bytes!("../../forge.tdb")),
            },
        )
        .unwrap();
        let thread = Self::serve(path, &run);
        Self {
            store,
            run,
            thread: Some(thread),
            _slot: slot,
        }
    }

    fn serve(path: std::path::PathBuf, run: &TempDir) -> thread::JoinHandle<()> {
        let group = fs::metadata("/proc/self").unwrap().gid();
        let config = Config::parse(&format!(
            "connections 8\ncache-frames 2048\nmax-size 128M\nrole forge group {group} quota 8\n"
        ))
        .unwrap();
        let root = run.path().to_owned();
        let until = Instant::now() + Duration::from_secs(30);
        let thread = thread::spawn(move || {
            let opts = Options {
                store: &path,
                run: &root,
                config,
            };
            // Another test can fork while create holds this store's lock.
            // Its child releases inherited descriptors at exec.
            loop {
                match server::serve(&opts) {
                    Err(server::Fail::File(file::FileError::Locked)) if Instant::now() < until => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    result => {
                        assert_eq!(result.unwrap(), Exit::Stopped);
                        break;
                    }
                }
            }
        });
        while UnixStream::connect(run.join("admin/socket")).is_err() {
            assert!(
                !thread.is_finished() && Instant::now() < until,
                "database unavailable"
            );
            thread::sleep(Duration::from_millis(10));
        }
        thread
    }

    pub fn restart(&mut self) {
        self.stop();
        self.thread = Some(Self::serve(self.store.join("db"), &self.run));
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
        self.thread = Some(Self::serve(restored, &self.run));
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
                let result = self.thread.take().unwrap().join();
                if !thread::panicking() {
                    result.unwrap();
                }
                return;
            }
        }
        assert!(thread::panicking(), "could not stop database");
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.stop();
        }
    }
}
