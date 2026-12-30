#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/rmdir")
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
fn rmdir_removes_only_empty_directories_and_keeps_working_after_a_failure() {
    let d = TempDir::new("rmdir").unwrap();
    fs::create_dir(d.join("full")).unwrap();
    fs::write(d.join("full/file"), b"keep").unwrap();
    fs::create_dir(d.join("empty")).unwrap();
    assert!(!run(&d, &["full", "empty"]).status.success());
    assert!(!d.join("empty").exists());
    assert_eq!(fs::read(d.join("full/file")).unwrap(), b"keep");
}

#[test]
fn rmdir_parents_stops_at_the_relative_root_and_refuses_symlinks() {
    let d = TempDir::new("rmdir-parents").unwrap();
    fs::create_dir_all(d.join("-parent/a/b")).unwrap();
    symlink("-parent/a/b", d.join("link")).unwrap();
    assert!(!run(&d, &["link"]).status.success());
    assert!(d.join("link").is_symlink());
    ok(&d, &["-p", "--", "-parent/a/b"]);
    assert!(!d.join("-parent").exists());
}
