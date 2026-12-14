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
