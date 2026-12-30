#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/pwd")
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
fn physical_pwd_reports_the_actual_directory() {
    let d = TempDir::new("pwd").unwrap();
    let real = d.join("real dir");
    fs::create_dir(&real).unwrap();
    let via = d.join("logical");
    symlink("real dir", &via).unwrap();
    let expected = real.canonicalize().unwrap();
    assert_eq!(
        ok(&via, &["-P"]),
        [expected.as_os_str().as_bytes(), b"\n"].concat()
    );
    assert!(!run(&via, &["-Z"]).status.success());
}

#[test]
fn logical_pwd_only_honors_a_verified_working_directory() {
    let d = TempDir::new("pwd-logical").unwrap();
    let real = d.join("real");
    fs::create_dir(&real).unwrap();
    let via = d.canonicalize().unwrap().join("alias");
    symlink("real", &via).unwrap();
    for (pwd, expected) in [
        (via.as_path(), via.clone()),
        (d.path(), real.canonicalize().unwrap()),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .current_dir(&real)
            .env("PWD", pwd)
            .args(["pwd", "-L"])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert_eq!(
            out.stdout,
            [expected.as_os_str().as_bytes(), b"\n"].concat()
        );
    }
}
