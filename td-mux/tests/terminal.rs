//! Real nested Linux PTYs with a disposable home and no provider account.
#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
use std::{
    fs,
    io::{Read, Write},
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    process::{Child, Command, ExitStatus},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};
use td_fs::TempDir;
use td_pty::{ChildCommand, Output, Pty};

#[path = "terminal/connect.rs"]
mod connect;
#[path = "terminal/reconnect.rs"]
mod reconnect;

const EXE: &str = env!("CARGO_BIN_EXE_td-mux");
const WAIT: Duration = Duration::from_secs(10);

struct Home(TempDir);
impl Home {
    fn new() -> Self {
        Self(TempDir::new("mux").unwrap())
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut process = Command::new(EXE);
        process
            .args(args)
            .current_dir(self.0.path())
            .env_clear()
            .env("HOME", self.0.path());
        process
    }
    fn control(&self, args: &[&str]) -> String {
        let result = self.command(args).output().unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }
    fn wait_for(&self, state: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let output = self.command(&["list"]).output().unwrap();
            if output.status.success() && output.stdout == state.as_bytes() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected {state:?}, got {output:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }
    fn client(&self, args: &[&str]) -> Client {
        self.launch(std::path::Path::new(EXE), args)
    }
    fn launch(&self, program: &std::path::Path, args: &[&str]) -> Client {
        self.launch_with(program, args, &[])
    }
    fn launch_with(
        &self,
        program: &std::path::Path,
        args: &[&str],
        labels: &[(&str, &str)],
    ) -> Client {
        let pty = Pty::open().unwrap();
        pty.resize(24, 80).unwrap();
        let mut environment = vec![
            ("HOME", self.0.to_str().unwrap()),
            ("TERM", "td-term"),
            ("MUX_OUTER", "not-for-shell"),
        ];
        environment.extend_from_slice(labels);
        let child = td_pty::spawn(
            &ChildCommand {
                program: program.into(),
                arguments: args.iter().map(Into::into).collect(),
                leads_session: true,
            },
            &environment,
            self.0.path(),
            pty.peer().unwrap(),
        )
        .unwrap();
        let (tx, rx) = mpsc::sync_channel(td_pty::MAX_OUTPUT_CHUNKS);
        td_pty::spawn_reader(
            pty.master().try_clone().unwrap(),
            tx,
            std::convert::identity,
            || {},
        )
        .unwrap();
        Client { child, pty, rx }
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.command(&["stop", "demo"]).output();
    }
}

struct Client {
    child: Child,
    pty: Pty,
    rx: Receiver<Output>,
}
impl Client {
    fn send(&self, bytes: &[u8]) {
        self.pty.master().write_all(bytes).unwrap();
    }
    fn await_output(&self, needle: &str) {
        let until = Instant::now() + WAIT;
        let mut out = Vec::new();
        loop {
            match self
                .rx
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(Output::Bytes(data)) => out.extend_from_slice(&data),
                ending => panic!(
                    "waiting for {needle:?}, got {ending:?} after {:?}",
                    String::from_utf8_lossy(&out)
                ),
            }
            if out.windows(needle.len()).any(|s| s == needle.as_bytes()) {
                return;
            }
            assert!(out.len() < 1024 * 1024 && Instant::now() < until);
        }
    }
    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(exit) = self.child.try_wait().unwrap() {
                return exit;
            }
            assert!(Instant::now() < deadline, "td-mux did not exit");
            thread::sleep(Duration::from_millis(25));
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn console_lists_and_attaches_without_a_tty_and_cannot_stop_the_owner() {
    use std::process::Stdio;
    let home = Home::new();
    let mut first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    let open = |request: &[u8]| {
        let mut peer = home
            .command(&["console"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        peer.stdin.as_mut().unwrap().write_all(request).unwrap();
        peer
    };
    let attach = b"\x01\x04demo\0\x18\0P";
    assert_eq!(
        open(b"\x01\0").wait_with_output().unwrap().stdout,
        b"demo\tattached\n\0"
    );
    assert_eq!(open(attach).wait_with_output().unwrap().stdout, b"B");
    first.send(b"\x1dd");
    first.wait();
    home.wait_for("demo\tdetached\n");
    for bad in [
        b"\x01S".as_slice(),
        b"\x01\x04../x\0\x18\0P",
        b"\x01\x04demo\0\0\0P",
    ] {
        assert!(!open(bad).wait().unwrap().success());
    }
    let mut peer = open(attach);
    let mut out = peer.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = out.read(&mut buf) {
            bytes.extend_from_slice(&buf[..n]);
            if bytes.windows(12).any(|p| p == b"console-live") {
                tx.send(bytes).unwrap();
                break;
            }
        }
    });
    let input = peer.stdin.as_mut().unwrap();
    input.write_all(b"G\0\x04\0\x20\0\x60").unwrap();
    let command = b"value=live; printf '\\033]2;inner\\007'; echo console-$value\r";
    input.write_all(&[b'K', 0, command.len() as u8]).unwrap();
    input.write_all(command).unwrap();
    let display = rx.recv_timeout(WAIT).unwrap();
    assert_eq!(display.first(), Some(&b'+'));
    assert!(!display.windows(2).any(|p| p == b"\x1b]"));
    input.write_all(b"K\0\x01\x1dK\0\x01d").unwrap();
    peer.wait().unwrap();
    home.wait_for("demo\tdetached\n");
    let mut again = home.client(&["attach", "demo"]);
    again.send(b"echo resumed-$value\r");
    again.await_output("resumed-live");
    again.send(b"exit\r");
    again.wait();
}

#[test]
fn title_only_output_is_composed_and_replayed_even_on_a_take_with_another_target() {
    let home = Home::new();
    let mut first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let title = format!("\x1b]2;{} [mux demo] · editing\x07", host.trim_end());
    first.send(b"/bin/sh -c 'printf \"\\033]2;editing\\007\"; read result'\r");
    first.await_output(&title);
    let mut second = home.client(&["open", "demo", "elsewhere"]);
    second.await_output(&title);
    assert!(first.wait().success());
    second.send(b"\x1dd");
    assert!(second.wait().success());
    home.wait_for("demo\tdetached\n");
    let mut third = home.client(&["attach", "demo"]);
    third.await_output(&title);
    third.send(b"ok\rexit 0\r");
    assert!(third.wait().success());
}

#[test]
fn here_keeps_the_sandbox_but_an_ssh_label_belongs_to_its_attachment() {
    let home = Home::new();
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    let prefix = format!("\x1b]2;{} [mux demo] [sandbox tools]", host.trim_end());
    let mut first = home.launch_with(
        EXE.as_ref(),
        &["new", "demo", "--here"],
        &[("TD_SANDBOX", "tools"), ("SSH_TTY", "/dev/pts/7")],
    );
    first.await_output(&format!("{prefix} [ssh]"));
    first.send(b"echo where-$TD_SANDBOX-$TD_MUX-$SSH_TTY-end\r");
    first.await_output("where-tools-demo--end");
    first.send(b"/bin/sh -c 'printf \"\\033]0;building\\007\"; read result'\r");
    first.await_output(&format!("{prefix} [ssh] · building\x07"));
    let mut local = home.client(&["open", "demo", "different"]);
    local.await_output(&format!("{prefix} · building\x07"));
    assert!(first.wait().success());
    local.send(b"ok\rexit 0\r");
    assert!(local.wait().success());
}

#[test]
fn actual_shell_survives_detach_disconnect_resize_and_reattach() {
    let home = Home::new();
    let mut first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    first.send(b"value=still; echo start-$value-$MUX_OUTER-clean\r");
    first.await_output("start-still--clean");
    assert_eq!(home.control(&["list"]), "demo\tattached\n");
    let mut busy = home.client(&["attach", "demo"]);
    assert!(!busy.wait().success());
    let mut duplicate = home.client(&["new", "demo", "--here"]);
    assert!(!duplicate.wait().success());
    first.send(b"\x1dd");
    first.await_output(td_mux_core::LEAVE);
    assert!(first.wait().success());
    home.wait_for("demo\tdetached\n");

    let mut second = home.client(&["attach", "demo"]);
    second.await_output("start-still--clean");
    second.pty.resize(32, 96).unwrap();
    second.await_output("\x1b[2J");
    second.send(b"echo second-$value\r");
    second.await_output("second-still");
    // Simulate SSH losing its PTY leader, with no detach sequence.
    second.child.kill().unwrap();
    second.wait();
    home.wait_for("demo\tdetached\n");
    let mut third = home.client(&["attach", "demo"]);
    third.await_output("second-still");
    third.send(b"echo last-$value\r");
    third.await_output("last-still");
    home.control(&["detach", "demo"]);
    assert!(third.wait().success());
    home.control(&["stop", "demo"]);
    home.wait_for("");
    assert!(!home.0.join(".td-mux/demo").exists());
}

#[test]
fn open_starts_enters_and_takes_a_session_and_the_loser_ends_well() {
    let home = Home::new();
    let open = &["open", "demo", "--here"];
    let mut first = home.client(open);
    first.await_output(td_mux_core::ENTER);
    first.send(b"value=kept; echo first-$value-$TD_MUX\r");
    first.await_output("first-kept-demo");
    // From another terminal, with nobody asked to detach.
    let mut second = home.client(open);
    second.await_output("first-kept-demo");
    first.await_output("demo was opened on another terminal");
    assert_eq!(first.wait().code(), Some(0));
    home.wait_for("demo\tattached\n");
    // A plain attach still takes nothing.
    assert_eq!(home.client(&["attach", "demo"]).wait().code(), Some(1));
    second.send(b"\x1dd");
    assert!(second.wait().success());
    home.wait_for("demo\tdetached\n");
    // Inside the session, its display would draw itself.
    let mut third = home.client(open);
    third.await_output("first-kept-demo");
    third.send(format!("HOME={} {EXE} open demo --here\r", home.0.display()).as_bytes());
    third.await_output("is inside that session");
    third.send(b"exit 0\r");
    assert!(third.wait().success());
    home.wait_for("");
}

#[test]
fn open_takes_a_session_from_a_viewer_that_reads_nothing() {
    let home = Home::new();
    let first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    first.send(b"\x1dd");
    home.wait_for("demo\tdetached\n");
    let mut dead = UnixStream::connect(home.0.join(".td-mux/demo")).unwrap();
    dead.write_all(&[1, b'A', 0, 24, 0, 80]).unwrap();
    home.wait_for("demo\tattached\n");
    let live = home.client(&["open", "demo", "--here"]);
    live.await_output(td_mux_core::ENTER);
    live.send(b"echo alive-$(echo again)\r");
    live.await_output("alive-again");
    // The dead one's keys arrive nowhere once it was displaced.
    let _ = dead.write_all(b"K\0\x05late\r");
    live.send(b"echo end-$(echo here)\r");
    live.await_output("end-here");
    let mut all = Vec::new();
    dead.set_read_timeout(Some(WAIT)).unwrap();
    let _ = dead.read_to_end(&mut all);
    assert_eq!(all.last(), Some(&2));
}

/// The owner is whatever td-mux started the session, which can be an older one.
#[test]
fn open_asks_an_owner_that_does_not_know_the_request_to_detach_first() {
    let home = Home::new();
    assert_eq!(home.control(&["list"]), "");
    let path = home.0.join(".td-mux/demo");
    let owner = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let served = thread::spawn(move || {
        let mut asked = Vec::new();
        loop {
            let (mut stream, _) = owner.accept().unwrap();
            let mut request = [0; 6];
            stream.read_exact(&mut request).unwrap();
            asked.push(request[1]);
            match request[1] {
                b'D' => stream.write_all(b"+").unwrap(),
                b'A' => {
                    stream.write_all(b"+old owner\0").unwrap();
                    return asked;
                }
                _ => {}
            }
        }
    });
    let mut client = home.client(&["open", "demo", "--here"]);
    client.await_output("old owner");
    assert!(client.wait().success());
    assert_eq!(served.join().unwrap(), b"tTDA");
}

#[test]
fn terminals_that_open_a_missing_session_together_share_one() {
    let home = Home::new();
    let mut clients: Vec<_> = (0..4)
        .map(|_| home.client(&["open", "demo", "--here"]))
        .collect();
    let deadline = Instant::now() + WAIT;
    // Each displaced one ends for good, so one is left, whoever came first.
    let mut ended = 0;
    while ended < 3 {
        assert!(Instant::now() < deadline, "{ended} ended");
        thread::sleep(Duration::from_millis(25));
        ended = 0;
        for client in &mut clients {
            if let Some(status) = client.child.try_wait().unwrap() {
                assert_eq!(status.code(), Some(0));
                ended += 1;
            }
        }
    }
    home.wait_for("demo\tattached\n");
}

#[test]
fn detached_output_is_modelled_and_restart_reclaims_a_stale_socket() {
    let home = Home::new();
    assert_eq!(home.control(&["list"]), "");
    let path = home.0.join(".td-mux/demo");
    let stale = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    drop(stale);
    let mut client = home.client(&["new", "demo", "--here"]);
    client.await_output(td_mux_core::ENTER);
    client.send(b"while [ ! -f go ]; do :; done; echo after-$(echo detach); echo ok >done\r\x1dd");
    assert!(client.wait().success());
    home.wait_for("demo\tdetached\n");
    fs::write(home.0.join("go"), "").unwrap();
    let deadline = Instant::now() + WAIT;
    while !home.0.join("done").exists() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let mut attached = home.client(&["attach", "demo"]);
    attached.await_output("after-detach");
    attached.send(b"exit 0\r");
    assert!(attached.wait().success());
    home.wait_for("");
}

#[test]
fn malformed_or_incomplete_client_never_owns_the_shell() {
    let home = Home::new();
    let mut first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    home.control(&["detach", "demo"]);
    first.wait();
    let path = home.0.join(".td-mux/demo");
    let mut stalled = UnixStream::connect(&path).unwrap();
    stalled.write_all(b"A").unwrap();
    home.wait_for("demo\tdetached\n");
    let mut raw = UnixStream::connect(&path).unwrap();
    raw.set_read_timeout(Some(WAIT)).unwrap();
    for byte in [1, b'A', 0, 24, 0, 80] {
        raw.write_all(&[byte]).unwrap();
    }
    let mut code = [0];
    raw.read_exact(&mut code).unwrap();
    assert_eq!(code, *b"+");
    raw.write_all(&[b'K', 255, 255]).unwrap();
    home.wait_for("demo\tdetached\n");
    let mut last = home.client(&["attach", "demo"]);
    last.await_output(td_mux_core::ENTER);
    last.send(b"exit 4\r");
    assert!(!last.wait().success());
    home.wait_for("");
}

#[test]
fn rejects_untrusted_path_wrong_modes_non_tty_and_command_arguments() {
    let home = Home::new();
    let dir = home.0.join(".td-mux");
    for args in [
        &["new", "demo", "--here"][..],
        &["new", "../demo", "--here"],
        &["new", "demo", "default", "extra"],
        &["new", "demo", "/bin/sh"],
        &["attach", "demo"],
        &["stop", "."],
    ] {
        assert!(!home.command(args).output().unwrap().status.success());
    }
    assert_eq!(home.control(&["list"]), "");
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!home.command(&["list"]).output().unwrap().status.success());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.join("demo");
    symlink(home.0.path(), &link).unwrap();
    assert!(!home.command(&["list"]).output().unwrap().status.success());
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(!home
        .command(&["stop", "demo"])
        .output()
        .unwrap()
        .status
        .success());
    fs::remove_file(&link).unwrap();
    fs::remove_dir(&dir).unwrap();
    symlink(home.0.path(), &dir).unwrap();
    assert!(!home.command(&["list"]).output().unwrap().status.success());
}

#[test]
#[ignore = "set TD_MUX_SSH_BIN to a directory with td-sshd, td-ssh and td-ssh-keygen"]
fn reattach_after_losing_a_real_ssh_connection() {
    let bin = reconnect::programs();
    let home = Home::new();
    let dir = home.0.path();
    symlink(EXE, dir.join("mux")).unwrap();
    let daemon = reconnect::Daemon::start(&home, "host");
    let port = daemon.port;
    fs::write(dir.join("known_hosts"), daemon.known_as(port)).unwrap();
    let launch = |cmd: &str| {
        home.launch(
            &bin.join("td-ssh"),
            &[
                "-t",
                "-F",
                "/dev/null",
                "-p",
                &port.to_string(),
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                &format!("UserKnownHostsFile={}/known_hosts", dir.display()),
                "-i",
                "client",
                "tester@127.0.0.1",
                cmd,
            ],
        )
    };
    let mut start = launch("exec ./mux new demo --here");
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    start.await_output(&format!("\x1b]2;{} [mux demo] [ssh]", host.trim_end()));
    start.send(b"value=connected; echo ssh-$value\r");
    start.await_output("ssh-connected");
    start.child.kill().unwrap();
    start.wait();
    home.wait_for("demo\tdetached\n");
    let mut reattach = launch("exec ./mux attach demo");
    reattach.await_output("ssh-connected");
    reattach.send(b"echo re$value\r");
    reattach.await_output("reconnected");
    reattach.send(b"\x1dd");
    assert!(reattach.wait().success());
    home.wait_for("demo\tdetached\n");
    home.control(&["stop", "demo"]);
}

#[test]
fn attachment_controls_still_work_with_a_slow_or_half_written_frame() {
    let home = Home::new();
    let mut first = home.client(&["new", "demo", "--here"]);
    first.await_output(td_mux_core::ENTER);
    first.send(b"\x1dd");
    assert!(first.wait().success());
    home.wait_for("demo\tdetached\n");
    let mut stalled = UnixStream::connect(home.0.join(".td-mux/demo")).unwrap();
    stalled.set_read_timeout(Some(WAIT)).unwrap();
    stalled.write_all(&[1, b'A', 0, 24, 0, 80]).unwrap();
    let mut ack = [0];
    stalled.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"+");
    // An incomplete keyboard packet must never reach the PTY.
    stalled.write_all(&[b'K', 0, 80]).unwrap();
    stalled.write_all(b"echo wrong > injected\r").unwrap();
    home.wait_for("demo\tattached\n");
    home.control(&["detach", "demo"]);
    let mut active = home.client(&["attach", "demo"]);
    active.await_output(td_mux_core::ENTER);
    active.send(b"echo all-$(echo clear)\r");
    active.await_output("all-clear");
    assert!(!home.0.join("injected").exists());
    home.control(&["stop", "demo"]);
    assert!(active.wait().success());
}

#[test]
fn a_session_past_the_last_is_refused_before_spawning_a_shell() {
    let home = Home::new();
    assert_eq!(home.control(&["list"]), "");
    let mut listeners = Vec::new();
    for n in 0..255 {
        let path = home.0.join(format!(".td-mux/t{n}"));
        listeners.push(UnixListener::bind(&path).unwrap());
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let last = home.client(&["new", "last", "--here"]);
    last.await_output(td_mux_core::ENTER);
    let mut client = home.client(&["new", "demo", "--here"]);
    client.await_output("256 sessions are open, the most there can be: end one");
    assert!(!client.wait().success());
    assert!(!home.0.join(".td-mux/demo").exists());
    drop(listeners);
}

#[test]
fn help_and_list_surface_write_failure() {
    let home = Home::new();
    assert!(!home
        .command(&["bogus", "demo"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!home.0.join(".td-mux").exists());
    let client = home.client(&["new", "demo", "--here"]);
    client.await_output(td_mux_core::ENTER);
    for cmd in ["help", "list"] {
        let answer = home
            .command(&[cmd])
            .stdout(fs::File::options().write(true).open("/dev/full").unwrap())
            .output()
            .unwrap();
        assert_eq!(answer.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&answer.stderr).contains("os error 28"),
            "{answer:?}"
        );
    }
}

#[test]
fn scrollback_and_final_output_reach_the_viewer() {
    let home = Home::new();
    let mut client = home.client(&["new", "demo", "--here"]);
    client.await_output(td_mux_core::ENTER);
    client.send(b"echo past-$(echo start)\r");
    client.await_output("past-start");
    client.send(b"for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28; do echo item-$i; done\r");
    client.await_output("item-28");
    client.send(b"\x1du");
    client.await_output("past-start");
    client.send(b"\x1dn");
    client.await_output("item-28");
    client.send(b"\x1dr");
    client.await_output("item-28");
    client.send(b"echo final-$(echo output); exit 0\r");
    client.await_output("final-output");
    assert!(client.wait().success());
}

#[test]
fn admission_waits_for_lock_and_other_unavailable_tasks_do_not_prevent_use() {
    let home = Home::new();
    assert_eq!(home.control(&["list"]), "");
    let path = home.0.join(".td-mux/idle");
    let _stuck = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let lock = fs::File::open(home.0.join(".td-mux")).unwrap();
    lock.lock().unwrap();
    let mut client = home.client(&["new", "demo", "--here"]);
    thread::sleep(Duration::from_millis(120));
    drop(lock);
    client.await_output(td_mux_core::ENTER);
    let list = home.control(&["list"]);
    assert!(
        list.contains("demo\tattached\n") && list.contains("idle\tunavailable\n"),
        "{list:?}"
    );
    thread::scope(|scope| {
        let ongoing = scope.spawn(|| home.control(&["list"]));
        home.control(&["stop", "demo"]);
        assert!(ongoing.join().unwrap().contains("idle\tunavailable\n"));
    });
    assert!(client.wait().success());
}

#[test]
fn preflight_bad_ancestors_and_socket_length_before_creating_the_directory() {
    let home = Home::new();
    let untrusted = home.0.join("unsafe-parent");
    fs::create_dir(&untrusted).unwrap();
    fs::set_permissions(&untrusted, fs::Permissions::from_mode(0o777)).unwrap();
    let length = 98 - home.0.to_str().unwrap().len() - 1;
    for path in [untrusted.join("home"), home.0.join("a".repeat(length))] {
        fs::create_dir(&path).unwrap();
        let answer = home.command(&["list"]).env("HOME", &path).output().unwrap();
        assert!(!answer.status.success(), "{answer:?}");
        assert!(!path.join(".td-mux").exists());
    }
}

#[test]
fn local_detach_leaves_the_screen_even_when_owner_cannot_read() {
    let home = Home::new();
    assert_eq!(home.control(&["list"]), "");
    let path = home.0.join(".td-mux/demo");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut client = home.client(&["attach", "demo"]);
    let deadline = Instant::now() + WAIT;
    let mut peer = loop {
        if let Ok((stream, _)) = listener.accept() {
            break stream;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    };
    peer.set_read_timeout(Some(WAIT)).unwrap();
    peer.read_exact(&mut [0; 6]).unwrap();
    peer.write_all(b"+").unwrap();
    client.await_output(td_mux_core::ENTER);
    // The owner remains connected and never checks for input EOF.
    client.send(b"\x1dd");
    client.await_output(td_mux_core::LEAVE);
    assert!(client.wait().success());
}
