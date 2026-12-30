#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/rm")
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
fn forced_recursive_cleanup_unlinks_symlinks_instead_of_following_them() {
    let d = TempDir::new("rm-cleanup").unwrap();
    fs::create_dir(d.join("keep")).unwrap();
    fs::write(d.join("keep/data"), b"safe").unwrap();
    fs::create_dir_all(d.join("old/nested")).unwrap();
    symlink("../keep", d.join("old/live")).unwrap();
    symlink("missing", d.join("dangling")).unwrap();
    ok(&d, &["-rf", "old", "dangling", "absent"]);
    assert!(!d.join("old").exists());
    assert!(!d.join("dangling").is_symlink());
    assert_eq!(fs::read(d.join("keep/data")).unwrap(), b"safe");
    assert!(ok(&d, &["-f"]).is_empty());
}

#[test]
fn rm_refuses_directories_without_recursion_and_preserves_dot_operands() {
    let d = TempDir::new("rm-directory").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    assert!(!run(&d, &["-f", "dir"]).status.success());
    fs::write(d.join("dir/file"), b"keep").unwrap();
    assert!(!run(&d, &["-rf", "dir/."]).status.success());
    assert!(d.join("dir/file").is_file());
    let raw = OsStr::from_bytes(b"-\xff");
    fs::write(d.join(raw), b"ok").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .current_dir(&d)
        .args(["rm", "--"])
        .arg(raw)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!d.join(raw).exists());
}

#[test]
fn recursive_mode_rejects_trailing_slashes_on_directory_links() {
    let dir = TempDir::new("rm-directory-link").unwrap();
    fs::create_dir(dir.join("data")).unwrap();
    fs::write(dir.join("data/sentinel"), b"keep").unwrap();
    symlink("data", dir.join("alias")).unwrap();
    for target in ["alias/", "alias///"] {
        let output = run(&dir, &["-rf", target]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(dir.join("alias").is_symlink());
        assert_eq!(fs::read(dir.join("data/sentinel")).unwrap(), b"keep");
    }
    ok(&dir, &["--recursive", "--force", "alias", "missing"]);
    assert!(!dir.join("alias").is_symlink());
    assert!(dir.join("data/sentinel").is_file());
}

#[test]
fn only_recursive_removal_handles_nonempty_directories() {
    let dir = TempDir::new("rm-empty-only").unwrap();
    fs::create_dir_all(dir.join("nonempty/child")).unwrap();
    assert_eq!(run(&dir, &["-d", "nonempty"]).status.code(), Some(1));
    assert!(dir.join("nonempty/child").is_dir());
    ok(&dir, &["-d", "nonempty/child"]);
    assert!(!dir.join("nonempty/child").exists());
    fs::write(dir.join("nonempty/data"), b"data").unwrap();
    ok(&dir, &["--recursive", "nonempty"]);
    assert!(!dir.join("nonempty").exists());
}

#[test]
fn usage_lists_empty_directory_mode() {
    let dir = TempDir::new("rm-help").unwrap();
    let output = run(&dir, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("[-frRd]"));
}
