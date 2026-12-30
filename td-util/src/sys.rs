//! The x86-64 Linux operations outside safe std.
//! UNSAFE.md, td-util and the confinement tests own the syscall contract.
//!
//! The termios and winsize buffers are OPAQUE BYTES here. This module never
//! decides what a field means — it hands the kernel a buffer and gives one back —
//! so the layout knowledge lives in exactly one place (`term.rs`), next to the
//! read-back that checks it.

use std::io;
use std::os::fd::{AsRawFd, RawFd};

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
compile_error!("td-util's terminal layer is x86_64-linux only (raw syscall ABI)");

const SYS_FCNTL: usize = 72;
const SYS_FLOCK: usize = 73;
const SYS_IOCTL: usize = 16;
const SYS_FSTATFS: usize = 138;
const SYS_KILL: usize = 62;
const SYS_MKNOD: usize = 133;
const SYS_GETPGRP: usize = 111;
const SYS_SETPGID: usize = 109;
const SYS_RT_SIGPROCMASK: usize = 14;
const SYS_RT_SIGTIMEDWAIT: usize = 128;
const SYS_SYNC: usize = 162;
const SYS_SYNCFS: usize = 306;
const SYS_UMASK: usize = 95;

/// `struct termios` as the x86_64 kernel lays it out: four `u32` flag words, a
/// `c_line` byte, then `NCCS` = 19 control characters.
pub const TERMIOS_LEN: usize = 36;

/// `struct winsize`: four `u16` — rows, columns, and two pixel fields td ignores.
pub const WINSIZE_LEN: usize = 8;

/// The single raw-syscall entry point (x86_64 SysV syscall ABI), copied from
/// `td-init/src/sys.rs`. A separate child hook restores its signal mask. The scoped
/// `#[allow]` covers where `unsafe` may appear, not what may be passed here — this
/// fn is safe to CALL, so its confinement is module privacy plus the typed
/// wrappers below being its only callers.
#[inline]
#[allow(unsafe_code)]
fn syscall3(n: usize, a1: usize, a2: usize, a3: usize) -> isize {
    let ret: isize;
    // SAFETY: the `syscall` instruction clobbers rcx/r11 and returns in rax; the
    // args are plain integers or a pointer-as-usize whose pointee the caller keeps
    // live and correctly sized across the call. `options(nomem)` is deliberately
    // ABSENT and load-bearing by its absence: TCGETS and TIOCGWINSZ have the
    // kernel WRITE through one of those pointers, and promising the compiler this
    // asm touches no memory would let it keep a stale buffer across the call.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            // Both signal calls take the kernel signal-set size. Other calls ignore it.
            in("r10") 8usize,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

/// Turn a raw syscall return into a `Result`, mirroring `td-init`'s `check`.
fn check(ret: isize) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::from_raw_os_error(-ret as i32))
    } else {
        Ok(())
    }
}

/// `ioctl(fd, TCGETS, &mut termios)` — read the current line discipline.
pub fn termios_get(fd: RawFd, out: &mut [u8; TERMIOS_LEN]) -> io::Result<()> {
    const TCGETS: usize = 0x5401;
    check(syscall3(
        SYS_IOCTL,
        fd as usize,
        TCGETS,
        out.as_mut_ptr() as usize,
    ))
}

/// `ioctl(fd, TCSETS, &termios)` — set it, effective immediately.
///
/// `TCSETS` rather than `TCSETSW`/`TCSETSF`: those wait for pending output to
/// drain, or discard pending input, and a pager changing its own read mode has no
/// business doing either to whatever else is writing to the terminal.
pub fn termios_set(fd: RawFd, termios: &[u8; TERMIOS_LEN]) -> io::Result<()> {
    const TCSETS: usize = 0x5402;
    check(syscall3(
        SYS_IOCTL,
        fd as usize,
        TCSETS,
        termios.as_ptr() as usize,
    ))
}

/// `ioctl(fd, TIOCGWINSZ, &mut winsize)` — the terminal's size.
///
/// Read-only by choice: `TIOCSWINSZ` is the setter and is not in this surface,
/// because nothing td ships has a reason to resize an operator's terminal.
pub fn window_size(fd: RawFd, out: &mut [u8; WINSIZE_LEN]) -> io::Result<()> {
    const TIOCGWINSZ: usize = 0x5413;
    check(syscall3(
        SYS_IOCTL,
        fd as usize,
        TIOCGWINSZ,
        out.as_mut_ptr() as usize,
    ))
}

#[derive(Clone, Copy)]
#[repr(usize)]
pub enum LockMode {
    Shared = 1,
    Exclusive = 2,
    Unlock = 8,
}

pub fn lock_descriptor(fd: RawFd, mode: LockMode, nonblocking: bool) -> io::Result<()> {
    let flags = mode as usize | if nonblocking { 4 } else { 0 };
    check(syscall3(SYS_FLOCK, fd as usize, flags, 0))
}

pub fn inherit_lock(file: &std::fs::File) -> io::Result<()> {
    const F_SETFD: usize = 2;
    check(syscall3(SYS_FCNTL, file.as_raw_fd() as usize, F_SETFD, 0))
}

pub fn reflink(dst: &std::fs::File, src: &std::fs::File) -> io::Result<()> {
    const FICLONE: usize = 0x4004_9409;
    check(syscall3(
        SYS_IOCTL,
        dst.as_raw_fd() as usize,
        FICLONE,
        src.as_raw_fd() as usize,
    ))
}

/// Linux x86-64 struct statfs, including four spare words.
pub fn filesystem(file: &std::fs::File) -> io::Result<[u64; 15]> {
    let mut words = [0u64; 15];
    check(syscall3(
        SYS_FSTATFS,
        file.as_raw_fd() as usize,
        words.as_mut_ptr() as usize,
        0,
    ))?;
    Ok(words)
}

pub fn sync_all() -> io::Result<()> {
    check(syscall3(SYS_SYNC, 0, 0, 0))
}

pub fn sync_mount(file: &std::fs::File) -> io::Result<()> {
    check(syscall3(SYS_SYNCFS, file.as_raw_fd() as usize, 0, 0))
}

// Only the single-threaded applet uses this process-wide setting.
// The call is one raw node creation, with no fallible work before restore.
fn with_node_mode(mode: Option<u32>, call: impl FnOnce(u32) -> isize) -> io::Result<()> {
    let Some(mode) = mode else {
        return check(call(0o666));
    };
    let old = syscall3(SYS_UMASK, 0, 0, 0);
    check(old)?;
    let result = call(mode);
    check(syscall3(SYS_UMASK, old as usize & 0o777, 0, 0))?;
    check(result)
}

pub fn make_fifo(path: &std::ffi::CStr, mode: Option<u32>) -> io::Result<()> {
    const S_IFIFO: usize = 0o010000;
    with_node_mode(mode, |mode| {
        syscall3(
            SYS_MKNOD,
            path.as_ptr() as usize,
            S_IFIFO | (mode as usize & 0o777),
            0,
        )
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum DeviceKind {
    Character = 0o020000,
    Block = 0o060000,
}

pub fn make_device(
    path: &std::ffi::CStr,
    mode: Option<u32>,
    kind: DeviceKind,
    device: u32,
) -> io::Result<()> {
    with_node_mode(mode, |mode| {
        syscall3(
            SYS_MKNOD,
            path.as_ptr() as usize,
            kind as usize | (mode as usize & 0o777),
            device as usize,
        )
    })
}

pub fn send_signal(pid: i32, signal: u8) -> io::Result<()> {
    check(syscall3(SYS_KILL, pid as usize, signal as usize, 0))
}

pub fn own_group() -> io::Result<()> {
    check(syscall3(SYS_SETPGID, 0, 0, 0))
}

pub fn current_group() -> io::Result<i32> {
    let group = syscall3(SYS_GETPGRP, 0, 0, 0);
    check(group)?;
    Ok(group as i32)
}

// HUP, INT, QUIT, TERM and CHLD.
const WATCH: u64 = 0x14007;

#[derive(Clone, Copy)]
pub struct ChildMask(u64);

pub fn unblock_cancellation(previous: ChildMask, signal: u8) -> io::Result<()> {
    let bit = match signal {
        1 | 2 | 15 => 1u64 << (signal - 1),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let unblock = bit & !previous.0;
    check(syscall3(
        SYS_RT_SIGPROCMASK,
        1,
        &unblock as *const u64 as usize,
        0,
    ))
}

pub fn block_timeout(extra: u8) -> io::Result<ChildMask> {
    let mut old = 0u64;
    let mut mask = WATCH;
    if matches!(extra, 1..=31 | 34..=64) {
        mask |= 1u64 << (extra - 1);
    }
    check(syscall3(
        SYS_RT_SIGPROCMASK,
        0,
        &mask as *const u64 as usize,
        &mut old as *mut u64 as usize,
    ))?;
    Ok(ChildMask(old))
}

#[allow(unsafe_code)]
pub fn restore_on_exec(cmd: &mut std::process::Command, previous: ChildMask) {
    use std::os::unix::process::CommandExt;
    // SAFETY: before exec the child only restores the captured mask by
    // direct syscall and constructs an errno value on failure.
    unsafe {
        cmd.pre_exec(move || {
            check(syscall3(
                SYS_RT_SIGPROCMASK,
                2,
                &previous.0 as *const u64 as usize,
                0,
            ))
        });
    }
}

pub fn wait_timeout(delay: Option<std::time::Duration>) -> io::Result<Option<u8>> {
    let t = delay.unwrap_or_default();
    let ts = [
        t.as_secs().min(i64::MAX as u64) as i64,
        i64::from(t.subsec_nanos()),
    ];
    let deadline = if delay.is_some() {
        ts.as_ptr() as usize
    } else {
        0
    };
    // Linux x86-64 siginfo_t stores a kill sender's pid at offset 16.
    let mut info = [0u64; 16];
    let sig = syscall3(
        SYS_RT_SIGTIMEDWAIT,
        &WATCH as *const u64 as usize,
        info.as_mut_ptr() as usize,
        deadline,
    );
    match sig {
        -4 | -11 | 17 => Ok(None),
        n if n < 0 => Err(io::Error::from_raw_os_error(-n as i32)),
        _ if info.get(2).copied().unwrap_or_default() as u32 == std::process::id() => Ok(None),
        _ => Ok(Some(sig as u8)),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::os::fd::AsRawFd;

    /// The syscall is really ISSUED, and really fails for a non-terminal.
    ///
    /// Every other assertion about this module is about source TEXT; a wrapper
    /// that returned `Ok(())` without issuing anything would satisfy all of them.
    /// A regular file is not a terminal, so the kernel answers ENOTTY — which
    /// proves the request reached it.
    #[test]
    fn the_ioctl_is_issued_and_the_kernel_answers() {
        let path = std::env::temp_dir().join(format!("td-util-sys-{}", std::process::id()));
        let f = std::fs::File::create(&path).unwrap();
        let mut buf = [0u8; TERMIOS_LEN];
        let err = termios_get(f.as_raw_fd(), &mut buf).unwrap_err();
        assert_eq!(
            err.raw_os_error(),
            Some(25),
            "a regular file must answer ENOTTY (25), not {err}"
        );
        let mut win = [0u8; WINSIZE_LEN];
        assert!(window_size(f.as_raw_fd(), &mut win).is_err());
        let _ = std::fs::remove_file(&path);
    }

    /// A bad descriptor is EBADF, so the fd argument lands in the right register.
    #[test]
    fn the_descriptor_argument_reaches_the_kernel() {
        let mut buf = [0u8; TERMIOS_LEN];
        let err = termios_get(-1, &mut buf).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(9), "expected EBADF, got {err}");
    }
}
