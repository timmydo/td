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
        .arg0("/bin/mv")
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
fn directory_renames_and_publication_replace_the_target_entry() {
    let d = TempDir::new("mv-rename").unwrap();
    fs::create_dir(d.join("stage")).unwrap();
    let inode = fs::metadata(d.join("stage")).unwrap().ino();
    ok(&d, &["stage", "ready"]);
    assert_eq!(fs::metadata(d.join("ready")).unwrap().ino(), inode);
    fs::write(d.join("new"), b"replacement").unwrap();
    fs::write(d.join("keep"), b"untouched").unwrap();
    symlink("keep", d.join("dest")).unwrap();
    ok(&d, &["-f", "new", "dest"]);
    assert!(!d.join("new").exists());
    assert!(!d.join("dest").is_symlink());
    assert_eq!(fs::read(d.join("dest")).unwrap(), b"replacement");
    assert_eq!(fs::read(d.join("keep")).unwrap(), b"untouched");
}

#[test]
fn multiple_sources_require_a_destination_directory() {
    let d = TempDir::new("mv-many").unwrap();
    fs::write(d.join("a"), b"first").unwrap();
    fs::write(d.join("b"), b"second").unwrap();
    assert!(!run(&d, &["a", "b", "out"]).status.success());
    fs::create_dir(d.join("out")).unwrap();
    ok(&d, &["--", "a", "b", "out"]);
    for name in ["a", "b"] {
        assert!(!d.join(name).exists());
        assert!(d.join("out").join(name).is_file());
    }
}

#[test]
fn mv_explicit_target_replaces_a_directory_link_and_accepts_raw_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let d = TempDir::new("mv-target").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    symlink("dir", d.join("link")).unwrap();
    fs::write(d.join("first"), b"one").unwrap();
    fs::write(d.join("second"), b"two").unwrap();
    assert!(!run(&d, &["-T", "first", "second", "link"]).status.success());
    assert!(d.join("link").is_symlink());
    assert!(d.join("first").is_file());
    assert!(d.join("second").is_file());
    let raw = std::ffi::OsStr::from_bytes(b"x\xff");
    fs::write(d.join(raw), b"three").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/mv")
        .current_dir(&d)
        .args(["--no-target-directory", "--force"])
        .arg(raw)
        .arg("link")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(!d.join(raw).exists());
    assert_eq!(fs::read(d.join("link")).unwrap(), b"three");
    assert!(fs::read_dir(d.join("dir")).unwrap().next().is_none());
}

#[test]
fn mv_continues_after_missing_source() {
    let d = TempDir::new("mv-continue").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    fs::write(d.join("ok"), b"present").unwrap();
    let output = run(&d, &["absent", "ok", "dir"]);
    assert!(!output.status.success());
    assert!(!output.stderr.is_empty());
    assert!(d.join("dir/ok").is_file());
}

fn another_device(d: &Path) -> Option<TempDir> {
    let executable = std::env::current_exe().unwrap();
    let dev = fs::metadata(d).unwrap().dev();
    let parents = [Path::new("/dev/shm"), executable.parent().unwrap()];
    for parent in parents {
        if fs::metadata(parent).is_ok_and(|m| m.dev() != dev) {
            if let Ok(dir) = TempDir::new_in(parent, "mv-cross") {
                return Some(dir);
            }
        }
    }
    None
}

#[test]
fn mv_across_filesystems_handles_wide_trees() {
    let d = TempDir::new("mv-wide").unwrap();
    let Some(other) = another_device(&d) else {
        return;
    };
    let source = d.join("wide");
    fs::create_dir(&source).unwrap();
    for i in 0..2050 {
        fs::create_dir(source.join(i.to_string())).unwrap();
    }
    ok(&d, &["wide", other.to_str().unwrap()]);
    assert!(!source.exists());
    assert_eq!(fs::read_dir(other.join("wide")).unwrap().count(), 2050);
}

#[test]
fn mv_across_filesystems_preserves_a_tree_and_replaces_a_file() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("mv-cross").unwrap();
    let Some(other) = another_device(&d) else {
        return;
    };
    let destination = other.to_str().unwrap();
    fs::create_dir_all(d.join("tree/sub")).unwrap();
    fs::write(d.join("tree/sub/tool"), b"tool").unwrap();
    fs::set_permissions(d.join("tree/sub/tool"), fs::Permissions::from_mode(0o750)).unwrap();
    fs::hard_link(d.join("tree/sub/tool"), d.join("tree/alias")).unwrap();
    symlink("sub/tool", d.join("tree/link")).unwrap();
    fs::write(d.join("download"), b"new").unwrap();
    fs::write(other.join("download"), b"old").unwrap();
    ok(&d, &["download", "tree", destination]);
    assert_eq!(
        fs::metadata(other.join("tree/alias")).unwrap().ino(),
        fs::metadata(other.join("tree/sub/tool")).unwrap().ino()
    );
    assert!(!d.join("tree").exists());
    assert!(!d.join("download").exists());
    assert_eq!(fs::read(other.join("download")).unwrap(), b"new");
    assert_eq!(
        fs::read_link(other.join("tree/link")).unwrap(),
        Path::new("sub/tool")
    );
    assert_eq!(fs::read(other.join("tree/link")).unwrap(), b"tool");
    assert_eq!(
        fs::metadata(other.join("tree/sub/tool")).unwrap().mode() & 0o777,
        0o750
    );
}
