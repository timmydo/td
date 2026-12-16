use crate::filter::Instruction;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

const READ: usize = 0;
const WRITE: usize = 1;
const PRCTL: usize = 157;
const PR_GET_DUMPABLE: usize = 3;
const PR_SET_DUMPABLE: usize = 4;
const PR_SET_NO_NEW_PRIVS: usize = 38;
const PR_GET_NO_NEW_PRIVS: usize = 39;
const PRLIMIT64: usize = 302;
const RLIMIT_AS: usize = 9;
const LIMIT: u64 = 512 << 20;
const SECCOMP: usize = 317;
const SET_MODE_FILTER: usize = 1;
const PIDFD_SEND_SIGNAL: usize = 424;
const SIGKILL: usize = 9;
const PIDFD_OPEN: usize = 434;
const CLOSE_RANGE: usize = 436;
const CLOEXEC: usize = 4;

#[allow(unsafe_code)]
fn syscall(number: usize, a: usize, b: usize, c: usize, d: usize) -> io::Result<usize> {
    let result: isize;
    // SAFETY: All callers here pin the operation and arguments. Kernel
    // borrows end on return. No instruction can run on another architecture.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => result,
            in("rdi") a, in("rsi") b, in("rdx") c, in("r10") d, in("r8") 0usize,
            lateout("rcx") _, lateout("r11") _,
            options(nostack)
        );
    }
    if result < 0 {
        Err(io::Error::from_raw_os_error(result.wrapping_neg() as i32))
    } else {
        Ok(result as usize)
    }
}

pub(crate) fn receive(buf: &mut [u8]) -> io::Result<usize> {
    syscall(READ, 0, buf.as_mut_ptr() as usize, buf.len(), 0)
}

pub(crate) fn send(buf: &[u8]) -> io::Result<usize> {
    syscall(WRITE, 1, buf.as_ptr() as usize, buf.len(), 0)
}

pub(crate) fn protect() -> io::Result<()> {
    syscall(PRCTL, PR_SET_DUMPABLE, 0, 0, 0)?;
    if syscall(PRCTL, PR_GET_DUMPABLE, 0, 0, 0)? != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn address_space() -> io::Result<[u64; 2]> {
    let mut limit = [0u64; 2];
    syscall(PRLIMIT64, 0, RLIMIT_AS, 0, limit.as_mut_ptr() as usize)?;
    Ok(limit)
}

fn restrict() -> io::Result<()> {
    syscall(CLOSE_RANGE, 3, u32::MAX as usize, CLOEXEC, 0)?;
    let [soft, _] = address_space()?;
    let bound = [soft.min(LIMIT); 2];
    syscall(PRLIMIT64, 0, RLIMIT_AS, bound.as_ptr() as usize, 0)?;
    syscall(PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0)?;
    Ok(())
}

#[allow(unsafe_code)]
pub(crate) fn prepare(command: &mut Command) {
    // SAFETY: restrict makes only raw system calls. The exec error pipe
    // remains usable on failure. Errors are immediate errno values.
    unsafe {
        command.pre_exec(restrict);
    }
}

pub(crate) fn verify() -> io::Result<()> {
    let [soft, hard] = address_space()?;
    if soft != hard || hard > LIMIT || syscall(PRCTL, PR_GET_NO_NEW_PRIVS, 0, 0, 0)? != 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[repr(C)]
struct Program {
    len: u16,
    instructions: *const Instruction,
}

pub(crate) fn install(instructions: &[Instruction]) -> io::Result<()> {
    let program = Program {
        len: instructions
            .len()
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidInput)?,
        instructions: instructions.as_ptr(),
    };
    syscall(
        SECCOMP,
        SET_MODE_FILTER,
        0,
        (&program as *const Program) as usize,
        0,
    )?;
    Ok(())
}

pub(crate) struct Ticket(OwnedFd);
pub(crate) struct ProcessFd(OwnedFd);

#[allow(unsafe_code)]
pub(crate) fn ticket(child: &Child) -> io::Result<Ticket> {
    let fd = syscall(PIDFD_OPEN, child.id() as usize, 0, 0, 0)?;
    let fd = i32::try_from(fd).map_err(|_| io::ErrorKind::InvalidData)?;
    // SAFETY: pidfd_open returned a fresh nonnegative int owned only here.
    Ok(Ticket(unsafe { OwnedFd::from_raw_fd(fd) }))
}

impl Ticket {
    pub(crate) fn confirm(self) -> ProcessFd {
        ProcessFd(self.0)
    }
}

impl ProcessFd {
    pub(crate) fn terminate(&self) -> io::Result<()> {
        match syscall(
            PIDFD_SEND_SIGNAL,
            self.0.as_raw_fd() as usize,
            SIGKILL,
            0,
            0,
        ) {
            Ok(_) => Ok(()),
            Err(error) if error.raw_os_error() == Some(3) => Ok(()), // ESRCH
            Err(error) => Err(error),
        }
    }
}
