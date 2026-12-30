#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::process::Stdio;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/tty");
    cmd
}

#[test]
fn tty_reports_a_non_terminal_and_silent_mode_only_returns_status() {
    for (args, want) in [
        (&[][..], b"not a tty\n".as_slice()),
        (&["-s"], b""),
        (&["--silent"], b""),
    ] {
        let out = applet().stdin(Stdio::null()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(out.stdout, want);
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn tty_uses_the_actual_standard_input_while_output_is_redirected() {
    let pty = td_pty::Pty::open().unwrap();
    let input = pty.peer().unwrap();
    let device = fs::read_link(format!("/proc/self/fd/{}", input.as_raw_fd())).unwrap();
    let out = applet().stdin(input).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, [device.as_os_str().as_bytes(), b"\n"].concat());
    let quiet = applet()
        .arg("-s")
        .stdin(pty.peer().unwrap())
        .output()
        .unwrap();
    assert!(quiet.status.success());
    assert!(quiet.stdout.is_empty());
}

#[test]
fn invocation_and_output_errors_are_not_a_negative_terminal_probe() {
    for args in [&["-z"][..], &["--", "-s"], &["file"]] {
        let out = applet().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?} {out:?}");
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn output_errors_have_their_own_exit_code() {
    for args in [&[][..], &["--help"], &["--version"]] {
        let full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let out = applet()
            .args(args)
            .stdin(Stdio::null())
            .stdout(full)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3), "{args:?} {out:?}");
        assert!(!out.stderr.is_empty());
    }
}

#[test]
fn repeated_silent_flags_and_end_of_options_are_accepted() {
    for args in [
        &["-ss"][..],
        &["--quiet"],
        &["-s", "--silent", "--"],
        &["-s", "-s"],
    ] {
        let out = applet().args(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(
            out.stdout.is_empty() && out.stderr.is_empty(),
            "{args:?} {out:?}"
        );
    }
    let out = applet().arg("--").stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.stdout, b"not a tty\n");
}
