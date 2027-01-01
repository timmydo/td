//! The confined raw-syscall layer — the whole `unsafe` surface of this crate.
//!
//! The crate denies unsafe code except for the syscall instruction and
//! adoption of inherited and freshly created descriptors (UNSAFE.md, td-sh).
//!
//! Thirteen syscalls are reached from seven modules:
//! `builtin.rs`, for `ulimit` queries and the `umask` and `trap` builtins; `process.rs`, for the
//! guards that hand a subshell back the process state a real fork would have
//! kept for it, for the one that stops the shell listening to the terminal
//! while a foreground child runs, AND for the descriptor question `read -t`
//! asks; `term.rs`, for terminal mode and size; and `fd_exec.rs`, for
//! transferring explicit numbered descriptors to an external command;
//! `limits.rs`, for changes to the sole interpreter’s resource limits;
//! `interrupt.rs`, for the interrupt count and the waits that watch it; and
//! `group.rs`, for the process that leads a job's group and the terminal it gets.
//! None is reachable through safe `std`, which exposes no umask API, no
//! signal-disposition API, no terminal-mode API and no readiness API at all —
//! `IsTerminal` answers whether a descriptor is a terminal, never how wide, in
//! what mode, or whether reading it would wait.
//!
//! `umask(2)` is unusual and the wrappers below turn both quirks into
//! properties. It CANNOT FAIL — there is no error return — and it RETURNS THE
//! PREVIOUS MASK, which is the only way to observe the current one. That makes
//! reading it a set-and-restore, and it also makes the readback free: calling
//! `umask(new)` a second time is idempotent and returns whatever the first call
//! left, so `umask_set` can prove its own effect without a second syscall number
//! and without depending on `/proc` being mounted.
//!
//! `rt_sigaction(2)` takes one of THREE handler words, and `Disposition` cannot
//! spell a fourth. `SIG_DFL` and `SIG_IGN` run no code. `SIG_IGN` is what
//! `trap '' SIG` needs, which POSIX defines as a real kernel disposition rather
//! than shell bookkeeping: an ignore survives `execve`, so it is the half of
//! `trap` that has to reach the CHILDREN a shell starts. The third is `record`,
//! which adds one to the signal's counter. A script has it for each signal that
//! `trap 'action' SIG` is to answer, and runs the action after the command during
//! which the count moved (`exec.rs`). An interactive shell has it for SIGINT and
//! SIGQUIT, so that neither ends the session (`interrupt.rs`), and any shell has it
//! for a catchable signal it ignores when starting a program with the default
//! (`process.rs`). It returns through `restore`, the two instructions x86-64 asks a
//! program to supply for that. `execve` puts it back to the default, so no child
//! ever holds it.
//!
//! Both readbacks below make the same argument, and it is `losetup`'s: nothing
//! observable distinguishes a mask or a disposition that did not take. The wrong
//! mask shows up later as a file created with permissions nobody asked for, and
//! a signal the kernel still defaults on kills the shell at the moment the
//! script was written to survive.
//!
//! Deliberately NOT here: reading the mask out of `/proc/self/status`'s `Umask:`
//! field. It is real and it is safe, but it answers only half the builtin (there
//! is no way to SET through it), so it would buy a `/proc` dependency without
//! removing the syscall. Nor `sigaltstack(2)`:
//! this shell runs on no alternate stack. Nor
//! `isatty`, which `std::io::IsTerminal` already answers safely.
//!
//! `ioctl(2)` is the one with a REQUEST roster rather than a single meaning, so
//! the five it may issue are pinned by value and `ioctl` refuses anything else
//! before the syscall — the roster is code, not just a test.
//!
//! `poll(2)` answers whether a read or a write would return without waiting,
//! for `read -t` and for an interactive shell that must not be stuck in either
//! when Ctrl-C comes. Nothing in `std` asks it. Its absence is the one the shell had to
//! ANNOUNCE: readiness was answered from the descriptor table's own shape, which
//! is right for a cursor over a here-document and a guess about a pipe, a FIFO,
//! a socket or an idle terminal, so `-t` refused those rather than guess.

use std::os::fd::RawFd;

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
compile_error!("td-sh's syscall layer is x86_64-linux only (raw syscall ABI)");

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use crate::limits::{Limit, Resource};

const SYS_PRLIMIT64: usize = 302;
const SYS_KILL: usize = 62;
const SYS_RT_SIGPROCMASK: usize = 14;
const SYS_WAIT4: usize = 61;
const SYS_WAITID: usize = 247;
const SYS_MEMFD_CREATE: usize = 319;
const SYS_POLL: usize = 7;
const SYS_RT_SIGACTION: usize = 13;
const SYS_IOCTL: usize = 16;
const SYS_FCNTL: usize = 72;
const SYS_UMASK: usize = 95;
const SYS_DUP3: usize = 292;
const SYS_CLOSE_RANGE: usize = 436;

/// Every bit `umask(2)` can hold: the nine rwx permission bits and NOT ONE MORE.
/// Linux's `sys_umask` ands the argument with `S_IRWXUGO`, so setuid, setgid and
/// sticky are simply dropped -- a file-creation mask has no say over them. The
/// clamp is here rather than left to the kernel so a caller's arithmetic slip
/// cannot be silently reinterpreted.
pub const MODE_BITS: u32 = 0o777;

/// The two handler words that run no code: `SIG_DFL` hands the signal back to
/// the kernel, `SIG_IGN` discards it. Both are magic small integers rather than
/// addresses, which is why neither needs the `SA_RESTORER` that `record` returns
/// through.
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;

/// `sa_flags` for `record`: the third word is a return trampoline, and a system
/// call the handler interrupted goes on afterwards. `poll` never does.
const SA_RESTORER: usize = 0x0400_0000;
const SA_RESTART: usize = 0x1000_0000;

/// What `record` has counted of each signal, by its number, wrapping.
static COUNTS: [AtomicU32; SIG_MAX as usize + 1] =
    [const { AtomicU32::new(0) }; SIG_MAX as usize + 1];

/// How many of `signo` this process has recorded. Only a difference between two
/// answers means anything.
pub(super) fn recorded(signo: u8) -> u32 {
    COUNTS
        .get(usize::from(signo))
        .map_or(0, |count| count.load(Ordering::SeqCst))
}

/// How many interrupts this process has recorded.
pub(super) fn interrupts() -> u32 {
    recorded(2)
}

/// The same for SIGTSTPs.
pub(super) fn suspends() -> u32 {
    recorded(20)
}

/// The one signal handler. An atomic add is all it does, which is safe on any
/// thread at any instruction: no lock, no allocation, no call into `std`.
extern "C" fn record(signo: i32) {
    if let Some(count) = COUNTS.get(signo as usize) {
        count.fetch_add(1, Ordering::SeqCst);
    }
}

/// Where `record` returns to: `rt_sigreturn(2)`, number 15, which finds the
/// interrupted context at the stack pointer. It takes no argument, never
/// returns, and only the kernel ever enters it.
// SAFETY: the body needs no stack frame and does not fall through, since
// `rt_sigreturn` resumes the interrupted code.
#[allow(unsafe_code)]
#[unsafe(naked)]
extern "C" fn restore() {
    core::arch::naked_asm!("mov rax, 15", "syscall")
}

/// x86-64 `struct kernel_sigaction`, as FOUR words in THIS order: the handler,
/// `sa_flags`, `sa_restorer`, then `sa_mask` (one 64-bit `sigset_t`, last for
/// extensibility). A plain array rather than a `#[repr(C)]` struct, so the order
/// is a tested function of how `install` and `decode` spell it -- a handler
/// written at the wrong offset is a well-formed `sa_flags` and a disposition
/// left alone. The COUNT is pinned because `sys_rt_sigaction` copies `sizeof(
/// struct sigaction)` through the pointer with no length negotiation, so a
/// shorter buffer is an out-of-bounds kernel write from code the compiler reads
/// as safe.
const SIGACTION_WORDS: usize = 4;

/// The buffer is exactly `sizeof(struct sigaction)`, checked where it MATTERS:
/// the shipped binary is compiled by `recipes/src/recipes/td-sh.rs` calling
/// rustc directly and never runs a test, so a `#[test]` would pin this only in
/// the gate. A short buffer is an out-of-bounds kernel write, which is not a
/// thing to learn about from a test that did not run.
const _: () = assert!(SIGACTION_WORDS * core::mem::size_of::<usize>() == 32);

/// `sizeof(sigset_t)`. `sys_rt_sigaction` compares its fourth argument against
/// this exactly and answers `EINVAL` on any other value, which is what makes a
/// mis-sized struct a refusal rather than a partial read.
const SIGSETSIZE: usize = 8;

/// Linux's `_NSIG`: the highest number `valid_signal` accepts.
pub const SIG_MAX: u8 = 64;

/// The two `sig_kernel_only` signals. `do_sigaction` answers `EINVAL` for both
/// whenever an action is supplied, so nothing here asks -- which keeps every
/// refusal below a case of the kernel disagreeing about something it could have
/// done, rather than an expected failure callers learn to skip past.
const UNCHANGEABLE: &[u8] = &[9, 19];

/// The single raw-syscall entry point (x86_64 SysV syscall ABI), copied from
/// `td-util/src/sys.rs`. Its body owns the only assembly instruction. The scoped
/// `#[allow]` covers where `unsafe` may appear, not what may be passed here — this
/// fn is safe to call, so module privacy and the source guard pin its typed callers.
/// The fifth argument is always zero: only `waitid` has one, a pointer that is not used.
#[inline]
#[allow(unsafe_code)]
fn syscall4(n: usize, a1: usize, a2: usize, a3: usize, a4: usize) -> isize {
    let ret: isize;
    // SAFETY: the `syscall` instruction clobbers rcx/r11 and returns in rax; the
    // args are plain integers or a pointer-as-usize whose pointee the caller keeps
    // live and correctly sized across the call. `options(nomem)` is deliberately
    // ABSENT and load-bearing by its absence: `rt_sigaction` has the kernel WRITE
    // the previous action through one pointer and READ the new one through
    // another. Those addresses reach here only as integers, and this asm is what
    // makes both accesses visible to the compiler -- an alloca whose address is
    // cast to an integer and passed to an asm that may touch memory is escaped,
    // so its stores cannot be eliminated and its slot cannot be reused across the
    // call. `nomem` would withdraw exactly that.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") 0usize,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

fn fd_result(ret: isize) -> std::io::Result<i32> {
    if ret < 0 {
        Err(std::io::Error::from_raw_os_error((-ret) as i32))
    } else {
        Ok(ret as i32)
    }
}

const F_DUPFD_CLOEXEC: usize = 1030;
const F_GETFD: usize = 1;
const F_SETFD: usize = 2;
const FD_CLOEXEC: usize = 1;
const CLOSE_RANGE_UNSHARE: usize = 2;

pub fn get_limit(resource: Resource) -> std::io::Result<Limit> {
    let mut limit = Limit::default();
    fd_result(syscall4(
        SYS_PRLIMIT64,
        0,
        resource as usize,
        0,
        (&mut limit as *mut Limit) as usize,
    ))?;
    Ok(limit)
}

pub fn set_limit(resource: Resource, limit: Limit) -> std::io::Result<()> {
    fd_result(syscall4(
        SYS_PRLIMIT64,
        0,
        resource as usize,
        (&limit as *const Limit) as usize,
        0,
    ))
    .map(drop)
}

/// Only a successful dup of a borrowed fd enters this owner.
pub(super) struct Transfer(std::fs::File);

impl Transfer {
    pub(super) fn new(source: std::os::fd::BorrowedFd<'_>, floor: i32) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        fd_result(syscall4(
            SYS_FCNTL,
            source.as_raw_fd() as usize,
            F_DUPFD_CLOEXEC,
            floor.max(3) as usize,
            0,
        ))
        .map(|fd| Self(own_file(fd)))
    }
    pub(super) fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        use std::os::fd::AsFd;
        self.0.as_fd()
    }
}

/// A fresh worker splits its fd table from the interpreter without closing
/// any valid descriptor. All remapping below is local to that worker.
pub(super) struct PrivateTable(std::marker::PhantomData<std::rc::Rc<()>>);
impl PrivateTable {
    pub(super) fn split() -> std::io::Result<Self> {
        let end = u32::MAX as usize;
        fd_result(syscall4(SYS_CLOSE_RANGE, end, end, CLOSE_RANGE_UNSHARE, 0))
            .map(|_| Self(std::marker::PhantomData))
    }
    pub(super) fn install(
        &self,
        dest: i32,
        source: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        match source {
            Some(src) if src.as_raw_fd() == dest => {
                fd_result(syscall4(SYS_FCNTL, dest as usize, F_SETFD, 0, 0)).map(drop)
            }
            Some(src) => fd_result(syscall4(
                SYS_DUP3,
                src.as_raw_fd() as usize,
                dest as usize,
                0,
                0,
            ))
            .map(drop),
            None if dest >= 3 => {
                match fd_result(syscall4(SYS_FCNTL, dest as usize, F_SETFD, FD_CLOEXEC, 0)) {
                    Err(e) if e.raw_os_error() == Some(9) => Ok(()),
                    result => result.map(drop),
                }
            }
            None => Err(std::io::ErrorKind::InvalidInput.into()),
        }
    }
}

/// At shell startup only, transfer ownership of an inherited descriptor
/// into the virtual table. Never adopt a Rust-owned close-on-exec handle.
pub(super) fn take_inherited(fd: i32) -> std::io::Result<Option<std::fs::File>> {
    if fd < 3 || syscall4(SYS_FCNTL, fd as usize, F_GETFD, 0, 0) != 0 {
        return Ok(None);
    }
    fd_result(syscall4(SYS_FCNTL, fd as usize, F_SETFD, FD_CLOEXEC, 0))?;
    Ok(Some(own_file(fd)))
}

// Only a fresh duplicate, a newly created memfd, or the startup check
// above can establish sole ownership of a raw descriptor.
#[allow(unsafe_code)]
fn own_file(fd: i32) -> std::fs::File {
    use std::os::fd::FromRawFd;
    // SAFETY: each caller transfers the sole owner exactly once.
    unsafe { std::fs::File::from_raw_fd(fd) }
}

const MFD_FLAGS: usize = 0x0001 | 0x0002 | 0x0008;
const F_ADD_SEALS: usize = 1033;
const HERE_SEALS: usize = 0x0001 | 0x0002 | 0x0004 | 0x0008;

/// Large here-documents must survive a real exec without a writer thread.
pub(super) fn here_file(bytes: &[u8]) -> std::io::Result<std::fs::File> {
    use std::io::{Seek, Write};
    use std::os::fd::AsRawFd;
    let fd = fd_result(syscall4(
        SYS_MEMFD_CREATE,
        c"td-sh-here".as_ptr() as usize,
        MFD_FLAGS,
        0,
        0,
    ))?;
    let mut file = own_file(fd);
    file.write_all(bytes)?;
    file.rewind()?;
    fd_result(syscall4(
        SYS_FCNTL,
        file.as_raw_fd() as usize,
        F_ADD_SEALS,
        HERE_SEALS,
        0,
    ))?;
    Ok(file)
}

/// Only exact child PIDs may be waited on. The interactive loop also
/// needs stop notifications and a nonblocking background status query.
pub(super) enum Wait {
    Exit,
    Job,
    PollJob,
}

/// Whether a child's PID is still its own.
enum End {
    Unseen,
    Seen(std::process::ExitStatus),
    /// The kernel knows no such child of this process.
    Unknown,
}

/// A child of this process and, for the kernel, the holder of its PID until
/// `wait` has seen it end: nothing else waits for it. A signal and the terminal
/// go nowhere but to one of these, and to none that has been seen to end, so
/// neither reaches a process that has come by the number since.
pub(super) struct OwnChild {
    pid: i32,
    end: End,
}

/// What a wait answers for a PID that is no child's.
const ECHILD: i32 = 10;

impl OwnChild {
    pub(super) fn spawn(command: &mut std::process::Command) -> std::io::Result<Self> {
        let child = command.spawn()?;
        let pid = i32::try_from(child.id()).map_err(|_| std::io::ErrorKind::InvalidData)?;
        Ok(Self {
            pid,
            end: End::Unseen,
        })
    }

    pub(super) fn id(&self) -> u32 {
        self.pid.unsigned_abs()
    }

    /// Wait until `wait` has an end, a stop or a resumption to report, and leave it to
    /// that one: until then a child that has ended keeps its PID and its `/proc/PID`.
    pub(super) fn await_change(&mut self) -> std::io::Result<()> {
        const P_PID: usize = 1;
        // WSTOPPED | WEXITED | WCONTINUED | WNOWAIT
        const LOOK: usize = 2 | 4 | 8 | 0x0100_0000;
        if matches!(self.end, End::Seen(_)) {
            return Ok(());
        }
        let pid = self.unreaped()? as usize;
        loop {
            let ret = syscall4(SYS_WAITID, P_PID, pid, 0, LOOK);
            if ret != -4 {
                return fd_result(ret).map(drop).inspect_err(|e| self.lost(e));
            }
        }
    }

    /// A PID that the kernel says is no child's is not this one's any more.
    fn lost(&mut self, error: &std::io::Error) {
        if error.raw_os_error() == Some(ECHILD) {
            self.end = End::Unknown;
        }
    }

    /// `None` where there is nothing to report yet. An end is reported each time.
    pub(super) fn wait(&mut self, how: Wait) -> std::io::Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        match self.end {
            End::Unseen => {}
            End::Seen(status) => return Ok(Some(status)),
            End::Unknown => return Err(std::io::Error::from_raw_os_error(ECHILD)),
        }
        let options = match how {
            Wait::Exit => 0,
            Wait::Job => 2,             // WUNTRACED
            Wait::PollJob => 1 | 2 | 8, // WNOHANG | WUNTRACED | WCONTINUED
        };
        let mut status = 0i32;
        let ret = loop {
            let ret = syscall4(
                SYS_WAIT4,
                self.pid as usize,
                (&mut status as *mut i32) as usize,
                options,
                0,
            );
            if ret != -4 {
                break ret;
            }
        };
        let got = fd_result(ret).inspect_err(|e| self.lost(e))?;
        if got == 0 {
            return Ok(None);
        }
        let status = std::process::ExitStatus::from_raw(status);
        if status.stopped_signal().is_none() && !status.continued() {
            self.end = End::Seen(status);
        }
        Ok(Some(status))
    }

    /// The PID, while it is this child's.
    fn unreaped(&self) -> std::io::Result<i32> {
        const ESRCH: i32 = 3;
        match self.end {
            End::Unseen => Ok(self.pid),
            _ => Err(std::io::Error::from_raw_os_error(ESRCH)),
        }
    }

    /// The group this child leads. kill(-1, ...) denotes every accessible process,
    /// so none is led by a PID that is not greater than one.
    fn group(&self) -> std::io::Result<i32> {
        self.unreaped().and_then(|pid| match pid {
            ..=1 => Err(std::io::ErrorKind::InvalidInput.into()),
            pid => Ok(pid),
        })
    }

    /// SIGCONT for the group this child leads.
    pub(super) fn resume_group(&self) -> std::io::Result<()> {
        let group = self.group()?;
        fd_result(syscall4(SYS_KILL, (-group) as usize, 18, 0, 0)).map(drop)
    }

    /// SIGTERM for it.
    pub(super) fn end_group(&self) -> std::io::Result<()> {
        let group = self.group()?;
        fd_result(syscall4(SYS_KILL, (-group) as usize, 15, 0, 0)).map(drop)
    }

    /// SIGTTIN for it, as the kernel sends where one of the group reads the
    /// terminal from the background.
    pub(super) fn stop_group_for_input(&self) -> std::io::Result<()> {
        let group = self.group()?;
        fd_result(syscall4(SYS_KILL, (-group) as usize, 21, 0, 0)).map(drop)
    }

    /// SIGTSTP for it, as Ctrl-Z sends.
    pub(super) fn suspend_group(&self) -> std::io::Result<()> {
        let group = self.group()?;
        fd_result(syscall4(SYS_KILL, (-group) as usize, 20, 0, 0)).map(drop)
    }

    /// SIGKILL for this child alone, which it cannot outlast even when stopped.
    pub(super) fn kill(&self) -> std::io::Result<()> {
        let pid = self.unreaped()?;
        fd_result(syscall4(SYS_KILL, pid as usize, 9, 0, 0)).map(drop)
    }

    /// SIGTSTP for this child alone.
    pub(super) fn suspend(&self) -> std::io::Result<()> {
        let pid = self.unreaped()?;
        fd_result(syscall4(SYS_KILL, pid as usize, 20, 0, 0)).map(drop)
    }

    /// Give the terminal to the group this child leads.
    pub(super) fn bring_forward(&self) -> std::io::Result<()> {
        hand_terminal(self.group()?)
    }
}

/// A kernel refusal, as the negative errno the raw ABI returns in place of
/// libc's `-1` plus `errno`.
fn check(what: &str, ret: isize) -> Result<(), String> {
    if ret < 0 {
        return Err(format!("{what}: errno {}", -ret));
    }
    Ok(())
}

/// `umask(mask)` — install `mask`, returning the PREVIOUS one.
///
/// Private on purpose: every caller outside this module goes through `umask_get`
/// or `umask_set`, so the set-and-restore and the readback cannot be forgotten.
fn umask(mask: u32) -> u32 {
    (syscall4(SYS_UMASK, (mask & MODE_BITS) as usize, 0, 0, 0) as u32) & MODE_BITS
}

/// The shell's own view of the mask, so reading one costs no syscall and opens
/// no window.
///
/// There is no "read" syscall: learning the mask means SETTING zero and putting
/// it back, and for the two instructions in between the process has NO mask at
/// all. That was safe while pipeline stages ran one at a time — the shell was
/// the only thing running — and it stopped being safe the moment they ran
/// concurrently, because a sibling stage creating a file inside that window gets
/// it with permissions nobody asked for. Silent, and exactly the failure the
/// readback in `umask_set` exists to prevent at the other end.
///
/// So the dance happens ONCE, in `umask_prime`, before any stage can exist, and
/// after that the shell answers from what it remembers. That is sound because
/// nothing else can change this process's mask: `umask(2)` is reachable only
/// through this module, `main.rs`'s confinement tests pin `builtin.rs` and
/// `process.rs` as the only callers, and a child's own `umask` cannot reach back
/// into its parent.
static CURRENT: Mutex<u32> = Mutex::new(0o022);

/// Read the mask the one way that needs the window, and remember it. Called from
/// `main` before the shell runs anything, which is what keeps the window
/// single-threaded; calling it twice is harmless but pointless.
pub fn umask_prime() {
    let mut cur = lock_current();
    let old = umask(0);
    let _ = umask(old);
    *cur = old;
}

/// The current mask, from the shell's own record.
pub fn umask_get() -> u32 {
    *lock_current()
}

/// The record, whether or not a panicking thread poisoned it. Poisoning cannot
/// actually happen — this crate is `panic = "abort"`, so nothing unwinds out of
/// a held lock — but reading THROUGH it rather than around it means the two
/// accessors cannot disagree about what a poisoned lock means, which is the kind
/// of difference that only shows up once it matters.
fn lock_current() -> std::sync::MutexGuard<'static, u32> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Install `mask`, and REFUSE unless the kernel agrees it took.
///
/// The second call is the readback, not a second write: it asks for the same
/// mask again, so it changes nothing, and its return value is what the first
/// call actually left in place.
///
/// The record is held for the WHOLE of that, which is what makes the readback
/// mean anything now that pipeline stages run at once. Two stages each setting a
/// mask would otherwise interleave their two calls, and each would read back the
/// OTHER's mask and report `kernel kept …` about a kernel that had done exactly
/// what it was told — measured at 6 spurious diagnostics in 100 runs of
/// `umask 077 | umask 022` before this lock. Holding it also keeps the record and
/// the kernel in step, since the update lands before any other stage can look.
pub fn umask_set(mask: u32) -> Result<(), String> {
    let mask = mask & MODE_BITS;
    let mut cur = lock_current();
    let _prev = umask(mask);
    let took = umask(mask);
    // What the kernel KEPT, recorded before the disagreement is reported: the
    // mask is installed either way, so a record left holding the old value would
    // have the shell reporting one mask while creating files under another --
    // compounding exactly the disagreement this readback exists to catch.
    *cur = took;
    if took != mask {
        return Err(format!("umask: kernel kept {took:04o}, not {mask:04o}"));
    }
    Ok(())
}

/// `struct termios` as the x86-64 kernel lays it out: four `u32` flag words, a
/// `c_line` byte, then `NCCS` = 19 control characters. OPAQUE here — this module
/// never decides what a field means, so the layout knowledge lives in exactly
/// one place (`term.rs`), next to the readback that checks it.
pub const TERMIOS_LEN: usize = 36;

/// `struct winsize`: four `u16` — rows, columns, and two pixel fields td ignores.
pub const WINSIZE_LEN: usize = 8;

// Pinned in the SHIPPED build, not only in a test: `TCGETS` and `TIOCGWINSZ`
// copy `sizeof(struct …)` through the pointer with no length negotiation, so a
// short buffer is an out-of-bounds kernel write into a stack array — from code
// the compiler reads as `deny(unsafe_code)` clean. The binary the image runs is
// compiled by `recipes/src/recipes/td-sh.rs` calling rustc directly and never
// runs a test, so a `#[test]` would pin these only in the gate. Same argument as
// `SIGACTION_WORDS` above.
const _: () = assert!(TERMIOS_LEN == 4 * 4 + 1 + 19);
const _: () = assert!(WINSIZE_LEN == 4 * 2);

/// `ioctl(2)` is ONE syscall onto an unbounded space of operations, so the number
/// in `rax` is not the surface — the request in `rsi` is. All five are pinned by
/// VALUE, and `ioctl` below refuses anything outside this list BEFORE issuing,
/// so the roster is enforced in code rather than only in a test.
///
/// `TCGETS`/`TCSETS` read and set the line discipline, which is what lets the
/// shell take a keystroke without waiting for Enter. `TIOCGWINSZ` asks how many
/// columns and rows there are, so that a line longer than the terminal is wide
/// can be drawn again over the rows it takes.
const TCGETS: usize = 0x5401;
const TCSETS: usize = 0x5402;
const TIOCGWINSZ: usize = 0x5413;
const TIOCGPGRP: usize = 0x540f;
const TIOCSPGRP: usize = 0x5410;
const IOCTL_REQUESTS: &[usize] = &[TCGETS, TCSETS, TIOCGWINSZ, TIOCGPGRP, TIOCSPGRP];

/// The ONE `ioctl` call site, and the gate on its request.
///
/// Deliberately NOT in that roster: `TIOCSWINSZ` (the setter; nothing td ships
/// has a reason to resize an operator's terminal), `TCSETSW`/`TCSETSF` (they
/// drain or discard pending terminal I/O another process may own), and `TIOCSTI`
/// (it injects input into a terminal, the classic escape from a restricted
/// session). Another request is an amendment to UNSAFE.md.
fn ioctl(fd: RawFd, request: usize, arg: usize) -> Result<(), String> {
    if !IOCTL_REQUESTS.contains(&request) {
        return Err(format!(
            "ioctl: request {request:#x} is not td-sh's to issue"
        ));
    }
    check("ioctl", syscall4(SYS_IOCTL, fd as usize, request, arg, 0))
}

/// The interactive shell's physical stdin remains open across virtual redirections.
pub(super) fn owns_terminal() -> bool {
    group_in_front(0).is_some_and(|group| u32::try_from(group) == Ok(std::process::id()))
        // The child must remain waitable until we collect it. An inherited
        // SIGCHLD ignore or SA_NOCLDWAIT would let its PID be recycled.
        && query(17).is_ok_and(|action| {
            let [_, flags, ..] = action;
            decode(&action) == Some(Disposition::Default) && flags & 2 == 0
        })
}

/// Whether `fd` is the terminal of this process's session.
pub(super) fn controls(fd: RawFd) -> bool {
    group_in_front(fd).is_some()
}

fn group_in_front(fd: RawFd) -> Option<i32> {
    let mut group = 0i32;
    ioctl(fd, TIOCGPGRP, (&mut group as *mut i32) as usize)
        .is_ok()
        .then_some(group)
}

/// The signals `block` and `restore_mask` move, bit 0 being signal 1.
#[derive(Clone, Copy)]
pub(super) struct Mask(u64);

/// Block `more` on this thread, and return what was blocked before.
fn block(Mask(more): Mask) -> std::io::Result<Mask> {
    let mut previous = 0u64;
    fd_result(syscall4(
        SYS_RT_SIGPROCMASK,
        0,
        (&more as *const u64) as usize,
        (&mut previous as *mut u64) as usize,
        SIGSETSIZE,
    ))?;
    Ok(Mask(previous))
}

/// Put back on this thread what `block` returned.
pub(super) fn restore_mask(Mask(previous): Mask) -> std::io::Result<()> {
    fd_result(syscall4(
        SYS_RT_SIGPROCMASK,
        2,
        (&previous as *const u64) as usize,
        0,
        SIGSETSIZE,
    ))
    .map(drop)
}

/// Block every signal that `may_catch` allows, for `interrupt::Withheld`.
pub(super) fn block_caught() -> std::io::Result<Mask> {
    let caught = (1..=SIG_MAX).filter(|&signo| may_catch(signo));
    block(Mask(caught.fold(0, |mask, signo| mask | bit(signo))))
}

/// `signo` in a kernel `sigset_t`.
pub(super) fn bit(signo: u8) -> u64 {
    1u64.checked_shl(u32::from(signo).wrapping_sub(1))
        .unwrap_or(0)
}

/// Take the terminal back for this process's own group.
pub(super) fn take_terminal() -> std::io::Result<()> {
    let own = i32::try_from(std::process::id()).map_err(|_| std::io::ErrorKind::InvalidData)?;
    hand_terminal(own)
}

/// Linux sends SIGTTOU when a background group reclaims the terminal.
/// Block it only on this thread for the ioctl, restoring the exact prior mask.
fn hand_terminal(group: i32) -> std::io::Result<()> {
    let previous = block(Mask(1 << (22 - 1)))?;
    let result = ioctl(0, TIOCSPGRP, (&group as *const i32) as usize);
    restore_mask(previous)?;
    result.map_err(std::io::Error::other)
}

/// `ioctl(fd, TCGETS, &mut termios)` — read the current line discipline.
pub fn termios_get(fd: RawFd, out: &mut [u8; TERMIOS_LEN]) -> Result<(), String> {
    ioctl(fd, TCGETS, out.as_mut_ptr() as usize)
}

/// `ioctl(fd, TCSETS, &termios)` — set it, effective immediately.
pub fn termios_set(fd: RawFd, termios: &[u8; TERMIOS_LEN]) -> Result<(), String> {
    ioctl(fd, TCSETS, termios.as_ptr() as usize)
}

/// `ioctl(fd, TIOCGWINSZ, &mut winsize)` — the terminal's size.
pub fn window_size(fd: RawFd, out: &mut [u8; WINSIZE_LEN]) -> Result<(), String> {
    ioctl(fd, TIOCGWINSZ, out.as_mut_ptr() as usize)
}

/// `struct pollfd`: `int fd; short events; short revents;` — two words on
/// x86-64, laid out as a plain `[u32; 2]` rather than a `#[repr(C)]` type so its
/// field ORDER is a tested function, as td-pty's winsize is. The two
/// `short`s share the second word, little-endian: `events` low, `revents` high.
/// A swapped pair is a well-formed request for a DIFFERENT event, which the
/// kernel accepts and answers.
const POLLFD_WORDS: usize = 2;

/// Exactly ONE descriptor. Named rather than written as a bare `1` at the call
/// site so the count the kernel is TOLD and the buffer it may write through are
/// pinned together: `nfds = 2` over an eight-byte buffer is precisely the
/// out-of-bounds kernel write `POLLFD_WORDS` exists to prevent, and a literal
/// there is a number no test looks at.
const POLLFD_COUNT: usize = 1;

/// Pinned in the SHIPPED build, not only in a test, for the reason the termios
/// and winsize lengths are: `poll(2)` reads `nfds * sizeof(struct pollfd)`
/// through the pointer and writes `revents` back through it, with no length
/// negotiation, so a short buffer is an out-of-bounds kernel write from code the
/// compiler reads as `deny(unsafe_code)` clean.
const _: () = assert!(POLLFD_COUNT * POLLFD_WORDS * core::mem::size_of::<u32>() == 8);

/// The event bits this shell asks about and the ones it accepts as an answer.
///
/// `POLLIN` and `POLLOUT` are the two REQUESTED, one at a time. The other three
/// are output-only — the kernel reports them whether or not they were asked for
/// — and each means the operation would return at once rather than block: end of
/// file on a pipe whose writer is gone, an error condition, or a descriptor that
/// is not open. That is the question `read -t` asks, so all of them count as
/// ready. It is also what `read -t 0 </dev/null` has always answered, and why
/// ash answers 0 for a closed descriptor: not "there are bytes" but "a read
/// would not wait".
const POLLIN: u32 = 0x001;
const POLLOUT: u32 = 0x004;
const POLLERR: u32 = 0x008;
const POLLHUP: u32 = 0x010;
const POLLNVAL: u32 = 0x020;
const POLL_ANYWAY: u32 = POLLERR | POLLHUP | POLLNVAL;

/// The request as the kernel reads it: `fd` in the first word, `events` in the
/// LOW half of the second. Little-endian x86-64, and a function rather than an
/// inline expression so the field order is something a test can state.
fn pollfd(fd: u32, events: u32) -> [u32; POLLFD_WORDS] {
    [fd, events]
}

/// `revents`, which the kernel writes into the HIGH half of that second word.
///
/// Reading the wrong half is not otherwise detectable: the event asked for is
/// also one that counts as ready, so a wrapper that read the request back as
/// though it were the answer would say "ready" whenever poll returned at all
/// and agree with every other observation.
fn revents(words: &[u32; POLLFD_WORDS]) -> u32 {
    words.get(1).map_or(0, |w| w >> 16)
}

/// Whether a read on `fd` would return without waiting, blocking up to
/// `timeout_ms` for that to become true (0 asks and returns at once; a negative
/// value would wait forever and no caller passes one).
pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> Result<bool, String> {
    poll_ready(fd, POLLIN, timeout_ms, true)
}

/// The same, but a signal handled on this thread ends the wait early.
pub fn poll_or_signal(fd: RawFd, timeout_ms: i32) -> Result<bool, String> {
    poll_ready(fd, POLLIN, timeout_ms, false)
}

/// The same for a write. On a pipe the answer promises room for `PIPE_BUF`
/// bytes and no more.
pub fn poll_writable(fd: RawFd, timeout_ms: i32) -> Result<bool, String> {
    poll_ready(fd, POLLOUT, timeout_ms, true)
}

/// The ONE `poll` call site. What is pinned is the ARGUMENT: one descriptor, one
/// of two events, and a buffer whose length the kernel is told matches what it
/// may write.
fn poll_ready(fd: RawFd, event: u32, timeout_ms: i32, go_on: bool) -> Result<bool, String> {
    // Both guards refuse an ANSWER rather than a failure, which is why they are
    // here and not left to the kernel. `poll` IGNORES a negative descriptor —
    // revents 0, not counted — so `read -t 5` on one would wait the whole five
    // seconds and report a timeout that never happened; and a negative timeout
    // is poll's spelling of "wait forever", which is the one thing `read -t`
    // exists to avoid. Neither is reachable from today's callers.
    let Ok(fd_word) = u32::try_from(fd) else {
        return Err(format!("poll: bad descriptor {fd}"));
    };
    if timeout_ms < 0 {
        return Err(format!("poll: negative timeout {timeout_ms}"));
    }
    // `revents` is what the kernel writes back, so the second word starts as the
    // request alone and is read for the answer afterwards.
    let mut request = pollfd(fd_word, event);
    let started = std::time::Instant::now();
    let mut left = timeout_ms;
    let ret = loop {
        let ret = syscall4(
            SYS_POLL,
            request.as_mut_ptr() as usize,
            POLLFD_COUNT,
            left as usize,
            0,
        );
        // `record` ran on this thread, and Linux never restarts a poll past a
        // handler. It goes on for what is left of the time, and the caller looks
        // at the count.
        if ret != -4 {
            break ret;
        }
        if !go_on {
            return Ok(false);
        }
        let spent = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        left = timeout_ms.saturating_sub(spent).max(0);
    };
    check("poll", ret)?;
    // 0 means the timeout expired with nothing ready. Otherwise the answer is in
    // the HIGH half of the second word, and the operation is ready if the event
    // or any of the three output-only bits came back — an empty `revents` with a
    // positive return would be the kernel contradicting itself, and is reported
    // rather than guessed at.
    if ret == 0 {
        return Ok(false);
    }
    let answer = revents(&request);
    if answer & (event | POLL_ANYWAY) == 0 {
        return Err(format!("poll: returned {ret} with revents {answer:#x}"));
    }
    Ok(true)
}

/// The three dispositions td-sh installs, and a type that cannot spell a fourth.
///
/// No other HANDLER is representable. Reads answer with one of these or with
/// `None`, and `None` is a disposition td-sh must leave alone rather than one it
/// could put back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    Default,
    Ignore,
    /// Count it and carry on. Used for signals a script catches, a prompt's
    /// keys and catchable signals ignored by a shell starting a child that
    /// needs the default.
    Record,
}

/// Whether `signo` is one `rt_sigaction` will accept an action for at all.
pub fn changeable(signo: u8) -> bool {
    (1..=SIG_MAX).contains(&signo) && !UNCHANGEABLE.contains(&signo)
}

/// Whether the shell can install its handler for `signo`. Not SIGCHLD, whose
/// disposition is never changed. Nor what the processor raises for a fault, where a
/// handler that returns has the same instruction fault for ever. Nor SIGTTIN and
/// SIGTTOU: the system call that raised one starts again after the handler, and
/// raises it again. Nor the two that the C library keeps for its threads.
pub(super) fn may_catch(signo: u8) -> bool {
    const FAULTS: &[u8] = &[4, 5, 7, 8, 11, 31];
    const RAISED_AGAIN: &[u8] = &[21, 22];
    const LIBRARY: &[u8] = &[32, 33];
    let refused = [&[17], FAULTS, RAISED_AGAIN, LIBRARY];
    changeable(signo) && !refused.iter().any(|them| them.contains(&signo))
}

/// `rt_sigaction(signo, act, old, sigsetsize)`, with both structs passed as
/// addresses and 0 standing for the NULL that makes each one optional. The ONE
/// call site for this syscall, so the argument order is written down once.
fn rt_sigaction(signo: u8, act: usize, old: usize) -> Result<(), String> {
    check(
        "rt_sigaction",
        syscall4(SYS_RT_SIGACTION, signo as usize, act, old, SIGSETSIZE),
    )
}

/// Read `signo`'s action without touching it: `act` is NULL, so the kernel only
/// writes the previous one back.
fn query(signo: u8) -> Result<[usize; SIGACTION_WORDS], String> {
    let mut old = [0usize; SIGACTION_WORDS];
    rt_sigaction(signo, 0, old.as_mut_ptr() as usize)?;
    Ok(old)
}

/// Install `want` for `signo` and return the action it replaced.
fn install(signo: u8, want: Disposition) -> Result<[usize; SIGACTION_WORDS], String> {
    // The annotation is what makes a change to `SIGACTION_WORDS` a compile error
    // here instead of a short buffer the kernel writes past.
    let act: [usize; SIGACTION_WORDS] = action(want);
    let mut old = [0usize; SIGACTION_WORDS];
    rt_sigaction(signo, act.as_ptr() as usize, old.as_mut_ptr() as usize)?;
    Ok(old)
}

/// The address `record` is installed by.
fn recorder() -> usize {
    record as extern "C" fn(i32) as usize
}

/// A handler word as one of the three dispositions td-sh knows, or `None` for
/// any other address — which after `execve` can only be one Rust's runtime
/// installed, since exec resets every caught signal to default.
fn decode(action: &[usize; SIGACTION_WORDS]) -> Option<Disposition> {
    // Destructured rather than indexed: the pattern is total for a fixed-size
    // array, and it names the same word `action` writes.
    let [handler, ..] = action;
    match *handler {
        SIG_DFL => Some(Disposition::Default),
        SIG_IGN => Some(Disposition::Ignore),
        other => (other == recorder()).then_some(Disposition::Record),
    }
}

/// `signo`'s current disposition, or `None` if a handler is installed.
pub fn signal_get(signo: u8) -> Result<Option<Disposition>, String> {
    if !changeable(signo) {
        return Err(format!(
            "rt_sigaction: signal {signo} is not td-sh's to set"
        ));
    }
    Ok(decode(&query(signo)?))
}

/// The whole action each disposition asks for, and the ONE place any is written,
/// which is what makes "these three and no others" a property of the module
/// rather than of each call site. The handler is visibly FIRST.
///
/// Where no code runs, EVERY OTHER WORD IS ZERO: no flags, no restorer, and an
/// empty `sa_mask`, the set blocked while a handler runs. `record` leaves the
/// mask empty too, since it may be interrupted anywhere, itself included.
fn action(want: Disposition) -> [usize; SIGACTION_WORDS] {
    match want {
        Disposition::Default => [SIG_DFL, 0, 0, 0],
        Disposition::Ignore => [SIG_IGN, 0, 0, 0],
        Disposition::Record => {
            let restorer = restore as extern "C" fn() as usize;
            [recorder(), SA_RESTORER | SA_RESTART, restorer, 0]
        }
    }
}

/// Install `want` for `signo`, and REFUSE unless the kernel agrees it took.
/// Returns the disposition it replaced, which is what a subshell has to put back
/// when it ends.
///
/// The readback is a query, not a second write: `act` is NULL, so it changes
/// nothing and its answer is what the first call actually left in place.
///
/// ATOMIC in the sense the caller needs: a refusal leaves the disposition where
/// it was found, so a caller that gives up is never giving up on a change it
/// made. Without that the one path most needing an undo — the kernel taking
/// something nobody asked for — would be the one path that recorded none.
pub fn signal_set(signo: u8, want: Disposition) -> Result<Option<Disposition>, String> {
    if !changeable(signo) || (want == Disposition::Record && !may_catch(signo)) {
        return Err(format!(
            "rt_sigaction: signal {signo} is not td-sh's to set"
        ));
    }
    let prev = decode(&install(signo, want)?);
    let took = decode(&query(signo)?);
    if took != Some(want) {
        // Best effort, and honestly so: the readback has already established
        // this kernel is not doing what it is told, so nothing here can promise
        // the way back. Leaving the surprise standing would be worse.
        if let Some(prev) = prev {
            let _ = install(signo, prev);
        }
        return Err(format!(
            "trap: kernel kept {took:?} for signal {signo}, not {want:?}"
        ));
    }
    Ok(prev)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// The mask is PROCESS-global and cargo runs these on parallel threads, so
    /// without this they would read each other's writes. Not a property of the
    /// code under test -- a property of what is being tested.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The PID of a child is signalled, and its group given the terminal, until its
    /// end has been collected. From then on the number is anybody's.
    #[test]
    fn a_collected_child_is_out_of_reach() {
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
        const ESRCH: Option<i32> = Some(3);
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 7"]).process_group(0);
        let mut child = OwnChild::spawn(&mut command).unwrap();
        // It keeps its PID when it has ended, which nobody has seen yet.
        child.resume_group().unwrap();
        child.suspend().unwrap();
        child.resume_group().unwrap();
        let ended = loop {
            child.await_change().unwrap();
            let Some(status) = child.wait(Wait::PollJob).unwrap() else {
                continue;
            };
            if status.stopped_signal().is_none() && !status.continued() {
                break status;
            }
        };
        assert_eq!(ended.code(), Some(7));
        for refused in [
            child.resume_group(),
            child.end_group(),
            child.stop_group_for_input(),
            child.suspend(),
            child.suspend_group(),
            child.kill(),
            child.bring_forward(),
        ] {
            assert_eq!(refused.unwrap_err().raw_os_error(), ESRCH);
        }
        for how in [Wait::Exit, Wait::PollJob] {
            assert_eq!(child.wait(how).unwrap(), Some(ended));
        }
    }

    /// `poll_readable` ISSUES the syscall and gets the kernel's answer.
    ///
    /// Every other assertion about this surface is over source TEXT, and a
    /// wrapper that returned a plausible `bool` without issuing anything would
    /// satisfy all of them. So: a pipe with nothing in it is NOT ready, the same
    /// pipe is ready once a byte is in it, and it stays ready at EOF after the
    /// writer is dropped — which is the distinction `read -t` turns on and the
    /// one a "bytes remain" answer would get wrong.
    #[test]
    fn poll_answers_about_a_real_descriptor() {
        use std::io::{Read as _, Write as _};
        use std::os::fd::AsRawFd as _;

        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let fd = reader.as_raw_fd();
        // Nothing written yet: a read would wait. A zero timeout is the whole
        // question, so this also pins that the wrapper does not block on it.
        assert_eq!(poll_readable(fd, 0), Ok(false));
        writer.write_all(b"x").unwrap();
        assert_eq!(poll_readable(fd, 0), Ok(true));
        // ... and with a NONZERO timeout on an already-ready descriptor, which
        // no other assertion here reaches: a wrapper that answered `false` for
        // every positive timeout would satisfy all of them, and that is the
        // shape `read -t 5` spends its whole deadline in.
        let start = std::time::Instant::now();
        assert_eq!(poll_readable(fd, 5_000), Ok(true));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "poll waited {:?} for a descriptor that was already ready",
            start.elapsed()
        );
        // The byte would answer for the end of the pipe.
        reader.read_exact(&mut [0]).unwrap();
        assert_eq!(poll_readable(fd, 0), Ok(false));
        // EOF is READY, not "no data": the writer is gone, so a read returns 0
        // at once. This is the arm that makes `read -t` terminate at all. A
        // program another test starts holds a copy of the writer until its exec,
        // so the end may take a moment: hence a timeout here and for the reader.
        drop(writer);
        assert_eq!(poll_readable(fd, 5_000), Ok(true));

        // A timeout is honoured rather than ignored: an empty pipe whose writer
        // is still alive must take at least the time asked for.
        let (empty, _keep) = std::io::pipe().unwrap();
        let start = std::time::Instant::now();
        assert_eq!(poll_readable(empty.as_raw_fd(), 60), Ok(false));
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(50),
            "poll returned early: {:?}",
            start.elapsed()
        );

        // A full pipe is not writable, and one whose reader is gone is: the
        // write fails at once.
        let (reader, mut writer) = std::io::pipe().unwrap();
        let sink = writer.as_raw_fd();
        assert_eq!(poll_writable(sink, 0), Ok(true));
        while poll_writable(sink, 0) == Ok(true) {
            writer.write_all(&[0; 4096]).unwrap();
        }
        assert_eq!(poll_writable(sink, 1), Ok(false));
        drop(reader);
        assert_eq!(poll_writable(sink, 5_000), Ok(true));

        // The two arguments the wrapper refuses rather than passes on. Both
        // would be ANSWERED by poll — a negative descriptor is ignored and
        // reported not-ready, a negative timeout waits forever — so neither
        // failure would look like one at the call site.
        assert!(poll_readable(-1, 0).is_err());
        assert!(poll_readable(fd, -1).is_err());
    }

    /// `struct pollfd`'s field order, which no observation of the syscall can
    /// check: the event asked for counts as ready, so a wrapper reading the
    /// request back as the answer says "ready" whenever poll returns at all and
    /// agrees with every other test in this file.
    #[test]
    fn the_pollfd_words_put_each_field_where_the_kernel_reads_it() {
        // fd in the first word; events in the LOW half of the second.
        assert_eq!(pollfd(7, POLLIN), [7, 0x0001]);
        assert_eq!(pollfd(0, 0), [0, 0]);
        // revents comes out of the HIGH half, and nothing of `events` leaks in.
        assert_eq!(revents(&[0, 0x0010_0001]), 0x0010);
        assert_eq!(revents(&[0xffff_ffff, 0x0000_ffff]), 0);
        // The two events and the three bits that count as ready for either,
        // each restated by value here so a wrong one is caught independently of
        // the declaration.
        assert_eq!((POLLIN, POLLOUT), (0x001, 0x004));
        assert_eq!((POLLERR, POLLHUP, POLLNVAL), (0x008, 0x010, 0x020));
        assert_eq!(POLL_ANYWAY, 0x008 | 0x010 | 0x020);
        // One descriptor, and the buffer the kernel is told about is the one it
        // may write through.
        assert_eq!(POLLFD_COUNT, 1);
        assert_eq!(POLLFD_COUNT * POLLFD_WORDS * core::mem::size_of::<u32>(), 8);
    }

    /// Two threads setting a umask at once do not read back each other's.
    ///
    /// `umask_set` installs and then asks what took, because there is no reading
    /// syscall — two calls, and with pipeline stages running at once two of those
    /// pairs interleave. Each thread then reads the OTHER's mask and reports
    /// `kernel kept …` about a kernel that did exactly what it was told.
    ///
    /// In-process rather than over the built binary: the same race measured
    /// through `td-sh -c 'umask 077 | umask 022'` fires about 4 times in 1000, so
    /// a process-level test needs thousands of spawns to be reliable and still
    /// caught its own mutant only about half the time. Here the window is all
    /// there is between the two calls, and the mutant reds in well under a
    /// second.
    #[test]
    fn concurrent_setters_do_not_read_back_each_other_s_mask() {
        let _serial = serial();
        let restore = umask_get();
        let failures = std::sync::Mutex::new(Vec::<String>::new());
        std::thread::scope(|scope| {
            for mask in [0o077u32, 0o022] {
                let failures = &failures;
                scope.spawn(move || {
                    for _ in 0..4000 {
                        if let Err(e) = umask_set(mask) {
                            if let Ok(mut f) = failures.lock() {
                                f.push(e);
                            }
                            return;
                        }
                    }
                });
            }
        });
        let seen = failures.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let _ = umask_set(restore);
        assert!(
            seen.is_empty(),
            "a setter read back the mask another thread had installed: {seen:?}"
        );
    }

    /// The value of a `/proc/self/status` field, when that file is readable.
    fn proc_status_field(key: &str) -> Option<String> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .filter(|l| l.starts_with(key))
            .map(|l| l.trim_start_matches(key).trim().to_string())
            .next()
    }

    /// The umask syscall is really ISSUED and the kernel really answers.
    ///
    /// Every other assertion about this module is about source TEXT; a wrapper
    /// that returned a plausible number without issuing anything would satisfy
    /// all of them. `/proc/self/status` is a SECOND, independent view of the same
    /// kernel state, so agreement between it and `umask_get()` cannot come from
    /// this module talking to itself.
    #[test]
    fn the_umask_syscall_is_issued_and_proc_agrees() {
        let _serial = serial();
        let restore = umask_get();
        // NO value here masks 0o400. The mask is process-global and cargo runs
        // these beside tests that create a file and read it back; a mask that
        // took away owner-read would fail THOSE, in a way that would read as
        // their flakiness rather than as this test's reach.
        for want in [0o022u32, 0o077, 0o000, 0o377, 0o027] {
            umask_set(want).unwrap();
            assert_eq!(
                umask_get(),
                want,
                "umask_get disagrees with what was installed"
            );
            if let Some(text) = proc_status_field("Umask:") {
                let seen = u32::from_str_radix(&text, 8).unwrap();
                assert_eq!(seen, want, "/proc/self/status says {text}, not {want:04o}");
            }
        }
        umask_set(restore).unwrap();
    }

    /// `umask_get` must LEAVE the mask alone — it is a read, spelled as two writes.
    #[test]
    fn reading_the_mask_does_not_change_it() {
        let _serial = serial();
        let restore = umask_get();
        umask_set(0o027).unwrap();
        assert_eq!(umask_get(), 0o027);
        assert_eq!(umask_get(), 0o027, "a second read saw a different mask");
        umask_set(restore).unwrap();
    }

    /// Bits the kernel would drop are clamped here instead, so `umask_set` never
    /// asks for something it cannot get. Linux keeps only the nine rwx bits,
    /// which is why 0o7777 and 0o10000 both come back as 0o777.
    #[test]
    fn the_mask_is_clamped_to_the_permission_bits() {
        let _serial = serial();
        let restore = umask_get();
        umask_set(0o7377).unwrap();
        assert_eq!(
            umask_get(),
            0o377,
            "setuid/setgid/sticky are not part of a umask"
        );
        umask_set(0o10000 | 0o022).unwrap();
        assert_eq!(umask_get(), 0o022);
        umask_set(restore).unwrap();
    }

    /// `/proc/self/status`'s `SigIgn:` is a 64-bit mask, one bit per signal,
    /// numbered from 1. This is the SECOND, independent view that keeps the
    /// assertions below from being this module talking to itself -- and it is
    /// the only one available, since observing an ignore by DELIVERING the
    /// signal would need `kill(2)`, which is not this surface.
    fn proc_ignored(signo: u8) -> Option<bool> {
        let text = proc_status_field("SigIgn:")?;
        let bits = u64::from_str_radix(&text, 16).ok()?;
        Some(bits & (1u64 << signo.checked_sub(1)?) != 0)
    }

    /// A disposition is really ISSUED, and `/proc` sees it move both ways.
    ///
    /// 64 is `SIG_MAX`, so the top of the range is exercised.
    #[test]
    fn a_disposition_is_issued_and_proc_agrees() {
        if !crate::process::alone(a_disposition_is_issued_and_proc_agrees) {
            return;
        }
        for signo in [63u8, 64] {
            assert_eq!(signal_get(signo).unwrap(), Some(Disposition::Default));
            if let Some(seen) = proc_ignored(signo) {
                assert!(!seen, "signal {signo} is ignored before anything asked");
            }

            let prev = signal_set(signo, Disposition::Ignore).unwrap();
            assert_eq!(
                prev,
                Some(Disposition::Default),
                "the replaced action came back"
            );
            assert_eq!(signal_get(signo).unwrap(), Some(Disposition::Ignore));
            if let Some(seen) = proc_ignored(signo) {
                assert!(seen, "/proc/self/status does not list {signo} as ignored");
            }

            let prev = signal_set(signo, Disposition::Default).unwrap();
            assert_eq!(prev, Some(Disposition::Ignore), "the ignore came back");
            assert_eq!(signal_get(signo).unwrap(), Some(Disposition::Default));
            if let Some(seen) = proc_ignored(signo) {
                assert!(!seen, "signal {signo} is still ignored after a restore");
            }
        }
    }

    /// `record` runs, returns through `restore` and leaves the thread as it was,
    /// and counts each signal by itself. It also answers for `execve`: the recorder is not inherited, so a program under
    /// it dies of the signal.
    #[test]
    fn a_recorded_signal_is_counted_and_survived() {
        use std::os::unix::process::ExitStatusExt as _;
        if !crate::process::alone(a_recorded_signal_is_counted_and_survived) {
            return;
        }
        let kill = |signal: &str, pid: u32| {
            let sent = std::process::Command::new("/bin/sh")
                .args(["-c", "kill -\"$1\" \"$2\"", "sh", signal])
                .arg(pid.to_string())
                .status()
                .unwrap();
            assert!(sent.success(), "kill -{signal}");
        };
        for signo in [2, 3, 20] {
            assert_eq!(
                signal_set(signo, Disposition::Record).unwrap(),
                Some(Disposition::Default)
            );
            assert_eq!(signal_get(signo).unwrap(), Some(Disposition::Record));
        }
        let before = (interrupts(), suspends());
        let quits = recorded(3);
        kill("QUIT", std::process::id());
        while recorded(3) == quits {
            std::thread::yield_now();
        }
        kill("INT", std::process::id());
        while interrupts() == before.0 {
            std::thread::yield_now();
        }
        assert_eq!(
            (interrupts(), suspends()),
            (before.0.wrapping_add(1), before.1)
        );
        kill("TSTP", std::process::id());
        while suspends() == before.1 {
            std::thread::yield_now();
        }
        let once = (before.0.wrapping_add(1), before.1.wrapping_add(1));
        assert_eq!((interrupts(), suspends()), once);
        let mut reader = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        kill("INT", reader.id());
        assert_eq!(reader.wait().unwrap().signal(), Some(2));
    }

    /// The handler is word ZERO. A layout slip that wrote it as `sa_flags` would
    /// leave the disposition untouched -- which is what `signal_set`'s readback
    /// is there to catch, and what makes the field order a tested function
    /// rather than a comment.
    #[test]
    fn the_handler_is_the_first_word_of_the_struct() {
        // The 32-byte size is pinned by a `const` assertion above rather than
        // here, so it holds in the SHIPPED build, which runs no test.
        assert_eq!(decode(&[SIG_IGN, 0, 0, 0]), Some(Disposition::Ignore));
        assert_eq!(decode(&[SIG_DFL, 0, 0, 0]), Some(Disposition::Default));
        for want in [
            Disposition::Default,
            Disposition::Ignore,
            Disposition::Record,
        ] {
            assert_eq!(decode(&action(want)), Some(want));
        }
        // Any other ADDRESS decodes to none, which is what lets a caller act on
        // "not td-sh's to change" rather than guess at it.
        assert_eq!(decode(&[0x7fff_0000_1000, 0, 0, 0]), None);
        // ... and the same word anywhere else is not the handler.
        assert_eq!(
            decode(&[SIG_DFL, SIG_IGN, SIG_IGN, SIG_IGN]),
            Some(Disposition::Default)
        );
    }

    /// The kernel-only signals are refused HERE, so no call is made that the
    /// kernel was always going to answer `EINVAL` to.
    #[test]
    fn kill_and_stop_are_refused_before_the_syscall() {
        for signo in [9u8, 19] {
            assert!(!changeable(signo), "signal {signo} must not be changeable");
            assert!(signal_set(signo, Disposition::Ignore).is_err());
            assert!(signal_get(signo).is_err());
        }
        // 0 is POSIX's EXIT condition, not a signal, and 65 is past `_NSIG`.
        assert!(!changeable(0));
        assert!(!changeable(SIG_MAX + 1));
        assert!(changeable(1) && changeable(SIG_MAX));
    }

    /// Rust's own runtime ignores SIGPIPE before `main`, so this process starts
    /// with a disposition td-sh did not install -- the case the caller's
    /// first-touch rule turns into "not mine to change". Asserted here because
    /// it is a fact about the RUNTIME: a std that stopped doing it would quietly
    /// turn `trap - PIPE` into a shell that dies on `yes | head`.
    #[test]
    fn the_runtime_ignores_sigpipe_before_main() {
        if !crate::process::alone(the_runtime_ignores_sigpipe_before_main) {
            return;
        }
        assert_eq!(signal_get(13).unwrap(), Some(Disposition::Ignore));
    }
}
