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
fn open_path(args: std::fmt::Arguments<'_>) -> io::Result<std::fs::File> {
    let mut path = [0; 256];
    let path = td_alloc::format_into(&mut path, args).map_err(|_| io::ErrorKind::InvalidInput)?;
    std::fs::File::open(path)
}

pub fn directory(pid: i32) -> Option<std::fs::File> {
    (pid > 1).then(|| open_path(format_args!("/proc/{pid}")).ok())?
}

fn parent(directory: &std::fs::File) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let stat = open_path(format_args!("/proc/self/fd/{}/stat", directory.as_raw_fd())).ok()?;
    parent_pid(crate::oom::read_whole(stat, &mut [0; STAT_BYTES]).ok()?)
}

// Include the whole comm, even one containing spaces or ')'. An overlong
// record must not turn a prefix into a valid identity.
const STAT_BYTES: usize = 2048;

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
    stat_at(PROC, pid)
}

fn stat_at(proc_root: &str, pid: i32) -> io::Result<Option<Stat>> {
    let mut data = [0; STAT_BYTES];
    match open_path(format_args!("{proc_root}/{pid}/stat"))
        .and_then(|stat| crate::oom::read_whole(stat, &mut data))
    {
        Ok(bytes) => std::str::from_utf8(bytes)
            .ok()
            .and_then(parse_stat)
            .map(Some)
            .ok_or_else(|| io::ErrorKind::InvalidData.into()),
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Liveness summary returned by [`members`]: how many matching processes were
/// found, and whether any unreadable entry prevented proving emptiness.
///
/// Liveness (I4, "is this containment empty?") must fail closed: a scan that
/// silently dropped what it could not read would report empty while a service
/// was still running, and the teardown would unmount underneath it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub count: usize,
    pub incomplete: bool,
}

impl Scan {
    pub fn proven_empty(&self) -> bool {
        self.count == 0 && !self.incomplete
    }
}

/// Stop sweeps and liveness queries need only counts.
pub fn members(mode: Containment, self_pid: i32) -> io::Result<Scan> {
    scan(PROC, mode, self_pid, None)
}

/// Append all matching targets in numeric order to caller-supplied `pids`,
/// leaving `pids` at its original length if directory reading or storage
/// admission fails.
pub fn targets(
    mode: Containment,
    self_pid: i32,
    alloc: &td_alloc::Alloc,
    pids: &mut Vec<i32>,
) -> io::Result<()> {
    targets_at(PROC, mode, self_pid, alloc, pids)
}

fn targets_at(
    proc_root: &str,
    mode: Containment,
    self_pid: i32,
    alloc: &td_alloc::Alloc,
    pids: &mut Vec<i32>,
) -> io::Result<()> {
    let start = pids.len();
    if let Err(error) = scan(proc_root, mode, self_pid, Some((alloc, pids))) {
        pids.truncate(start);
        return Err(error);
    }
    if let Some(added) = pids.get_mut(start..) {
        added.sort_unstable();
    }
    Ok(())
}

/// Exclude the supervisor even when the service shares its session.
/// Failure to list the directory invalidates the entire result.
fn scan(
    proc_root: &str,
    mode: Containment,
    self_pid: i32,
    mut targets: Option<(&td_alloc::Alloc, &mut Vec<i32>)>,
) -> io::Result<Scan> {
    let mut scan = Scan::default();
    for entry in std::fs::read_dir(proc_root)? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        match stat_at(proc_root, pid) {
            Ok(Some(stat)) if matches(mode, pid, &stat) => {
                if let Some((alloc, pids)) = &mut targets {
                    td_alloc::push_in(*alloc, pids, pid).map_err(|_| io::ErrorKind::OutOfMemory)?;
                }
                scan.count += 1;
            }
            // A process exiting mid-scan has gone.
            Ok(_) => {}
            Err(e) => {
                scan.incomplete = true;
                if targets.is_some() {
                    crate::logs::log_fmt(format_args!(
                        "scanning to signal {mode:?}: {proc_root}/{pid}: {e}"
                    ));
                }
            }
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

    fn fake_tree(size: i32) -> td_fs::TempDir {
        let dir = td_fs::TempDir::new("td-svc-proc-scan").unwrap();
        for pid in 2..2 + size {
            let process = dir.path().join(pid.to_string());
            std::fs::create_dir(&process).unwrap();
            std::fs::write(
                process.join("stat"),
                format!("{pid} (a ) b) S 1 2 3 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 123\n"),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_refused_target_scan_releases_its_prefix_and_retries() {
        let dir = fake_tree(34);
        let proc_root = dir.path().to_str().unwrap();
        let mode = Containment::Session(3);
        let expected = (3..36).collect::<Vec<i32>>();
        let mut expected_with_prefix = vec![99, 100];
        expected_with_prefix.extend_from_slice(&expected);
        for allowance in 0..=34 {
            let mut pids = vec![99, 100];
            match targets_at(
                proc_root,
                mode,
                2,
                &td_alloc::Alloc::new(allowance),
                &mut pids,
            ) {
                Ok(()) => {
                    assert!(
                        allowance > 1,
                        "expected refusal even after collecting some targets"
                    );
                    assert_eq!(pids, expected_with_prefix);
                    return;
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                    assert_eq!(pids, [99, 100]);
                }
            }
            let unlimited = td_alloc::Alloc::UNLIMITED;
            let mut retry = Vec::new();
            targets_at(proc_root, mode, 2, &unlimited, &mut retry).unwrap();
            assert_eq!(retry, expected);
        }
        panic!("could not collect all targets");
    }

    #[test]
    fn an_unreadable_stranger_blocks_emptiness_but_allows_known_targets() {
        let dir = fake_tree(3);
        let proc_root = dir.path().to_str().unwrap();
        let path = dir.path().join("4/stat");
        let base = std::fs::read(&path).unwrap();
        let mut exact_limit = base.clone();
        exact_limit.resize(STAT_BYTES, b' ');
        let mut overlong = base.clone();
        overlong.resize(STAT_BYTES + 1, b' ');
        let admission = td_alloc::Alloc::UNLIMITED;
        for bad in [exact_limit, overlong, vec![0xff], b"malformed".to_vec()] {
            std::fs::write(&path, bad).unwrap();
            let mode = Containment::Session(3);
            let partial = scan(proc_root, mode, 2, None).unwrap();
            assert!(partial.incomplete);
            assert_eq!(partial.count, 1);
            let mut found = Vec::new();
            targets_at(proc_root, mode, 2, &admission, &mut found).unwrap();
            assert_eq!(found, [3]);
            assert!(!scan(proc_root, Containment::Group(9), 2, None)
                .unwrap()
                .proven_empty());
        }
        let mut max_valid = base;
        max_valid.resize(STAT_BYTES - 1, b' ');
        std::fs::write(&path, max_valid).unwrap();
        let complete = scan(proc_root, Containment::Session(3), 2, None).unwrap();
        assert!(!complete.incomplete);
        assert_eq!(complete.count, 2);
        let mut found = Vec::new();
        targets_at(
            proc_root,
            Containment::Session(3),
            2,
            &admission,
            &mut found,
        )
        .unwrap();
        assert_eq!(found, [3, 4]);
        std::fs::remove_file(path).unwrap();
        assert!(scan(proc_root, Containment::Group(9), 2, None)
            .unwrap()
            .proven_empty());
        let mut absent = vec![7];
        assert!(targets_at(
            &format!("{proc_root}/absent"),
            Containment::Session(3),
            2,
            &admission,
            &mut absent,
        )
        .is_err());
        assert_eq!(absent, [7]);
    }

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
