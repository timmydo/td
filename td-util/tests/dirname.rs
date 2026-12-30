#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/dirname")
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
fn dirname_keeps_the_root_and_handles_multiple_operands() {
    let d = TempDir::new("dirname").unwrap();
    assert_eq!(ok(&d, &["/tmp/td-probe/source"]), b"/tmp/td-probe\n");
    assert_eq!(
        ok(&d, &["foo//bar///", "/x", "bare", "///"]),
        b"foo\n/\n.\n/\n"
    );
    assert_eq!(ok(&d, &["-z", "--", "-dir/name", "./other"]), b"-dir\0.\0");
    assert!(!run(&d, &[]).status.success());
}

#[test]
fn dirname_works_on_raw_names_without_resolving_them() {
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg("dirname")
        .arg(OsStr::from_bytes(b"x/../\xff/name"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"x/../\xff\n");
}

#[test]
fn dirname_accepts_options_among_operands_up_to_double_dash() {
    let d = TempDir::new("dirname-options").unwrap();
    assert_eq!(ok(&d, &["", "-", "///a", "//a/b"]), b".\n.\n/\n//a\n");
    assert_eq!(
        ok(
            &d,
            &["a/b", "--zero", "-", "c/d", "--", "-dir/name", "-z", "--"]
        ),
        b"a\0.\0c\0-dir\0.\0.\0"
    );
    assert_eq!(ok(&d, &["a/b", "-zz", "c/d"]), b"a\0c\0");
    assert_eq!(ok(&d, &["a/b", "--ze", "c/d"]), b"a\0c\0");
    assert_eq!(ok(&d, &["--", "--help", "--version"]), b".\n.\n");
    for args in [&["a/b", "-dir/name"][..], &["--"], &["--zero"]] {
        let failed = run(&d, args);
        assert_eq!(failed.status.code(), Some(1), "{args:?}: {failed:?}");
        assert!(failed.stdout.is_empty());
        assert!(!failed.stderr.is_empty());
        assert!(!failed.stderr.ends_with(b"\n\n"));
    }
}

#[test]
fn help_and_version_replace_all_normal_output() {
    let d = TempDir::new("dirname-help").unwrap();
    let help = ok(&d, &["--help"]);
    assert!(help.starts_with(b"Usage: dirname "));
    assert_eq!(ok(&d, &["name", "-h"]), help);
    let version = ok(&d, &["--version"]);
    assert!(version.starts_with(b"dirname (td-util) "));
    assert_eq!(ok(&d, &["name", "-V"]), version);
}

#[test]
fn a_closed_reader_is_quiet_but_other_write_errors_fail() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let closed = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["dirname", "a/b"])
        .stdout(writer)
        .output()
        .unwrap();
    assert!(closed.status.success(), "{closed:?}");
    assert!(closed.stderr.is_empty());
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let failed = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["dirname", "-z", "a/b"])
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert!(failed.stderr.starts_with(b"dirname: "));
}
