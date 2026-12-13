//! The helper's raw Linux boundary (unsafe/td-dmabuf-copy.md): one syscall
//! instruction, the adoption of the descriptors a request carries, the
//! read-only mapping of a client dmabuf and the reads through it.
//!
//! A client still owns and may write the memory a dmabuf mapping shows, so
//! nothing here lends a slice over it: `Mapping::read` copies through raw
//! pointers into the caller's buffer. A fault on that memory (`SIGBUS`)
//! ends this process, which is why the copy runs here and not in the
//! compositor.
#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

#[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
compile_error!("td-dmabuf-copy is x86_64-linux only (raw syscall ABI)");

const SYS_WRITE: usize = 1;
const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_IOCTL: usize = 16;
const SYS_RECVMSG: usize = 47;
const SYS_PRCTL: usize = 157;
const SYS_SECCOMP: usize = 317;

const PROT_READ: usize = 1;
const MAP_SHARED: usize = 1;
const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;
const MSG_CTRUNC: i32 = 8;
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const PR_SET_NO_NEW_PRIVS: usize = 38;
const SECCOMP_SET_MODE_FILTER: usize = 1;
const EINTR: isize = 4;

/// `DMA_BUF_IOCTL_SYNC`, `_IOW('b', 0, struct dma_buf_sync)`: an 8-byte
/// operand. The filter admits this request alone.
const DMA_BUF_IOCTL_SYNC: usize = 0x4008_6200;
/// `DMA_BUF_SYNC_READ | DMA_BUF_SYNC_START` and `| DMA_BUF_SYNC_END`.
pub(crate) const SYNC_START_READ: u64 = 1;
pub(crate) const SYNC_END_READ: u64 = 1 | 4;

/// Descriptors one request carries: the dmabuf and the destination.
pub(crate) const REQUEST_FDS: usize = 2;

/// The x86-64 syscall instruction, six argument registers (`mmap` takes
/// six). The crate's one inline-assembly block; its callers are the typed
/// wrappers below.
#[inline]
fn syscall6(n: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize, a6: usize) -> isize {
    let ret: isize;
    // SAFETY: `syscall` clobbers rcx and r11 and returns in rax. The
    // arguments are integers or pointers whose pointees the caller keeps
    // live and sized for the call; memory is not declared untouched,
    // because recvmsg writes through its pointers.
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") n as isize => ret,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            out("rcx") _,
            out("r11") _,
            options(nostack),
        );
    }
    ret
}

/// A refusal that allocates nothing: the helper's errors end in its exit
/// status or its one-byte reply, never in text.
fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn check(ret: isize) -> io::Result<usize> {
    usize::try_from(ret).map_err(|_| {
        io::Error::from_raw_os_error(
            ret.checked_neg()
                .and_then(|e| i32::try_from(e).ok())
                .unwrap_or(0),
        )
    })
}

/// `struct sock_filter`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub(crate) struct SockFilter {
    pub(crate) code: u16,
    pub(crate) jt: u8,
    pub(crate) jf: u8,
    pub(crate) k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

/// No new privileges, then the filter: from here the process can issue
/// only what `filter::ALLOWED` and the argument checks admit.
pub(crate) fn confine(program: &[SockFilter]) -> io::Result<()> {
    let len = u16::try_from(program.len()).map_err(|_| invalid())?;
    if len == 0 {
        return Err(invalid());
    }
    check(syscall6(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0))?;
    let fprog = SockFprog {
        len,
        filter: program.as_ptr(),
    };
    check(syscall6(
        SYS_SECCOMP,
        SECCOMP_SET_MODE_FILTER,
        0,
        std::ptr::from_ref(&fprog) as usize,
        0,
        0,
        0,
    ))?;
    Ok(())
}

#[repr(C)]
struct IoVec {
    base: *mut u8,
    len: usize,
}

#[repr(C)]
struct MsgHdr {
    name: *mut u8,
    namelen: u32,
    iov: *mut IoVec,
    iovlen: usize,
    control: *mut u8,
    controllen: usize,
    flags: i32,
}

/// Room for one `SCM_RIGHTS` message of a few descriptors.
const CONTROL_BYTES: usize = 64;
/// `struct cmsghdr`: `usize` length, `i32` level and type.
const CMSG_HEADER: usize = 16;

/// Adopt a descriptor the kernel just installed in this process.
fn adopt(fd: i32) -> OwnedFd {
    // SAFETY: `fd` was installed by this recvmsg's SCM_RIGHTS and no other
    // owner exists; it is adopted once.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

/// Fill `record` from the socket and collect the descriptors that came with
/// it, in order. `Ok(None)` is the compositor closing its end before a
/// record began. Descriptors beyond `REQUEST_FDS`, or a short record, close
/// with an error.
pub(crate) fn receive(
    socket: BorrowedFd<'_>,
    record: &mut [u8],
) -> io::Result<Option<[Option<OwnedFd>; REQUEST_FDS]>> {
    let mut fds: [Option<OwnedFd>; REQUEST_FDS] = [None, None];
    let mut taken = 0usize;
    let mut filled = 0usize;
    let mut extra = false;
    while filled < record.len() {
        let rest = record.get_mut(filled..).ok_or_else(invalid)?;
        let mut iov = IoVec {
            base: rest.as_mut_ptr(),
            len: rest.len(),
        };
        let mut control = [0u64; CONTROL_BYTES / 8];
        let mut header = MsgHdr {
            name: std::ptr::null_mut(),
            namelen: 0,
            iov: &mut iov,
            iovlen: 1,
            control: control.as_mut_ptr().cast(),
            controllen: CONTROL_BYTES,
            flags: 0,
        };
        let ret = syscall6(
            SYS_RECVMSG,
            usize::try_from(socket.as_raw_fd()).map_err(|_| invalid())?,
            std::ptr::from_mut(&mut header) as usize,
            MSG_CMSG_CLOEXEC,
            0,
            0,
            0,
        );
        if ret == -EINTR {
            continue;
        }
        let read = check(ret)?;
        // Every descriptor the kernel installed is adopted before anything
        // is refused, so none leaks.
        let bytes: [u8; CONTROL_BYTES] = {
            let mut out = [0u8; CONTROL_BYTES];
            for (chunk, word) in out.as_chunks_mut::<8>().0.iter_mut().zip(control) {
                *chunk = word.to_ne_bytes();
            }
            out
        };
        let used = header.controllen.min(CONTROL_BYTES);
        let mut at = 0usize;
        while at + CMSG_HEADER <= used {
            let field = |offset: usize, width: usize| -> Option<u64> {
                let slice = bytes.get(at + offset..at + offset + width)?;
                Some(match width {
                    8 => u64::from_ne_bytes(<[u8; 8]>::try_from(slice).ok()?),
                    _ => u64::from(u32::from_ne_bytes(<[u8; 4]>::try_from(slice).ok()?)),
                })
            };
            let (Some(len), Some(level), Some(kind)) = (field(0, 8), field(8, 4), field(12, 4))
            else {
                break;
            };
            let Ok(len) = usize::try_from(len) else {
                break;
            };
            if len < CMSG_HEADER || at.checked_add(len).is_none_or(|end| end > used) {
                break;
            }
            if level == SOL_SOCKET as u64 && kind == SCM_RIGHTS as u64 {
                for offset in (CMSG_HEADER..len).step_by(4) {
                    let Some(raw) = field(offset, 4) else {
                        break;
                    };
                    let fd = adopt(raw as u32 as i32);
                    match fds.get_mut(taken) {
                        Some(slot) => *slot = Some(fd),
                        None => extra = true,
                    }
                    taken += 1;
                }
            }
            at += (len + 7) & !7;
        }
        // A truncated control message lost descriptors the kernel did not
        // install: more than a request carries.
        if header.flags & MSG_CTRUNC != 0 {
            extra = true;
        }
        if read == 0 {
            if filled == 0 && taken == 0 {
                return Ok(None);
            }
            return Err(invalid());
        }
        filled += read;
    }
    if extra {
        return Err(invalid());
    }
    Ok(Some(fds))
}

/// The one-byte reply.
pub(crate) fn reply(socket: BorrowedFd<'_>, byte: u8) -> io::Result<()> {
    loop {
        let ret = syscall6(
            SYS_WRITE,
            usize::try_from(socket.as_raw_fd()).map_err(|_| invalid())?,
            std::ptr::from_ref(&byte) as usize,
            1,
            0,
            0,
            0,
        );
        if ret == -EINTR {
            continue;
        }
        return match check(ret)? {
            1 => Ok(()),
            _ => Err(invalid()),
        };
    }
}

/// `DMA_BUF_IOCTL_SYNC` with `flags`, bracketing CPU access to the dmabuf.
pub(crate) fn dma_buf_sync(dmabuf: &File, flags: u64) -> io::Result<()> {
    let operand = flags;
    loop {
        let ret = syscall6(
            SYS_IOCTL,
            usize::try_from(dmabuf.as_raw_fd()).map_err(|_| invalid())?,
            DMA_BUF_IOCTL_SYNC,
            std::ptr::from_ref(&operand) as usize,
            0,
            0,
            0,
        );
        if ret == -EINTR {
            continue;
        }
        return check(ret).map(|_| ());
    }
}

/// A read-only, shared mapping of a whole dmabuf. Its length is the one
/// `mmap` was called with; `Drop` unmaps, and nothing else does.
pub(crate) struct Mapping {
    base: *const u8,
    length: usize,
}

impl Mapping {
    /// `PROT_READ`, `MAP_SHARED`, offset 0: protection and visibility are
    /// constants, so this maps buffers to read and nothing else.
    pub(crate) fn read_only(file: &File, length: usize) -> io::Result<Mapping> {
        if length == 0 {
            return Err(invalid());
        }
        let ret = syscall6(
            SYS_MMAP,
            0,
            length,
            PROT_READ,
            MAP_SHARED,
            usize::try_from(file.as_raw_fd()).map_err(|_| invalid())?,
            0,
        );
        let address = check(ret)?;
        Ok(Mapping {
            base: address as *const u8,
            length,
        })
    }

    /// Copy `out.len()` bytes from `offset` into `out`, or answer `false`
    /// for a span outside the mapping. Through raw pointers, never a slice
    /// over memory the client may still write; with `streaming`, SSE4.1
    /// non-temporal loads, since a linear dmabuf is write-combined.
    pub(crate) fn read(&self, offset: usize, out: &mut [u8], streaming: bool) -> bool {
        let Some(end) = offset.checked_add(out.len()) else {
            return false;
        };
        if end > self.length {
            return false;
        }
        // SAFETY: `offset..end` lies inside the live mapping, which `self`
        // owns until `Drop`.
        let source = unsafe { self.base.add(offset) };
        if streaming {
            // SAFETY: the caller detected SSE4.1; the span is mapped.
            unsafe { stream_copy(source, out) }
        } else {
            for (index, byte) in out.iter_mut().enumerate() {
                // SAFETY: `index < out.len()`, inside the span.
                *byte = unsafe { core::ptr::read_volatile(source.add(index)) };
            }
        }
        true
    }
}

/// Unaligned head and tail by byte, the 16-byte-aligned middle by
/// `movntdqa` into the caller's buffer.
///
/// # Safety
/// `source..source + out.len()` is readable memory and the CPU has
/// SSE4.1.
#[target_feature(enable = "sse4.1")]
unsafe fn stream_copy(source: *const u8, out: &mut [u8]) {
    use core::arch::x86_64::{__m128i, _mm_storeu_si128, _mm_stream_load_si128};
    let length = out.len();
    let mut index = 0usize;
    while index < length && !(source as usize).wrapping_add(index).is_multiple_of(16) {
        if let Some(byte) = out.get_mut(index) {
            // SAFETY: `index < length`.
            *byte = unsafe { core::ptr::read_volatile(source.add(index)) };
        }
        index += 1;
    }
    while index + 16 <= length {
        // SAFETY: the 16 bytes at `index` are inside both spans, the source
        // aligned to 16 as `movntdqa` requires; the store is unaligned.
        unsafe {
            let value = _mm_stream_load_si128(source.add(index).cast::<__m128i>().cast_mut());
            _mm_storeu_si128(out.as_mut_ptr().add(index).cast::<__m128i>(), value);
        }
        index += 16;
    }
    while index < length {
        if let Some(byte) = out.get_mut(index) {
            // SAFETY: `index < length`.
            *byte = unsafe { core::ptr::read_volatile(source.add(index)) };
        }
        index += 1;
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let _ = syscall6(SYS_MUNMAP, self.base as usize, self.length, 0, 0, 0, 0);
    }
}
