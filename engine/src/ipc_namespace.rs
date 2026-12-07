//! IPC isolation selected only from a fresh PID-namespace procfs.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

// Linux counts the terminating NUL in its 4096-byte pathname limit.
const PATH_BYTES: usize = 4095;
const FILESYSTEM_BYTES: usize = 65536;

fn proc_entry<'a>(storage: &'a mut [u8], root: &Path, suffix: &[u8]) -> io::Result<&'a Path> {
    let prefix = root.as_os_str().as_bytes();
    let len = prefix.len().saturating_add(suffix.len());
    let bytes = storage.get_mut(..len).ok_or_else(|| {
        io::Error::from_raw_os_error(36) // ENAMETOOLONG on Linux
    })?;
    let (head, tail) = bytes.split_at_mut(prefix.len());
    head.copy_from_slice(prefix);
    tail.copy_from_slice(suffix);
    Ok(Path::new(OsStr::from_bytes(bytes)))
}

/// Call before executing a workload, while its launcher can still unshare.
pub fn isolate(fresh_proc: &Path, unshare: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut path = [0; PATH_BYTES];
    let namespace = proc_entry(&mut path, fresh_proc, b"/self/ns/ipc")?;
    match fs::read_link(namespace) {
        Ok(before) => {
            unshare()?;
            if fs::read_link(namespace)? == before {
                return Err(io::Error::other("IPC namespace did not change"));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            require_no_ipc_facilities(&mut path, fresh_proc)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn require_no_ipc_facilities(path: &mut [u8], fresh_proc: &Path) -> io::Result<()> {
    for suffix in [b"/sysvipc".as_slice(), b"/sys/fs/mqueue"] {
        match fs::symlink_metadata(proc_entry(path, fresh_proc, suffix)?) {
            Ok(_) => {
                return Err(io::Error::other(
                    "kernel exposes IPC facilities without an IPC namespace",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    check_filesystems(fs::File::open(proc_entry(
        path,
        fresh_proc,
        b"/filesystems",
    )?)?)
}

// Keep the fallback inventory off the ordinary namespace path's stack frame.
#[inline(never)]
fn check_filesystems(mut file: fs::File) -> io::Result<()> {
    let mut bytes = [0; FILESYSTEM_BYTES + 1];
    let mut used = 0;
    while let Some(space) = bytes.get_mut(used..).filter(|s| !s.is_empty()) {
        match file.read(space) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    if used > FILESYSTEM_BYTES {
        return Err(io::Error::other("kernel filesystem list exceeds 64 KiB"));
    }
    let text = bytes.get(..used).ok_or(io::ErrorKind::InvalidData)?;
    let filesystems = std::str::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut has_proc = false;
    for line in filesystems.lines() {
        let mut words = line.split_whitespace();
        let first = words
            .next()
            .ok_or_else(|| io::Error::other("empty kernel filesystem row"))?;
        let kind = if first == "nodev" {
            words
                .next()
                .ok_or_else(|| io::Error::other("incomplete kernel filesystem row"))?
        } else {
            first
        };
        if words.next().is_some() {
            return Err(io::Error::other("malformed kernel filesystem row"));
        }
        if kind == "mqueue" {
            return Err(io::Error::other(
                "kernel exposes POSIX message queues without an IPC namespace",
            ));
        }
        has_proc |= kind == "proc";
    }
    if !has_proc {
        return Err(io::Error::other(
            "kernel filesystem list does not identify procfs",
        ));
    }
    Ok(())
}
