#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/printenv");
    cmd
}

#[test]
fn printenv_preserves_raw_bytes_and_continues_after_a_missing_name() {
    let out = applet()
        .env_clear()
        .env("PROBE", "td-v1")
        .env("EMPTY", "")
        .env("RAW", OsStr::from_bytes(b"raw\xff"))
        .args(["PROBE", "MISSING", "RAW", "EMPTY"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"td-v1\nraw\xff\n\n");
    assert!(out.stderr.is_empty());
}

#[test]
fn printenv_distinguishes_a_name_from_the_whole_environment() {
    for (args, want) in [
        (&["PROBE"][..], b"td-v1\n".as_slice()),
        (&["--null", "PROBE"], b"td-v1\0"),
        (&["-0"], b"PROBE=td-v1\0"),
    ] {
        let out = applet()
            .env_clear()
            .env("PROBE", "td-v1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, want);
    }
}

#[test]
fn a_lookup_cannot_split_an_equals_sign_in_a_value() {
    let out = applet()
        .env_clear()
        .env("K", "first=last")
        .args(["K=first", "K"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(out.stdout, b"first=last\n");
    assert!(out.stderr.is_empty());
}

#[test]
fn a_bad_option_has_its_own_status() {
    let out = applet().arg("--unknown").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(out.stderr.starts_with(b"printenv:"));
}

#[test]
fn a_failed_write_takes_precedence_over_a_missing_name() {
    for args in [&["-0", "UNSET", "K"][..], &["--help"], &["--version"]] {
        let out = applet()
            .env_clear()
            .env("K", "value")
            .args(args)
            .stdout(
                std::fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        assert!(out.stderr.starts_with(b"printenv:"));
    }
}

#[test]
fn names_may_contain_dashes_and_non_utf8_bytes() {
    let raw = OsStr::from_bytes(b"raw\xff");
    for args in [&["-"][..], &["--", "--help"]] {
        let out = applet()
            .env_clear()
            .env("-", "dash")
            .env("--help", "dash")
            .env(raw, "raw")
            .args(args)
            .arg(raw)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"dash\nraw\n");
    }
}

#[test]
fn help_and_version_identify_the_applet() {
    for arg in ["--help", "--version"] {
        let out = applet().env_clear().arg(arg).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stderr.is_empty());
        assert!(String::from_utf8_lossy(&out.stdout).contains("printenv"));
    }
}
