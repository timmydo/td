//! Giving out a backup of the store, and taking one back in.
use super::{Answer, Context, Options, Refusal, TIME};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};
use td_mta::{
    account_configuration as edits,
    tddb::{Owner, Store},
};

/// How long a store server may take to start.
const START: Duration = Duration::from_secs(60);

/// A directory beside the store, of one command at a time. What an
/// interrupted one left is removed.
struct Stage {
    dir: PathBuf,
    _lock: File,
}
impl Stage {
    fn new(options: &Options) -> Result<Self, Refusal> {
        let dir = options.store.with_extension("stage");
        td_fs::private_dir(&dir)?;
        let lock = File::open(&dir)?;
        lock.try_lock()
            .map_err(|_| Refusal::new("files", "busy", "another backup or restore is running"))?;
        let stage = Self { dir, _lock: lock };
        stage.clear()?;
        Ok(stage)
    }
    fn clear(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if fs::symlink_metadata(&path)?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
        Ok(())
    }
    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.clear();
    }
}

fn database(options: &Options, command: &str) -> Command {
    let mut own = Command::new(&options.database);
    own.arg(command).stdin(Stdio::null()).stdout(Stdio::null());
    own
}

/// Run a store command that has to succeed. It says on standard error why
/// it did not.
fn succeed(command: &mut Command, what: &'static str) -> Result<(), Refusal> {
    if command.status()?.success() {
        Ok(())
    } else {
        Err(Refusal::new("database", what, "the lines before say why"))
    }
}

/// The bytes the store uses, and the most it may.
pub(super) fn space(options: &Options) -> Result<[u64; 2], Refusal> {
    let mut ask = database(options, "stats");
    let output = ask
        .arg("--run")
        .arg(&options.run)
        .stdout(Stdio::piped())
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let value = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
            .ok_or_else(|| Refusal::new("database", "stats", "the store does not answer"))
    };
    Ok([value("used_bytes ")?, value("size_max_bytes ")?])
}

fn mark(options: &Options) -> PathBuf {
    options.store.with_extension("backed-up")
}

/// When the last backup was given out whole, by this machine's clock.
pub(super) fn last(options: &Options) -> Option<i64> {
    let at = fs::metadata(mark(options)).ok()?.modified().ok()?;
    let at = at.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    i64::try_from(at.as_millis()).ok()
}

/// The server of the restored store, which nobody else can reach.
struct Private {
    child: Child,
    run: PathBuf,
}
impl Private {
    fn start(options: &Options, store: &Path, run: PathBuf) -> Result<Self, Refusal> {
        td_fs::private_dir(&run)?;
        let mut serve = database(options, "serve");
        serve.arg("--store").arg(store);
        serve.arg("--run").arg(&run);
        serve.arg("--config").arg(&options.database_config);
        let mut own = Self {
            child: serve.spawn()?,
            run,
        };
        let until = Instant::now() + START;
        loop {
            let mut ask = database(options, "stats");
            ask.arg("--run").arg(&own.run).stderr(Stdio::null());
            if ask.status()?.success() {
                return Ok(own);
            }
            if own.child.try_wait()?.is_some() || Instant::now() > until {
                return Err(Refusal::new(
                    "database",
                    "start",
                    "the lines before say why",
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
    fn stop(mut self, options: &Options) -> Result<(), Refusal> {
        succeed(
            database(options, "stop").arg("--run").arg(&self.run),
            "stop",
        )?;
        if self.child.wait()?.success() {
            Ok(())
        } else {
            Err(Refusal::new("database", "stop", "the lines before say why"))
        }
    }
}
impl Drop for Private {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Context<'_> {
    /// Write a whole, verified backup to standard output, and nothing else.
    pub(super) fn backup(&self) -> Result<(), Refusal> {
        let options = self.options;
        let stage = Stage::new(options)?;
        let copy = stage.file("backup");
        let mut take = database(options, "backup");
        take.arg("--run").arg(&options.run).arg("--out").arg(&copy);
        succeed(&mut take, "backup")?;
        let mut verify = database(options, "verify-backup");
        succeed(verify.arg("--in").arg(&copy), "verify")?;
        let mut out = io::stdout().lock();
        io::copy(&mut File::open(&copy)?, &mut out)?;
        out.flush()?;
        fs::write(mark(options), b"")?;
        Ok(())
    }

    /// Take the store from a backup on standard input, if this server has
    /// no account yet.
    pub(super) fn restore(&self) -> Result<Answer, Refusal> {
        let options = self.options;
        let present = self.owner()?.selected()?;
        if edits::has(&present.text)?.account {
            return Err(Refusal::new(
                "store",
                "in-use",
                "this server has accounts: restore on a new one",
            ));
        }
        let stage = Stage::new(options)?;
        let (copy, store) = (stage.file("backup"), stage.file("store"));
        let mut file = File::create_new(&copy)?;
        io::copy(&mut io::stdin().lock(), &mut file)?;
        drop(file);
        let mut restore = database(options, "restore");
        restore.arg("--in").arg(&copy).arg("--store").arg(&store);
        succeed(&mut restore, "restore")?;
        fs::remove_file(&copy)?;

        let server = Private::start(options, &store, stage.file("run"))?;
        let mut open = database(options, "barrier");
        succeed(open.arg("--run").arg(&server.run).arg("--clear"), "open")?;
        let restored = Store {
            run: &server.run,
            ..self.store
        };
        let mut owner = Owner::open(restored, Instant::now() + TIME)?;
        let released = owner.release()?;
        drop(owner);
        server.stop(options)?;

        // The server in use keeps the empty store open until it ends. Its
        // supervisor starts it again, on the restored one.
        fs::rename(&store, &options.store)?;
        if let Some(parent) = options.store.parent() {
            File::open(parent)?.sync_all()?;
        }
        let mut stop = database(options, "stop");
        succeed(stop.arg("--run").arg(&options.run), "stop")?;
        Ok(format!(
            ",\"devices_revoked\":{},\"undecided_recipients\":{}",
            released.devices, released.undecided
        )
        .into())
    }
}
