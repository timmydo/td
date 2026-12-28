//! Giving out a backup of the store, and taking one back in.
use super::{Answer, Context, Options, Refusal};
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

/// How long giving up on what waited in a backup may take.
const RELEASE: Duration = Duration::from_secs(15 * 60);
/// How long a store server may take to start.
const START: Duration = Duration::from_secs(60);
/// The longest public key with its comment.
const MAX_KEY: u64 = 1024;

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

/// The store's room, in bytes.
pub(super) struct Space {
    pub used: u64,
    pub most: u64,
    /// What the disk has left.
    pub free: u64,
}

pub(super) fn space(options: &Options) -> Result<Space, Refusal> {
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
    Ok(Space {
        used: value("used_bytes ")?,
        most: value("size_max_bytes ")?,
        free: value("disk_free_bytes ")?,
    })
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

/// The line that lets the key in `text` pull backups, and nothing else.
pub(super) fn key_line(text: &str) -> Option<String> {
    /// How the wire form of every Ed25519 key begins.
    const WIRE: &[u8] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
    let mut lines = text.lines();
    let (line, None) = (lines.next()?, lines.next()) else {
        return None;
    };
    let mut words = line.split_ascii_whitespace();
    let (Some("ssh-ed25519"), Some(key)) = (words.next(), words.next()) else {
        return None;
    };
    let bytes = td_encoding::from_base64(key)?;
    let whole = bytes.len() == WIRE.len() + 32 && bytes.starts_with(WIRE);
    whole.then(|| format!("restrict,command=\"backup\" ssh-ed25519 {key}\n"))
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
        // Without the data disk the copy would go to the system's.
        space(options)?;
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
        // The copy is out and whole, which only `status` does not know then.
        if let Err(error) = fs::write(mark(options), b"") {
            let _ = writeln!(
                io::stderr(),
                "the backup is whole, but status cannot note it: {error}"
            );
        }
        Ok(())
    }

    /// Let the public key on standard input pull backups, and only that
    /// one.
    pub(super) fn backup_key(&self) -> Result<Answer, Refusal> {
        let text = super::input(MAX_KEY)?;
        let line = std::str::from_utf8(&text)
            .ok()
            .and_then(key_line)
            .ok_or_else(|| Refusal::new("input", "key", "give one ssh-ed25519 public key"))?;
        // Without the data disk the key would go to the system's.
        let (_lock, _) = self.changing()?;
        let keys = self.options.store.with_file_name(".ssh");
        td_fs::private_dir(&keys)?;
        td_fs::replace(&keys.join("authorized_keys"), line.as_bytes(), 0o600)?;
        Ok(String::new().into())
    }

    /// Refuse a server that has mail to lose.
    fn vacant(&self) -> Result<(), Refusal> {
        let present = self.owner()?.selected()?;
        if edits::has(&present.text)?.account {
            return Err(Refusal::new(
                "store",
                "in-use",
                "this server has accounts: restore on a new one",
            ));
        }
        Ok(())
    }

    /// Take the store from a backup on standard input, if this server has
    /// no account yet.
    pub(super) fn restore(&self) -> Result<Answer, Refusal> {
        let options = self.options;
        self.vacant()?;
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
        let mut owner = Owner::open(restored, Instant::now() + RELEASE, true)?;
        let released = owner.release()?;
        drop(owner);
        server.stop(options)?;

        // An account may have been made while the backup came in, and none
        // is from here on.
        let place = options.place()?;
        place.lock()?;
        self.vacant()?;
        // No backup was ever made of what comes now.
        match fs::remove_file(mark(options)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        fs::rename(&store, &options.store)?;
        // The server in use keeps the empty store open until it ends. Its
        // supervisor starts it again, on the restored one.
        let mut stop = database(options, "stop");
        place
            .sync_all()
            .map_err(Refusal::from)
            .and_then(|()| succeed(stop.arg("--run").arg(&options.run), "stop"))
            .map_err(|_| {
                Refusal::new(
                    "restore",
                    "restart",
                    "the backup is in its place, but the server still has the empty store open: \
                     restart the machine, and do not repeat the restore",
                )
            })?;
        Ok(format!(
            ",\"devices_revoked\":{},\"undecided_recipients\":{}",
            released.devices, released.undecided
        )
        .into())
    }
}
