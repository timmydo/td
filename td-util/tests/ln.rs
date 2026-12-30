#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/ln")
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
fn forced_non_dereferencing_symlink_replaces_the_directory_link_itself() {
    let d = TempDir::new("ln-glibc").unwrap();
    fs::create_dir(d.join("old")).unwrap();
    fs::create_dir(d.join("new")).unwrap();
    ok(&d, &["-s", "old", "current"]);
    ok(&d, &["-s", "-n", "-f", "new", "current"]);
    assert_eq!(fs::read_link(d.join("current")).unwrap(), Path::new("new"));
    assert_eq!(fs::read_dir(d.join("old")).unwrap().count(), 0);
    assert!(!run(&d, &["-s", "-n", "old", "current"]).status.success());
}

#[test]
fn ln_defaults_to_hard_links_and_can_link_into_a_directory() {
    let d = TempDir::new("ln-hard").unwrap();
    fs::write(d.join("source"), b"before").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    ok(&d, &["source", "dir"]);
    fs::write(d.join("source"), b"after").unwrap();
    assert_eq!(fs::read(d.join("dir/source")).unwrap(), b"after");
    assert!(!d.join("dir/source").is_symlink());
    assert!(!run(&d, &["dir", "forbidden"]).status.success());
}

#[test]
fn no_dereference_also_applies_to_hard_links() {
    use std::os::unix::fs::{symlink, MetadataExt};

    let d = TempDir::new("ln-noderef").unwrap();
    fs::write(d.join("source"), b"contents").unwrap();
    fs::create_dir(d.join("dir")).unwrap();
    let source = fs::metadata(d.join("source")).unwrap().ino();
    for flag in ["-n", "--no-dereference"] {
        symlink("dir", d.join("current")).unwrap();
        ok(&d, &["-f", flag, "source", "current"]);
        assert!(!d.join("current").is_symlink());
        assert_eq!(fs::metadata(d.join("current")).unwrap().ino(), source);
        assert_eq!(fs::read_dir(d.join("dir")).unwrap().count(), 0);
        fs::remove_file(d.join("current")).unwrap();
    }
    ok(&d, &["-n", "source", "dir"]);
    assert_eq!(fs::metadata(d.join("dir/source")).unwrap().ino(), source);
}

#[test]
fn failed_force_leaves_existing_destinations_alone() {
    let d = TempDir::new("ln-force").unwrap();
    fs::write(d.join("dest"), b"keep").unwrap();
    fs::hard_link(d.join("dest"), d.join("alias")).unwrap();
    for source in ["missing", "alias", "dest"] {
        let result = run(&d, &["-f", source, "dest"]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(!result.stderr.is_empty());
        assert!(result.stdout.is_empty());
        assert_eq!(fs::read(d.join("dest")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 2);
    }
}

#[test]
fn a_relative_symbolic_link_cannot_replace_its_own_target() {
    let d = TempDir::new("ln-self").unwrap();
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/foo"), b"keep").unwrap();
    for target in ["foo", "../sub/foo", "./foo"] {
        let result = run(&d, &["-sf", target, "sub/foo"]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert_eq!(fs::read(d.join("sub/foo")).unwrap(), b"keep");
    }
    assert_eq!(fs::read_dir(d.join("sub")).unwrap().count(), 1);
}

#[test]
fn a_symbolic_link_can_replace_a_distinct_hard_link() {
    let d = TempDir::new("ln-alias").unwrap();
    fs::write(d.join("foo"), b"keep").unwrap();
    fs::hard_link(d.join("foo"), d.join("bar")).unwrap();
    assert!(!run(&d, &["-sf", "./foo", "foo"]).status.success());
    ok(&d, &["-sf", "foo", "bar"]);
    assert_eq!(fs::read_link(d.join("bar")).unwrap(), Path::new("foo"));
    assert_eq!(fs::read(d.join("bar")).unwrap(), b"keep");

    fs::create_dir(d.join("sub")).unwrap();
    fs::hard_link(d.join("foo"), d.join("sub/foo")).unwrap();
    assert!(!run(&d, &["-sf", "../sub/foo", "sub/foo"]).status.success());
    ok(&d, &["-sf", "../foo", "sub/foo"]);
    assert_eq!(fs::read(d.join("sub/foo")).unwrap(), b"keep");
}

#[test]
fn symbolic_targets_are_relative_to_the_links_directory() {
    let d = TempDir::new("ln-parent").unwrap();
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/a"), b"new").unwrap();
    fs::write(d.join("a"), b"old").unwrap();
    fs::hard_link(d.join("a"), d.join("sub/b")).unwrap();
    ok(&d, &["-sf", "a", "sub/b"]);
    assert_eq!(fs::read_link(d.join("sub/b")).unwrap(), Path::new("a"));
    assert_eq!(fs::read(d.join("sub/b")).unwrap(), b"new");
    assert_eq!(fs::read(d.join("a")).unwrap(), b"old");
}

#[test]
fn a_symbolic_link_can_point_through_an_unresolvable_path() {
    let d = TempDir::new("ln-unresolved").unwrap();
    fs::write(d.join("file"), b"regular").unwrap();
    std::os::unix::fs::symlink("loop", d.join("loop")).unwrap();
    let dest = d.join("dest");
    for target in ["file/child", "loop"] {
        fs::write(&dest, b"old").unwrap();
        ok(&d, &["-sf", target, "dest"]);
        assert_eq!(fs::read_link(&dest).unwrap(), Path::new(target));
        fs::remove_file(&dest).unwrap();
    }
}
