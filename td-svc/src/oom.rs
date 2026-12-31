//! `oom-watch` — the desktop's early OOM killer (DESIGN.md §12).
//!
//! The kernel's own OOM killer acts only once an allocation cannot be
//! met, and with swap on that can be long after the desktop has stopped
//! responding: pages go out to zram and come straight back, and every
//! task stalls on memory. This acts first, on either of two signs:
//!
//! - **Pressure**: the kernel's `full avg10` in `/proc/pressure/memory`,
//!   a moving average over about ten seconds of the time every non-idle
//!   task was stalled on memory at once, stays at or above
//!   `PRESSURE_PERCENT` for `PRESSURE_FOR` while available memory is
//!   under `SCARCE_PERCENT` of RAM. The system-wide figure also counts an
//!   application stalled at its own `memory.high`, which is the throttle
//!   working, not the machine thrashing; scarcity is what tells the two
//!   apart.
//! - **Floor**: available memory and free swap are both under
//!   `FLOOR_PERCENT` of their totals, the rule earlyoom applies, for a
//!   spike pressure has not caught up with.
//!
//! Either way it ranks what one kill would end by the anonymous and
//! shared memory plus swap that kill frees, and kills from the top. An
//! instance leaf under a workload delegation dies whole through its
//! `cgroup.kill`. Session and sandbox builders leaves hold unrelated
//! tasks. Their largest process competes alone and is killed alone,
//! through td-svc's one `kill(2)`, once its start time and leaf are
//! read back. Nothing smaller than
//! `MIN_VICTIM_PERCENT` of RAM is killed.
//! `/system`, where td-svc's own services run (the compositor, td-authd
//! and this watcher among them), and the hierarchy root, where PID 1 and
//! td-svc are, are never scanned.

use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::cgroup;
use crate::procfs;
use td_svc_model::pressure::{
    candidate_pid, full_avg10, futile_after, in_leaf, min_victim, parse_meminfo, parse_status,
    populated_leaf, settle, stat_held, Memory, Reason, Seen, Trigger, FLOOR_PERCENT, FUTILE,
    PRESSURE_FOR, PRESSURE_PERCENT, SCARCE_PERCENT,
};

pub(crate) const VERB: &str = "oom-watch";

const POLL: Duration = Duration::from_secs(1);
const MEMINFO: &str = "/proc/meminfo";
const PRESSURE: &str = "/proc/pressure/memory";
/// The roots of the delegations whose leaves are workloads.
const WORKLOADS: &[&str] = &["td-user-", "td-app-", "td-workload-", "td-runtimes"];
/// The leaf of a delegation that holds its account's own processes.
const SESSION_LEAF: &str = "session";
/// How deep under a delegation a leaf is looked for.
const DEPTH: usize = 4;
const CONTROL_BYTES: usize = 4096;
const PROC_BYTES: usize = 64 * 1024;

/// A populated leaf and what it holds.
#[derive(Debug, PartialEq)]
struct Leaf {
    path: PathBuf,
    order: usize,
    bytes: u64,
}

impl Leaf {
    fn is_shared(&self) -> bool {
        match self.path.file_name().and_then(|name| name.to_str()) {
            Some(SESSION_LEAF) => true,
            Some("builders") => self
                .path
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("td-workload-")),
            _ => false,
        }
    }
}

/// One process of a shared leaf.
#[derive(Debug, PartialEq)]
struct Process {
    pid: i32,
    starttime: u64,
    name: String,
    bytes: u64,
}

/// What one kill would end: an instance leaf whole, or a shared leaf's
/// largest process, ranked by that process alone, since that is all the
/// kill frees.
#[derive(Debug, PartialEq)]
enum Victim {
    Leaf(Leaf),
    Process { leaf: Leaf, process: Process },
}

impl Victim {
    fn bytes(&self) -> u64 {
        match self {
            Victim::Leaf(leaf) => leaf.bytes,
            Victim::Process { process, .. } => process.bytes,
        }
    }
}

/// Largest first; equal holdings keep the order found.
fn rank(victims: &mut [Victim]) {
    victims.sort_unstable_by_key(|victim| {
        let (Victim::Leaf(leaf) | Victim::Process { leaf, .. }) = victim;
        (std::cmp::Reverse(victim.bytes()), leaf.order)
    });
}

/// What the watcher has said and must not repeat every second.
#[derive(Default)]
struct Said {
    meminfo: bool,
    pressure: bool,
    futile: bool,
    nothing: bool,
}

pub(crate) fn run() -> Result<(), String> {
    say(format_args!(
        "watching; kills at {FLOOR_PERCENT}% available memory and free swap, or \
         {PRESSURE_PERCENT}% full memory pressure for {}s under {SCARCE_PERCENT}% available",
        PRESSURE_FOR.as_secs()
    ));
    // The kernel's own OOM killer must not take the watcher first.
    if let Err(e) = fs::write("/proc/self/oom_score_adj", "-1000") {
        say(format_args!(
            "/proc/self/oom_score_adj: {e}; the kernel may kill this watcher"
        ));
    }
    let epoch = Instant::now();
    let mut trigger = Trigger::default();
    let mut said = Said::default();
    let mut futile = 0u32;
    let mut scratch = Discovery::new();
    loop {
        // A read that fails under pressure is retried, never fatal: this
        // is the moment the watcher exists for.
        let memory = match read_text(Path::new(MEMINFO), &mut scratch.bytes) {
            Ok(text) => parse_meminfo(text).ok_or(None),
            Err(e) => Err(Some(e)),
        };
        let memory = match memory {
            Ok(memory) => Some(memory),
            Err(why) => {
                if !said.meminfo {
                    match why {
                        Some(e) => say(format_args!("{MEMINFO}: {e}; retrying")),
                        None => say(format_args!("{MEMINFO} is unparseable; retrying")),
                    }
                    said.meminfo = true;
                }
                None
            }
        };
        let Some(memory) = memory else {
            thread::sleep(POLL);
            continue;
        };
        said.meminfo = false;
        let full = match read_text(Path::new(PRESSURE), &mut scratch.bytes) {
            Ok(pressure) => {
                if said.pressure {
                    say(format_args!("{PRESSURE} reads again"));
                    said.pressure = false;
                }
                full_avg10(pressure)
            }
            Err(e) => {
                if !said.pressure {
                    say(format_args!("{PRESSURE}: {e}; acting on the floor alone"));
                    said.pressure = true;
                }
                None
            }
        };
        let seen = trigger.observe(epoch.elapsed(), &memory, full);
        futile = futile_after(futile, &seen);
        match seen {
            Seen::Act(reason) => {
                if futile >= FUTILE && !said.futile {
                    say(format_args!(
                        "{futile} actions without memory recovering; slowing down"
                    ));
                    said.futile = true;
                }
                let admission = td_alloc::Alloc::UNLIMITED;
                if let Err(e) = with_victims(
                    Path::new(cgroup::ROOT),
                    Path::new("/proc"),
                    &admission,
                    &mut scratch,
                    |victims| act(&reason, &memory, &mut said, victims),
                ) {
                    if e.kind() == io::ErrorKind::OutOfMemory {
                        crate::emit_err("td-svc oom-watch: insufficient storage for workload scan, no action taken\n");
                    } else {
                        say(format_args!("reading workloads: {e}"));
                    }
                }
                thread::sleep(settle(futile));
            }
            Seen::Scarce | Seen::Building => thread::sleep(POLL),
            Seen::Calm => {
                said.futile = false;
                said.nothing = false;
                thread::sleep(POLL);
            }
        }
    }
}

fn say(args: std::fmt::Arguments<'_>) {
    let mut line = [0; 8192];
    crate::emit_err(
        td_alloc::format_into(&mut line, format_args!("td-svc {VERB}: {args}\n"))
            .unwrap_or("td-svc oom-watch: diagnostic too long\n"),
    );
}

/// The last byte is a probe. Never parse the prefix of a longer file.
pub(crate) fn read_whole(mut reader: impl Read, bytes: &mut [u8]) -> io::Result<&[u8]> {
    let mut used = 0;
    while let Some(tail) = bytes.get_mut(used..).filter(|s| !s.is_empty()) {
        match reader.read(tail) {
            Ok(0) => {
                return bytes
                    .get(..used)
                    .ok_or_else(|| io::ErrorKind::InvalidData.into())
            }
            Ok(n) => used = used.saturating_add(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

fn read_text<'a>(path: &Path, bytes: &'a mut [u8]) -> io::Result<&'a str> {
    let raw = read_whole(fs::File::open(path)?, bytes)?;
    std::str::from_utf8(raw).map_err(|_| io::ErrorKind::InvalidData.into())
}

impl std::fmt::Display for Victim {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Leaf(leaf) => write!(
                out,
                "the cgroup {} ({} MiB)",
                leaf.path.display(),
                leaf.bytes >> 20
            ),
            Self::Process { leaf, process } => write!(
                out,
                "{} [{}] ({} MiB) of {}",
                process.name,
                process.pid,
                process.bytes >> 20,
                leaf.path.display()
            ),
        }
    }
}

fn act(reason: &Reason, memory: &Memory, said: &mut Said, victims: &[Victim]) {
    let mut text = [0; 128];
    let why = match reason {
        Reason::Floor => td_alloc::format_into(
            &mut text,
            format_args!("available memory and free swap under {FLOOR_PERCENT}%"),
        ),
        Reason::Pressure(full) => td_alloc::format_into(
            &mut text,
            format_args!(
                "full memory pressure {full}% for {}s with under {SCARCE_PERCENT}% available",
                PRESSURE_FOR.as_secs()
            ),
        ),
    }
    .unwrap_or("memory pressure");
    let floor = min_victim(memory);
    for victim in victims.iter().take_while(|victim| victim.bytes() >= floor) {
        let done = match victim {
            Victim::Leaf(leaf) => {
                let mut path = [0; 4096];
                child(&leaf.path, "cgroup.kill".as_ref(), &mut path)
                    .and_then(|file| cgroup::write_control(file, "1"))
                    .map_err(|e| crate::logs::said(format_args!("{e}")))
            }
            Victim::Process { process, .. } => kill(process),
        };
        match done {
            Ok(()) => {
                let verb = match victim {
                    Victim::Leaf(_) => "killed",
                    Victim::Process { .. } => "sent SIGKILL to",
                };
                say(format_args!("{why}; {verb} {victim}"));
                said.nothing = false;
                return;
            }
            // Its memory is already freed: settle rather than kill another.
            Err(e) if e == EXITED => {
                say(format_args!("{why}; {victim} exited before the signal"));
                said.nothing = false;
                return;
            }
            Err(e) => say(format_args!("could not kill {victim}: {e}")),
        }
    }
    if !said.nothing {
        say(format_args!(
            "{why}; nothing it may kill holds {} MiB or more",
            floor >> 20
        ));
        said.nothing = true;
    }
}

struct Discovery {
    bytes: [u8; PROC_BYTES + 1],
    leaves: Vec<Leaf>,
    victims: Vec<Victim>,
}

impl Discovery {
    fn new() -> Self {
        Self {
            bytes: [0; PROC_BYTES + 1],
            leaves: Vec::new(),
            victims: Vec::new(),
        }
    }
}

fn storage(_: td_alloc::Error) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

/// Publish only a complete ranking. The vectors may keep spare capacity,
/// but a failed scan must retain neither its candidates nor their names.
fn with_victims(
    root: &Path,
    proc_root: &Path,
    admission: &td_alloc::Alloc,
    scratch: &mut Discovery,
    visit: impl FnOnce(&[Victim]),
) -> io::Result<()> {
    let result = discover(root, proc_root, admission, scratch);
    if result.is_ok() {
        rank(&mut scratch.victims);
        visit(&scratch.victims);
    }
    scratch.leaves.clear();
    scratch.victims.clear();
    result
}

fn discover(
    root: &Path,
    proc_root: &Path,
    admission: &td_alloc::Alloc,
    scratch: &mut Discovery,
) -> io::Result<()> {
    let mut walk = Walk {
        admission,
        out: &mut scratch.leaves,
        bytes: &mut scratch.bytes,
        skipped: 0,
    };
    walk.workload_leaves(root)?;
    if walk.skipped > 0 {
        say(format_args!(
            "{} workload cgroups could not be read and were passed over",
            walk.skipped
        ));
    }
    for leaf in scratch.leaves.drain(..) {
        let victim = if leaf.is_shared() {
            let mut unread = 0;
            let found = largest_process(
                root,
                &leaf.path,
                admission,
                &mut Proc {
                    root: proc_root,
                    bytes: &mut scratch.bytes,
                },
                &mut unread,
            );
            if unread > 0 {
                say(format_args!("{unread} shared processes could not be read"));
            }
            match found {
                Ok(Some(process)) => Victim::Process { leaf, process },
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
                Err(e) => {
                    say(format_args!("reading {}: {e}", leaf.path.display()));
                    continue;
                }
            }
        } else {
            Victim::Leaf(leaf)
        };
        td_alloc::push_in(admission, &mut scratch.victims, victim).map_err(storage)?;
    }
    Ok(())
}

/// Build the exact Unix path in caller storage. Linux includes the
/// trailing NUL in its 4096-byte path limit.
fn child<'a>(dir: &Path, name: &std::ffi::OsStr, buf: &'a mut [u8]) -> io::Result<&'a Path> {
    let len = buf.len();
    let mut tail = &mut *buf;
    tail.write_all(dir.as_os_str().as_bytes())?;
    tail.write_all(b"/")?;
    tail.write_all(name.as_bytes())?;
    let used = len - tail.len();
    let bytes = buf.get(..used).ok_or(io::ErrorKind::InvalidInput)?;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}

struct Walk<'a> {
    admission: &'a td_alloc::Alloc,
    out: &'a mut Vec<Leaf>,
    bytes: &'a mut [u8],
    skipped: u32,
}

impl Walk<'_> {
    fn workload_leaves(&mut self, root: &Path) -> io::Result<()> {
        let mut path = [0; 4096];
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|s| WORKLOADS.iter().any(|w| s.starts_with(w)))
                && entry.file_type()?.is_dir()
            {
                self.leaves(child(root, &name, &mut path)?, DEPTH)?;
            }
        }
        Ok(())
    }

    fn leaves(&mut self, dir: &Path, depth: usize) -> io::Result<()> {
        if let Err(e) = self.leaf(dir, depth) {
            if e.kind() == io::ErrorKind::OutOfMemory {
                return Err(e);
            }
            self.skipped = self.skipped.saturating_add(1);
        }
        Ok(())
    }

    fn leaf(&mut self, dir: &Path, depth: usize) -> io::Result<()> {
        let mut path = [0; 4096];
        let mut children = false;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                children = true;
                match depth.checked_sub(1) {
                    Some(below) => {
                        self.leaves(child(dir, &entry.file_name(), &mut path)?, below)?
                    }
                    None => self.skipped = self.skipped.saturating_add(1),
                }
            }
        }
        if children {
            return Ok(());
        }
        let controls = self
            .bytes
            .get_mut(..CONTROL_BYTES + 1)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let events = read_text(child(dir, "cgroup.events".as_ref(), &mut path)?, controls)?;
        if !populated_leaf(events) {
            return Ok(());
        }
        let swapped = match read_text(
            child(dir, "memory.swap.current".as_ref(), &mut path)?,
            controls,
        ) {
            Ok(text) => text
                .trim()
                .parse::<u64>()
                .map_err(|_| io::ErrorKind::InvalidData)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        let stat = read_text(child(dir, "memory.stat".as_ref(), &mut path)?, self.bytes)?;
        let held = stat_held(stat).ok_or(io::ErrorKind::InvalidData)?;
        let name =
            td_alloc::copy_vec(self.admission, dir.as_os_str().as_bytes()).map_err(storage)?;
        let leaf = Leaf {
            path: PathBuf::from(std::ffi::OsString::from_vec(name)),
            bytes: held.saturating_add(swapped),
            order: self.out.len(),
        };
        td_alloc::push_in(self.admission, self.out, leaf).map_err(storage)
    }
}

/// Accept only complete pid lines. The 32-byte scratch is
/// ample for a decimal i32. A long line must never supply a suffix pid.
fn each_pid(mut reader: impl Read, mut visit: impl FnMut(i32) -> io::Result<()>) -> io::Result<()> {
    let mut input = [0; 8192];
    let mut line = [0; 32];
    let mut used = 0;
    loop {
        let count = match reader.read(&mut input) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
            Ok(0) if used == 0 => return Ok(()),
            Ok(0) => return Err(io::ErrorKind::InvalidData.into()),
            Ok(n) => n,
        };
        for &byte in input.get(..count).ok_or(io::ErrorKind::InvalidData)? {
            if byte == b'\n' {
                let raw = line.get(..used).ok_or(io::ErrorKind::InvalidData)?;
                let text = std::str::from_utf8(raw).map_err(|_| io::ErrorKind::InvalidData)?;
                if let Some(pid) = candidate_pid(text) {
                    visit(pid)?;
                }
                used = 0;
            } else {
                *line.get_mut(used).ok_or(io::ErrorKind::InvalidData)? = byte;
                used += 1;
            }
        }
    }
}

fn largest_process(
    root: &Path,
    leaf: &Path,
    admission: &td_alloc::Alloc,
    files: &mut Proc<'_>,
    unread: &mut u32,
) -> io::Result<Option<Process>> {
    let relative = leaf
        .strip_prefix(root)
        .ok()
        .and_then(Path::to_str)
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut name = [0; 4096 + 4];
    let membership = td_alloc::format_into(&mut name, format_args!("0::/{relative}"))
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let mut largest: Option<Process> = None;
    let file = fs::File::open(child(leaf, "cgroup.procs".as_ref(), &mut [0; 4096])?)?;
    each_pid(file, |pid| {
        match process(pid, membership, admission, files) {
            Ok(Some(found)) => {
                if largest.as_ref().is_none_or(|held| found.bytes > held.bytes) {
                    largest = Some(found);
                }
            }
            Ok(None) => {}
            Err(e) if gone(&e) => {}
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => return Err(e),
            Err(_) => *unread = unread.saturating_add(1),
        }
        Ok(())
    })?;
    Ok(largest)
}

/// One process's holding, bracketed by start time reads.
fn process(
    pid: i32,
    membership: &str,
    admission: &td_alloc::Alloc,
    files: &mut Proc<'_>,
) -> io::Result<Option<Process>> {
    let before = files.start_time(pid)?;
    if !in_leaf(files.text(pid, "cgroup")?, membership) {
        return Ok(None);
    }
    if files.text(pid, "oom_score_adj")?.trim() == "-1000" {
        return Ok(None);
    }
    let raw = files.read(pid, "status")?;
    let mut lossy = String::new();
    let status = if let Ok(valid) = std::str::from_utf8(raw) {
        valid
    } else {
        for chunk in raw.utf8_chunks() {
            td_alloc::push_str_in(admission, &mut lossy, chunk.valid()).map_err(storage)?;
            if !chunk.invalid().is_empty() {
                td_alloc::push_str_in(admission, &mut lossy, "\u{fffd}").map_err(storage)?;
            }
        }
        &lossy
    };
    let Some((held, name)) = parse_status(status) else {
        return Ok(None);
    };
    let name = td_alloc::string_in(admission, name).map_err(storage)?;
    if files.start_time(pid)? != before {
        return Ok(None);
    }
    Ok(Some(Process {
        pid,
        starttime: before,
        name,
        bytes: held,
    }))
}

struct Proc<'a> {
    root: &'a Path,
    bytes: &'a mut [u8],
}

impl Proc<'_> {
    fn start_time(&mut self, pid: i32) -> io::Result<u64> {
        td_svc_model::process::parse_stat(self.text(pid, "stat")?)
            .map(|stat| stat.starttime)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    fn text(&mut self, pid: i32, file: &str) -> io::Result<&str> {
        std::str::from_utf8(self.read(pid, file)?).map_err(|_| io::ErrorKind::InvalidData.into())
    }

    fn read(&mut self, pid: i32, file: &str) -> io::Result<&[u8]> {
        let mut name = [0; 64];
        let name = td_alloc::format_into(&mut name, format_args!("{pid}/{file}"))
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let file = fs::File::open(child(self.root, name.as_ref(), &mut [0; 4096])?)?;
        read_whole(file, self.bytes)
    }
}

/// ENOENT from the open or ESRCH from the read: the process exited.
fn gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3)
}

const EXITED: &str = "it exited before the signal";

fn kill(process: &Process) -> Result<(), String> {
    if process.pid <= 1 {
        return Err("refusing pid 1 or below".into());
    }
    // The pid was read a moment ago; it must still be that process.
    match procfs::is_same_process(process.pid, process.starttime) {
        Ok(true) => crate::supervise::send_signal(process.pid, crate::sys::SIGKILL),
        Ok(false) => Err(EXITED.into()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    fn workload_tree(count: u64) -> td_fs::TempDir {
        let root = td_fs::TempDir::new("td-svc-oom-discovery").unwrap();
        for index in 1..=count {
            let dir = root
                .path()
                .join("td-user-1000")
                .join(format!("jail-{index}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cgroup.events"), "populated 1\n").unwrap();
            fs::write(dir.join("memory.stat"), format!("anon {index}\nshmem 0\n")).unwrap();
            fs::write(dir.join("memory.swap.current"), "0\n").unwrap();
        }
        root
    }

    #[test]
    fn refused_discovery_never_acts_on_a_partial_ranking_and_can_retry() {
        let tree = workload_tree(5);
        for attempts in [2, 5] {
            let mut scratch = Discovery::new();
            if attempts == 5 {
                // Five paths fit, then adding the fifth victim fails
                // after four have already been transferred.
                scratch.leaves = Vec::with_capacity(5);
                scratch.victims = Vec::with_capacity(4);
            }
            let mut acted = Vec::new();
            let mut act = |victims: &[Victim]| {
                acted.push(victims.iter().map(Victim::bytes).collect::<Vec<_>>());
            };
            let refused = with_victims(
                tree.path(),
                tree.path(),
                &td_alloc::Alloc::new(attempts),
                &mut scratch,
                &mut act,
            );
            assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::OutOfMemory);
            assert!(scratch.leaves.is_empty() && scratch.victims.is_empty());
            let retry = td_alloc::Alloc::UNLIMITED;
            with_victims(tree.path(), tree.path(), &retry, &mut scratch, act).unwrap();
            assert_eq!(acted, [vec![5, 4, 3, 2, 1]]);
        }
    }

    #[test]
    fn shared_process_refusal_abandons_the_whole_scan() {
        let tree = workload_tree(1);
        let dir = tree.path().join("td-user-1000/session");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cgroup.events"), "populated 1\n").unwrap();
        fs::write(dir.join("memory.stat"), "anon 100000\n").unwrap();
        fs::write(dir.join("cgroup.procs"), "1\n7\n8\n").unwrap();
        for (pid, adj) in [(7, "0"), (8, "-1000")] {
            let dir = tree.path().join(pid.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(
                dir.join("stat"),
                format!("{pid} (worker) S 1 5 6 0 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22\n"),
            )
            .unwrap();
            fs::write(dir.join("cgroup"), "0::/td-user-1000/session\n").unwrap();
            fs::write(dir.join("oom_score_adj"), adj).unwrap();
            let status: &[u8] = if pid == 7 {
                b"Name:\tworker\xff\nRssAnon:\t2 kB\n"
            } else {
                b"Name:\texempt\nRssAnon:\t900 kB\n"
            };
            fs::write(dir.join("status"), status).unwrap();
        }
        // Fail each growing reservation in turn, including the lossy
        // status conversion and the owned name.
        let check = |victims: &[Victim]| {
            assert_eq!(victims.len(), 2);
            assert!(matches!(
                victims.first(),
                Some(Victim::Process { process, .. })
                    if process.pid == 7
                        && process.name == "worker\u{fffd}"
                        && process.bytes == 2048
            ));
        };
        let mut completed = false;
        for attempts in 0..32 {
            let mut scratch = Discovery::new();
            let mut published = false;
            let result = with_victims(
                tree.path(),
                tree.path(),
                &td_alloc::Alloc::new(attempts),
                &mut scratch,
                |victims| {
                    published = true;
                    check(victims);
                },
            );
            assert!(scratch.leaves.is_empty() && scratch.victims.is_empty());
            match result {
                Ok(()) => {
                    assert!(published && attempts > 1);
                    completed = true;
                    break;
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
                    assert!(!published);
                }
            }
            let retry = td_alloc::Alloc::UNLIMITED;
            with_victims(tree.path(), tree.path(), &retry, &mut scratch, |victims| {
                published = true;
                check(victims);
            })
            .unwrap();
            assert!(published);
        }
        assert!(completed, "no complete scan");
    }

    #[test]
    fn file_reads_never_accept_a_long_or_failed_prefix() {
        struct Failed;
        impl Read for Failed {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::OutOfMemory.into())
            }
        }
        let mut buf = [0; 8];
        let prefix = &b"anon 1\n"[..];
        assert_eq!(read_whole(prefix, &mut buf).unwrap(), prefix);
        assert_eq!(
            read_whole(&b"anon 1\n2"[..], &mut buf).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_whole(prefix.chain(Failed), &mut buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::OutOfMemory
        );
    }

    #[test]
    fn pids_can_span_reads_but_must_have_complete_lines() {
        let mut pids = Vec::new();
        let mut visit = |pid| {
            pids.push(pid);
            Ok(())
        };
        each_pid((&b"1\n4"[..]).chain(&b"2\n"[..]), &mut visit).unwrap();
        assert!(each_pid(&b"17"[..], &mut visit).is_err());
        assert!(each_pid(&b"000000000000000000000000000000007\n"[..], &mut visit).is_err());
        assert_eq!(pids, [42]);
    }

    #[test]
    fn ties_keep_discovery_order() {
        let leaf = |order| {
            Victim::Leaf(Leaf {
                order,
                path: PathBuf::new(),
                bytes: 3,
            })
        };
        let mut victims = [leaf(1), leaf(0)];
        rank(&mut victims);
        assert_eq!(victims, [leaf(0), leaf(1)]);
    }

    #[test]
    fn victims_rank_by_what_their_kill_frees() {
        let leaf = |path: &str, bytes| Leaf {
            path: PathBuf::from(path),
            order: 0,
            bytes,
        };
        // A session's largest process ranks by itself, not by its leaf.
        let mut victims = vec![
            Victim::Leaf(leaf("/c/td-app-1/7", 10)),
            Victim::Process {
                leaf: leaf("/c/td-user-1000/session", 300),
                process: Process {
                    pid: 7,
                    starttime: 1,
                    name: "rustc".into(),
                    bytes: 20,
                },
            },
            Victim::Leaf(leaf("/c/td-app-2/9", 30)),
        ];
        rank(&mut victims);
        let order: Vec<u64> = victims.iter().map(Victim::bytes).collect();
        assert_eq!(order, [30, 20, 10]);
        assert!(leaf("/c/td-user-1000/session", 1).is_shared());
        assert!(leaf("/c/td-app-65536/session", 1).is_shared());
        assert!(leaf("/c/td-workload-98304/builders", 1).is_shared());
        assert!(!leaf("/c/td-workload-98304/builders-1", 1).is_shared());
        assert!(!leaf("/c/td-app-65536/builders", 1).is_shared());
        assert!(!leaf("/c/td-app-65536/sessions", 1).is_shared());
    }

    #[test]
    fn leaves_are_populated_workloads_and_never_system() {
        let root = td_fs::TempDir::new("td-svc-oom").unwrap();
        let base = root.path();
        let make = |rel: &str, procs: &str, anon: u64, swapped: u64| {
            let dir = base.join(rel);
            fs::create_dir_all(&dir).unwrap();
            let populated = u8::from(!procs.is_empty());
            fs::write(
                dir.join("cgroup.events"),
                format!("populated {populated}\nfrozen 0\n"),
            )
            .unwrap();
            fs::write(dir.join("memory.stat"), format!("anon {anon}\nshmem 0\n")).unwrap();
            fs::write(dir.join("memory.swap.current"), format!("{swapped}\n")).unwrap();
        };
        make("system/wayland", "10\n", 999_999_999, 0);
        make("td-user-1000/session", "11\n", 900, 99);
        make("td-user-1000/jail-3", "12\n", 300, 0);
        make("td-app-5/session", "13\n", 500, 0);
        make("td-app-5/empty", "", 0, 0);
        make("td-workload-98304/7", "14\n", 100, 50);
        // No swap file, as on a kernel without swap: nothing swapped.
        make("td-app-8/9", "17\n", 40, 0);
        fs::remove_file(base.join("td-app-8/9/memory.swap.current")).unwrap();
        // A leaf without the memory controller cannot be measured; it is
        // passed over and the rest are still judged.
        let unmeasured = base.join("td-app-6/session");
        fs::create_dir_all(&unmeasured).unwrap();
        fs::write(unmeasured.join("cgroup.events"), "populated 1\n").unwrap();
        // Deeper than the walk goes: counted, not judged.
        make("td-app-7/a/b/c/d/e", "16\n", 1, 0);
        let mut out = Vec::new();
        let mut walk = Walk {
            admission: &td_alloc::Alloc::new(100),
            out: &mut out,
            skipped: 0,
            bytes: &mut [0; PROC_BYTES + 1],
        };
        walk.workload_leaves(base).unwrap();
        assert_eq!(walk.skipped, 2);
        out.sort_by_key(|leaf| std::cmp::Reverse(leaf.bytes));
        let found: Vec<(String, u64)> = out
            .iter()
            .map(|leaf| {
                (
                    leaf.path.strip_prefix(base).unwrap().display().to_string(),
                    leaf.bytes,
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("td-user-1000/session".to_string(), 999),
                ("td-app-5/session".to_string(), 500),
                ("td-user-1000/jail-3".to_string(), 300),
                ("td-workload-98304/7".to_string(), 150),
                ("td-app-8/9".to_string(), 40),
            ]
        );
    }

    #[test]
    fn pid_one_is_never_signalled() {
        let init = Process {
            pid: 1,
            starttime: 1,
            name: "init".into(),
            bytes: u64::MAX,
        };
        assert!(kill(&init).is_err());
    }
}
