//! A restart that waits for the forge's running check (ADMIN.md, "Restart
//! when idle"): what root tells the forge of it and of each update, and the
//! forge's hint.

use crate::{O_NOFOLLOW, O_NONBLOCK};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{chown, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Root's, and readable to the forge's group alone.
pub(super) const DIRECTORY: &str = "/run/td-restart";
pub(super) const STATE: &str = "/run/td-restart/state";
/// How far the last update is, for whoever asks the forge.
pub(super) const UPDATE: &str = "/run/td-restart/update";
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
        write(self.state, group, format_args!("{word} {job} {at}\n"))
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

/// `text` as the whole of the file, for root and this group alone.
fn write(path: &Path, group: u32, text: std::fmt::Arguments<'_>) -> io::Result<()> {
    let next = path.with_extension("next");
    remove(&next)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&next)?;
    file.write_fmt(text)?;
    chown(&next, None, Some(group))?;
    file.set_permissions(Permissions::from_mode(0o640))?;
    fs::rename(next, path)
}

/// Each phase a job's status names, and the forge's word for it.
const STEPS: &[(&str, &str)] = &[
    ("queued update", "queued"),
    ("queued source-update", "queued"),
    ("queued rollback", "queued"),
    ("downloading signed release", "fetching"),
    ("verifying signed release", "fetching"),
    ("fetching main", "fetching"),
    ("building", "building"),
    ("installing", "installing"),
    ("installed", "installed"),
    ("installed, restart cancelled", "installed"),
    ("installed, restarts when no full check runs", "waiting"),
    ("reboot requested", "restarting"),
    ("rolling back", "rolling-back"),
    ("rolled back", "rolled-back"),
    ("failed", "failed"),
];
/// The phase of a job that a service before this one ran.
pub(super) const STOPPED: &str = "not running after service restart";

fn step(text: &str) -> Option<&'static str> {
    let phase = text.lines().next()?.split_once(": ")?.1;
    let (_, word) = STEPS.iter().find(|(name, _)| *name == phase)?;
    Some(word)
}

/// How far the job with this status is and its commit. Neither is taken
/// from anything but a fixed word and an object id, so no error, address or
/// path of the machine gets into the file.
fn progress(status: &str) -> (&'static str, Option<&str>) {
    let commit = |id: &&str| {
        let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        matches!(id.len(), 40 | 64) && id.bytes().all(hex)
    };
    // A failed job's own lines come last, after the error.
    let mut named = status.lines().rev();
    let commit = named
        .find_map(|line| line.strip_prefix("commit "))
        .filter(commit);
    let (first, rest) = status.split_once('\n').unwrap_or((status, ""));
    let stopped = first.ends_with(STOPPED);
    // One line of advice stands before the status it had.
    let text = match rest.split_once('\n') {
        Some((_, before)) if stopped => before,
        _ => status,
    };
    let word = step(text).unwrap_or("unknown");
    let before = || text.split_once("\nPrior state: ").and_then(|t| step(t.1));
    let word = match word {
        "failed" => match before() {
            Some("installed" | "waiting" | "restarting" | "rolled-back") => "restart-failed",
            _ => word,
        },
        "queued" | "fetching" | "building" | "installing" | "rolling-back" if stopped => {
            "interrupted"
        }
        // The system it names is in place, and has booted if that worked.
        "waiting" | "restarting" if stopped && commit.is_none() => "rolled-back",
        "waiting" | "restarting" if stopped => "installed",
        _ => word,
    };
    (word, commit)
}

/// Tell the forge how far `job` is, from its status.
pub(super) fn show(path: &Path, job: u64, status: &str, group: u32) -> io::Result<()> {
    let (word, commit) = progress(status);
    let commit = commit.unwrap_or("-");
    write(path, group, format_args!("{job} {word} {commit}\n"))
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

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn the_update_file_has_a_word_and_a_commit_and_nothing_else_of_the_job() {
        let scratch = TempDir::new("restart-update").unwrap();
        let path = scratch.path().join("update");
        let (_, group) = me(scratch.path());
        let line = |status: &str| {
            show(&path, 7, status, group).unwrap();
            fs::read_to_string(&path).unwrap()
        };
        let of = |phase: &str| format!("job 7: {phase}\ncommit {COMMIT}\nreboot no\n");
        for (phase, word) in [
            ("queued source-update", "queued"),
            ("building", "building"),
            ("installed", "installed"),
            ("installed, restart cancelled", "installed"),
            ("installed, restarts when no full check runs", "waiting"),
            ("reboot requested", "restarting"),
            ("some new phase", "unknown"),
        ] {
            assert_eq!(line(&of(phase)), format!("7 {word} {COMMIT}\n"));
        }
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o640);
        let fetching = "job 7: fetching main\nhttps://user@forge.example/td.git\n";
        assert_eq!(line(fetching), "7 fetching -\n");
        let rolled = "job 7: rolled back\ncurrent aa\nprevious bb\nreboot true\n";
        assert_eq!(line(rolled), "7 rolled-back -\n");
        // What failed says no more than that, and whether it is installed.
        let failed = |before: &str| {
            let error = "cannot open /var/lib/x of 10.0.0.1";
            line(&format!("job 7: failed\n{error}\nPrior state: {before}\n"))
        };
        assert_eq!(failed(&of("building")), format!("7 failed {COMMIT}\n"));
        assert_eq!(failed(fetching), "7 failed -\n");
        assert_eq!(
            failed(&of("installed")),
            format!("7 restart-failed {COMMIT}\n")
        );
        assert_eq!(
            line("job 7: failed\nstart update worker: x\n"),
            "7 failed -\n"
        );
        // A commit is an object id or none.
        for commit in [
            "",
            "/etc/passwd",
            "HEAD",
            &COMMIT[1..],
            &COMMIT.to_uppercase(),
        ] {
            let text = format!("job 7: building\ncommit {commit}\n");
            assert_eq!(line(&text), "7 building -\n", "{commit}");
        }
        assert_eq!(line(""), "7 unknown -\n");
    }

    #[test]
    fn a_job_of_a_service_before_this_one_is_not_shown_as_under_way() {
        let of = |phase: &str, detail: &str| {
            let before = format!("job 7: {phase}\n{detail}\n");
            let text = super::super::recovered_status(7, &before);
            let (word, commit) = progress(&text);
            (word, commit.map(str::to_owned))
        };
        let commit = format!("commit {COMMIT}");
        for (phase, word) in [
            ("queued source-update", "interrupted"),
            ("building", "interrupted"),
            ("installing", "interrupted"),
            ("installed", "installed"),
            ("installed, restarts when no full check runs", "installed"),
            ("reboot requested", "installed"),
            ("failed", "failed"),
        ] {
            let told = of(phase, &commit);
            assert_eq!(told, (word, Some(COMMIT.to_owned())), "{phase}");
        }
        assert_eq!(of("reboot requested", "current aa"), ("rolled-back", None));
        let prior = format!("no lease\nPrior state: job 7: installed\n{commit}");
        assert_eq!(of("failed", &prior).0, "restart-failed");
    }

    /// A phase that the service gains has a word here too.
    #[test]
    fn every_recorded_phase_has_its_word() {
        let source = include_str!("admin.rs");
        let source = source.split_once("#[cfg(test)]\nmod ").unwrap().0;
        let mut count = 0;
        for call in source.split("record(").skip(1) {
            let mut args = call.splitn(3, ',').map(str::trim);
            let (_, Some(phase)) = (args.next(), args.next()) else {
                continue;
            };
            // One with a comma in it is cut there.
            let Some(phase) = phase.strip_prefix('"') else {
                continue;
            };
            let known = |(name, _): &(&str, &str)| match phase.strip_suffix('"') {
                Some(whole) => *name == whole,
                None => name.starts_with(phase),
            };
            assert!(STEPS.iter().any(known), "{phase}");
            count += 1;
        }
        assert!(count >= 14, "{count}");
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
