#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/mknod");
    cmd
}

#[test]
fn mknod_creates_an_unprivileged_fifo_without_device_numbers() {
    let dir = TempDir::new("mknod-pipe").unwrap();
    let out = applet()
        .current_dir(&dir)
        .args(["-m", "600", "pipe", "p"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let m = fs::symlink_metadata(dir.join("pipe")).unwrap();
    assert!(m.file_type().is_fifo());
    assert_eq!(m.mode() & 0o777, 0o600);
    let again = applet()
        .current_dir(&dir)
        .args(["pipe", "p"])
        .output()
        .unwrap();
    assert!(!again.status.success());
}

#[test]
fn mknod_refuses_bad_arity_and_device_numbers_outside_the_kernel_encoding() {
    let dir = TempDir::new("mknod-errors").unwrap();
    for args in [
        &["bad", "p", "1", "2"][..],
        &["bad", "c", "1"],
        &["bad", "b", "4096", "0"],
        &["bad", "c", "0", "1048576"],
        &["-m", "4755", "bad", "p"],
        &["-m", "1755", "bad", "p"],
    ] {
        let out = applet().current_dir(&dir).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}: {out:?}");
        assert!(fs::symlink_metadata(dir.join("bad")).is_err());
    }
}

#[test]
fn fifo_applies_the_mask_only_without_an_explicit_mode() {
    let dir = TempDir::new("mknod-mask").unwrap();
    for (args, expected) in [
        (&["-m", "666", "pipe", "p"][..], 0o666),
        (&["--mode=660", "pipe", "p"], 0o660),
        (&["-m", "u=rw,g=rw,o=", "pipe", "p"], 0o660),
        (&["-m", "u+x", "pipe", "p"], 0o766),
        (&["pipe", "p"], 0o600),
    ] {
        let out = Command::new("/bin/sh")
            .current_dir(&dir)
            .args(["-c", "umask 077; exec \"$@\"", "mknod-test"])
            .arg(env!("CARGO_BIN_EXE_td-util"))
            .arg("mknod")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let path = dir.join("pipe");
        let metadata = path.symlink_metadata().unwrap();
        assert!(metadata.file_type().is_fifo());
        assert_eq!(metadata.mode() & 0o777, expected, "{args:?}");
        fs::remove_file(path).unwrap();
    }
}
