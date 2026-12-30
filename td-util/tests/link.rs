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
        .arg0("/bin/link")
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
fn link_shares_the_source_inode_and_refuses_to_replace_an_existing_name() {
    let d = TempDir::new("link-inode").unwrap();
    fs::write(d.join("source"), b"before").unwrap();
    ok(&d, &["source", "hard"]);
    let m = fs::metadata(d.join("source")).unwrap();
    let h = fs::symlink_metadata(d.join("hard")).unwrap();
    assert!(h.is_file());
    assert_eq!((h.dev(), h.ino(), h.nlink()), (m.dev(), m.ino(), 2));
    fs::write(d.join("source"), b"after").unwrap();
    assert_eq!(fs::read(d.join("hard")).unwrap(), b"after");
    fs::write(d.join("other"), b"untouched").unwrap();
    assert!(!run(&d, &["source", "other"]).status.success());
    assert_eq!(fs::read(d.join("other")).unwrap(), b"untouched");
}

#[test]
fn link_takes_exactly_two_names_and_does_not_follow_the_source_symlink() {
    let d = TempDir::new("link-symlink").unwrap();
    symlink("missing", d.join("-src")).unwrap();
    ok(&d, &["--", "-src", "copy"]);
    assert_eq!(fs::read_link(d.join("copy")).unwrap(), Path::new("missing"));
    assert!(!run(&d, &["copy", "a", "b"]).status.success());
    assert!(!d.join("a").is_symlink());
}

#[test]
fn links_raw_names_and_distinguishes_options() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let d = TempDir::new("link-bytes").unwrap();
    let src = OsStr::from_bytes(b"file-\xff");
    let dst = OsStr::from_bytes(b"new-\xfe");
    fs::write(d.join(src), b"test").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("link")
        .args([src, dst])
        .current_dir(&d)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(d.join(dst)).unwrap(), b"test");
    fs::write(d.join("-"), b"dash").unwrap();
    ok(&d, &["-", "dash"]);
    assert!(!run(&d, &["dash"]).status.success());
    assert!(!run(&d, &["-bad", "dest"]).status.success());
    for flag in ["--help", "--version"] {
        assert!(!ok(&d, &[flag]).is_empty());
    }
}
