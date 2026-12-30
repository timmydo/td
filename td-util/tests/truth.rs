#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::process::Command;
use td_fs::TempDir;

#[test]
fn true_is_silent_except_for_a_single_help_or_version_operand() {
    let root = TempDir::new("true-dispatch").unwrap();
    let executable = env!("CARGO_BIN_EXE_td-util");
    let link = root.join("true");
    symlink(executable, &link).unwrap();
    let help = OsStr::new("--help");
    let version = OsStr::new("--version");
    let extra = OsStr::new("more");
    let cases: &[(&[&OsStr], &[u8])] = &[
        (&[], b""),
        (&[help], b"Usage: true [ARG...]\nExit with status zero.\n"),
        (&[version], b"true (td-util) 0.1.0\n"),
        (&[OsStr::new("--unknown")], b""),
        (&[extra], b""),
        (&[help, extra], b""),
        (&[extra, version], b""),
        (&[version, help], b""),
        (&[OsStr::from_bytes(b"\xff")], b""),
    ];
    for &(args, expected) in cases {
        let mut explicit = Command::new(executable);
        explicit.arg("true");
        for mut cmd in [explicit, Command::new(&link)] {
            let out = cmd.args(args).output().unwrap();
            assert_eq!(out.status.code(), Some(0), "{cmd:?}: {out:?}");
            assert!(out.stderr.is_empty(), "{cmd:?}: {out:?}");
            assert_eq!(out.stdout, expected, "{cmd:?}");
        }
    }
}
