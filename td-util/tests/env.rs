#![allow(clippy::unwrap_used)]

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/env");
    cmd
}

#[test]
fn env_clears_inherited_names_and_uses_the_last_assignment() {
    let out = applet()
        .env("OLD", "inherited")
        .args(["-i", "-0", "K=old", "K=new=value"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"K=new=value\0");
    let out = applet()
        .env_clear()
        .env("HOME", "old")
        .args(["-u", "HOME"])
        .arg(OsStr::from_bytes(b"RAW=\xff"))
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"RAW=\xff\n");
}

#[test]
fn env_executes_with_unset_home_and_a_wayland_display() {
    // Re-enter this test binary with the environment the setup service needs.
    let dir = TempDir::new("env-chdir").unwrap();
    fs::write(dir.join("marker"), b"here").unwrap();
    let out = applet()
        .env("HOME", "should disappear")
        .args(["-u", "HOME", "-C"])
        .arg(dir.path())
        .args(["WAYLAND_DISPLAY=wayland-7", "TD_TEST_ENV_CHILD=1"])
        .arg(std::env::current_exe().unwrap())
        .args(["verify_env_child", "--nocapture"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("TD-ENV-EXECUTED"));
}

#[test]
fn verify_env_child() {
    if std::env::var_os("TD_TEST_ENV_CHILD").as_deref() != Some(OsStr::new("1")) {
        return;
    }
    assert!(std::env::var_os("HOME").is_none());
    assert_eq!(std::env::var("WAYLAND_DISPLAY").unwrap(), "wayland-7");
    assert_eq!(fs::read("marker").unwrap(), b"here");
    println!("TD-ENV-EXECUTED");
}

#[test]
fn env_distinguishes_missing_commands_and_non_executable_files() {
    let dir = TempDir::new("env-errors").unwrap();
    fs::write(dir.join("data"), b"no executable").unwrap();
    for (name, code) in [("./missing", 127), ("./data", 126)] {
        let out = applet().current_dir(dir.path()).arg(name).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }
}

#[test]
fn env_distinguishes_its_own_failures_from_command_failures() {
    for args in [&["--unknown"][..], &["-u", "K=V"], &["-0", "cmd"]] {
        let out = applet().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(125), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty());
        assert!(out.stderr.starts_with(b"env:"));
    }
}

#[test]
fn env_reports_write_errors_on_the_listing_and_information_paths() {
    for args in [&["-i0", "K=v"][..], &["--help"], &["--version"]] {
        let out = applet()
            .args(args)
            .stdout(
                fs::OpenOptions::new()
                    .write(true)
                    .open("/dev/full")
                    .unwrap(),
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(125), "{args:?}: {out:?}");
        assert!(out.stderr.starts_with(b"env:"));
    }
}

#[test]
fn env_reports_a_missing_working_directory_before_trying_the_command() {
    let dir = TempDir::new("env-no-cwd").unwrap();
    let out = applet()
        .arg("-C")
        .arg(dir.join("missing"))
        .arg(std::env::current_exe().unwrap())
        .arg("--list")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(out.stderr.starts_with(b"env:"));
}
