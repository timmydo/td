//! The store and its serving process. The server is this binary run
//! again with `__serve` (td-db-server's `serve` as a library call), so
//! the harness needs no other executable; a crash is SIGKILL sent to
//! the pid recorded at its spawn.

use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};
use td_db_server::config::Config;
use td_db_server::file::{self, NewStore};
use td_db_server::server::{self, Exit, Options};

/// The child's side: serve `store` until stopped or killed.
pub fn serve_main(args: &[String]) -> ExitCode {
    let [store, run, config] = args else {
        eprintln!("td-mta-load: __serve STORE RUN CONFIG");
        return ExitCode::from(2);
    };
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("td-mta-load: {config}: {e}");
            return ExitCode::from(2);
        }
    };
    let config = match Config::parse(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("td-mta-load: {config}: {e:?}");
            return ExitCode::from(2);
        }
    };
    let opts = Options {
        store: Path::new(store),
        run: Path::new(run),
        config,
    };
    match server::serve(&opts) {
        Ok(Exit::Stopped) => ExitCode::SUCCESS,
        Ok(Exit::Failed) => ExitCode::from(1),
        Err(e) => {
            eprintln!("td-mta-load: serve: {e:?}");
            ExitCode::from(1)
        }
    }
}

/// A short directory for the run directory's sockets that td-fs
/// trusts: the test user's, and it and every directory above it root's
/// or the test user's and written by neither group nor others. Tried
/// in turn: `XDG_RUNTIME_DIR`, `HOME`, the temporary directory, the
/// worktree's `.td-build-cache/t` made 0700 (td-db-server's process
/// tests choose theirs the same way).
pub fn short_root() -> Option<PathBuf> {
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

pub struct Store {
    pub path: PathBuf,
    pub run: PathBuf,
    pub config: PathBuf,
    pub log: PathBuf,
}

/// Create the store at `dir/mail.store` with `schema`, and its config
/// for the workload's roles; the run directory under `run_root`.
pub fn create(dir: &Path, run_root: &Path, schema: &str, size: u64, max: u64) -> Store {
    let path = dir.join("mail.store");
    let run = run_root.join("run");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&run)
        .unwrap_or_else(|e| panic!("{}: {e}", run.display()));
    let new = NewStore {
        size,
        log_bytes: file::default_log(size),
        schema: Some(schema.as_bytes()),
    };
    if let Err(e) = file::create(&path, &new) {
        panic!("create {}: {e}", path.display());
    }
    let gid = std::fs::metadata("/proc/self").map_or(0, |m| m.gid());
    let mut text = format!("connections 32\nuploads-per-connection 8\nmax-size {max}\n");
    for r in crate::conn::Role::ALL {
        text.push_str(&format!(
            "role {} group {gid} uploads 16 idle-ms 3600000\n",
            r.name()
        ));
    }
    if let Err(e) = Config::parse(&text) {
        panic!("the server config: {e:?}");
    }
    let config = dir.join("server.conf");
    std::fs::write(&config, text).unwrap_or_else(|e| panic!("config: {e}"));
    Store {
        path,
        run,
        config,
        log: dir.join("server.log"),
    }
}

/// The serving process. Dropped while it runs, it is killed by the pid
/// recorded at its spawn and reaped.
pub struct Server {
    child: Option<Child>,
    pub pid: u32,
    admin: PathBuf,
    log: PathBuf,
}

impl Server {
    pub fn start(store: &Store) -> Server {
        let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current_exe: {e}"));
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&store.log)
            .unwrap_or_else(|e| panic!("server log: {e}"));
        let child = Command::new(exe)
            .arg("__serve")
            .arg(&store.path)
            .arg(&store.run)
            .arg(&store.config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|e| panic!("spawn the server: {e}"));
        let mut s = Server {
            pid: child.id(),
            child: Some(child),
            admin: store.run.join("admin").join("socket"),
            log: store.log.clone(),
        };
        let until = Instant::now() + Duration::from_secs(300);
        while UnixStream::connect(&s.admin).is_err() {
            let exited = s.child.as_mut().and_then(|c| c.try_wait().ok().flatten());
            if let Some(st) = exited {
                s.child = None;
                panic!(
                    "the server exited at its start: {st}; its log:\n{}",
                    tail(&store.log)
                );
            }
            if Instant::now() > until {
                panic!(
                    "the server did not start in 300 s; its log:\n{}",
                    tail(&store.log)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        s
    }

    /// A placeholder for a server that was killed.
    pub fn dead() -> Server {
        Server {
            child: None,
            pid: 0,
            admin: PathBuf::new(),
            log: PathBuf::new(),
        }
    }

    /// SIGKILL to the recorded pid, and reap it: an error, with the
    /// log's end, when the server had already exited or ended otherwise,
    /// a death the soak did not cause.
    pub fn kill(mut self) -> Result<(), String> {
        let Some(mut c) = self.child.take() else {
            return Err("no server to kill".into());
        };
        if let Ok(Some(st)) = c.try_wait() {
            return Err(format!(
                "the server had exited before its kill: {st}; its log:\n{}",
                tail(&self.log)
            ));
        }
        c.kill().map_err(|e| format!("SIGKILL: {e}"))?;
        let st = c.wait().map_err(|e| format!("reaping the server: {e}"))?;
        if st.signal() != Some(9) {
            return Err(format!(
                "the server ended {st}, not by its SIGKILL; its log:\n{}",
                tail(&self.log)
            ));
        }
        Ok(())
    }

    /// The orderly stop: the admin's stop, then the exit.
    pub fn stop(mut self) -> bool {
        let Some(mut child) = self.child.take() else {
            return true;
        };
        if let Ok(mut a) = UnixStream::connect(&self.admin) {
            let _ = a.set_read_timeout(Some(Duration::from_secs(120)));
            let mut buf = [0u8; 4096];
            let _ = td_db_server::server::admin::call(
                &mut a,
                td_db_client::wire::Admin::Checkpoint,
                &[td_db_server::server::admin::STOP],
                &mut buf,
                &mut |_| {},
            );
        }
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return st.success(),
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    /// Resident and peak resident bytes, from `/proc`.
    pub fn memory(&self) -> Option<(u64, u64)> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid)).ok()?;
        let kb = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.trim().strip_suffix("kB"))
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|v| v << 10)
        };
        Some((kb("VmRSS:")?, kb("VmHWM:")?))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// The end of the server's log, for a failure's report.
pub fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let start = text.len().saturating_sub(4096);
    let start = (start..text.len())
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(text.len());
    text[start..].to_string()
}

/// Verify the stopped store as `td-db-server verify --store` does,
/// recovering it first when its log holds entries: its commit and
/// state digest, or every finding.
pub fn verify(store: &Store) -> Result<td_db_server::audit::Verified, String> {
    let mut lines = Vec::new();
    let r = file::verify(&store.path, &mut |a| {
        lines.push(a.to_string());
        true
    });
    match r {
        Ok(v) if v.findings == 0 => Ok(v),
        Ok(v) => Err(format!("{} findings:\n{}", v.findings, lines.join("\n"))),
        Err(e) => Err(format!("{e}:\n{}", lines.join("\n"))),
    }
}

/// The store file's length and the bytes allocated to it.
pub fn footprint(path: &Path) -> (u64, u64) {
    std::fs::metadata(path).map_or((0, 0), |m| (m.len(), m.blocks() * 512))
}
