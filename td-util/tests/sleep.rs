//! Check the public sleep command, including the delay actually observed.
#![allow(clippy::unwrap_used)]

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn fractional_intervals_in_different_units_are_added() {
    // 20 + 30 + 36 + 86.4 milliseconds. There is no scheduling upper bound.
    let start = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("sleep")
        .args(["--", "+.020s", ".0005m", ".00001h", ".000001d"])
        .output()
        .unwrap();
    let elapsed = start.elapsed();
    assert!(out.status.success(), "{out:?}");
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
    assert!(elapsed >= Duration::from_millis(170), "slept {elapsed:?}");
}

#[test]
fn invalid_invocations_report_failure_only_on_stderr() {
    for args in [
        &[][..],
        &["--"],
        &["--", "-1"],
        &["."],
        &["+"],
        &["0.1.2"],
        &["0", "0w"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg("sleep")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty());
        assert!(out.stderr.starts_with(b"sleep:"), "{args:?}: {out:?}");
    }
}

#[test]
fn help_and_version_are_successful_without_an_interval() {
    for flag in ["--help", "--version"] {
        let out = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .args(["sleep", flag])
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}: {out:?}");
        assert!(out.stderr.is_empty());
        assert!(String::from_utf8_lossy(&out.stdout).contains("sleep"));
    }
}
