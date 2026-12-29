use std::fs::File;
use std::io;
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;

// The message headers, ancillary parser and retry loops, one file with
// td-secret's raw module (UNSAFE.md, td-compositor, UNSAFE.md, td-portal); this
// module keeps the instruction, the two wrappers that carry its flags, and
// the adoption.
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-secret/src/scm.rs")]
#[cfg_attr(feature = "target-recipe", path = "secret/scm.rs")]
mod scm;
pub use scm::{
    discard_received, recv_with_fds, recv_with_fds_into, send_prefix_with_fd, send_with_fd,
    ReceiveError, MAX_RIGHTS,
};

const SYS_CLOSE: usize = 3;
const SYS_POLL: usize = 7;
const SYS_MMAP: usize = 9;
const SYS_MUNMAP: usize = 11;
const SYS_IOCTL: usize = 16;
const SYS_SENDMSG: usize = 46;
const SYS_RECVMSG: usize = 47;
const SYS_GETSOCKOPT: usize = 55;
const SYS_FCNTL: usize = 72;
const SYS_FSTATFS: usize = 138;
const SYS_CLOCK_GETTIME: usize = 228;
const SYS_MEMFD_CREATE: usize = 319;
const CLOCK_MONOTONIC: i32 = 1;

/// The copy helper's destination (`copier.rs`) and the dmabuf feedback's
/// format table (`dmabuf.rs`): memfds that close on exec and admit seals,
/// each with its own fixed name.
const MFD_CLOEXEC: usize = 0x1;
const MFD_ALLOW_SEALING: usize = 0x2;
/// Never executable, and sealed so: both hold data.
const MFD_NOEXEC_SEAL: usize = 0x8;
const MEMFD_NAME: &[u8] = b"td-dmabuf-copy\0";
const TABLE_MEMFD_NAME: &[u8] = b"td-dmabuf-formats\0";
/// `fcntl(2)`'s `F_ADD_SEALS`, admitted with two seal sets only. The
/// destination's: no shrinking, no growing, no further seals, and not
/// against writing, which the helper's copy is. The format table's: those
/// and writing, added once td has written it, so every client reads the
/// same table.
const F_ADD_SEALS: usize = 1033;
const F_SEAL_SEAL: usize = 0x1;
const F_SEAL_SHRINK: usize = 0x2;
const F_SEAL_GROW: usize = 0x4;
const F_SEAL_WRITE: usize = 0x8;
const SIZE_SEALS: usize = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;
const TABLE_SEALS: usize = SIZE_SEALS | F_SEAL_WRITE;

/// `DMA_BUF_MAGIC`, the `f_type` of the pseudo filesystem every dma-buf's
/// file lives on and nothing else does.
const DMA_BUF_MAGIC: u64 = 0x444d_4142;

/// The only `fcntl(2)` commands this crate may issue. They temporarily make
/// one clipboard destination nonblocking so a receiver cannot park the
/// sole bounded writer forever.
const F_GETFL: usize = 3;
const F_SETFL: usize = 4;
const O_NONBLOCK: usize = 0o4000;

/// The only `ioctl(2)` requests this crate may issue, pinned by value. A request
/// number encodes direction, argument size, and target driver, so a wrong one is
/// a different kernel operation performed on whatever argument is at hand.
///
/// `EVIOCGABS(ABS_X)` and `EVIOCGABS(ABS_Y)`. The size field of an evdev
/// request encodes `sizeof(struct input_absinfo)`, so these two numbers assert
/// the 24-byte buffer below as much as `ABSINFO_WORDS` does.
const EVIOCGABS_X: usize = 0x8018_4540;
const EVIOCGABS_Y: usize = 0x8018_4541;
const EVIOCSCLOCKID: usize = 0x4004_45a0;

/// The DRM/KMS requests this crate may issue, from Linux 7.3.11's
/// `include/uapi/drm/drm.h`. `_IOC` packs the argument's SIZE into bits 16..30,
/// so each number states the layout of the struct it is used with — the
/// `EVIOCGABS` lesson one driver over, and `the_drm_requests_encode_the_structs_they_carry`
/// is what makes that a test rather than a remark.
///
/// These four READ. None of them modesets or allocates.
const DRM_IOCTL_VERSION: usize = 0xc040_6400;
/// `DRM_IOCTL_DROP_MASTER`. Not a write to the display: it RELEASES authority
/// this process was given without asking for it.
///
/// `drm_master_open` in `drivers/gpu/drm/drm_auth.c` makes the first opener of
/// a PRIMARY node the DRM master whenever `dev->master` is NULL, and an
/// in-kernel client — fbcon, fbdev emulation — never sets it. So merely opening
/// the selected card on a td image takes mastership, `SET_MASTER` or no
/// `SET_MASTER`.
///
/// What that costs is narrower than an earlier revision of this comment said,
/// and the correction is worth carrying because the wrong version is the
/// plausible one. Holding mastership does NOT stop the framebuffer console
/// painting: `drm_fb_helper_fb_dirty` waits for a vblank only on a CRTC that
/// shows the fbdev framebuffer (`drm_fb_helper.c:325-327`), so not at all
/// while another master's framebuffer is up; where it does wait,
/// `drm_client_modeset_wait_for_vblank` answers `-EBUSY` while a foreign
/// master exists (`drm_client_modeset.c:1320`), and the helper DISCARDS the
/// result (`drm_fb_helper.c:327`) and commits the damage anyway (`:339`). The
/// console loses its vblank rate-limit and nothing else.
///
/// The real costs are two. Another process's `SET_MASTER` is refused outright
/// — `if (dev->master) return -EBUSY;` (`drm_auth.c:260`) — so a genuine DRM
/// compositor cannot take the card while this descriptor holds it. And two
/// fbdev ioctls, `drm_fb_helper_setcmap` (`drm_fb_helper.c:953`) and
/// `drm_fb_helper_pan_display` (`:1337`), fail for as long as it is held.
///
/// `open_card` drops it immediately, so the one place mastership is TAKEN is
/// the backend's explicit `SET_MASTER`; the backend's teardown drops it again
/// after restoring the CRTC. An earlier revision asserted the absence of this
/// request as PROOF of not being master, which had it exactly backwards: it
/// pinned that the code could not give back what the open had already taken.
const DRM_IOCTL_DROP_MASTER: usize = 0x0000_641f;
const DRM_IOCTL_MODE_GETRESOURCES: usize = 0xc040_64a0;
const DRM_IOCTL_MODE_GETENCODER: usize = 0xc014_64a6;
const DRM_IOCTL_MODE_GETCONNECTOR: usize = 0xc050_64a7;

/// The dumb-buffer trio. These ALLOCATE, which the four above do not.
///
/// They are the whole of what applications/hardware-rendering.md calls the honest toll: a
/// dumb buffer has no `write(2)` path, so pixels reach a card only through a
/// mapping of its descriptor, and refusing that forever is the one way td could
/// paint itself out of hardware rendering.
///
/// Sizes are the kernel's own structs at the 7.3.11 pin — `drm_mode_create_dumb`
/// is 32 bytes (six `__u32` then a `__u64`), `drm_mode_map_dumb` 16 and
/// `drm_mode_destroy_dumb` 4 — and `the_drm_requests_encode_the_structs_they_carry`
/// checks each number against the Rust type actually passed to it, which is
/// what catches a hand-derived request that disagrees with its payload.
const DRM_IOCTL_MODE_CREATE_DUMB: usize = 0xc020_64b2;
const DRM_IOCTL_MODE_MAP_DUMB: usize = 0xc010_64b3;
const DRM_IOCTL_MODE_DESTROY_DUMB: usize = 0xc004_64b4;

/// The framebuffer and mastership four.
///
/// `SET_MASTER` (0x641e) is the authority to change the screen at all.
/// Opening a primary node already grants mastership when `dev->master` is
/// NULL, and `open_card` gives it straight back; this RE-TAKES it
/// deliberately, for the backend's life.
///
/// `MODE_GETCRTC` (0xc06864a1) reads one CRTC's mode, framebuffer and
/// position into `drm_mode_crtc`, which is 104 bytes because it embeds a
/// whole 68-byte `drm_mode_modeinfo`: the state a restore puts back, and the
/// read-back that confirms a modeset. `MODE_ADDFB2` (0xc06864b8) registers a
/// buffer as a scanout framebuffer and `MODE_RMFB` (0xc00464af) unregisters
/// one; `RMFB` takes a bare `unsigned int`, which is why its size field is 4
/// and not the struct the others carry.
const DRM_IOCTL_SET_MASTER: usize = 0x0000_641e;
const DRM_IOCTL_MODE_GETCRTC: usize = 0xc068_64a1;
const DRM_IOCTL_MODE_RMFB: usize = 0xc004_64af;
const DRM_IOCTL_MODE_ADDFB2: usize = 0xc068_64b8;

/// The atomic three, which CHANGE WHAT IS ON SCREEN (applications/
/// hardware-rendering.md, "Atomic KMS and planes").
///
/// `MODE_ATOMIC` (0xc03864bc, 56-byte `drm_mode_atomic`) commits a set of
/// object properties at once: a modeset, a frame, or a test of either. Its
/// flags come from `AtomicMode`, so no caller composes another. The kernel
/// only READS the three arrays it points at, and the request is refused
/// before it is issued unless the per-object counts add up to exactly the
/// properties offered (`AtomicRequest`).
///
/// `MODE_CREATEPROPBLOB` (0xc01064bd, 16-byte `drm_mode_create_blob`) copies
/// one 68-byte mode into a blob a CRTC's `MODE_ID` can name, and
/// `MODE_DESTROYPROPBLOB` (0xc00464be, 4-byte `drm_mode_destroy_blob`)
/// releases one this descriptor created.
const DRM_IOCTL_MODE_ATOMIC: usize = 0xc038_64bc;
const DRM_IOCTL_MODE_CREATEPROPBLOB: usize = 0xc010_64bd;
const DRM_IOCTL_MODE_DESTROYPROPBLOB: usize = 0xc004_64be;

/// `DRM_MODE_ATOMIC_TEST_ONLY`, `DRM_MODE_ATOMIC_NONBLOCK` and
/// `DRM_MODE_ATOMIC_ALLOW_MODESET`, with `DRM_MODE_PAGE_FLIP_EVENT` the
/// flags an `AtomicMode` is made of.
const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;
const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;
const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;

/// The plane-discovery six (applications/hardware-rendering.md, "Atomic KMS
/// and planes"). They READ: which planes a card has, what each scans out,
/// and the named properties atomic modesetting addresses. `SET_CLIENT_CAP`
/// changes only what this descriptor is shown and may ask, and only to the
/// values `ClientCap` names: atomic, which lists primary and cursor planes
/// beside overlays, and a virtual driver's cursor plane with its hotspot.
const DRM_IOCTL_SET_CLIENT_CAP: usize = 0x4010_640d;
const DRM_IOCTL_MODE_GETPROPERTY: usize = 0xc040_64aa;
const DRM_IOCTL_MODE_GETPROPBLOB: usize = 0xc010_64ac;
const DRM_IOCTL_MODE_GETPLANERESOURCES: usize = 0xc010_64b5;
const DRM_IOCTL_MODE_GETPLANE: usize = 0xc020_64b6;
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: usize = 0xc020_64b9;

/// `GET_CAP` (0xc010_640c, 16-byte `drm_get_cap`) reads the cursor plane's
/// size and nothing else: `CursorCap` names the two capabilities. The
/// cursor plane itself is driven by its own properties in atomic commits.
const DRM_IOCTL_GET_CAP: usize = 0xc010_640c;
const DRM_IOCTL_AMDGPU_CTX: usize = 0xc010_6442;
const DRM_IOCTL_AMDGPU_GEM_CREATE: usize = 0xc020_6440;
const DRM_IOCTL_GEM_CLOSE: usize = 0x4008_6409;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: usize = 0xc00c_642d;
const DRM_IOCTL_AMDGPU_INFO: usize = 0x4020_6445;
const DRM_IOCTL_AMDGPU_GEM_MMAP: usize = 0xc008_6441;
const DRM_IOCTL_AMDGPU_GEM_VA: usize = 0x4040_6448;
const DRM_IOCTL_AMDGPU_CS: usize = 0xc018_6444;
const DRM_IOCTL_AMDGPU_WAIT_CS: usize = 0xc020_6449;

/// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (0xc008_6202, 8-byte
/// `dma_buf_export_sync_file`): the fences a client's dmabuf carries when
/// it commits it, as one sync file the fence waiter polls. Asked for READ
/// access, so the sync file signals once the client's writes are done.
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: usize = 0xc008_6202;
const DMA_BUF_SYNC_READ: u32 = 1;

/// The kernel's `struct dma_buf_export_sync_file`: flags in, a new sync
/// file descriptor out.
#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

/// `DRM_CAP_CURSOR_WIDTH` and `DRM_CAP_CURSOR_HEIGHT`. The kernel answers 64
/// for a driver that never set a size, so the plane's presence is read from
/// discovery rather than from these.
const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;

/// `DRM_CLIENT_CAP_ATOMIC`, which implies universal planes, and
/// `DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT`, without which a virtual driver
/// hides its cursor plane from an atomic client.
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;
/// `DRM_MODE_OBJECT_*`, the object types whose properties are read.
const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;
const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
/// `DRM_PROP_NAME_LEN`.
const DRM_PROP_NAME_LEN: usize = 32;
/// `DRM_MODE_PROP_RANGE`: an unsigned range whose two values are its bounds.
pub const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
/// The kernel rejects writes even when the value would not change.
pub const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;
/// `enum drm_plane_type`, the value of a plane's immutable `type` property.
pub const DRM_PLANE_TYPE_OVERLAY: u64 = 0;
pub const DRM_PLANE_TYPE_PRIMARY: u64 = 1;
pub const DRM_PLANE_TYPE_CURSOR: u64 = 2;

/// Ask the kernel to send a completion event when a nonblocking commit
/// takes effect.
///
/// The commit is asynchronous either way; this flag is what makes it
/// OBSERVABLE. Without it a caller has queued a frame and has no moment at
/// which it may say the frame is on glass, which is the distinction
/// `Submission` exists to keep.
const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;

/// The event type a completed page flip arrives as, on the card descriptor.
///
/// `DRM_EVENT_VBLANK` (0x01) shares the same 32-byte payload and is NOT this:
/// a vblank says the scanout passed a boundary, a flip completion says the
/// frame this process queued is the one being scanned out. Matching on the
/// type is what keeps the two apart.
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

/// `DRM_FORMAT_XRGB8888`, the format this compositor's frames scan out in,
/// and `DRM_FORMAT_ARGB8888`, its cursor images'.
///
/// The same four characters `Fourcc` carries for the Wayland side, spelled here
/// as the `__u32` `drm_mode_fb_cmd2` wants: 'X','R','2','4' and 'A','R','2','4'
/// little-endian.
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;

/// `PROT_READ | PROT_WRITE` and `MAP_SHARED`, the only protection and
/// visibility a scanout mapping may ask for. Shared because the entire point is
/// that the device sees the writes; readable as well as writable because a
/// partial-damage repaint reads back the pixels it is not replacing.
const PROT_READ: usize = 0x1;
const PROT_WRITE: usize = 0x2;
const MAP_SHARED: usize = 0x1;

/// Bits per pixel for the one format this compositor scans out, `XRGB8888`.
const DUMB_BUFFER_BPP: u32 = 32;

/// The largest dumb buffer this compositor will map, in bytes.
///
/// The kernel reports the size and it is then handed to `mmap` as a LENGTH, so
/// an implausible one is the `MAX_DRM_OBJECTS` problem a second time: a driver
/// sizing this process's address space. 256 MiB is far past a 4K XRGB scanout
/// (about 33 MiB) and far short of anything that could pass for a leak.
const MAX_DUMB_BUFFER_BYTES: u64 = 256 * 1024 * 1024;

/// `enum drm_connector_status` from `include/drm/drm_connector.h`. The numbers
/// are the kernel's, and `unknown` is NOT a synonym for disconnected: it means
/// probing would flicker or a resource was busy, and the kernel's own advice is
/// to light such a connector only when nothing reports `connected`.
pub const DRM_MODE_CONNECTED: u32 = 1;
pub const DRM_MODE_DISCONNECTED: u32 = 2;
pub const DRM_MODE_UNKNOWNCONNECTION: u32 = 3;

/// `DRM_MODE_TYPE_PREFERRED`, the bit a driver sets on the mode it would rather
/// be asked for — for a virtual sink, the one the host window is sized to.
pub const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;

/// `DRM_DISPLAY_MODE_LEN`. The kernel writes a NUL-padded name into exactly
/// this many bytes and does not promise a terminator in the last one.
const DRM_DISPLAY_MODE_LEN: usize = 32;

/// Ceilings on what a card may claim to have, applied before anything is
/// allocated from a kernel-supplied count.
///
/// A count is read from the device and then used as an allocation length, so an
/// implausible one is a memory-exhaustion request from a driver this process
/// does not otherwise trust to size its heap. Neither bound is a hardware
/// limit: 64 objects of a kind and 256 modes are far past anything a virtio-gpu
/// or a real card reports, and a card that exceeds one gets a diagnostic rather
/// than a silently truncated view of itself.
const MAX_DRM_OBJECTS: u32 = 64;
const MAX_DRM_MODES: u32 = 256;

/// How many times a DRM ioctl is re-issued after a restart or a would-block.
///
/// `drm_ioctl` takes `mutex_lock_interruptible` on the mode-config lock, so
/// EINTR and EAGAIN are ordinary answers rather than failures — this is why
/// libdrm's own `drmIoctl` is a loop and not a call. Bounded rather than
/// `loop`: a device answering EAGAIN forever is a broken device, and a
/// compositor that hangs in discovery never gets to say so.
///
/// NOT named `DRM_IOCTL_*`: the confinement test counts that prefix to pin how
/// many DRM REQUEST NUMBERS this module carries, and a retry budget answering
/// to the same prefix would have inflated that count by one.
const DRM_RESTART_ATTEMPTS: usize = 16;

const SOL_SOCKET: i32 = 1;
const SO_PEERCRED: i32 = 17;
const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;
const ERRNO_EINTR: isize = -4;
const ERRNO_EAGAIN: isize = -11;
const CONTROL_CAPACITY: usize = 1024;

fn raw_errno(value: isize) -> Option<io::Error> {
    if value >= 0 {
        None
    } else {
        let raw = value
            .checked_neg()
            .and_then(|number| i32::try_from(number).ok())
            .unwrap_or(i32::MAX);
        Some(io::Error::from_raw_os_error(raw))
    }
}

fn errno_result(value: isize, operation: &str) -> Result<usize, String> {
    if let Some(error) = raw_errno(value) {
        return Err(format!("{operation}: {error}"));
    }
    usize::try_from(value).map_err(|_| format!("{operation}: invalid result {value}"))
}

#[allow(unsafe_code)]
fn syscall5(number: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let result: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}

/// `mmap(2)` takes six arguments, and the sixth is `r9`.
///
/// A separate function rather than a widened `syscall5`: every existing caller
/// passes five, and appending a zero at each of them would have been a silent
/// edit to call sites this crate's confinement tests pin by exact text.
#[allow(unsafe_code)]
fn syscall6(
    number: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let result: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}

fn close_raw(fd: RawFd) -> Result<(), String> {
    if fd < 0 {
        return Err(format!("refusing to close invalid descriptor {fd}"));
    }
    errno_result(syscall5(SYS_CLOSE, fd as usize, 0, 0, 0, 0), "close")?;
    Ok(())
}

fn fcntl(fd: RawFd, command: usize, argument: usize, operation: &str) -> Result<usize, String> {
    if !matches!(
        (command, argument),
        (F_GETFL, _) | (F_SETFL, _) | (F_ADD_SEALS, SIZE_SEALS) | (F_ADD_SEALS, TABLE_SEALS)
    ) {
        return Err(format!(
            "{operation}: refusing unreviewed fcntl command {command:#x}"
        ));
    }
    if fd < 0 {
        return Err(format!("{operation}: invalid descriptor {fd}"));
    }
    errno_result(
        syscall5(SYS_FCNTL, fd as usize, command, argument, 0, 0),
        operation,
    )
}

/// Add `O_NONBLOCK` while retaining the complete prior file-status word. The
/// caller restores that word before dropping the endpoint so a retained
/// duplicate does not inherit a policy td was not given authority to change.
pub fn make_nonblocking(file: &impl AsRawFd) -> Result<usize, String> {
    let flags = fcntl(file.as_raw_fd(), F_GETFL, 0, "F_GETFL")?;
    fcntl(
        file.as_raw_fd(),
        F_SETFL,
        flags | O_NONBLOCK,
        "F_SETFL O_NONBLOCK",
    )?;
    Ok(flags)
}

pub fn restore_status_flags(file: &impl AsRawFd, flags: usize) -> Result<(), String> {
    fcntl(file.as_raw_fd(), F_SETFL, flags, "restore F_SETFL")?;
    Ok(())
}

/// A new empty memfd named by one of this module's two fixed names. The
/// kernel installs the descriptor; `ReceivedFd` adopts it, as it adopts one
/// SCM_RIGHTS installed.
fn memfd(name: &'static [u8]) -> Result<File, String> {
    let raw = syscall5(
        SYS_MEMFD_CREATE,
        name.as_ptr() as usize,
        MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL,
        0,
        0,
        0,
    );
    let memfd = errno_result(raw, "memfd_create")?;
    let memfd = RawFd::try_from(memfd).map_err(|_| "memfd_create: invalid descriptor")?;
    Ok(ReceivedFd::adopt(memfd)?.into_file())
}

/// A memfd of exactly `bytes`, sealed against shrinking, growing and any
/// further seal: the copy helper's destination, which the helper may write
/// but neither of them may resize.
pub fn sealed_memfd(bytes: u64) -> Result<File, String> {
    let file = memfd(MEMFD_NAME)?;
    file.set_len(bytes)
        .map_err(|error| format!("size the copy destination: {error}"))?;
    fcntl(file.as_raw_fd(), F_ADD_SEALS, SIZE_SEALS, "F_ADD_SEALS")?;
    Ok(file)
}

/// A memfd holding exactly `contents`, then sealed against shrinking,
/// growing, writing and any further seal: the dmabuf feedback's format
/// table, which no holder of any descriptor to it can change. Written by
/// position and never mapped, so no writable mapping stands in the way
/// of the write seal.
pub fn sealed_table(contents: &[u8]) -> Result<File, String> {
    let file = memfd(TABLE_MEMFD_NAME)?;
    file.write_all_at(contents, 0)
        .map_err(|error| format!("write the dmabuf format table: {error}"))?;
    fcntl(file.as_raw_fd(), F_ADD_SEALS, TABLE_SEALS, "F_ADD_SEALS")?;
    Ok(file)
}

/// The one `ioctl(2)` entry point. It refuses any request outside the reviewed
/// roster, so a mistyped or newly invented number cannot reach the kernel
/// without amending both this list and the confinement tests that pin it.
///
/// Evdev failures propagate to their caller, including interrupted
/// clock selection. Most DRM operations use a bounded retry loop.
/// Compute handle creation, close and command submission each issue once.
fn ioctl_checked(
    fd: RawFd,
    request: usize,
    argument: usize,
    operation: &str,
) -> Result<isize, String> {
    if !matches!(
        request,
        EVIOCGABS_X
            | EVIOCGABS_Y
            | EVIOCSCLOCKID
            | DRM_IOCTL_VERSION
            | DRM_IOCTL_MODE_GETRESOURCES
            | DRM_IOCTL_MODE_GETENCODER
            | DRM_IOCTL_MODE_GETCONNECTOR
            | DRM_IOCTL_DROP_MASTER
            | DRM_IOCTL_MODE_CREATE_DUMB
            | DRM_IOCTL_MODE_MAP_DUMB
            | DRM_IOCTL_MODE_DESTROY_DUMB
            | DRM_IOCTL_SET_MASTER
            | DRM_IOCTL_MODE_GETCRTC
            | DRM_IOCTL_MODE_RMFB
            | DRM_IOCTL_MODE_ADDFB2
            | DRM_IOCTL_MODE_ATOMIC
            | DRM_IOCTL_MODE_CREATEPROPBLOB
            | DRM_IOCTL_MODE_DESTROYPROPBLOB
            | DRM_IOCTL_SET_CLIENT_CAP
            | DRM_IOCTL_MODE_GETPROPERTY
            | DRM_IOCTL_MODE_GETPROPBLOB
            | DRM_IOCTL_MODE_GETPLANERESOURCES
            | DRM_IOCTL_MODE_GETPLANE
            | DRM_IOCTL_MODE_OBJ_GETPROPERTIES
            | DRM_IOCTL_GET_CAP
            | DRM_IOCTL_AMDGPU_CTX
            | DRM_IOCTL_AMDGPU_GEM_CREATE
            | DRM_IOCTL_GEM_CLOSE
            | DRM_IOCTL_PRIME_HANDLE_TO_FD
            | DRM_IOCTL_AMDGPU_INFO
            | DRM_IOCTL_AMDGPU_GEM_MMAP
            | DRM_IOCTL_AMDGPU_GEM_VA
            | DRM_IOCTL_AMDGPU_CS
            | DRM_IOCTL_AMDGPU_WAIT_CS
            | DMA_BUF_IOCTL_EXPORT_SYNC_FILE
    ) {
        return Err(format!(
            "{operation}: refusing unreviewed ioctl request {request:#x}"
        ));
    }
    if fd < 0 {
        return Err(format!("{operation}: invalid descriptor {fd}"));
    }
    Ok(syscall5(SYS_IOCTL, fd as usize, request, argument, 0, 0))
}

/// The `ioctl(2)` entry point the axes see; the clock calls `ioctl_checked`
/// itself to keep its errno.
fn ioctl(fd: RawFd, request: usize, argument: usize, operation: &str) -> Result<usize, String> {
    errno_result(ioctl_checked(fd, request, argument, operation)?, operation)
}

/// A DRM ioctl, re-issued while the kernel says it was interrupted.
///
/// `drm_ioctl` takes the mode-config lock with `mutex_lock_interruptible`, so
/// EINTR and EAGAIN mean "ask again", not "it failed" — which is why libdrm's
/// `drmIoctl` is a loop. Sharing `ioctl_checked` keeps ONE allow-list: a
/// request reaching the kernel through here is a request pinned up there.
fn drm_ioctl(fd: RawFd, request: usize, argument: usize, operation: &str) -> Result<usize, String> {
    for _ in 0..DRM_RESTART_ATTEMPTS {
        let raw = ioctl_checked(fd, request, argument, operation)?;
        if raw == ERRNO_EINTR || raw == ERRNO_EAGAIN {
            continue;
        }
        return errno_result(raw, operation);
    }
    Err(format!(
        "{operation}: interrupted on every one of {DRM_RESTART_ATTEMPTS} attempts"
    ))
}

/// The kernel's reference to the original socket connector, even if it
/// handed the connection to another process before exiting.
pub fn peer_pidfd(stream: &UnixStream) -> Result<File, String> {
    const SO_PEERPIDFD: i32 = 77;
    let mut fd: i32 = -1;
    let mut length = 4u32;
    errno_result(
        syscall5(
            SYS_GETSOCKOPT,
            stream.as_raw_fd() as usize,
            SOL_SOCKET as usize,
            SO_PEERPIDFD as usize,
            (&mut fd as *mut i32) as usize,
            (&mut length as *mut u32) as usize,
        ),
        "getsockopt SO_PEERPIDFD",
    )?;
    if length != 4 {
        return Err("unexpected peer pidfd length".into());
    }
    take_received(fd)
}

/// The uid sampled by the kernel when this Unix-stream peer connected.
///
/// The option and level are fixed here rather than accepted from a caller.
/// All three `struct ucred` words are present so the kernel's exact 12-byte
/// answer is checked before the uid word is believed.
pub fn peer_uid(stream: &UnixStream) -> Result<u32, String> {
    let mut credentials = [0u32; 3];
    let mut length = u32::try_from(std::mem::size_of_val(&credentials))
        .map_err(|_| "SO_PEERCRED buffer length exceeds u32".to_string())?;
    errno_result(
        syscall5(
            SYS_GETSOCKOPT,
            stream.as_raw_fd() as usize,
            SOL_SOCKET as usize,
            SO_PEERCRED as usize,
            (&mut credentials as *mut [u32; 3]) as usize,
            (&mut length as *mut u32) as usize,
        ),
        "getsockopt SO_PEERCRED",
    )?;
    let expected = u32::try_from(std::mem::size_of_val(&credentials))
        .map_err(|_| "SO_PEERCRED buffer length exceeds u32".to_string())?;
    if length != expected {
        return Err(format!(
            "getsockopt SO_PEERCRED returned {length} bytes, expected {expected}"
        ));
    }
    credentials
        .get(1)
        .copied()
        .ok_or_else(|| "SO_PEERCRED uid word is absent".to_string())
}

/// Which axis of an absolute device to ask about. An ENUM rather than a
/// request number at the call site, for `Disposition`'s reason in td-sh: the
/// two range requests differ in one nibble, and a caller that could supply
/// a number could issue a different kernel operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbsAxis {
    X,
    Y,
}

impl AbsAxis {
    fn request(self) -> (usize, &'static str) {
        match self {
            AbsAxis::X => (EVIOCGABS_X, "EVIOCGABS(ABS_X)"),
            AbsAxis::Y => (EVIOCGABS_Y, "EVIOCGABS(ABS_Y)"),
        }
    }
}

/// What an absolute axis reports: where it is NOW, the span that says what
/// that number means, and `resolution`, its units per millimetre (0 when the
/// driver does not say), which scales a touchpad's finger travel. `fuzz` and
/// `flat` describe filtering and are not carried out.
///
/// `value` is the axis's position at the moment it was asked, which is the only
/// way to know where a device is BEFORE it has reported anything: the kernel
/// omits an axis whose value has not changed, so a device's first frame can
/// name one axis and say nothing about the other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub resolution: i32,
}

/// The kernel's `struct input_absinfo`: six native-endian `i32` fields — value,
/// minimum, maximum, fuzz, flat, resolution. Pinned because `EVIOCGABS` copies
/// the smaller of the REQUEST NUMBER's own size field and this struct's size,
/// so an oversized number is harmless but a buffer shortened without the number
/// is 24 bytes written into less — an out-of-bounds kernel write from code the
/// compiler reads as safe. Both numbers above encode that same 24.
const ABSINFO_WORDS: usize = 6;

/// Select a common clock before a trusted evdev reader starts. Answers the
/// kernel's errno, since a late node tells `ENODEV` (the device is gone)
/// and `EINTR` from any other refusal.
pub fn input_monotonic_clock(device: &impl AsRawFd) -> io::Result<()> {
    let clock: i32 = CLOCK_MONOTONIC;
    let raw = ioctl_checked(
        device.as_raw_fd(),
        EVIOCSCLOCKID,
        (&clock as *const i32) as usize,
        "EVIOCSCLOCKID",
    )
    .map_err(io::Error::other)?;
    raw_errno(raw).map_or(Ok(()), Err)
}

/// The sync file holding the fences a client's dmabuf carries now, for
/// read access. The kernel installs a new descriptor and writes its number
/// into the argument; `ReceivedFd` adopts it, as it adopts a descriptor
/// SCM_RIGHTS installed, so it is closed exactly once.
pub fn dma_buf_export_sync_file(dmabuf: &impl AsRawFd) -> Result<File, String> {
    let mut export = DmaBufExportSyncFile {
        flags: DMA_BUF_SYNC_READ,
        fd: -1,
    };
    let raw = ioctl_checked(
        dmabuf.as_raw_fd(),
        DMA_BUF_IOCTL_EXPORT_SYNC_FILE,
        (&mut export as *mut DmaBufExportSyncFile) as usize,
        "DMA_BUF_IOCTL_EXPORT_SYNC_FILE",
    )?;
    errno_result(raw, "DMA_BUF_IOCTL_EXPORT_SYNC_FILE")?;
    Ok(ReceivedFd::adopt(export.fd)?.into_file())
}

/// One descriptor `poll` waits on, the kernel's 8-byte `struct pollfd`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const POLLIN: i16 = 0x1;

impl PollFd {
    /// Wait for `file` to become readable: a sync file whose fences have
    /// signalled, or a pipe with a byte in it.
    pub fn readable(file: &impl AsRawFd) -> PollFd {
        PollFd {
            fd: file.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        }
    }

    /// Whether the last poll answered anything for this descriptor:
    /// readable, or an error or hangup, which a waiter must not wait on
    /// either.
    pub fn answered(&self) -> bool {
        self.revents != 0
    }

    pub fn read_ready(&self) -> bool {
        self.revents == POLLIN
    }
}

/// `poll(2)` over `fds` for at most `timeout_ms` milliseconds (negative
/// waits without a bound, zero answers at once), returning how many have
/// an answer. An interrupted wait answers zero.
pub fn poll(fds: &mut [PollFd], timeout_ms: i32) -> Result<usize, String> {
    let raw = syscall5(
        SYS_POLL,
        fds.as_mut_ptr() as usize,
        fds.len(),
        timeout_ms as isize as usize,
        0,
        0,
    );
    if raw == ERRNO_EINTR {
        return Ok(0);
    }
    errno_result(raw, "poll")
}

/// Linux x86-64 struct statfs is fifteen native words, including its tail padding.
fn fstatfs(file: &impl AsRawFd) -> Option<[u64; 15]> {
    let mut words = [0_u64; 15];
    let result = syscall5(
        SYS_FSTATFS,
        file.as_raw_fd() as usize,
        words.as_mut_ptr() as usize,
        0,
        0,
        0,
    );
    (result == 0).then_some(words)
}

pub(crate) fn available_kib(directory: &File) -> Option<u64> {
    let [_, block_size, _, _, available, _, _, _, _, fragment_size, ..] = fstatfs(directory)?;
    let unit = if fragment_size == 0 {
        block_size
    } else {
        fragment_size
    };
    (unit != 0).then_some(())?;
    available.checked_mul(unit).map(|bytes| bytes / 1024)
}

/// Whether a client's descriptor is a dma-buf: its filesystem's type, the
/// first word, is the dma-buf pseudo filesystem's. A memfd, a regular
/// file, a pipe or a device node is not, and asking has no effect on
/// whatever the descriptor is, which an ioctl sent to an unknown driver
/// could not promise.
pub(crate) fn is_dma_buf(file: &impl AsRawFd) -> bool {
    fstatfs(file).is_some_and(|[kind, ..]| kind == DMA_BUF_MAGIC)
}

/// The same clock selected on each trusted evdev client, without wrapping.
pub fn monotonic_time() -> Result<u128, String> {
    let mut words = [0_i64; 2];
    errno_result(
        syscall5(
            SYS_CLOCK_GETTIME,
            CLOCK_MONOTONIC as usize,
            (&mut words as *mut [i64; 2]) as usize,
            0,
            0,
            0,
        ),
        "clock_gettime(CLOCK_MONOTONIC)",
    )?;
    let [seconds, nanos] = words;
    if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
        return Err("invalid monotonic timespec".to_string());
    }
    Ok((seconds as u128) * 1_000_000_000 + nanos as u128)
}

/// Ask an absolute device where one of its axes is and what range it reports
/// over.
///
/// `[i32; 6]` rather than a `#[repr(C)]` struct: the language guarantees this
/// layout, which makes the field ORDER a tested function rather than an
/// attribute nobody can observe. `value`, `minimum` and `maximum` are three
/// adjacent words of the same type, so an index off by one is a well-formed
/// range that maps every report to the wrong place on screen.
pub fn absolute_info(device: &impl AsRawFd, axis: AbsAxis) -> Result<AbsInfo, String> {
    let (request, name) = axis.request();
    let mut words = [0i32; ABSINFO_WORDS];
    ioctl(
        device.as_raw_fd(),
        request,
        (&mut words as *mut [i32; ABSINFO_WORDS]) as usize,
        name,
    )?;
    Ok(absinfo(words))
}

fn absinfo(words: [i32; ABSINFO_WORDS]) -> AbsInfo {
    let [value, minimum, maximum, _fuzz, _flat, resolution] = words;
    AbsInfo {
        value,
        minimum,
        maximum,
        resolution,
    }
}

/// The kernel's `struct drm_version`. Only the driver NAME is carried out: the
/// version triple is the driver's own interface revision and `date`/`desc` are
/// free text, while the name is what says which driver is behind this node and
/// is the one field a proof can assert against.
#[repr(C)]
struct DrmVersion {
    version_major: i32,
    version_minor: i32,
    version_patchlevel: i32,
    name_len: usize,
    name: *mut u8,
    date_len: usize,
    date: *mut u8,
    desc_len: usize,
    desc: *mut u8,
}

impl DrmVersion {
    /// Every field zero and every pointer null. `drm_copy_field` reports a
    /// length whether or not it was given a buffer, which is what makes the
    /// null-pointer first call the count call.
    fn empty() -> DrmVersion {
        DrmVersion {
            version_major: 0,
            version_minor: 0,
            version_patchlevel: 0,
            name_len: 0,
            name: std::ptr::null_mut(),
            date_len: 0,
            date: std::ptr::null_mut(),
            desc_len: 0,
            desc: std::ptr::null_mut(),
        }
    }
}

/// A driver name longer than this is not one. `drm_copy_field` reports the
/// driver's full `strlen` regardless of the buffer it was given, so this bounds
/// an allocation made from a number the device chose.
const MAX_DRM_DRIVER_NAME: usize = 64;

/// The kernel's `struct drm_mode_card_res`.
#[repr(C)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

impl DrmModeCardRes {
    fn empty() -> DrmModeCardRes {
        DrmModeCardRes {
            fb_id_ptr: 0,
            crtc_id_ptr: 0,
            connector_id_ptr: 0,
            encoder_id_ptr: 0,
            count_fbs: 0,
            count_crtcs: 0,
            count_connectors: 0,
            count_encoders: 0,
            min_width: 0,
            max_width: 0,
            min_height: 0,
            max_height: 0,
        }
    }
}

/// The kernel's `struct drm_mode_get_connector`.
#[repr(C)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

impl DrmModeGetConnector {
    fn for_connector(connector_id: u32) -> DrmModeGetConnector {
        DrmModeGetConnector {
            encoders_ptr: 0,
            modes_ptr: 0,
            props_ptr: 0,
            prop_values_ptr: 0,
            count_modes: 0,
            count_props: 0,
            count_encoders: 0,
            encoder_id: 0,
            connector_id,
            connector_type: 0,
            connector_type_id: 0,
            connection: 0,
            mm_width: 0,
            mm_height: 0,
            subpixel: 0,
            pad: 0,
        }
    }
}

/// The kernel's `struct drm_mode_get_encoder`.
#[repr(C)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

/// The kernel's `struct drm_mode_modeinfo`, one scanout timing.
///
/// The whole 68-byte layout is carried rather than the two fields td reads
/// today, because this struct is also what a `MODE_ID` blob holds:
/// a mode is read here and handed to the kernel unchanged, so dropping the
/// timings on the way through would leave a modeset asking for a resolution
/// with no clock to drive it.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DrmModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub mode_type: u32,
    pub name: [u8; DRM_DISPLAY_MODE_LEN],
}

impl DrmModeInfo {
    fn empty() -> DrmModeInfo {
        DrmModeInfo {
            clock: 0,
            hdisplay: 0,
            hsync_start: 0,
            hsync_end: 0,
            htotal: 0,
            hskew: 0,
            vdisplay: 0,
            vsync_start: 0,
            vsync_end: 0,
            vtotal: 0,
            vscan: 0,
            vrefresh: 0,
            flags: 0,
            mode_type: 0,
            name: [0; DRM_DISPLAY_MODE_LEN],
        }
    }

    /// The mode's name as the kernel left it: NUL-padded, and NOT promised a
    /// terminator in the last byte, so the whole field is scanned rather than
    /// a terminator being trusted to appear.
    pub fn name(&self) -> String {
        let end = self
            .name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(DRM_DISPLAY_MODE_LEN);
        // Filtered to printable ASCII, not merely lossy-decoded. This string
        // is printed into a console line whose fields a boot check parses by
        // splitting on whitespace, so a name carrying a newline would truncate
        // the report and one carrying " output=" would shadow a later field.
        // The bytes come from a driver or an EDID rather than from an attacker,
        // which is why this is a correctness guard and not a security one.
        String::from_utf8_lossy(self.name.get(..end).unwrap_or(&[]))
            .chars()
            .filter(|c| c.is_ascii_graphic())
            .collect()
    }

    /// Whether the driver marked this the mode it would rather be asked for.
    pub fn is_preferred(&self) -> bool {
        self.mode_type & DRM_MODE_TYPE_PREFERRED != 0
    }
}

/// What a card says it has.
///
/// Two of the four object lists are deliberately not requested, and their
/// counts are written into the request struct but never read back out of it. Framebuffer
/// ids are the ids of THIS descriptor's own framebuffers, of which a
/// discovering process has none; and the card-wide encoder list is not the one
/// a selection wants — the encoders that can drive a given connector are the
/// connector's own list, and picking from the card's would consider encoders
/// wired to a different one. Their counts are still read, because the ioctl
/// reports them whether or not a buffer was offered.
pub struct DrmResources {
    pub crtcs: Vec<u32>,
    pub connectors: Vec<u32>,
}

/// One connector, as read.
pub struct DrmConnector {
    pub id: u32,
    pub connection: u32,
    pub connector_type: u32,
    pub connector_type_id: u32,
    pub mm_width: u32,
    pub mm_height: u32,
    /// The encoder currently driving this connector, or zero for none.
    pub encoder_id: u32,
    pub encoders: Vec<u32>,
    pub modes: Vec<DrmModeInfo>,
}

/// One encoder, as read. `possible_crtcs` is a bitmask over INDEXES into
/// `DrmResources::crtcs`, not over CRTC ids — reading it as ids is the classic
/// way to modeset onto a CRTC the encoder cannot reach.
pub struct DrmEncoder {
    pub id: u32,
    pub crtc_id: u32,
    pub possible_crtcs: u32,
}

/// A count the device chose, checked before it is used as an allocation length.
fn drm_count(value: u32, ceiling: u32, what: &str) -> Result<usize, String> {
    if value > ceiling {
        return Err(format!(
            "DRM device reports {value} {what}, past the {ceiling} this compositor will allocate for"
        ));
    }
    usize::try_from(value).map_err(|_| format!("DRM {what} count {value} does not fit a usize"))
}

fn address_of<T>(slice: &mut [T]) -> u64 {
    if slice.is_empty() {
        return 0;
    }
    slice.as_mut_ptr() as usize as u64
}

/// Give back the mastership that opening a primary node granted.
///
/// `EINVAL` is the ordinary answer when this process is NOT master — another
/// compositor already holds it — and is not a failure: the post-condition
/// either way is that this descriptor is not the DRM master. Every other errno
/// is reported, because it means the state is not what the caller was told.
pub fn drm_drop_master(card: &impl AsRawFd) -> Result<(), String> {
    match drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_DROP_MASTER,
        0,
        "DRM_IOCTL_DROP_MASTER",
    ) {
        Ok(_) => Ok(()),
        Err(error) if error.contains("Invalid argument") => Ok(()),
        Err(error) => Err(error),
    }
}

/// The kernel's `struct drm_mode_create_dumb`.
#[repr(C)]
struct DrmModeCreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

/// The kernel's `struct drm_mode_map_dumb`.
#[repr(C)]
struct DrmModeMapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

/// The kernel's `struct drm_mode_destroy_dumb`.
#[repr(C)]
struct DrmModeDestroyDumb {
    handle: u32,
}

/// What the kernel chose for one dumb buffer.
///
/// The PITCH is the kernel's, never `width * 4`. A driver may align a scanline
/// well past the pixel width, so a renderer computing its own stride would
/// write the second row into the middle of the first on any card that does.
/// Returned rather than assumed, for exactly that reason.
pub struct DrmDumbBuffer {
    pub handle: u32,
    pub pitch: u32,
    pub size: u64,
}

/// One mapping of one private dumb or amdgpu GEM buffer.
///
/// NOT `Clone` and not `Copy`. `Copy` the compiler refuses on its own for a
/// type with `Drop`; `Clone` it would accept, because `*mut u8` is `Copy` and a
/// derive would compile — two owners, two unmaps, and two `&mut [u8]` over the
/// same bytes. A confinement test pins the declaration so a derive cannot
/// appear above it unnoticed.
///
/// UNSAFE.md, td-compositor budgeted this shape before the code existed, and it is a new
/// CLASS rather than another syscall on an existing surface. Every other unsafe
/// site in this crate is an instruction one-shot: it begins at `syscall` and
/// ends when it returns, and what returns is a number safe code then owns. A
/// scanout target inverts that. The mapping IS the destination — the renderer
/// writes pixels INTO kernel-owned memory — so a slice over that memory has to
/// cross a module boundary and stay valid while a frame is drawn.
///
/// The invariants, each pinned by a confinement test:
///
/// - `length` is the length the mapping was CREATED with, held here rather than
///   recomputed at each use. A length that can drift from its mapping is an
///   out-of-bounds write the compiler reads as safe — the `EVIOCGABS` failure
///   mode one layer up.
/// - `Drop` unmaps, and nothing else does, so the region's lifetime is this
///   value's. That is the whole of what the name promises.
/// - Neither `Clone` nor `Copy`: two owners would be two unmaps.
/// - The borrowed slice is the only way out. No raw pointer reaches a caller,
///   and the borrow cannot outlive the guard.
pub struct MappedRegion {
    address: *mut u8,
    length: usize,
}

impl MappedRegion {
    #[allow(unsafe_code)]
    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the guard owns this entire mapping. Only completed
        // scanout is borrowed, and the borrow prevents resubmission.
        unsafe { core::slice::from_raw_parts(self.address, self.length) }
    }

    /// The pixels, borrowed for no longer than the mapping that holds them.
    #[allow(unsafe_code)]
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `map_owned` is the sole constructor and returns only after
        // `mmap` answered a live mapping of exactly `length` bytes at
        // `address`. `Drop` is the only unmap and cannot have run while this
        // `&mut self` exists, and the returned borrow cannot outlive it.
        unsafe { core::slice::from_raw_parts_mut(self.address, self.length) }
    }
}

impl Drop for MappedRegion {
    fn drop(&mut self) {
        // The pair `mmap` returned, unchanged since, unmapped exactly once.
        let _ = syscall5(SYS_MUNMAP, self.address as usize, self.length, 0, 0, 0);
    }
}

// SAFETY: the region is the sole owner of one process-wide mapping; nothing
// about it is tied to the thread that created it. Its bytes are reached only
// through borrows of the guard, so moving the owner between threads moves
// the only way in, and `munmap` from any thread unmaps the same pair. Not
// `Sync`: no shared access across threads is needed.
#[allow(unsafe_code)]
unsafe impl Send for MappedRegion {}

/// Only a completed, compositor-owned snapshot can enter a shared surface.
pub struct SnapshotMapping(pub MappedRegion);

// SAFETY: shared borrows only read completed bytes. A new writer needs
// sole ownership of a spare, held out of the scene through retirement.
#[allow(unsafe_code)]
unsafe impl Sync for SnapshotMapping {}

/// Allocate one dumb buffer on this card.
pub fn drm_create_dumb(
    card: &impl AsRawFd,
    width: u32,
    height: u32,
) -> Result<DrmDumbBuffer, String> {
    if width == 0 || height == 0 {
        return Err(format!(
            "DRM_IOCTL_MODE_CREATE_DUMB: refusing a {width}x{height} buffer with no pixels"
        ));
    }
    let mut request = DrmModeCreateDumb {
        height,
        width,
        bpp: DUMB_BUFFER_BPP,
        flags: 0,
        handle: 0,
        pitch: 0,
        size: 0,
    };
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_CREATE_DUMB,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_CREATE_DUMB",
    )?;
    if request.size == 0 || request.pitch == 0 {
        // The handle is live whatever the geometry says, so it is released
        // before this returns rather than leaked to a caller that never saw it.
        let _ = drm_destroy_dumb(card, request.handle);
        return Err(format!(
            "DRM_IOCTL_MODE_CREATE_DUMB: the driver reported pitch {} and size {} for a {width}x{height} buffer",
            request.pitch, request.size
        ));
    }
    Ok(DrmDumbBuffer {
        handle: request.handle,
        pitch: request.pitch,
        size: request.size,
    })
}

/// Map one dumb buffer this crate created, at the offset the kernel reports.
///
pub fn drm_map_dumb(card: &impl AsRawFd, buffer: &DrmDumbBuffer) -> Result<MappedRegion, String> {
    let length = mappable_length(buffer.size)?;
    let fd = card.as_raw_fd();
    if fd < 0 {
        return Err(format!("DRM_IOCTL_MODE_MAP_DUMB: invalid descriptor {fd}"));
    }
    let mut request = DrmModeMapDumb {
        handle: buffer.handle,
        pad: 0,
        offset: 0,
    };
    drm_ioctl(
        fd,
        DRM_IOCTL_MODE_MAP_DUMB,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_MAP_DUMB",
    )?;
    let offset = usize::try_from(request.offset).map_err(|_| {
        "DRM_IOCTL_MODE_MAP_DUMB: the kernel reported an offset outside this address space"
    })?;
    map_owned(fd, offset, length)
}

fn map_owned(fd: RawFd, offset: usize, length: usize) -> Result<MappedRegion, String> {
    let address = errno_result(
        syscall6(
            SYS_MMAP,
            0,
            length,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd as usize,
            offset,
        ),
        "mmap",
    )?;
    // Built BEFORE it is judged, so the refusal below unmaps through `Drop`
    // rather than through a second copy of the unmap. An earlier revision
    // returned the error first and leaked the mapping on a path it called
    // impossible; a review found it, and "unreachable" is not a reason to own
    // a region on one path and not the other.
    let region = MappedRegion {
        address: address as *mut u8,
        length,
    };
    if region.address.is_null() {
        return Err("mmap: the kernel returned a null mapping".to_string());
    }
    Ok(region)
}

/// The length a device-reported size may be mapped at, or why it may not.
///
/// A size read from a driver becomes an `mmap` LENGTH, so this is the
/// `MAX_DRM_OBJECTS` problem again in a second place: an implausible number is
/// a request to size this process's address space. Pure, so the three refusals
/// are testable without a card — which is the whole reason it is a function
/// rather than three `if`s inside the caller.
fn mappable_length(size: u64) -> Result<usize, String> {
    if size == 0 {
        return Err("DRM_IOCTL_MODE_MAP_DUMB: refusing to map a zero-length buffer".to_string());
    }
    if size > MAX_DUMB_BUFFER_BYTES {
        return Err(format!(
            "DRM_IOCTL_MODE_MAP_DUMB: a buffer of {size} bytes is past the \
             {MAX_DUMB_BUFFER_BYTES} this compositor will map"
        ));
    }
    usize::try_from(size).map_err(|_| {
        format!("DRM_IOCTL_MODE_MAP_DUMB: a buffer of {size} bytes does not fit this address space")
    })
}

/// The kernel's `struct drm_mode_crtc`, 104 bytes: a `__u64` pointer, seven
/// `__u32`s, and a whole embedded `drm_mode_modeinfo`.
///
/// Only ever READ, by `GETCRTC`: the saved state a restore replays and the
/// read-back that confirms a modeset. The connector pointer and count are
/// the kernel's layout and stay zero.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DrmModeCrtc {
    pub set_connectors_ptr: u64,
    pub count_connectors: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub x: u32,
    pub y: u32,
    pub gamma_size: u32,
    pub mode_valid: u32,
    pub mode: DrmModeInfo,
}

impl DrmModeCrtc {
    pub fn empty() -> DrmModeCrtc {
        DrmModeCrtc {
            set_connectors_ptr: 0,
            count_connectors: 0,
            crtc_id: 0,
            fb_id: 0,
            x: 0,
            y: 0,
            gamma_size: 0,
            mode_valid: 0,
            mode: DrmModeInfo::empty(),
        }
    }
}

/// The kernel's `struct drm_mode_fb_cmd2`, 104 bytes.
///
/// Four planes' worth of handles, pitches, offsets and modifiers, of which a
/// linear XRGB8888 dumb buffer uses exactly one. The other three stay zero,
/// which is what the kernel reads as "not present" rather than as a plane at
/// offset zero.
#[repr(C)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

/// Become the DRM master of this card.
///
/// The authority to modeset, and the reason it is separate from opening:
/// `drm_ioctl.c` flags `MODE_ATOMIC` `DRM_MASTER` (`:714`), so without this
/// every commit is refused. The backend takes it for its life and gives it
/// back after its restore.
///
/// Holding it does not by itself blank anything — see `DRM_IOCTL_DROP_MASTER`
/// above for what it does and does not cost. The screen changes at the
/// first commit, not here.
pub fn drm_set_master(card: &impl AsRawFd) -> Result<(), String> {
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_SET_MASTER,
        0,
        "DRM_IOCTL_SET_MASTER",
    )?;
    Ok(())
}

/// Read one CRTC's current mode, framebuffer and position.
pub fn drm_get_crtc(card: &impl AsRawFd, crtc_id: u32) -> Result<DrmModeCrtc, String> {
    let mut request = DrmModeCrtc::empty();
    request.crtc_id = crtc_id;
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_GETCRTC,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_GETCRTC",
    )?;
    Ok(request)
}

/// What a completed page flip reports back.
///
/// `user_data` is the whole reason this type exists. The kernel copies the
/// `u64` a flip was queued with into the event it delivers, so the completion
/// is self-identifying: a caller that queued frames 7 and 8 can tell which one
/// arrived without keeping a side table and without assuming the events come
/// back in order. `td-compositor/DESIGN.md` recorded "an identity neither
/// `Submission` nor `OutputEvent` carries" as the blocker for consuming these;
/// the identity was in the ABI the whole time.
///
/// `micros` is the vblank's CLOCK_MONOTONIC time (`tv_sec`, `tv_usec`) and
/// `sequence` the CRTC's vblank counter, which a driver without vblank
/// interrupts leaves at zero; the frame clock reads both.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrmFlipCompletion {
    pub user_data: u64,
    pub micros: u64,
    pub sequence: u32,
    pub crtc_id: u32,
}

/// The fixed length of `struct drm_event_vblank`: an 8-byte `drm_event`
/// header, a `u64`, and four `u32`.
pub const DRM_EVENT_VBLANK_LEN: usize = 32;

/// Read one event out of a buffer of bytes read from the card.
///
/// Returns how many bytes the event occupied, and the completion if it was a
/// flip completion rather than some other event. A `None` completion with a
/// non-zero length is an event this crate does not consume — a vblank, a CRTC
/// sequence — which is SKIPPED by its own declared length rather than by this
/// code's idea of how long it should be. That is the difference between a
/// parser and an assumption: the kernel may deliver an event type this build
/// has never heard of, and the only safe way past it is the length it came
/// with.
///
/// `None` overall means the buffer does not yet hold a whole event, which on a
/// non-blocking descriptor is the ordinary answer and not an error.
pub fn parse_drm_event(bytes: &[u8]) -> Option<(usize, Option<DrmFlipCompletion>)> {
    let kind = read_u32(bytes, 0)?;
    let length = read_u32(bytes, 4)?;
    let length = usize::try_from(length).ok()?;
    // A length that does not cover its own header, or that the buffer does not
    // hold yet, is not something to advance past: the first would loop forever
    // on a zero and the second would read the next event's bytes as this one's.
    if length < 8 || bytes.len() < length {
        return None;
    }
    if kind != DRM_EVENT_FLIP_COMPLETE || length < DRM_EVENT_VBLANK_LEN {
        return Some((length, None));
    }
    let micros = u64::from(read_u32(bytes, 16)?)
        .saturating_mul(1_000_000)
        .saturating_add(u64::from(read_u32(bytes, 20)?));
    let completion = DrmFlipCompletion {
        user_data: read_u64(bytes, 8)?,
        micros,
        sequence: read_u32(bytes, 24)?,
        crtc_id: read_u32(bytes, 28)?,
    };
    Some((length, Some(completion)))
}

/// Read a little-endian `u32` at `offset`, or `None` if it is not all there.
///
/// Byte-at-a-time through `get` rather than a cast over the buffer: the read
/// is from a `Vec<u8>` with no alignment guarantee, and a slice that is one
/// byte short must answer `None` rather than read the byte after it.
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let field: [u8; 4] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(field))
}

/// Read a little-endian `u64` at `offset`. See `read_u32`.
fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(8)?;
    let field: [u8; 8] = bytes.get(offset..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(field))
}

/// The two formats a buffer this crate creates is registered in. An enum
/// rather than a fourcc, so no call site registers another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FbFormat {
    /// A frame: the fourth byte is padding.
    Xrgb8888,
    /// A cursor image: the fourth byte is premultiplied alpha.
    Argb8888,
}

/// Register one linear buffer as a scanout framebuffer.
pub fn drm_add_fb(
    card: &impl AsRawFd,
    format: FbFormat,
    (width, height): (u32, u32),
    pitch: u32,
    handle: u32,
) -> Result<u32, String> {
    let mut request = DrmModeFbCmd2 {
        fb_id: 0,
        width,
        height,
        pixel_format: match format {
            FbFormat::Xrgb8888 => DRM_FORMAT_XRGB8888,
            FbFormat::Argb8888 => DRM_FORMAT_ARGB8888,
        },
        flags: 0,
        handles: [handle, 0, 0, 0],
        pitches: [pitch, 0, 0, 0],
        offsets: [0; 4],
        modifier: [0; 4],
    };
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_ADDFB2,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_ADDFB2",
    )?;
    if request.fb_id == 0 {
        return Err("DRM_IOCTL_MODE_ADDFB2: the driver returned framebuffer id 0".to_string());
    }
    Ok(request.fb_id)
}

/// Unregister a framebuffer id.
pub fn drm_rm_fb(card: &impl AsRawFd, fb_id: u32) -> Result<(), String> {
    let mut id = fb_id;
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_RMFB,
        std::ptr::from_mut(&mut id) as usize,
        "DRM_IOCTL_MODE_RMFB",
    )?;
    Ok(())
}

/// Release one dumb buffer handle.
pub fn drm_destroy_dumb(card: &impl AsRawFd, handle: u32) -> Result<(), String> {
    let mut request = DrmModeDestroyDumb { handle };
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_DESTROY_DUMB,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_DESTROY_DUMB",
    )?;
    Ok(())
}

/// Ask which driver is behind this node.
pub fn drm_driver_name(card: &impl AsRawFd) -> Result<String, String> {
    let fd = card.as_raw_fd();
    let mut probe = DrmVersion::empty();
    drm_ioctl(
        fd,
        DRM_IOCTL_VERSION,
        std::ptr::from_mut(&mut probe) as usize,
        "DRM_IOCTL_VERSION length",
    )?;
    let length = probe.name_len;
    if length == 0 {
        return Err("DRM_IOCTL_VERSION: the driver reports an empty name".to_string());
    }
    if length > MAX_DRM_DRIVER_NAME {
        return Err(format!(
            "DRM_IOCTL_VERSION: driver name of {length} bytes is past the {MAX_DRM_DRIVER_NAME} this compositor will allocate for"
        ));
    }
    let mut name = vec![0u8; length];
    let mut fill = DrmVersion::empty();
    fill.name_len = length;
    fill.name = name.as_mut_ptr();
    drm_ioctl(
        fd,
        DRM_IOCTL_VERSION,
        std::ptr::from_mut(&mut fill) as usize,
        "DRM_IOCTL_VERSION",
    )?;
    // `drm_copy_field` copies min(strlen, the length it was given) and then
    // reports the full strlen, so a name that grew between the two calls is
    // reported longer than what was written. Believe the smaller number.
    name.truncate(length.min(fill.name_len));
    // Filtered exactly as `DrmModeInfo::name` is, and for the same reason: this
    // string goes into a whitespace-split boot marker, so a driver name
    // carrying a newline would truncate the line and one carrying " output="
    // would shadow a later field. It also bounds the decoded LENGTH -- lossy
    // decoding expands one invalid byte to three, so 64 invalid bytes would
    // otherwise produce 192 characters and push the report past the bound the
    // boot check reads it within. An asymmetry a review found: the mode name
    // was filtered here and the driver name was not.
    Ok(String::from_utf8_lossy(&name)
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .collect())
}

/// Ask what the card has.
///
/// Two calls: one to learn the counts, one to fill buffers sized from them.
/// The counts can change between the two — a connector can appear — so a fill
/// that reports MORE than it was given is retried rather than believed.
pub fn drm_resources(card: &impl AsRawFd) -> Result<DrmResources, String> {
    let fd = card.as_raw_fd();
    for _ in 0..DRM_RESTART_ATTEMPTS {
        let mut probe = DrmModeCardRes::empty();
        drm_ioctl(
            fd,
            DRM_IOCTL_MODE_GETRESOURCES,
            std::ptr::from_mut(&mut probe) as usize,
            "DRM_IOCTL_MODE_GETRESOURCES counts",
        )?;
        let wanted_crtcs = drm_count(probe.count_crtcs, MAX_DRM_OBJECTS, "CRTCs")?;
        let wanted_connectors = drm_count(probe.count_connectors, MAX_DRM_OBJECTS, "connectors")?;

        let mut crtcs = vec![0u32; wanted_crtcs];
        let mut connectors = vec![0u32; wanted_connectors];

        let mut fill = DrmModeCardRes::empty();
        fill.count_crtcs = probe.count_crtcs;
        fill.count_connectors = probe.count_connectors;
        fill.crtc_id_ptr = address_of(&mut crtcs);
        fill.connector_id_ptr = address_of(&mut connectors);
        drm_ioctl(
            fd,
            DRM_IOCTL_MODE_GETRESOURCES,
            std::ptr::from_mut(&mut fill) as usize,
            "DRM_IOCTL_MODE_GETRESOURCES",
        )?;

        if fill.count_crtcs > probe.count_crtcs || fill.count_connectors > probe.count_connectors {
            continue;
        }
        crtcs.truncate(drm_count(fill.count_crtcs, MAX_DRM_OBJECTS, "CRTCs")?);
        connectors.truncate(drm_count(
            fill.count_connectors,
            MAX_DRM_OBJECTS,
            "connectors",
        )?);
        return Ok(DrmResources { crtcs, connectors });
    }
    Err(format!(
        "DRM_IOCTL_MODE_GETRESOURCES: the card's object counts changed on every one of {DRM_RESTART_ATTEMPTS} attempts"
    ))
}

/// Read one connector: its status, its modes, and the encoders that can drive it.
///
/// Never a forced probe: a zero `count_modes` asks for one (and only the
/// current master gets it), while this sends the counting form below, so the
/// modes read are the list the kernel already had.
pub fn drm_connector(card: &impl AsRawFd, connector_id: u32) -> Result<DrmConnector, String> {
    let fd = card.as_raw_fd();
    for _ in 0..DRM_RESTART_ATTEMPTS {
        let mut probe = DrmModeGetConnector::for_connector(connector_id);
        // `count_modes = 1` with room for one mode is the COUNTING form the
        // UAPI documents. Zero is not a smaller version of it: `count_modes ==
        // 0` is the kernel's force-probe request, which re-reads EDID and, in
        // its own header's words, "can be slow, might cause flickering and the
        // ioctl will block". A discovery pass has no business doing that to a
        // screen somebody is looking at, and an earlier revision asked for it
        // on every boot and on every retry.
        let mut one_mode = [DrmModeInfo::empty(); 1];
        probe.count_modes = 1;
        probe.modes_ptr = address_of(&mut one_mode);
        drm_ioctl(
            fd,
            DRM_IOCTL_MODE_GETCONNECTOR,
            std::ptr::from_mut(&mut probe) as usize,
            "DRM_IOCTL_MODE_GETCONNECTOR counts",
        )?;
        let wanted_modes = drm_count(probe.count_modes, MAX_DRM_MODES, "modes")?;
        let wanted_encoders = drm_count(probe.count_encoders, MAX_DRM_OBJECTS, "encoders")?;

        let sent_modes = connector_fill_modes(probe.count_modes);
        let mut modes = vec![DrmModeInfo::empty(); wanted_modes.max(1)];
        let mut encoders = vec![0u32; wanted_encoders];

        let mut fill = DrmModeGetConnector::for_connector(connector_id);
        fill.count_modes = sent_modes;
        fill.count_encoders = probe.count_encoders;
        fill.modes_ptr = address_of(&mut modes);
        fill.encoders_ptr = address_of(&mut encoders);
        drm_ioctl(
            fd,
            DRM_IOCTL_MODE_GETCONNECTOR,
            std::ptr::from_mut(&mut fill) as usize,
            "DRM_IOCTL_MODE_GETCONNECTOR",
        )?;

        // Both arrays are copied all-or-nothing: the kernel fills them only
        // when what it was given is at least what it has. A larger count back
        // means nothing was written, so the buffers are re-sized rather than
        // read.
        if fill.count_modes > sent_modes || fill.count_encoders > probe.count_encoders {
            continue;
        }
        modes.truncate(drm_count(fill.count_modes, MAX_DRM_MODES, "modes")?);
        encoders.truncate(drm_count(fill.count_encoders, MAX_DRM_OBJECTS, "encoders")?);
        return Ok(DrmConnector {
            id: fill.connector_id,
            connection: fill.connection,
            connector_type: fill.connector_type,
            connector_type_id: fill.connector_type_id,
            mm_width: fill.mm_width,
            mm_height: fill.mm_height,
            encoder_id: fill.encoder_id,
            encoders,
            modes,
        });
    }
    Err(format!(
        "DRM_IOCTL_MODE_GETCONNECTOR: connector {connector_id} changed shape on every one of {DRM_RESTART_ATTEMPTS} attempts"
    ))
}

/// The mode count the fill call sends. A connector with no cached modes
/// counts 0, and sending that back would be the force-probe request, honoured
/// for the master discovery runs as; 1, with room for one, reads the empty
/// list instead.
const fn connector_fill_modes(counted: u32) -> u32 {
    if counted == 0 {
        1
    } else {
        counted
    }
}

/// Read one encoder.
pub fn drm_encoder(card: &impl AsRawFd, encoder_id: u32) -> Result<DrmEncoder, String> {
    let mut request = DrmModeGetEncoder {
        encoder_id,
        encoder_type: 0,
        crtc_id: 0,
        possible_crtcs: 0,
        possible_clones: 0,
    };
    drm_ioctl(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_GETENCODER,
        std::ptr::from_mut(&mut request) as usize,
        "DRM_IOCTL_MODE_GETENCODER",
    )?;
    Ok(DrmEncoder {
        id: request.encoder_id,
        crtc_id: request.crtc_id,
        possible_crtcs: request.possible_crtcs,
    })
}

/// Why a plane-discovery or atomic request failed, without allocating a
/// diagnostic (td-alloc/DESIGN.md): the request, and what went wrong with it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrmFailure {
    /// The kernel answered this errno.
    Errno { operation: &'static str, errno: i32 },
    /// The allow-list or the descriptor check refused the request.
    Refused { operation: &'static str },
    /// EINTR or EAGAIN on every attempt.
    Interrupted { operation: &'static str },
    /// The card reports more than the caller's storage holds.
    Exceeds {
        operation: &'static str,
        reported: u64,
        capacity: u64,
    },
    /// An object lacks a property an atomic commit has to set.
    Missing { property: &'static str },
}

impl std::fmt::Display for DrmFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            DrmFailure::Errno { operation, errno } => write!(f, "{operation}/errno{errno}"),
            DrmFailure::Refused { operation } => write!(f, "{operation}/refused"),
            DrmFailure::Missing { property } => write!(f, "{property}/missing"),
            DrmFailure::Interrupted { operation } => write!(f, "{operation}/interrupted"),
            DrmFailure::Exceeds {
                operation,
                reported,
                capacity,
            } => write!(f, "{operation}/{reported}>{capacity}"),
        }
    }
}

/// `drm_ioctl`'s retry loop, reporting a `DrmFailure` instead of a string.
fn drm_ioctl_quiet(
    fd: RawFd,
    request: usize,
    argument: usize,
    operation: &'static str,
) -> Result<usize, DrmFailure> {
    for _ in 0..DRM_RESTART_ATTEMPTS {
        let Ok(raw) = ioctl_checked(fd, request, argument, operation) else {
            return Err(DrmFailure::Refused { operation });
        };
        if raw == ERRNO_EINTR || raw == ERRNO_EAGAIN {
            continue;
        }
        if raw < 0 {
            let errno = raw
                .checked_neg()
                .and_then(|number| i32::try_from(number).ok())
                .unwrap_or(i32::MAX);
            return Err(DrmFailure::Errno { operation, errno });
        }
        return usize::try_from(raw).map_err(|_| DrmFailure::Refused { operation });
    }
    Err(DrmFailure::Interrupted { operation })
}

fn fits(reported: u32, capacity: usize, operation: &'static str) -> Result<usize, DrmFailure> {
    let reported_len = usize::try_from(reported).map_err(|_| DrmFailure::Refused { operation })?;
    if reported_len > capacity {
        return Err(DrmFailure::Exceeds {
            operation,
            reported: u64::from(reported),
            capacity: u64::try_from(capacity).unwrap_or(u64::MAX),
        });
    }
    Ok(reported_len)
}

fn storage_len(capacity: usize, operation: &'static str) -> Result<u32, DrmFailure> {
    u32::try_from(capacity).map_err(|_| DrmFailure::Refused { operation })
}

/// A client capability this crate may set, to 1. An enum rather than a
/// number, so no call site can ask for another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientCap {
    /// Atomic commits, and with them every plane and the aspect-ratio bits
    /// of a mode.
    Atomic,
    /// A virtual driver's cursor plane, whose image the host draws at a
    /// hotspot it is told. Refused (`EOPNOTSUPP`) by any other driver.
    CursorPlaneHotspot,
}

/// An object whose properties are read: the type is fixed by the arm, so
/// an id is never read as another kind of object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrmObject {
    Crtc(u32),
    Connector(u32),
    Plane(u32),
}

/// The kernel's `struct drm_set_client_cap`.
#[repr(C)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

/// The kernel's `struct drm_mode_get_plane_res`; `pad` is the trailing
/// alignment the kernel's 16 bytes include.
#[repr(C)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
    pad: u32,
}

/// The kernel's `struct drm_mode_get_plane`.
#[repr(C)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

/// The kernel's `struct drm_mode_obj_get_properties`, with its trailing
/// alignment as `pad`.
#[repr(C)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
    pad: u32,
}

/// The kernel's `struct drm_mode_get_property`.
#[repr(C)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; DRM_PROP_NAME_LEN],
    count_values: u32,
    count_enum_blobs: u32,
}

/// The kernel's `struct drm_mode_get_blob`.
#[repr(C)]
struct DrmModeGetBlob {
    blob_id: u32,
    length: u32,
    data: u64,
}

/// One plane, as read. Its formats are in the caller's storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrmPlane {
    pub id: u32,
    /// The CRTC the plane is on now, or zero for none.
    pub crtc_id: u32,
    /// A bitmask over INDEXES into `DrmResources::crtcs`, as an encoder's is.
    pub possible_crtcs: u32,
    pub format_count: usize,
}

/// One property's metadata. Its values are in the caller's storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrmProperty {
    pub flags: u32,
    name: [u8; DRM_PROP_NAME_LEN],
    /// The kernel's full count, which may exceed what was offered.
    value_count: usize,
}

impl DrmProperty {
    /// The values the kernel wrote into `storage`, or `None` when it has
    /// more than `storage` held, in which case none may be believed whole.
    pub fn values<'a>(&self, storage: &'a [u64]) -> Option<&'a [u64]> {
        storage.get(..self.value_count)
    }

    /// The kernel NUL-pads the name; compare up to the first NUL.
    pub fn is_named(&self, wanted: &str) -> bool {
        let end = self
            .name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(DRM_PROP_NAME_LEN);
        self.name.get(..end) == Some(wanted.as_bytes())
    }
}

/// Set a client capability on this descriptor. It changes only what this
/// descriptor is shown and may ask.
pub fn drm_set_client_cap(card: &impl AsRawFd, cap: ClientCap) -> Result<(), DrmFailure> {
    let capability = match cap {
        ClientCap::Atomic => DRM_CLIENT_CAP_ATOMIC,
        ClientCap::CursorPlaneHotspot => DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,
    };
    let mut request = DrmSetClientCap {
        capability,
        value: 1,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_SET_CLIENT_CAP,
        std::ptr::from_mut(&mut request) as usize,
        "SET_CLIENT_CAP",
    )?;
    Ok(())
}

/// The card's plane ids, written into `ids`. The kernel copies at most as
/// many as offered and reports its full count, so one call suffices and a
/// count past `ids` is refused rather than truncated.
pub fn drm_plane_ids<'a>(card: &impl AsRawFd, ids: &'a mut [u32]) -> Result<&'a [u32], DrmFailure> {
    const OPERATION: &str = "GETPLANERESOURCES";
    let mut request = DrmModeGetPlaneRes {
        plane_id_ptr: address_of(ids),
        count_planes: storage_len(ids.len(), OPERATION)?,
        pad: 0,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_GETPLANERESOURCES,
        std::ptr::from_mut(&mut request) as usize,
        OPERATION,
    )?;
    let count = fits(request.count_planes, ids.len(), OPERATION)?;
    ids.get(..count).ok_or(DrmFailure::Refused {
        operation: OPERATION,
    })
}

/// One plane, with its formats written into `formats`. The kernel copies the
/// formats only when all of them fit.
pub fn drm_plane(
    card: &impl AsRawFd,
    plane_id: u32,
    formats: &mut [u32],
) -> Result<DrmPlane, DrmFailure> {
    const OPERATION: &str = "GETPLANE";
    let mut request = DrmModeGetPlane {
        plane_id,
        crtc_id: 0,
        fb_id: 0,
        possible_crtcs: 0,
        gamma_size: 0,
        count_format_types: storage_len(formats.len(), OPERATION)?,
        format_type_ptr: address_of(formats),
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_GETPLANE,
        std::ptr::from_mut(&mut request) as usize,
        OPERATION,
    )?;
    let format_count = fits(request.count_format_types, formats.len(), OPERATION)?;
    Ok(DrmPlane {
        id: request.plane_id,
        crtc_id: request.crtc_id,
        possible_crtcs: request.possible_crtcs,
        format_count,
    })
}

/// An object's property ids and current values, written pairwise into `ids`
/// and `values`. Returns how many pairs were written.
pub fn drm_object_properties(
    card: &impl AsRawFd,
    object: DrmObject,
    ids: &mut [u32],
    values: &mut [u64],
) -> Result<usize, DrmFailure> {
    const OPERATION: &str = "OBJ_GETPROPERTIES";
    let capacity = ids.len().min(values.len());
    let (obj_id, obj_type) = match object {
        DrmObject::Crtc(id) => (id, DRM_MODE_OBJECT_CRTC),
        DrmObject::Connector(id) => (id, DRM_MODE_OBJECT_CONNECTOR),
        DrmObject::Plane(id) => (id, DRM_MODE_OBJECT_PLANE),
    };
    let mut request = DrmModeObjGetProperties {
        props_ptr: address_of(ids),
        prop_values_ptr: address_of(values),
        count_props: storage_len(capacity, OPERATION)?,
        obj_id,
        obj_type,
        pad: 0,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
        std::ptr::from_mut(&mut request) as usize,
        OPERATION,
    )?;
    fits(request.count_props, capacity, OPERATION)
}

/// One property's name and flags, with its values (a range's bounds, an
/// enum's members) written into `values`. Enum names are not read.
pub fn drm_property(
    card: &impl AsRawFd,
    property_id: u32,
    values: &mut [u64],
) -> Result<DrmProperty, DrmFailure> {
    const OPERATION: &str = "GETPROPERTY";
    let mut request = DrmModeGetProperty {
        values_ptr: address_of(values),
        enum_blob_ptr: 0,
        prop_id: property_id,
        flags: 0,
        name: [0; DRM_PROP_NAME_LEN],
        count_values: storage_len(values.len(), OPERATION)?,
        count_enum_blobs: 0,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_GETPROPERTY,
        std::ptr::from_mut(&mut request) as usize,
        OPERATION,
    )?;
    // The kernel copies values only while their index is below the count
    // offered, so a longer list overruns nothing; it is reported in full and
    // `DrmProperty::values` declines to read it.
    let value_count = usize::try_from(request.count_values).map_err(|_| DrmFailure::Refused {
        operation: OPERATION,
    })?;
    Ok(DrmProperty {
        flags: request.flags,
        name: request.name,
        value_count,
    })
}

/// A property blob's bytes, written into `data`. The kernel copies a blob
/// only when offered exactly its length, so the first call asks the length.
pub fn drm_property_blob<'a>(
    card: &impl AsRawFd,
    blob_id: u32,
    data: &'a mut [u8],
) -> Result<&'a [u8], DrmFailure> {
    const OPERATION: &str = "GETPROPBLOB";
    let fd = card.as_raw_fd();
    let mut probe = DrmModeGetBlob {
        blob_id,
        length: 0,
        data: 0,
    };
    drm_ioctl_quiet(
        fd,
        DRM_IOCTL_MODE_GETPROPBLOB,
        std::ptr::from_mut(&mut probe) as usize,
        OPERATION,
    )?;
    let length = fits(probe.length, data.len(), OPERATION)?;
    let target = data.get_mut(..length).ok_or(DrmFailure::Refused {
        operation: OPERATION,
    })?;
    let mut fill = DrmModeGetBlob {
        blob_id,
        length: probe.length,
        data: address_of(target),
    };
    drm_ioctl_quiet(
        fd,
        DRM_IOCTL_MODE_GETPROPBLOB,
        std::ptr::from_mut(&mut fill) as usize,
        OPERATION,
    )?;
    // A blob is immutable once created, so a different length is a
    // different object behind the same id.
    if fill.length != probe.length {
        return Err(DrmFailure::Refused {
            operation: "GETPROPBLOB_LENGTH_CHANGED",
        });
    }
    data.get(..length).ok_or(DrmFailure::Refused {
        operation: OPERATION,
    })
}

/// The kernel's `struct drm_mode_atomic`, 56 bytes: two `__u32` and six
/// `__u64`.
#[repr(C)]
struct DrmModeAtomic {
    flags: u32,
    count_objs: u32,
    objs_ptr: u64,
    count_props_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    reserved: u64,
    user_data: u64,
}

/// The kernel's `struct drm_mode_create_blob`.
#[repr(C)]
struct DrmModeCreateBlob {
    data: u64,
    length: u32,
    blob_id: u32,
}

/// The kernel's `struct drm_mode_destroy_blob`.
#[repr(C)]
struct DrmModeDestroyBlob {
    blob_id: u32,
}

/// The most objects and properties one commit names. A modeset names the
/// CRTC, its connectors, the primary and cursor planes and each overlay it
/// switches off: well inside both.
pub const MAX_ATOMIC_OBJECTS: usize = 32;
pub const MAX_ATOMIC_PROPERTIES: usize = 128;

/// One atomic commit's properties, in fixed storage, as the kernel reads
/// them: the objects, how many properties each sets, and the properties
/// and values in that order. Built only through `set`, so the counts always
/// add up to the properties held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AtomicRequest {
    objects: [u32; MAX_ATOMIC_OBJECTS],
    counts: [u32; MAX_ATOMIC_OBJECTS],
    properties: [u32; MAX_ATOMIC_PROPERTIES],
    values: [u64; MAX_ATOMIC_PROPERTIES],
    object_len: usize,
    property_len: usize,
}

impl AtomicRequest {
    pub const fn new() -> AtomicRequest {
        AtomicRequest {
            objects: [0; MAX_ATOMIC_OBJECTS],
            counts: [0; MAX_ATOMIC_OBJECTS],
            properties: [0; MAX_ATOMIC_PROPERTIES],
            values: [0; MAX_ATOMIC_PROPERTIES],
            object_len: 0,
            property_len: 0,
        }
    }

    /// Set `property` of `object` to `value`. Settings of one object made
    /// one after another share its entry. Zero names no object or property.
    pub fn set(&mut self, object: u32, property: u32, value: u64) -> Result<(), DrmFailure> {
        const OPERATION: &str = "ATOMIC_REQUEST";
        if object == 0 || property == 0 {
            return Err(DrmFailure::Refused {
                operation: "ATOMIC_ZERO_ID",
            });
        }
        let exceeds = |capacity: usize| DrmFailure::Exceeds {
            operation: OPERATION,
            reported: u64::try_from(capacity)
                .unwrap_or(u64::MAX)
                .saturating_add(1),
            capacity: u64::try_from(capacity).unwrap_or(u64::MAX),
        };
        if self.property_len >= MAX_ATOMIC_PROPERTIES {
            return Err(exceeds(MAX_ATOMIC_PROPERTIES));
        }
        let last = self.object_len.checked_sub(1);
        let current = last.filter(|&at| self.objects.get(at) == Some(&object));
        let at = match current {
            Some(at) => at,
            None => {
                let at = self.object_len;
                let slot = self
                    .objects
                    .get_mut(at)
                    .ok_or_else(|| exceeds(MAX_ATOMIC_OBJECTS))?;
                *slot = object;
                if let Some(count) = self.counts.get_mut(at) {
                    *count = 0;
                }
                self.object_len = at.saturating_add(1);
                at
            }
        };
        let count = self
            .counts
            .get_mut(at)
            .ok_or_else(|| exceeds(MAX_ATOMIC_OBJECTS))?;
        *count = count.saturating_add(1);
        if let (Some(slot), Some(held)) = (
            self.properties.get_mut(self.property_len),
            self.values.get_mut(self.property_len),
        ) {
            *slot = property;
            *held = value;
        }
        self.property_len = self.property_len.saturating_add(1);
        Ok(())
    }

    /// Every setting held, as (object, property, value), in order.
    #[cfg(test)]
    pub fn entries(&self) -> impl Iterator<Item = (u32, u32, u64)> + '_ {
        self.objects
            .iter()
            .zip(self.counts.iter())
            .take(self.object_len)
            .flat_map(|(object, count)| {
                std::iter::repeat_n(*object, usize::try_from(*count).unwrap_or(0))
            })
            .zip(self.properties.iter().zip(self.values.iter()))
            .map(|(object, (property, value))| (object, *property, *value))
    }
}

/// How a commit is made: its flags, chosen here so no call site composes
/// another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomicMode {
    /// Check the request against the driver and apply nothing. No modeset
    /// may be needed for it to pass, so it answers for a commit a frame can
    /// carry.
    Test,
    /// Apply the request, a modeset allowed, and answer once it is done.
    Modeset,
    /// Queue the request for the next vblank and answer at once; the
    /// completion arrives on the card carrying `user_data`.
    Flip { user_data: u64 },
}

/// Commit `request` to the card as `mode` says.
///
/// The kernel reads `count_objs` object ids and as many counts, then as
/// many properties and values as the counts add up to. All four come from
/// the one request, and a request whose counts do not add up to the
/// properties it holds is refused before it is issued.
pub fn drm_atomic_commit(
    card: &impl AsRawFd,
    request: &mut AtomicRequest,
    mode: AtomicMode,
) -> Result<(), DrmFailure> {
    const OPERATION: &str = "ATOMIC";
    let refused = DrmFailure::Refused {
        operation: OPERATION,
    };
    let (flags, user_data) = match mode {
        AtomicMode::Test => (DRM_MODE_ATOMIC_TEST_ONLY, 0),
        AtomicMode::Modeset => (DRM_MODE_ATOMIC_ALLOW_MODESET, 0),
        AtomicMode::Flip { user_data } => (
            DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,
            user_data,
        ),
    };
    let objects = request
        .objects
        .get_mut(..request.object_len)
        .ok_or(refused)?;
    let counts = request
        .counts
        .get_mut(..request.object_len)
        .ok_or(refused)?;
    let properties = request
        .properties
        .get_mut(..request.property_len)
        .ok_or(refused)?;
    let values = request
        .values
        .get_mut(..request.property_len)
        .ok_or(refused)?;
    let counted: u64 = counts.iter().map(|count| u64::from(*count)).sum();
    if Some(counted) != u64::try_from(properties.len()).ok() || properties.len() != values.len() {
        return Err(refused);
    }
    let mut arg = DrmModeAtomic {
        flags,
        count_objs: storage_len(objects.len(), OPERATION)?,
        objs_ptr: address_of(objects),
        count_props_ptr: address_of(counts),
        props_ptr: address_of(properties),
        prop_values_ptr: address_of(values),
        reserved: 0,
        user_data,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_ATOMIC,
        std::ptr::from_mut(&mut arg) as usize,
        OPERATION,
    )?;
    Ok(())
}

/// Copy `mode` into a new blob, which a CRTC's `MODE_ID` names. The kernel
/// reads exactly one `drm_mode_modeinfo` from it.
pub fn drm_create_mode_blob(card: &impl AsRawFd, mode: &DrmModeInfo) -> Result<u32, DrmFailure> {
    const OPERATION: &str = "CREATEPROPBLOB";
    let mut request = DrmModeCreateBlob {
        data: std::ptr::from_ref(mode) as usize as u64,
        length: storage_len(std::mem::size_of::<DrmModeInfo>(), OPERATION)?,
        blob_id: 0,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_CREATEPROPBLOB,
        std::ptr::from_mut(&mut request) as usize,
        OPERATION,
    )?;
    if request.blob_id == 0 {
        return Err(DrmFailure::Refused {
            operation: "CREATEPROPBLOB_ID_ZERO",
        });
    }
    Ok(request.blob_id)
}

/// Release a blob this descriptor created. A commit that named it keeps
/// its own reference.
pub fn drm_destroy_blob(card: &impl AsRawFd, blob_id: u32) -> Result<(), DrmFailure> {
    let mut request = DrmModeDestroyBlob { blob_id };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_MODE_DESTROYPROPBLOB,
        std::ptr::from_mut(&mut request) as usize,
        "DESTROYPROPBLOB",
    )?;
    Ok(())
}

/// A cursor-plane size this crate may ask for. An enum rather than a
/// number, so no call site can read another capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CursorCap {
    Width,
    Height,
}

/// The kernel's `struct drm_get_cap`.
#[repr(C)]
struct DrmGetCap {
    capability: u64,
    value: u64,
}

/// The cursor plane's width or height as the driver states it.
pub fn drm_cursor_cap(card: &impl AsRawFd, cap: CursorCap) -> Result<u64, DrmFailure> {
    let capability = match cap {
        CursorCap::Width => DRM_CAP_CURSOR_WIDTH,
        CursorCap::Height => DRM_CAP_CURSOR_HEIGHT,
    };
    let mut request = DrmGetCap {
        capability,
        value: 0,
    };
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_GET_CAP,
        std::ptr::from_mut(&mut request) as usize,
        "GET_CAP",
    )?;
    Ok(request.value)
}

/// One idle reset monitor and, on validated GPUs, a separate compute context.
#[derive(Clone, Copy)]
pub enum AmdgpuCtx {
    Allocate,
    Query(u32),
    Query2(u32),
}

/// The four native words of union drm_amdgpu_ctx, including all padding.
#[repr(C, align(8))]
struct DrmAmdgpuCtx([u32; 4]);

impl AmdgpuCtx {
    fn request(self) -> DrmAmdgpuCtx {
        DrmAmdgpuCtx(match self {
            Self::Allocate => [1, 0, 0, 0],
            Self::Query(id) => [3, 0, id, 0],
            Self::Query2(id) => [4, 0, id, 0],
        })
    }

    fn answer(self, DrmAmdgpuCtx([first, _, _, status]): DrmAmdgpuCtx) -> u32 {
        match self {
            Self::Allocate => first,
            Self::Query(_) => status,
            // Low half of state.flags on x86-64.
            Self::Query2(_) => first,
        }
    }
}

pub fn drm_amdgpu_ctx(card: &impl AsRawFd, op: AmdgpuCtx) -> Result<u32, DrmFailure> {
    let mut request = op.request();
    drm_ioctl_quiet(
        card.as_raw_fd(),
        DRM_IOCTL_AMDGPU_CTX,
        std::ptr::from_mut(&mut request) as usize,
        "AMDGPU_CTX",
    )?;
    Ok(op.answer(request))
}

/// One CPU-accessible, write-combined GTT object. Never retry a handle
/// mutation after an ambiguous return, especially a close on a shared fd.
pub fn drm_amdgpu_output(card: &impl AsRawFd, bytes: u64) -> Result<u32, DrmFailure> {
    const OP: &str = "AMDGPU_GEM_CREATE";
    if bytes == 0 || bytes > 64 * 1024 * 1024 || !bytes.is_multiple_of(4096) {
        return Err(DrmFailure::Refused { operation: OP });
    }
    let mut request = [bytes, 4096, 2, 1 | 4];
    let raw = ioctl_checked(
        card.as_raw_fd(),
        DRM_IOCTL_AMDGPU_GEM_CREATE,
        request.as_mut_ptr() as usize,
        OP,
    )
    .map_err(|_| DrmFailure::Refused { operation: OP })?;
    let [answer, ..] = request;
    let handle = answer as u32;
    if raw < 0 {
        return Err(DrmFailure::Errno {
            operation: OP,
            errno: i32::try_from(raw.saturating_neg()).unwrap_or(i32::MAX),
        });
    }
    if raw != 0 || handle == 0 {
        return Err(DrmFailure::Refused { operation: OP });
    }
    Ok(handle)
}

pub fn drm_gem_close(card: &impl AsRawFd, handle: u32) {
    let mut request = [handle, 0u32];
    let _ = ioctl_checked(
        card.as_raw_fd(),
        DRM_IOCTL_GEM_CLOSE,
        request.as_mut_ptr() as usize,
        "GEM_CLOSE",
    );
}

// Only the compositor's private GEM handles enter the live compute queue.
// Keep mutations single-shot. Never replay a submission after an error.
fn compute_ioctl<const N: usize>(
    card: &impl AsRawFd,
    request: usize,
    mut words: [u64; N],
    op: &'static str,
) -> Result<u64, DrmFailure> {
    let refused = DrmFailure::Refused { operation: op };
    if (request >> 16) & 0x3fff != std::mem::size_of_val(&words) {
        return Err(refused);
    }
    let rc = ioctl_checked(card.as_raw_fd(), request, words.as_mut_ptr() as usize, op)
        .map_err(|_| refused)?;
    if rc != 0 {
        return Err(DrmFailure::Errno {
            operation: op,
            errno: i32::try_from(rc.saturating_neg()).unwrap_or(i32::MAX),
        });
    }
    words.first().copied().ok_or(refused)
}

fn compute_supported(info: [u32; 10]) -> bool {
    let [_, _, _, _, start, size, rings, ip, _, _] = info;
    rings & 1 != 0
        && start != 0
        && size != 0
        && 256u32.is_multiple_of(start)
        && 256u32.is_multiple_of(size)
        && td_gpu::Chip::from_gc(ip >> 16, (ip >> 8) & 255, ip & 255) == Some(td_gpu::Chip::Gfx1103)
}

pub fn drm_compute_supported(card: &impl AsRawFd) -> bool {
    let mut info = [0u32; 10];
    compute_ioctl(
        card,
        DRM_IOCTL_AMDGPU_INFO,
        [info.as_mut_ptr() as u64, (2u64 << 32) | 40, 1, 0],
        "AMDGPU_INFO",
    )
    .is_ok()
        && compute_supported(info)
}

pub fn drm_map_compute(
    card: &impl AsRawFd,
    handle: u32,
    size: u64,
) -> Result<MappedRegion, String> {
    let length = mappable_length(size)?;
    let offset = compute_ioctl(
        card,
        DRM_IOCTL_AMDGPU_GEM_MMAP,
        [u64::from(handle)],
        "AMDGPU_GEM_MMAP",
    )
    .map_err(|err| err.to_string())?;
    if offset == 0 || !offset.is_multiple_of(4096) {
        return Err("invalid GEM offset".into());
    }
    map_owned(card.as_raw_fd(), offset as usize, length)
}

// Disjoint from the helper's 4 GiB diagnostic range on the same DRM file.
pub const COMPUTE_CODE: u64 = crate::gpu::COMPUTE_CODE;
pub const COMPUTE_IB: u64 = COMPUTE_CODE + 4096;
pub const COMPUTE_INPUT: u64 = COMPUTE_IB + 4096;
pub const COMPUTE_FIRST: u64 = COMPUTE_CODE + (64 << 20);
pub const COMPUTE_SECOND: u64 = COMPUTE_CODE + (96 << 20);
pub const SNAPSHOTS: [u64; 4] = [
    COMPUTE_CODE + (128 << 20),
    COMPUTE_CODE + (160 << 20),
    COMPUTE_CODE + (192 << 20),
    COMPUTE_CODE + (224 << 20),
];

/// Only for a new snapshot. Never export staging or a scanout buffer.
pub fn drm_snapshot_export(card: &impl AsRawFd, handle: u32) -> Option<File> {
    let mut prime = [handle, 0x80000 | 2, u32::MAX]; // DRM_CLOEXEC | DRM_RDWR
    let result = ioctl_checked(
        card.as_raw_fd(),
        DRM_IOCTL_PRIME_HANDLE_TO_FD,
        prime.as_mut_ptr() as usize,
        "PRIME_HANDLE_TO_FD",
    )
    .ok()?;
    let [_, _, raw] = prime;
    if result != 0 {
        return None;
    }
    Some(
        ReceivedFd::adopt(i32::try_from(raw).ok()?)
            .ok()?
            .into_file(),
    )
}

pub fn drm_compute_bind(
    card: &impl AsRawFd,
    handle: u32,
    base: u64,
    bytes: u64,
) -> Result<(), DrmFailure> {
    let invalid = DrmFailure::Refused {
        operation: "AMDGPU_GEM_VA",
    };
    if bytes == 0 || !bytes.is_multiple_of(4096) {
        return Err(invalid);
    }
    let (offset, flags) = match base {
        COMPUTE_CODE if bytes == 8192 => (0, 2 | 8),
        COMPUTE_INPUT if bytes <= 32 << 20 => (8192, 2),
        COMPUTE_FIRST | COMPUTE_SECOND if bytes <= 16 << 20 => (0, 2 | 4),
        _ if SNAPSHOTS.contains(&base) && bytes <= 16 << 20 => (0, 2),
        _ => return Err(invalid),
    };
    compute_ioctl(
        card,
        DRM_IOCTL_AMDGPU_GEM_VA,
        [
            u64::from(handle),
            1 | (flags << 32),
            base,
            offset,
            bytes,
            0,
            0,
            0,
        ],
        "AMDGPU_GEM_VA",
    )?;
    Ok(())
}

pub fn drm_compute_submit(
    card: &impl AsRawFd,
    ctx: u32,
    input: u32,
    output: u32,
    bytes: u32,
    sources: [u32; 4],
) -> Result<u64, DrmFailure> {
    let invalid = DrmFailure::Refused {
        operation: "AMDGPU_CS",
    };
    if bytes == 0 || bytes > 4096 || !bytes.is_multiple_of(256) || input == output {
        return Err(invalid);
    }
    let mut entries = [u64::from(input), u64::from(output), 0, 0, 0, 0];
    let mut count = 2;
    for handle in sources.into_iter().filter(|h| *h != 0) {
        if entries.contains(&u64::from(handle)) {
            return Err(invalid);
        }
        *entries.get_mut(count).ok_or(invalid)? = u64::from(handle);
        count += 1;
    }
    let list = [0, (8u64 << 32) | count as u64, entries.as_ptr() as u64];
    let ib = [1u64 << 38, COMPUTE_IB, (1u64 << 32) | u64::from(bytes), 0];
    let handles = [(6u64 << 32) | 6, list.as_ptr() as u64];
    let commands = [(8u64 << 32) | 1, ib.as_ptr() as u64];
    let chunks = [handles.as_ptr() as u64, commands.as_ptr() as u64];
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    let seq = compute_ioctl(
        card,
        DRM_IOCTL_AMDGPU_CS,
        [u64::from(ctx), 2, chunks.as_ptr() as u64],
        "AMDGPU_CS",
    )?;
    if matches!(seq, 0 | u64::MAX) {
        return Err(invalid);
    }
    Ok(seq)
}

pub fn drm_compute_done(card: &impl AsRawFd, ctx: u32, seq: u64) -> Result<bool, DrmFailure> {
    match compute_ioctl(
        card,
        DRM_IOCTL_AMDGPU_WAIT_CS,
        [seq, 0, 1, u64::from(ctx) << 32],
        "AMDGPU_WAIT_CS",
    )? {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(DrmFailure::Refused {
            operation: "AMDGPU_WAIT_CS",
        }),
    }
}

pub fn write_peer_disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
    )
}

/// `recvmsg(2)` into `message`, every received descriptor close-on-exec.
fn recvmsg(stream: &UnixStream, message: &mut scm::MsgHdr) -> isize {
    syscall5(
        SYS_RECVMSG,
        stream.as_raw_fd() as usize,
        (message as *mut scm::MsgHdr) as usize,
        MSG_CMSG_CLOEXEC as usize,
        0,
        0,
    )
}

/// `sendmsg(2)` of `message`, with no flags: Rust ignores SIGPIPE, so a
/// departed client is the EPIPE `write_peer_disconnected` names.
fn sendmsg(stream: &UnixStream, message: &scm::MsgHdr) -> isize {
    syscall5(
        SYS_SENDMSG,
        stream.as_raw_fd() as usize,
        (message as *const scm::MsgHdr) as usize,
        0,
        0,
        0,
    )
}

/// Consume one fresh SCM_RIGHTS descriptor without another permission check.
pub fn take_received(fd: RawFd) -> Result<File, String> {
    ReceivedFd::adopt(fd).map(ReceivedFd::into_file)
}

/// Own one descriptor obtained from `SCM_RIGHTS` without reopening it.
///
/// A `/proc/self/fd` reopen creates a different open-file description and can
/// lose offsets and status flags. Selection transfer endpoints must instead
/// travel to their source exactly as the destination supplied them.
pub struct ReceivedFd {
    fd: RawFd,
}

impl ReceivedFd {
    pub fn adopt(fd: RawFd) -> Result<ReceivedFd, String> {
        if fd < 0 {
            return Err(format!("invalid received descriptor {fd}"));
        }
        Ok(ReceivedFd { fd })
    }

    /// Transfer this exact open-file description into safe `File` ownership.
    /// Selection endpoints may be pipes or sockets, so reopening through
    /// `/proc/self/fd` is neither equivalent nor guaranteed to work.
    #[allow(unsafe_code)]
    pub fn into_file(self) -> File {
        let owned = ManuallyDrop::new(self);
        // SAFETY: `ReceivedFd::adopt` accepted one live descriptor the kernel
        // installed for this process — by SCM_RIGHTS, as an exported sync
        // file, or as a new memfd — this consumes its sole owner, and
        // `ManuallyDrop` prevents the raw close path from running after
        // `File` assumes that ownership.
        unsafe { File::from_raw_fd(owned.fd) }
    }
}

impl AsRawFd for ReceivedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for ReceivedFd {
    fn drop(&mut self) {
        let _ = close_raw(self.fd);
    }
}

#[cfg(test)]
pub(crate) use tests::test_snapshot;

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_snapshot() -> (File, SnapshotMapping) {
        let file = sealed_memfd(4096).unwrap();
        let region = map_owned(file.as_raw_fd(), 0, 4096).unwrap();
        (file, SnapshotMapping(region))
    }

    impl DrmProperty {
        /// A property as the kernel would describe it, for discovery's tests.
        pub(crate) fn for_test(name: &str, flags: u32, value_count: usize) -> DrmProperty {
            let mut bytes = [0u8; DRM_PROP_NAME_LEN];
            for (slot, byte) in bytes.iter_mut().zip(name.bytes()) {
                *slot = byte;
            }
            DrmProperty {
                flags,
                name: bytes,
                value_count,
            }
        }
    }

    /// A modeless connector's fill must not send `count_modes == 0`, the
    /// kernel's force-probe request; a cached list is read at its own size.
    #[test]
    fn a_connector_fill_never_sends_the_force_probe_count() {
        assert_eq!(connector_fill_modes(0), 1);
        assert_eq!(connector_fill_modes(1), 1);
        assert_eq!(connector_fill_modes(7), 7);
    }
    use std::fs;

    /// An ordinary scanout size maps.
    #[test]
    fn a_plausible_buffer_size_is_mappable() {
        assert_eq!(mappable_length(4_096_000), Ok(4_096_000));
        assert_eq!(mappable_length(1), Ok(1));
        assert_eq!(mappable_length(MAX_DUMB_BUFFER_BYTES), Ok(268_435_456));
    }

    /// Zero is refused rather than mapped: `mmap` with a zero length fails
    /// anyway, and a zero-length region would make every later bound vacuous.
    #[test]
    fn a_zero_length_buffer_is_not_mapped() {
        let error = mappable_length(0).unwrap_err();
        assert!(error.contains("zero-length"), "{error}");
    }

    /// A device-chosen size is an allocation request against this process's
    /// address space, so an implausible one is refused BEFORE it becomes an
    /// `mmap` length -- the ceiling `MAX_DRM_OBJECTS` applies to counts,
    /// applied here to bytes.
    #[test]
    fn an_implausible_buffer_size_is_refused_before_it_becomes_a_length() {
        let error = mappable_length(MAX_DUMB_BUFFER_BYTES + 1).unwrap_err();
        assert!(error.contains("past the"), "{error}");
        let error = mappable_length(u64::MAX).unwrap_err();
        assert!(error.contains("past the"), "{error}");
    }
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn descriptor_round_trip_preserves_bytes_and_file() {
        let (left, right) = UnixStream::pair().unwrap();
        let path = std::env::temp_dir().join(format!(
            "td-compositor-fd-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, b"pixels").unwrap();
        let source = File::open(&path).unwrap();
        send_with_fd(&left, b"wayland", source.as_raw_fd()).unwrap();
        let mut bytes = [0u8; 32];
        let mut received = recv_with_fds(&right, &mut bytes).unwrap();
        assert_eq!(received.count, 7);
        assert_eq!(bytes.get(..7).unwrap(), b"wayland");
        assert_eq!(received.fds.len(), 1);
        let mut duplicate = take_received(received.fds.pop().unwrap()).unwrap();
        let mut content = Vec::new();
        duplicate.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"pixels");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn received_file_ownership_survives_revoked_inode_access() {
        use std::io::{Seek, SeekFrom};
        use std::os::unix::fs::{FileExt, PermissionsExt};
        let (left, right) = UnixStream::pair().unwrap();
        let path = std::env::temp_dir().join(format!(
            "td-compositor-owned-fd-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, b"pixels").unwrap();
        let mut source = File::open(&path).unwrap();
        fs::remove_file(path).unwrap();
        source.seek(SeekFrom::Start(3)).unwrap();
        source
            .set_permissions(fs::Permissions::from_mode(0o000))
            .unwrap();
        send_with_fd(&left, b"x", source.as_raw_fd()).unwrap();
        let mut byte = [0];
        let mut received = recv_with_fds(&right, &mut byte).unwrap();
        let raw = received.fds.pop().unwrap();
        let file = take_received(raw).unwrap();
        assert_eq!(file.as_raw_fd(), raw);
        let mut pixels = [0; 6];
        file.read_exact_at(&mut pixels, 0).unwrap();
        assert_eq!(&pixels, b"pixels");
        assert_eq!(source.stream_position().unwrap(), 3);
        assert!(take_received(-1).is_err());
    }

    #[test]
    fn peer_uid_is_the_connectors_kernel_credential() {
        let (left, right) = UnixStream::pair().unwrap();
        let expected = fs::metadata("/proc/self").unwrap().uid();
        assert_eq!(peer_uid(&left).unwrap(), expected);
        assert_eq!(peer_uid(&right).unwrap(), expected);
        assert_eq!(std::mem::size_of::<[u32; 3]>(), 12);
    }

    #[test]
    fn write_peer_departure_error_kinds_are_explicit() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::ConnectionReset] {
            assert!(write_peer_disconnected(&io::Error::from(kind)), "{kind:?}");
        }
        for kind in [
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::NotConnected,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::UnexpectedEof,
        ] {
            assert!(!write_peer_disconnected(&io::Error::from(kind)), "{kind:?}");
        }
    }

    /// The roster is the confinement: a request outside it never reaches the
    /// kernel, whatever descriptor or argument the caller composed.
    #[test]
    fn an_unreviewed_ioctl_request_is_refused_before_the_syscall() {
        let error = ioctl(0, 0x5401, 0, "TCGETS").unwrap_err();
        assert!(
            error.contains("refusing unreviewed ioctl request 0x5401"),
            "{error}"
        );
        for request in [EVIOCGABS_X, EVIOCGABS_Y] {
            let error = ioctl(-1, request, 0, "pinned").unwrap_err();
            assert!(error.contains("invalid descriptor -1"), "{error}");
        }
        // The terminal's four PTY requests left with td-term: the compositor
        // owns no terminal, so each is refused like any other stranger.
        for request in [0x4004_5431, 0x5441, 0x5414, 0x5413] {
            let error = ioctl(-1, request, 0, "former pty").unwrap_err();
            assert!(
                error.contains("refusing unreviewed ioctl request"),
                "{error}"
            );
        }
    }

    /// The DRM requests share that one roster, and reach the kernel only
    /// through the retrying entry point.
    /// Build one `struct drm_event_vblank` the way the kernel writes it.
    fn flip_event(kind: u32, length: u32, user_data: u64, sequence: u32, crtc_id: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&kind.to_le_bytes());
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&user_data.to_le_bytes());
        bytes.extend_from_slice(&3u32.to_le_bytes()); // tv_sec
        bytes.extend_from_slice(&250u32.to_le_bytes()); // tv_usec
        bytes.extend_from_slice(&sequence.to_le_bytes());
        bytes.extend_from_slice(&crtc_id.to_le_bytes());
        bytes
    }

    /// The completion carries back the cookie the flip was queued with, which
    /// is the whole correlation channel.
    #[test]
    fn a_flip_completion_reports_the_cookie_it_was_queued_with() {
        let bytes = flip_event(DRM_EVENT_FLIP_COMPLETE, 32, 0xdead_beef, 41, 29);
        let (length, completion) = parse_drm_event(&bytes).expect("a whole event");
        assert_eq!(length, 32);
        assert_eq!(
            completion,
            Some(DrmFlipCompletion {
                user_data: 0xdead_beef,
                micros: 3_000_250,
                sequence: 41,
                crtc_id: 29,
            })
        );
    }

    /// A vblank shares the payload and is NOT a flip completion. Skipped by
    /// its own length rather than refused: the kernel had something else to
    /// say, which is not evidence that a flip failed.
    #[test]
    fn a_vblank_is_skipped_rather_than_read_as_a_completion() {
        let bytes = flip_event(DRM_EVENT_VBLANK_KIND, 32, 0xdead_beef, 41, 29);
        let (length, completion) = parse_drm_event(&bytes).expect("a whole event");
        assert_eq!(length, 32);
        assert_eq!(completion, None);
    }

    /// An event type this build has never heard of is stepped over by the
    /// length it declared, not by this code's idea of how long it should be.
    /// That is what lets a newer kernel deliver something unknown without the
    /// parser losing its place in the stream.
    #[test]
    fn an_unknown_event_is_stepped_over_by_its_own_length() {
        let mut bytes = vec![0u8; 48];
        bytes.splice(..4, 0x99u32.to_le_bytes());
        bytes.splice(4..8, 48u32.to_le_bytes());
        let (length, completion) = parse_drm_event(&bytes).expect("a whole event");
        assert_eq!(length, 48);
        assert_eq!(completion, None);
    }

    /// A buffer holding less than a whole event is not yet an event. On a
    /// non-blocking descriptor this is the ordinary answer between reads.
    #[test]
    fn a_partial_event_is_not_yet_an_event() {
        let bytes = flip_event(DRM_EVENT_FLIP_COMPLETE, 32, 7, 1, 29);
        assert_eq!(parse_drm_event(bytes.get(..20).unwrap_or_default()), None);
        assert_eq!(parse_drm_event(&[]), None);
        assert_eq!(parse_drm_event(&[0u8; 7]), None);
    }

    /// A truncated event that is NOT a completion must not report a length
    /// either, and this is the case the buffer-length check actually guards.
    ///
    /// A truncated completion is already caught by its own field reads running
    /// off the end. A truncated vblank is not: every field this parser reads
    /// of it is in the header, so without the length check it would answer
    /// "skip 32 bytes" over a buffer holding 20, and the caller would resume
    /// parsing in the middle of the next event. Found by a mutation that
    /// survived the partial-completion test, which is what that test was
    /// wrongly assumed to cover.
    #[test]
    fn a_partial_non_completion_does_not_report_a_length_to_skip() {
        let bytes = flip_event(DRM_EVENT_VBLANK_KIND, 32, 0x1111, 1, 29);
        assert_eq!(parse_drm_event(bytes.get(..20).unwrap_or_default()), None);
    }

    /// A length that does not cover its own header would advance the cursor by
    /// zero and spin forever. Refused rather than trusted.
    #[test]
    fn an_event_shorter_than_its_header_is_refused() {
        for absurd in [0u32, 1, 7] {
            let bytes = flip_event(DRM_EVENT_FLIP_COMPLETE, absurd, 7, 1, 29);
            assert_eq!(
                parse_drm_event(&bytes),
                None,
                "length {absurd} was accepted"
            );
        }
    }

    /// One read can deliver several events, and the completion may be behind
    /// something else. Consuming by declared length is what finds it.
    #[test]
    fn a_completion_behind_another_event_is_still_found() {
        let mut stream = flip_event(DRM_EVENT_VBLANK_KIND, 32, 0x1111, 1, 29);
        stream.extend(flip_event(DRM_EVENT_FLIP_COMPLETE, 32, 0x2222, 2, 29));
        let (first, none) = parse_drm_event(&stream).expect("the vblank");
        assert_eq!((first, none), (32, None));
        let (_, completion) = parse_drm_event(stream.get(first..).unwrap_or_default())
            .expect("the completion behind it");
        assert_eq!(completion.map(|c| c.user_data), Some(0x2222));
    }

    /// `DRM_EVENT_VBLANK`, named here rather than in the production roster:
    /// this crate never asks for one, and the parser's job is only to step
    /// over it.
    const DRM_EVENT_VBLANK_KIND: u32 = 0x01;

    #[test]
    fn a_drm_request_is_rostered_and_an_unrostered_one_is_refused() {
        for request in [
            DRM_IOCTL_VERSION,
            DRM_IOCTL_MODE_GETRESOURCES,
            DRM_IOCTL_MODE_GETENCODER,
            DRM_IOCTL_MODE_GETCONNECTOR,
            DRM_IOCTL_DROP_MASTER,
            DRM_IOCTL_MODE_CREATE_DUMB,
            DRM_IOCTL_MODE_MAP_DUMB,
            DRM_IOCTL_MODE_DESTROY_DUMB,
            DRM_IOCTL_SET_MASTER,
            DRM_IOCTL_MODE_GETCRTC,
            DRM_IOCTL_MODE_RMFB,
            DRM_IOCTL_MODE_ADDFB2,
            DRM_IOCTL_MODE_ATOMIC,
            DRM_IOCTL_MODE_CREATEPROPBLOB,
            DRM_IOCTL_MODE_DESTROYPROPBLOB,
            DRM_IOCTL_SET_CLIENT_CAP,
            DRM_IOCTL_MODE_GETPROPERTY,
            DRM_IOCTL_MODE_GETPROPBLOB,
            DRM_IOCTL_MODE_GETPLANERESOURCES,
            DRM_IOCTL_MODE_GETPLANE,
            DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
            DRM_IOCTL_GET_CAP,
            DRM_IOCTL_AMDGPU_CTX,
            DRM_IOCTL_AMDGPU_GEM_CREATE,
            DRM_IOCTL_GEM_CLOSE,
            DRM_IOCTL_PRIME_HANDLE_TO_FD,
            DRM_IOCTL_AMDGPU_INFO,
            DRM_IOCTL_AMDGPU_GEM_MMAP,
            DRM_IOCTL_AMDGPU_GEM_VA,
            DRM_IOCTL_AMDGPU_CS,
            DRM_IOCTL_AMDGPU_WAIT_CS,
        ] {
            let error = drm_ioctl(-1, request, 0, "pinned").unwrap_err();
            assert!(error.contains("invalid descriptor -1"), "{error}");
        }
        // Not ours: `MODE_SETPLANE`, which overlay placement would add by
        // amendment, and the legacy `MODE_SETCRTC`, `MODE_PAGE_FLIP`,
        // `MODE_CURSOR` and `MODE_CURSOR2`, none of which td issues. A
        // request named absent after it is admitted asserts nothing while
        // still passing.
        for (request, spelled) in [
            (0xc030_64b7usize, "0xc03064b7"),
            (0xc068_64a2usize, "0xc06864a2"),
            (0xc018_64b0usize, "0xc01864b0"),
            (0xc01c_64a3usize, "0xc01c64a3"),
            (0xc024_64bbusize, "0xc02464bb"),
        ] {
            let error = drm_ioctl(0, request, 0, "absent").unwrap_err();
            assert!(
                error.contains(&format!("refusing unreviewed ioctl request {spelled}")),
                "{error}"
            );
        }
    }

    /// `_IOC` packs the argument's SIZE into bits 16..30, and the kernel copies
    /// exactly that many bytes to and from the pointer it is given. A Rust
    /// struct that drifts from the request it is issued with is therefore an
    /// out-of-bounds kernel write through code the compiler reads as safe —
    /// the `EVIOCGABS`/`ABSINFO_WORDS` pairing, generalised to four requests.
    #[test]
    fn the_drm_requests_encode_the_structs_they_carry() {
        fn argument_size(request: usize) -> usize {
            (request >> 16) & 0x3fff
        }
        assert_eq!(
            argument_size(DRM_IOCTL_VERSION),
            std::mem::size_of::<DrmVersion>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_GETRESOURCES),
            std::mem::size_of::<DrmModeCardRes>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_GETCONNECTOR),
            std::mem::size_of::<DrmModeGetConnector>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_GETENCODER),
            std::mem::size_of::<DrmModeGetEncoder>()
        );
        // The dumb trio, which ALLOCATES. The stakes are the same and the
        // consequence is more direct: `CREATE_DUMB` is copied back out, so a
        // request understating its struct leaves `size` and `pitch` unwritten
        // and the caller maps a buffer against numbers the kernel never set.
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_CREATE_DUMB),
            std::mem::size_of::<DrmModeCreateDumb>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_MAP_DUMB),
            std::mem::size_of::<DrmModeMapDumb>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_DESTROY_DUMB),
            std::mem::size_of::<DrmModeDestroyDumb>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_GETCRTC),
            std::mem::size_of::<DrmModeCrtc>()
        );
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_ADDFB2),
            std::mem::size_of::<DrmModeFbCmd2>()
        );
        // `RMFB` carries a bare `unsigned int`, not a struct.
        assert_eq!(
            argument_size(DRM_IOCTL_MODE_RMFB),
            std::mem::size_of::<u32>()
        );
        for (request, size) in [
            (DRM_IOCTL_MODE_ATOMIC, std::mem::size_of::<DrmModeAtomic>()),
            (
                DRM_IOCTL_MODE_CREATEPROPBLOB,
                std::mem::size_of::<DrmModeCreateBlob>(),
            ),
            (
                DRM_IOCTL_MODE_DESTROYPROPBLOB,
                std::mem::size_of::<DrmModeDestroyBlob>(),
            ),
            (
                DRM_IOCTL_SET_CLIENT_CAP,
                std::mem::size_of::<DrmSetClientCap>(),
            ),
            (
                DRM_IOCTL_MODE_GETPLANERESOURCES,
                std::mem::size_of::<DrmModeGetPlaneRes>(),
            ),
            (
                DRM_IOCTL_MODE_GETPLANE,
                std::mem::size_of::<DrmModeGetPlane>(),
            ),
            (
                DRM_IOCTL_MODE_OBJ_GETPROPERTIES,
                std::mem::size_of::<DrmModeObjGetProperties>(),
            ),
            (
                DRM_IOCTL_MODE_GETPROPERTY,
                std::mem::size_of::<DrmModeGetProperty>(),
            ),
            (
                DRM_IOCTL_MODE_GETPROPBLOB,
                std::mem::size_of::<DrmModeGetBlob>(),
            ),
            (DRM_IOCTL_GET_CAP, std::mem::size_of::<DrmGetCap>()),
            (DRM_IOCTL_AMDGPU_CTX, std::mem::size_of::<DrmAmdgpuCtx>()),
            (DRM_IOCTL_AMDGPU_GEM_CREATE, std::mem::size_of::<[u64; 4]>()),
            (DRM_IOCTL_GEM_CLOSE, std::mem::size_of::<[u32; 2]>()),
            (
                DRM_IOCTL_PRIME_HANDLE_TO_FD,
                std::mem::size_of::<[u32; 3]>(),
            ),
            (DRM_IOCTL_AMDGPU_INFO, std::mem::size_of::<[u64; 4]>()),
            (DRM_IOCTL_AMDGPU_GEM_MMAP, std::mem::size_of::<[u64; 1]>()),
            (DRM_IOCTL_AMDGPU_GEM_VA, std::mem::size_of::<[u64; 8]>()),
            (DRM_IOCTL_AMDGPU_CS, std::mem::size_of::<[u64; 3]>()),
            (DRM_IOCTL_AMDGPU_WAIT_CS, std::mem::size_of::<[u64; 4]>()),
        ] {
            assert_eq!(argument_size(request), size, "{request:#x}");
        }
        // `SET_MASTER` is a `DRM_IO`: no argument at all, so no size field.
        assert_eq!(argument_size(DRM_IOCTL_SET_MASTER), 0);
    }

    /// The kernel's own byte counts for Linux 7.3.11 on x86-64, written out
    /// rather than derived from the request numbers.
    ///
    /// Deriving them would make the test above tautological: both sides would
    /// move together and a struct that gained a field would still agree with
    /// itself. `DrmModeInfo` is here for a reason the request numbers cannot
    /// state at all — it is never an ioctl argument, it is the ELEMENT of the
    /// array `modes_ptr` points at, so its size is the kernel's copy STRIDE.
    /// A drift there walks a 68-byte record across a differently-sized slot
    /// and reports timings assembled from two modes.
    #[test]
    fn the_drm_structs_are_the_kernels_own_sizes() {
        assert_eq!(std::mem::size_of::<DrmAmdgpuCtx>(), 16);
        assert_eq!(std::mem::size_of::<DrmVersion>(), 64);
        assert_eq!(std::mem::size_of::<DrmModeCardRes>(), 64);
        assert_eq!(std::mem::size_of::<DrmModeGetConnector>(), 80);
        assert_eq!(std::mem::size_of::<DrmModeGetEncoder>(), 20);
        assert_eq!(std::mem::size_of::<DrmModeInfo>(), 68);
        assert_eq!(std::mem::align_of::<DrmModeInfo>(), 4);
        // Six `__u32` then a `__u64`: 24 bytes of words, already 8-aligned, so
        // 32 with no padding between them.
        // 104 each, and for different reasons. `drm_mode_crtc` embeds a whole
        // 68-byte modeinfo after 36 bytes of ids; `drm_mode_fb_cmd2` reaches
        // 104 only because its four `__u64` modifiers force 4 bytes of padding
        // after the twelve `__u32`s of handles, pitches and offsets. Two
        // structs of equal size whose layouts agree nowhere is exactly the
        // case a shared request number would hide.
        assert_eq!(std::mem::size_of::<DrmModeCrtc>(), 104);
        assert_eq!(std::mem::size_of::<DrmModeFbCmd2>(), 104);
        assert_eq!(std::mem::size_of::<DrmModeCreateDumb>(), 32);
        assert_eq!(std::mem::size_of::<DrmModeMapDumb>(), 16);
        assert_eq!(std::mem::size_of::<DrmModeDestroyDumb>(), 4);
        // The plane-discovery structs. Two carry an explicit trailing `pad`
        // that the kernel's sizes include.
        assert_eq!(std::mem::size_of::<DrmSetClientCap>(), 16);
        assert_eq!(std::mem::size_of::<DrmModeGetPlaneRes>(), 16);
        assert_eq!(std::mem::size_of::<DrmModeGetPlane>(), 32);
        assert_eq!(std::mem::size_of::<DrmModeObjGetProperties>(), 32);
        assert_eq!(std::mem::size_of::<DrmModeGetProperty>(), 64);
        assert_eq!(std::mem::size_of::<DrmModeGetBlob>(), 16);
        // The atomic three: two `__u32` and six `__u64`; a `__u64` and two
        // `__u32`; one `__u32`.
        assert_eq!(std::mem::size_of::<DrmModeAtomic>(), 56);
        assert_eq!(std::mem::size_of::<DrmModeCreateBlob>(), 16);
        assert_eq!(std::mem::size_of::<DrmModeDestroyBlob>(), 4);
        // `GET_CAP`: two `__u64`.
        assert_eq!(std::mem::size_of::<DrmGetCap>(), 16);
    }

    #[test]
    fn live_compute_requires_the_validated_ip_ring_and_alignment() {
        let info = |ip, rings, start, size| [0, 0, 0, 0, start, size, rings, ip, 0, 0];
        assert!(compute_supported(info(0x0b0001, 1, 256, 32)));
        assert!(!compute_supported(info(0x0b0501, 1, 256, 32)));
        assert!(!compute_supported(info(0x0b0000, 1, 256, 32)));
        assert!(!compute_supported(info(0x0b0001, 2, 256, 32)));
        assert!(!compute_supported(info(0x0b0001, 1, 0, 32)));
        assert!(!compute_supported(info(0x0b0001, 1, 256, 512)));
        let null = File::open("/dev/null").unwrap();
        assert!(!drm_compute_supported(&null));
        for bytes in [0, 255, 257, 4352] {
            assert!(matches!(
                drm_compute_submit(&null, 1, 2, 3, bytes, [0; 4]),
                Err(DrmFailure::Refused { .. })
            ));
        }
        for (base, size) in [
            (COMPUTE_IB, 4096),
            (COMPUTE_CODE, 4096),
            (COMPUTE_FIRST, 32 << 20),
            (COMPUTE_INPUT, 33 << 20),
        ] {
            assert!(matches!(
                drm_compute_bind(&null, 1, base, size),
                Err(DrmFailure::Refused { .. })
            ));
        }
        assert!(matches!(
            compute_ioctl(&null, DRM_IOCTL_AMDGPU_CS, [0; 2], "bad size"),
            Err(DrmFailure::Refused { .. })
        ));
    }

    #[test]
    fn compute_output_checks_page_size_and_cap_before_the_ioctl() {
        let null = File::open("/dev/null").unwrap();
        for bytes in [0, 4095, 4097, 64 * 1024 * 1024 + 4096] {
            assert!(matches!(
                drm_amdgpu_output(&null, bytes),
                Err(DrmFailure::Refused { .. })
            ));
        }
        for bytes in [4096, 64 * 1024 * 1024] {
            assert!(matches!(
                drm_amdgpu_output(&null, bytes),
                Err(DrmFailure::Errno { errno: 25, .. })
            ));
        }
    }

    #[test]
    fn amdgpu_ctx_uses_normal_priority_and_reads_the_selected_union_member() {
        assert_eq!(std::mem::align_of::<DrmAmdgpuCtx>(), 8);
        for (op, request, answer) in [
            (AmdgpuCtx::Allocate, [1, 0, 0, 0], 32),
            (AmdgpuCtx::Query(71), [3, 0, 71, 0], 3),
            (AmdgpuCtx::Query2(71), [4, 0, 71, 0], 32),
        ] {
            assert_eq!(op.request().0, request);
            assert_eq!(op.answer(DrmAmdgpuCtx([32, 1, 2, 3])), answer);
        }
    }

    /// `GET_CAP`'s two words, and the capabilities and formats the cursor
    /// plane is read and fed with, from drm.h and drm_fourcc.h.
    #[test]
    fn the_cursor_plane_numbers_are_the_kernels() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(DrmGetCap, capability), 0);
        assert_eq!(offset_of!(DrmGetCap, value), 8);
        assert_eq!((DRM_CAP_CURSOR_WIDTH, DRM_CAP_CURSOR_HEIGHT), (8, 9));
        assert_eq!(&DRM_FORMAT_XRGB8888.to_le_bytes(), b"XR24");
        assert_eq!(&DRM_FORMAT_ARGB8888.to_le_bytes(), b"AR24");
    }

    /// `GET_CAP` reaches the kernel: on a file that is not a card the answer
    /// is `ENOTTY`, never the allow-list's refusal; and a framebuffer of
    /// either format is asked of the kernel, not refused before it.
    #[test]
    fn the_cursor_plane_wrappers_reach_the_kernel() {
        let null = File::open("/dev/null").unwrap();
        assert_eq!(
            drm_cursor_cap(&null, CursorCap::Width),
            Err(DrmFailure::Errno {
                operation: "GET_CAP",
                errno: 25,
            })
        );
        for format in [FbFormat::Xrgb8888, FbFormat::Argb8888] {
            let error = drm_add_fb(&null, format, (64, 64), 256, 1).unwrap_err();
            assert!(error.contains("DRM_IOCTL_MODE_ADDFB2"), "{error}");
            assert!(!error.contains("refusing"), "{error}");
        }
    }

    /// Field ORDER, which sizes cannot see: swapping two `u32`s keeps a
    /// struct's size and hands the kernel a plane id as a count. Offsets are
    /// `include/uapi/drm/drm.h` and `drm_mode.h` at the 7.3.11 pin.
    #[test]
    fn the_plane_discovery_structs_lay_out_as_the_kernels() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(DrmSetClientCap, capability), 0);
        assert_eq!(offset_of!(DrmSetClientCap, value), 8);
        assert_eq!(offset_of!(DrmModeGetPlaneRes, plane_id_ptr), 0);
        assert_eq!(offset_of!(DrmModeGetPlaneRes, count_planes), 8);
        assert_eq!(offset_of!(DrmModeGetPlane, plane_id), 0);
        assert_eq!(offset_of!(DrmModeGetPlane, crtc_id), 4);
        assert_eq!(offset_of!(DrmModeGetPlane, fb_id), 8);
        assert_eq!(offset_of!(DrmModeGetPlane, possible_crtcs), 12);
        assert_eq!(offset_of!(DrmModeGetPlane, gamma_size), 16);
        assert_eq!(offset_of!(DrmModeGetPlane, count_format_types), 20);
        assert_eq!(offset_of!(DrmModeGetPlane, format_type_ptr), 24);
        assert_eq!(offset_of!(DrmModeObjGetProperties, props_ptr), 0);
        assert_eq!(offset_of!(DrmModeObjGetProperties, prop_values_ptr), 8);
        assert_eq!(offset_of!(DrmModeObjGetProperties, count_props), 16);
        assert_eq!(offset_of!(DrmModeObjGetProperties, obj_id), 20);
        assert_eq!(offset_of!(DrmModeObjGetProperties, obj_type), 24);
        assert_eq!(offset_of!(DrmModeGetProperty, values_ptr), 0);
        assert_eq!(offset_of!(DrmModeGetProperty, enum_blob_ptr), 8);
        assert_eq!(offset_of!(DrmModeGetProperty, prop_id), 16);
        assert_eq!(offset_of!(DrmModeGetProperty, flags), 20);
        assert_eq!(offset_of!(DrmModeGetProperty, name), 24);
        assert_eq!(offset_of!(DrmModeGetProperty, count_values), 56);
        assert_eq!(offset_of!(DrmModeGetProperty, count_enum_blobs), 60);
        assert_eq!(offset_of!(DrmModeGetBlob, blob_id), 0);
        assert_eq!(offset_of!(DrmModeGetBlob, length), 4);
        assert_eq!(offset_of!(DrmModeGetBlob, data), 8);
    }

    /// The atomic structs at `drm_mode.h`'s offsets: four of the six
    /// `__u64` are pointers or counts the kernel follows, so a swap is a
    /// read through the wrong array.
    #[test]
    fn the_atomic_structs_lay_out_as_the_kernels() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(DrmModeAtomic, flags), 0);
        assert_eq!(offset_of!(DrmModeAtomic, count_objs), 4);
        assert_eq!(offset_of!(DrmModeAtomic, objs_ptr), 8);
        assert_eq!(offset_of!(DrmModeAtomic, count_props_ptr), 16);
        assert_eq!(offset_of!(DrmModeAtomic, props_ptr), 24);
        assert_eq!(offset_of!(DrmModeAtomic, prop_values_ptr), 32);
        assert_eq!(offset_of!(DrmModeAtomic, reserved), 40);
        assert_eq!(offset_of!(DrmModeAtomic, user_data), 48);
        assert_eq!(offset_of!(DrmModeCreateBlob, data), 0);
        assert_eq!(offset_of!(DrmModeCreateBlob, length), 8);
        assert_eq!(offset_of!(DrmModeCreateBlob, blob_id), 12);
        assert_eq!(offset_of!(DrmModeDestroyBlob, blob_id), 0);
        // The flag and capability numbers, from drm_mode.h and drm.h.
        assert_eq!(
            (
                DRM_MODE_PAGE_FLIP_EVENT,
                DRM_MODE_ATOMIC_TEST_ONLY,
                DRM_MODE_ATOMIC_NONBLOCK,
                DRM_MODE_ATOMIC_ALLOW_MODESET
            ),
            (0x01, 0x100, 0x200, 0x400)
        );
        assert_eq!(
            (DRM_CLIENT_CAP_ATOMIC, DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT),
            (3, 6)
        );
        assert_eq!(
            (
                DRM_MODE_OBJECT_CRTC,
                DRM_MODE_OBJECT_CONNECTOR,
                DRM_MODE_OBJECT_PLANE
            ),
            (0xcccc_cccc, 0xc0c0_c0c0, 0xeeee_eeee)
        );
    }

    /// Settings of one object made in a row share its entry, so the counts
    /// always add up to the properties held; another object starts a new
    /// entry; zero ids and settings past the storage are refused without
    /// changing what is held.
    #[test]
    fn an_atomic_request_groups_each_objects_properties() {
        let mut request = AtomicRequest::new();
        request.set(7, 1, 10).unwrap();
        request.set(7, 2, 20).unwrap();
        request.set(9, 1, u64::MAX).unwrap();
        request.set(7, 3, 30).unwrap();
        assert_eq!(
            request.entries().collect::<Vec<_>>(),
            [(7, 1, 10), (7, 2, 20), (9, 1, u64::MAX), (7, 3, 30)]
        );
        assert_eq!(request.counts[..request.object_len], [2, 1, 1]);
        let held = request;
        assert!(request.set(0, 1, 0).is_err());
        assert!(request.set(7, 0, 0).is_err());
        assert_eq!(request, held);

        let mut full = AtomicRequest::new();
        for property in 0..MAX_ATOMIC_PROPERTIES {
            full.set(5, u32::try_from(property).unwrap() + 1, 0)
                .unwrap();
        }
        let before = full;
        assert!(matches!(
            full.set(5, 1, 0),
            Err(DrmFailure::Exceeds { capacity: 128, .. })
        ));
        assert_eq!(full, before);

        let mut objects = AtomicRequest::new();
        for object in 0..MAX_ATOMIC_OBJECTS {
            objects
                .set(u32::try_from(object).unwrap() + 1, 1, 0)
                .unwrap();
        }
        let before = objects;
        assert!(matches!(
            objects.set(1_000, 1, 0),
            Err(DrmFailure::Exceeds { capacity: 32, .. })
        ));
        assert_eq!(objects, before);
    }

    /// Each atomic wrapper reaches the kernel: on a file that is not a card
    /// the answer is `ENOTTY`, never the allow-list's refusal.
    #[test]
    fn the_atomic_wrappers_reach_the_kernel() {
        let null = File::open("/dev/null").unwrap();
        let errno = |operation| DrmFailure::Errno {
            operation,
            errno: 25,
        };
        let mut request = AtomicRequest::new();
        request.set(1, 2, 3).unwrap();
        for mode in [
            AtomicMode::Test,
            AtomicMode::Modeset,
            AtomicMode::Flip { user_data: 2 },
        ] {
            assert_eq!(
                drm_atomic_commit(&null, &mut request, mode),
                Err(errno("ATOMIC"))
            );
        }
        let mode = DrmModeInfo::empty();
        assert_eq!(
            drm_create_mode_blob(&null, &mode),
            Err(errno("CREATEPROPBLOB"))
        );
        assert_eq!(drm_destroy_blob(&null, 1), Err(errno("DESTROYPROPBLOB")));
        assert_eq!(
            drm_set_client_cap(&null, ClientCap::Atomic),
            Err(errno("SET_CLIENT_CAP"))
        );
        let (mut ids, mut values) = ([0u32; 4], [0u64; 4]);
        for object in [
            DrmObject::Crtc(1),
            DrmObject::Connector(1),
            DrmObject::Plane(1),
        ] {
            assert_eq!(
                drm_object_properties(&null, object, &mut ids, &mut values),
                Err(errno("OBJ_GETPROPERTIES"))
            );
        }
    }

    /// The quiet loop reaches the same allow-list as `drm_ioctl`: a bad
    /// descriptor and an unrostered request are both refused, and a rostered
    /// request on a non-DRM file reports its errno rather than a string.
    #[test]
    fn the_quiet_loop_shares_the_allow_list_and_reports_errno() {
        assert_eq!(
            drm_ioctl_quiet(-1, DRM_IOCTL_MODE_GETPLANE, 0, "GETPLANE"),
            Err(DrmFailure::Refused {
                operation: "GETPLANE"
            })
        );
        assert_eq!(
            drm_ioctl_quiet(0, 0xc030_64b7, 0, "SETPLANE"),
            Err(DrmFailure::Refused {
                operation: "SETPLANE"
            })
        );
        let null = File::open("/dev/null").unwrap();
        let mut formats = [0u32; 4];
        assert_eq!(
            drm_plane(&null, 1, &mut formats),
            Err(DrmFailure::Errno {
                operation: "GETPLANE",
                errno: 25
            })
        );
    }

    /// The kernel NUL-pads a property name; a prefix or a longer name must
    /// not match.
    #[test]
    fn a_property_matches_only_its_whole_name() {
        let mut name = [0u8; DRM_PROP_NAME_LEN];
        name.get_mut(..4)
            .unwrap_or_default()
            .copy_from_slice(b"zpos");
        let property = DrmProperty {
            flags: DRM_MODE_PROP_RANGE,
            name,
            value_count: 2,
        };
        assert!(property.is_named("zpos"));
        assert!(!property.is_named("zpo"));
        assert!(!property.is_named("zposx"));
        let full = DrmProperty {
            name: [b'a'; DRM_PROP_NAME_LEN],
            ..property
        };
        assert!(full.is_named(&"a".repeat(DRM_PROP_NAME_LEN)));
    }

    /// A count past the caller's storage is refused with both numbers, never
    /// truncated, and the report has no whitespace for the boot marker.
    #[test]
    fn a_count_past_the_storage_is_refused_without_whitespace() {
        assert_eq!(fits(3, 4, "probe"), Ok(3));
        assert_eq!(fits(4, 4, "probe"), Ok(4));
        let error = fits(5, 4, "probe").unwrap_err();
        assert_eq!(
            error,
            DrmFailure::Exceeds {
                operation: "probe",
                reported: 5,
                capacity: 4
            }
        );
        assert_eq!(error.to_string(), "probe/5>4");
        for failure in [
            DrmFailure::Errno {
                operation: "GETPLANE",
                errno: 22,
            },
            DrmFailure::Refused {
                operation: "GETPLANE",
            },
            DrmFailure::Interrupted {
                operation: "GETPLANE",
            },
        ] {
            assert!(!failure.to_string().contains(char::is_whitespace));
        }
    }

    /// An empty list offers the kernel no pointer at all rather than a
    /// dangling-but-aligned one, which is what `Vec::as_mut_ptr` answers for a
    /// zero-length allocation.
    #[test]
    fn an_empty_object_list_is_offered_as_a_null_pointer() {
        let mut none: Vec<u32> = Vec::new();
        assert_eq!(address_of(&mut none), 0);
        let mut some = vec![0u32; 2];
        assert_ne!(address_of(&mut some), 0);
    }

    /// A count is read from the device and then used as an allocation length.
    #[test]
    fn an_implausible_object_count_is_refused_before_it_is_allocated_from() {
        let error = drm_count(MAX_DRM_OBJECTS + 1, MAX_DRM_OBJECTS, "connectors").unwrap_err();
        assert!(error.contains("past the 64"), "{error}");
        assert_eq!(drm_count(3, MAX_DRM_OBJECTS, "connectors"), Ok(3));
        assert_eq!(drm_count(0, MAX_DRM_OBJECTS, "connectors"), Ok(0));
    }

    /// The words this reads are adjacent and the same type, so nothing about
    /// a wrong index is observable at runtime: it is a well-formed position,
    /// range or scale that puts every report somewhere else on the screen.
    #[test]
    fn an_absinfo_reads_its_place_range_and_resolution_from_their_own_words() {
        assert_eq!(
            absinfo([11, 22, 33, 44, 55, 66]),
            AbsInfo {
                value: 11,
                minimum: 22,
                maximum: 33,
                resolution: 66
            }
        );
        assert_eq!(std::mem::size_of::<[i32; ABSINFO_WORDS]>(), 24);
        // The size field of an evdev request number IS that length, so the two
        // pins agree or the kernel and this buffer disagree about the copy.
        for request in [EVIOCGABS_X, EVIOCGABS_Y] {
            assert_eq!((request >> 16) & 0x3fff, ABSINFO_WORDS * 4);
        }
        assert_eq!(AbsAxis::X.request().0, EVIOCGABS_X);
        assert_eq!(AbsAxis::Y.request().0, EVIOCGABS_Y);
    }

    /// Issued for real, against a descriptor that is not an evdev device: the
    /// gate has no absolute pointer, and every assertion above is about source
    /// text that a wrapper returning a plausible range would satisfy too.
    #[test]
    fn the_absinfo_wrapper_reaches_the_kernel() {
        let file = File::open("/dev/null").unwrap();
        let error = absolute_info(&file, AbsAxis::X).unwrap_err();
        assert!(
            error.contains("EVIOCGABS(ABS_X)"),
            "the failure is not the wrapper's: {error}"
        );
        // The entry point's own refusal names the operation too, so without
        // this the test would pass just as well with the request struck off
        // the roster and no syscall issued at all.
        assert!(
            !error.contains("refusing"),
            "the request never reached the kernel: {error}"
        );
    }

    /// The format table holds what it was given and no descriptor can change
    /// it: not by writing, growing or shrinking, and not through a writable
    /// reopen, which a client could make of any memfd it was sent.
    #[test]
    fn a_format_table_is_sealed_against_every_change() {
        let table = sealed_table(&[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(table.metadata().unwrap().len(), 8);
        let mut back = [0u8; 8];
        table.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(back, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(table.write_all_at(&[9], 0).is_err(), "wrote");
        assert!(table.set_len(9).is_err(), "grew");
        assert!(table.set_len(7).is_err(), "shrank");
        let reopened = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!("/proc/self/fd/{}", table.as_raw_fd()))
            .unwrap();
        assert!(reopened.write_all_at(&[9], 0).is_err(), "wrote by reopen");
        assert!(reopened.set_len(0).is_err(), "truncated by reopen");
        table.read_exact_at(&mut back, 0).unwrap();
        assert_eq!(back, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    /// Nothing a host test can open is a dma-buf: a memfd, a regular file, a
    /// pipe and a device node are each refused. A real dma-buf's admission
    /// needs a boot check that has one.
    #[test]
    fn only_a_dma_buf_is_a_dma_buf() {
        let memfd = sealed_memfd(16).unwrap();
        assert!(!is_dma_buf(&memfd));
        let table = sealed_table(&[0; 16]).unwrap();
        assert!(!is_dma_buf(&table));
        let dir = crate::temp_dir::TempDir::new("td-compositor-not-dmabuf").unwrap();
        let path = dir.path().join("plane");
        fs::write(&path, [0u8; 16]).unwrap();
        assert!(!is_dma_buf(&File::open(&path).unwrap()));
        let (reader, _writer) = std::io::pipe().unwrap();
        assert!(!is_dma_buf(&reader));
        assert!(!is_dma_buf(&File::open("/dev/null").unwrap()));
        // The filesystem a regular file is on answers through the same
        // call, so the refusal above is the type, not a failed syscall.
        assert!(fstatfs(&File::open(&path).unwrap()).is_some());
    }
}
