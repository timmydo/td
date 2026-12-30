#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/stat")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

#[test]
fn boot_identity_uses_the_symlink_inode_and_nanosecond_ctime() {
    let d = TempDir::new("stat-identity").unwrap();
    fs::write(d.join("shell"), b"data").unwrap();
    symlink("shell", d.join("sh")).unwrap();
    let m = fs::symlink_metadata(d.join("sh")).unwrap();
    assert_eq!(
        ok(&d, &["-c", "%d %i %.9Z", "sh"]),
        format!(
            "{} {} {}.{:09}\n",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec()
        )
        .as_bytes()
    );
    let target = fs::metadata(d.join("shell")).unwrap();
    assert_eq!(
        ok(&d, &["-L", "-c", "%d:%i %u %s", "sh"]),
        format!("{}:{} {} 4\n", target.dev(), target.ino(), target.uid()).as_bytes()
    );
}

#[test]
fn builder_and_forge_get_numeric_free_and_total_blocks_with_the_same_unit() {
    let d = TempDir::new("stat-space").unwrap();
    let blocks = |format: &str| {
        let out = ok(&d, &["-f", "-c", format, "--", "."]);
        let mut fields = std::str::from_utf8(&out).unwrap().split_whitespace();
        let n = fields.next().unwrap().parse::<u64>().unwrap();
        let size = fields.next().unwrap().parse::<u64>().unwrap();
        assert!(size > 0 && fields.next().is_none());
        (n, size)
    };
    let (available, unit) = blocks("%a %S");
    let (total, total_unit) = blocks("%b %S");
    assert!(total > 0 && available <= total);
    assert_eq!(unit, total_unit);
}

#[test]
fn devbox_device_probe_formats_the_device_number_and_owner() {
    let d = TempDir::new("stat-device").unwrap();
    // The devbox probes /dev/kvm. Every Linux test root has /dev/null.
    let m = fs::metadata("/dev/null").unwrap();
    let expected = format!(
        "character special file 1:3 {}:{} {:o}\n",
        m.uid(),
        m.gid(),
        m.mode() & 0o7777
    );
    assert_eq!(
        ok(&d, &["-c", "%F %t:%T %u:%g %a", "/dev/null"]),
        expected.as_bytes()
    );
}

#[test]
fn names_and_numeric_ids_agree_with_the_same_file_in_a_long_listing() {
    let d = TempDir::new("stat-names").unwrap();
    fs::write(d.join("file"), []).unwrap();
    let listing = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .current_dir(&*d)
        .args(["-l", "file"])
        .output()
        .unwrap();
    assert!(listing.status.success());
    let mut columns = listing
        .stdout
        .split(u8::is_ascii_whitespace)
        .filter(|s| !s.is_empty());
    let user = columns.nth(2).unwrap();
    let group = columns.next().unwrap();
    let m = fs::metadata(d.join("file")).unwrap();
    let ids = format!(" {}:{}\n", m.uid(), m.gid());
    assert_eq!(
        ok(&d, &["-c", "%U:%G %u:%g", "file"]),
        [user, b":", group, ids.as_bytes()].concat()
    );
}

#[test]
fn stat_resolves_the_user_and_group_of_a_pty_separately() {
    use std::os::fd::AsRawFd;
    let d = TempDir::new("stat-owners").unwrap();
    let pty = td_pty::Pty::open().unwrap();
    let file = pty.peer().unwrap();
    let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
    let name = path.to_str().unwrap();
    let ls = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ls")
        .args(["-l", name])
        .output()
        .unwrap();
    assert!(ls.status.success(), "{ls:?}");
    let mut cols = ls
        .stdout
        .split(u8::is_ascii_whitespace)
        .filter(|s| !s.is_empty());
    let owner = cols.nth(2).unwrap();
    let group = cols.next().unwrap();
    assert_eq!(
        ok(&d, &["-c", "%U:%G %G:%U", name]),
        [owner, b":", group, b" ", group, b":", owner, b"\n"].concat()
    );
}

#[test]
fn bad_formats_write_nothing_and_are_reported_once() {
    let d = TempDir::new("stat-format").unwrap();
    for (option, fmt) in [
        ("-c", "size=%Q"),
        ("-fc", "bad=%U"),
        ("-c", "%.9x"),
        ("-c", "tail%"),
    ] {
        let out = run(&d, &[option, fmt, ".", "."]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty(), "{out:?}");
        assert_eq!(out.stderr.iter().filter(|&&b| b == b'\n').count(), 1);
    }
    let out = run(&d, &["-c", "%%U %n", "missing", "."]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"%U .\n");
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing"));
}

#[test]
fn closed_pipe_ends_output_without_reporting_later_operands() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let d = TempDir::new("stat-pipe").unwrap();
    for opt in ["-c", "-fc"] {
        let (tx, rx) = UnixStream::pair().unwrap();
        drop(rx);
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg0("/bin/stat")
            .current_dir(&*d)
            .args([opt, "%n", ".", "missing"])
            .stdout(OwnedFd::from(tx))
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}
