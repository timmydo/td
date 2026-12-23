//! `reset` against a real PTY, through the built binary.
#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs::File;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn reset() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg("reset").stdin(Stdio::null());
    cmd
}

/// Collect the master's output until it ends with `want`.
fn shows(screen: &mpsc::Receiver<Vec<u8>>, want: &[u8]) {
    let mut seen = Vec::new();
    while !seen.ends_with(want) {
        match screen.recv_timeout(Duration::from_secs(10)) {
            Ok(chunk) => seen.extend(chunk),
            Err(e) => panic!("{e}: wanted {want:?}, saw {seen:?}"),
        }
    }
    assert_eq!(seen, want);
}

/// Break a new PTY, run `reset` with the streams `lend` gives it, and check
/// that the terminal shows only the display reset and takes a typed line.
fn repairs(lend: impl FnOnce(&mut Command, &File)) {
    let pty = td_pty::Pty::open().unwrap();
    let slave = pty.peer().unwrap();
    // Raw mode whose owner never restores it: the program that just exited.
    // On a thread of its own, since the guard also blocks signals there and a
    // child spawned from it would inherit that.
    let broken = slave.try_clone().unwrap();
    std::thread::spawn(|| std::mem::forget(td_pty::RelayTerminal::enter(broken).unwrap()))
        .join()
        .unwrap();

    let mut output = pty.master().try_clone().unwrap();
    let (seen, screen) = mpsc::channel();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 256];
        while let Ok(n) = output.read(&mut chunk) {
            if n == 0 || seen.send(chunk.iter().take(n).copied().collect()).is_err() {
                break;
            }
        }
    });

    let mut cmd = reset();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    lend(&mut cmd, &slave);
    let done = cmd.output().unwrap();
    assert!(done.status.success(), "{done:?}");
    // A redirected stream receives nothing.
    assert!(done.stdout.is_empty() && done.stderr.is_empty(), "{done:?}");
    shows(&screen, b"\x18\x1bc");

    // Enter sends CR. It must come back echoed as CR NL and end the line, and
    // the erase key must have rubbed out the byte before it.
    let mut keys: &File = pty.master();
    keys.write_all(b"ax\x7fb\r").unwrap();
    shows(&screen, b"ax\x08 \x08b\r\n");
    let mut line = [0u8; 16];
    let n = (&slave).read(&mut line).unwrap();
    assert_eq!(line.get(..n), Some(&b"ab\n"[..]));
}

#[test]
fn a_terminal_left_raw_echoes_and_assembles_lines_again() {
    repairs(|cmd, tty| {
        cmd.stderr(tty.try_clone().unwrap());
    });
    repairs(|cmd, tty| {
        cmd.stdout(tty.try_clone().unwrap());
    });
}

/// `reset </dev/tty1`: the shell opened it read-only.
#[test]
fn a_terminal_lent_read_only_as_standard_input_is_reset() {
    use std::os::fd::AsRawFd;
    repairs(|cmd, tty| {
        let path = format!("/proc/self/fd/{}", tty.as_raw_fd());
        cmd.stdin(File::open(path).unwrap());
    });
}

#[test]
fn an_operand_is_a_usage_error() {
    for args in [&["xterm"][..], &["-q"], &["--help", "x"]] {
        let done = reset().args(args).output().unwrap();
        assert_eq!(done.status.code(), Some(2), "{args:?}");
        assert!(done.stdout.is_empty(), "{args:?}");
    }
    let help = reset().arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(help.stdout.starts_with(b"usage: reset\n"));
}
