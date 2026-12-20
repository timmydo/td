//! Test-only peer that exits while its descendant still holds both output pipes.
#![cfg(test)]
#![allow(clippy::unwrap_used)]
use std::process::{Command, Stdio};

/// A shell that prints `line` and exits once the test binary it runs has
/// spawned the descendant `child` names and exited, leaving it holding
/// the pipes: `quiet` writes nothing, `chatty` writes a line every 0.3 s
/// for 3 s and `flooding` writes without pause from before the shell
/// ends. The descendant is not started with `&`, since td-sh joins its
/// background jobs before it exits.
pub(crate) fn parent(line: &str, child: &str) -> Command {
    assert!(
        matches!(child, "quiet" | "chatty" | "flooding"),
        "no pipe_parent child {child:?}"
    );
    let mut command = Command::new("sh");
    // Hide libtest's banner but preserve stdout on fd 3 across both execs.
    command
        .args(["-c", r#""$0" --exact pipe_parent::spawn_child --nocapture 3>&1 >/dev/null; test "$?" = 42 && printf '%s\n' "$1""#])
        .arg(std::env::current_exe().unwrap())
        .arg(line)
        .env("TD_TEST_PIPE_CHILD", child);
    command
}
#[test]
fn spawn_child() {
    let Ok(child) = std::env::var("TD_TEST_PIPE_CHILD") else {
        return;
    };
    assert!(std::path::Path::new("/proc/self/fd/3").exists());
    let script = match child.as_str() {
        "quiet" => "exec sleep 15",
        "chatty" => "for i in 1 2 3 4 5 6 7 8 9 10; do echo x >&2; sleep 0.3; done",
        "flooding" => return flood(),
        _ => return,
    };
    // The fixture is the exiting parent. The child has a bounded lifetime.
    let _child = Command::new("sh")
        .args(["-c", script])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::process::exit(42);
}

/// A shell under `timeout 30` that writes to standard error, says
/// `ready` on a pipe this parent waits on, then writes to standard error
/// until it closes, starting no program after `ready`.
fn flood() {
    let mut shell = Command::new("timeout")
        .args([
            "30",
            "sh",
            "-c",
            r#"printf 'y\n' >&2; echo ready; while printf 'yyyyyyyyyyyyyyy\n' >&2; do :; done"#,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    let mut lines = std::io::BufReader::new(shell.stdout.take().unwrap());
    std::io::BufRead::read_line(&mut lines, &mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    std::process::exit(42);
}
