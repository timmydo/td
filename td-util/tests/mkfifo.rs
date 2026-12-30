#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/mkfifo");
    cmd
}

#[test]
fn mkfifo_creates_a_private_pipe_for_the_unprivileged_boot_probe() {
    let d = TempDir::new("mkfifo-mode").unwrap();
    let out = applet()
        .current_dir(&d)
        .args(["-m", "600", "fifo"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let m = fs::symlink_metadata(d.join("fifo")).unwrap();
    assert!(m.file_type().is_fifo());
    assert_eq!(m.mode() & 0o777, 0o600);
    assert!(!applet()
        .current_dir(&d)
        .arg("fifo")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn mkfifo_validates_the_mode_before_creating_pipes_and_honors_double_dash() {
    let d = TempDir::new("mkfifo-options").unwrap();
    let bad = applet()
        .current_dir(&d)
        .args(["-m", "988", "a", "b"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
    let good = applet()
        .current_dir(&d)
        .args(["--", "-pipe", "b"])
        .output()
        .unwrap();
    assert!(good.status.success(), "{good:?}");
    for file in ["-pipe", "b"] {
        assert!(fs::symlink_metadata(d.join(file))
            .unwrap()
            .file_type()
            .is_fifo());
    }
}

fn with_mask(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("/bin/sh")
        .args(["-c", "umask 077; exec \"$@\"", "mkfifo-test"])
        .arg(env!("CARGO_BIN_EXE_td-util"))
        .arg("mkfifo")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn explicit_permissions_override_the_mask_at_creation() {
    let dir = TempDir::new("mkfifo-mask").unwrap();
    for (args, expected) in [
        (&["default"][..], 0o600),
        (&["-m", "666", "octal"], 0o666),
        (&["--mode=660", "long"], 0o660),
        (&["--mode", "0", "none"], 0),
        (&["-m", "a=rw", "symbolic"], 0o666),
        (&["-m", "=rw", "implicit"], 0o600),
        (&["-m", "g-w", "remove"], 0o646),
    ] {
        let result = with_mask(&dir, args);
        assert!(result.status.success(), "{args:?}: {result:?}");
        let file = fs::symlink_metadata(dir.join(args.last().unwrap())).unwrap();
        assert!(file.file_type().is_fifo());
        assert_eq!(file.mode() & 0o7777, expected, "{args:?}");
    }
}

#[test]
fn special_modes_leave_all_operands_untouched() {
    let dir = TempDir::new("mkfifo-special").unwrap();
    for mode in ["1777", "4600", "u+s", "a+t"] {
        let result = with_mask(&dir, &["-m", mode, "one", "two"]);
        assert!(!result.status.success(), "{mode}: {result:?}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }
}
