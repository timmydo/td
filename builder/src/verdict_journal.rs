//! The pass journals `--resume` reads: a directory holding one file per
//! key, each a line per gate or preflight command that passed under it.
//! The gates' is the worktree's, keyed by content; the cargo preflights'
//! is the host's, keyed by toolchain, each line naming the tree it passed
//! on (affected.rs, `shared_preflight_passes`). Host-only (engine_set.rs):
//! `gate-run` and `affected-checks` keep them, and no build reads them.
//!
//! For the gates a line is a proof only until it is asked again: whatever
//! runs is first forgotten under every key, so a rerun that fails or is
//! stopped leaves nothing to resume. The preflights instead append a
//! `fail` line for their tree before a command runs and again if it reds,
//! which no earlier pass outweighs (`shared_preflight_passes`). Losing a
//! line costs a rerun, never a wrong skip. Every access holds a lock,
//! within the process for parallel gates and across processes, since a
//! forget or a trim is a read, filter and rename that a concurrent one
//! could undo; a run holds a second lock, in its worktree, for its whole
//! cycle (`hold_run`).

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

static IN_PROCESS: Mutex<()> = Mutex::new(());

const LOCK: &str = ".lock";
const RUN: &str = ".run";
const DB_TESTS: &str = ".td-db-server.lock";

pub(crate) struct Journal {
    dir: PathBuf,
}

impl Journal {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Journal { dir }
    }

    /// An exclusive lock on `name` in the journal directory, made if need
    /// be. None when either cannot be had.
    fn flock(&self, name: &str) -> Option<File> {
        std::fs::create_dir_all(&self.dir).ok()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(name))
            .ok()?;
        file.lock().ok().map(|()| file)
    }

    /// Run `f` holding both locks, telling it whether it does. A caller
    /// without the file lock must fail safe: read nothing, record nothing,
    /// and forget by removing whole files, since a rewrite from a stale read
    /// could put back a line a concurrent forget removed.
    fn locked<T>(&self, f: impl FnOnce(bool) -> T) -> T {
        let _held = IN_PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
        let flock = self.flock(LOCK);
        f(flock.is_some())
    }

    /// Hold the journal for a whole run's forget, run and record cycle: a
    /// second run in the same worktree waits here, so it cannot forget a
    /// line between another's forget and record and have the other's pass
    /// outlive its own failure. None when the lock cannot be taken; the run
    /// then neither reuses nor records.
    pub(crate) fn hold_run(&self) -> Option<File> {
        self.hold_exclusive(RUN, || {
            eprintln!(
                "waiting for another run in this worktree to release {}",
                self.dir.display()
            )
        })
        .ok()
    }

    /// One server test command across all toolchain keys in the shared journal.
    pub(crate) fn hold_db_tests(&self, waiting: impl FnOnce()) -> std::io::Result<File> {
        self.hold_exclusive(DB_TESTS, waiting)
    }

    fn hold_exclusive(&self, name: &str, waiting: impl FnOnce()) -> std::io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(&self.dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(crate::nar::O_NOFOLLOW | crate::sys::O_NONBLOCK as i32)
            .open(self.dir.join(name))?;
        if !file.metadata()?.is_file() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                waiting();
                file.lock()?;
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        Ok(file)
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }

    /// What passed under `key`.
    pub(crate) fn read(&self, key: &str) -> HashSet<String> {
        self.locked(|held| {
            if !held {
                return HashSet::new();
            }
            std::fs::read_to_string(self.path(key))
                .map(|t| t.lines().map(str::to_string).collect())
                .unwrap_or_default()
        })
    }

    /// What passed under `key`, oldest first, as recorded.
    pub(crate) fn read_lines(&self, key: &str) -> Vec<String> {
        self.locked(|held| {
            if !held {
                return Vec::new();
            }
            std::fs::read_to_string(self.path(key))
                .map(|t| t.lines().map(str::to_string).collect())
                .unwrap_or_default()
        })
    }

    /// Record that `line` passed under `key` (best-effort: journaling never
    /// changes a verdict). A line that is empty or spans lines is not
    /// recorded, since it would read back as something else.
    pub(crate) fn record(&self, key: &str, line: &str) {
        self.record_bounded(key, &[line.to_string()], None);
    }

    /// Append `lines` under `key` in one hold, and once the file is over
    /// twice `keep` bytes rewrite it to the newest lines within `keep`, so a
    /// journal every worktree appends to stays small without a read per
    /// append. Trimming drops only the oldest lines. Lines that are empty or
    /// span lines are skipped, as in `record`.
    pub(crate) fn record_bounded(&self, key: &str, lines: &[String], keep: Option<u64>) {
        let text: String = lines
            .iter()
            .filter(|line| !line.is_empty() && !line.contains('\n'))
            .map(|line| format!("{line}\n"))
            .collect();
        if text.is_empty() {
            return;
        }
        self.locked(|held| {
            if !held {
                return;
            }
            let path = self.path(key);
            let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) else {
                return;
            };
            let _ = f.write_all(text.as_bytes());
            let Some(keep) = keep else {
                return;
            };
            if f.metadata()
                .map_or(true, |m| m.len() <= keep.saturating_mul(2))
            {
                return;
            }
            drop(f);
            self.sweep_temporaries();
            let Ok(text) = std::fs::read_to_string(&path) else {
                return;
            };
            let mut size = 0u64;
            let mut newest: Vec<&str> = text
                .lines()
                .rev()
                .take_while(|line| {
                    size = size.saturating_add(line.len() as u64 + 1);
                    size <= keep
                })
                .collect();
            newest.reverse();
            let kept: String = newest.iter().map(|l| format!("{l}\n")).collect();
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            let written = File::create(&tmp)
                .and_then(|mut f| f.write_all(kept.as_bytes()))
                .and_then(|()| std::fs::rename(&tmp, &path));
            if written.is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::remove_file(&path);
            }
        });
    }

    /// Remove the rewrite temporaries a killed process left. Only under the
    /// file lock, which every rewrite holds while its temporary exists.
    fn sweep_temporaries(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Remove `line` under every key, before it runs. A journal that cannot
    /// be rewritten, or any holding the line when the lock could not be
    /// taken, is removed whole, so a stale pass cannot outlive a forget.
    pub(crate) fn forget(&self, line: &str) {
        self.locked(|held| {
            let Ok(entries) = std::fs::read_dir(&self.dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name == LOCK || name == RUN || name == DB_TESTS || name.ends_with(".tmp") {
                    continue;
                }
                forget_in(&path, line, held);
            }
        });
    }
}

fn forget_in(path: &Path, line: &str, held: bool) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    if !text.lines().any(|l| l == line) {
        return;
    }
    if !held {
        let _ = std::fs::remove_file(path);
        return;
    }
    let kept: String = text
        .lines()
        .filter(|l| *l != line)
        .map(|l| format!("{l}\n"))
        .collect();
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = File::create(&tmp)
        .and_then(|mut f| f.write_all(kept.as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> crate::test_temp::TempDir {
        crate::test_temp::TempDir::new(&format!("td-verdict-journal-{name}")).unwrap()
    }

    #[test]
    fn a_forget_reaches_every_key_and_keeps_the_rest() {
        let d = dir("forget");
        std::fs::remove_dir(d.path()).unwrap();
        let j = Journal::new(d.to_path_buf());
        assert!(!d.exists());
        assert!(j.read("k1").is_empty(), "nothing before the directory");
        j.record("k1", "a");
        j.record("k1", "b");
        j.record("k2", "a");
        j.record("k2", "two\nlines");
        j.record("k2", "");
        assert_eq!(j.read("k2").len(), 1, "only whole single lines record");
        j.forget("a");
        assert_eq!(j.read("k1"), HashSet::from(["b".to_string()]));
        assert!(j.read("k2").is_empty());
        j.forget("absent");
        assert_eq!(j.read("k1").len(), 1);
        let names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Without the file lock a forget cannot trust its read, so it removes
    /// any journal holding the line rather than rewriting it.
    #[test]
    fn an_unlocked_forget_removes_the_whole_journal() {
        let d = dir("unlocked");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("k1"), "a\nb\n").unwrap();
        std::fs::write(d.join("k2"), "b\n").unwrap();
        forget_in(&d.join("k1"), "a", false);
        forget_in(&d.join("k2"), "a", false);
        assert!(!d.join("k1").exists(), "held the line: removed");
        assert!(d.join("k2").exists(), "did not: kept");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A bounded journal reads back in order and keeps only its newest
    /// lines once it holds twice the bound, sweeping what a killed rewrite
    /// left as it trims.
    #[test]
    fn a_bounded_record_keeps_the_newest_lines_in_order() {
        let d = dir("bounded");
        let j = Journal::new(d.to_path_buf());
        // Each line is 7 bytes: a bound of 14 keeps two.
        std::fs::create_dir_all(d.path()).unwrap();
        std::fs::write(d.join("k.99999.tmp"), "left by a killed rewrite").unwrap();
        for n in 0..4 {
            j.record_bounded("k", &[format!("line {n}")], Some(14));
        }
        assert_eq!(j.read_lines("k").len(), 4, "not trimmed at twice the bound");
        j.record_bounded("k", &["line 4".to_string(), String::new()], Some(14));
        assert_eq!(j.read_lines("k"), ["line 3", "line 4"]);
        j.record("k", "line 5");
        assert_eq!(j.read_lines("k"), ["line 3", "line 4", "line 5"]);
        let names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    }

    /// A second run's hold waits for the first's to drop.
    #[test]
    fn a_run_hold_is_exclusive_across_handles() {
        let d = dir("hold");
        let j = Journal::new(d.to_path_buf());
        let first = j.hold_run().unwrap();
        let probe = OpenOptions::new().write(true).open(d.join(RUN)).unwrap();
        assert!(matches!(
            probe.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        // Not instantly: a sibling test's spawn can hold a fork-duplicated
        // copy of this descriptor until it execs.
        assert!(crate::sandbox::retry_briefly(
            || probe.try_lock().is_ok(),
            |ok| *ok
        ));
        let _ = std::fs::remove_dir_all(&d);
    }
}
