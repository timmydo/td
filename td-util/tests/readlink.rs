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
        .arg0("/bin/readlink")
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
fn ordinary_readlink_prints_the_stored_target_and_rejects_nonlinks() {
    let d = TempDir::new("readlink").unwrap();
    fs::write(d.join("file"), b"data").unwrap();
    symlink("./file", d.join("current")).unwrap();
    assert_eq!(ok(&d, &["current"]), b"./file\n");
    assert_eq!(ok(&d, &["-n", "current"]), b"./file");
    for p in ["file", "missing"] {
        let out = run(&d, &[p]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn canonicalization_follows_relative_links_but_only_allows_a_missing_leaf() {
    let d = TempDir::new("readlink-chain").unwrap();
    fs::create_dir(d.join("folder")).unwrap();
    symlink("folder/last", d.join("start")).unwrap();
    symlink("../missing", d.join("folder/last")).unwrap();
    let canonical = d.canonicalize().unwrap().join("missing");
    assert_eq!(
        ok(&d, &["-f", "start"]),
        [canonical.as_os_str().as_bytes(), b"\n"].concat()
    );
    assert!(!run(&d, &["-e", "start"]).status.success());
    assert!(!run(&d, &["-f", "missing/last"]).status.success());
    symlink("start", d.join("missing")).unwrap();
    assert!(!run(&d, &["-f", "start"]).status.success());
}

#[test]
fn missing_parents_are_normalized_and_later_links_still_resolve() {
    let d = TempDir::new("readlink-missing").unwrap();
    let root = d.canonicalize().unwrap();
    fs::create_dir_all(d.join("dir/sub")).unwrap();
    symlink("dir/sub", d.join("alias")).unwrap();
    symlink(root.join("alias"), d.join("absolute")).unwrap();
    symlink("../missing/../alias", d.join("dir/link")).unwrap();
    let expected = root.join("dir/build/lib/object");
    for args in [
        &["-m", "absent/../absolute/../build/lib/object"][..],
        &["--canonicalize-missing", "dir/link/../build/./lib/object"],
        &["-m", "--", "alias/../build/lib/object"],
    ] {
        assert_eq!(
            ok(&d, args),
            [expected.as_os_str().as_bytes(), b"\n"].concat()
        );
    }
    symlink("loop", d.join("loop")).unwrap();
    assert!(!run(&d, &["-m", "loop"]).status.success());
    assert!(!run(&d, &["-m", ""]).status.success());
}

#[test]
fn trailing_slashes_and_dot_follow_dangling_links() {
    let d = TempDir::new("readlink-trailing").unwrap();
    symlink("target", d.join("link")).unwrap();
    symlink("link/", d.join("outer")).unwrap();
    symlink("outer/.", d.join("nested")).unwrap();
    symlink("missing/dir", d.join("bad")).unwrap();
    let target = d.canonicalize().unwrap().join("target");
    for arg in ["link/", "link/.", "outer", "nested"] {
        assert_eq!(
            ok(&d, &["-f", arg]),
            [target.as_os_str().as_bytes(), b"\n"].concat()
        );
        assert!(!run(&d, &["-e", arg]).status.success());
    }
    for arg in ["bad/", "bad/.", "missing/../link"] {
        assert!(!run(&d, &["-f", arg]).status.success(), "{arg}");
    }
}

#[test]
fn output_terminators_and_closed_readers() {
    let d = TempDir::new("readlink-output").unwrap();
    symlink("target", d.join("link")).unwrap();
    assert_eq!(ok(&d, &["-nz", "link"]), b"target");
    assert_eq!(ok(&d, &["-n", "link", "link"]), b"target\ntarget\n");
    assert_eq!(ok(&d, &["-nz", "link", "link"]), b"target\0target\0");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["readlink", "link"])
        .current_dir(&d)
        .stdout(writer)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stderr.is_empty());
}

#[test]
fn canonicalization_modes_follow_uutils_precedence() {
    let d = TempDir::new("readlink-modes").unwrap();
    let target = d.canonicalize().unwrap().join("absent/leaf");
    for flags in ["-mf", "-fm"] {
        assert_eq!(
            ok(&d, &[flags, "absent/leaf"]),
            [target.as_os_str().as_bytes(), b"\n"].concat()
        );
    }
    for flags in ["-ef", "-fe", "-em", "-me"] {
        assert!(!run(&d, &[flags, "absent"]).status.success());
    }
}

#[test]
fn existing_and_final_modes_do_not_traverse_a_regular_file() {
    let d = TempDir::new("readlink-not-dir").unwrap();
    fs::write(d.join("file"), b"data").unwrap();
    symlink("file/", d.join("slash")).unwrap();
    symlink("file/.", d.join("dot")).unwrap();
    symlink("file", d.join("inner")).unwrap();
    symlink("inner/", d.join("outer")).unwrap();
    for path in [
        "file/",
        "file/.",
        "file/..",
        "file/../file",
        "slash",
        "dot",
        "outer",
    ] {
        for mode in ["-f", "-e"] {
            let result = run(&d, &[mode, path]);
            assert_eq!(result.status.code(), Some(1), "{mode} {path}: {result:?}");
            assert!(result.stdout.is_empty());
            assert!(result.stderr.is_empty());
        }
        let mut expected = d.canonicalize().unwrap();
        if path != "file/.." {
            expected.push("file");
        }
        assert_eq!(
            ok(&d, &["-m", path]),
            [expected.as_os_str().as_bytes(), b"\n"].concat()
        );
    }
}
