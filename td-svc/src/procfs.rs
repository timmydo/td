//! The `/proc` layer: process identity and process-group/session membership.
//!
//! DESIGN.md I3 — liveness is read from here, never inferred from an exit
//! status. `kill -0` answers through an exit code, so a spawn failure, an
//! ENOENT, or a rejected argv is indistinguishable from ESRCH; a liveness test
//! whose failure mode is "not running" would declare a live service dead and
//! let the teardown unmount underneath it. Reading `/proc` fails CLOSED: an
//! unreadable `/proc` is an error, not an emptiness.

use std::io;

const PROC: &str = "/proc";

/// Numeric procfs paths never need dynamically allocated storage.
fn open_path(args: std::fmt::Arguments<'_>) -> Option<std::fs::File> {
    use std::io::Write;
    let mut path = [0u8; 64];
    let mut writer = io::Cursor::new(path.as_mut_slice());
    writer.write_fmt(args).ok()?;
    let size = usize::try_from(writer.position()).ok()?;
    std::fs::File::open(std::str::from_utf8(path.get(..size)?).ok()?).ok()
}

pub fn directory(pid: i32) -> Option<std::fs::File> {
    (pid > 1).then(|| open_path(format_args!("/proc/{pid}")))?
}

fn parent(directory: &std::fs::File) -> Option<i32> {
    use std::{io::Read, os::fd::AsRawFd};
    let mut stat = open_path(format_args!("/proc/self/fd/{}/stat", directory.as_raw_fd()))?;
    // Read the whole bounded stat, including a comm with spaces or ')'.
    let mut data = [0u8; 2048];
    let mut filled = 0;
    loop {
        let tail = data.get_mut(filled..).filter(|tail| !tail.is_empty())?;
        let n = stat.read(tail).ok()?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    let stat = data.get(..filled)?;
    parent_pid(stat)
}

/// Each parent is pinned before the child's parent is checked again.
pub fn includes(leader: &std::fs::File, pid: i32, inode: u64) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(mut member) = directory(pid) else {
        return false;
    };
    if member.metadata().ok().is_none_or(|m| m.ino() != inode) {
        return false;
    }
    let Ok(expected) = leader.metadata() else {
        return false;
    };
    for _ in 0..128 {
        if member
            .metadata()
            .is_ok_and(|m| (m.dev(), m.ino()) == (expected.dev(), expected.ino()))
        {
            return true;
        }
        let Some(ppid) = parent(&member) else {
            return false;
        };
        let Some(next) = directory(ppid) else {
            return false;
        };
        if parent(&member) != Some(ppid) {
            return false;
        }
        member = next;
    }
    false
}

/// Is `/proc` mounted at all?
///
/// `stat_of` answers `Ok(None)` for "that process is gone", and an ABSENT
/// `/proc` produces the same ENOENT as a reaped pid. Callers that must not
/// mistake "cannot ask" for "the answer is no" check this first.
pub(crate) fn is_mounted() -> bool {
    std::path::Path::new(PROC).is_dir()
}

/// `ESRCH`. `/proc/<pid>/stat` is a seq_file: if the process exits between the
/// `open` and the `read`, the READ fails with ESRCH rather than the open
/// failing with ENOENT. std maps errno 3 to no named `ErrorKind`, so it arrives
/// as `Uncategorized` and matching on `NotFound` alone misses it — precisely
/// during a teardown, when processes exit fastest and the scan runs most.
const ESRCH: i32 = 3;

pub use td_svc_model::process::{matches, Containment, Stat};
use td_svc_model::process::{parent_pid, parse_stat};

/// Does this error mean "that process is gone"? ENOENT from the open and ESRCH
/// from the read are the two ways the kernel says so; everything else (EACCES,
/// EIO, a `/proc` that is not mounted) is a fault and must propagate.
fn is_gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(ESRCH)
}

/// Read one process's stat. `Ok(None)` means the process is gone, which is a
/// normal answer; any other failure is an error, never an absence.
pub fn stat_of(pid: i32) -> io::Result<Option<Stat>> {
    let path = format!("{PROC}/{pid}/stat");
    match std::fs::read_to_string(&path) {
        Ok(text) => match parse_stat(&text) {
            Some(stat) => Ok(Some(stat)),
            // A stat we cannot parse is NOT "gone": reporting it as absent
            // would be the fail-open shape I3 exists to forbid.
            None => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{path}: unparseable"),
            )),
        },
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Every numeric entry under `/proc`, i.e. every live pid.
fn pids() -> io::Result<Vec<i32>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(PROC)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Ok(pid) = name.parse::<i32>() {
            out.push(pid);
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// What one scan of `/proc` found, and what it could not read.
///
/// The two are reported separately because the scan's callers want opposite
/// things from a failure. *Signalling* wants best effort: one unreadable
/// stranger must not stop td-svc TERMing the eight processes it read.
/// *Liveness* (I4, "is this containment empty?") must fail closed: a scan that
/// silently dropped what it could not read would report empty while a service
/// was still running, and the teardown would unmount underneath it. Collapsing
/// either into the other gives one of those two answers wrongly.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub pids: Vec<i32>,
    /// One per `/proc` entry that could not be classified. Non-empty means the
    /// scan is INCOMPLETE, whatever `pids` holds.
    pub errors: Vec<String>,
}

impl Scan {
    /// Is the containment provably empty? Only when nothing was found AND
    /// nothing was unreadable — an incomplete scan proves nothing.
    pub fn proven_empty(&self) -> bool {
        self.pids.is_empty() && self.errors.is_empty()
    }
}

/// Every pid inside a containment.
///
/// `self_pid` is excluded: td-svc must never signal itself, and a service it
/// did not `setsid()` shares td-svc's own session — so a `Session` query that
/// happened to name it would otherwise return the supervisor.
///
/// Failing to list `/proc` at all is still an `Err`: there is no partial answer
/// to report, and an empty one would be a lie.
pub fn members(mode: Containment, self_pid: i32) -> io::Result<Scan> {
    let mut scan = Scan::default();
    for pid in pids()? {
        if pid == self_pid {
            continue;
        }
        match stat_of(pid) {
            // A process that exits mid-scan is not an error — it is the answer
            // we wanted.
            Ok(None) => {}
            Ok(Some(stat)) => {
                if matches(mode, pid, &stat) {
                    scan.pids.push(pid);
                }
            }
            Err(e) => scan.errors.push(format!("{PROC}/{pid}: {e}")),
        }
    }
    Ok(scan)
}

/// Is this the same process we started, or a pid the kernel recycled?
/// Compares the boot-relative start time, which a new process cannot share.
/// Guards the delayed KILL: `stop-timeout` after a TERM, the pid may belong to
/// something else entirely.
pub fn is_same_process(pid: i32, starttime: u64) -> io::Result<bool> {
    Ok(matches!(stat_of(pid)?, Some(stat) if stat.starttime == starttime))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ESRCH is how `/proc` reports a process that exited between the open and
    /// the read. std gives errno 3 no named `ErrorKind`, so a `NotFound`-only
    /// test misses it and the teardown scan errors out exactly when processes
    /// are exiting fastest.
    #[test]
    fn a_vanished_process_is_recognised_from_either_errno() {
        assert!(is_gone(&io::Error::from_raw_os_error(ESRCH)));
        assert!(is_gone(&io::Error::from_raw_os_error(2))); // ENOENT
        assert_ne!(
            io::Error::from_raw_os_error(ESRCH).kind(),
            io::ErrorKind::NotFound,
            "if std ever maps ESRCH to NotFound this test is the place to notice"
        );
    }

    /// The faults that must NOT be read as an absence: an unreadable `/proc`
    /// entry is a reason to stop, not a reason to believe nothing is running.
    #[test]
    fn a_permission_or_io_error_is_not_an_absence() {
        assert!(!is_gone(&io::Error::from_raw_os_error(13))); // EACCES
        assert!(!is_gone(&io::Error::from_raw_os_error(5))); // EIO
    }

    /// A pid does not identify a process. The KILL that follows a TERM fires
    /// `stop-timeout` later, and in that window the target can die, be reaped,
    /// and have its pid recycled — so the KILL checks field 22 first. Run
    /// against this process, whose real starttime is readable.
    #[test]
    fn a_recycled_pid_is_not_the_same_process() {
        let me = std::process::id() as i32;
        let Some(stat) = stat_of(me).unwrap() else {
            return; // no /proc in this sandbox; the recipe leg covers it
        };
        assert!(is_same_process(me, stat.starttime).unwrap());
        assert!(
            !is_same_process(me, stat.starttime.wrapping_add(1)).unwrap(),
            "a different start time is a different process, whatever the pid"
        );
    }
}
