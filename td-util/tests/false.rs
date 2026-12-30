//! The account shell /bin/false must fail silently even with arbitrary arguments.
#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_td-util");

#[test]
fn silent_failure_through_both_entry_points() {
    let dir = td_fs::TempDir::new("td-util-false").unwrap();
    let path = dir.join("false");
    symlink(BIN, &path).unwrap();
    let mut explicit = Command::new(BIN);
    explicit.arg("false");
    for mut cmd in [Command::new(&path), explicit] {
        let plain = cmd.output().unwrap();
        assert_eq!(plain.status.code(), Some(1), "{plain:?}");
        assert!(plain.stdout.is_empty() && plain.stderr.is_empty());
        let with_operands = cmd
            .arg("--help")
            .arg(OsStr::from_bytes(b"\xff"))
            .output()
            .unwrap();
        assert_eq!(with_operands.status.code(), Some(1), "{with_operands:?}");
        assert!(with_operands.stdout.is_empty() && with_operands.stderr.is_empty());
    }
}

#[test]
fn lone_information_flags_print_without_succeeding() {
    for (flag, expected) in [
        ("--help", "Usage: false [ARG...]\nExit with status one.\n"),
        ("--version", "false (td-util) 0.1.0\n"),
    ] {
        let output = Command::new(BIN).args(["false", flag]).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn help_reports_a_failed_write() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = Command::new(BIN)
        .args(["false", "--help"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.starts_with(b"false: "));
}

#[test]
fn login_shell_name_never_dispatches_an_operand() {
    for args in [&["true"][..], &[], &["--list"], &["-c", "true"]] {
        let result = Command::new(BIN)
            .arg0("-false")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{args:?} {result:?}");
        assert!(result.stdout.is_empty() && result.stderr.is_empty());
    }
}
