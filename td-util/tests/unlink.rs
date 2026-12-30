#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/unlink")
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
fn unlink_removes_one_name_and_keeps_the_other_hard_link() {
    let d = TempDir::new("unlink-hard").unwrap();
    fs::write(d.join("source"), b"td").unwrap();
    fs::hard_link(d.join("source"), d.join("extra")).unwrap();
    assert!(!run(&d, &["source", "extra"]).status.success());
    ok(&d, &["extra"]);
    assert!(!d.join("extra").exists());
    assert_eq!(fs::read(d.join("source")).unwrap(), b"td");
    assert!(!run(&d, &["extra"]).status.success());
}

#[test]
fn unlink_handles_dangling_links_but_refuses_directories() {
    let d = TempDir::new("unlink-sym").unwrap();
    symlink("missing", d.join("-link")).unwrap();
    assert!(!run(&d, &["-link"]).status.success());
    assert!(d.join("-link").is_symlink());
    ok(&d, &["--", "-link"]);
    assert!(!d.join("-link").is_symlink());
    fs::create_dir(d.join("empty")).unwrap();
    assert!(!run(&d, &["empty"]).status.success());
    assert!(d.join("empty").is_dir());
}

#[test]
fn unlink_takes_raw_names_and_requires_one_operand() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let d = TempDir::new("unlink-bytes").unwrap();
    let name = OsStr::from_bytes(b"file-\xff");
    fs::write(d.join(name), b"test").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("unlink")
        .arg(name)
        .current_dir(&d)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!d.join(name).exists());
    assert!(!run(&d, &[]).status.success());
    for flag in ["--help", "--version"] {
        assert!(!ok(&d, &[flag]).is_empty());
    }
}
