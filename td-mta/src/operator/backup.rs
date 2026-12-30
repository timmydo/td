//! Giving out a backup of the store, and taking one back in.
use super::{schema_step, Answer, Context, Options, Refusal, State};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};
use td_mta::{
    account_configuration as edits,
    tddb::{Owner, Space as Growth, Store},
};

/// How long a store server may take to start.
const START: Duration = Duration::from_secs(60);
/// Room on the disk that nothing should need. The server works on while a
/// copy is made.
const SPARE: u64 = 1 << 30;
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
        let run = stage.file("run");
        if run.exists() {
            // A restore that was killed left its store's server at work.
            let mut stop = database(options, "stop");
            let _ = stop.arg("--run").arg(run).stderr(Stdio::null()).status();
        }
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
impl Space {
    /// Whether a backup has room, which is first written whole to the same
    /// disk.
    pub fn fits_backup(&self) -> bool {
        self.free >= self.used.saturating_add(SPARE)
    }
    /// The room for an account that is copied here.
    pub fn grows(&self) -> Growth {
        Growth {
            store: self.most.saturating_sub(self.used),
            free: self.free,
            backup: self.used.saturating_add(SPARE),
        }
    }
}

fn full(help: &'static str) -> Refusal {
    Refusal::new("disk", "full", help)
}

/// Write all of `input`, a backup, to `file`, unless it needs more than what
/// the disk has `free`.
fn take_in(input: impl Read, file: &mut File, free: u64) -> Result<(), Refusal> {
    let most = free.saturating_sub(SPARE);
    if io::copy(&mut input.take(most.saturating_add(1)), file)? > most {
        return Err(full(
            "the backup is longer than what the data disk has room for, less 1 GiB",
        ));
    }
    Ok(())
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
            .ok_or_else(|| Refusal::new("store", "stats", "the store does not answer"))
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
    /// Write a whole, verified backup to `out`, and nothing else.
    pub(super) fn backup(&self, out: &mut dyn Write) -> Result<(), Refusal> {
        self.give_out(out)?;
        // The copy is out and whole, which only `status` does not know then.
        if let Err(error) = fs::write(mark(self.options), b"") {
            let _ = writeln!(
                io::stderr(),
                "the backup is whole, but status cannot note it: {error}"
            );
        }
        Ok(())
    }

    /// Without the mark. The copy on the disk is gone afterwards.
    fn give_out(&self, out: &mut dyn Write) -> Result<(), Refusal> {
        let options = self.options;
        // Without the data disk the copy would go to the system's.
        space(options)?;
        // What a killed backup left may be what takes the room.
        let stage = Stage::new(options)?;
        if !space(options)?.fits_backup() {
            return Err(full(
                "the copy is first written to the data disk, which needs disk_free_bytes of \
                 store_bytes and 1 GiB more: status shows both",
            ));
        }
        let copy = stage.file("backup");
        let mut take = database(options, "backup");
        take.arg("--run").arg(&options.run).arg("--out").arg(&copy);
        succeed(&mut take, "backup")?;
        let mut verify = database(options, "verify-backup");
        succeed(verify.arg("--in").arg(&copy), "verify")?;
        io::copy(&mut File::open(&copy)?, out)?;
        out.flush()?;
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

    /// Take a store of the version before to this system's, however long
    /// that takes while it moves.
    fn renew(&self, server: &Private) -> Result<(), Refusal> {
        let (database, version) = self.database(&server.run);
        loop {
            let place = schema_step::advance(database, version, true)?;
            if place.state == State::Same {
                return Ok(());
            }
            if place.stuck() {
                return Err(Refusal::unfit(place));
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Take the store from a backup on standard input, if this server has
    /// no account yet.
    pub(super) fn restore(&self) -> Result<Answer, Refusal> {
        let options = self.options;
        self.vacant()?;
        let stage = Stage::new(options)?;
        let (copy, store) = (stage.file("backup"), stage.file("store"));
        let mut file = File::create_new(&copy)?;
        take_in(io::stdin().lock(), &mut file, space(options)?.free)?;
        drop(file);
        let mut restore = database(options, "restore");
        restore.arg("--in").arg(&copy).arg("--store").arg(&store);
        succeed(&mut restore, "restore")?;
        fs::remove_file(&copy)?;

        // All of that took minutes. What follows writes the time.
        self.clock()?;
        let server = Private::start(options, &store, stage.file("run"))?;
        self.renew(&server)?;
        let mut open = database(options, "barrier");
        succeed(open.arg("--run").arg(&server.run).arg("--clear"), "open")?;
        let restored = Store {
            run: &server.run,
            ..self.store
        };
        let mut owner = Owner::open(restored, Instant::now() + super::TIME, true)?;
        let released = owner.release()?;
        drop(owner);
        server.stop(options)?;

        // An account may have been made while the backup came in, and none
        // is from here on.
        let place = options.place()?;
        place.lock()?;
        self.vacant()?;
        self.clock()?;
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use td_mta::tddb::MailSchema;

    /// A store command that says how full the disk is, and makes copies. A
    /// copy takes all of the room.
    const DATABASE: &str = r#"#!/bin/sh
case "$1" in
stats)
    free=FREE
    if [ -e "${0%/*}/mail.stage/backup" ]; then free=0; fi
    printf 'used_bytes 1000\nsize_max_bytes 2000\ndisk_free_bytes %s\n' "$free" ;;
backup) printf whole > "$5" ;;
esac
"#;

    /// What `backup` gives out on a disk with so much room, whether that is
    /// noted, and whether the stage is empty.
    fn given(free: u64) -> (Result<(), &'static str>, Vec<u8>, bool, bool) {
        let dir = td_fs::TempDir::new("mail-backup").unwrap();
        let file = |name: &str| dir.path().join(name);
        let database = file("database");
        fs::write(&database, DATABASE.replace("FREE", &free.to_string())).unwrap();
        fs::set_permissions(&database, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            file("mail"),
            "mx.example.test postmaster@example.test https://ca.example.test/directory\n",
        )
        .unwrap();
        let options = Options {
            mail: file("mail"),
            store: file("mail.store"),
            database,
            ..Options::image()
        };
        // A backup was killed before.
        td_fs::private_dir(&file("mail.stage")).unwrap();
        fs::write(file("mail.stage").join("backup"), "half").unwrap();
        let budget = td_alloc::Budget::new(super::super::BUDGET).unwrap();
        let schema = MailSchema::load(&budget).unwrap();
        let machine = super::super::machine(&options, &budget, false);
        let context = Context {
            options: &options,
            machine: machine.map_err(|why| why.help).unwrap(),
            store: Store {
                schema: &schema,
                run: &options.run,
                budget: &budget,
            },
        };
        let mut out = Vec::new();
        let result = context.backup(&mut out).map_err(|why| why.code);
        let noted = mark(&options).exists();
        out.push(b'.');
        // And without the mark, which comes after.
        let again = context.give_out(&mut Vec::new());
        assert_eq!(again.is_ok(), result.is_ok());
        let left = fs::read_dir(file("mail.stage"));
        let empty = left.map_or(true, |mut left| left.next().is_none());
        (result, out, noted, empty)
    }

    #[test]
    fn a_backup_leaves_room_on_the_disk() {
        let enough = 1000 + SPARE;
        assert_eq!(given(enough), (Ok(()), b"whole.".to_vec(), true, true));
        let refused = (Err("full"), b".".to_vec(), false, true);
        assert_eq!(given(enough - 1), refused);
    }

    #[test]
    fn a_restore_takes_no_more_than_the_disk_has_room_for() {
        let dir = td_fs::TempDir::new("mail-restore").unwrap();
        let take = |free| {
            let path = dir.path().join("backup");
            let mut file = File::create(&path).unwrap();
            let result = take_in(&b"backup"[..], &mut file, free);
            let length = fs::metadata(&path).unwrap().len();
            (result.map_err(|why| why.code), length)
        };
        assert_eq!(take(SPARE + 6), (Ok(()), 6));
        assert_eq!(take(SPARE + 5), (Err("full"), 6));
        assert_eq!(take(0), (Err("full"), 1));
    }
}
