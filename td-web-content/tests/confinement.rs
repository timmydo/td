//! Pin the complete reviewed boundary including its only caller.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::{fs, path::Path};

#[test]
fn reviewed_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(!root.join("build.rs").exists());
    let src = root.join("src");
    let audited: &[(&str, u64)] = &[
        ("filter.rs", 0xbfa5a97c10a315e7),
        ("lib.rs", 0xb2f215779f7cefc8),
        ("sys.rs", 0x6d6373e76852eed5),
    ];
    assert_eq!(fs::read_dir(&src).unwrap().count(), audited.len());
    for (file, expected) in audited {
        let path = src.join(file);
        assert!(path.symlink_metadata().unwrap().is_file());
        let hash = fs::read(path)
            .unwrap()
            .into_iter()
            .fold(0xcbf29ce484222325u64, |h, byte| {
                (h ^ u64::from(byte)).wrapping_mul(0x100000001b3)
            });
        assert_eq!(
            hash, *expected,
            "review {file} before updating its fingerprint"
        );
    }
}

#[test]
fn syscall_instruction_and_permissions_are_function_scoped() {
    let raw = include_str!("../src/sys.rs");
    let caller = include_str!("../src/lib.rs");
    let filter = include_str!("../src/filter.rs");
    let permission = "#[allow(unsafe_code)]";
    for (source, count) in [(caller, 0), (filter, 0), (raw, 3)] {
        assert_eq!(source.matches(permission).count(), count);
        for rejected in [
            "#![allow(unsafe_code)",
            "unsafe fn",
            "unsafe impl",
            "unsafe trait",
            "extern ",
            "include!",
            "#[path",
            "cfg_attr",
            "macro_rules!",
        ] {
            assert!(!source.contains(rejected), "unreviewed {rejected}");
        }
        assert_eq!(source.matches("unsafe {").count(), count);
    }
    for site in [
        "fn syscall(",
        "pub(crate) fn prepare(",
        "pub(crate) fn ticket(",
    ] {
        assert!(raw.contains(&format!("{permission}\n{site}")));
    }
    for site in [
        "core::arch::asm!",
        "OwnedFd::from_raw_fd",
        "command.pre_exec(",
    ] {
        assert_eq!(raw.matches(site).count(), 1);
    }
    for rejected in ["pub fn", "pub struct", "#[cfg(test)]"] {
        assert!(!raw.contains(rejected));
    }
    assert!(!filter
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|s| s == "sys"));
    assert_eq!(caller.matches("sys::").count(), 10);
    assert_eq!(caller.matches("sys::protect()?").count(), 2);
    assert!(caller.contains("#![deny(unsafe_code)]"));
    assert!(caller.contains("\nmod sys;"));
    assert!(caller.contains("filter::program(process::id(), sys::install)"));
    assert!(!caller.contains(".kill("));
    assert_eq!(caller.matches("self.descriptor.terminate()").count(), 1);
    assert_eq!(caller.matches("ticket.confirm()").count(), 1);
    assert_eq!(raw.matches("PIDFD_SEND_SIGNAL").count(), 2);
}

#[test]
fn only_pinned_operations_are_issued() {
    let raw = include_str!("../src/sys.rs");
    let constants: &[&str] = &[
        "const READ: usize = 0;",
        "const WRITE: usize = 1;",
        "const PRCTL: usize = 157;",
        "const PR_GET_DUMPABLE: usize = 3;",
        "const PR_SET_DUMPABLE: usize = 4;",
        "const PR_SET_NO_NEW_PRIVS: usize = 38;",
        "const PR_GET_NO_NEW_PRIVS: usize = 39;",
        "const PRLIMIT64: usize = 302;",
        "const RLIMIT_AS: usize = 9;",
        "const LIMIT: u64 = 512 << 20;",
        "const SECCOMP: usize = 317;",
        "const SET_MODE_FILTER: usize = 1;",
        "const PIDFD_SEND_SIGNAL: usize = 424;",
        "const SIGKILL: usize = 9;",
        "const PIDFD_OPEN: usize = 434;",
        "const CLOSE_RANGE: usize = 436;",
        "const CLOEXEC: usize = 4;",
    ];
    assert!(raw
        .lines()
        .filter(|line| line.starts_with("const "))
        .eq(constants.iter().copied()));
    let calls: &[&str] = &[
        "syscall(READ,0,buf.as_mut_ptr()asusize,buf.len(),0)",
        "syscall(WRITE,1,buf.as_ptr()asusize,buf.len(),0)",
        "syscall(PRCTL,PR_SET_DUMPABLE,0,0,0)",
        "syscall(PRCTL,PR_GET_DUMPABLE,0,0,0)",
        "syscall(PRLIMIT64,0,RLIMIT_AS,0,limit.as_mut_ptr()asusize)",
        "syscall(CLOSE_RANGE,3,u32::MAXasusize,CLOEXEC,0)",
        "syscall(PRLIMIT64,0,RLIMIT_AS,bound.as_ptr()asusize,0)",
        "syscall(PRCTL,PR_SET_NO_NEW_PRIVS,1,0,0)",
        "syscall(PRCTL,PR_GET_NO_NEW_PRIVS,0,0,0)",
        "syscall(SECCOMP,SET_MODE_FILTER,0,(&programas*constProgram)asusize,0,)",
        "syscall(PIDFD_OPEN,child.id()asusize,0,0,0)",
        "syscall(PIDFD_SEND_SIGNAL,self.0.as_raw_fd()asusize,SIGKILL,0,0,)",
    ];
    let flat = raw.replace(char::is_whitespace, "");
    assert_eq!(flat.matches("syscall(").count(), calls.len() + 1);
    for call in calls {
        assert_eq!(flat.matches(call).count(), 1, "{call}");
    }
}

#[test]
fn halves_keep_the_original_stream_and_only_the_parent_sets_timeouts() {
    let caller = include_str!("../src/lib.rs");
    for declaration in [
        "pub struct Channel(Reader, Writer);",
        "pub struct Reader(());",
        "pub struct Writer(());",
        "pub fn split(self) -> (Reader, Writer)",
        "impl Read for Reader",
        "impl Write for Writer",
        "endpoint.set_read_timeout(Some(interval))?",
        "endpoint.set_write_timeout(Some(interval))?",
    ] {
        assert_eq!(caller.matches(declaration).count(), 1);
    }
    for forbidden in [
        "Clone",
        "Copy",
        "impl Write for Reader",
        "impl Read for Writer",
    ] {
        assert!(!caller.contains(forbidden));
    }
    assert_eq!(caller.matches("try_clone()").count(), 2);
    assert_eq!(caller.matches("sys::receive(").count(), 1);
    assert_eq!(caller.matches("sys::send(").count(), 1);
    let (_, setup) = caller.split_once("fn confine()").unwrap();
    let (setup, _) = setup.split_once("pub fn enter(").unwrap();
    assert!(!setup.contains("set_read_timeout"));
    assert!(!setup.contains("set_write_timeout"));
    assert_eq!(setup.matches("channel.handshake(").count(), 2);
}
