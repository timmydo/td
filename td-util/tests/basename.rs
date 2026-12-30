#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output};
use td_fs::TempDir;

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/basename")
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
fn basename_strips_trailing_slashes_and_a_proper_suffix() {
    let d = TempDir::new("basename").unwrap();
    assert_eq!(ok(&d, &["/tmp/td-probe/source"]), b"source\n");
    assert_eq!(ok(&d, &["/a/b.txt///", ".txt"]), b"b\n");
    assert_eq!(ok(&d, &["foo", "foo"]), b"foo\n");
    assert_eq!(ok(&d, &["////"]), b"/\n");
    assert_eq!(ok(&d, &["-z", "-s", ".c", "x/a.c", "b.c"]), b"a\0b\0");
    assert!(!run(&d, &[]).status.success());
}

#[test]
fn explicit_multicall_accepts_non_utf8_operands_after_double_dash() {
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .args(["basename", "--"])
        .arg(OsStr::from_bytes(b"-\xff"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"-\xff\n");
}

#[test]
fn only_leading_arguments_are_options() {
    let d = TempDir::new("basename-suffix").unwrap();
    for suffix in ["-bar", "-static", "-a", "-z", "--help", "--"] {
        let name = format!("dir/foo{suffix}");
        assert_eq!(ok(&d, &[&name, suffix]), b"foo\n", "{suffix}");
    }
    assert_eq!(ok(&d, &["foo", "--help"]), b"foo\n");
    assert_eq!(ok(&d, &["-a", "foo", "-z", "--"]), b"foo\n-z\n--\n");
    assert_eq!(ok(&d, &["--multiple", "-", "-s"]), b"-\n-s\n");
}

#[test]
fn basename_treats_empty_and_dot_names_lexically_and_supports_attached_suffixes() {
    let d = TempDir::new("basename-lexical").unwrap();
    assert_eq!(
        ok(&d, &["--multiple", "", ".", "..", "a/./", "a/../"]),
        b"\n.\n..\n.\n..\n"
    );
    assert_eq!(ok(&d, &["--suffix=.rs", "foo/a.rs", "b.rs"]), b"a\nb\n");
    assert_eq!(ok(&d, &["-s.rs", "foo/a.rs", "b.rs"]), b"a\nb\n");
    assert_eq!(ok(&d, &["--zero", "--suffix=-bar", "abc-bar"]), b"abc\0");
}

#[test]
fn usage_errors_do_not_emit_a_blank_line() {
    let d = TempDir::new("basename-usage").unwrap();
    for args in [&["-s"][..], &["--suffix"], &["a", "b", "c"], &["--unknown"]] {
        let out = run(&d, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty());
        assert!(
            out.stderr.ends_with(b"\n") && !out.stderr.ends_with(b"\n\n"),
            "{out:?}"
        );
    }
}

#[test]
fn closed_readers_are_quiet_on_both_line_writes_and_final_flush() {
    for args in [&["-a", "foo", "bar"][..], &["-z", "foo"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg("basename")
            .args(args)
            .stdout(writer)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {out:?}");
    }
}
