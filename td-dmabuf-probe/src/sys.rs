//! The probe's one unsafe surface (`unsafe/td-dmabuf-probe.md`): vgem's
//! dumb-buffer, PRIME and fence requests on the card node opened as root,
//! a writable shared mapping of the probe's own dmabuf to fill it, a memfd
//! to offer where a dmabuf belongs, a descriptor sent with a Wayland
//! request, and the drop from root to the human's identity. Each call goes
//! through glibc, which the static binary links.
#![allow(unsafe_code)]

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("the dmabuf probe requires x86-64 Linux");

use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> i32;
    fn memfd_create(name: *const u8, flags: u32) -> i32;
    fn sendmsg(fd: i32, message: *const MsgHdr, flags: i32) -> isize;
    fn setgroups(size: usize, list: *const u32) -> i32;
    fn setresgid(real: u32, effective: u32, saved: u32) -> i32;
    fn setresuid(real: u32, effective: u32, saved: u32) -> i32;
}

/// `DRM_IOWR(0xB2, struct drm_mode_create_dumb)`, 32 bytes.
pub const DRM_IOCTL_MODE_CREATE_DUMB: u64 = 0xc020_64b2;
/// `DRM_IOWR(0x2d, struct drm_prime_handle)`, 12 bytes.
pub const DRM_IOCTL_PRIME_HANDLE_TO_FD: u64 = 0xc00c_642d;
/// `DRM_IOWR(DRM_COMMAND_BASE + 1, struct drm_vgem_fence_attach)`, 16 bytes.
pub const DRM_IOCTL_VGEM_FENCE_ATTACH: u64 = 0xc010_6441;
/// `DRM_IOW(DRM_COMMAND_BASE + 2, struct drm_vgem_fence_signal)`, 8 bytes.
pub const DRM_IOCTL_VGEM_FENCE_SIGNAL: u64 = 0x4008_6442;
/// `VGEM_FENCE_WRITE`: the fence a reader of the buffer waits for.
const VGEM_FENCE_WRITE: u32 = 1;
/// `DRM_CLOEXEC | DRM_RDWR`: the export is writable, so the probe can map
/// it to fill it, and closed across exec.
const PRIME_FLAGS: u32 = 0o2_000_000 | 2;
const PROT_READ_WRITE: i32 = 1 | 2;
const MAP_SHARED: i32 = 1;
const MFD_CLOEXEC: u32 = 1;
const SOL_SOCKET: i32 = 1;
const SCM_RIGHTS: i32 = 1;
const MSG_NOSIGNAL: i32 = 0x4000;

#[repr(C)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
struct FenceAttach {
    handle: u32,
    flags: u32,
    out_fence: u32,
    pad: u32,
}

#[repr(C)]
struct FenceSignal {
    fence: u32,
    flags: u32,
}

#[repr(C)]
struct IoVec {
    base: *const c_void,
    len: usize,
}

#[repr(C)]
struct MsgHdr {
    name: *mut c_void,
    name_len: u32,
    iov: *const IoVec,
    iov_len: usize,
    control: *const c_void,
    control_len: usize,
    flags: i32,
}

/// One `SCM_RIGHTS` control message carrying one descriptor:
/// `CMSG_SPACE(sizeof(int))` bytes, eight-byte aligned.
#[repr(C, align(8))]
struct Rights {
    len: usize,
    level: i32,
    kind: i32,
    fd: i32,
    pad: i32,
}

const _: () = {
    assert!(size_of::<CreateDumb>() == 32);
    assert!(size_of::<PrimeHandle>() == 12);
    assert!(size_of::<FenceAttach>() == 16);
    assert!(size_of::<FenceSignal>() == 8);
    assert!(size_of::<MsgHdr>() == 56);
    assert!(size_of::<Rights>() == 24);
};

fn checked(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A dumb buffer on vgem: its handle, row pitch and size in bytes.
pub struct Dumb {
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

/// `DRM_IOCTL_MODE_CREATE_DUMB` at 32 bits a pixel on vgem's card node.
pub fn create_dumb(card: &File, width: u32, height: u32) -> io::Result<Dumb> {
    let mut request = CreateDumb {
        height,
        width,
        bpp: 32,
        flags: 0,
        handle: 0,
        pitch: 0,
        size: 0,
    };
    // SAFETY: the fixed request takes one live drm_mode_create_dumb, which
    // the kernel fills; the card and the struct outlive the call.
    checked(unsafe {
        ioctl(
            card.as_raw_fd(),
            DRM_IOCTL_MODE_CREATE_DUMB,
            &raw mut request,
        )
    })?;
    Ok(Dumb {
        handle: request.handle,
        pitch: request.pitch,
        size: request.size,
    })
}

/// `DRM_IOCTL_PRIME_HANDLE_TO_FD`: the buffer as a dmabuf the probe owns.
pub fn export(card: &File, handle: u32) -> io::Result<OwnedFd> {
    let mut request = PrimeHandle {
        handle,
        flags: PRIME_FLAGS,
        fd: -1,
    };
    // SAFETY: the fixed request takes one live drm_prime_handle, whose fd
    // the kernel fills with a new descriptor this call alone owns.
    checked(unsafe {
        ioctl(
            card.as_raw_fd(),
            DRM_IOCTL_PRIME_HANDLE_TO_FD,
            &raw mut request,
        )
    })?;
    if request.fd < 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    // SAFETY: a successful export returned a new descriptor nothing else
    // owns.
    Ok(unsafe { OwnedFd::from_raw_fd(request.fd) })
}

/// `DRM_IOCTL_VGEM_FENCE_ATTACH` with `VGEM_FENCE_WRITE`: a fence the
/// buffer's readers wait on until `signal` or vgem's own timeout. Returns
/// the fence's id.
pub fn attach_fence(card: &File, handle: u32) -> io::Result<u32> {
    let mut request = FenceAttach {
        handle,
        flags: VGEM_FENCE_WRITE,
        out_fence: 0,
        pad: 0,
    };
    // SAFETY: the fixed request takes one live drm_vgem_fence_attach, which
    // the kernel fills; both outlive the call.
    checked(unsafe {
        ioctl(
            card.as_raw_fd(),
            DRM_IOCTL_VGEM_FENCE_ATTACH,
            &raw mut request,
        )
    })?;
    Ok(request.out_fence)
}

/// `DRM_IOCTL_VGEM_FENCE_SIGNAL`. A fence vgem already expired answers
/// `ETIMEDOUT`, which the caller decides about.
pub fn signal_fence(card: &File, fence: u32) -> io::Result<()> {
    let request = FenceSignal { fence, flags: 0 };
    // SAFETY: the fixed request reads one live drm_vgem_fence_signal.
    checked(unsafe {
        ioctl(
            card.as_raw_fd(),
            DRM_IOCTL_VGEM_FENCE_SIGNAL,
            &raw const request,
        )
    })
}

/// Fill the probe's own dmabuf with one 32-bit pixel: map it shared and
/// writable, store each word through the mapping, unmap it. Nothing but
/// the compositor's copy helper reads the buffer, and it only reads.
/// `size` must be the exporter's size of the buffer, which the dmabuf
/// itself reports through `lseek`; any other is refused before mapping.
pub fn fill(dmabuf: &OwnedFd, size: u64, pixel: u32) -> io::Result<()> {
    let length = usize::try_from(size).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let measured = File::from(dmabuf.try_clone()?).seek(SeekFrom::End(0))?;
    if length == 0 || length % 4 != 0 || measured != size {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: a new shared mapping of `length` bytes, the dmabuf's own size
    // as it measured above, of a descriptor the caller owns, so every word
    // written below lies inside the object; nothing else in this process
    // refers to the address.
    let base = unsafe {
        mmap(
            std::ptr::null_mut(),
            length,
            PROT_READ_WRITE,
            MAP_SHARED,
            dmabuf.as_raw_fd(),
            0,
        )
    };
    if base as isize == -1 {
        return Err(io::Error::last_os_error());
    }
    let words = base.cast::<u32>();
    for index in 0..length / 4 {
        // SAFETY: `index` is below the mapping's word count, the mapping is
        // page aligned and writable, and no reference to it exists.
        unsafe { words.add(index).write_volatile(pixel) };
    }
    // SAFETY: unmaps exactly the mapping made above, which is not used
    // after this.
    checked(unsafe { munmap(base, length) })
}

/// A memfd of `bytes` bytes, the thing a client could offer where a dmabuf
/// belongs.
pub fn memfd(bytes: u64) -> io::Result<File> {
    // SAFETY: a NUL-terminated name and fixed flags; a successful call
    // returns a new descriptor this call alone owns.
    let fd = unsafe { memfd_create(c"td-dmabuf-probe".as_ptr().cast(), MFD_CLOEXEC) };
    checked(fd)?;
    // SAFETY: as above.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    file.set_len(bytes)?;
    Ok(file)
}

/// Send `bytes` with `fd` attached as `SCM_RIGHTS`, as libwayland sends a
/// request carrying a descriptor. A short send is an error: the request
/// would arrive cut.
pub fn send_with_fd(stream: &UnixStream, bytes: &[u8], fd: i32) -> io::Result<()> {
    let iov = IoVec {
        base: bytes.as_ptr().cast(),
        len: bytes.len(),
    };
    let rights = Rights {
        len: 20,
        level: SOL_SOCKET,
        kind: SCM_RIGHTS,
        fd,
        pad: 0,
    };
    let message = MsgHdr {
        name: std::ptr::null_mut(),
        name_len: 0,
        iov: &raw const iov,
        iov_len: 1,
        control: (&raw const rights).cast(),
        control_len: size_of::<Rights>(),
        flags: 0,
    };
    // SAFETY: the header, its one iovec over `bytes` and the control
    // message all outlive the call, which only reads them.
    let sent = unsafe { sendmsg(stream.as_raw_fd(), &raw const message, MSG_NOSIGNAL) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    if usize::try_from(sent).ok() != Some(bytes.len()) {
        return Err(io::Error::from(io::ErrorKind::WriteZero));
    }
    Ok(())
}

/// Leave root for `uid` and `gid` with no supplementary group, real,
/// effective and saved alike, before any thread starts: glibc applies each
/// change to every thread, and the probe has one. Descriptors opened as
/// root stay open.
pub fn drop_to(uid: u32, gid: u32) -> io::Result<()> {
    // SAFETY: an empty group list; no pointer is read.
    checked(unsafe { setgroups(0, std::ptr::null()) })?;
    // SAFETY: scalar arguments only.
    checked(unsafe { setresgid(gid, gid, gid) })?;
    // SAFETY: scalar arguments only.
    checked(unsafe { setresuid(uid, uid, uid) })
}
