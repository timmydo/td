#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/mktemp")
        .current_dir(dir)
        .env("TMPDIR", dir.canonicalize().unwrap())
        .args(args)
        .output()
        .unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = run(dir, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    out.stdout
}

fn created(d: &Path, args: &[&str]) -> std::path::PathBuf {
    let out = ok(d, args);
    d.join(OsStr::from_bytes(out.strip_suffix(b"\n").unwrap()))
}

#[test]
fn default_template_uses_tmpdir_and_creates_private_files() {
    let d = TempDir::new("mktemp-files").unwrap();
    let first = created(&d, &[]);
    let second = created(&d, &[]);
    assert_ne!(first, second);
    for p in [first, second] {
        assert_eq!(p.parent(), Some(d.canonicalize().unwrap().as_path()));
        let m = fs::symlink_metadata(p).unwrap();
        assert!(m.is_file());
        assert_eq!(m.mode() & 0o777, 0o600);
    }
}

#[test]
fn mktemp_honors_directory_prefix_and_rejects_short_templates() {
    let d = TempDir::new("mktemp-dir").unwrap();
    fs::create_dir(d.join("parent")).unwrap();
    let path = created(&d, &["-d", "-p", "parent", "work.XXXXXX"]);
    assert!(path.starts_with(d.join("parent")));
    assert_eq!(path.file_name().unwrap().as_bytes().len(), 11);
    let m = fs::symlink_metadata(path).unwrap();
    assert!(m.is_dir());
    assert_eq!(m.mode() & 0o777, 0o700);
    assert!(!run(&d, &["x.XX"]).status.success());
    assert!(!d.join("x.XX").exists());
}

#[test]
fn generated_names_are_ascii_alphanumeric() {
    let dir = TempDir::new("mktemp-letters").unwrap();
    let template = "X".repeat(200);
    for _ in 0..8 {
        let name = ok(&dir, &[&template]);
        let bytes = name.strip_suffix(b"\n").unwrap();
        assert_eq!(bytes.len(), template.len());
        assert!(bytes.iter().all(u8::is_ascii_alphanumeric));
        assert!(dir.join(OsStr::from_bytes(bytes)).is_file());
    }
}

#[test]
fn empty_prefix_uses_nonempty_tmpdir_but_plain_template_is_relative() {
    let dir = TempDir::new("mktemp-prefix").unwrap();
    let tmp = dir.join("chosen");
    fs::create_dir(&tmp).unwrap();
    for (args, expected) in [
        (&["-p", "", "test.XXXX"][..], tmp.as_path()),
        (&["-p", "chosen"][..], Path::new("chosen")),
        (&["test.XXXX"][..], Path::new("")),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg("mktemp")
            .args(args)
            .env("TMPDIR", &tmp)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {out:?}");
        let path = Path::new(OsStr::from_bytes(out.stdout.strip_suffix(b"\n").unwrap()));
        assert_eq!(path.parent(), Some(expected));
        assert!(dir.join(path).is_file());
    }
}

#[test]
fn empty_tmpdir_and_empty_prefix_fall_back_to_tmp() {
    let tmp = Path::new("/tmp");
    let dir = TempDir::new_in(tmp, "mktemp-fallback").unwrap();
    let template = dir.strip_prefix(tmp).unwrap().join("example.XXXXXX");
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["mktemp", "-p", ""])
        .arg(&template)
        .env("TMPDIR", "")
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let path = Path::new(OsStr::from_bytes(out.stdout.strip_suffix(b"\n").unwrap()));
    assert_eq!(path.parent(), Some(dir.path()));
    assert!(path.is_file());
}

#[test]
fn raw_paths_are_preserved_and_invalid_operands_create_nothing() {
    let dir = TempDir::new("mktemp-bytes").unwrap();
    let prefix = OsStr::from_bytes(b"dir.\xff");
    fs::create_dir(dir.join(prefix)).unwrap();
    let absolute = dir.canonicalize().unwrap().join("bad.XXX");
    let invalid = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["mktemp", "-p", "."])
        .arg(absolute)
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(!run(&dir, &["x.XXX", "y.XXX"]).status.success());
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["mktemp", "-dp"])
        .arg(prefix)
        .arg(OsStr::from_bytes(b"file.\xfe.XXXXXX"))
        .current_dir(&dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let name = out.stdout.strip_suffix(b"\n").unwrap();
    assert!(name.starts_with(b"dir.\xff/file.\xfe."));
    assert!(dir.join(OsStr::from_bytes(name)).is_dir());
}
