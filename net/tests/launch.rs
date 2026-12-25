#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! td-launch end to end over the built td-net. This test binary is the
//! launched program: run with `TD_LAUNCH_TEST_MARK`, the
//! `launched_program` test checks what a launched application would see
//! and writes the mark, so a launch that never ran it fails rather than
//! passes; `TD_LAUNCH_TEST_EXIT` is the code it then exits with, and
//! `TD_LAUNCH_TEST_HOLD` keeps it running until it is killed.

#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;
use std::io::{Read, Write};
use std::net::TcpListener;

use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const TD_NET: &str = env!("CARGO_BIN_EXE_td-net");
const MARK: &str = "TD_LAUNCH_TEST_MARK";
const EXIT: &str = "TD_LAUNCH_TEST_EXIT";
const HOLD: &str = "TD_LAUNCH_TEST_HOLD";
/// Where the launched program writes the companion variables it was given.
const COMPANIONS: &str = "TD_LAUNCH_TEST_COMPANIONS";
/// Where the launched program records whether an egress relay answers in
/// its runtime directory.
const EGRESS: &str = "TD_LAUNCH_TEST_EGRESS";

fn scratch(tag: &str) -> temp_dir::TempDir {
    temp_dir::TempDir::new(&format!("td-launch-it-{tag}")).unwrap()
}

/// A fixture's directory for sockets, its runtime directory among them:
/// under `/tmp` and not `TMPDIR`, since a socket's path may have at most
/// 107 bytes and one too long ends the service like any refused start.
fn sockets() -> temp_dir::TempDir {
    temp_dir::TempDir::new_in(Path::new("/tmp"), "td-launch-it")
        .expect("sockets need a short path, so a directory in /tmp")
}

/// Installs the stand-in for td-mail, an example of this package: a whole
/// `cargo test` builds it beside td-net, one narrowed to this file does not.
fn install_mail_fixture(target: &Path) {
    let fixture = Path::new(TD_NET)
        .parent()
        .unwrap()
        .join("examples/mail-launcher-fixture");
    if let Err(e) = std::fs::copy(&fixture, target) {
        panic!(
            "{}: {e}; `cargo test --test launch` alone does not build it: run \
             `cargo build --manifest-path net/Cargo.toml --example mail-launcher-fixture` first",
            fixture.display()
        );
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run as the launched program: its runtime directory is the launch's own,
/// named by its pid, which is the launch's; its fetch socket answers; and
/// its display is the session's made absolute.
#[test]
fn launched_program() {
    let Some(mark) = std::env::var_os(MARK) else {
        return;
    };
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap());
    assert_eq!(
        runtime.file_name().unwrap().to_str().unwrap(),
        std::process::id().to_string()
    );
    let session = runtime.parent().unwrap();
    assert_eq!(session.file_name().unwrap(), "td-launch");
    let socket = runtime.join("td-fetch/socket");
    UnixStream::connect(&socket).unwrap();
    assert_eq!(
        Path::new(&std::env::var_os("WAYLAND_DISPLAY").unwrap()),
        session.parent().unwrap().join("wayland-9")
    );
    std::fs::write(&mark, socket.as_os_str().as_encoded_bytes()).unwrap();
    if let Ok(url) = std::env::var("TD_LAUNCH_TEST_FETCH_URL") {
        let mut fetch = UnixStream::connect(&socket).unwrap();
        fetch
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        fetch
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let public = if std::env::var_os("TD_LAUNCH_TEST_PUBLIC").is_some() {
            "public\n"
        } else {
            ""
        };
        let stream = if std::env::var_os("TD_LAUNCH_TEST_STREAM").is_some() {
            "stream\n"
        } else {
            ""
        };
        let unix = std::env::var("TD_LAUNCH_TEST_UNIX_REQUEST")
            .map(|path| format!("unix-socket {path}\n"))
            .unwrap_or_default();
        write!(
            fetch,
            "td-fetch 1\nmethod GET\nurl {url}\nlimit 1024\nredirects 0\n{public}{stream}{unix}body 0\n\n"
        )
        .unwrap();
        let mut response = String::new();
        fetch.take(4096).read_to_string(&mut response).unwrap();
        std::fs::write(
            std::env::var_os("TD_LAUNCH_TEST_FETCH_RESULT").unwrap(),
            response,
        )
        .unwrap();
    }

    if let Some(record) = std::env::var_os(EGRESS) {
        let egress = runtime.join("td-egress/socket");
        let served = UnixStream::connect(&egress).is_ok();
        std::fs::write(record, if served { "served" } else { "none" }).unwrap();
    }
    if let Some(record) = std::env::var_os(COMPANIONS) {
        let given = ["TD_AGENT_JAIL", "TD_AGENT_TXT"]
            .iter()
            .map(|var| match std::env::var_os(var) {
                Some(value) => format!("{var}={}\n", value.to_string_lossy()),
                None => format!("{var} unset\n"),
            })
            .collect::<String>();
        std::fs::write(record, given).unwrap();
    }
    if std::env::var_os(HOLD).is_some() {
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    if let Some(code) = std::env::var_os(EXIT) {
        std::process::exit(code.to_str().unwrap().parse().unwrap());
    }
}

/// `command` run as the launched program under `runtime`, its mark at
/// `mark`.
fn as_child<'a>(command: &'a mut Command, runtime: &Path, mark: &Path) -> &'a mut Command {
    command
        .args(["--exact", "launched_program", "--nocapture"])
        .env(MARK, mark)
        .env("XDG_RUNTIME_DIR", runtime)
        .env("WAYLAND_DISPLAY", "wayland-9")
        .env_remove("WAYLAND_SOCKET")
        .env_remove(EXIT)
        .env_remove(HOLD)
        .env_remove(COMPANIONS)
        .env_remove(EGRESS)
        .env_remove("TD_LAUNCH_TEST_FETCH_URL")
        .env_remove("TD_LAUNCH_TEST_FETCH_RESULT")
        .env_remove("TD_LAUNCH_TEST_PUBLIC")
        .stdin(Stdio::null())
}

fn launch(runtime: &Path, mark: &Path) -> Command {
    let mut command = Command::new(TD_NET);
    command.arg("launch").arg(std::env::current_exe().unwrap());
    as_child(&mut command, runtime, mark);
    command
}

/// The launch's runtime directory and the service's socket are gone, the
/// service having ended with its program.
fn nothing_served(runtime: &Path, mark: &Path) {
    let socket = PathBuf::from(std::fs::read_to_string(mark).unwrap());
    until("the service to remove its socket", || !socket.exists());
    until("the service to remove its directory", || {
        !socket.parent().unwrap().exists()
    });
    assert!(socket.starts_with(runtime.join("td-launch")));
}

#[test]
fn a_launch_serves_its_program_and_ends_with_it() {
    let base = scratch("launch");
    let (runtime, mark) = (sockets(), base.join("mark"));
    let status = launch(&runtime, &mark).status().unwrap();
    assert!(status.success(), "{status}");
    nothing_served(&runtime, &mark);
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn the_launch_exits_as_its_program_does() {
    let base = scratch("exit");
    let (runtime, mark) = (sockets(), base.join("mark"));
    let status = launch(&runtime, &mark).env(EXIT, "3").status().unwrap();
    assert_eq!(status.code(), Some(3));
    nothing_served(&runtime, &mark);
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn a_killed_program_takes_its_service_along() {
    let base = scratch("kill");
    let (runtime, mark) = (sockets(), base.join("mark"));
    let mut child = launch(&runtime, &mark)
        .env(HOLD, "1")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    until("the program to run", || mark.exists());
    let socket = PathBuf::from(std::fs::read_to_string(&mark).unwrap());
    UnixStream::connect(&socket).unwrap();
    child.kill().unwrap();
    let status: ExitStatus = child.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "the launch is the program");
    nothing_served(&runtime, &mark);
    // The next launch sweeps the killed one's directory.
    let leftover = socket.parent().unwrap().parent().unwrap().to_path_buf();
    std::fs::remove_file(&mark).unwrap();
    assert!(launch(&runtime, &mark).status().unwrap().success());
    assert!(!leftover.exists(), "swept");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn the_service_ends_when_its_parent_is_not_the_one_named() {
    let dir = sockets();
    let socket = dir.join("td-fetch/socket");
    // Its parent is this test, never pid 1.
    let mut service = Command::new(TD_NET)
        .args(["fetchd", "run", "--exit-with-parent", "1", "--socket"])
        .arg(&socket)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    until("the service to exit", || {
        service.try_wait().unwrap().is_some()
    });
    assert!(!socket.exists(), "its socket is removed");
    assert!(!socket.parent().unwrap().exists(), "and its directory");
}

#[test]
fn a_refused_start_removes_nothing_it_did_not_make() {
    let dir = sockets();
    let socket = dir.join("td-fetch/socket");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, b"not a socket").unwrap();
    let status = Command::new(TD_NET)
        .args(["fetchd", "run", "--exit-with-parent", "1", "--socket"])
        .arg(&socket)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    assert_eq!(std::fs::read(&socket).unwrap(), b"not a socket");
}

#[test]
fn a_program_is_a_path_and_one_that_cannot_run_leaves_nothing() {
    let base = scratch("refuse");
    let (runtime, mark) = (sockets(), base.join("mark"));
    let status = Command::new(TD_NET)
        .args(["launch", "td-news"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2), "a name is not looked up on PATH");
    let mut missing = Command::new(TD_NET);
    missing.arg("launch").arg(base.join("absent"));
    let status = as_child(&mut missing, &runtime, &mark)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let left: Vec<_> = std::fs::read_dir(runtime.join("td-launch"))
        .unwrap()
        .collect();
    assert!(left.is_empty(), "the launch's directory is removed");
    std::fs::remove_dir_all(&base).unwrap();
}

/// `command`'s status. A copy just written can be busy while another
/// test's fork still holds its write descriptor (ETXTBSY) until that
/// child execs, so that is retried.
fn status_of_a_fresh_copy(command: &mut Command) -> std::process::ExitStatus {
    let mut tries = 0;
    loop {
        match command.status() {
            Err(e) if e.raw_os_error() == Some(26) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            status => break status.unwrap(),
        }
    }
}

#[test]
fn a_link_named_for_an_application_launches_it_from_beside_the_binary() {
    let base = scratch("link");
    let (lib, bin) = (base.join("lib"), base.join("bin"));
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(TD_NET, lib.join("td-net")).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), lib.join("td-news")).unwrap();
    std::os::unix::fs::symlink(lib.join("td-net"), bin.join("td-news")).unwrap();
    let (runtime, mark) = (sockets(), base.join("mark"));
    let mut command = Command::new(bin.join("td-news"));
    let egress = base.join("egress");
    as_child(&mut command, &runtime, &mark).env(EGRESS, &egress);
    let status = status_of_a_fresh_copy(&mut command);
    assert!(status.success(), "{status}");
    nothing_served(&runtime, &mark);
    // No relay for an application that is not td-agent.
    assert_eq!(std::fs::read_to_string(&egress).unwrap(), "none");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn the_agent_is_given_its_companions_and_never_an_inherited_one() {
    let base = scratch("companions");
    let (lib, bin) = (base.join("lib"), base.join("bin"));
    std::fs::create_dir_all(&lib).unwrap();
    // The launch names what it finds beside its own resolved path.
    let lib = std::fs::canonicalize(&lib).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(TD_NET, lib.join("td-net")).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), lib.join("td-agent")).unwrap();
    std::fs::write(lib.join("td-jail"), b"").unwrap();
    std::os::unix::fs::symlink(lib.join("td-net"), bin.join("td-agent")).unwrap();
    let (runtime, mark, record) = (sockets(), base.join("mark"), base.join("record"));
    let mut command = Command::new(bin.join("td-agent"));
    let egress = base.join("egress");
    as_child(&mut command, &runtime, &mark)
        .env(EGRESS, &egress)
        .env(COMPANIONS, &record)
        .env("TD_AGENT_JAIL", "/stale/td-jail")
        .env("TD_AGENT_TXT", "/stale/td-txt");
    let status = status_of_a_fresh_copy(&mut command);
    assert!(status.success(), "{status}");
    // The jail beside it replaces the inherited one; the absent td-txt
    // takes the inherited one away.
    assert_eq!(
        std::fs::read_to_string(&record).unwrap(),
        format!(
            "TD_AGENT_JAIL={}\nTD_AGENT_TXT unset\n",
            lib.join("td-jail").display()
        )
    );
    // td-agent's launch serves the egress relay beside the fetch service.
    assert_eq!(std::fs::read_to_string(&egress).unwrap(), "served");
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn the_companions_are_listed_for_the_installer() {
    let output = Command::new(TD_NET)
        .args(["launch", "--companions"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "td-jail\ntd-txt\n"
    );
}

#[test]
fn the_names_are_listed_for_the_installer() {
    let output = Command::new(TD_NET)
        .args(["launch", "--names"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "td-agent\ntd-mail\ntd-news\ntd-web\n"
    );
}

#[test]
fn loopback_requires_explicit_launch_opt_in() {
    let base = scratch("loopback");
    let runtime = sockets();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let peer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("fixture accept: {e}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
            assert!(request.len() < 8192);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });
    for (name, allow, public) in [
        ("default", false, false),
        ("public", false, true),
        ("local", true, false),
    ] {
        let mark = base.join(format!("mark-{name}"));
        let result = base.join(format!("result-{name}"));
        let mut command = Command::new(TD_NET);
        command.arg("launch");
        if allow {
            command.arg("--allow-loopback");
        }
        command.arg(std::env::current_exe().unwrap());
        as_child(&mut command, &runtime, &mark);
        command
            .env("TD_LAUNCH_TEST_FETCH_URL", &url)
            .env("TD_LAUNCH_TEST_FETCH_RESULT", &result);
        if public {
            command.env("TD_LAUNCH_TEST_PUBLIC", "1");
        }
        assert!(command.status().unwrap().success());
        let response = std::fs::read_to_string(result).unwrap();
        if name == "local" {
            assert!(
                response.contains("status 200\n") && response.ends_with("ok"),
                "{response}"
            );
        } else {
            assert!(response.contains("error refused:"), "{response}");
        }
        nothing_served(&runtime, &mark);
    }
    peer.join().unwrap();
}

#[test]
fn rust_help_needs_no_home_configuration_or_download() {
    let output = Command::new(TD_NET)
        .args(["rust", "--help"])
        .env_remove("HOME")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .starts_with("usage: td-rust"));
    let output = Command::new(TD_NET)
        .args(["rust", "fetch", "unexpected"])
        .env_remove("HOME")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("take no arguments"));
}

/// Match install-apps' links: only td-mail's private requests can reach a
/// local account. A public request must not reuse that permission or agent.
#[test]
fn installed_mail_reaches_local_accounts_but_public_content_stays_blocked() {
    let base = scratch("mail-local");
    let lib = base.join("lib");
    let bin = base.join("bin");
    let runtime = sockets();
    for dir in [&lib, &bin] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::copy(TD_NET, lib.join("td-net")).unwrap();
    for name in ["td-mail", "td-news", "td-agent"] {
        if name == "td-mail" {
            install_mail_fixture(&lib.join(name));
        } else {
            std::fs::copy(std::env::current_exe().unwrap(), lib.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(lib.join("td-net"), bin.join(name)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    std::thread::scope(|scope| {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let peer = scope.spawn(move || {
            let mut accepted = 0;
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        accepted += 1;
                        stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                        stream.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
                        let mut request = Vec::new();
                        let mut byte = [0];
                        while !request.ends_with(b"\r\n\r\n") {
                            stream.read_exact(&mut byte).unwrap();
                            request.push(byte[0]);
                            assert!(request.len() < 8192);
                        }
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").unwrap();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        match stopped.recv_timeout(Duration::from_millis(10)) {
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (),
                            _ => return accepted,
                        }
                    }
                    Err(e) => panic!("fixture accept: {e}"),
                }
            }
        });
        // Drop during assertion unwinding also releases the scoped server.
        struct Stop(std::sync::mpsc::Sender<()>);
        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let stop = Stop(stop);
        for (index, (name, public, stream)) in [
            ("td-mail", false, false),
            ("td-mail", true, false),
            ("td-mail", false, true),
            ("td-mail", true, true),
            ("td-news", false, false),
            ("td-agent", false, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mark = base.join(format!("mark-{index}"));
            let result = base.join(format!("result-{index}"));
            let mut command = Command::new(bin.join(name));
            as_child(&mut command, &runtime, &mark);
            command.env("TD_LAUNCH_TEST_PROGRAM", std::env::current_exe().unwrap());
            command
                .env("TD_LAUNCH_TEST_FETCH_URL", &url)
                .env("TD_LAUNCH_TEST_FETCH_RESULT", &result)
                .env_remove("TD_LAUNCH_TEST_PUBLIC")
                .env_remove("TD_LAUNCH_TEST_STREAM");
            if public {
                command.env("TD_LAUNCH_TEST_PUBLIC", "1");
            }
            if stream {
                command.env("TD_LAUNCH_TEST_STREAM", "1");
            }
            assert!(status_of_a_fresh_copy(&mut command).success());
            let response = std::fs::read_to_string(result).unwrap();
            if name == "td-mail" && !public {
                assert!(
                    response.contains("status 200\n") && response.contains("ok"),
                    "{response}"
                );
                if stream {
                    assert!(response.ends_with("end\n"), "{response}");
                }
            } else {
                assert!(
                    response.contains("error refused:") && response.contains("loopback"),
                    "{response}"
                );
            }
            nothing_served(&runtime, &mark);
        }
        drop(stop);
        assert_eq!(peer.join().unwrap(), 2);
    });
}

#[test]
fn installed_mail_grants_only_its_exported_unix_path() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let base = scratch("unix-mail");
    let lib = base.join("lib");
    let bin = base.join("bin");
    let runtime = sockets();
    let endpoint = runtime.join("mail");
    for dir in [&lib, &bin] {
        std::fs::create_dir(dir).unwrap();
    }
    std::fs::copy(TD_NET, lib.join("td-net")).unwrap();
    install_mail_fixture(&lib.join("td-mail"));
    std::os::unix::fs::symlink(lib.join("td-net"), bin.join("td-mail")).unwrap();
    let listener = UnixListener::bind(&endpoint).unwrap();
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let peer = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(30);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("Unix fixture: {e}"),
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
            assert!(head.len() < 8192);
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .unwrap();
    });
    for (index, grant, public) in [(0, false, false), (1, true, true), (2, true, false)] {
        let mark = base.join(format!("mark-{index}"));
        let result = base.join(format!("result-{index}"));
        let mut command = Command::new(bin.join("td-mail"));
        as_child(&mut command, &runtime, &mark);
        command
            .env("TD_LAUNCH_TEST_PROGRAM", std::env::current_exe().unwrap())
            .env("TD_LAUNCH_TEST_FETCH_URL", "http://localhost/")
            .env("TD_LAUNCH_TEST_FETCH_RESULT", &result)
            .env("TD_LAUNCH_TEST_UNIX_REQUEST", &endpoint)
            .env_remove("TD_LAUNCH_TEST_UNIX_GRANT");
        if grant {
            command.env("TD_LAUNCH_TEST_UNIX_GRANT", &endpoint);
        }
        if public {
            command.env("TD_LAUNCH_TEST_PUBLIC", "1");
        }
        assert!(status_of_a_fresh_copy(&mut command).success());
        let response = std::fs::read_to_string(result).unwrap();
        if grant && !public {
            assert!(response.contains("status 200\n"), "{response}");
        } else {
            assert!(response.contains("error refused:"), "{response}");
        }
        nothing_served(&runtime, &mark);
    }
    peer.join().unwrap();
}
