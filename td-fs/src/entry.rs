//! Linux x86-64 file syscalls (UNSAFE.md, td-editor).

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("the editor file syscalls require Linux x86-64");

const SYS_FSTATFS: usize = 138;
const SYS_FLISTXATTR: usize = 196;
const SYS_LINKAT: usize = 265;
const AT_FDCWD: usize = (-100isize) as usize;
const AT_SYMLINK_FOLLOW: usize = 0x400;
const SYS_UTIMENSAT: usize = 280;
const SYS_RENAMEAT2: usize = 316;
const RENAME_NOREPLACE: usize = 1;

#[allow(unsafe_code)]
fn syscall5(number: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let result: isize;
    // SAFETY: private callers keep every named allocation live for the call.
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

fn syscall3(number: usize, a1: usize, a2: usize, a3: usize) -> isize {
    syscall5(number, a1, a2, a3, 0, 0)
}

/// Update selected timestamps through a path, following the final link.
/// With both fields set to NOW the kernel can accept write access alone.
pub fn touch_path(
    path: &std::path::Path,
    reference: Option<&std::fs::Metadata>,
    access: bool,
    modify: bool,
) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    const UTIME_NOW: i64 = (1 << 30) - 1;
    const UTIME_OMIT: i64 = (1 << 30) - 2;

    let bytes = path.as_os_str().as_bytes();
    let mut name = [0u8; 4096];
    if bytes.len() >= name.len() {
        return Err(io::Error::from_raw_os_error(36)); // ENAMETOOLONG
    }
    if bytes.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    name.as_mut_slice().write_all(bytes)?;
    let times = [
        if access {
            reference.map_or([0, UTIME_NOW], |m| [m.atime(), m.atime_nsec()])
        } else {
            [0, UTIME_OMIT]
        },
        if modify {
            reference.map_or([0, UTIME_NOW], |m| [m.mtime(), m.mtime_nsec()])
        } else {
            [0, UTIME_OMIT]
        },
    ];
    result(syscall3(
        SYS_UTIMENSAT,
        AT_FDCWD,
        name.as_ptr() as usize,
        times.as_ptr() as usize,
    ))
    .map(|_| ())
}

/// Move between two borrowed directories with literal basenames, never replacing.
pub fn rename_entry(
    parent: &File,
    from: &std::ffi::OsStr,
    destination: &File,
    to: &std::ffi::OsStr,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let leaf = |name: &std::ffi::OsStr| {
        let bytes = name.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 4096
            || bytes == b"."
            || bytes == b".."
            || bytes.contains(&b'/')
        {
            return Err(io::Error::other("rename requires a literal basename"));
        }
        std::ffi::CString::new(bytes).map_err(|_| io::Error::other("NUL in rename basename"))
    };
    let from = leaf(from)?;
    let to = leaf(to)?;
    result(syscall5(
        SYS_RENAMEAT2,
        parent.as_raw_fd() as usize,
        from.as_ptr() as usize,
        destination.as_raw_fd() as usize,
        to.as_ptr() as usize,
        RENAME_NOREPLACE,
    ))
    .map(|_| ())
}

/// Give an unnamed regular file its first name in a held directory.
/// Resolving the live descriptor through procfs avoids AT_EMPTY_PATH's
/// capability requirement. The new name must be absent, even as a link.
pub fn publish_unnamed(file: &File, parent: &File, name: &std::ffi::OsStr) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || bytes.len() > 255
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 0 {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut source = [0u8; 32];
    write!(
        source.as_mut_slice(),
        "/proc/self/fd/{}\0",
        file.as_raw_fd()
    )?;
    let mut target = [0u8; 256];
    target.as_mut_slice().write_all(bytes)?;
    result(syscall5(
        SYS_LINKAT,
        AT_FDCWD,
        source.as_ptr() as usize,
        parent.as_raw_fd() as usize,
        target.as_ptr() as usize,
        AT_SYMLINK_FOLLOW,
    ))
    .map(|_| ())
}

fn result(value: isize) -> io::Result<usize> {
    if value < 0 {
        return Err(io::Error::from_raw_os_error((-value) as i32));
    }
    Ok(value as usize)
}

/// Query list size only: no caller pointer, name, value or mutation.
pub fn has_attributes(file: &File) -> io::Result<bool> {
    result(syscall3(SYS_FLISTXATTR, file.as_raw_fd() as usize, 0, 0)).map(|size| size != 0)
}

/// A file system's size and what an unprivileged writer has left of it, in
/// bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// The file system holding `file`, asked now.
pub fn space(file: &File) -> io::Result<Space> {
    // Linux x86-64 struct statfs: fifteen words, its tail padding included.
    let mut words = [0u64; 15];
    result(syscall3(
        SYS_FSTATFS,
        file.as_raw_fd() as usize,
        words.as_mut_ptr() as usize,
        0,
    ))?;
    let [_, block, blocks, _, available, _, _, _, _, fragment, ..] = words;
    let unit = if fragment == 0 { block } else { fragment };
    Ok(Space {
        total: blocks.saturating_mul(unit),
        free: available.saturating_mul(unit),
    })
}
