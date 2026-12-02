//! Single-threaded child of the live development fixture.
#![deny(unsafe_code)]

use std::fs;
use std::io;

#[path = "../../src/sys.rs"]
#[allow(dead_code)]
mod sys;

// These fixed calls belong only to the live test executable.
#[allow(unsafe_code)]
mod probe_sys {
    use std::ffi::{c_int, c_long};
    use std::io;

    unsafe extern "C" {
        fn unshare(flags: c_int) -> c_int;
        fn syscall(number: c_long, ...) -> c_long;
    }

    pub fn enter_nested_namespace() -> io::Result<()> {
        const NEWUSER_NEWNS: c_int = 0x1000_0000 | 0x0002_0000;
        // No pointer arguments.
        if unsafe { unshare(NEWUSER_NEWNS) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn require_denied_keyctl() {
        // x86-64 keyctl with five zero scalar arguments.
        assert_eq!(
            unsafe { syscall(250, 0usize, 0usize, 0usize, 0usize, 0usize) },
            -1
        );
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(1));
    }

    pub fn require_locked_children() {
        // Request a nonrecursive clone of the fixture. A successful descriptor
        // is an unexpected result and the child exits without using it.
        const AT_FDCWD: c_int = -100;
        const OPEN_TREE_CLONE: c_int = 1;
        let result = unsafe { syscall(428, AT_FDCWD, c"../repository".as_ptr(), OPEN_TREE_CLONE) };
        assert_eq!(result, -1, "open_tree accepted a nonrecursive clone");
        assert!(matches!(
            io::Error::last_os_error().raw_os_error(),
            Some(1 | 22)
        ));
    }
}

fn main() -> io::Result<()> {
    // Confirm both fixture paths exist before interpreting any denied access.
    assert_eq!(fs::read("../repository/config")?, b"protected");
    let resolver = c"/etc/resolv.conf";
    fs::metadata("/etc/resolv.conf")?;
    probe_sys::require_denied_keyctl();

    let status = fs::read_to_string("/proc/self/status")?;
    let effective = |key| -> io::Result<u32> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|ids| ids.split_whitespace().nth(1))
            .and_then(|id| id.parse().ok())
            .ok_or_else(|| io::Error::other("missing effective process identity"))
    };
    let uid = effective("Uid:")?;
    let gid = effective("Gid:")?;
    probe_sys::enter_nested_namespace()?;
    fs::write("/proc/self/setgroups", "deny")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))?;

    let scratch = c"/tmp/nested-mount";
    fs::create_dir("/tmp/nested-mount")?;
    sys::mount(
        Some(c"tmpfs"),
        scratch,
        Some(c"tmpfs"),
        sys::MS_NOSUID | sys::MS_NODEV,
        Some(c"size=4096"),
    )?;
    assert!(fs::OpenOptions::new()
        .write(true)
        .open("/etc/resolv.conf")
        .is_err());
    assert!(sys::mount(None, resolver, None, sys::MS_REMOUNT | sys::MS_BIND, None).is_err());
    assert!(sys::umount_detach(resolver).is_err());
    assert!(sys::umount_detach(c"/etc").is_err());
    sys::umount_detach(scratch)?;
    let denied = sys::mount(Some(c"../repository"), scratch, None, sys::MS_BIND, None)
        .expect_err("bind accepted a nonrecursive clone");
    assert!(matches!(denied.raw_os_error(), Some(1 | 22)), "{denied}");
    probe_sys::require_locked_children();
    Ok(())
}
