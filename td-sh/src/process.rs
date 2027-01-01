//! I/O plumbing: a per-shell descriptor table, redirection application,
//! pipelines, subshells and external-command spawning.
//!
//! Each shell environment owns its numbered descriptors. Builtins and functions
//! use that table directly. External programs get standard streams through
//! `Command` and explicit file descriptors through `fd_exec`. Pipeline stages run on
//! threads joined by real `std::io::pipe` descriptors, so a consumer runs while
//! its producer does and an infinite producer is bounded by the pipe rather than
//! by memory. That is also what makes every piece of PROCESS-global state below
//! -- the umask, signal dispositions, the interrupt guard -- something stages
//! share rather than own.
//!
//! Shell numbers are local to the environment, including in threaded subshells.
//! The backing fd in the interpreter's /proc entry can have a different number.
//! Process substitution names its pipe by PID (see `dev_fd_path`).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use crate::ast::{plan_redirection, AndOr, Cmd, List, Plan, PlanError, Redir, Sep, Stage, STDOUT};
use crate::exec::{
    self, End, Ignorer, Shell, Sig, EACCES, EEXIST, ELOOP, ENAMETOOLONG, ENOENT, ENOEXEC, ENOTDIR,
    R,
};
use crate::fd_exec::Gate;
use crate::interrupt::{Interrupts, Worker};

/// One entry in the shell's descriptor table. Everything shareable is behind an
/// `Arc` so a subshell or pipeline stage inherits the same open file (and its
/// offset), the way a real dup'd descriptor would.
///
/// An open FILE needs no `Mutex` with it: `&File` is both `Read` and `Write`,
/// so the kernel serialises what two stages do to one descriptor, exactly as it
/// does for two processes sharing one. A lock here would be held across a
/// BLOCKING read, and a sibling's `read -t 5` would then wait on the mutex
/// without ever reaching `poll(2)` -- missing the deadline that option exists
/// to keep. The shell's own in-memory entries still take one, since nothing but
/// this process can serialise a `Vec`.
#[derive(Clone)]
pub enum Fd {
    /// The process's real stdin/stdout/stderr (0/1/2).
    Inherit(u8),
    File(Arc<File>),
    WriteBuf(Arc<Mutex<CaptureBuffer>>),
    Null,
    Closed,
}

#[derive(Default)]
pub struct CaptureBuffer {
    pub(super) bytes: Vec<u8>,
    pub(super) refused: bool,
}

impl CaptureBuffer {
    pub(super) fn write_bytes(
        &mut self,
        allowance: &exec::ShellAllowance,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        if self.refused
            || crate::allocation::extend_from_slice_in(allowance, &mut self.bytes, bytes).is_err()
        {
            self.refused = true;
            return Err(std::io::ErrorKind::OutOfMemory.into());
        }
        Ok(())
    }
}

pub struct Fds {
    map: HashMap<u32, Fd>,
}

impl Fds {
    pub fn new() -> Self {
        let mut map = HashMap::new();
        map.insert(0, Fd::Inherit(0));
        map.insert(1, Fd::Inherit(1));
        map.insert(2, Fd::Inherit(2));
        Fds { map }
    }

    pub(super) fn slots(&self) -> impl Iterator<Item = (&u32, &Fd)> {
        self.map.iter()
    }
    pub(super) fn get(&self, fd: u32) -> Option<&Fd> {
        self.map.get(&fd)
    }

    /// Adopt what the parent passed on. A launcher takes its `gate` alone, by
    /// number: listing `/proc/self/fd` needs a free descriptor, and the rest
    /// are already where the command expects them.
    pub(super) fn import_inherited(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        gate: Option<i32>,
    ) -> std::io::Result<()> {
        let mut import = |fd: i32| -> std::io::Result<()> {
            if let Some(file) = crate::sys::take_inherited(fd)? {
                crate::hash_map::insert(admission, &mut self.map, fd as u32, file_entry(file))
                    .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
            }
            Ok(())
        };
        if let Some(gate) = gate {
            return import(gate);
        }
        match std::fs::read_dir("/proc/self/fd") {
            Ok(entries) => {
                for entry in entries {
                    if let Some(fd) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) {
                        import(fd)?;
                    }
                }
            }
            Err(e)
                if matches!(e.raw_os_error(), Some(23 | 24))
                    || matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
            {
                // Stage-1 may start before procfs. POSIX scripts can use 0–9.
                for fd in 3..=9 {
                    import(fd)?;
                }
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Whether descriptor `fd` is a terminal. Only an INHERITED descriptor can
    /// be: the shell's own table means a redirection to a file or to an internal
    /// pipeline buffer must answer no, which `IsTerminal` on the process's real
    /// stream would get wrong.
    pub fn is_terminal(&self, fd: u32) -> bool {
        use std::io::IsTerminal;
        match self.get(fd) {
            Some(Fd::Inherit(0)) => std::io::stdin().is_terminal(),
            Some(Fd::Inherit(1)) => std::io::stdout().is_terminal(),
            Some(Fd::Inherit(2)) => std::io::stderr().is_terminal(),
            // An opened `/dev/tty` is one too, which `read -p` turns on.
            Some(Fd::File(f)) => f.is_terminal(),
            _ => false,
        }
    }

    fn take_file(&mut self, fd: u32) -> Option<Arc<File>> {
        match self.map.remove(&fd) {
            Some(Fd::File(file)) => Some(file),
            _ => None,
        }
    }

    fn set(&mut self, fd: u32, target: Fd) {
        self.map.insert(fd, target);
    }

    /// Give fd 0 `/dev/null`, which POSIX 2.9.3 requires of an asynchronous
    /// list. Exposed as this one operation rather than by widening `set`, since
    /// a background job is the only thing outside this module that rewires a
    /// descriptor it was handed.
    pub(crate) fn detach_stdin(&mut self) {
        self.set(0, Fd::Null);
    }

    /// Let go of every descriptor this shell holds, which is what a shell about
    /// to JOIN its jobs has to do first -- see the `jobs` field's note.
    pub(crate) fn release(&mut self) {
        self.map.clear();
    }
}

impl Default for Fds {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for Fds {
    fn clone(&self) -> Self {
        Fds {
            map: self.map.clone(),
        }
    }
}

/// Write bytes to a shell descriptor. An unwritable or closed descriptor is an
/// error, surfaced to the caller as an `io::Error` (EBADF-like).
pub fn write_fd(sh: &Shell, fd: u32, bytes: &[u8]) -> std::io::Result<()> {
    write_target(sh, sh.fds.get(fd), bytes)
}

/// Write to a descriptor's target directly, for a caller holding one that is no
/// longer in the table -- dash's `preverrout`.
pub fn write_target(sh: &Shell, target: Option<&Fd>, bytes: &[u8]) -> std::io::Result<()> {
    match target {
        Some(Fd::Inherit(0)) | Some(Fd::Closed) | None => {
            Err(std::io::Error::other("bad file descriptor"))
        }
        Some(Fd::Inherit(1)) => {
            write_inherited(sh, output_raw(&STDOUT_RAW, &std::io::stdout())?, bytes)
        }
        Some(Fd::Inherit(_)) => {
            write_inherited(sh, output_raw(&STDERR_RAW, &std::io::stderr())?, bytes)
        }
        Some(Fd::File(f)) => write_waiting(sh, f, bytes),
        Some(Fd::WriteBuf(b)) => {
            if let Ok(mut v) = b.lock() {
                v.write_bytes(&sh.allowance, bytes)
            } else {
                Err(std::io::Error::other("poisoned buffer"))
            }
        }
        Some(Fd::Null) => Ok(()),
    }
}

/// Write all of `bytes`, or in a shell that Ctrl-C returns to its prompt as much
/// as was written before it: a full pipe holds a write until something reads. The
/// shell that started this job may have to go on first, so it is let go.
///
/// `&File` is `Write`, so no lock is taken and none is HELD across the write. Two
/// stages writing one entry interleave exactly as two processes sharing a
/// descriptor do, which is what a forking shell gives them anyway.
fn write_waiting(sh: &Shell, mut sink: &File, bytes: &[u8]) -> std::io::Result<()> {
    let who = sh.listening();
    if !who.abandons() && sh.offer.is_none() {
        return sink.write_all(bytes);
    }
    let fd = sink.as_raw_fd();
    // What poll(2) promises a pipe has room for.
    const PIPE_BUF: usize = 4096;
    for chunk in bytes.chunks(PIPE_BUF) {
        if let Some(offer) = &sh.offer {
            if crate::sys::poll_writable(fd, 0) == Ok(false) {
                offer.withdraw();
            }
        }
        who.before_write(fd)?;
        sink.write_all(chunk)?;
    }
    Ok(())
}

/// `write_waiting` to a stream the shell was started with. One that was not
/// opened for writing takes the text and drops it, as Rust's own handle does.
fn write_inherited(sh: &Shell, sink: &File, bytes: &[u8]) -> std::io::Result<()> {
    match write_waiting(sh, sink, bytes) {
        Err(e) if e.raw_os_error() == Some(EBADF) => Ok(()),
        done => done,
    }
}

/// Handles on the real stdout and stderr, taken once and kept as `STDIN_RAW` is.
/// Rust's own lock the stream for the whole process while they write, so a job
/// whose write waits for a reader would hold up every other writer, and neither
/// Ctrl-C nor an offer let go of ends a wait for a lock.
static STDOUT_RAW: OnceLock<File> = OnceLock::new();
static STDERR_RAW: OnceLock<File> = OnceLock::new();

fn output_raw(slot: &'static OnceLock<File>, stream: &impl AsFd) -> std::io::Result<&'static File> {
    if let Some(file) = slot.get() {
        return Ok(file);
    }
    let file = File::from(stream.as_fd().try_clone_to_owned()?);
    Ok(slot.get_or_init(|| file))
}

/// ONE unbuffered handle on the real stdin, taken once and kept.
///
/// `std::io::Stdin` is a `BufReader`, so a builtin reading through it takes up
/// to 8 KiB off a descriptor the shell usually SHARES -- `sh -c 'read a; cat'`
/// on a pipe left `cat` with nothing -- and hides those bytes from `poll(2)`,
/// which can only see what is still in the kernel. `read -t` turns on that
/// answer, so a partial line read ahead into the shell's own buffer would time
/// out with the bytes already in hand. One byte at a time is what this module
/// already does for every OTHER descriptor and what `line.rs` already does in
/// raw mode, for the same reason: it leaves the rest in the kernel where the
/// next reader finds it.
///
/// Taken once rather than per byte because a dup is a syscall too. It stays
/// valid for the shell's lifetime: `Fd::Inherit(0)` names the real descriptor 0,
/// and a redirection replaces the shell's TABLE entry rather than that.
static STDIN_RAW: Mutex<Option<Arc<File>>> = Mutex::new(None);

/// The handle above, taken on first use. The lock is held only long enough to
/// CLONE the `Arc` -- never across the read itself, which blocks: a sibling
/// stage's `read -t 5` would otherwise wait on this mutex without ever reaching
/// `poll(2)`, and miss the deadline it was given.
///
/// Shared with `line.rs`'s cooked reader rather than duplicated, so the script
/// and the `read` builtin cannot disagree about where in stdin they are.
pub fn stdin_raw() -> std::io::Result<Arc<File>> {
    let mut slot = STDIN_RAW
        .lock()
        .map_err(|_| std::io::Error::other("poisoned stdin"))?;
    if let Some(f) = slot.as_ref() {
        return Ok(Arc::clone(f));
    }
    let dup = std::io::stdin().as_fd().try_clone_to_owned()?;
    let f = Arc::new(File::from(dup));
    *slot = Some(Arc::clone(&f));
    Ok(f)
}

/// Read the next byte from a shell descriptor, or `None` at end of input. An
/// interrupt that the shell answers is an `Interrupted` error.
pub fn read_byte(sh: &Shell, fd: u32) -> std::io::Result<Option<u8>> {
    let mut one = [0u8; 1];
    let n = match sh.fds.get(fd) {
        Some(Fd::Inherit(0)) => {
            let handle = stdin_raw()?;
            read_open(sh, fd, &handle, &mut one)?
        }
        Some(Fd::File(f)) => read_open(sh, fd, f, &mut one)?,
        Some(Fd::Null) => 0,
        _ => return Err(std::io::Error::other("descriptor not open for reading")),
    };
    Ok(if n == 0 { None } else { Some(one[0]) })
}

fn read_open(sh: &Shell, fd: u32, mut open: &File, into: &mut [u8]) -> std::io::Result<usize> {
    let who = sh.attending();
    if let Some(job) = terminal_job(sh, fd, open.as_raw_fd()) {
        if !opened_to_read(sh, open.as_raw_fd()) {
            return Err(std::io::Error::from_raw_os_error(EBADF));
        }
        let byte = job.read(who, sh.job_ignores(SIGTTIN), open.as_raw_fd())?;
        return Ok(into
            .iter_mut()
            .zip(byte)
            .map(|(to, byte)| *to = byte)
            .count());
    }
    who.before_read(open.as_raw_fd())?;
    open.read(into)
}

/// The job this shell is a part of, where `fd`, which is `raw`, is the terminal of
/// the session: only the group in front can read that.
fn terminal_job(sh: &Shell, fd: u32, raw: RawFd) -> Option<&'static crate::group::Group> {
    let member = sh.group.as_ref()?;
    (sh.fds.is_terminal(fd) && crate::sys::controls(raw)).then(|| member.group())
}

/// Whether the descriptor `raw` can be read, where the job's holder reads what it
/// names with one of its own.
fn opened_to_read(sh: &Shell, raw: RawFd) -> bool {
    let path = crate::allocation::format_in(&sh.allowance, format_args!("/proc/self/fdinfo/{raw}"));
    let info = path
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let info = info.unwrap_or_default();
    let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
    // The last digit has the access mode, 1 for write-only.
    !flags.is_some_and(|flags| flags.trim().ends_with(['1', '5']))
}

/// Whether a read on `fd` would return without waiting, blocking up to
/// `timeout_ms` for that to become true.
///
/// NOT "bytes remain": a file at EOF, an exhausted buffer and a closed
/// descriptor are all ready, because a read on them returns (0, or an error)
/// immediately. That is `poll(2)`'s question and hence exactly what `read -t`
/// asks, which is why this is the one thing on td-sh's syscall surface that
/// exists for a single builtin.
///
/// Only the entries backed by a REAL descriptor are asked. The rest are the
/// shell's in-memory capture buffer and the
/// two sinks -- where a read cannot block whatever the kernel would say about
/// anything, so they answer at once and never spend a syscall.
///
/// An interrupt answers `true` as well: `read_byte` returns at once and says so.
pub fn read_ready(sh: &Shell, fd: u32, timeout_ms: i32) -> Result<bool, String> {
    // No lock is taken for any of this, which is what makes the deadline hold:
    // the wait can be seconds long, and a stage blocked on a sibling's lock
    // would never reach `poll` at all. What remains is a race rather than a
    // wait -- a sibling can take the byte between the poll and the read, and
    // then this read blocks past the deadline -- and that one is inherent to
    // sharing a descriptor at all, since two PROCESSES race the same way.
    let raw = match sh.fds.get(fd) {
        // The real descriptor, not the dup `read_byte` reads through: a dup
        // names the same open file description, so readiness is the same
        // question asked of either.
        Some(Fd::Inherit(0)) => 0,
        // The shell can only READ the stdin it inherited; `read -u 1` fails at
        // once whatever fd 1 holds. Answering "ready" is what makes that true
        // rather than spending a deadline waiting for a descriptor this builtin
        // would refuse anyway -- `read -u 1 -t 5` reports its error now instead
        // of in five seconds.
        Some(Fd::Inherit(_)) => return Ok(true),
        Some(Fd::File(f)) => std::os::fd::AsRawFd::as_raw_fd(&**f),
        // The shell's own memory, and the absent entry that reads as EOF: a
        // read cannot block on any of them whatever the kernel would say.
        Some(Fd::Null | Fd::WriteBuf(_) | Fd::Closed) | None => {
            return Ok(true);
        }
    };
    let who = sh.attending();
    let job = terminal_job(sh, fd, raw);
    // To ask whether there is any input is not to read, and stops no job.
    if let Some(job) = job.filter(|_| timeout_ms != 0) {
        return Ok(
            !opened_to_read(sh, raw) || job.readable(who, sh.job_ignores(SIGTTIN), raw, timeout_ms)
        );
    }
    Ok(job.is_some_and(crate::group::Group::has_typed) || who.readable_within(raw, timeout_ms)?)
}

/// A descriptor saved by `apply_redirs` so `restore_redirs` can put it back.
pub struct Saved {
    entries: Vec<(u32, Option<Fd>)>,
}

impl Saved {
    /// The fd 2 that was in effect BEFORE this command's redirections, if they
    /// touched it. dash saves it as `preverrout` (REDIR_SAVEFD2) so `set -x`
    /// still reports a command that sends its own stderr elsewhere.
    ///
    /// The outer `Option` says whether fd 2 was redirected at all; the inner one
    /// distinguishes "had no entry before" from "had this target", so a caller
    /// cannot mistake an absent prior stderr for an untouched one and write the
    /// trace into the very file the command redirected to.
    pub fn prev_stderr(&self) -> Option<Option<&Fd>> {
        // The FIRST entry for fd 2 is the pre-command one; a later `2>` in the
        // same command saved only the value an earlier one had just installed.
        for (fd, prev) in &self.entries {
            if *fd == 2 {
                return Some(prev.as_ref());
            }
        }
        None
    }
}

/// What `$?` becomes when a redirection cannot be opened or duped, and one of the
/// few places the two shells td-sh grades against give different answers to the
/// same question. dash's `redirectsafe` returns `setjmp(jmploc.loc) * 2` and
/// `evalcommand` assigns that to `exitstatus`; busybox ash carries the same
/// function with the doubling dropped, so it returns 1. td-sh is ash's
/// replacement and its chain is ash-first, so 1 is the answer here — and the
/// corpus records both sides rather than leaving it to be inferred, `toysh-posix`'s
/// "Failed redirect in assignment" naming `OK dash status: 2` beside
/// `OK ash status: 1`.
///
/// A special builtin then makes it fatal, POSIX's rule, but with this status
/// rather than an `sh_error`'s own.
const REDIR_ERROR: i32 = 1;

/// What ash's `ash_msg_and_raise_error` exits with, for the redirection failures
/// it treats as FATAL rather than as a status a command reports.
///
/// Two unrelated rules reach it. One is `expredir`'s "redir error": a `>&word`
/// target that is not a descriptor, on a descriptor that is not 1 (ash.c:9667).
/// It runs BEFORE `redirectsafe`, which is what makes it fatal rather than the
/// recoverable kind.
///
/// The other is a redirection ash applies in a FORKED CHILD, which is
/// `evalsubshell`'s doing: it uses the plain `redirect` where everything else
/// uses `redirectsafe`, so a failure there is a fatal shell error the child dies
/// of rather than a status it reports.
///
/// Two node types reach that path and both are served. A subshell is one, from
/// `run_subshell`. The other is a bare compound that is `&`'s direct operand:
/// ash's `&` wraps its operand in an `NREDIR` only if it is not one already, so
/// `{ :; } <missing &` keeps its redirect list and is RETYPED to `NBACKGND`,
/// which `evalsubshell` also runs — see `run_background_operand`. Anything with
/// a node of its own is wrapped and keeps `REDIR_ERROR`.
const FATAL_REDIR_ERROR: i32 = 2;

/// Which of ash's two open-failure labels a redirection reaches: `<` alone
/// takes `eopen`, every other spelling `ecreate` (ash.c:5535-5592). It carries
/// the verb AND the word, so the two cannot drift apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OpenKind {
    Read,
    Create,
}

impl OpenKind {
    fn verb(self) -> &'static str {
        match self {
            Self::Read => "can't open",
            Self::Create => "can't create",
        }
    }

    /// The word `errmsg` (ash.c:1513) substitutes for ENOENT and ENOTDIR. It
    /// is per-site because a create fails that way only when a DIRECTORY on the
    /// path is missing, which is not what the same errno means for a read.
    fn word(self) -> &'static str {
        match self {
            Self::Read => "no such file",
            Self::Create => "nonexistent directory",
        }
    }

    fn errmsg(self, e: &std::io::Error) -> String {
        match e.raw_os_error() {
            Some(ENOENT | ENOTDIR) => self.word().to_owned(),
            _ => exec::strerror(e),
        }
    }
}

const STDERR: u32 = 2;

/// ash's `raise_error_syntax("bad fd number")` (ash.c:12026): a digit string that
/// cannot be a descriptor. Fatal, so it is `Sig::Abort` rather than a status --
/// the same 2 as the two above, for a third unrelated reason.
const BAD_FD_NUMBER: i32 = 2;

/// The stack a thread running SHELL CODE gets. A pipeline stage and a background
/// job are forks in every other shell and threads here, so each one runs the same
/// recursive evaluator the main thread does -- and every depth guard in this crate
/// is a bound on native recursion, sized against the main thread's 8 MiB. Rust's
/// default 2 MiB left those bounds above where a stage's stack actually ended.
///
/// The thread stack is fixed at 8 MiB. Nothing evaluates on the stack the
/// process was launched with -- bar
/// `main`'s fallback for an OS that refuses a thread at all -- so the size is
/// this crate's choice everywhere rather than the environment's.
pub const SHELL_THREAD_STACK: usize = 8 * 1024 * 1024;

/// Run `f` on a thread with that stack. Every entry point into evaluation goes
/// through here, which is what makes the size a property of the shell rather
/// than of whoever started it -- `ulimit -s` for the process, and libtest's
/// 2 MiB for a test.
///
/// Scoped so the closure may borrow, and `Builder` rather than `spawn` for the
/// reason the other two sites use it: `spawn` PANICS when the OS cannot make a
/// thread, and this crate does not panic on an error path. The error is
/// therefore a spawn failure and nothing else.
///
/// A panic is RE-RAISED rather than reported, so this wrapper is transparent to
/// one: `scope` propagates a panic itself for a thread it joins, and joining by
/// hand opts out of that. Reporting it as an error instead would reach the test
/// harnesses as status 2 -- a status many of them assert.
pub fn on_shell_stack<T: Send>(f: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .stack_size(SHELL_THREAD_STACK)
            .spawn_scoped(scope, f)?;
        match handle.join() {
            Ok(v) => Ok(v),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

/// The result of applying one command's redirections.
pub enum RedirOutcome {
    /// All redirections applied; here is what to restore afterward.
    Applied(Saved),
    /// A redirection failed to open/dup a target (message already printed, `$?`
    /// set to `REDIR_ERROR`). The command must NOT run. POSIX makes this fatal
    /// only for a special built-in; for every other command the caller skips it
    /// and keeps the shell alive. (Contrast an *expansion* error in a target —
    /// `>${x:?}` — which is always fatal and propagates as `Err(Sig)`.)
    Failed,
}

/// Apply a command's redirections to the descriptor table, returning what to
/// restore. Order matters: `2>&1 1>file` differs from `1>file 2>&1`.
pub fn apply_redirs(sh: &mut Shell, redirs: &[Redir]) -> R<RedirOutcome> {
    // Phase 1 for the WHOLE list before phase 2 opens anything, which is what
    // makes `: >victim 2>&/nope/x` leave `victim` alone and what puts the
    // diagnostic on the stderr the command started with. Nothing is saved yet, so
    // a fatal error needs no rollback.
    let plans = plan_redirs(sh, redirs)?;
    let mut saved = Saved {
        entries: Vec::with_capacity(redirs.len()),
    };
    for (fd, plan) in &plans {
        let fd = *fd;
        let prev = sh.fds.map.get(&fd).cloned();
        match open_planned(sh, fd, plan) {
            Ok(Ok(Opened::To(target))) => {
                sh.fds.set(fd, target);
                saved.entries.push((fd, prev));
            }
            // Nothing to install and so nothing to restore.
            Ok(Ok(Opened::Unchanged)) => {}
            // `>&word`: both streams go to the same open file, so they share one
            // offset and interleave rather than overwrite. Saved as two entries so
            // `restore_redirs` puts both back, in reverse, exactly as two separate
            // redirections would. Both descriptors are NAMED rather than taken
            // from `fd` — `classify_dup` decides it only for `STDOUT`, and naming
            // them is what keeps the arm meaning one thing if that ever changes,
            // where using `fd` would silently pair some other descriptor with
            // stderr.
            Ok(Ok(Opened::ToBoth(target))) => {
                let prev_out = sh.fds.map.get(&STDOUT).cloned();
                let prev_err = sh.fds.map.get(&STDERR).cloned();
                sh.fds.set(STDOUT, target.clone());
                saved.entries.push((STDOUT, prev_out));
                sh.fds.set(STDERR, target);
                saved.entries.push((STDERR, prev_err));
            }
            Ok(Err(error)) => {
                restore_redirs(sh, saved);
                exec::interrupt_pending(sh)?;
                if matches!(error, OpenError::Interrupted) {
                    return Err(sh.wait_interrupted());
                }
                sh.set_status(REDIR_ERROR);
                return Ok(RedirOutcome::Failed);
            }
            Err(sig) => {
                // Since phase 1 settles the target words, the only fatal error left
                // here is a HERE-DOCUMENT body's (`<<EOF` containing `${x:?}`),
                // which ash also leaves at `openhere` time. It still rolls back the
                // redirections already applied so the fd table is not left
                // corrupted before the error unwinds.
                restore_redirs(sh, saved);
                return Err(sig);
            }
        }
    }
    Ok(RedirOutcome::Applied(saved))
}

pub fn restore_redirs(sh: &mut Shell, saved: Saved) {
    // Restore in reverse so a doubly-redirected fd lands on its original value.
    for (fd, prev) in saved.entries.into_iter().rev() {
        match prev {
            Some(target) => sh.fds.set(fd, target),
            None => {
                sh.fds.map.remove(&fd);
            }
        }
    }
}

/// What a redirection installs on its descriptor.
enum Opened {
    To(Fd),
    /// `n>&n`: dash's `redirect` skips a dup of a descriptor onto itself, so the
    /// fd is left exactly as it was — which is the whole difference between
    /// `: 3>&3` printing nothing and printing what follows it, since fd 3 is
    /// usually closed and duping a closed descriptor is an error.
    Unchanged,
    /// `>&word`: the target is a FILE, and BOTH stdout and stderr go to it. See
    /// `classify_dup` for whose rule that is and which descriptors it holds for.
    ToBoth(Fd),
}

/// Phase 1. Expands every target that HAS one exactly once, in list order, and
/// classifies the dup ones — so a fatal error is raised before the first open
/// rather than after some of them, and its diagnostic goes to the stderr the
/// command started with rather than through a redirection the same command
/// already applied. Each plan carries the descriptor it is for, so phase 2 pairs
/// them structurally rather than by position.
fn plan_redirs<'a>(sh: &mut Shell, redirs: &'a [Redir]) -> R<Vec<(u32, Plan<'a>)>> {
    let mut plans =
        crate::allocation::with_capacity_in(&sh.allowance, redirs.len()).map_err(exec::oom)?;
    for r in redirs {
        let planned = match plan_redirection(r, || exec::redir_target(sh, r)) {
            Ok(plan) => plan,
            Err(PlanError::Expansion(error)) => return Err(error),
            Err(PlanError::BadNumber) => {
                let _ = exec::diag(sh, "syntax error: bad fd number");
                return Err(Sig::Abort(BAD_FD_NUMBER));
            }
            Err(PlanError::Ambiguous(target)) => {
                let message = crate::allocation::format_in(
                    &sh.allowance,
                    format_args!("{target}: ambiguous redirect"),
                )
                .map_err(|_| Sig::Allocation)?;
                let _ = exec::diag(sh, &message);
                return Err(Sig::Abort(FATAL_REDIR_ERROR));
            }
        };
        crate::allocation::push_in(&sh.allowance, &mut plans, planned).map_err(exec::oom)?;
    }
    Ok(plans)
}

enum OpenError {
    Reported,
    Interrupted,
}

type OpenResult = Result<Opened, OpenError>;

/// Phase 2. Keep a reported open or dup error separate from a wait
/// abandoned for a signal. A here-document can still fail to expand.
fn open_planned(sh: &mut Shell, dest: u32, plan: &Plan) -> R<OpenResult> {
    if dest > 2 && !matches!(plan, Plan::Same | Plan::Close) {
        // F_DUPFD_CLOEXEC checks the floor against RLIMIT_NOFILE. EMFILE
        // means the floor is valid but every slot above it is occupied.
        let valid = i32::try_from(dest).is_ok_and(|floor| {
            match crate::sys::Transfer::new(std::io::stdin().as_fd(), floor) {
                Ok(_) => true,
                Err(e) => e.raw_os_error() == Some(24),
            }
        });
        if !valid {
            return Ok(bad_descriptor(sh, dest));
        }
    }
    match plan {
        Plan::Here(body) => {
            let text = exec::here_body(sh, body)?;
            match here_input(text.as_bytes()) {
                Ok(entry) => Ok(Ok(Opened::To(entry))),
                Err(e) => Ok(open_failed(sh, "here-document", OpenKind::Read, &e)),
            }
        }
        Plan::Read(name) => Ok(open_file(
            sh,
            name,
            OpenOptions::new().read(true),
            OpenKind::Read,
        )),
        Plan::Write(name) => Ok(truncating_open(sh, name, sh.opts.noclobber)),
        Plan::Clobber(name) => Ok(truncating_open(sh, name, false)),
        Plan::Append(name) => {
            let mut opts = OpenOptions::new();
            opts.write(true).create(true).append(true);
            Ok(open_file(sh, name, &opts, OpenKind::Create))
        }
        Plan::ReadWrite(name) => {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true);
            Ok(open_file(sh, name, &opts, OpenKind::Create))
        }
        Plan::Close => Ok(Ok(Opened::To(Fd::Closed))),
        Plan::Same => Ok(Ok(Opened::Unchanged)),
        // A descriptor CLOSED by `>&-` is not a descriptor. It stays in the table
        // as `Fd::Closed` rather than leaving it -- a child needs to tell closed
        // from absent -- so the two have to be refused together HERE, or `3>&-
        // 2>&3` dups the marker and the command runs on a descriptor ash calls
        // bad. Recoverable, not fatal: ash's is `dup2_or_raise` at `redirect`
        // time, inside the `redirectsafe` that catches it.
        Plan::From(n) => match sh.fds.get(*n) {
            Some(Fd::Closed) | None => Ok(bad_descriptor(sh, *n)),
            Some(fd) => Ok(Ok(Opened::To(fd.clone()))),
        },
        Plan::BothFile(name) => Ok(truncating_open(sh, name, sh.opts.noclobber).map(to_both)),
    }
}

fn bad_descriptor(sh: &mut Shell, fd: u32) -> OpenResult {
    let _ = exec::diag(sh, &format!("{fd}: bad file descriptor"));
    Err(OpenError::Reported)
}

/// The one open that TRUNCATES, which three plans want and only `>|` wants
/// unguarded. Written once so `set -C` is an argument rather than an `if` each
/// of them has to remember: `>` and the `>&word` that writes both streams pass
/// the option, `>|` passes false because overriding it is what that spelling is.
fn truncating_open(sh: &mut Shell, name: &str, guarded: bool) -> OpenResult {
    if guarded {
        return noclobber_open(sh, name);
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    open_file(sh, name, &opts, OpenKind::Create)
}

/// The refusal `set -C` exists for, worded once because two arms report it.
/// ash reaches it by assigning `errno = EEXIST` and jumping to `ecreate`
/// (ash.c:5570, and 5566 for the re-check), so the message falls out of the
/// errno rather than being a string of its own.
fn noclobber_refuse(sh: &mut Shell, name: &str) -> OpenResult {
    let e = std::io::Error::from_raw_os_error(EEXIST);
    open_failed(sh, name, OpenKind::Create, &e)
}

/// `set -C` for the two redirections that truncate -- `>` and the `>&word` that
/// writes both streams -- as ONE operation rather than a look followed by a
/// create. Looking first follows a dangling symlink: `ln -s missing lnk;
/// set -C; echo x >lnk` created `missing`, where the `O_EXCL` below refuses the
/// link, and it races a target swapped between the two. ash.c:5554.
fn noclobber_open(sh: &mut Shell, name: &str) -> OpenResult {
    let mut opts = OpenOptions::new();
    opts.write(true);
    match std::fs::metadata(sh.resolve(name)) {
        // A regular file is exactly what the option protects.
        Ok(m) if m.is_file() => noclobber_refuse(sh, name),
        // There and NOT regular: opened without creating or truncating, then
        // re-checked, since the name may have become a regular file in between
        // -- and that is the file being protected.
        Ok(_) => match open_file(sh, name, &opts, OpenKind::Create)? {
            Opened::To(Fd::File(f)) if f.metadata().is_ok_and(|m| m.is_file()) => {
                noclobber_refuse(sh, name)
            }
            opened => Ok(opened),
        },
        // Nothing there when we looked, so create it and let `O_EXCL` refuse if
        // that stopped being true. It refuses a SYMLINK too, which is the
        // dangling-link case: the kernel will not follow one under `O_EXCL`.
        Err(_) => open_file(sh, name, opts.create_new(true), OpenKind::Create),
    }
}

/// `>&word` installs the same open file on BOTH descriptors.
fn to_both(opened: Opened) -> Opened {
    match opened {
        Opened::To(fd) => Opened::ToBoth(fd),
        // `open_file` returns only `To`, so this arm is unreachable; passed
        // through rather than asserted, since the crate does not panic.
        other => other,
    }
}

/// The one place a failed redirection is reported, so the verb and the word are
/// chosen from `kind` rather than at each call site.
fn open_failed(sh: &mut Shell, name: &str, kind: OpenKind, e: &std::io::Error) -> OpenResult {
    let _ = exec::diag(sh, &open_error(name, kind, e));
    Err(OpenError::Reported)
}

/// `can't open ./x: no such file` -- ash's `"can't open %s: %s"`, which is not
/// the subject-first shape every other diagnostic in this module has.
fn open_error(name: &str, kind: OpenKind, e: &std::io::Error) -> String {
    format!("{} {name}: {}", kind.verb(), kind.errmsg(e))
}

fn file_entry(file: File) -> Fd {
    Fd::File(Arc::new(file))
}

fn here_input(bytes: &[u8]) -> std::io::Result<Fd> {
    // A Linux pipe can accept PIPE_BUF bytes before a reader starts.
    // Larger documents need independent backing across process replacement.
    let file = if bytes.len() <= 4096 {
        let (reader, mut writer) = std::io::pipe()?;
        writer.write_all(bytes)?;
        File::from(OwnedFd::from(reader))
    } else {
        crate::sys::here_file(bytes)?
    };
    Ok(file_entry(file))
}

fn open_file(sh: &mut Shell, name: &str, opts: &OpenOptions, kind: OpenKind) -> OpenResult {
    // `>"$empty"` is ENOENT to the kernel, but `resolve` joins a relative target
    // onto the cwd and joining "" yields the cwd ITSELF -- so this opened the
    // current directory and succeeded, and `<"$empty"` then handed a directory's
    // descriptor to the command instead of skipping it. Refused by name rather
    // than left to the open, since the open is what gets it wrong.
    if name.is_empty() {
        return open_failed(sh, name, kind, &std::io::Error::from_raw_os_error(ENOENT));
    }
    let path = sh.resolve(name);
    if is_fifo(&path) {
        // The open waits for the other end.
        sh.offer = None;
    }
    let who = sh.attending();
    match open_waiting(who, &path, opts) {
        Ok(f) => Ok(Opened::To(file_entry(f))),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted && who.pending() => {
            Err(OpenError::Interrupted)
        }
        Err(e) => open_failed(sh, name, kind, &e),
    }
}

fn is_fifo(path: &std::path::Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_fifo())
}

/// Open `path`. Opening one end of a fifo waits for the other, so a shell that
/// Ctrl-C returns to its prompt does it on a thread it can walk away from. That
/// thread's open ends with whatever opens the other end.
fn open_waiting(
    who: Interrupts,
    path: &std::path::Path,
    opts: &OpenOptions,
) -> std::io::Result<File> {
    if !who.abandons() || !is_fifo(path) {
        return opts.open(path);
    }
    let (opts, path) = (opts.clone(), path.to_path_buf());
    let opening = Worker::start(std::thread::Builder::new(), move || opts.open(path))?;
    opening
        .wait(who)
        .map_err(|_| std::io::ErrorKind::Interrupted)?;
    opening
        .finish()
        .unwrap_or_else(|_| Err(std::io::ErrorKind::Other.into()))
}

/// The whole of a file the shell sources, as text without its NULs. A directory
/// is empty, since dash reads one as end of file; bytes that are not UTF-8 are
/// `InvalidData`, as they are for a script run by name.
pub fn read_source(sh: &Shell, path: &std::path::Path) -> std::io::Result<String> {
    let bytes = match read_file(sh, path) {
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => return Ok(String::new()),
        read => read?,
    };
    let mut text = String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.utf8_error()))?;
    exec::drop_nuls(&mut text);
    Ok(text)
}

fn read_file(sh: &Shell, path: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let who = sh.listening();
    let mut file = open_waiting(who, path, OpenOptions::new().read(true))?;
    let mut bytes = Vec::new();
    let mut block = [0u8; 4096];
    loop {
        who.before_read(file.as_raw_fd())?;
        let n = match file.read(&mut block) {
            Ok(0) => return Ok(bytes),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let block = block.get(..n).unwrap_or_default();
        crate::allocation::extend_from_slice_in(&sh.allowance, &mut bytes, block)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?;
    }
}

/// Why a stage has no end of its own.
enum StageError {
    Allocation,
    /// The OS refused a thread for it, so this stage never ran at all.
    Unstarted(String),
}

/// Whether the shell ASKING would itself have died of an interrupt, or gone back
/// to its prompt. That is what decides both raising one from a dead child and
/// letting one out of a clone: under `trap '' INT`, or a SIGINT ignored on entry,
/// the signal would have done nothing to this shell and there is no death to stand
/// in for. A shell that catches SIGINT runs its action instead. The end of the job
/// that the shell is in ends it too.
///
/// Asked of the shell and never of the kernel, whose disposition is one for every
/// thread: a stage or a job changes its traps without moving it, and a standing
/// guard has it say `Ignore` of a shell that is only busy.
pub(super) fn dies_of_interrupt(sh: &Shell) -> bool {
    let who = sh.listening();
    !sh.caught.has(SIGINT) && (!who.is_deaf() || who.pending())
}

/// End an in-process clone an interrupt reached, and answer whether the interrupt
/// comes out with it.
///
/// The clone is dropped FIRST, because that is what puts back any disposition it
/// changed. A clone can hold one of its own -- `trap '' INT; (trap - INT; sleep
/// 5); echo AFTER` resets SIGINT for the duration, and in a forked shell that
/// would be the SUBSHELL dying while the parent's ignore stands -- so asking
/// inside it answers for the wrong shell and ends one that had asked to be
/// uninterruptible. Neither way runs an EXIT trap: a clone killed by a signal
/// never reaches one.
pub(crate) fn leave_clone(sh: &mut Shell, clone: Subshell, code: i32) -> R<()> {
    drop(clone);
    if dies_of_interrupt(sh) {
        return Err(Sig::Interrupt(code));
    }
    sh.set_status(code);
    Ok(())
}

/// Run a pipeline of two or more stages. Each stage's stdout is captured and
/// handed to the next stage as its stdin; the last stage keeps the shell's real
/// stdout. The pipeline's status is the last stage's (POSIX).
///
/// Every stage runs in its OWN subshell environment (a `fork_shell` clone), so a
/// stage's assignments, `cd`, `exit`, `break`/`continue`/`return`, and option
/// changes affect neither the parent shell nor a sibling stage — matching POSIX,
/// which specifies each pipeline command in a separate environment.
///
/// Stages run CONCURRENTLY, joined by real `std::io::pipe` descriptors. The
/// producer no longer runs to completion into a `Vec` first, which was correct
/// for every FINITE producer and pathological for the two shapes an operator
/// most often types: `cat /dev/zero | head -c 1` grew a buffer until the machine
/// died, and `tail -f log | grep x` never reached `grep` at all. A pipe is a
/// fixed kernel buffer, so the first is now bounded and ends when `head` closes
/// its end, and the second streams.
///
/// A pipe end is a `File` in the table like any other, which is what makes this
/// small: an external command already receives a `File` entry as a real
/// descriptor (`stdio_for`), so a stage that IS one now reads and writes the
/// pipe directly with no copy through the shell at all. `PipeReader`/
/// `PipeWriter` convert through `OwnedFd` with no `unsafe`, which is why the
/// module header lists concurrent pipelines as a refinement rather than a
/// syscall question. It needs no variant of its own: the single respect in which
/// a pipe is not a file — a read on it can block — is `read_ready`'s question,
/// and that is answered by asking the kernel rather than by the table's shape.
///
/// Threads rather than forks, since these stages are in-process clones: the
/// scope is what lets a stage borrow the `Cmd` it runs, and the shell state is
/// `Send` — asserted in `shell_state_can_cross_a_thread` rather than left to
/// `scope` to infer, so a field that quietly stops being `Send` names itself
/// here instead of somewhere downstream.
///
/// Everything PROCESS-GLOBAL is where threads-not-processes shows, and each is
/// handled at its own site: the interrupt guard is not a stage's to take, a
/// spawn installs the spawning stage's own signal intent, and a stage that sets
/// a umask still sets the whole process's for as long as it runs.
///
/// What a stage's own copy of a pipe end costs: the descriptor stays open until
/// the STAGE ends, not until the external command inside it exits. So
/// `cat /dev/zero | { head -c 1; sleep 100; }` leaves `cat` blocked on a full
/// pipe for the sleep, where a forking shell would have SIGPIPEd it at once.
/// Bounded and idle rather than unbounded and growing, which is the trade this
/// makes; closing it properly needs the stage to drop the ends it handed over,
/// and that is a redirection-restore question rather than a pipeline one.
pub fn run_pipeline(sh: &mut Shell, cmds: &[Stage]) -> R<()> {
    let mut stages: Vec<Subshell> = cmds
        .iter()
        .map(|_| {
            let mut stage = fork_shell(sh);
            stage.concurrent = true;
            if sh.is_last() {
                stage.last_at = Some(sh.run_depth.saturating_add(1));
                if let Some(member) = &mut stage.group {
                    member.take_part();
                }
            }
            stage
        })
        .collect();
    if let (true, Some(member)) = (sh.is_last(), &mut sh.group) {
        // It does nothing but wait for them.
        member.leave_part();
    }
    // Wire junction i: stage i's stdout to the write end, stage i+1's stdin to
    // the read end. The PARENT is deliberately given neither -- a copy there
    // would hold the pipe open after the producing stage ended, and the reader
    // would never see EOF.
    for i in 0..stages.len().saturating_sub(1) {
        let (r, w) = match std::io::pipe() {
            Ok(ends) => ends,
            Err(e) => {
                let why = exec::strerror(&e);
                return Err(sh.fatal(&format!("cannot create pipe: {why}"), 1));
            }
        };
        if let Some(stage) = stages.get_mut(i) {
            stage
                .fds
                .set(1, Fd::File(Arc::new(File::from(OwnedFd::from(w)))));
        }
        if let Some(stage) = stages.get_mut(i + 1) {
            stage
                .fds
                .set(0, Fd::File(Arc::new(File::from(OwnedFd::from(r)))));
        }
    }

    // Each stage answers with how it ended, and the last with the interrupts it has
    // answered.
    let mut answered = sh.interrupts;
    let outcomes: Vec<Result<End, StageError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = stages
            .into_iter()
            .zip(cmds)
            .map(|(stage, staged)| {
                // `Builder`, not `Scope::spawn`, because that one PANICS when the
                // OS cannot make a thread — and pipeline length is whatever the
                // operator typed, so a low thread limit would abort the shell
                // where a diagnostic belongs. This crate does not panic on an
                // error path.
                let builder = std::thread::Builder::new().stack_size(SHELL_THREAD_STACK);
                builder.spawn_scoped(scope, move || {
                    let mut stage = stage;
                    // Per STAGE, not per pipeline: `true |\n  echo $LINENO`
                    // reports 2 in dash, and each stage is its own `Shell` here
                    // so the cell is not shared between concurrent threads.
                    stage.set_lineno(staged.line);
                    // A non-local transfer (`exit`, break/continue/return) is
                    // confined to the stage's subshell; only its status
                    // survives. An interrupt is not -- it is carried back and
                    // re-raised on the joining thread, where the enclosing
                    // shell's own disposition is what decides.
                    let result = exec::run_command(&mut stage, &staged.cmd);
                    let end = exec::end_environment(&mut stage, result);
                    (end.map_err(|_| StageError::Allocation), stage.answered())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| match h {
                // A thread that could not START is the stage failing to run at
                // all: 126, the status this shell already gives a command it
                // could not execute. Reported, not just counted -- a middle
                // stage that never ran leaves the consumer reading an immediate
                // EOF, which is indistinguishable from a producer with nothing
                // to say, so the pipeline would otherwise report SUCCESS for a
                // command that never happened.
                Err(e) => Err(StageError::Unstarted(exec::strerror(&e))),
                Ok(handle) => match handle.join() {
                    Ok((outcome, its)) => {
                        answered = its;
                        outcome
                    }
                    Err(_) => Ok(End {
                        interrupted: true,
                        ..End::left(128)
                    }),
                },
            })
            .collect()
    });

    // A stage that never started is the shell failing, not the pipeline
    // reporting: say so, and let 126 stand as the status however the last stage
    // ended.
    let mut unstarted = false;
    for outcome in &outcomes {
        if matches!(outcome, Err(StageError::Allocation)) {
            return Err(Sig::Allocation);
        }
        if let Err(StageError::Unstarted(e)) = outcome {
            let _ = exec::diag(sh, &format!("pipeline stage did not start: {e}"));
            unstarted = true;
        }
    }
    // UNWINDS rather than returning a status, exactly as a pipe this could not
    // create does. A status would be `!`'s to negate, and `! cmd | cmd` turning
    // the shell's own inability to run the pipeline into SUCCESS is the one
    // answer a caller must never get. Reported above, one line per stage.
    if unstarted {
        return Err(Sig::Abort(126));
    }

    // The pipeline's status is the LAST stage's (POSIX), or under `pipefail`
    // the rightmost stage that failed (pinned by builtin.rs's `pipefail_*`
    // tests). An interrupt anywhere in it ends the
    // pipeline, and is asked the same boundary question every other clone is
    // -- once, out here, with every stage's clone already dropped and its
    // dispositions back. An interactive shell asks the last stage alone, as bash
    // does: in `yes | less` the interrupt is `less`'s, and `yes` died of it. So does
    // a script that goes on after it.
    let earlier = match sh.listening() {
        Interrupts::Fatal => 0,
        _ => outcomes.len().saturating_sub(1),
    };
    let interrupted = outcomes.iter().skip(earlier).find_map(|o| match o {
        Ok(end) if end.interrupted => Some(end.status),
        _ => None,
    });
    // Eight bits, as `set_status` stores it: an `exit 256` stage is a 0, so it
    // must not be the failure `pipefail` picks over an earlier real one.
    let status_of = |o: &Result<End, StageError>| match o {
        Ok(end) => end.status & 0xff,
        Err(StageError::Unstarted(_)) => 126,
        Err(StageError::Allocation) => 1,
    };
    let last_status = if sh.opts.pipefail {
        outcomes
            .iter()
            .rev()
            .map(status_of)
            .find(|&code| code != 0)
            .unwrap_or(0)
    } else {
        outcomes.last().map_or(0, status_of)
    };
    sh.set_pipestatus(outcomes.iter().map(status_of))?;
    let killed = matches!(outcomes.last(), Some(Ok(end)) if end.killed);
    sh.killed = sh.is_last() && killed;
    if let Some(code) = interrupted {
        if dies_of_interrupt(sh) {
            return Err(Sig::Interrupt(code));
        }
    }
    sh.interrupts.adopt(answered);
    sh.set_status(last_status);
    Ok(())
}

/// `( list )`: run in a cloned shell so nothing the subshell does — variables,
/// cwd, options, traps — is visible afterward. Only `$?` comes back.
pub fn run_subshell(sh: &mut Shell, body: &List, redirs: &[Redir]) -> R<()> {
    // The redirections belong to the SUBSHELL's environment, so apply them to the
    // clone — never the parent. Otherwise a target-word side effect leaks out
    // (`unset x; (:) >${x:=/dev/null}; echo ${x-unset}` must print `unset`). The
    // clone is discarded afterward, so its fd table needs no restore.
    let mut child = fork_shell(sh);
    if let (true, Some(member), Some(own)) = (sh.is_last(), &mut child.group, &mut sh.group) {
        own.hand_part(member);
    }
    let result = match apply_redirs(&mut child, redirs) {
        Ok(RedirOutcome::Applied(_saved)) => exec::run_whole(&mut child, body),
        // A failed redirection skips the subshell body, and reports the fatal
        // status the child would have died of rather than the 1 `apply_redirs`
        // left — see `FATAL_REDIR_ERROR`. It also trips `set -e` where a brace
        // group's does not: ash's parser leaves a subshell's redirections on the
        // `NSUBSHELL` node instead of wrapping it in an `NREDIR`, and `NSUBSHELL`
        // reaches `checkexit`.
        Ok(RedirOutcome::Failed) => Err(Sig::Exit(FATAL_REDIR_ERROR)),
        // Anything FATAL in a target word is confined to the subshell here, and
        // that is a DIVERGENCE rather than the rule: ash calls `expredir` in
        // `evalsubshell` BEFORE it forks, so it ends the whole shell where this
        // ends a clone. Two rules reach this arm — an expansion error
        // (`( : ) >${nope:?}`) and, since the ambiguous target became fatal, a
        // classification one (`( : ) 2>&/nope/x`); both print and carry on here
        // where ash exits 2. Left as it is rather than fixed in passing: hoisting
        // the classification into the parent is the two-phase split, not a line.
        // bash and zsh side with td-sh on both, so ash is alone in the shape.
        Err(sig) => Err(sig),
    };
    let end = exec::end_environment(&mut child, result)?;
    sh.killed = sh.is_last() && end.killed;
    // An interrupt is NOT the subshell's to keep: the terminal signals
    // the whole foreground group, so a forked one would have died with
    // its parent rather than reporting a status to it.
    if end.interrupted {
        return leave_clone(sh, child, end.status);
    }
    sh.interrupts.adopt(child.answered());
    sh.set_status(end.status);
    Ok(())
}

/// Run `&`'s operand, which is not always the same as running the list. ash wraps
/// that operand in an `NREDIR` only when it is not one already, so a bare compound
/// carrying its OWN redirections keeps them and is merely retyped to `NBACKGND` —
/// a node `evalsubshell` runs, applying those redirections in the forked child
/// with the plain `redirect`. A failure is therefore the fatal one, and reports
/// what a subshell's does; the same compound backgrounded through anything with a
/// node of its own — a simple command, a pipeline, an and-or, a subshell — is
/// wrapped and keeps `REDIR_ERROR`.
///
/// The caller is already the job's own shell, so the redirections are applied to
/// it and never restored, as a subshell's are to its clone.
///
/// A DIVERGENCE rides on that, the same one `run_subshell` carries: ash calls
/// `expredir` in the PARENT, before it forks, so the target words expand there.
/// `unset x; { :; } >${x:=/dev/null} &` leaves `x` set under ash and unset here,
/// `{ :; } <${nope?} &` ends the whole shell there, and so does
/// `{ :; } 2>&/nope/x &` since the ambiguous target became fatal — the same
/// classification half `run_subshell` names. It is specific to this
/// node — `( : ) <${nope?} &` and `true <${nope?} &` both agree, because `&`
/// wraps those and the `NBACKGND` it makes carries no redirections at all.
/// This arm reaches the redirections before `run_pipeline` and `run_command`
/// would, so it owes the three things they do around one: `-n` must not run,
/// the command's own line must be published before anything expands under it,
/// and a diagnostic that met a broken stderr must still end the shell.
pub fn run_background_operand(sh: &mut Shell, and_or: &AndOr) -> R<()> {
    // Applying a redirection IS running — an output target would be created or
    // truncated — so `-n` takes the ordinary route rather than deciding here.
    // `run_list` guards the one caller, so this is this function's own entry
    // condition rather than a live path.
    if sh.opts.noexec {
        return exec::run_and_or(sh, and_or);
    }
    let Some((cmd, redirs, line)) = bare_redirected_compound(and_or) else {
        return exec::run_and_or(sh, and_or);
    };
    // Before the redirections, which expand under it: `{ :; } >"f$LINENO" &`
    // names the compound's own line, as it does in every other position.
    sh.set_lineno(line);
    match apply_redirs(sh, &redirs)? {
        RedirOutcome::Applied(_saved) => exec::run_command(sh, &cmd),
        RedirOutcome::Failed => {
            sh.set_status(FATAL_REDIR_ERROR);
            // `run_command`'s tail, which the failure skips past.
            exec::epipe_pending(sh)
        }
    }
}

/// `&`'s operand as ash's parser leaves it: `Some` only for the one shape it does
/// not wrap, a single un-negated one-stage pipeline whose command is a compound
/// carrying redirections. The compound comes back with them REMOVED, since the
/// caller applies them itself — a clone of one command node, on the path that
/// starts a thread anyway. The line comes back with it because the caller
/// publishes it, and it is the node ash retypes: the INNERMOST one, when a
/// transparent brace group was seen through to get here.
fn bare_redirected_compound(and_or: &AndOr) -> Option<(Cmd, Vec<Redir>, u32)> {
    let mut current = and_or;
    let stage = loop {
        // A timed pipeline is wrapped too, so that `run_pipeline` is what runs
        // it and there is a report.
        if !current.rest.is_empty() || current.first.bang || current.first.time.is_some() {
            return None;
        }
        let [stage] = current.first.cmds.as_slice() else {
            return None;
        };
        match &stage.cmd {
            // A brace group with no redirections of ITS OWN is not a node at all
            // — ash's `parse_command` returns the list for `{ list; }` and wraps
            // nothing — so `&` sees straight through it to what is inside. Only a
            // single sequential item: two would be an `NSEMI`, which does get
            // wrapped. Iterative because the nesting is the script's to choose.
            Cmd::Group { body, redirs } if redirs.is_empty() => match body.items.as_slice() {
                [(inner, Sep::Seq)] => current = inner,
                _ => return None,
            },
            _ => break stage,
        }
    };
    if !is_own_redirected_compound(&stage.cmd) {
        return None;
    }
    let mut cmd = stage.cmd.clone();
    let redirs = match &mut cmd {
        Cmd::Group { redirs, .. }
        | Cmd::If { redirs, .. }
        | Cmd::For { redirs, .. }
        | Cmd::Loop { redirs, .. }
        | Cmd::Case { redirs, .. } => std::mem::take(redirs),
        // Unreachable past the check above, which is the exhaustive one. The
        // roster being stated twice is what makes either statement of it safe
        // alone: each refuses what the other would admit, so widening it takes
        // an edit to both.
        _ => return None,
    };
    Some((cmd, redirs, stage.line))
}

/// Whether a command is a compound carrying redirections of its own, decided on a
/// BORROW: EVERY background job reaches the test above, and only some are the
/// shape, so a declined operand must not pay for a deep copy of its whole command
/// tree. Measured at 60 spawns of a 270 KB body, cloning first cost `( big ) &`
/// half as much again.
///
/// This is the exhaustive match, so a new `Cmd` variant is a compile error until
/// someone says which side of ash's rule it falls on.
fn is_own_redirected_compound(cmd: &Cmd) -> bool {
    match cmd {
        Cmd::Group { redirs, .. }
        | Cmd::If { redirs, .. }
        | Cmd::For { redirs, .. }
        | Cmd::Loop { redirs, .. }
        | Cmd::Case { redirs, .. } => !redirs.is_empty(),
        // `Simple`/`Cond` are `NCMD` and `Subshell` is `NSUBSHELL`; each has a node
        // of its own, so `&` wraps it. A subshell still reports the fatal status,
        // but through `run_subshell` rather than here.
        Cmd::Simple { .. }
        | Cmd::Cond { .. }
        | Cmd::Arith { .. }
        | Cmd::Subshell { .. }
        | Cmd::FuncDef { .. } => false,
    }
}

/// A SCRIPT's own SIGINT and SIGQUIT, ignored while a foreground child runs and
/// restored after it — which is what lets Ctrl-C end the COMMAND without ending
/// the shell. An interactive shell records the two signals instead and takes no
/// guard (`interrupt.rs`), and what follows is about scripts.
///
/// The child is unaffected, and that is the trick rather than an accident:
/// dispositions are copied when the process is created, and this is taken AFTER
/// `spawn` has returned, so the child already exists holding the `SIG_DFL` it was
/// created with. Ctrl-C therefore still kills `sleep 100`, and no longer kills the
/// shell waiting on it. The other order — ignoring first, spawning second — would
/// hand the child the ignore and make the command uninterruptible, which is the
/// failure this exists to avoid.
///
/// It covers the WAIT and nothing else. Between commands — expansion, PATH
/// resolution, the gap after `spawn` returns, and any builtin that blocks, `read`
/// most of all — the shell is back at `SIG_DFL` and a signal there still ends it.
/// That is what a script is for: Ctrl-C ends it. A signal landing INSIDE the
/// guard with nothing left to die of it is lost outright.
///
/// So none is taken for `kill`. It is a builtin elsewhere, and sends this shell a
/// signal that no child dies of, by which the shell is to end.
///
/// A disposition is PROCESS-global, so the guard is REFERENCE-COUNTED rather than
/// per-command: the outermost holder takes it, and the last one out puts it back.
///
/// Today nothing reaches a second `hold`, and saying otherwise would be the
/// second wrong claim about this mechanism. `hold` returns early for any
/// CONCURRENT shell BEFORE touching the count — a pipeline stage or a background
/// job — `fork_shell` carries `concurrent` into every nested shell of one, and
/// the sole non-test caller is `exec_external`,
/// between whose `hold` and drop no shell code runs. So the depth is 0 or 1 and
/// the branch that adds a reference is unreachable outside tests. It is kept
/// because the property it enforces is what a SECOND caller would need and cannot
/// be seen to be missing from the call site that adds one — not because it fixes
/// a live failure.
///
/// A signal IGNORED ON ENTRY is left alone: POSIX says the shell cannot reset one,
/// `may_set_signal` is what remembers that, and a shell that already ignores
/// SIGINT already survives this.
///
pub(crate) struct InterruptibleChild {
    /// Whether this guard holds a REFERENCE, and so owes one back. What was
    /// actually installed lives in `GUARD` rather than here: the dispositions
    /// are process-global, so with concurrent stages the record of what to put
    /// back has to be too.
    held: bool,
}

/// The process group a command runs in.
#[derive(Clone, Copy)]
enum Lead<'a> {
    /// The shell's.
    Shared,
    /// One of its own, as a prompt's foreground job.
    Own,
    /// The same, for the prompt's own `&`: it does not wait to be given the
    /// terminal.
    Behind,
    /// That of the job it is a part of.
    Join(&'a crate::group::Program),
}

/// Spawn a child that does NOT inherit the interrupt guard's ignore.
///
/// A disposition is copied when a process is CREATED, and with pipeline stages
/// running at once one stage's guard is up while a SIBLING spawns. That child
/// would be created holding `SIG_IGN` and no keystroke could reach it: measured
/// as `/bin/sh -c 'echo go; sleep 10' | { read x; sleep 10; }` surviving a group
/// SIGINT outright, where every other shell dies. It is the same
/// uninterruptible-command failure the guard's ORDER was chosen to avoid,
/// arriving by the one route ordering cannot close — the guard is not this
/// stage's.
///
/// A sibling's `trap '' INT` is the same bug by another route: that one really
/// does change the process, and stage two's child inherits an ignore stage two
/// never asked for -- `{ trap '' INT; echo go; sleep .4; } | { read x; sleep
/// 10; }` hung outright.
///
/// So rather than undoing the guard specifically, the spawn installs what THIS
/// shell wants its child to have and puts the process state back after, under
/// the guard's own lock so two stages cannot interleave here. That is POSIX's
/// rule stated directly — a signal this shell ignores is inherited ignored, so
/// `trap '' INT; cmd` still works, and everything else is default — and it
/// covers the guard and a sibling's trap with one rule instead of two.
///
/// The signals considered are `HELD`, every one the trap table marks IGNORED,
/// and every one this shell has actually INSTALLED an ignore for — which are the
/// only three ways the process can be holding a disposition that is not this
/// stage's intent. The third is not implied by the first two: a stage records a
/// trap without installing it, so `trap '' TERM; { trap - TERM; cmd; } | …`
/// leaves the process ignoring TERM while the stage's table no longer mentions
/// it, and the child would inherit an ignore the stage asked to be rid of. Every
/// other signal wants `SIG_DFL`, which is what an untouched one already is.
///
/// Over-approximating the set is safe and under-approximating is not, because
/// every candidate is compared against the kernel before anything is issued: a
/// signal already where this stage wants it costs one query and no change.
///
/// A signal that is not the shell's to move is skipped rather than asked for,
/// which is what keeps `trap '' CHLD` from auto-reaping the child whose status
/// this is about to wait for. `signal_get` answering `None` for a
/// handler-bearing signal is the second half of that: Rust's own SEGV/BUS
/// handlers cannot be replaced by this loop even briefly.
///
/// For signals the shell can catch, `execve` makes `Record` the default.
/// That protects the shell while a child starts with the default, except
/// for job stops which must reach the child even before `execve`.
///
/// A foreground child mostly opens none. What an interactive shell's background
/// jobs start ignores SIGINT and SIGQUIT, as POSIX has it for an asynchronous
/// list without job control: the job shares the terminal's foreground group, and
/// the operator's interrupt is for something else. An interrupt that arrives in
/// that window is lost, and has to be typed again.
///
/// A `controlled` child starts with `JOB_STOPS` at default even where the shell
/// was started with them ignored. Job control is this shell's to provide, and a
/// job that kept the ignore could not be suspended, or would have its reads
/// from the background fail with EIO instead of stopping it. ash and dash
/// likewise do not treat these three as ignored for good. `trap ''` still does.
fn spawn_uninherited(
    sh: &mut Shell,
    cmd: &mut Command,
    lead: Lead<'_>,
    gate: Option<&Gate>,
) -> std::io::Result<crate::fd_exec::Child> {
    let controlled = !matches!(lead, Lead::Shared);
    match lead {
        Lead::Shared => {}
        Lead::Own | Lead::Behind => drop(cmd.process_group(0)),
        Lead::Join(place) => place.enlist(cmd)?,
    }
    // What THIS shell wants its child to have, which is POSIX's rule: a signal
    // it ignores is inherited ignored, and everything else is default -- a
    // trapped signal included, since the handler is the shell's and the child
    // has none.
    let touched: Vec<u8> = sh
        .traps
        .iter()
        .filter(|(_, action)| action.is_empty())
        .map(|(sig, _)| *sig)
        .chain(sh.sig_installed.iter().copied())
        .filter(|sig| !HELD.contains(sig))
        .collect();
    let mut want: Vec<(u8, crate::sys::Disposition)> =
        Vec::with_capacity(HELD.len() + JOB_STOPS.len() + touched.len());
    let stops = if controlled { JOB_STOPS } else { &[] };
    for sig in HELD.iter().chain(stops).copied().chain(touched) {
        if want.iter().any(|(s, _)| *s == sig)
            || !(stops.contains(&sig) || crate::builtin::may_install(sh, sig))
        {
            continue;
        }
        let spared = sh.interrupts.is_deaf() && HELD.contains(&sig);
        let wanted = match sh.ignorer(sig) {
            // Neither is a controlled child's.
            Some(Ignorer::JobControl | Ignorer::Start) if controlled => {
                crate::sys::Disposition::Default
            }
            _ if spared => crate::sys::Disposition::Ignore,
            _ => crate::builtin::disposition(sh, sig),
        };
        want.push((sig, wanted));
    }

    // Under the guard's lock, so two stages cannot interleave here and neither
    // can race a guard being taken or given back.
    let Ok(_guard) = GUARD.lock() else {
        return crate::fd_exec::spawn(&sh.allowance, &sh.fds, &sh.cwd, cmd, gate);
    };
    let mut saved = Vec::with_capacity(want.len());
    for (sig, want) in &want {
        let Ok(Some(now)) = crate::sys::signal_get(*sig) else {
            continue;
        };
        let spared = now != crate::sys::Disposition::Default
            && !JOB_STOPS.contains(sig)
            && crate::sys::may_catch(*sig);
        let want = match want {
            crate::sys::Disposition::Default if spared => crate::sys::Disposition::Record,
            want => *want,
        };
        if now != want && crate::sys::signal_set(*sig, want).is_ok() {
            saved.push((*sig, now));
        }
    }
    let spawned = crate::fd_exec::spawn(&sh.allowance, &sh.fds, &sh.cwd, cmd, gate);
    for (sig, was) in saved {
        let _ = crate::sys::signal_set(sig, was);
    }
    spawned
}

/// The guard's process-global state, because the dispositions it moves are.
///
/// Pipeline stages run concurrently now, so two of them can be waiting on an
/// external command at once. Each taking and restoring the disposition
/// independently would have the FIRST to finish hand `SIG_DFL` back while the
/// second is still waiting — and the second's child, spawned after that, would
/// inherit it. The outermost holder takes it and the last one out puts it back.
struct GuardState {
    depth: u32,
    restore: [bool; HELD.len()],
}

static GUARD: Mutex<GuardState> = Mutex::new(GuardState {
    depth: 0,
    restore: [false; HELD.len()],
});

/// Move `signo` for good, and not while a spawn on another thread has moved it for
/// its child: that spawn would put back what it found, and undo this.
pub(crate) fn set_disposition(
    signo: u8,
    want: crate::sys::Disposition,
) -> Result<Option<crate::sys::Disposition>, String> {
    change_disposition(signo, || crate::sys::signal_set(signo, want))
}

fn change_disposition<T, E>(signo: u8, install: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    // Held where it is poisoned too: the lock is wanted, not the count.
    let mut guard = GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let previous = install()?;
    // Only a successful change supersedes what the guard must restore.
    for (restore, &held) in guard.restore.iter_mut().zip(HELD) {
        *restore &= held != signo;
    }
    Ok(previous)
}

/// Run `work` while no spawn on another thread has moved a disposition.
pub(crate) fn undisturbed<T>(work: impl FnOnce() -> T) -> T {
    // Held where it is poisoned too: the lock is wanted, not the count.
    let _guard = GUARD.lock();
    work()
}

/// Run `during` in the window a spawn opens when it moves `signo` to `want`.
#[cfg(test)]
pub(crate) fn in_a_spawns_window(signo: u8, want: crate::sys::Disposition, during: impl FnOnce()) {
    let _guard = GUARD.lock();
    let was = crate::sys::signal_set(signo, want);
    during();
    if let Ok(Some(was)) = was {
        let _ = crate::sys::signal_set(signo, was);
    }
}

impl InterruptibleChild {
    pub(crate) fn hold(sh: &mut Shell) -> Self {
        // NOT inside a pipeline. A disposition is process-global and a pipeline's
        // stages are threads of one process, so a guard taken by the stage
        // running `cat` covers the stage running `while :; do :; done` as well —
        // and that one can only ever be stopped by a signal. The result was a
        // pipeline nothing could interrupt and no in-band way out of it, which is
        // strictly worse than the death this guard replaces: `while :; do :;
        // done | cat` needed a SIGKILL from another terminal.
        //
        // So a script's pipeline is simply not covered: Ctrl-C ends it and the
        // script, as it does under bash. An interactive shell needs no cover.
        let prompts = sh.interrupts != Interrupts::Fatal && sh.caught_outside == 0;
        if sh.concurrent || prompts {
            return Self { held: false };
        }
        let Ok(mut guard) = GUARD.lock() else {
            return Self { held: false };
        };
        if guard.depth > 0 {
            // Already standing: the dispositions are what the outermost holder
            // made them, and this stage adds only a reference.
            guard.depth = guard.depth.saturating_add(1);
            return Self { held: true };
        }
        let mut restore = [false; HELD.len()];
        for (slot, &sig) in restore.iter_mut().zip(HELD) {
            // Not the shell's to change if someone handed it an ignore -- and
            // nothing to do in that case either, since an ignored signal cannot
            // kill it.
            if !crate::builtin::may_set_signal(sh, sig) {
                continue;
            }
            // ...and not this guard's to take if the SCRIPT has ignored it since:
            // `may_set_signal` answers about the disposition on ENTRY and is
            // cached there, so `trap '' INT` moves the kernel out from under it.
            // Restoring `SIG_DFL` over that would undo the operator's own trap on
            // the first external command it runs.
            //
            // This re-query SUBSUMES the entry check above for every reachable
            // state — a signal ignored on entry can never be moved to `Default`,
            // since `apply_disposition` refuses and this guard never installed it
            // — so deleting that check is invisible to any test. It stays because
            // it is the POSIX rule stated where the decision is made, and because
            // this one is about the kernel rather than about the shell's own
            // record; deleting THIS one is what breaks `trap '' INT`.
            if !matches!(
                crate::sys::signal_get(sig),
                Ok(Some(crate::sys::Disposition::Default))
            ) {
                continue;
            }
            // A kernel that refuses leaves the shell exactly as interruptible as
            // it was, which is the behaviour this replaces rather than a new one.
            *slot = crate::sys::signal_set(sig, crate::sys::Disposition::Ignore).is_ok();
        }
        guard.restore = restore;
        guard.depth = 1;
        Self { held: true }
    }
}

impl Drop for InterruptibleChild {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let Ok(mut guard) = GUARD.lock() else {
            return;
        };
        guard.depth = guard.depth.saturating_sub(1);
        // Not the LAST one out: another stage is still waiting on a child, and
        // handing the disposition back now would leave that one exposed and its
        // next child holding an inherited default.
        if guard.depth > 0 {
            return;
        }
        let restore = guard.restore;
        guard.restore = [false; HELD.len()];
        for (taken, &sig) in restore.iter().zip(HELD) {
            if *taken {
                // Only a signal the guard found at `SIG_DFL` and changed itself
                // is here, so `SIG_DFL` is what goes back. Asking for it outright
                // rather than replaying whatever the kernel handed back means an
                // answer this shell cannot express cannot leave a signal ignored
                // after the command.
                let _ = crate::sys::signal_set(sig, crate::sys::Disposition::Default);
            }
        }
    }
}

/// The signals a terminal's control characters raise at the whole foreground
/// process group, and so the ones that reach the shell beside the command the
/// operator meant them for. Ctrl-\ arrives exactly as Ctrl-C does, and a shell
/// that survived one and died on the other would be a coin toss from the
/// keyboard; dash and bash both outlive both. SIGQUIT is NOT abort-worthy: a
/// child killed by Ctrl-\ reports 131 and the enclosing script carries on, which
/// is what both references do -- only SIGINT unwinds a loop.
const HELD: &[u8] = crate::interrupt::KEYS;

const SIGTTIN: u8 = 21;
const EBADF: i32 = 9;

/// The signals that stop a job: SIGTSTP, SIGTTIN and SIGTTOU.
pub(crate) const JOB_STOPS: &[u8] = &[20, 21, 22];

/// The signal a terminal's interrupt character raises. The one definition in
/// the crate: `main.rs` reads it to decide whether the editor may treat Ctrl-C
/// as a keystroke, and a second copy would be a second thing to keep right.
pub(crate) const SIGINT: u8 = 2;

/// The file-creation mask, saved and put back on `Drop`.
///
/// It is the one piece of subshell state that is NOT in `Shell`: the mask lives
/// in the kernel, one per process. ash forks, so a subshell's `umask` cannot
/// reach the parent; td-sh's subshells are in-process clones, so the
/// save/restore a fork gives for free has to be explicit. Restoring on `Drop`
/// is what carries it across the `?`-shaped exits those bodies take.
/// Read the real mask once, while this is still the only thread.
///
/// `sys::umask_get` answers from the shell's own record, which has to start out
/// right: the record is seeded here rather than on first use, because "first
/// use" is `fork_shell`, and by the time a pipeline is forking stages there is
/// no safe moment to clear the mask even briefly. Called from `main` before the
/// shell runs anything.
pub(crate) fn prime_umask() {
    crate::sys::umask_prime();
}

struct UmaskScope {
    mask: u32,
    armed: bool,
}

impl UmaskScope {
    fn capture() -> Self {
        Self {
            mask: crate::sys::umask_get(),
            armed: true,
        }
    }

    /// Stand down, for a clone that never changed the mask. Sequentially that is
    /// a restore of the value already installed and so invisible; with stages
    /// running at once it is not, because the value installed may be a SIBLING's
    /// and putting the captured one back UNDOES that sibling's `umask` while it
    /// is still running. `umask 022; { umask 077; sleep .2; : >a; } | sleep .1`
    /// created `a` as 0644 rather than 0600 — the wrong direction, and asked for
    /// by neither stage.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UmaskScope {
    fn drop(&mut self) {
        // Nothing to report to: the mask was this process's a moment ago, so a
        // refusal here would mean the kernel changed its mind about a value it
        // already accepted.
        if self.armed {
            let _ = crate::sys::umask_set(self.mask);
        }
    }
}

/// A cloned shell environment and the process-state guards it cannot be
/// separated from.
///
/// They are bundled here rather than left to each caller because there is no way
/// to tell from a subshell's OUTPUT that either leaked -- a stray mask shows up
/// later in the permissions of a file some unrelated command creates, and a
/// stray `SIG_IGN` shows up as a child that will not die. So `fork_shell` hands
/// out no bare `Shell`: a subshell construct added later gets the save/restore
/// whether or not its author knew to ask. Derefs to `Shell`, so callers use it
/// as one.
pub struct Subshell {
    shell: Shell,
    mask: UmaskScope,
    _limits_guard: crate::limits::CloneGuard,
}

/// Put back every signal disposition this subshell changed.
///
/// The same argument as `UmaskScope`, for the other piece of subshell state that
/// lives in the kernel rather than in `Shell`: ash forks, so a subshell's `trap
/// '' INT` cannot reach the parent; td-sh's subshells are in-process clones, so
/// the restore a fork gives for free has to be explicit. Written on `Subshell`
/// itself rather than as a third field because the record is IN the shell --
/// `trap` runs against a `&mut Shell` and has no other place to leave it -- and
/// because `drop` runs before the fields do, so `mask` is still standing.
impl Drop for Subshell {
    fn drop(&mut self) {
        // The clone's own jobs are joined FIRST, and its descriptors released
        // before that, both for reasons the field order gives the top-level
        // shell: a job blocked on a descriptor only this clone holds would never
        // finish, and a job still running must not have the dispositions pulled
        // out from under it below. `( trap '' INT; cmd & )` is the case --
        // POSIX has an async list started by a shell that ignores INT go on
        // ignoring it, and restoring first both breaks that and races the
        // save/restore a job's own spawn does under `GUARD`.
        self.shell.fds.release();
        // Between the two for the same reason they are in this order: a JOB can
        // be blocked for EOF on an end this shell is holding -- it need only
        // have opened the path -- and waiting for that job first would wait for
        // a reader only this shell can release. The joins still come last, when
        // the `procsubs` field itself drops.
        self.shell.procsubs.release_all();
        let who = self.shell.listening();
        self.shell.procsubs.owed_by(who);
        if self.shell.jobs.join_threads(who).is_err() {
            self.shell.jobs.abandon();
        }
        // A clone that never set a mask has none to put back, and putting one
        // back anyway is how a stage came to undo a sibling's. `drop` runs
        // before the fields do, so the scope is still standing to be told.
        if !self.shell.umask_changed {
            self.mask.disarm();
        }
        // Nothing to report to, and nothing to decide: each entry holds what the
        // kernel itself handed back when this shell took the disposition over.
        while let Some((signo, ignored)) = self.shell.sig_undo.pop() {
            let want = if ignored {
                crate::sys::Disposition::Ignore
            } else {
                let shell = &self.shell;
                shell.interrupts.unignored(shell.caught_outside, signo)
            };
            let _ = set_disposition(signo, want);
        }
    }
}

impl std::ops::Deref for Subshell {
    type Target = Shell;
    fn deref(&self) -> &Shell {
        &self.shell
    }
}

impl std::ops::DerefMut for Subshell {
    fn deref_mut(&mut self) -> &mut Shell {
        &mut self.shell
    }
}

/// A child shell that shares the parent's open descriptors (so redirections and
/// captured output flow through) but owns an independent copy of the mutable
/// state a subshell must not leak back. Recursion/substitution counters and the
/// `errexit`-suppression depth are inherited: a subshell or command substitution
/// spawned while evaluating an `if`/`while` condition (or a non-final `&&`/`||`
/// operand) is still part of that suppressed context, so it must not exit on an
/// inner failure either.
pub fn fork_shell(sh: &mut Shell) -> Subshell {
    // Taken before the clone, so the guard's life spans the child's.
    let mask = UmaskScope::capture();
    let prompts = sh.prompts();
    let outer_jobs = sh
        .outer_jobs
        .as_mut()
        .or(prompts.then_some(&mut sh.jobs))
        .map(|jobs| jobs.seen(&sh.allowance))
        .transpose();
    let shell = Shell {
        allowance: sh.allowance.share(),
        #[cfg(test)]
        refusal_probe: sh.refusal_probe.as_ref().map(Arc::clone),
        allocation_refused: outer_jobs.is_err(),
        bash: sh.bash,
        capture: sh.capture.as_ref().map(Arc::clone),
        vars: sh.vars.clone(),
        funcs: sh.funcs.clone(),
        params: sh.params.clone(),
        arg0: sh.arg0.clone(),
        // Carried, not reset: a subshell is the same script at the same point,
        // and `( echo $LINENO )` reports the line the subshell is written on.
        lineno: sh.lineno,
        // Carried for that same reason: a subshell inherits ash's `commandname`
        // because `forkchild` copies the address space rather than clearing it,
        // so a diagnostic inside one is attributed where the fork happened.
        commandname: sh.commandname.clone(),
        // Carried for the same reason and observable in none: `interactive` is
        // cleared below, and the suppression rule is `!interactive ||
        // input_is_file`, so the first half already decides every subshell. It
        // is the address space's answer rather than a live input, and no test
        // pins it because nothing can see it.
        input_is_file: sh.input_is_file,
        funcline: sh.funcline,
        status: sh.status,
        last_bg: sh.last_bg,
        typed: None,
        // CLEARED, not carried: ash does this in `forkchild` with the comment
        // "or else $RANDOM repeats in child" (ash.c:5344), so a subshell reseeds
        // from its own pid rather than replaying the parent's sequence. The
        // DYNAMIC flag rides along in `vars`, which is cloned above.
        random: None,
        opts: sh.opts,
        cwd: sh.cwd.clone(),
        logical_cwd: sh.logical_cwd.clone(),
        fds: sh.fds.clone(),
        localvar_depth: sh.localvar_depth,
        // Carried, not dropped: a fork copies the frame, so a subshell is still
        // inside it and a `local` there for a name the function already declared
        // is a REPEAT. Restoring these only ever touches the clone's own map.
        locals: sh.locals.clone(),
        // A subshell cannot return through the parent's function frames.
        pending_rematch: None,
        pending_unwind: Vec::new(),
        local_operands: Vec::new(),
        pending_floor: 0,
        // A subshell's children inherit them too.
        opaque_env: sh.opaque_env.clone(),
        loop_depth: 0,
        run_depth: sh.run_depth,
        cmdsubst_count: sh.cmdsubst_count,
        killed: false,
        errexit_suppressed: sh.errexit_suppressed,
        interactive: false,
        interrupts: sh.for_clone(),
        group: sh.group.as_ref().map(crate::group::Member::share),
        // The process goes on ignoring them for the prompt, whichever of its
        // clones resets a trap.
        ignores_stops: sh.ignores_stops,
        // Carried, so a subshell inside a stage is still inside the pipeline.
        concurrent: sh.concurrent,
        // Fresh, never cloned: see the field's note.
        jobs: crate::jobs::Jobs::new(),
        offer: None,
        last_at: None,
        outer_jobs: outer_jobs.unwrap_or_default(),
        // NOT carried into the clone, exactly as `jobs` is not: the end an
        // entry holds belongs to the shell that opened it, and a clone that
        // dropped one would close a descriptor its parent is still naming.
        procsubs: ProcSubs::default(),
        procsub_seq: 0,
        // Inherited: a `$(...)` inside $PS4 runs in one of these, and it must
        // still know it is inside PS4 or the guard buys nothing.
        in_ps4: sh.in_ps4,
        getopts_optind: sh.getopts_optind,
        getopts_off: sh.getopts_off,
        // A subshell inherits the aliases but cannot publish one back (POSIX).
        aliases: sh.aliases.clone(),
        cloned: true,
        trap_status: None,
        // POSIX 2.12: a subshell resets the traps it inherited to their defaults,
        // so only one it sets ITSELF runs when its environment ends -- but one set
        // to IGNORE (dash's empty action) stays ignored, and keeps being reported.
        // The enclosing shell's handlers stay installed for the shared process.
        traps: sh
            .traps
            .iter()
            .filter(|(_, action)| action.is_empty())
            .map(|(signo, action)| (*signo, action.clone()))
            .collect(),
        caught: crate::interrupt::Caught::none(),
        caught_outside: sh.caught_outside | sh.caught.signals(),
        // Carried exactly as `fork(2)` copies dash's `sigmode`: the answer is
        // about how the PROCESS started, so a clone that re-derived it would
        // read back a disposition its own parent installed and mistake it for
        // one inherited from outside.
        sig_may_set: sh.sig_may_set.clone(),
        sig_installed: sh.sig_installed.clone(),
        stderr_epipe: std::sync::atomic::AtomicBool::new(false),
        umask_changed: false,
        owns_limits: false,
        sig_undo: Vec::new(),
    };
    Subshell {
        shell,
        mask,
        _limits_guard: crate::limits::CloneGuard::new(),
    }
}

/// `$(code)`: run `code` in a subshell with stdout captured to a buffer, and
/// return the captured bytes as text.
pub fn capture_stdout(sh: &mut Shell, code: &str, line: u32, backtick: bool) -> R<String> {
    let list = match crate::parser::parse_subst_body(
        &sh.allowance,
        code,
        &sh.aliases,
        line,
        backtick,
        sh.bash,
    ) {
        Ok(l) => l,
        Err(e) => return Err(sh.syntax_error(e)),
    };
    // ash makes no child for an empty body: `evalbackcmd` returns at
    // `if (n == NULL)` (ash.c:6608) before it forks. So a substitution that ran
    // NOTHING answers 0, where the subshell would otherwise report the status
    // it inherited. An empty body is not only a body that ended at a closer --
    // an empty backtick pair and an empty `$( )` are two more, and both were
    // already reporting the previous command's status.
    if list.items.is_empty() {
        sh.set_status(0);
        return Ok(String::new());
    }
    sh.offer = None;
    let buf = Arc::new(Mutex::new(CaptureBuffer::default()));
    let mut child = fork_shell(sh);
    child.capture = Some(Arc::clone(&buf));
    child.fds.set(1, Fd::WriteBuf(buf.clone()));
    let outcome = exec::run_list(&mut child, &list);
    // Never in the place of `sh`, which has only the status from it.
    let end = exec::end_environment(&mut child, outcome)?;
    // `x=$(sleep 100)` interrupted is the enclosing script's interrupt too,
    // for the same reason a subshell's is: one signal, one process group.
    // When it does not come out, the substitution ends with whatever it had
    // already written -- which is what a killed fork's pipe would hold.
    if end.interrupted {
        leave_clone(sh, child, end.status)?;
        return read_capture(sh, &buf);
    }
    sh.interrupts.adopt(child.answered());
    // BEFORE the buffer is read, because dropping the clone is what joins the
    // background jobs it started and they write into that same buffer:
    // `x=$( { sleep .1; echo hi; } & )` is `hi` in bash, whose substitution reads
    // the pipe until the JOB closes its inherited end too. Reading first would
    // capture whatever had happened to arrive.
    drop(child);
    exec::interrupt_pending(sh)?;
    // Command substitution updates $? of the enclosing shell.
    sh.set_status(end.status);
    read_capture(sh, &buf)
}

/// The captured bytes of a command substitution, as text.
fn read_capture(sh: &mut Shell, buf: &Arc<Mutex<CaptureBuffer>>) -> R<String> {
    let mut capture = buf
        .lock()
        .map_err(|_| sh.fatal("command substitution: poisoned capture buffer", 1))?;
    if capture.refused {
        return Err(Sig::Allocation);
    }
    match String::from_utf8(std::mem::take(&mut capture.bytes)) {
        Ok(text) => Ok(text),
        Err(e) => {
            let mut text = String::new();
            for chunk in e.as_bytes().utf8_chunks() {
                crate::allocation::push_str_in(&sh.allowance, &mut text, chunk.valid())
                    .map_err(exec::oom)?;
                if !chunk.invalid().is_empty() {
                    crate::allocation::push_str_in(&sh.allowance, &mut text, "\u{fffd}")
                        .map_err(exec::oom)?;
                }
            }
            Ok(text)
        }
    }
}

/// One live process substitution: this shell's own end of the pipe between it
/// and the body, and the thread running that body.
///
/// The end stays OPEN across the command whose word names it, and closes the
/// moment that command is done -- the same point ash pops its own.
///
/// What a word naming it does AFTERWARDS is not this shell's to promise, and
/// `dev_fd_path` is where that is written down: the descriptor number goes
/// straight back into circulation, so a stale word names whatever this shell
/// has opened since. It does not reliably fail. Measured in review:
/// `f=<(echo A); exec 3< secret; cat $f` prints the secret file.
pub struct ProcSub {
    /// Which command opened this one, as a number that only ever grows. A
    /// POSITION in the list served until entries could be reaped out of the
    /// middle: removing one shifts every later entry down, and a mark taken as
    /// a length then names the wrong place. A sequence number is not a place.
    seq: u64,
    /// Behind an `Option` because closing the end and waiting for the body are
    /// two events, not one: the end goes at the end of the COMMAND that named
    /// it, and the wait is owed at the end of the shell ENVIRONMENT.
    ours: Option<File>,
    job: Option<Worker<bool>>,
    /// The interrupts of the shell that owes the wait.
    who: Interrupts,
}

impl ProcSub {
    /// Let go of this shell's end: the body can reach EOF or EPIPE from here,
    /// and the path stops resolving.
    fn release(&mut self) {
        self.ours = None;
    }

    /// Wait for the body, unless an interrupt ends the wait first.
    fn join_refused(&mut self) -> bool {
        self.job
            .take()
            .filter(|job| job.wait(self.who).is_ok())
            .and_then(|job| job.finish().ok())
            == Some(true)
    }

    /// Whether this shell has already let its end go, so nothing can name the
    /// descriptor any more and only the body is still owed anything.
    fn spent(&self) -> bool {
        self.ours.is_none()
    }

    /// Whether the body has already ended, so joining it cannot block.
    fn ended(&self) -> bool {
        self.job.as_ref().is_none_or(Worker::is_finished)
    }
}

/// Every process substitution one shell has open, oldest first.
///
/// A type of its own for one reason, and it is the reason `close_procsubs`
/// releases every end before it waits for any body: a body's shell is a CLONE
/// of this shell's descriptor table, so it can be holding a copy of a SIBLING's
/// end. `exec 3> >(cat)` puts a write end of the first body's pipe at
/// descriptor 3, and the `for f in >(cat)` after it hands the second body a
/// table with that descriptor still in it -- so waiting for the FIRST body
/// while the second's end was still open waited for an EOF only the second
/// could release. Measured as a hang, at teardown, which is the one place a
/// bare `Vec` would have done the joins one entry at a time.
#[derive(Default)]
pub struct ProcSubs(Vec<ProcSub>);

impl ProcSubs {
    /// How many are still live. The shell itself never asks -- which is why
    /// this is `cfg(test)` rather than merely unused -- but the test that pins
    /// reaping has no other way to see that the list is not growing.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// How many still HOLD their end, so a word can still name them. The
    /// difference from `len` is the entries this shell has finished with and
    /// has not yet been able to join.
    #[cfg(test)]
    pub fn live(&self) -> usize {
        self.0.iter().filter(|ps| !ps.spent()).count()
    }
}

impl ProcSubs {
    /// Let go of every end without waiting for anything. The release and the
    /// wait are separable, and one caller needs them apart: a shell environment
    /// ending has to let go BEFORE it joins its background jobs, because a job
    /// that opened one of these paths is a reader this shell is holding open.
    /// Found in review as a hang, `for f in >(cat); do cat $f & done`.
    pub(crate) fn release_all(&mut self) {
        for ps in &mut self.0 {
            ps.release();
        }
    }

    /// Have an interrupt end the waits as it would end `who`: the shell that owes
    /// them may have changed its traps, or answered one, since it opened these.
    fn owed_by(&mut self, who: Interrupts) {
        for ps in &mut self.0 {
            ps.who = who;
        }
    }

    pub(super) fn finish(
        &mut self,
        fds: &mut Fds,
        jobs: &mut crate::jobs::Jobs,
        who: Interrupts,
    ) -> bool {
        if self.0.is_empty() {
            return false;
        }
        fds.release();
        self.release_all();
        self.owed_by(who);
        if jobs.join_threads(who).is_err() {
            jobs.abandon();
        }
        let mut refused = false;
        for mut worker in self.0.drain(..) {
            refused |= worker.join_refused();
        }
        refused
    }
}

impl Drop for ProcSubs {
    fn drop(&mut self) {
        // Phase one. Phase two is the `Vec`'s own drop, which runs after this
        // and joins each body -- by which time no end this shell holds can be
        // the one a body is waiting on.
        self.release_all();
    }
}

impl Drop for ProcSub {
    fn drop(&mut self) {
        self.release();
        // JOINED, where ash leaves the child it forked running. A thread has no
        // parent to be reparented to, so a body abandoned at process exit takes
        // output with it that ash's orphan would still have written -- and one
        // shape needs it here rather than at exit: `x=$( { echo a; } > >(cat) )`
        // is `[a]` in ash, whose substitution reads the capture pipe until the
        // BODY closes its inherited end too (measured, sleep included). This is
        // the same trade `&` already makes; `Subshell::drop` waits its jobs.
        self.join_refused();
    }
}

/// `<(cmd)` / `>(cmd)`: start `cmd` concurrently and answer the path naming the
/// end of the pipe that the command being expanded reads from or writes to.
///
/// `write` is the `>(` direction: the body READS what the outer command writes,
/// so the body gets descriptor 0 and this shell keeps the write end.
pub fn open_procsub(sh: &mut Shell, code: &str, write: bool, line: u32) -> R<String> {
    // `false`: there is no backtick spelling of a process substitution, and ash
    // refuses a closing word in one (`echo <(fi)` is a syntax error there).
    let list = match crate::parser::parse_subst_body(
        &sh.allowance,
        code,
        &sh.aliases,
        line,
        false,
        sh.bash,
    ) {
        Ok(l) => l,
        Err(e) => return Err(sh.syntax_error(e)),
    };
    // ash makes neither pipe nor child for an empty body: `evalbackcmd` leaves
    // `result->fd` at -1 and the word becomes the path of a descriptor that
    // cannot exist. `echo <( )` prints `/dev/fd/-1` and `cat <( )` fails with
    // ENOENT -- both measured, and both are what formatting -1 like any other
    // number gives.
    if list.items.is_empty() {
        return Ok(dev_fd_path(-1));
    }
    sh.offer = None;
    let (r, w) = match std::io::pipe() {
        Ok(ends) => ends,
        Err(e) => {
            let why = exec::strerror(&e);
            return Err(sh.fatal(&format!("cannot create pipe: {why}"), 1));
        }
    };
    let (ours, theirs, theirs_at) = if write {
        (
            File::from(OwnedFd::from(w)),
            File::from(OwnedFd::from(r)),
            0,
        )
    } else {
        (
            File::from(OwnedFd::from(r)),
            File::from(OwnedFd::from(w)),
            1,
        )
    };
    let raw = ours.as_raw_fd();
    let mut child = fork_shell(sh);
    // A body is `concurrent` for `jobs::spawn`'s reason: the interrupt guard and
    // the process's signal dispositions are one cell shared with whatever else
    // is running, and neither is a body's to take.
    child.concurrent = true;
    child.fds.set(theirs_at, Fd::File(Arc::new(theirs)));
    // `Builder`, not `thread::spawn`, which PANICS when the OS cannot make a
    // thread -- and how many substitutions a command names is whatever the
    // operator wrote. What the refusal is then REPORTED as is the pipe failure
    // above and not `run_pipeline`'s per-stage 126: a substitution that never
    // started leaves a word with nothing to name, so the expansion has no
    // answer to give and this ends the command like any other fatal expansion
    // error.
    let started = Worker::start(
        std::thread::Builder::new().stack_size(SHELL_THREAD_STACK),
        move || {
            let mut child = child;
            let result = exec::run_list(&mut child, &list);
            // There is no caller left on this thread for its status, nor for an
            // interrupt: the body took no guard, so the signal that ended it
            // reached the whole process anyway.
            let _ = exec::end_environment(&mut child, result);
            child.allocation_refused
        },
    );
    let job = match started {
        Ok(job) => job,
        Err(e) => return Err(sh.fatal(&format!("cannot create thread: {e}"), 1)),
    };
    let seq = sh.procsub_seq;
    sh.procsub_seq = seq.saturating_add(1);
    sh.procsubs.0.push(ProcSub {
        seq,
        ours: Some(ours),
        job: Some(job),
        who: sh.listening(),
    });
    Ok(dev_fd_path(raw))
}

/// The path that names descriptor `fd` OF THIS PROCESS.
///
/// ash writes `/dev/fd/64`, and `/dev/fd` is a symlink to `/proc/self/fd`, so
/// its word resolves only in a process that INHERITED the descriptor -- which
/// ash's children do, `F_DUPFD` leaving close-on-exec clear (ash.c:6640). Every
/// descriptor `std` opens has that flag SET, and safe `std` cannot clear it.
///
/// Clearing it was built and measured and is worse than naming the process. The
/// flag lives on the descriptor, the descriptor table belongs to the PROCESS,
/// and this shell's subshells are THREADS -- so clearing it hands the end to
/// every `execve` the shell makes next, the body's own included, where a forking
/// shell's body cannot see a descriptor its table predates. Two hangs came of
/// it, both measured: `seq 3 > >(tac)` gave `tac` a copy of the write end of its
/// own input and it waited for an EOF only it could send, and
/// `head -n 1 <(seq 100000)` gave `seq` a copy of the read end of its own output
/// and it blocked on a full pipe with itself as the only reader.
///
/// Naming the process needs no flag, leaks no descriptor into any child, and
/// reads the same in both directions -- so `tee >(wc -c)` is served, which
/// clearing the flag could not have served without the same race. It costs the
/// TEXT of the word: `/proc/1234/fd/5` where ash writes `/dev/fd/64`. Nothing in
/// the corpus reads it, and what it names is the same pipe.
///
/// `-1` is the empty body's, and formats like any other number into a path that
/// cannot open -- which is ash's answer to `<( )` as well.
fn dev_fd_path(fd: std::os::fd::RawFd) -> String {
    format!("/proc/{}/fd/{fd}", std::process::id())
}

/// End every process substitution this shell opened at or after `mark`: close
/// this shell's end of each, then reap whatever is finished with.
///
/// The closes all happen before any reaping, but what makes THIS function safe
/// is the `ended()` guard below and not the order: a join it reaches cannot
/// block on anything, sibling-held or not. The order is `ProcSubs::drop`'s
/// requirement, where the join is unguarded, and the two are written alike so
/// that reading one teaches the other. Review found the reason misattributed
/// here.
///
/// The reaping sweeps the WHOLE list and not just what this command opened, and
/// that is not tidiness. A body has almost never finished by the time the
/// command that opened it has: the outer command sees EOF the instant the body
/// lets its end go, which is the last thing that thread does, so a check here
/// loses that race nearly every time. Reaping above `mark` alone therefore left
/// every entry behind, and `while true; do cat <(echo x); done` accumulated one
/// unjoined thread -- an 8 MiB stack apiece -- per iteration, without bound.
/// Both reviewers found it; one measured 200 iterations at 9.7 GB of address
/// space.
///
/// SPENT and ended, never merely ended: an entry still holding its end can be
/// named by a word this shell has already expanded, and a `for` list's outlives
/// every command in the body by design. That pair is also what keeps `mark`
/// meaningful --
/// an entry below a live mark is one no completed frame has released, so it is
/// never spent, so the sweep never moves it.
///
/// What is NOT joined here is a body that has not ended. That is owed to the
/// end of the shell environment, where `fds` has first let go of every copy of
/// the descriptor a body might still be waiting on: `exec 3> >(cat)` keeps a
/// writer on fd 3 long after the `exec` itself is over, and joining there
/// deadlocked (measured) where ash, which waits for nothing, prints `hi`.
pub fn close_procsubs(sh: &mut Shell, mark: u64) -> R<()> {
    for ps in &mut sh.procsubs.0 {
        if ps.seq >= mark {
            ps.release();
        }
    }
    let mut refused = false;
    sh.procsubs.0.retain_mut(|worker| {
        if worker.spent() && worker.ended() {
            refused |= worker.join_refused();
            false
        } else {
            true
        }
    });
    if refused {
        Err(Sig::Allocation)
    } else {
        Ok(())
    }
}

/// `exec command …`: replace this shell process with `command`.
///
/// Returns only if the command cannot be run at all — a real `execve` never comes
/// back. Falls back to run-then-exit when a descriptor is one of the shell's
/// in-process buffers (a pipeline stage or command substitution): those bytes have
/// no kernel descriptor to hand over, so the command is run normally and the shell
/// exits with its status, which is what the caller would have observed anyway.
/// `arg0` is `exec -a NAME`'s override. It names the replacement without
/// changing which program is FOUND, deliberately unlike ash (ash.c:8354).
pub fn exec_replace(sh: &mut Shell, argv: &[String], arg0: Option<&str>) -> R<()> {
    let Some(program) = argv.first() else {
        return Ok(());
    };
    let resolved = match resolve_program(sh, program, None) {
        Ok(p) => p,
        Err(seen) => {
            let (why, code) = seen.as_exec();
            let _ = exec::diag(sh, &format!("{program}: {why}"));
            return failed_exec(sh, code);
        }
    };
    // A clone shares this process, and a capture needs its drain through the wait.
    let needs_pump = sh.fds.slots().any(|(_, fd)| matches!(fd, Fd::WriteBuf(_)));
    if sh.cloned || needs_pump {
        run_external(sh, argv, None, arg0, true)?;
        return Err(Sig::Exit(sh.status));
    }

    // `exec` is the one exit a join cannot follow: `execve` replaces the image,
    // so every job thread stops mid-instruction and whatever it had left to
    // write is gone. Joined here rather than lost, which is what "a shell
    // outlives the jobs it started" says everywhere else -- and the cost is the
    // same one that invariant carries, a shell that does not hand over while
    // such a job runs.
    let who = sh.listening();
    sh.jobs
        .join_threads(who)
        .map_err(|_| sh.wait_interrupted())?;

    let file = sh.cwd.program(&sh.allowance, resolved.as_os_str());
    let mut cmd = external_command(
        sh,
        &file.map_err(|_| Sig::Allocation)?,
        arg0.unwrap_or(program),
        argv.iter().skip(1).map(OsStr::new),
    );
    // The shell leaves from here on, also where this fails.
    sh.jobs.end_stopped();
    #[cfg(test)]
    sh.refuse_for_test();
    let ignored_stops = sh.ignores_stops;
    if ignored_stops {
        crate::builtin::ignore_stops(sh, false);
    }
    // Safe: `CommandExt::exec` returns the error rather than trapping it.
    let e = crate::fd_exec::replace(&sh.allowance, &sh.fds, Some(&sh.cwd), &mut cmd);
    if ignored_stops {
        crate::builtin::ignore_stops(sh, true);
    }
    if e.kind() == std::io::ErrorKind::OutOfMemory {
        let code = sh.allocation_status();
        return failed_exec(sh, code);
    }
    let (why, code) = exec_failure(&e);
    let _ = exec::diag(sh, &format!("{program}: {why}"));
    failed_exec(sh, code)
}

/// A failed `exec` ends the shell, interactive or not: dash and busybox-ash both
/// clear `iflag` before handing over, and by the time `CommandExt::exec` reports
/// failure it has already applied the redirections to the REAL descriptors, so
/// carrying on would leave the shell rewired.
fn failed_exec(sh: &mut Shell, code: i32) -> R<()> {
    sh.set_status(code);
    Err(Sig::Exit(code))
}

/// Where Linux names the running binary, for a script without `#!`. That
/// path needs `/proc` mounted; without it the retry fails as
/// ash's does (busybox's default `CONFIG_BUSYBOX_EXEC_PATH` is the same
/// file), reporting the script `not found`.
pub(super) const SELF_EXE: &str = "/proc/self/exe";

/// Whether `text` is `raw` with U+FFFD for what does not decode.
fn reads_as(raw: &OsStr, text: &str) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut rest = Some(text);
    for chunk in raw.as_bytes().utf8_chunks() {
        rest = rest.and_then(|text| text.strip_prefix(chunk.valid()));
        if !chunk.invalid().is_empty() {
            rest = rest.and_then(|text| text.strip_prefix('\u{fffd}'));
        }
    }
    rest == Some("")
}

/// A `Command` for `program`, with the exported environment, the cwd and
/// stdio wired to the descriptor table -- a pipe where `piped` says the
/// shell bridges that descriptor itself.
fn external_command<'a>(
    sh: &Shell,
    program: &OsStr,
    arg0: &str,
    args: impl Iterator<Item = &'a OsStr>,
) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.arg0(arg0).args(args);
    cmd.env_clear();
    for (k, v) in sh.exported_env() {
        // Still the value it was handed, which the shell reads less exactly.
        let mut handed = sh.opaque_env.iter().filter(|(name, _)| *name == *k);
        match handed.find(|(_, raw)| reads_as(raw, &v)) {
            Some((_, raw)) => cmd.env(k, raw),
            None => cmd.env(k, v),
        };
    }
    // Names the shell cannot spell still belong to the environment it was handed.
    for (k, v) in &sh.opaque_env {
        if k.to_str().is_none() {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(sh.cwd.reach());
    cmd
}

/// Whether a file the kernel refused is one to run as a script. Not when
/// it is plainly BINARY -- a NUL before the first newline of its first 80
/// bytes, bash's test -- since a foreign-architecture or truncated ELF
/// would otherwise come back as a UTF-8 complaint from the child shell
/// rather than the `Exec format error` (126) it is. ash has no such test
/// and reports the ELF's first line as a command not found.
///
/// Never under `cargo test`, where `/proc/self/exe` is the TEST binary and
/// would take the script's name as a test filter and run the suite again.
fn runs_as_script(path: &std::path::Path) -> bool {
    if cfg!(test) {
        return false;
    }
    let mut head = [0u8; 80];
    let n = File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    let head = head.get(..n).unwrap_or(&[]);
    let line = head.split(|b| *b == b'\n').next().unwrap_or(head);
    !line.contains(&0)
}

/// The name a script without `#!` is handed as its `$0`: the word itself when
/// it has a slash, else the PATH entry it was found under AS WRITTEN joined to
/// it -- `d/s` for `PATH=d` and `d//s` for `PATH=d/`, never this shell's
/// absolute resolution of it, as ash's `padvance` builds it. An empty entry
/// is the bare name. The child runs in the shell's cwd, so a relative name
/// finds the same file.
fn script_name(
    sh: &Shell,
    program: &str,
    path: Option<&str>,
    resolved: &std::path::Path,
) -> String {
    if program.contains('/') {
        return program.to_owned();
    }
    let owned;
    let path = match path {
        Some(p) => p,
        None => {
            owned = sh.get_var("PATH").unwrap_or_default();
            &owned
        }
    };
    for dir in path.split(':') {
        let probe = if dir.is_empty() { "." } else { dir };
        if sh.resolve(probe).join(program) == resolved {
            return if dir.is_empty() {
                program.to_owned()
            } else {
                format!("{dir}/{program}")
            };
        }
    }
    resolved.to_string_lossy().into_owned()
}

/// Spawn an external program, wiring its stdio to the current descriptor table.
/// The seed corpus never reaches here (it is builtin-only), but real scripts do.
///
/// Captures share one output pipe per buffer. File-backed entries retain
/// their open file descriptions across the launch.
pub fn exec_external(
    sh: &mut Shell,
    argv: &[String],
    path: Option<&str>,
    arg0: Option<&str>,
) -> R<()> {
    if sh.prompts() && argv.first().is_some_and(|name| name == "kill") {
        return kill(sh, argv, path, arg0);
    }
    run_external(sh, argv, path, arg0, false)
}

/// `kill` at a prompt, which is a program and knows no jobs: a job named by its
/// `%` spec or by its `$!` becomes the process group it runs in. Each job has a
/// run of the program to itself, whose status says whether it got the signal.
fn kill(sh: &mut Shell, argv: &[String], path: Option<&str>, arg0: Option<&str>) -> R<()> {
    let mut signal = None;
    let mut at = 1;
    let mut ended = false;
    while let Some(option) = argv.get(at).and_then(|arg| arg.strip_prefix('-')) {
        // Once the signal is known, a number with a `-` is a group.
        if signal.is_some() && option.parse::<u32>().is_ok() {
            break;
        }
        at += 1;
        match option {
            "-" => {
                ended = true;
                break;
            }
            // Its operands are signals.
            "l" | "L" | "t" | "-list" | "-table" => {
                return run_external(sh, argv, path, arg0, false);
            }
            "s" | "n" | "-signal" => {
                signal = argv.get(at).map(String::as_str);
                at += 1;
            }
            _ => signal = Some(option.strip_prefix("-signal=").unwrap_or(option)),
        }
    }
    let operands = argv.get(at..).unwrap_or(&[]);
    if operands.is_empty() {
        return run_external(sh, argv, path, arg0, false);
    }
    let allowance = sh.allowance.share();
    let add = |words: &mut Vec<String>, word: std::fmt::Arguments<'_>| {
        let word = crate::allocation::format_in(&allowance, word).map_err(|_| Sig::Allocation)?;
        crate::allocation::push_in(&allowance, words, word).map_err(exec::oom)
    };
    let mut words = Vec::new();
    for word in argv.iter().take(at) {
        add(&mut words, format_args!("{word}"))?;
    }
    // A group is a number with a `-`, which is no option past this.
    if !ended {
        add(&mut words, format_args!("--"))?;
    }
    let options = words.len();
    let is = |names: &[&str]| {
        // `-s` and `-n` may have it in their own word.
        let attached = signal.and_then(|given| given.strip_prefix(['s', 'n']));
        signal.into_iter().chain(attached).any(|given| {
            let (sig, rest) = given.split_at_checked(3).unwrap_or_default();
            let given = if sig.eq_ignore_ascii_case("SIG") {
                rest
            } else {
                given
            };
            names.iter().any(|name| name.eq_ignore_ascii_case(given))
        })
    };
    let ends = signal.is_none() || is(&["TERM", "15", "HUP", "1", "KILL", "9"]);
    let resumes = is(&["CONT", "18"]);
    let stops: &[(u8, &[&str])] = &[
        (19, &["STOP", "19"]),
        (20, &["TSTP", "20"]),
        (21, &["TTIN", "21"]),
        (22, &["TTOU", "22"]),
    ];
    let stop = stops.iter().find(|(_, names)| is(names));
    let named = sh.jobs.named(&sh.allowance, operands);
    let named = named.map_err(|_| Sig::Allocation)?;
    let mut operands = operands.iter().zip(named).peekable();
    let mut status = 0;
    while let Some((word, job)) = operands.next() {
        words.truncate(options);
        let number = match job {
            Some(job) => job.number,
            None if word.starts_with('%') => {
                status = no_such_job(sh, word)?;
                continue;
            }
            // What the program makes of it: a process or a group.
            None => {
                add(&mut words, format_args!("{word}"))?;
                let other =
                    |(word, job): &(&String, Option<_>)| job.is_none() && !word.starts_with('%');
                while let Some((word, _)) = operands.next_if(other) {
                    add(&mut words, format_args!("{word}"))?;
                }
                run_external(sh, &words, path, arg0, false)?;
                status = if sh.status == 0 { status } else { sh.status };
                continue;
            }
        };
        let Some((id, pause)) = sh.jobs.target(number) else {
            status = no_such_job(sh, word)?;
            continue;
        };
        add(&mut words, format_args!("-{id}"))?;
        run_external(sh, &words, path, arg0, false)?;
        if sh.status != 0 {
            status = sh.status;
        } else if ends {
            sh.jobs.end(number);
        } else if resumes {
            sh.jobs.go_on(number);
        } else if let Some((signo, _)) = stop {
            sh.jobs.stop(number, *signo);
        } else {
            sh.jobs.hear(number);
        }
        // Not before the job knows, or its threads would do more.
        drop(pause);
    }
    sh.set_status(status);
    Ok(())
}

/// The status of a `kill` that this is an operand of.
fn no_such_job(sh: &mut Shell, word: &str) -> R<i32> {
    let why = format_args!("kill: {word}: no such job");
    let why = crate::allocation::format_in(&sh.allowance, why).map_err(|_| Sig::Allocation)?;
    let _ = exec::diag(sh, &why);
    Ok(1)
}

/// Spawn `file` as argv[0] `word` for `run_external`. A command that leads a
/// group of its own runs behind a gate where it is `launchable`; `program` is
/// the name a refusal is reported under.
fn launch(
    sh: &mut Shell,
    program: &str,
    file: &OsStr,
    word: &str,
    args: &[&OsStr],
    lead: Lead<'_>,
) -> R<(std::io::Result<crate::fd_exec::Child>, Option<Gate>)> {
    let gated =
        matches!(lead, Lead::Own) && !cfg!(test) && launchable(sh, std::path::Path::new(file));
    let file = sh.cwd.program(&sh.allowance, file);
    let file = file.map_err(|_| Sig::Allocation)?;
    if gated {
        if let Some((child, gate)) = launch_gated(sh, program, &file, word, args)? {
            return Ok((Ok(child), Some(gate)));
        }
    }
    let mut cmd = external_command(sh, &file, word, args.iter().copied());
    Ok((spawn_uninherited(sh, &mut cmd, lead, None), None))
}

/// Whether a launcher may exec `file`: an x86-64 ELF program, or a `#!` naming
/// one. A launcher's exec is libc's `execvp`, which answers `ENOEXEC` by
/// running `/bin/sh`, so whatever this cannot vouch for is spawned directly,
/// where the error comes back. The exception is a file, or a `#!` interpreter,
/// this user may not read: a program such as a setuid one that asks for a
/// password needs the gate, and `/bin/sh` could not read that file either.
/// What else slips through to `/bin/sh` is a `#!` file whose unreadable
/// interpreter is no program, an ELF whose interpreter name or property note
/// is malformed, and a file replaced after this look at it.
fn launchable(sh: &Shell, file: &std::path::Path) -> bool {
    let mut head = [0u8; 256];
    let (n, len) = match read_head(file, &mut head) {
        Ok(read) => read,
        Err(e) => return e.raw_os_error() == Some(EACCES),
    };
    let head = head.get(..n).unwrap_or(&[]);
    let Some(line) = head.strip_prefix(b"#!") else {
        return is_elf_program(head, len);
    };
    let Some(end) = line.iter().position(|b| matches!(b, b'\n' | 0)) else {
        return false;
    };
    let mut words = line
        .get(..end)
        .unwrap_or(&[])
        .split(|b| matches!(b, b' ' | b'\t'));
    let name = words.find(|word| !word.is_empty());
    let Some(name) = name.and_then(|name| std::str::from_utf8(name).ok()) else {
        return false;
    };
    let mut head = [0u8; 256];
    match read_head(&sh.resolve(name), &mut head) {
        Ok((n, len)) => is_elf_program(head.get(..n).unwrap_or(&[]), len),
        Err(e) => e.raw_os_error() == Some(EACCES),
    }
}

/// The start of a regular file, and its length. Nothing else is opened: a
/// FIFO would block the shell and a device may act on it. `O_NONBLOCK` is for
/// a file that became one after the check. `EACCES` is a regular file's alone.
fn read_head(file: &std::path::Path, head: &mut [u8]) -> std::io::Result<(usize, u64)> {
    use std::os::unix::fs::OpenOptionsExt;
    const O_NONBLOCK: i32 = 0o4000;
    let regular = |meta: std::io::Result<std::fs::Metadata>| {
        meta.ok()
            .filter(std::fs::Metadata::is_file)
            .ok_or(std::io::ErrorKind::InvalidInput)
    };
    regular(std::fs::metadata(file))?;
    let mut opened = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(file)?;
    let len = regular(opened.metadata())?.len();
    Ok((opened.read(head)?, len))
}

/// The header fields the kernel answers with `ENOEXEC`: class, byte order,
/// e_type EXEC or DYN, e_machine, e_phentsize, and program headers that are
/// there, fit its one-page limit and end within the file.
fn is_elf_program(head: &[u8], len: u64) -> bool {
    let half = |at: usize| match head.get(at..at + 2) {
        Some(&[low, high]) => u16::from_le_bytes([low, high]),
        _ => 0,
    };
    let headers = u64::from(half(56)) * 56;
    let offset = head
        .get(32..40)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_le_bytes);
    head.starts_with(b"\x7fELF\x02\x01")
        && matches!(half(16), 2 | 3)
        && half(18) == 62
        && half(54) == 56
        && (56..=4096).contains(&headers)
        && offset
            .and_then(|at| at.checked_add(headers))
            .is_some_and(|end| end <= len)
}

/// Start a foreground job's launcher: this shell again, which holds the job's
/// process group and becomes `file` once `TerminalJob::foreground` has given
/// that group the terminal. `None` where it will not start (no `/proc`, an
/// argument list with no room for its own operands), and the command is then
/// spawned directly, open to the race the gate closes.
fn launch_gated(
    sh: &mut Shell,
    program: &str,
    file: &OsStr,
    word: &str,
    args: &[&OsStr],
) -> R<Option<(crate::fd_exec::Child, Gate)>> {
    let Ok(gate) = Gate::new(&sh.fds) else {
        return Ok(None);
    };
    let number = crate::allocation::format_in(&sh.allowance, format_args!("{}", gate.number()))
        .map_err(|_| Sig::Allocation)?;
    let report =
        crate::allocation::format_in(&sh.allowance, format_args!("{}", exec::Diag(sh, program)))
            .map_err(|_| Sig::Allocation)?;
    let operands = [
        OsStr::new(&number),
        OsStr::new(&report),
        file,
        OsStr::new(word),
    ];
    let mut cmd = external_command(
        sh,
        OsStr::new(SELF_EXE),
        crate::fd_exec::LAUNCHER,
        operands.into_iter().chain(args.iter().copied()),
    );
    match spawn_uninherited(sh, &mut cmd, Lead::Own, Some(&gate)) {
        Ok(child) => Ok(Some((child, gate))),
        Err(e) if refused_here(&e) => Err(Sig::Allocation),
        Err(_) => Ok(None),
    }
}

/// Whether an error is this shell's own allocation refused. The kernel's
/// `ENOMEM` has the same kind but a code, and says nothing about whether a
/// direct spawn would fit.
fn refused_here(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::OutOfMemory && e.raw_os_error().is_none()
}

/// The number of the gate among a launcher's arguments, which are its argv[0]
/// and then that number.
pub(super) fn launcher_gate(mut args: impl Iterator<Item = OsString>) -> Option<i32> {
    (args.next()? == crate::fd_exec::LAUNCHER)
        .then(|| args.next()?.to_str()?.parse().ok())
        .flatten()
}

/// The launcher `launch_gated` starts, or `None` when argv[0] does not ask for
/// one. It keeps its PID across the exec, so the job is the program from then
/// on. A refused exec is reported here, in the words and with the status the
/// shell would have used.
pub(super) fn launched(
    mut args: impl Iterator<Item = OsString>,
    fds: &mut Fds,
    allowance: &exec::ShellAllowance,
) -> Option<u8> {
    (args.next()? == crate::fd_exec::LAUNCHER).then(|| {
        run_launched(args, fds, allowance).unwrap_or_else(|| {
            let _ = writeln!(
                std::io::stderr(),
                "{}: bad launcher operands",
                crate::fd_exec::LAUNCHER
            );
            2
        })
    })
}

fn run_launched(
    mut args: impl Iterator<Item = OsString>,
    fds: &mut Fds,
    allowance: &exec::ShellAllowance,
) -> Option<u8> {
    use std::os::unix::process::CommandExt;
    let gate = fds.take_file(args.next()?.to_str()?.parse().ok()?)?;
    let report = args.next()?;
    let mut cmd = Command::new(args.next()?);
    cmd.arg0(args.next()?).args(args);
    if !crate::fd_exec::await_gate(&gate) {
        return Some(126);
    }
    drop(gate);
    let error = crate::fd_exec::replace(allowance, fds, None, &mut cmd);
    let (why, code) = exec_failure(&error);
    let _ = writeln!(std::io::stderr(), "{}: {why}", report.display());
    u8::try_from(code).ok()
}

fn run_external(
    sh: &mut Shell,
    argv: &[String],
    path: Option<&str>,
    arg0: Option<&str>,
    replacing: bool,
) -> R<()> {
    let Some(program) = argv.first() else {
        sh.set_status(0);
        return Ok(());
    };
    let resolved = match resolve_program(sh, program, path) {
        Ok(p) => p,
        Err(seen) => {
            let (why, code) = seen.as_command();
            let _ = exec::diag(sh, &format!("{program}: {why}"));
            sh.set_status(code);
            return Ok(());
        }
    };

    // argv[0] is the WORD, not the path the search resolved to (ash.c:8354);
    // `Command`'s default is the program path. `exec -a` overrides the word.
    let word = arg0.unwrap_or(program);
    let args: Vec<&OsStr> = argv.iter().skip(1).map(OsStr::new).collect();
    let controlled = sh.prompts() && !replacing && crate::sys::owns_terminal();
    let alone = sh.offer.as_ref().is_some_and(crate::jobs::Offer::leads);
    let text = if controlled {
        sh.job_text(argv)?
    } else {
        String::new()
    };
    if controlled {
        sh.jobs
            .make_room(&sh.allowance)
            .map_err(|_| Sig::Allocation)?;
    }
    // One that has already come would not reach the child.
    exec::interrupt_pending(sh)?;
    let last = replacing || sh.is_last();
    let mut place = match &mut sh.group {
        Some(member) if !controlled && !alone => match member.enter(last) {
            Some(place) => Some(place),
            None => return Err(crate::group::KILLED),
        },
        _ => None,
    };
    let lead = match &place {
        _ if controlled => Lead::Own,
        Some(place) => Lead::Join(place),
        None if alone => Lead::Behind,
        None => Lead::Shared,
    };
    let mut launched = launch(sh, program, resolved.as_os_str(), word, &args, lead);
    // A file the kernel will not execute -- no `#!`, not an ELF -- is a
    // script for THIS shell, as POSIX asks and ash does: `tryexec`
    // (ash.c:8267) re-executes its own binary with the script as its first
    // operand, a fresh shell that sees only what was exported. Its argv[0]
    // is `ash` there and `sh` here, which only a startup diagnostic shows.
    // This shell re-executes itself through `/proc/self/exe`, so that it is
    // this binary even when the path it was started from has since been
    // replaced. A `--` goes
    // first, where ash has none, so a script found under an empty PATH
    // entry and named like an option (`-c`) is still a script. A shell
    // started as `bash` keeps that name, for a script written to it.
    if matches!(&launched, Ok((Err(e), _)) if e.raw_os_error() == Some(ENOEXEC))
        && runs_as_script(&resolved)
    {
        let name = script_name(sh, program, path, &resolved);
        let mut script: Vec<&OsStr> = vec![OsStr::new("--"), OsStr::new(&name)];
        script.extend(args.iter().copied());
        let shell = if sh.bash { "bash" } else { "sh" };
        launched = launch(sh, program, OsStr::new(SELF_EXE), shell, &script, lead);
    }

    if !matches!(launched, Ok((Ok(_), _))) {
        // An EXIT trap is still to come.
        if let (Some(member), Some(place)) = (&mut sh.group, place.take()) {
            member.take_back(place);
        }
    }
    let (spawned, gate) = launched?;
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => return Err(Sig::Allocation),
        Err(e) => {
            let (why, code) = exec_failure(&e);
            let _ = exec::diag(sh, &format!("{program}: {why}"));
            sh.set_status(code);
            return Ok(());
        }
    };

    if let Some(place) = &mut place {
        place.joined(&child, &sh.allowance);
    }
    if let Some(offer) = sh.offer.take().filter(|_| !child.is_captured()) {
        match offer.accept((child, place)) {
            Ok(()) => {
                sh.set_status(0);
                return Ok(());
            }
            Err(kept) => (child, place) = kept,
        }
    }

    if replacing {
        // A failed launch still runs the shell's EXIT trap.
        sh.hear_keys();
        sh.traps.clear();
    }

    // A script stops listening to Ctrl-C for exactly as long as the child is
    // alive. Both are in the terminal's foreground process group, so the driver's
    // SIGINT reaches BOTH, and it is the child's death that says whether the
    // command was interrupted or answered the key itself.
    //
    // Keep the guard until capture pipes inherited by descendants close.
    let interrupt_guard = (program != "kill").then(|| InterruptibleChild::hold(sh));
    let who = sh.listening();

    // The shell is what the program is.
    let placed = place.as_ref().is_some_and(crate::group::Program::is_placed);
    let status = if controlled {
        let mut task = crate::fd_exec::TerminalJob::new(child, gate);
        let result = task.foreground(false, who);
        if task.exited.is_none() {
            sh.jobs.remember_terminal(task, text);
        }
        result
    } else {
        // One that came before the child did not reach it, and stays pending. One
        // that came as it started may have: it did if the child lives through it.
        let now = who.settled();
        let met = now != who && crate::group::lives_through_interrupts(child.id());
        let unanswered = now != who && !met;
        let ended = match place {
            Some(place) => place.wait(&mut child),
            None => child
                .wait()
                .map(|status| (status, Some(sh.interrupts.settled()))),
        };
        ended
            .inspect(|(status, answered)| {
                if ended_by_interrupt(*status) {
                    who.catch_up();
                } else if !unanswered {
                    for answer in [met.then_some(now), *answered].into_iter().flatten() {
                        sh.interrupts.adopt(answer);
                    }
                }
            })
            .and_then(|(status, _)| child.finish_drains(sh.listening()).map(|()| status))
    };
    drop(interrupt_guard);

    match status {
        Ok(status) => {
            sh.killed = placed && status.signal().is_some();
            job_status(sh, status)
        }
        Err(e) if e.kind() == std::io::ErrorKind::OutOfMemory => return Err(Sig::Allocation),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Err(sh.wait_interrupted()),
        Err(e) => {
            let (why, code) = exec_failure(&e);
            let _ = exec::diag(sh, &format!("{program}: {why}"));
            sh.set_status(code);
            Ok(())
        }
    }
}

/// Whether a command that shares the terminal's group with this shell was ended
/// by the interrupt both of them got. One that ends any other way has answered
/// it, as an editor or a nested shell does. A script td-sh ran says so with a
/// status, having waited for the child that died.
fn ended_by_interrupt(status: std::process::ExitStatus) -> bool {
    crate::jobs::status_code(status) == 128 + i32::from(SIGINT)
}

/// A stop or a keyboard interrupt abandons the current interactive unit.
pub(super) fn job_status(sh: &mut Shell, status: std::process::ExitStatus) -> R<()> {
    if let Some(signal) = status.stopped_signal() {
        return job_stopped(sh, signal);
    }
    let code = crate::jobs::status_code(status);
    sh.set_status(code);
    if status.signal() == Some(i32::from(SIGINT)) && dies_of_interrupt(sh) {
        return Err(Sig::Interrupt(code));
    }
    Ok(())
}

/// A stop abandons the unit too, once the operator has been told of it.
pub(super) fn job_stopped(sh: &mut Shell, signal: i32) -> R<()> {
    sh.set_status(128 + signal);
    // The cursor is past the terminal's `^Z`.
    let _ = write_fd(sh, 2, b"\n");
    sh.tell_jobs();
    Err(Sig::Interrupt(128 + signal))
}

/// `command -p`'s default utility path: ash's `bb_default_path`, which is
/// `BB_PATH_ROOT_PATH` (libbb.h) less its `/sbin` pair. The supplied busybox
/// leaves `BB_ADDITIONAL_PATH` -- the CFLAGS hook that can extend it -- empty, and
/// its strings confirm the result. A td image has `/bin` and no `/usr/bin`.
pub const DEFAULT_UTILITY_PATH: &str = "/bin:/usr/bin";

/// Locate an external program: a path containing `/` is used directly, otherwise
/// each element of `path` -- or of `PATH` when it is `None` -- is tried. Relative
/// elements resolve against the shell cwd (not the process cwd) so the lookup
/// agrees with the child, which runs in `sh.cwd`.
///
/// `path` is `command -p`'s override: only the LOOKUP moves, never the variable a
/// child inherits, as ash's `path` local does.
pub fn resolve_program(
    sh: &Shell,
    program: &str,
    path: Option<&str>,
) -> Result<std::path::PathBuf, Unresolved> {
    // A name with a slash is neither searched NOR pre-checked: ash execve's it
    // and reports what came back (ash.c:8337-8349), so a DIRECTORY is the kernel's
    // EACCES rather than the ENOENT an `is_file()` test would have inferred.
    if program.contains('/') {
        return Ok(sh.resolve(program));
    }
    let owned;
    let path = match path {
        Some(p) => p,
        None => {
            owned = sh.get_var("PATH").unwrap_or_default();
            &owned
        }
    };
    let mut seen = Unresolved::new();
    for dir in path.split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let candidate = sh.resolve(dir).join(program);
        // Skip a non-executable match and keep searching, so a data file earlier in
        // PATH does not shadow a real executable later in it.
        match candidate.metadata() {
            Ok(m) if is_executable(&m) => return Ok(candidate),
            other => seen.saw(other.as_ref()),
        }
    }
    Err(seen)
}

/// What a PATH walk that found nothing to run has to report, which is ash's
/// `e` plus the one bit `e` cannot carry.
#[derive(Clone, Copy, Debug)]
pub struct Unresolved {
    errno: i32,
    /// Whether a REGULAR file was passed over, which is `find_command`
    /// succeeding: it applies no execute test (ash.c:13925-13951), so an
    /// unrunnable file is a lookup that worked and an exec that did not.
    regular: bool,
}

impl Unresolved {
    fn new() -> Self {
        Self {
            errno: ENOENT,
            regular: false,
        }
    }

    fn saw(&mut self, meta: Result<&std::fs::Metadata, &std::io::Error>) {
        match meta {
            Ok(m) => {
                self.regular |= m.is_file();
                self.record(EACCES);
            }
            Err(e) => self.record(e.raw_os_error().unwrap_or(ENOENT)),
        }
    }

    /// ash overwrites its remembered errno with ANY that is not "nothing
    /// there" (ash.c:13921-13922), so a later symlink loop replaces an earlier
    /// EACCES rather than the first answer winning.
    fn record(&mut self, errno: i32) {
        if errno != ENOENT && errno != ENOTDIR {
            self.errno = errno;
        }
    }

    fn error(self) -> std::io::Error {
        std::io::Error::from_raw_os_error(self.errno)
    }

    /// For a plain command, where ash runs `find_command` FIRST: a walk that
    /// passed no regular file is that function failing, which is 127 whatever
    /// errno it remembered.
    fn as_command(self) -> (String, i32) {
        let (why, code) = exec_failure(&self.error());
        (why, if self.regular { code } else { 127 })
    }

    /// For `exec`, where `execcmd` calls `shellexec` directly (ash.c:10098):
    /// no lookup ran, so there is none to have failed and the errno decides.
    fn as_exec(self) -> (String, i32) {
        exec_failure(&self.error())
    }
}

/// ash maps an exec failure to a word and a status together, and the two forks
/// are DIFFERENT sets: `errmsg` substitutes `not found` for ENOENT and ENOTDIR
/// (ash.c:1513-1518), while the status is 127 for those plus ELOOP and
/// ENAMETOOLONG (ash.c:8365-8379). A symlink loop separates them.
fn exec_failure(e: &std::io::Error) -> (String, i32) {
    let word = match e.raw_os_error() {
        Some(ENOENT | ENOTDIR) => "not found".to_owned(),
        _ => exec::strerror(e),
    };
    let code = match e.raw_os_error() {
        Some(ENOENT | ENOTDIR | ELOOP | ENAMETOOLONG) => 127,
        _ => 126,
    };
    (word, code)
}

fn is_executable(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.is_file() && m.permissions().mode() & 0o111 != 0
}

/// Parse and run a program with stdout and stderr captured to buffers — the
/// harness used by unit and conformance tests.
///
/// On the shell's stack like `main`, and for the same reason rather than for
/// symmetry: libtest gives each test thread 2 MiB, so without this a test that
/// recursed as deep as the guards ALLOW took the test binary down with it.
#[cfg(test)]
pub fn run_capturing(src: &str) -> (i32, String, String) {
    run_capturing_as(src, false)
}

/// The same for a shell invoked as `bash`.
#[cfg(test)]
pub fn run_capturing_bash(src: &str) -> (i32, String, String) {
    run_capturing_as(src, true)
}

#[cfg(test)]
fn run_capturing_as(src: &str, bash: bool) -> (i32, String, String) {
    capturing(|sh| {
        sh.bash = bash;
        exec::run_program(sh, src)
    })
}

/// What `run` answers and writes in a shell of its own.
#[cfg(test)]
pub fn capturing(run: impl FnOnce(&mut Shell) -> i32 + Send) -> (i32, String, String) {
    on_shell_stack(|| {
        let out = Arc::new(Mutex::new(CaptureBuffer::default()));
        let err = Arc::new(Mutex::new(CaptureBuffer::default()));
        let mut sh = Shell::new_for_test();
        sh.fds.set(1, Fd::WriteBuf(out.clone()));
        sh.fds.set(2, Fd::WriteBuf(err.clone()));
        let status = run(&mut sh);
        // Dropped before the buffers are read, as `main` drops the shell before
        // it returns: that is what joins the background jobs, and their output
        // goes into these same buffers.
        drop(sh);
        let out_s = out
            .lock()
            .map(|v| String::from_utf8_lossy(&v.bytes).into_owned())
            .unwrap_or_default();
        let err_s = err
            .lock()
            .map(|v| String::from_utf8_lossy(&v.bytes).into_owned())
            .unwrap_or_default();
        (status, out_s, err_s)
    })
    // A thread the OS refused is the environment failing, not the shell
    // answering: reporting it as a status would be a harness inventing a run
    // that never happened.
    .expect("could not start the shell thread")
}

/// `run_capturing`'s stdout as raw BYTES. `echo`/`printf` escapes can name a
/// byte that is not UTF-8, which the lossy `String` above folds to U+FFFD --
/// so an assertion about, say, `\377` cannot tell 0xff from any other bad byte.
#[cfg(test)]
pub fn run_capturing_bytes(src: &str) -> (i32, Vec<u8>) {
    on_shell_stack(|| {
        let out = Arc::new(Mutex::new(CaptureBuffer::default()));
        let mut sh = Shell::new_for_test();
        sh.fds.set(1, Fd::WriteBuf(out.clone()));
        let status = exec::run_program(&mut sh, src);
        drop(sh);
        let bytes = out.lock().map(|v| v.bytes.clone()).unwrap_or_default();
        (status, bytes)
    })
    .expect("could not start the shell thread")
}

/// Drive several units through the INTERACTIVE handler, returning `$?` plus
/// captured stdout/stderr. Distinct from `run_capturing`: only this path can
/// show that a shell survives an aborted command. Each unit arrives whole, so
/// this models the prompt loop's second parse -- the one that RUNS the text --
/// and not the probe that decides the text is finished.
#[cfg(test)]
pub fn run_capturing_interactive_units(units: &[&str]) -> (i32, String, String) {
    on_shell_stack(|| {
        let out = Arc::new(Mutex::new(CaptureBuffer::default()));
        let err = Arc::new(Mutex::new(CaptureBuffer::default()));
        let mut sh = Shell::new_for_test();
        sh.interactive = true;
        sh.fds.set(1, Fd::WriteBuf(out.clone()));
        sh.fds.set(2, Fd::WriteBuf(err.clone()));
        for unit in units {
            match crate::parser::parse_aliased_at(&sh.allowance, unit, &sh.aliases, 1) {
                Ok(list) => {
                    if let exec::Next::Exit(code) = exec::run_interactive_unit(&mut sh, &list) {
                        sh.set_status(code);
                        break;
                    }
                }
                Err(_) => sh.set_status(2),
            }
        }
        let status = sh.status;
        drop(sh);
        let text = |b: &Arc<Mutex<CaptureBuffer>>| {
            b.lock()
                .map(|v| String::from_utf8_lossy(&v.bytes).into_owned())
                .unwrap_or_default()
        };
        (status, text(&out), text(&err))
    })
    .expect("could not start the shell thread")
}

#[cfg(test)]
mod thread_state {
    /// Stage state crosses a thread boundary, which `run_pipeline` needs and
    /// nothing else in the crate does. Spelled out so that adding a field which
    /// is not `Send` fails HERE, naming the property, rather than inside the
    /// pipeline's closure.
    #[test]
    fn shell_state_can_cross_a_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<crate::exec::Shell>();
        assert_send::<super::Subshell>();
        assert_send::<super::Fds>();
    }

    /// A panic must cross that boundary as a PANIC. The harnesses turn what
    /// `on_shell_stack` returns into a shell result, so one reported as an
    /// error would arrive as status 2 and pass every test asserting 2.
    /// Catching one needs unwinding, which the release `panic = "abort"` does
    /// not have -- but cargo forces unwinding on a TEST target whatever the
    /// profile says, so this needs no `cfg` and runs under `--release` too.
    #[test]
    #[should_panic(expected = "the evaluator fell over")]
    fn a_panic_on_the_shell_stack_stays_a_panic() {
        let _ = super::on_shell_stack(|| panic!("the evaluator fell over"));
    }
}

/// Whether this process is `test`'s own; where it is not, `test` has been run in
/// one that is. For what a process has one of and the tests beside this one
/// move: a shell that waits for a program ignores SIGINT and SIGQUIT meanwhile,
/// and whatever is started then inherits that.
#[cfg(test)]
pub(crate) fn alone<T>(_test: T) -> bool {
    use crate::sys;
    const ALONE: &str = "TD_SH_TEST_ALONE";
    let (_, test) = std::any::type_name::<T>().split_once("::").unwrap();
    if std::env::var_os(ALONE).is_some_and(|it| it == test) {
        for signo in 1..=64 {
            // SIGPIPE is ignored by Rust's runtime, not by what started this.
            if signo != 13 && sys::signal_get(signo) == Ok(Some(sys::Disposition::Ignore)) {
                sys::signal_set(signo, sys::Disposition::Default).unwrap();
            }
        }
        return true;
    }
    let run = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .env(ALONE, test)
        .output()
        .unwrap();
    let ran = String::from_utf8_lossy(&run.stdout).contains("1 passed");
    assert!(run.status.success() && ran, "{run:?}");
    false
}

#[cfg(test)]
mod tests {
    use super::{exec, OpenKind, EEXIST, ENOENT, ENOTDIR};

    /// A command that died of SIGINT ends the list of a shell that would have died
    /// with it, and of no other.
    #[test]
    fn a_dead_child_does_not_end_a_shell_that_ignores_the_interrupt() {
        use crate::exec::{Shell, Sig};
        use crate::interrupt::Interrupts;
        use std::os::unix::process::ExitStatusExt as _;
        if !super::alone(a_dead_child_does_not_end_a_shell_that_ignores_the_interrupt) {
            return;
        }
        for (interrupts, ends) in [
            (Interrupts::Fatal, true),
            (Interrupts::listening(), true),
            (Interrupts::Deaf, false),
        ] {
            for ignored in [false, true] {
                let mut sh = Shell::new_for_test();
                sh.interrupts = interrupts;
                sh.concurrent = true;
                if ignored {
                    let set = sh.change_traps(|traps| traps.insert(super::SIGINT, String::new()));
                    assert!(set.is_ok());
                }
                let went = super::job_status(&mut sh, std::process::ExitStatus::from_raw(2));
                assert_eq!(
                    matches!(went, Err(Sig::Interrupt(130))),
                    ends && !ignored,
                    "{interrupts:?} {ignored}"
                );
                assert_eq!(sh.status, 130);
            }
        }
    }

    /// The same of a whole script under `trap '' INT`. Its child starts with the
    /// ignore, so it has to put the default back to die of the signal at all.
    /// This program is that child: few hosts have one that can.
    #[test]
    fn a_child_that_resets_the_interrupt_dies_of_it_alone() {
        use crate::{exec, sys};
        const CHILD: &str = "TD_SH_TEST_RESETS_INTERRUPT";
        if std::env::var_os(CHILD).is_some() {
            let was = sys::signal_set(super::SIGINT, sys::Disposition::Default);
            assert_eq!(was, Ok(Some(sys::Disposition::Ignore)));
            let sent = std::process::Command::new("/bin/sh")
                .args(["-c", "kill -INT $PPID"])
                .status();
            panic!("outlived its interrupt: {sent:?}");
        }
        if !super::alone(a_child_that_resets_the_interrupt_dies_of_it_alone) {
            return;
        }
        let script = format!(
            "trap '' INT; {CHILD}=1 \"$CHILD\" --exact \
             process::tests::a_child_that_resets_the_interrupt_dies_of_it_alone \
             > /dev/null 2>&1; echo status=$?; echo AFTER"
        );
        let child = std::env::current_exe().unwrap();
        let (status, out, err) = super::capturing(|sh| {
            assert!(sh.set_var("CHILD", child.to_str().unwrap()).is_ok());
            exec::run_program(sh, &script)
        });
        assert_eq!(
            (status, out.as_str(), err.as_str()),
            (0, "status=130\nAFTER\n", ""),
            "a child's death by SIGINT ended a shell that had asked to be uninterruptible"
        );
    }

    /// A child of a prompt gets SIGINT at its default without the prompt being
    /// there itself, where the key would end the session.
    #[test]
    fn a_prompt_never_dies_of_an_interrupt_during_a_spawn() {
        use crate::sys;
        if !super::alone(a_prompt_never_dies_of_an_interrupt_during_a_spawn) {
            return;
        }
        let mut sh = crate::exec::Shell::new_for_test();
        sh.interrupts = crate::interrupt::Interrupts::listening();
        // As under `trap '' INT; : | { trap - INT; program; }`, in a shell that
        // did not start with the ignore.
        assert!(crate::builtin::may_set_signal(&mut sh, super::SIGINT));
        sys::signal_set(super::SIGINT, sys::Disposition::Ignore).unwrap();
        let seen = std::thread::scope(|scope| {
            let spawns = scope.spawn(|| {
                for _ in 0..100 {
                    let mut command = std::process::Command::new("/bin/sh");
                    command.args(["-c", ":"]);
                    super::spawn_uninherited(&mut sh, &mut command, super::Lead::Shared, None)
                        .unwrap()
                        .wait()
                        .unwrap();
                }
            });
            let (mut recorded, mut exposed) = (false, false);
            while !spawns.is_finished() {
                match sys::signal_get(super::SIGINT).unwrap() {
                    Some(sys::Disposition::Record) => recorded = true,
                    Some(sys::Disposition::Default) => exposed = true,
                    _ => {}
                }
            }
            (recorded, exposed)
        });
        assert_eq!(seen, (true, false));
        assert_eq!(
            sys::signal_get(super::SIGINT),
            Ok(Some(sys::Disposition::Ignore))
        );
    }

    /// What a background job starts while the foreground waits under a guard has both
    /// keys at their default. The shell has neither: it lives through one that comes
    /// in that moment.
    #[test]
    fn a_guarded_script_never_dies_of_an_interrupt_during_a_spawn() {
        use crate::sys;
        if !super::alone(a_guarded_script_never_dies_of_an_interrupt_during_a_spawn) {
            return;
        }
        let mut sh = crate::exec::Shell::new_for_test();
        for &key in super::HELD {
            sys::signal_set(key, sys::Disposition::Default).unwrap();
        }
        let guard = super::InterruptibleChild::hold(&mut sh);
        // Bits 1 and 2 of the last digit are SIGINT and SIGQUIT.
        let line = "while read -r name set; do [ \"$name\" != SigIgn: ] || break; done \
                    < /proc/self/status; case $set in *[0189]) exit 7;; esac; exit 1";
        let seen = std::thread::scope(|scope| {
            let spawns = scope.spawn(|| {
                for _ in 0..100 {
                    let mut command = std::process::Command::new("/bin/sh");
                    command.args(["-c", line]);
                    let ended =
                        super::spawn_uninherited(&mut sh, &mut command, super::Lead::Shared, None)
                            .unwrap()
                            .wait()
                            .unwrap();
                    assert_eq!(ended.code(), Some(7), "the program ignores a key");
                }
            });
            let (mut recorded, mut exposed) = ([false; 2], [false; 2]);
            while !spawns.is_finished() {
                for (at, &key) in super::HELD.iter().enumerate() {
                    match sys::signal_get(key).unwrap() {
                        Some(sys::Disposition::Record) => recorded[at] = true,
                        Some(sys::Disposition::Default) => exposed[at] = true,
                        _ => {}
                    }
                }
            }
            (recorded, exposed)
        });
        assert_eq!(seen, ([true; 2], [false; 2]));
        for (held, after) in [
            (Some(guard), sys::Disposition::Ignore),
            (None, sys::Disposition::Default),
        ] {
            for &key in super::HELD {
                assert_eq!(sys::signal_get(key), Ok(Some(after)));
            }
            drop(held);
        }
    }

    /// A trap set while another thread waits under a guard is not undone by the end
    /// of that.
    #[test]
    fn a_guard_does_not_take_back_a_trap() {
        use crate::sys;
        if !super::alone(a_guard_does_not_take_back_a_trap) {
            return;
        }
        let mut sh = crate::exec::Shell::new_for_test();
        // A refused change leaves the guard's own ignore for it to undo.
        let guard = super::InterruptibleChild::hold(&mut sh);
        assert_eq!(sys::signal_get(2), Ok(Some(sys::Disposition::Ignore)));
        assert!(super::change_disposition(2, || Err::<(), _>(())).is_err());
        drop(guard);
        assert_eq!(sys::signal_get(2), Ok(Some(sys::Disposition::Default)));
        for want in [sys::Disposition::Record, sys::Disposition::Ignore] {
            sys::signal_set(2, sys::Disposition::Default).unwrap();
            let guard = super::InterruptibleChild::hold(&mut sh);
            super::set_disposition(2, want).unwrap();
            drop(guard);
            assert_eq!(sys::signal_get(2), Ok(Some(want)));
            assert_eq!(sys::signal_get(3), Ok(Some(sys::Disposition::Default)));
        }
    }

    /// A stage has reset the script's ignore. Protect the shell from INT and
    /// TERM during the spawn, but never install a handler for a fault (ILL).
    #[test]
    fn a_spawn_records_only_signals_that_can_be_caught() {
        use crate::sys;
        if !super::alone(a_spawn_records_only_signals_that_can_be_caught) {
            return;
        }
        // The digit of SigIgn that has the signal, without its bit.
        for (signo, free, catch) in [
            (4, "*[01234567]", false),
            (2, "*[014589cd]", true),
            (15, "*[012389ab]???", true),
        ] {
            let line = format!(
                "while read -r name set; do [ \"$name\" != SigIgn: ] || break; done \
                 < /proc/self/status; case $set in {free}) exit 7;; esac; exit 1"
            );
            sys::signal_set(signo, sys::Disposition::Ignore).unwrap();
            let mut sh = crate::exec::Shell::new_for_test();
            sh.sig_may_set.insert(signo, true);
            sh.sig_installed.push(signo);
            let (mut recorded, mut exposed) = (false, false);
            std::thread::scope(|scope| {
                let spawns = scope.spawn(|| {
                    for _ in 0..100 {
                        let mut command = std::process::Command::new("/bin/sh");
                        command.args(["-c", &line]);
                        let lead = super::Lead::Shared;
                        let child = super::spawn_uninherited(&mut sh, &mut command, lead, None);
                        let ended = child.unwrap().wait().unwrap();
                        assert_eq!(ended.code(), Some(7), "the program ignores {signo}");
                    }
                });
                while !spawns.is_finished() {
                    match sys::signal_get(signo).unwrap() {
                        Some(sys::Disposition::Record) => recorded = true,
                        Some(sys::Disposition::Default) => exposed = true,
                        _ => {}
                    }
                }
            });
            assert_eq!((recorded, exposed), (catch, !catch), "{signo}");
            let after = sys::signal_get(signo);
            assert_eq!(after, Ok(Some(sys::Disposition::Ignore)), "{signo}");
        }
    }

    /// A launcher the kernel has no memory for is not the shell's allowance
    /// running out: the command may still be spawned directly.
    #[test]
    fn only_the_shells_own_refusal_ends_a_launch() {
        const ENOMEM: i32 = 12;
        assert!(super::refused_here(&std::io::ErrorKind::OutOfMemory.into()));
        let kernel = std::io::Error::from_raw_os_error(ENOMEM);
        assert_eq!(kernel.kind(), std::io::ErrorKind::OutOfMemory);
        assert!(!super::refused_here(&kernel));
    }

    /// External `echo` and `cat`, as `#!/bin/sh` scripts in an owned
    /// directory: a host's `/bin` may hold nothing but `sh`. The captures
    /// below need a command the shell must spawn, not a builtin.
    struct Externals {
        _dir: td_fs::TempDir,
        echo: String,
        cat: String,
    }

    fn externals() -> Externals {
        use std::os::unix::fs::PermissionsExt;
        let dir = td_fs::TempDir::new("td-sh-externals").unwrap();
        let tool = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            // A child another test thread forks while the write is open
            // holds a writable copy until it execs, and the kernel answers
            // an exec of the script with ETXTBSY until then. One clean run
            // here closes that window for good: no writer opens it again.
            let mut tries = 0;
            loop {
                let run = std::process::Command::new(&path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .status();
                match run {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 200 => {
                        tries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    run => {
                        let status =
                            run.unwrap_or_else(|e| panic!("{name} fixture needs /bin/sh: {e}"));
                        assert!(status.success(), "{name} fixture");
                        break;
                    }
                }
            }
            // Quoted for the shell under test, which splits a bare word.
            format!("'{}'", path.to_str().unwrap().replace('\'', r"'\''"))
        };
        let echo = tool("echo", "#!/bin/sh\nprintf '%s\\n' \"$*\"\n");
        // A last line without a newline is still the file's: `read` fails at
        // end of file but has already stored what it read.
        let cat = tool(
            "cat",
            "#!/bin/sh\nif [ \"$#\" -gt 0 ]; then exec <\"$1\"; fi\n\
             while IFS= read -r line; do printf '%s\\n' \"$line\"; done\n\
             printf '%s' \"$line\"\n",
        );
        Externals {
            _dir: dir,
            echo,
            cat,
        }
    }

    #[test]
    fn an_external_capture_returns_a_complete_value_or_an_error() {
        let tools = externals();
        let code = format!("{} word", tools.echo);
        let mut passed = false;
        for attempts in 0..64 {
            let mut sh = exec::Shell::new_for_test();
            sh.fds.set(2, super::Fd::Null);
            sh.allowance = exec::ShellAllowance(Some(std::sync::Arc::new(
                crate::allocation::Alloc::new(attempts),
            )));
            let capture = super::capture_stdout(&mut sh, &code, 1, false);
            match capture {
                Ok(s) => {
                    assert_eq!(s, "word\n", "allowance {attempts}");
                    assert!(attempts > 0);
                    passed = true;
                    break;
                }
                Err(e) => assert!(matches!(e, exec::Sig::Allocation)),
            }
        }
        assert!(passed);
    }

    #[test]
    fn worker_refusals_reach_the_owner_of_each_result() {
        for (script, expected) in [
            ("{ fail_alloc; } & wait \"$!\"", 1),
            ("{ fail_alloc; } & wait; :", 0),
            ("trap 'exit 0' EXIT; fail_alloc", 1),
            ("trap 'exit 0' EXIT; exec / 3>&1", 1),
            ("read value < <(printf 'part\\n'; fail_alloc); :", 1),
            ("(read value < <(printf 'part\\n'; fail_alloc)); :", 1),
            (": > >(fail_alloc); :", 1),
            ("cat <(exit 7) >/dev/null; :", 0),
            (": > >(exit 7); :", 0),
            (
                "trap 'exit 0' EXIT; read value < <(printf 'part\\n'; fail_alloc)",
                1,
            ),
        ] {
            let mut sh = exec::Shell::new_for_test();
            exec::run_source(&mut sh, "fail_alloc() { a=([2]=word); }").unwrap();
            // Exhausting the shell before word expansion would prevent even
            // the parent from running wait or reading the worker's output.
            let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            sh.refusal_probe = Some(std::sync::Arc::clone(&reached));
            sh.fds.set(2, super::Fd::Null);
            let status = exec::run_program(&mut sh, script);
            assert_eq!(status, expected, "{script}");
            assert_eq!(
                reached.load(std::sync::atomic::Ordering::SeqCst),
                script.contains("fail_alloc") || script.contains("exec /"),
                "{script}"
            );
            if script.starts_with("trap ") {
                assert!(sh.allocation_refused, "{script}");
                // A substitution worker can finish after the EXIT trap.
                if !script.contains("<(") {
                    assert!(sh.traps.contains_key(&0), "{script}");
                }
            }
            if script.starts_with("read value") {
                assert_eq!(sh.get_var("value").as_deref(), Some("part"));
            }
        }
    }

    #[test]
    fn planning_refusal_never_opens_an_earlier_target() {
        use crate::ast::{Redir, RedirKind, Seg, Word};
        let dir = td_fs::TempDir::new("td-sh-plan").unwrap();
        let path = dir.join("out");
        for ambiguous in [false, true] {
            let redirs = [
                Redir {
                    fd: None,
                    kind: RedirKind::Out,
                    word: Word(vec![Seg::Lit(path.to_str().unwrap().into())]),
                },
                Redir {
                    fd: Some(2),
                    kind: RedirKind::DupOut,
                    word: Word(vec![Seg::Lit(if ambiguous { "word" } else { "1" }.into())]),
                },
            ];
            let mut sh = exec::Shell::new_for_test();
            sh.fds.set(2, super::Fd::Null);
            let mut run = |allowance| {
                std::fs::write(&path, b"keep").unwrap();
                sh.allowance = allowance;
                match super::apply_redirs(&mut sh, &redirs) {
                    Err(exec::Sig::Allocation) => {
                        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
                        false
                    }
                    Err(exec::Sig::Abort(super::FATAL_REDIR_ERROR)) if ambiguous => {
                        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
                        true
                    }
                    Ok(super::RedirOutcome::Applied(saved)) if !ambiguous => {
                        super::restore_redirs(&mut sh, saved);
                        assert!(std::fs::read(&path).unwrap().is_empty());
                        true
                    }
                    _ => panic!("unexpected redirection result"),
                }
            };
            let success = (0..128).position(|n| {
                run(exec::ShellAllowance(Some(std::sync::Arc::new(
                    crate::allocation::Alloc::new(n),
                ))))
            });
            assert!(matches!(success, Some(1..)));
            assert!(run(exec::ShellAllowance::default()));
        }
    }
    #[test]
    fn jobs_substitutions_and_exit_traps_refuse_partial_capture() {
        let tools = externals();
        for body in [
            "printf pre; { a=(more); printf done; } &".to_owned(),
            format!("printf pre; {} <(a=(more); printf done)", tools.cat),
            "trap 'a=(more); printf done' EXIT; printf pre".to_owned(),
            "PS4='$(a=(more); printf trace)'; set -x; printf pre; printf done".to_owned(),
        ] {
            let body = body.as_str();
            let mut complete = false;
            for attempts in 0..160 {
                let mut sh = exec::Shell::new_for_test();
                sh.fds.set(2, super::Fd::Null);
                sh.allowance = exec::ShellAllowance(Some(std::sync::Arc::new(
                    crate::allocation::Alloc::new(attempts),
                )));
                let result = super::capture_stdout(&mut sh, body, 1, false);
                match result {
                    Ok(value) => {
                        assert_eq!(value, "predone", "{body} with allowance {attempts}");
                        complete = true;
                        break;
                    }
                    Err(sig) => assert!(
                        matches!(sig, exec::Sig::Allocation),
                        "{body} with allowance {attempts}"
                    ),
                }
            }
            assert!(complete, "{body}");
        }
    }

    /// Also where the shell that opened it is dropped, as after an interrupt.
    #[test]
    fn a_process_substitution_refuses_partial_capture() {
        let mut complete = false;
        for attempts in 0..160 {
            let capture =
                std::sync::Arc::new(std::sync::Mutex::new(super::CaptureBuffer::default()));
            let mut sh = exec::Shell::new_for_test();
            sh.fds.set(2, super::Fd::WriteBuf(capture.clone()));
            sh.capture = Some(capture.clone());
            sh.allowance = exec::ShellAllowance(Some(std::sync::Arc::new(
                crate::allocation::Alloc::new(attempts),
            )));
            let body = "printf pre >&2; a=(more); printf done >&2";
            let opened = super::open_procsub(&mut sh, body, false, 1);
            drop(sh);
            let capture = capture.lock().unwrap();
            if opened.is_ok() && !capture.refused {
                let shown = String::from_utf8_lossy(&capture.bytes);
                assert_eq!(shown, "predone", "with allowance {attempts}");
                complete = true;
                break;
            }
        }
        assert!(complete);
    }

    /// A `time` report the allowance refused ends the shell, however the
    /// pipeline itself left.
    #[test]
    fn a_refused_time_report_outranks_the_pipelines_signal() {
        for src in ["time exit 3", "time true", "f() { time return 4; }; f"] {
            let mut sh = exec::Shell::new_for_test();
            sh.bash = true;
            let full = super::CaptureBuffer {
                refused: true,
                ..Default::default()
            };
            let full = std::sync::Arc::new(std::sync::Mutex::new(full));
            sh.fds.set(2, super::Fd::WriteBuf(full));
            assert!(
                matches!(exec::run_source(&mut sh, src), Err(exec::Sig::Allocation)),
                "{src}"
            );
        }
    }

    #[test]
    fn a_backtick_closer_preserves_heredoc_refusal() {
        let tools = externals();
        let body = format!("{} <<EOF; )\n${{a[]}}word\nEOF\n", tools.cat);
        let body = body.as_str();
        let mut sh = exec::Shell::new_for_test();
        sh.fds.set(2, super::Fd::Null);
        sh.allowance =
            exec::ShellAllowance(Some(std::sync::Arc::new(crate::allocation::Alloc::new(0))));
        assert!(
            matches!(crate::parser::parse_subst_body(&sh.allowance, body, &sh.aliases, 1, true, sh.bash), Err(error) if error.is_out_of_memory())
        );
        sh.allowance = exec::ShellAllowance::default();
        assert!(crate::parser::parse_subst_body(
            &sh.allowance,
            body,
            &sh.aliases,
            1,
            true,
            sh.bash
        )
        .is_ok());
        let code = format!("{} <<EOF; )\nword\nEOF\n", tools.cat);
        assert_eq!(
            super::capture_stdout(&mut sh, &code, 1, true).unwrap(),
            "word\n"
        );
    }

    #[test]
    fn printf_refuses_before_writing_a_partial_format() {
        use crate::process::{CaptureBuffer, Fd};
        use std::sync::{Arc, Mutex};
        let args = ["printf", "prefix%b", "x"].map(String::from);
        for attempts in 0..32 {
            let mut sh = crate::exec::Shell::new_for_test();
            let out = Arc::new(Mutex::new(CaptureBuffer::default()));
            sh.fds.set(1, Fd::WriteBuf(out.clone()));
            sh.allowance = crate::exec::ShellAllowance(Some(Arc::new(
                crate::allocation::Alloc::new(attempts),
            )));
            match crate::builtin::run(&mut sh, crate::builtin::Builtin::Printf, &args) {
                Err(crate::exec::Sig::Allocation) => assert!(out.lock().unwrap().bytes.is_empty()),
                Ok(()) => {
                    assert!(attempts > 0);
                    assert_eq!(out.lock().unwrap().bytes, b"prefixx");
                    return;
                }
                _ => panic!("unexpected signal"),
            }
        }
        panic!("printf never completed")
    }

    #[test]
    fn external_capture_refusal_never_publishes_partial_output() {
        let tools = externals();
        for script in [
            format!("value=$({} word); result=yes", tools.echo),
            format!("value=$(exec {} word); result=yes", tools.echo),
            "value=$(printf '%s' word); result=yes".to_owned(),
        ] {
            let script = script.as_str();
            let mut completed = false;
            for attempts in 0..96 {
                let mut shell = exec::Shell::new_for_test();
                shell.fds.set(2, super::Fd::Null);
                shell.allowance = exec::ShellAllowance(Some(std::sync::Arc::new(
                    crate::allocation::Alloc::new(attempts),
                )));
                let status = exec::run_program(&mut shell, script);
                let value = shell.get_var("value");
                if status == 0 {
                    assert_eq!(
                        value.as_deref(),
                        Some("word"),
                        "{script}, allowance {attempts}"
                    );
                    assert_eq!(shell.get_var("result").as_deref(), Some("yes"));
                    completed = true;
                    break;
                }
                assert!(
                    value.is_none() || value.as_deref() == Some("word"),
                    "{script}, allowance {attempts}: {value:?}"
                );
                assert!(shell.get_var("result").is_none());
            }
            assert!(completed, "{script}");
        }
    }

    #[test]
    fn command_substitution_and_parent_share_the_script_allowance() {
        let script = "value=$(a=([2]=word); printf '%s' \"${a[2]}\"); result=$value";
        let mut passed = false;
        for attempts in 0..128 {
            let mut shell = exec::Shell::new_for_test();
            shell.fds.set(2, crate::process::Fd::Null);
            shell.allowance = exec::ShellAllowance(Some(std::sync::Arc::new(
                crate::allocation::Alloc::new(attempts),
            )));
            let status = exec::run_program(&mut shell, script);
            if shell.get_var("result").as_deref() == Some("word") {
                assert_eq!(status, 0);
                assert!(attempts > 0);
                passed = true;
                break;
            }
            assert!(matches!(status, 1 | 2), "limit {attempts}: status {status}");
        }
        assert!(passed);
    }

    /// The `$0` a script without `#!` gets is the name ash builds, not the
    /// path this shell resolved: measured on busybox 1.37.0. The re-exec
    /// itself runs `/proc/self/exe`, which under `cargo test` is the test
    /// binary, so it is graded by the corpus through the real shell
    /// (`command_::File with no shebang is executed` and its neighbours).
    #[test]
    fn a_script_without_a_shebang_is_named_as_ash_names_it() {
        let mut sh = exec::Shell::new_for_test();
        let resolved = sh.resolve("d").join("s");
        let name = |sh: &exec::Shell, word: &str, path: &str| {
            super::script_name(sh, word, Some(path), &resolved)
        };
        assert_eq!(name(&sh, "./d/s", ""), "./d/s");
        assert_eq!(name(&sh, "d/s", ""), "d/s");
        assert_eq!(name(&sh, "s", "x:d"), "d/s");
        assert_eq!(name(&sh, "s", "d/"), "d//s");
        let _ = sh.set_var("PATH", "d");
        assert_eq!(super::script_name(&sh, "s", None, &resolved), "d/s");
        // An empty entry is the cwd, and names the file bare.
        let here = sh.resolve(".").join("s");
        assert_eq!(super::script_name(&sh, "s", Some(":d"), &here), "s");
    }

    /// Captured output as SORTED lines. Two threads writing one capture buffer
    /// have no order between them, so a test about what was written must not
    /// be a test about when.
    fn sorted_lines(out: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = out.lines().collect();
        lines.sort_unstable();
        lines
    }

    /// Neither errno is arbitrary: ENOENT is the missing name and ENOTDIR the
    /// name under a non-directory, and ash answers both with one word because
    /// to a script they are the same mistake.
    #[test]
    fn the_two_errnos_ash_names_take_the_callers_word_and_the_rest_the_systems() {
        for kind in [OpenKind::Read, OpenKind::Create] {
            for n in [ENOENT, ENOTDIR] {
                let e = std::io::Error::from_raw_os_error(n);
                assert_eq!(kind.errmsg(&e), kind.word(), "{kind:?} {n}");
            }
            // EACCES, EISDIR and the EEXIST `set -C` refuses with -- so the
            // other arm is not a hypothetical one.
            for n in [EEXIST, 13, 21] {
                let e = std::io::Error::from_raw_os_error(n);
                assert_eq!(kind.errmsg(&e), exec::strerror(&e), "{kind:?} {n}");
                assert_ne!(kind.errmsg(&e), kind.word(), "{kind:?} {n}");
            }
        }
        // ONE errno, two answers. This is why `errmsg` takes a word rather than
        // deriving the whole message from the number.
        let e = std::io::Error::from_raw_os_error(ENOENT);
        assert_ne!(OpenKind::Read.errmsg(&e), OpenKind::Create.errmsg(&e));
    }

    /// The two forks ash applies to an exec failure are DIFFERENT sets, and a
    /// symlink loop is the case that shows it: the system's words, and 127.
    #[test]
    fn an_exec_failure_forks_its_word_and_its_status_separately() {
        use super::{EACCES, ELOOP, ENAMETOOLONG, ENOENT, ENOTDIR};
        let f = |n: i32| super::exec_failure(&std::io::Error::from_raw_os_error(n));
        // `errmsg`'s pair: the caller's word, and 127.
        for n in [ENOENT, ENOTDIR] {
            assert_eq!(f(n), ("not found".to_owned(), 127), "{n}");
        }
        // 127 as well, but with the SYSTEM's word -- neither fork alone
        // predicts these, which is why they are two matches and not one.
        for n in [ELOOP, ENAMETOOLONG] {
            let (word, code) = f(n);
            assert_ne!(word, "not found", "{n}");
            assert_eq!(code, 127, "{n}");
        }
        // Everything else: the system's word, and 126.
        for n in [EACCES, 21] {
            let (word, code) = f(n);
            assert_eq!(word, exec::strerror(&std::io::Error::from_raw_os_error(n)));
            assert_eq!(code, 126, "{n}");
        }
    }

    /// A PATH walk carries ash's `e` plus one bit `e` cannot hold, and the two
    /// callers read them differently -- which IS the seam rather than an
    /// accident of this type's shape. Driven through the REAL `saw` over real
    /// metadata, since every interesting input is a thing the kernel says.
    #[test]
    fn a_path_walk_answers_a_plain_command_and_exec_differently() {
        use super::Unresolved;
        let root = std::env::temp_dir().join(format!("td-sh-walk-{}", std::process::id()));
        let adir = root.join("adir");
        let _ = std::fs::create_dir_all(&adir);
        let afile = root.join("afile");
        let _ = std::fs::write(&afile, b"x");
        let loop_ = root.join("loopy");
        let _ = std::os::unix::fs::symlink("loopy", &loop_);
        let gone = root.join("gone");
        let under = afile.join("under"); // a path UNDER a file: ENOTDIR
        let walk = |steps: &[&std::path::Path]| {
            let mut u = Unresolved::new();
            for step in steps {
                u.saw(std::fs::metadata(step).as_ref());
            }
            u
        };
        // Nothing there at all: ash's initial ENOENT, and both callers agree.
        // ENOENT and ENOTDIR are precisely the two ash refuses to record.
        let none = walk(&[&gone, &under]);
        assert_eq!(none.as_command(), ("not found".to_owned(), 127));
        assert_eq!(none.as_exec(), ("not found".to_owned(), 127));
        // A DIRECTORY is where the two callers part: no regular file, so ash's
        // `find_command` failed and a plain command is 127 -- but `exec` never
        // ran one, so it is the errno's own 126.
        let dir = walk(&[&adir]);
        assert_eq!(dir.as_command(), ("Permission denied".to_owned(), 127));
        assert_eq!(dir.as_exec(), ("Permission denied".to_owned(), 126));
        // An unrunnable regular file: the lookup SUCCEEDED, so both are 126.
        let file = walk(&[&afile]);
        assert_eq!(file.as_command(), ("Permission denied".to_owned(), 126));
        assert_eq!(file.as_exec(), ("Permission denied".to_owned(), 126));
        // A later errno REPLACES an earlier one, so the loop wins and takes
        // 127 with it; in the other order the file's EACCES is what remains.
        let then_loop = walk(&[&afile, &loop_]);
        assert_eq!(then_loop.as_command().1, 127);
        assert_ne!(then_loop.as_command().0, "not found");
        assert_eq!(
            walk(&[&loop_, &afile]).as_command(),
            ("Permission denied".to_owned(), 126)
        );
        // A miss never erases what an earlier candidate established.
        for miss in [&gone, &under] {
            assert_eq!(
                walk(&[&afile, miss]).as_command(),
                ("Permission denied".to_owned(), 126)
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The verb follows the same split as the word    /// The verb follows the same split as the word, and the punctuation between
    /// the two is ash's rather than this module's usual `subject: reason`.
    #[test]
    fn a_failed_open_is_worded_the_way_ash_words_it() {
        let missing = std::io::Error::from_raw_os_error(ENOENT);
        assert_eq!(
            super::open_error("./x", OpenKind::Read, &missing),
            "can't open ./x: no such file"
        );
        assert_eq!(
            super::open_error("./x", OpenKind::Create, &missing),
            "can't create ./x: nonexistent directory"
        );
        let denied = std::io::Error::from_raw_os_error(13);
        assert_eq!(
            super::open_error("./x", OpenKind::Read, &denied),
            "can't open ./x: Permission denied"
        );
    }

    /// A process substitution is a real pipe with the body on the far end, and
    /// the word is the path of THIS process's descriptor for it.
    #[test]
    fn a_process_substitution_is_a_path_naming_this_processs_descriptor() {
        let run = crate::process::run_capturing;
        // Read direction: the body writes, the command that named it reads. The
        // redirection here is opened by the shell itself, so this needs no
        // external command.
        assert_eq!(
            run("read line < <(echo hello); echo \"[$line]\""),
            (0, "[hello]\n".into(), String::new())
        );
        // Write direction: the body READS what the command writes to it.
        assert_eq!(
            run("{ echo one; echo two; } > >(while read x; do echo \"[$x]\"; done)").1,
            "[one]\n[two]\n"
        );
        // The word is the path, and the path names this process -- `/dev/fd/N`
        // is `/proc/self/fd/N`, and `self` in the command being expanded is that
        // command rather than this shell. See `dev_fd_path`.
        let (_, out, _) = run("echo <(true)");
        let mine = format!("/proc/{}/fd/", std::process::id());
        assert!(
            out.starts_with(&mine),
            "{out} does not name pid {}",
            std::process::id()
        );
        // An EMPTY body gets no pipe and no thread, and a path that cannot open.
        // ash prints `/dev/fd/-1` for `<( )` and fails ENOENT on reading it.
        assert!(
            run("echo <( )").1.trim_end().ends_with("/fd/-1"),
            "{:?}",
            run("echo <( )").1
        );
        assert_ne!(run("read line < <( )").0, 0);
    }

    /// The body runs CONCURRENTLY behind a real pipe, so an unbounded one is
    /// bounded by the kernel buffer rather than by memory -- the property a
    /// capture-into-a-`Vec` implementation cannot have. An infinite body is the
    /// test that tells them apart: this answers, and a synchronous one never
    /// would.
    #[test]
    fn an_unbounded_body_is_bounded_by_the_pipe_and_ended_by_the_close() {
        let run = crate::process::run_capturing;
        assert_eq!(
            run("read line < <(while true; do echo x; done); echo \"[$line]\"").1,
            "[x]\n"
        );
        // And for one that outlives the command that named it, so its own
        // `drop` is what ends it: the end has to GO before the wait, or the
        // wait is for a body this shell is itself blocking. Nothing here ever
        // opens the path -- the body is blocked on a full pipe from the start.
        assert_eq!(
            run("for f in <(while true; do echo x; done); do echo ok; done").1,
            "ok\n"
        );
    }

    /// The descriptor lives exactly as long as the COMMAND whose word named it,
    /// which is where ash pops it too -- onto and off the same redirection frame
    /// `evalcommand` pops.
    #[test]
    fn the_descriptor_ends_with_the_command_that_named_it() {
        let run = crate::process::run_capturing;
        // An assignment is that command, so its descriptor is gone before the
        // next one runs. Asserted on the LIST and not on what reading the dead
        // path then does: the descriptor NUMBER is handed straight back out --
        // to another test's pipe, this suite running its tests on concurrent
        // threads of one process -- so what a stale word names afterwards is not
        // this shell's to promise. Against the binary, where nothing else is
        // opening descriptors, ash and this shell both refuse it; the reuse is a
        // divergence of its own that `dev_fd_path` carries.
        //
        // The body here never ends, so the entry cannot be reaped and what is
        // left to see is exactly whether the end was released.
        let live = super::on_shell_stack(|| {
            let mut sh = crate::exec::Shell::new_for_test();
            sh.fds.set(1, super::Fd::Null);
            let _ = crate::exec::run_program(&mut sh, "f=<(while true; do echo x; done); :");
            let live = sh.procsubs.live();
            drop(sh);
            live
        })
        .expect("could not start the shell thread");
        assert_eq!(
            live, 0,
            "the assignment's descriptor outlived the assignment"
        );
        // A `for` list's descriptor belongs to the `for`, so it outlives every
        // command in the body. TWO of them, so the second iteration proves that
        // closing at the end of the body's command closed only what that
        // command opened.
        assert_eq!(
            run("for f in <(echo a) <(echo b); do read line < $f; echo \"[$line]\"; done").1,
            "[a]\n[b]\n"
        );
        // A clone carries NO entry of its parent's, which is what makes a
        // subshell safe here: one that dropped an entry would close a
        // descriptor its parent is still naming. The `for` list's is still live
        // across the subshell below, and the read after it proves it.
        assert_eq!(
            run("for f in <(echo a); do ( echo sub ); read line < $f; echo \"[$line]\"; done").1,
            "sub\n[a]\n"
        );
        // A command substitution reads the body's bytes too: ash answers `[a]`
        // for this, because its capture ends when the BODY closes its inherited
        // end and not when the substitution's own command does.
        assert_eq!(
            run("x=$( { echo a; } > >(while read y; do echo \"[$y]\"; done) ); echo \"($x)\"").1,
            "([a])\n"
        );
        // A descriptor the SHELL keeps outlives the command that opened it, so
        // the body cannot be waited for there: `exec 3>` still has a writer on
        // fd 3 when the `exec` is over, and joining at the end of that command
        // deadlocked (measured).
        //
        // The two lines are compared as a SET. `read x` returns on data, not on
        // EOF, so the body writes `[hi]` the moment `echo hi >&3` lands and the
        // two threads race for the capture buffer -- pinning one order failed
        // 24 runs in 300, which review measured and this test had.
        assert_eq!(
            sorted_lines(&run(
                "exec 3> >(while read x; do echo \"[$x]\"; done); echo hi >&3; exec 3>&-; echo done"
            ).1),
            ["[hi]", "done"]
        );
    }

    /// Every end is released BEFORE any body is waited for, at teardown as much
    /// as at the end of a command.
    ///
    /// A body's shell is a CLONE of this one's descriptor table, so `exec 3>`
    /// puts a writer on the FIRST body's pipe into the table the SECOND body
    /// inherits. Waiting for the first while the second's end was still open
    /// waited for an EOF only the second could send -- measured as a hang, at
    /// teardown, where a bare `Vec` did the joins one entry at a time. Found in
    /// review, with an external `cat` on both ends; this is the same shape with
    /// nothing but builtins, and ash answers it identically.
    #[test]
    fn teardown_releases_every_end_before_it_waits_for_any_body() {
        let src = concat!(
            "exec 3> >(while read x; do echo \"A:$x\"; done)\n",
            "for f in >(while read y; do echo \"B:$y\"; done); do :; done\n",
            "echo hi >&3\n",
            "exec 3>&-\n",
            "echo done\n",
        );
        // A SET, for the reason the `exec 3>` case above gives: the body writes
        // as soon as its `read` has data, not when the shell is finished.
        assert_eq!(
            sorted_lines(&crate::process::run_capturing(src).1),
            ["A:hi", "done"]
        );
    }

    /// A loop that opens one per iteration must not accumulate them. Each entry
    /// left behind is an unjoined thread with an 8 MiB stack, and the reaping
    /// that was supposed to prevent it ran only over what the command itself
    /// opened -- which is exactly the entry whose body has NOT finished yet,
    /// the outer command having seen EOF the instant the body let its end go.
    /// Both reviewers found it; one measured 200 iterations at 9.7 GB.
    ///
    /// This is the one property the shell has no output for, so it reads the
    /// list directly rather than through `run_capturing`.
    #[test]
    fn a_loop_of_substitutions_does_not_accumulate_entries() {
        let (kept, out) = super::on_shell_stack(|| {
            let out = std::sync::Arc::new(std::sync::Mutex::new(super::CaptureBuffer::default()));
            let mut sh = crate::exec::Shell::new_for_test();
            sh.fds.set(1, super::Fd::WriteBuf(out.clone()));
            let _ = crate::exec::run_program(
                &mut sh,
                // The body writes its line and then KEEPS GOING, so `read`
                // returns while it is still running and the entry cannot be
                // reaped by its own command. That is the case the sweep exists
                // for: a body that ends promptly is usually collected at its own
                // close and never tests anything.
                concat!(
                    "i=0; while [ $i -lt 200 ]; do i=$((i+1)); ",
                    "read line < <(echo $i; j=0; while [ $j -lt 300 ]; do j=$((j+1)); done); ",
                    "done; echo \"[$line]\"",
                ),
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while sh.procsubs.0.iter().any(|entry| !entry.ended()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "substitution did not finish"
                );
                std::thread::yield_now();
            }
            // The next ordinary command must reap every finished older body.
            let _ = crate::exec::run_program(&mut sh, ":");
            let kept = sh.procsubs.len();
            drop(sh);
            let text = out
                .lock()
                .map(|v| String::from_utf8_lossy(&v.bytes).into_owned());
            (kept, text.unwrap_or_default())
        })
        .expect("could not start the shell thread");
        assert_eq!(out, "[200]\n");
        assert_eq!(kept, 0, "completed substitutions left in the shell");
    }

    /// The same for a command that is not a SIMPLE one. ash bounds a
    /// substitution's life by the frame `evalcommand` pushes, which only a
    /// simple command has, so a `[[ ]]` operand -- a shape ash does not have at
    /// all -- had nothing to end it: measured at one descriptor an iteration,
    /// without bound, before every command took a mark of its own.
    #[test]
    fn a_loop_of_substitutions_outside_a_simple_command_does_not_accumulate() {
        let kept = super::on_shell_stack(|| {
            let mut sh = crate::exec::Shell::new_for_test();
            sh.fds.set(1, super::Fd::Null);
            let _ = crate::exec::run_program(
                &mut sh,
                "i=0; while [ $i -lt 200 ]; do i=$((i+1)); [[ -n <(true) ]]; done",
            );
            let kept = sh.procsubs.len();
            drop(sh);
            kept
        })
        .expect("could not start the shell thread");
        assert!(
            kept <= 40,
            "{kept} entries left after 200 conditional substitutions"
        );
    }

    /// Where ash reads no substitution, so neither does this: the two guards are
    /// the syntax class of a quoted `<` and `varnest`, and both are measured.
    #[test]
    fn quotes_and_a_brace_expansion_keep_the_text_literal() {
        let run = crate::process::run_capturing;
        assert_eq!(run("echo \"<(true)\"").1, "<(true)\n");
        assert_eq!(run("unset v; echo ${v:-<(true)}").1, "<(true)\n");
        assert_eq!(run("v=1; echo ${v:+<(true)}").1, "<(true)\n");
        // And the shape that is not even a word there: ash raises `bad
        // substitution` from its expander for `${#<(true)}`, status 2.
        let (st, _, err) = run("echo ${#<(true)}");
        assert_eq!(st, 2);
        assert!(err.contains("bad substitution"), "{err:?}");
    }

    /// The path is EXPANDED text and not a literal, so it is field-split like a
    /// command substitution's bytes. ash splits its own on `IFS=/` too; the
    /// COUNT is five here and four there because this path carries one more
    /// `/`, which is the whole of the difference.
    #[test]
    fn the_path_is_split_like_any_other_expansion() {
        assert_eq!(
            crate::process::run_capturing("IFS=/; set -- <(true); echo $#").1,
            "5\n"
        );
    }
}
