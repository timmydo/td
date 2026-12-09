//! The btrfs no-copy-on-write flag (DESIGN.md §3; UNSAFE.md, td-db-server), this
//! crate's one raw boundary: one private syscall instruction reaching
//! `fstatfs` and `ioctl` pinned to `FS_IOC_GETFLAGS` and
//! `FS_IOC_SETFLAGS`, each on a borrowed `File`, the set only adding
//! `FS_NOCOW_FL` to the flags read. `crate::file` is the
//! only caller; no request, pointer or raw descriptor is a parameter.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("td-db-server requires Linux x86-64");

const FSTATFS: usize = 138;
const IOCTL: usize = 16;
const FS_IOC_GETFLAGS: usize = 0x8008_6601;
const FS_IOC_SETFLAGS: usize = 0x4008_6602;
/// Linux x86-64 `struct statfs`: fifteen words, `f_type` the first.
const STATFS_WORDS: usize = 15;
pub(crate) const BTRFS_SUPER_MAGIC: u64 = 0x9123_683e;
pub(crate) const FS_NOCOW_FL: u32 = 0x0080_0000;
const _: () = assert!(std::mem::size_of::<[u64; STATFS_WORDS]>() == 120);
const _: () = assert!(std::mem::size_of::<u32>() == 4);

#[allow(unsafe_code)]
fn syscall3(number: usize, first: usize, second: usize, third: usize) -> isize {
    let result: isize;
    // SAFETY: `number` is one of the two constants above, `first` a
    // descriptor a live `File` the caller borrows holds, and the pointer
    // argument names storage on the caller's frame of exactly the size
    // the request reads or writes; the kernel keeps no pointer.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") first,
            in("rsi") second,
            in("rdx") third,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    result
}

fn done(result: isize) -> io::Result<()> {
    match result {
        0 => Ok(()),
        r if r < 0 => Err(io::Error::from_raw_os_error(
            i32::try_from(-r).unwrap_or(i32::MAX),
        )),
        _ => Err(io::Error::other("unexpected syscall result")),
    }
}

fn descriptor(file: &File) -> usize {
    file.as_raw_fd() as usize
}

/// `statfs.f_type` of the filesystem holding `file`.
pub(crate) fn fs_type(file: &File) -> io::Result<u64> {
    let mut words = [0_u64; STATFS_WORDS];
    done(syscall3(
        FSTATFS,
        descriptor(file),
        words.as_mut_ptr() as usize,
        0,
    ))?;
    let [f_type, ..] = words;
    Ok(f_type)
}

/// `file`'s inode flags: `FS_IOC_GETFLAGS`, an `int` the kernel writes.
pub(crate) fn flags(file: &File) -> io::Result<u32> {
    let mut flags = 0_u32;
    done(syscall3(
        IOCTL,
        descriptor(file),
        FS_IOC_GETFLAGS,
        (&mut flags as *mut u32) as usize,
    ))?;
    Ok(flags)
}

/// Add `FS_NOCOW_FL` to `file`'s flags, the one bit this boundary can
/// set: read them, `FS_IOC_SETFLAGS` them with the bit, and read them
/// again, which are returned. No caller names another flag. A failure
/// names the request that failed.
pub(crate) fn add_nocow(file: &File) -> Result<u32, (&'static str, io::Error)> {
    let read = |e| ("FS_IOC_GETFLAGS", e);
    let current = flags(file).map_err(read)?;
    let next = current | FS_NOCOW_FL;
    done(syscall3(
        IOCTL,
        descriptor(file),
        FS_IOC_SETFLAGS,
        (&next as *const u32) as usize,
    ))
    .map_err(|e| ("FS_IOC_SETFLAGS", e))?;
    flags(file).map_err(read)
}
