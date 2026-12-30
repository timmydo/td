#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/touch")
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
fn touch_creates_missing_files_unless_requested_otherwise_and_never_truncates() {
    let d = TempDir::new("touch").unwrap();
    ok(&d, &["-c", "absent"]);
    assert!(!d.join("absent").exists());
    fs::write(d.join("item"), b"keep").unwrap();
    ok(&d, &["--", "-new", "item"]);
    assert!(d.join("-new").is_file());
    assert_eq!(fs::read(d.join("item")).unwrap(), b"keep");
}

#[test]
fn touch_uses_the_reference_time_and_only_changes_the_requested_field() {
    let d = TempDir::new("touch-reference").unwrap();
    let reference = fs::File::create(d.join("ref")).unwrap();
    let file = fs::File::create(d.join("item")).unwrap();
    let before = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    let after = before + std::time::Duration::from_secs(7200);
    for (f, time) in [(&file, before), (&reference, after)] {
        f.set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))
            .unwrap();
    }
    ok(&d, &["-m", "-r", "ref", "item"]);
    let m = file.metadata().unwrap();
    assert_eq!(m.accessed().unwrap(), before);
    assert_eq!(m.modified().unwrap(), after);
    ok(&d, &["-a", "-r", "ref", "item"]);
    assert_eq!(file.metadata().unwrap().accessed().unwrap(), after);
}

#[test]
fn touch_does_not_require_opening_an_existing_path() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("touch-permissions").unwrap();
    let dir = d.join("dir");
    let file = d.join("file");
    fs::create_dir(&dir).unwrap();
    fs::write(&file, b"keep").unwrap();
    let reference = fs::File::create(d.join("ref")).unwrap();
    let time = std::time::UNIX_EPOCH - std::time::Duration::from_millis(1234);
    reference.set_modified(time).unwrap();
    for path in [&dir, &file] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let out = run(&d, &["-m", "-r", "ref", "file", "dir"]);
    for path in [&dir, &file] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(out.status.success(), "{out:?}");
    for path in [&dir, &file] {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), time);
    }
}

#[test]
fn touch_follows_links_and_creates_their_missing_target() {
    let d = TempDir::new("touch-link").unwrap();
    std::os::unix::fs::symlink("target", d.join("link")).unwrap();
    ok(&d, &["-c", "link"]);
    assert!(!d.join("target").exists());
    let reference = fs::File::create(d.join("ref")).unwrap();
    reference.set_modified(std::time::UNIX_EPOCH).unwrap();
    ok(&d, &["-r", "ref", "link"]);
    assert_eq!(
        fs::metadata(d.join("target")).unwrap().modified().unwrap(),
        std::time::UNIX_EPOCH
    );
    ok(&d, &["link"]);
    assert_ne!(
        fs::metadata(d.join("target")).unwrap().modified().unwrap(),
        std::time::UNIX_EPOCH
    );
}
