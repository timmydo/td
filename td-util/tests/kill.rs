#![allow(clippy::unwrap_used)]

use std::os::unix::process::CommandExt;
use std::process::Command;

fn applet() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-util"));
    cmd.arg0("/bin/kill");
    cmd
}

#[test]
fn kill_lists_signal_names_numbers_and_shell_exit_codes() {
    let out = applet()
        .args(["-l", "15", "143", "SIGTERM", "kill"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"TERM\nTERM\n15\n9\n");
    assert!(!applet()
        .args(["-l", "NOT_A_SIGNAL"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn kill_zero_probes_only_the_current_test_process_and_delivers_no_signal() {
    let pid = std::process::id().to_string();
    for args in [&["-0"][..], &["-s", "0", "--"]] {
        let out = applet().args(args).arg(&pid).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(out.stdout.is_empty() && out.stderr.is_empty());
    }
    let invalid = applet().args(["-0", "not-a-pid"]).output().unwrap();
    assert!(!invalid.status.success());
}

#[test]
fn shell_signal_options_and_tables() {
    for option in ["-t", "-L", "--table", "--list"] {
        let out = applet().arg(option).output().unwrap();
        assert!(
            out.status.success() && out.stdout.windows(4).any(|w| w == b"TERM"),
            "{out:?}"
        );
    }
    for opts in [&["-n", "0"][..], &["-s0"], &["-n0"]] {
        let out = applet()
            .args(opts)
            .arg(std::process::id().to_string())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let out = applet()
        .args(["-l", "--", "15", "34", "162", "POLL", "EXIT"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"TERM\nRTMIN\nRTMIN\n29\n0\n");
    assert!(!applet()
        .args(["-l", "128"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn listing_checks_write_and_flush_errors() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    let (tx, rx) = UnixStream::pair().unwrap();
    drop(rx);
    let out = applet()
        .args(["-l", "15"])
        .stdout(OwnedFd::from(tx))
        .output()
        .unwrap();
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    assert!(!applet()
        .args(["-l", "15"])
        .stdout(full)
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn shell_can_signal_a_private_job_group_after_argument_validation() {
    use std::os::unix::process::ExitStatusExt;
    let mut child = Command::new(env!("CARGO_BIN_EXE_td-util"))
        .arg0("/bin/sleep")
        .arg("3")
        .process_group(0)
        .spawn()
        .unwrap();
    let group = format!("-{}", child.id());
    let bad = applet()
        .args(["-sTERM", "--", &group, "invalid"])
        .output()
        .unwrap();
    let probe = applet().args(["-n0", &group]).output().unwrap();
    let cont = applet().args(["-sCONT", &group]).output().unwrap();
    let sent = applet()
        .args(["-n9", "--", "2147483647", &group])
        .output()
        .unwrap();
    let status = child.wait().unwrap();
    assert!(!bad.status.success());
    assert!(
        probe.status.success() && cont.status.success(),
        "{probe:?} {cont:?}"
    );
    assert!(
        !sent.status.success() && !sent.stderr.is_empty(),
        "{sent:?}"
    );
    assert_eq!(status.signal(), Some(9));
}
