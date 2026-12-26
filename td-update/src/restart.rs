//! A restart that waits for the forge's running check (ADMIN.md, "Restart
//! when idle"): what root tells the forge, and the forge's hint.

use crate::{O_NOFOLLOW, O_NONBLOCK};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{chown, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Root's, and readable to the forge's group alone.
pub(super) const DIRECTORY: &str = "/run/td-restart";
pub(super) const STATE: &str = "/run/td-restart/state";
/// The forge's account and its group, td-git.
pub(super) const FORGE: u32 = 980;
// No slash follows td-forge here: it would make this crate a reader of that one.
const HINT: &str = concat!("/run/td-forge", "/idle");
/// How long after its installation an update waits at most.
pub(super) const LIMIT: u64 = 2 * 60 * 60;
/// How much longer the restart may wait for another administrator's step.
pub(super) const GRACE: u64 = 5 * 60;
const FRESH: Duration = Duration::from_secs(30);

/// What the state file says; the forge ignores it ten minutes after its time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// It restarts at this time, or sooner if no full check runs.
    Waiting,
    /// It restarts now: a check that is cut off lost nothing by itself.
    Restarting,
}

/// The state file, gone when this is dropped, unless it was kept.
pub(super) struct Told<'a> {
    state: &'a Path,
    kept: bool,
}

impl<'a> Told<'a> {
    pub(super) fn new(state: &'a Path) -> Self {
        Self { state, kept: false }
    }

    /// `phase` of `job`, whose time is `at` seconds after the boot.
    pub(super) fn say(&self, phase: Phase, job: u64, at: u64, group: u32) -> io::Result<()> {
        let word = match phase {
            Phase::Waiting => "waiting",
            Phase::Restarting => "restarting",
        };
        let next = self.state.with_extension("next");
        remove(&next)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&next)?;
        writeln!(file, "{word} {job} {at}")?;
        chown(&next, None, Some(group))?;
        file.set_permissions(Permissions::from_mode(0o640))?;
        fs::rename(next, self.state)
    }

    /// The restart is on its way, so the file stays until it.
    pub(super) fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for Told<'_> {
    fn drop(&mut self) {
        if !self.kept {
            if let Err(error) = clear(self.state) {
                eprintln!("td-admin: the forge still waits for a restart: {error}");
            }
        }
    }
}

pub(super) fn clear(state: &Path) -> io::Result<()> {
    remove(state)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Seconds since the boot, the forge's clock too: no clock setting moves it.
pub(super) fn uptime() -> io::Result<u64> {
    let mut text = [0; 64];
    let read = File::open("/proc/uptime")?.read(&mut text)?;
    text.get(..read)
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.split('.').next())
        .and_then(|seconds| seconds.parse().ok())
        .ok_or_else(|| ErrorKind::InvalidData.into())
}

/// Whether the forge says that no full check runs. Its account is not
/// trusted with more: whatever is no fresh word about this very job says
/// nothing, and none of it can make root wait.
pub(super) fn idle(job: u64) -> bool {
    hint(Path::new(HINT), FORGE, job, SystemTime::now()).unwrap_or(false)
}

fn hint(path: &Path, owner: u32, job: u64, now: SystemTime) -> io::Result<bool> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != owner {
        return Ok(false);
    }
    // One in the future is no fresh one either.
    if !matches!(now.duration_since(metadata.modified()?), Ok(age) if age <= FRESH) {
        return Ok(false);
    }
    let mut text = [0; 64];
    let mut length = 0;
    while let Some(rest) = text.get_mut(length..).filter(|rest| !rest.is_empty()) {
        match file.read(rest)? {
            0 => break,
            read => length += read,
        }
    }
    let mut expected = [0; 64];
    let mut rest = expected.as_mut_slice();
    writeln!(rest, "idle {job}")?;
    let left = rest.len();
    let expected = expected.get(..expected.len() - left);
    Ok(length < text.len() && text.get(..length) == expected)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::temp_dir::TempDir;

    fn me(path: &Path) -> (u32, u32) {
        let m = fs::metadata(path).unwrap();
        (m.uid(), m.gid())
    }

    #[test]
    fn the_state_file_is_whole_readable_to_one_group_and_goes_with_its_owner() {
        let scratch = TempDir::new("restart-state").unwrap();
        let state = scratch.path().join("state");
        let (_, group) = me(scratch.path());
        let told = Told::new(&state);
        // What an interrupted one left is no obstacle.
        std::os::unix::fs::symlink("/dev/null", scratch.path().join("state.next")).unwrap();
        told.say(Phase::Waiting, 7, 7300, group).unwrap();
        assert_eq!(fs::read_to_string(&state).unwrap(), "waiting 7 7300\n");
        assert_eq!(fs::metadata(&state).unwrap().mode() & 0o7777, 0o640);
        told.say(Phase::Restarting, 7, 500, group).unwrap();
        assert_eq!(fs::read_to_string(&state).unwrap(), "restarting 7 500\n");
        drop(told);
        assert!(!state.exists());
        let told = Told::new(&state);
        told.say(Phase::Restarting, 8, 600, group).unwrap();
        told.keep();
        assert_eq!(fs::read_to_string(&state).unwrap(), "restarting 8 600\n");
        clear(&state).unwrap();
        clear(&state).unwrap();
        assert!(!state.exists());
    }

    /// Everything else a file of the forge's account can be says "not
    /// idle", at once: the test hangs where one of them makes root wait.
    #[test]
    fn only_a_fresh_word_about_this_job_is_a_hint() {
        let scratch = TempDir::new("restart-hint").unwrap();
        let path = scratch.path().join("idle");
        let (owner, _) = me(scratch.path());
        let told = |now| hint(&path, owner, 12, now).unwrap_or(false);
        let now = SystemTime::now();
        let write = |text: &[u8], time: SystemTime| {
            fs::write(&path, text).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(time)
                .unwrap();
        };
        assert!(!told(now), "none");
        write(b"idle 12\n", now);
        assert!(told(now));
        assert!(told(now + FRESH));
        assert!(!told(now + FRESH + Duration::from_secs(1)), "stale");
        assert!(!told(now - Duration::from_secs(1)), "future");
        assert!(
            !hint(&path, owner + 1, 12, now).unwrap(),
            "another account's"
        );
        for text in [
            &b""[..],
            b"idle 1\n",
            b"idle 11\n",
            b"idle 13\n",
            b"idle 012\n",
            b"idle 12",
            b"idle 12\n\n",
            b"idle 12\nidle 12\n",
            b"busy 12\n",
            b"\xff\n",
            &[b'1'; 64],
        ] {
            write(text, now);
            assert!(!told(now), "{text:?}");
        }
        let mut large = Vec::from(&b"idle 12\n"[..]);
        large.resize(1 << 20, 0);
        write(&large, now);
        assert!(!told(now), "large");

        fs::remove_file(&path).unwrap();
        let other = scratch.path().join("other");
        fs::write(&other, "idle 12\n").unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(!told(SystemTime::now()), "symlink");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(!told(SystemTime::now()), "directory");
        fs::remove_dir(&path).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(!told(SystemTime::now()), "socket");
        fs::remove_file(&path).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        assert!(!told(SystemTime::now()), "FIFO without a writer");
        // One with a writer that never writes.
        let _writer = File::options().read(true).write(true).open(&path).unwrap();
        assert!(!told(SystemTime::now()), "FIFO");
    }

    #[test]
    fn the_uptime_is_a_number_of_seconds() {
        let before = uptime().unwrap();
        assert!(uptime().unwrap() >= before);
    }
}
