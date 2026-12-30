#![allow(clippy::unwrap_used)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::process::Command;
use td_fs::TempDir;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/timeout");
    cmd
}

// A bounded child of this test executable keeps the cases independent of sleep
// and avoids depending on a shell or any command on PATH.
#[test]
fn bounded_timeout_child() {
    match std::env::var("TD_TIMEOUT_CHILD").as_deref() {
        Ok("mark") => {
            use std::io::Write;
            std::thread::sleep(std::time::Duration::from_millis(1200));
            let _ = writeln!(std::io::stdout(), "survived");
        }
        Ok("slow") => std::thread::sleep(std::time::Duration::from_secs(2)),
        Ok("status") => std::process::exit(17),
        _ => {}
    }
}

#[test]
fn timeout_distinguishes_deadlines_from_command_exit_status() {
    let child = std::env::current_exe().unwrap();
    for (args, mode, status) in [
        (&["0.1"][..], "slow", 124),
        (&["-s", "KILL", "0.1"], "slow", 137),
        (&["--preserve-status", "0.1"], "slow", 143),
        (&["0"], "status", 17),
    ] {
        let out = applet()
            .args(args)
            .arg(&child)
            .arg("bounded_timeout_child")
            .env("TD_TIMEOUT_CHILD", mode)
            .output()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        let code = out
            .status
            .code()
            .or_else(|| out.status.signal().map(|n| 128 + n));
        assert_eq!(code, Some(status), "{args:?}: {out:?}");
    }
}

#[test]
fn timeout_reports_bad_duration_and_exec_errors_separately() {
    let dir = TempDir::new("timeout-errors").unwrap();
    fs::write(dir.join("file"), b"data").unwrap();
    for (args, expected) in [
        (["bad", "./missing"], 125),
        (["inf", "./missing"], 125),
        (["1", "./missing"], 127),
        (["1", "./file"], 126),
    ] {
        let out = applet().current_dir(&dir).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(expected), "{args:?}: {out:?}");
    }
}

#[test]
fn timeout_rejects_infinite_grace_even_with_a_command() {
    let out = applet()
        .args([
            "--kill-after=+infd",
            "1",
            env!("CARGO_BIN_EXE_td-util"),
            "true",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid time interval"));
}

#[test]
fn timeout_escalates_only_after_the_grace_period() {
    let now = std::time::Instant::now();
    let out = applet()
        .args([
            "--foreground",
            "-v",
            "-k",
            ".15",
            ".4",
            "/bin/sh",
            "-c",
            "trap '' TERM; exec \"$1\" bounded_timeout_child",
            "sh",
        ])
        .arg(std::env::current_exe().unwrap())
        .env("TD_TIMEOUT_CHILD", "slow")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("signal 15") && log.contains("signal 9"),
        "{log}"
    );
    assert!(now.elapsed() >= std::time::Duration::from_millis(550));
}

#[test]
fn cancellation_of_the_monitor_reaches_the_job() {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    for (foreground, signal, number) in [
        (false, "-INT", 2),
        (true, "-INT", 2),
        (false, "-TERM", 15),
        (true, "-TERM", 15),
        (false, "-HUP", 1),
    ] {
        let mut cmd = applet();
        if foreground {
            cmd.arg("--foreground");
        }
        let mut monitor = cmd
            .args([
                "0",
                "/bin/sh",
                "-c",
                "echo ready; exec \"$1\" bounded_timeout_child",
                "sh",
            ])
            .arg(std::env::current_exe().unwrap())
            .env("TD_TIMEOUT_CHILD", "mark")
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(monitor.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, "ready\n");
        let result = Command::new(env!("CARGO_BIN_EXE_td-util"))
            .arg0("/bin/kill")
            .arg(signal)
            .arg(monitor.id().to_string())
            .output()
            .unwrap();
        let status = monitor.wait().unwrap();
        let mut rest = String::new();
        reader.read_to_string(&mut rest).unwrap();
        assert!(result.status.success(), "{result:?}");
        assert!(!rest.contains("survived"), "{rest}");
        assert_eq!(status.signal(), Some(number), "{foreground} {status:?}");
    }
}

#[test]
fn deadline_covers_descendants_in_the_monitor_group() {
    let out = applet()
        .args([
            ".4",
            "/bin/sh",
            "-c",
            "\"$1\" bounded_timeout_child & wait",
            "sh",
        ])
        .arg(std::env::current_exe().unwrap())
        .env("TD_TIMEOUT_CHILD", "mark")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("survived"),
        "{out:?}"
    );
}

#[test]
fn timeout_keeps_an_interactive_reader_in_the_foreground() {
    use std::io::Write;
    let d = TempDir::new("timeout-tty").unwrap();
    let pty = td_pty::Pty::open().unwrap();
    let cmd = td_pty::ChildCommand {
        program: env!("CARGO_BIN_EXE_td-util").into(),
        arguments: [
            "timeout",
            "1",
            "/bin/sh",
            "-c",
            "read value && test \"$value\" = ready",
        ]
        .map(Into::into)
        .into(),
        leads_session: true,
    };
    let mut monitor = td_pty::spawn(&cmd, &[("TERM", "dumb")], &d, pty.peer().unwrap()).unwrap();
    pty.master().write_all(b"ready\n").unwrap();
    assert!(monitor.wait().unwrap().success());
}

#[test]
fn reserved_signals_are_invalid_before_spawn() {
    for arg in ["32", "33"] {
        let out = applet()
            .args(["-s", arg, "2", env!("CARGO_BIN_EXE_td-util"), "true"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(125), "{out:?}");
    }
}
