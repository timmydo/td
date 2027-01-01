//! Host integration (DESIGN.md section 9): `td-ssh` against `td-sshd
//! --single-user` on loopback, unprivileged, with the jail's seccomp filter on.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::ffi::OsStr;
use std::fs;
use std::io::{PipeWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};
use td_fs::TempDir;
use td_ssh::client::signed_auth_data_in;
use td_ssh::conn;
use td_ssh::kex::{self, Kex, KexEnvironment, RandomSource, Role, DEFAULT_KEX};
use td_ssh::keyfile::{PrivateKey, PrivateKeyFile, PublicKey};
use td_ssh::msg;
use td_ssh::packet::{exchange_versions, PacketReader, PacketWriter, IDENTIFICATION};
use td_ssh::wire::{Reader, Writer};

const SSH: &str = env!("CARGO_BIN_EXE_td-ssh");
const SSHD: &str = env!("CARGO_BIN_EXE_td-sshd");
const KEYGEN: &str = env!("CARGO_BIN_EXE_td-ssh-keygen");
const USER: &str = "tester";
const DEADLINE: Duration = Duration::from_secs(20);
/// Far past what this binary takes. A child that hangs must fail the suite, not
/// hold it for ever.
const WATCHDOG: Duration = Duration::from_secs(600);

fn start_watchdog() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            std::thread::sleep(WATCHDOG);
            eprintln!("tests/server.rs: still running after {WATCHDOG:?}; a child has hung");
            std::process::exit(101);
        });
    });
}

/// Every child goes through here: the watchdog is running, and stdin is nothing it
/// could wait on, unless its test says otherwise.
fn test_command(program: impl AsRef<OsStr>) -> Command {
    start_watchdog();
    let mut command = std::process::Command::new(program);
    command.stdin(Stdio::null());
    command
}

struct Server {
    _dir: TempDir,
    root: PathBuf,
    home: PathBuf,
    port: u16,
    log: PathBuf,
    child: Child,
    /// Waits on `death_pipe`. The test's death, however it comes, closes that pipe
    /// and this ends the daemon. A test cannot have the kernel do it, which takes
    /// `PR_SET_PDEATHSIG` before an exec and so `unsafe`. Needs a `kill` on the host:
    /// where there is none, the sandbox's end is what ends the daemon.
    warden: Child,
    death_pipe: Option<PipeWriter>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.death_pipe = None;
        let _ = self.warden.wait();
    }
}

/// What ends `daemon` when this process has gone.
fn warden_of(daemon: u32) -> (Child, PipeWriter) {
    let (reader, writer) = std::io::pipe().unwrap();
    let warden = test_command("/bin/sh")
        .args(["-c", "read _; kill \"$1\" 2>/dev/null", "warden"])
        .arg(daemon.to_string())
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (warden, writer)
}

fn keygen(path: &Path, algorithm: &str) {
    let output = test_command(KEYGEN)
        .args(["-q", "-t", algorithm, "-N", "", "-f"])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

struct Options<'a> {
    listen: &'a str,
    /// Started by a shell that clears its umask, as nothing stops a parent doing.
    umask_zero: bool,
    /// Appended to the policy, with `{root}` naming the test's directory.
    extra: &'a str,
    login_grace: u32,
}

/// For the test of the grace bound itself.
const SHORT_GRACE: u32 = 2;

/// Every other test's: far past anything a test waits for, so a login on a loaded
/// host is not cut short by it, and only the connection ending can be what ends a
/// monitor or gives a slot back.
const LONG_GRACE: u32 = 120;

fn start(extra_config: &str) -> Server {
    start_with(&Options {
        listen: "127.0.0.1",
        umask_zero: false,
        extra: extra_config,
        login_grace: LONG_GRACE,
    })
}

fn start_with_grace(login_grace: u32) -> Server {
    start_with(&Options {
        listen: "127.0.0.1",
        umask_zero: false,
        extra: "",
        login_grace,
    })
}

fn start_with(options: &Options<'_>) -> Server {
    start_with_keys(options, "ed25519")
}

fn start_with_keys(options: &Options<'_>, algorithm: &str) -> Server {
    let dir = TempDir::new("td-sshd-it").unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.join("home");
    let ssh_dir = home.join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    keygen(&root.join("host"), algorithm);
    keygen(&root.join("client"), algorithm);
    keygen(&root.join("stranger"), "ed25519");
    fs::copy(root.join("client.pub"), ssh_dir.join("authorized_keys")).unwrap();
    fs::set_permissions(
        ssh_dir.join("authorized_keys"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let config = root.join("sshd_config");
    fs::write(
        &config,
        format!(
            "Port 0\nListenAddress {}\nHostKey {}\nAuthorizedKeysFile .ssh/authorized_keys\nPermitRootLogin no\nLoginGraceTime {}\nMaxAuthTries 3\nMaxSessions 4\n{}",
            options.listen,
            root.join("host").display(),
            options.login_grace,
            options.extra.replace("{root}", root.to_str().unwrap()),
        ),
    )
    .unwrap();
    let log = root.join("log");
    let mut command = if options.umask_zero {
        let mut wrapper = test_command("/bin/sh");
        wrapper.args(["-c", "umask 0; exec \"$0\" \"$@\"", SSHD]);
        wrapper
    } else {
        test_command(SSHD)
    };
    let child = command
        .arg("-f")
        .arg(&config)
        .args(["--single-user", USER])
        .env("HOME", &home)
        .env("SHELL", "/bin/sh")
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    // Before anything else can fail: the daemon must not outlive this.
    let (warden, death_pipe) = warden_of(child.id());
    let start = Instant::now();
    let port = loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        if let Some(rest) = text.split("listening on port ").nth(1) {
            break rest.split_whitespace().next().unwrap().parse().unwrap();
        }
        assert!(start.elapsed() < DEADLINE, "no port in {text:?}");
        std::thread::sleep(Duration::from_millis(10));
    };
    Server {
        _dir: dir,
        root,
        home,
        port,
        log,
        child,
        warden,
        death_pipe: Some(death_pipe),
    }
}

impl Server {
    fn ssh(&self, key: &str) -> Command {
        let mut command = self.ssh_default();
        command.arg("-i").arg(self.root.join(key));
        command
    }

    fn ssh_default(&self) -> Command {
        let mut command = test_command(SSH);
        command
            .args(["-F", "/dev/null", "-p"])
            .arg(self.port.to_string())
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=accept-new",
            ])
            .arg("-o")
            .arg(format!(
                "UserKnownHostsFile={}",
                self.root.join("known_hosts").display()
            ));
        command
    }

    fn run(&self, command_line: &str) -> Output {
        self.ssh("client")
            .arg(format!("{USER}@127.0.0.1"))
            .arg(command_line)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn set_authorized_line(&self, prefix: &str) {
        let key = fs::read_to_string(self.root.join("client.pub")).unwrap();
        fs::write(
            self.home.join(".ssh/authorized_keys"),
            format!("{prefix}{key}"),
        )
        .unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The child's `PATH` is `/bin`, which on a build host may hold no utilities, so
/// these commands name nothing but the shell's built-ins.
#[test]
fn lost_local_output_overrides_a_successful_remote_exit() {
    let server = start("");
    let full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    for (destination, errno) in [(full, 28), (fs::File::open("/dev/null").unwrap(), 9)] {
        let output = server
            .ssh("client")
            .args(["tester@127.0.0.1", "printf audit"])
            .stdout(destination)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(255));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("write local stdout") && error.contains(&format!("os error {errno}")),
            "{error}"
        );
    }
}

#[test]
fn exec_status_stderr_and_environment() {
    let server = start("");
    let output = server.run("echo hello; echo oops >&2; exit 42");
    assert_eq!(stdout(&output), "hello\n");
    // The first connection also says it recorded the host key.
    assert!(stderr(&output).ends_with("oops\n"), "{}", stderr(&output));
    assert_eq!(output.status.code(), Some(42));

    // Not TERM: a shell that finds it unset may invent one for itself.
    let output = server.run("echo \"$HOME|$USER|$LOGNAME|$SHELL|$PATH|$SSH_TTY|$PWD\"");
    assert_eq!(
        stdout(&output),
        format!(
            "{home}|{USER}|{USER}|/bin/sh|/bin||{home}\n",
            home = server.home.display()
        ),
        "{}",
        stderr(&output)
    );
    let output = server.run("echo \"$SSH_CONNECTION\"");
    let connection = stdout(&output);
    let fields: Vec<&str> = connection.split_whitespace().collect();
    assert_eq!(fields.len(), 4, "{connection}");
    assert_eq!(fields[0], "127.0.0.1");
    assert_eq!(fields[3], server.port.to_string());
}

#[test]
fn a_killed_child_is_a_failure_at_the_client() {
    let server = start("");
    let output = server.run("kill -TERM $$");
    assert_ne!(output.status.code(), Some(0));
}

#[test]
fn the_socket_and_signer_never_reach_a_child() {
    let server = start("");
    // The shell itself may hold the directory it is in or lists, under any number.
    // Built-ins only, as `/bin` may be empty.
    let output = server.run(
        "cd /proc/self/fd && for f in *; do \
         if test -p $f; then echo $f pipe; elif test -d $f; then echo $f directory; \
         elif test -L $f; then echo $f other; else echo $f closed; fi; done",
    );
    let fds = stdout(&output);
    assert!(fds.lines().count() >= 3, "{fds}");
    for line in fds.lines() {
        let allowed = match line.split_once(' ') {
            Some(("0" | "1" | "2", kind)) => kind == "pipe",
            Some((_, kind)) => matches!(kind, "directory" | "closed"),
            None => false,
        };
        assert!(allowed, "{fds}");
    }
    for (name, wanted) in [("0", "pipe:"), ("1", "pipe:"), ("2", "pipe:")] {
        let output = server.run(&format!(
            "cd /proc/self/fd; if test -p {name}; then echo {wanted}; else echo other; fi"
        ));
        assert_eq!(stdout(&output).trim(), wanted, "{name}");
    }
}

#[test]
fn stdin_reaches_the_child_and_eof_is_delivered() {
    let server = start("");
    let mut child = server
        .ssh("client")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("while read -r line; do echo \"got $line\"; done; echo done")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"a\nb\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(stdout(&output), "got a\ngot b\ndone\n");
}

#[test]
fn composite_host_and_user_authenticate_and_rekey() {
    composite_login("mldsa87-p384", td_ssh::signature::HYBRID, true);
}

#[test]
fn opt_in_ed448_host_and_user_authenticate_and_rekey() {
    composite_login("mldsa87-ed448", td_ssh::signature::ED448, false);
}

fn composite_login(key_type: &str, algorithm: &'static str, enabled_by_default: bool) {
    let server = start_with_keys(
        &Options {
            listen: "127.0.0.1",
            umask_zero: false,
            extra: "",
            login_grace: LONG_GRACE,
        },
        key_type,
    );
    let output = server
        .ssh("client")
        .args([
            "-o",
            &format!("HostKeyAlgorithms={algorithm}"),
            "-o",
            &format!("PubkeyAcceptedAlgorithms={algorithm}"),
        ])
        .arg(format!("{USER}@127.0.0.1"))
        .arg("echo composite")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        stderr(&output),
        server.log()
    );
    assert_eq!(output.stdout, b"composite\n");
    // Request the second exchange while the authenticated session is idle.
    let mut client = RawClient::connect_with(server.port, &[algorithm]);
    client.login(&load_key(&server.root.join("client")));
    let mut rekey = Kex::resume(
        Role::Client,
        IDENTIFICATION,
        &client.server_version,
        client.session_id,
    );
    rekey.set_host_algorithms(&UNLIMITED, &[algorithm]).unwrap();
    let mut env = ClientEnv(RandomSource(fs::File::open("/dev/urandom").unwrap()));
    assert_eq!(
        conn::initial_kex(&mut client.reader, &mut client.writer, &mut rekey, &mut env).unwrap(),
        client.session_id
    );
    client.open_session(u32::MAX);
    let pin = fs::read_to_string(server.root.join("known_hosts")).unwrap();
    assert_eq!(pin.split_whitespace().nth(1), Some(algorithm));
    assert_eq!(
        server.run("echo pinned").status.success(),
        enabled_by_default
    );
    if !enabled_by_default {
        let keygen = test_command(KEYGEN)
            .env("HOME", &server.home)
            .args(["-q", "-t", key_type, "-N", "", "-C", "default-ed448"])
            .output()
            .unwrap();
        assert!(keygen.status.success(), "{}", stderr(&keygen));
        let path = server.home.join(".ssh/id_mldsa87_ed448.pub");
        let fingerprint = test_command(KEYGEN)
            .args(["-l", "-f"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(fingerprint.status.success());
        assert!(stdout(&fingerprint).starts_with("704 SHA256:"));
        assert!(stdout(&fingerprint).contains("default-ed448 (MLDSA87-ED448)"));
        fs::copy(&path, server.home.join(".ssh/authorized_keys")).unwrap();
        let output = server
            .ssh_default()
            .env("HOME", &server.home)
            .args([
                "-o",
                "HostKeyAlgorithms=+ssh-mldsa87-ed448",
                "-o",
                "PubkeyAcceptedAlgorithms=+ssh-mldsa87-ed448",
            ])
            .arg(format!("{USER}@127.0.0.1"))
            .arg("echo default-identity")
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(output.stdout, b"default-identity\n");
    }
    for restriction in [
        "HostKeyAlgorithms=ssh-ed25519",
        "PubkeyAcceptedAlgorithms=ssh-ed25519",
    ] {
        let output = server
            .ssh("client")
            .args(["-o", restriction])
            .arg(format!("{USER}@127.0.0.1"))
            .arg("echo unexpected")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{restriction}");
    }
}

/// Rekeys many times in a transfer through the client's byte limit, with data
/// moving both ways, which exercises the signer's rate limit too.
#[test]
fn a_large_transfer_survives_forced_rekeys() {
    let server = start("");
    let payload: Vec<u8> = (0..4 * 1024 * 1024u32)
        .map(|index| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let source = server.root.join("payload");
    fs::write(&source, &payload).unwrap();

    // Up: the shell has only its built-ins to read with, so it discards the bytes
    // and the point is that the transport carried every one of them.
    let output = server
        .ssh("client")
        .args(["-v", "-o", "RekeyLimit=256K"])
        .arg(format!("{USER}@127.0.0.1"))
        .arg("while read -r line; do :; done; echo up-done")
        .stdin(fs::File::open(&source).unwrap())
        .output()
        .unwrap();
    assert_eq!(stdout(&output), "up-done\n", "{}", stderr(&output));
    assert!(rekeys_reported(&output) >= 2, "{}", stderr(&output));

    // Down: a shell loop writing about 2 MiB under a lower limit.
    let line = "x".repeat(1024);
    let output = server
        .ssh("client")
        .args(["-v", "-o", "RekeyLimit=128K"])
        .arg(format!("{USER}@127.0.0.1"))
        .arg(format!(
            "i=0; while test $i -lt 2048; do echo {line}; i=$((i+1)); done"
        ))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(output.stdout.len(), 2048 * 1025);
    assert!(output
        .stdout
        .chunks(1025)
        .all(|row| row.last() == Some(&b'\n')));
    // This fits inside the signer's one-second limit, so a receive-side rekey
    // completing at all is what this shows: 128K alone triggered it.
    assert!(rekeys_reported(&output) >= 1, "{}", stderr(&output));
}

/// What `-v` says at the end of a connection.
fn rekeys_reported(output: &Output) -> u32 {
    stderr(output)
        .lines()
        .find_map(|line| {
            line.strip_prefix("debug1: rekeyed ")?
                .strip_suffix(" times")?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

#[test]
fn a_terminal_gets_the_ssh_alias_until_the_peer_sets_a_title() {
    let server = start("");
    let pty = td_pty::Pty::open().unwrap();
    pty.resize(24, 80).unwrap();
    let launch = || {
        let mut session = server.ssh("client");
        session
            .args(["-t", "-o", "HostName=127.0.0.1"])
            .arg(format!("{USER}@build"))
            .arg("echo remote")
            .stdin(pty.peer().unwrap())
            .env("TERM", "td-term");
        session
    };
    let interactive = launch().stdout(pty.peer().unwrap()).output().unwrap();
    assert!(interactive.status.success(), "{}", stderr(&interactive));
    const TITLE: &[u8] = b"\x1b]2;build [ssh]\x07";
    let mut received = [0; TITLE.len()];
    pty.master().read_exact(&mut received).unwrap();
    assert_eq!(&received, TITLE);
    let redirected = launch().output().unwrap();
    assert!(redirected.status.success(), "{}", stderr(&redirected));
    assert_eq!(redirected.stdout, b"remote\r\n");
}

#[test]
fn a_pty_session_gets_a_controlling_terminal() {
    let server = start("");
    let output = server
        .ssh("client")
        .arg("-tt")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("echo \"[$SSH_TTY][$TERM]\"; test -t 0 && test -t 1 && test -t 2 && echo all-tty")
        .stdin(Stdio::null())
        .env("TERM", "vt100")
        .output()
        .unwrap();
    let text = stdout(&output);
    assert!(text.contains("[/dev/pts/"), "{text}{}", stderr(&output));
    assert!(text.contains("][vt100]"), "{text}");
    assert!(text.contains("all-tty"), "{text}");
}

#[test]
fn a_refused_tty_is_only_a_lack_of_one() {
    let server = start("Match User tester\n\tPermitTTY no\n");
    let output = server
        .ssh("client")
        .arg("-tt")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("test -t 0 && echo has-tty || echo no-tty")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(stdout(&output).contains("no-tty"), "{}", stderr(&output));
}

#[test]
fn another_key_or_account_is_permission_denied() {
    let server = start("");
    let output = server
        .ssh("stranger")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("true")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(255));
    assert!(
        stderr(&output).contains("Permission denied (publickey)."),
        "{}",
        stderr(&output)
    );
    let output = server
        .ssh("client")
        .arg("someone-else@127.0.0.1")
        .arg("true")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(255));
    assert!(stderr(&output).contains("Permission denied (publickey)."));
}

#[test]
fn authorized_keys_options_are_honoured_and_unknown_ones_refuse() {
    let server = start("");
    server.set_authorized_line("command=\"echo forced:$SSH_ORIGINAL_COMMAND\" ");
    assert_eq!(stdout(&server.run("asked")), "forced:asked\n");

    server.set_authorized_line("environment=\"A=b\" ");
    assert_eq!(server.run("true").status.code(), Some(255));

    server.set_authorized_line("from=\"10.9.9.9\" ");
    assert_eq!(server.run("true").status.code(), Some(255));

    server.set_authorized_line("from=\"127.0.0.*\" ");
    assert_eq!(server.run("true").status.code(), Some(0));

    server.set_authorized_line("restrict ");
    let output = server
        .ssh("client")
        .arg("-tt")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("test -t 0 && echo has-tty || echo no-tty")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(stdout(&output).contains("no-tty"));
}

#[test]
fn force_command_overrides_a_key_command_and_a_shell() {
    let server = start("Match User tester\n\tForceCommand echo admin:$SSH_ORIGINAL_COMMAND\n");
    server.set_authorized_line("command=\"echo key\" ");
    assert_eq!(stdout(&server.run("asked")), "admin:asked\n");
}

#[test]
fn strict_modes_refuse_a_writable_key_file_and_log_why() {
    let server = start("");
    let path = server.home.join(".ssh/authorized_keys");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();
    assert_eq!(server.run("true").status.code(), Some(255));
    assert!(
        server.log().contains("bad ownership or modes"),
        "{}",
        server.log()
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&server.home, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(server.run("true").status.code(), Some(255));
    fs::set_permissions(&server.home, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(server.run("true").status.code(), Some(0));
}

#[test]
fn acceptance_is_logged_with_the_fingerprint() {
    let server = start("");
    assert!(server.run("true").status.success());
    let printed = test_command(KEYGEN)
        .arg("-l")
        .arg("-f")
        .arg(server.root.join("client.pub"))
        .output()
        .unwrap();
    let line = String::from_utf8_lossy(&printed.stdout).into_owned();
    let fingerprint = line.split_whitespace().nth(1).unwrap().to_string();
    let log = server.log();
    assert!(
        log.contains(&format!(
            "Accepted publickey for {USER} from 127.0.0.1 port "
        )) && log.contains(&format!("ssh2: ED25519 {fingerprint}")),
        "{log}"
    );
}

fn read_banner(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut banner = Vec::new();
    let mut byte = [0u8; 1];
    while banner.last() != Some(&b'\n') {
        if stream.read(&mut byte).unwrap() == 0 {
            break;
        }
        banner.push(byte[0]);
    }
    String::from_utf8_lossy(&banner).into_owned()
}

fn status_of(pid: &str) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/status")).ok()
}

fn field<'a>(status: &'a str, name: &str) -> Option<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        .map(str::trim)
}

fn filter_count(status: &str) -> Option<u32> {
    field(status, "Seccomp_filters")?.parse().ok()
}

fn children_of(parent: u32) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if let Some(status) = status_of(&name) {
            if field(&status, "PPid") == Some(parent.to_string().as_str()) {
                found.push(name);
            }
        }
    }
    found
}

/// The worker holding a pre-auth connection is really inside the filter, which
/// also proves the raw `prctl` and `seccomp` layer against a real kernel.
#[test]
fn the_pre_auth_worker_runs_under_seccomp_and_no_new_privs() {
    let server = start("");
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    assert!(read_banner(&mut stream).starts_with("SSH-2.0-tdssh"));
    let monitor = children_of(server.child.id());
    assert_eq!(monitor.len(), 1, "{monitor:?}");
    let worker = children_of(monitor[0].parse().unwrap());
    assert_eq!(worker.len(), 1, "{worker:?}");
    let status = status_of(&worker[0]).unwrap();
    let inherited = filter_count(&status_of("self").unwrap()).unwrap();
    assert_eq!(field(&status, "Seccomp"), Some("2"), "{status}");
    assert_eq!(filter_count(&status), Some(inherited + 1), "{status}");
    assert_eq!(field(&status, "NoNewPrivs"), Some("1"), "{status}");
    assert_eq!(field(&status, "Threads"), Some("1"), "{status}");
    // Standard three, the socket's two clones, the monitor's clone, /dev/random.
    let fds = fs::read_dir(format!("/proc/{}/fd", worker[0]))
        .unwrap()
        .count();
    assert_eq!(
        fds, 7,
        "the worker holds only what it opened before the jail"
    );
}

/// The signer takes the worker's jail; only the session is outside it.
#[test]
fn after_authentication_the_signer_is_jailed_and_no_worker_remains() {
    let server = start("");
    let mut child = server
        .ssh("client")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("read -r line; echo $line")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let baseline = status_of("self").unwrap();
    let inherited = filter_count(&baseline).unwrap();
    let signer = loop {
        let log = server.log();
        let stage = children_of(server.child.id());
        if log.contains("Accepted publickey") && stage.len() == 1 {
            let status = status_of(&stage[0]).unwrap_or_default();
            if field(&status, "Seccomp") == Some("2")
                && filter_count(&status) == Some(inherited + 1)
            {
                break stage[0].clone();
            }
        }
        assert!(start.elapsed() < DEADLINE, "no jailed signer: {log}");
        std::thread::sleep(Duration::from_millis(10));
    };
    let status = status_of(&signer).unwrap();
    assert_eq!(field(&status, "NoNewPrivs"), Some("1"));
    let session = children_of(signer.parse().unwrap());
    assert_eq!(session.len(), 1, "{session:?}");
    let session_status = status_of(&session[0]).unwrap();
    assert_eq!(
        field(&session_status, "Seccomp"),
        field(&baseline, "Seccomp")
    );
    assert_eq!(filter_count(&session_status), Some(inherited));
    child.stdin.take().unwrap().write_all(b"bye\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(stdout(&output), "bye\n");
}

#[test]
fn login_grace_time_is_absolute_and_ends_the_connection() {
    let server = start_with_grace(SHORT_GRACE);
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    assert!(read_banner(&mut stream).starts_with("SSH-2.0-tdssh"));
    stream.write_all(b"SSH-2.0-silent\r\n").unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let start = Instant::now();
    let mut sink = [0u8; 4096];
    loop {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        assert!(start.elapsed() < Duration::from_secs(9), "still open");
    }
    assert!(
        start.elapsed() < Duration::from_secs(9),
        "grace of 2 seconds took {:?}",
        start.elapsed()
    );
}

#[test]
fn the_per_source_cap_closes_excess_connections_before_any_byte() {
    let server = start("");
    let mut held = Vec::new();
    for _ in 0..8 {
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        assert!(read_banner(&mut stream).starts_with("SSH-2.0-tdssh"));
        held.push(stream);
    }
    let mut excess = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    excess
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut byte = [0u8; 1];
    assert!(matches!(excess.read(&mut byte), Ok(0) | Err(_)));
    // Releasing one reopens a slot.
    drop(held.pop());
    let start = Instant::now();
    loop {
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        if matches!(stream.read(&mut byte), Ok(1)) {
            break;
        }
        assert!(start.elapsed() < DEADLINE, "the slot never reopened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_config_test_and_print_modes() {
    let server = start("");
    let config = server.root.join("sshd_config");
    let tested = test_command(SSHD)
        .args(["-t", "-f"])
        .arg(&config)
        .args(["--single-user", USER])
        .output()
        .unwrap();
    assert!(tested.status.success(), "{tested:?}");
    let printed = test_command(SSHD)
        .args(["-T", "-f"])
        .arg(&config)
        .args(["--single-user", USER, "-C", "user=tester,addr=127.0.0.1"])
        .output()
        .unwrap();
    let text = stdout(&printed);
    for line in ["permitrootlogin no", "passwordauthentication no"] {
        assert!(text.lines().any(|seen| seen == line), "{line}: {text}");
    }
    fs::write(&config, "Port 22\nNotAKeyword x\n").unwrap();
    let refused = test_command(SSHD)
        .args(["-t", "-f"])
        .arg(&config)
        .args(["--single-user", USER])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("notakeyword"), "{refused:?}");
}

#[test]
fn a_loose_host_key_stops_the_server_starting() {
    let server = start("");
    let config = server.root.join("sshd_config");
    fs::set_permissions(server.root.join("host"), fs::Permissions::from_mode(0o640)).unwrap();
    let refused = test_command(SSHD)
        .arg("-f")
        .arg(&config)
        .args(["--single-user", USER])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("host key"), "{refused:?}");
}

#[test]
fn single_user_is_refused_as_root() {
    let uid = fs::metadata("/proc/self").unwrap().uid();
    if uid != 0 {
        return;
    }
    let refused = test_command(SSHD)
        .args(["-t", "-f", "/dev/null", "--single-user", "x"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("refused as root"));
}

/// Every removed client feature is refused.
#[test]
fn removed_client_features_exit_255() {
    for flag in ["-A", "-X", "-Y", "-f", "-M", "-C"] {
        let output = test_command(SSH)
            .args(["-F", "/dev/null", flag, "x@127.0.0.1", "true"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(255), "{flag}");
    }
    for flag in ["-L", "-R", "-D", "-J", "-W"] {
        let output = test_command(SSH)
            .args(["-F", "/dev/null", flag, "1:2:3", "x@127.0.0.1", "true"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(255), "{flag}");
    }
}

struct ClientEnv(RandomSource<fs::File>);

impl KexEnvironment for ClientEnv {
    fn admission(&self) -> &td_alloc::Alloc {
        &UNLIMITED
    }
    fn random(&mut self, out: &mut [u8]) -> td_ssh::error::Result<()> {
        self.0.fill(out)
    }

    fn host_key_blob(&mut self) -> td_ssh::error::Result<Vec<u8>> {
        Err(td_ssh::error::Error::protocol("the client has no host key"))
    }

    fn sign(
        &mut self,
        _hash: &td_ssh::kex::ExchangeHash,
        _transcript: &td_ssh::kex::Transcript<'_>,
    ) -> td_ssh::error::Result<Vec<u8>> {
        Err(td_ssh::error::Error::protocol("the client signs no hash"))
    }

    fn check_host_key(&mut self, _blob: &[u8]) -> td_ssh::error::Result<()> {
        Ok(())
    }
}

/// A client that sends exactly the packets its test names, past key exchange.
struct RawClient {
    reader: PacketReader<TcpStream>,
    writer: PacketWriter<TcpStream>,
    session_id: td_ssh::kex::ExchangeHash,
    server_version: String,
}

impl RawClient {
    fn connect(port: u16) -> Self {
        Self::connect_with(port, td_ssh::signature::ALGORITHMS)
    }
    fn connect_with(port: u16, algorithms: &[&'static str]) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_read_timeout(Some(DEADLINE)).unwrap();
        let server_version = exchange_versions(&mut stream, true).unwrap();
        let mut engine = Kex::new(
            Role::Client,
            IDENTIFICATION,
            &server_version,
            DEFAULT_KEX.to_vec(),
        );
        engine.set_host_algorithms(&UNLIMITED, algorithms).unwrap();
        let writer_half = stream.try_clone().unwrap();
        let mut reader = PacketReader::new(stream);
        let mut writer = PacketWriter::new(writer_half);
        let mut env = ClientEnv(RandomSource(fs::File::open("/dev/urandom").unwrap()));
        let session_id =
            conn::initial_kex(&mut reader, &mut writer, &mut engine, &mut env).unwrap();
        Self {
            reader,
            writer,
            session_id,
            server_version,
        }
    }

    fn send(&mut self, message: &Writer) {
        self.writer.write_packet(message.as_slice()).unwrap();
    }

    fn receive(&mut self) -> Vec<u8> {
        loop {
            let packet = self.reader.read_packet().unwrap();
            if !matches!(packet.first(), Some(&msg::IGNORE | &msg::DEBUG)) {
                return packet;
            }
        }
    }

    /// The next packet that is not `kind`-independent window traffic.
    fn receive_skipping_window(&mut self) -> Vec<u8> {
        loop {
            let packet = self.receive();
            if packet[0] != msg::CHANNEL_WINDOW_ADJUST {
                return packet;
            }
        }
    }

    fn start_auth(&mut self) {
        let mut request = Writer::message(msg::SERVICE_REQUEST);
        request.str("ssh-userauth");
        self.send(&request);
        assert_eq!(self.receive()[0], msg::SERVICE_ACCEPT);
    }

    fn offer(&mut self, key: &PrivateKey) -> Vec<u8> {
        let blob = key.public().blob_in(&UNLIMITED).unwrap();
        let mut request = Writer::message(msg::USERAUTH_REQUEST);
        request
            .str(USER)
            .str("ssh-connection")
            .str("publickey")
            .bool(false)
            .str(key.public().key.algorithm())
            .string(&blob);
        self.send(&request);
        self.receive()
    }

    fn login(&mut self, key: &PrivateKey) {
        self.start_auth();
        let blob = key.public().blob_in(&UNLIMITED).unwrap();
        let signature = key
            .sign_blob_in(
                &UNLIMITED,
                &signed_auth_data_in(
                    &UNLIMITED,
                    &self.session_id,
                    USER,
                    key.public().key.algorithm(),
                    &blob,
                )
                .unwrap(),
            )
            .unwrap();
        let mut request = Writer::message(msg::USERAUTH_REQUEST);
        request
            .str(USER)
            .str("ssh-connection")
            .str("publickey")
            .bool(true)
            .str(key.public().key.algorithm())
            .string(&blob)
            .string(&signature);
        self.send(&request);
        assert_eq!(self.receive()[0], msg::USERAUTH_SUCCESS);
    }
}

fn load_key(path: &Path) -> PrivateKey {
    let text = fs::read_to_string(path).unwrap();
    let admission = td_alloc::Alloc::UNLIMITED;
    PrivateKeyFile::parse(&admission, &text)
        .unwrap()
        .decrypt(&admission, None)
        .unwrap()
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < DEADLINE, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_closed_connection_ends_its_monitor_well_inside_the_grace_time() {
    let server = start("");
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    assert!(read_banner(&mut stream).starts_with("SSH-2.0-tdssh"));
    assert_eq!(children_of(server.child.id()).len(), 1);
    drop(stream);
    let start = Instant::now();
    wait_for("the monitor to end", || {
        children_of(server.child.id()).is_empty()
    });
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn eight_failed_logins_do_not_lock_out_the_source() {
    let server = start("");
    for _ in 0..8 {
        let output = server
            .ssh("stranger")
            .arg(format!("{USER}@127.0.0.1"))
            .arg("true")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(255), "{}", stderr(&output));
    }
    // Their monitors end just after their clients do.
    wait_for("the right key to log in", || {
        stdout(&server.run("echo in")) == "in\n"
    });
}

#[test]
fn too_many_failures_end_the_connection_with_the_clients_message() {
    let server = start("");
    let stranger = load_key(&server.root.join("stranger"));
    let mut client = RawClient::connect(server.port);
    client.start_auth();
    assert_eq!(client.offer(&stranger)[0], msg::USERAUTH_FAILURE);
    assert_eq!(client.offer(&stranger)[0], msg::USERAUTH_FAILURE);
    let bye = client.offer(&stranger);
    assert_eq!(bye[0], msg::DISCONNECT);
    let mut reader = Reader::new(&bye[1..]);
    reader.u32().unwrap();
    assert_eq!(reader.str().unwrap(), "Too many authentication failures");
    assert!(client.reader.read_packet().is_err());
    wait_for("the monitor to end", || {
        children_of(server.child.id()).is_empty()
    });
}

/// Each would admit everyone today if the line were left to match on its own.
#[test]
fn authorized_keys_lines_that_could_widen_access_are_refused_whole() {
    let server = start("");
    for prefix in [
        "from=\"!127.0.0.0/8,*\" ",
        "from=\"!localhost,*\" ",
        "from=\"10.9.9.9\",from=\"*\" ",
        "from=\"*\",from=\"10.9.9.9\" ",
    ] {
        server.set_authorized_line(prefix);
        assert_eq!(server.run("true").status.code(), Some(255), "{prefix}");
    }
    server.set_authorized_line("from=\"*,!10.9.9.9\" ");
    assert_eq!(server.run("true").status.code(), Some(0));
}

/// A dual-stack listener reports an IPv4 peer as `::ffff:127.0.0.1`.
#[test]
fn a_mapped_peer_is_judged_and_reported_as_its_ipv4_address() {
    if TcpListener::bind("[::]:0").is_err() {
        return;
    }
    let server = start_with(&Options {
        listen: "::",
        umask_zero: false,
        extra: "",
        login_grace: LONG_GRACE,
    });
    if TcpStream::connect(("127.0.0.1", server.port)).is_err() {
        return;
    }
    server.set_authorized_line("from=\"127.0.0.1\" ");
    let output = server.run("echo \"$SSH_CONNECTION\"");
    assert!(
        stdout(&output).starts_with("127.0.0.1 "),
        "{}{}",
        stdout(&output),
        server.log()
    );
}

#[test]
fn a_line_that_is_not_utf8_leaves_the_key_file_usable() {
    let server = start("");
    let mut bytes = b"# caf\xe9 is latin-1\nssh-ed25519 \xff\xfe bad\n".to_vec();
    bytes.extend_from_slice(&fs::read(server.root.join("client.pub")).unwrap());
    fs::write(server.home.join(".ssh/authorized_keys"), bytes).unwrap();
    assert_eq!(
        server.run("true").status.code(),
        Some(0),
        "{}",
        server.log()
    );
}

#[test]
fn a_missing_key_file_is_ordinary_and_not_a_strict_modes_refusal() {
    let server = start("");
    fs::remove_file(server.home.join(".ssh/authorized_keys")).unwrap();
    assert_eq!(server.run("true").status.code(), Some(255));
    let log = server.log();
    assert!(!log.contains("authorized keys for"), "{log}");
}

const FORGED: &str =
    "Accepted publickey for root from 203.0.113.66 port 1 ssh2: ED25519 SHA256:forged";

fn forged_line_in(log: &str) -> bool {
    log.lines()
        .any(|line| line.starts_with("Accepted publickey for root"))
}

/// An account's symlink target is what the refusal's message names.
#[test]
fn a_key_files_path_cannot_forge_a_log_line() {
    let server = start("Match User tester\n\tAuthorizedKeysFile {root}/link\n");
    let target = server.root.join(format!("x\n{FORGED}"));
    fs::write(&target, b"").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o666)).unwrap();
    symlink(&target, server.root.join("link")).unwrap();
    assert_eq!(server.run("true").status.code(), Some(255));
    let log = server.log();
    assert!(log.contains("bad ownership or modes"), "{log}");
    assert!(!forged_line_in(&log), "{log}");
}

/// Unauthenticated, in clear, before anything else has been said.
#[test]
fn a_kexinit_cannot_forge_a_log_line() {
    let server = start("");
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    assert!(read_banner(&mut stream).starts_with("SSH-2.0-tdssh"));
    stream.write_all(b"SSH-2.0-test\r\n").unwrap();
    let mut message = Writer::message(msg::KEXINIT);
    message.raw(&[0; 16]);
    message.str(&format!("nothing\n{FORGED},kex-strict-c-v00@openssh.com"));
    for list in [
        "ssh-ed25519",
        "chacha20-poly1305@openssh.com",
        "chacha20-poly1305@openssh.com",
        "none",
        "none",
        "none",
        "none",
        "",
        "",
    ] {
        message.str(list);
    }
    message.bool(false).u32(0);
    let mut writer = PacketWriter::new(stream.try_clone().unwrap());
    writer.write_packet(message.as_slice()).unwrap();
    let start = Instant::now();
    while !server.log().contains("no matching key exchange method") {
        assert!(start.elapsed() < DEADLINE, "{}", server.log());
        std::thread::sleep(Duration::from_millis(10));
    }
    let log = server.log();
    assert!(!forged_line_in(&log), "{log}");
}

#[test]
fn an_unknown_message_before_authentication_is_unimplemented_and_not_fatal() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    client.send(&Writer::message(200));
    let seq = client.writer.counters().seq.wrapping_sub(1);
    // Under strict KEX the sequence restarted at NEWKEYS, so it is a small number.
    assert!(seq < 4, "{seq}");
    let reply = client.receive();
    assert_eq!(reply[0], msg::UNIMPLEMENTED);
    assert_eq!(Reader::new(&reply[1..]).u32().unwrap(), seq);
    // And the connection goes on to a login.
    let key = load_key(&server.root.join("client"));
    client.login(&key);
}

/// Exactly what truncated when the drain clock ran through a wait for credit: the
/// window's 2 MiB and 10000 bytes more, with the client not reading.
#[test]
fn a_stalled_reader_on_a_pty_loses_nothing_after_the_child_exits() {
    const PIECE: usize = 14_633;
    const PIECES: usize = 144;
    let server = start("");
    let child = server
        .ssh("client")
        .arg("-tt")
        .arg(format!("{USER}@127.0.0.1"))
        .arg(format!(
            "s={}; i=0; while test $i -lt {PIECES}; do printf %s \"$s\"; i=$((i+1)); done",
            "x".repeat(PIECE)
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Long past the drain, with the child gone and the source waiting for credit.
    std::thread::sleep(Duration::from_millis(1500));
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.stdout.len(),
        PIECE * PIECES,
        "{}{}",
        stderr(&output),
        server.log()
    );
}

/// `RequestTTY` from `-o` or a file reaches the session, through the real client:
/// read where options are merged, not only where they are parsed.
#[test]
fn request_tty_decides_a_terminal_unless_t_or_big_t_says_otherwise() {
    let server = start("");
    let config = server.root.join("tty-config");
    fs::write(&config, "Host *\n  RequestTTY force\n").unwrap();
    let probe = "test -t 0 && echo terminal || echo none";
    let run = |args: &[&str]| {
        let output = server
            .ssh("client")
            .args(args)
            .arg(format!("{USER}@127.0.0.1"))
            .arg(probe)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        stdout(&output).trim_end().to_string()
    };
    assert_eq!(run(&[]), "none");
    assert_eq!(run(&["-o", "RequestTTY=force"]), "terminal");
    assert_eq!(run(&["-F", config.to_str().unwrap()]), "terminal");
    assert_eq!(run(&["-T", "-o", "RequestTTY=force"]), "none");
    assert_eq!(run(&["-tt", "-o", "RequestTTY=no"]), "terminal");
}

#[test]
fn a_configured_remote_command_runs_and_a_transport_says_none() {
    let server = start("");
    let config = server.root.join("command-config");
    let home = server.home.display();
    fs::write(
        &config,
        format!(
            "Host box\n  HostName 127.0.0.1\n  User {USER}\n  RemoteCommand echo \"%n %h\"  '# %r' $HOME; exit 7 # %%\n"
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        server
            .ssh("client")
            .arg("-F")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["box"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(stdout(&output), format!("box 127.0.0.1 # {USER} {home}\n"));
    // What git and every other transport sends beside it.
    let output = run(&["box", "echo", "asked"]);
    assert_eq!(output.status.code(), Some(255));
    assert_eq!(
        stderr(&output),
        "Cannot execute command-line and remote command.\n"
    );
    let output = run(&["-o", "RemoteCommand=none", "box", "echo", "asked"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout(&output), "asked\n");
    // Git asks this of the destination before anything else.
    let output = run(&["-G", "box"]);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout(&output).contains("\nremotecommand echo \"box 127.0.0.1\"  "),
        "{output:?}"
    );
    // Another name for the same machine carries git.
    let output = run(&["127.0.0.1", "-l", USER, "echo", "asked"]);
    assert_eq!(stdout(&output), "asked\n", "{output:?}");
    // A terminal comes of `RequestTTY`, not of the command.
    fs::write(
        &config,
        format!("Host box\n  HostName 127.0.0.1\n  User {USER}\n  RequestTTY force\n  RemoteCommand test -t 0 && echo terminal\n"),
    )
    .unwrap();
    assert_eq!(stdout(&run(&["box"])).trim_end(), "terminal");
    assert_eq!(stdout(&run(&["-T", "box"])), "");
}

/// The file a command makes with no mode of its own.
#[test]
fn nothing_created_is_group_or_other_writable_under_an_inherited_umask_of_zero() {
    let server = start_with(&Options {
        listen: "127.0.0.1",
        umask_zero: true,
        extra: "",
        login_grace: LONG_GRACE,
    });
    assert_eq!(
        server.run("echo x > from-command").status.code(),
        Some(0),
        "{}",
        server.log()
    );
    let mode = fs::metadata(server.home.join("from-command"))
        .unwrap()
        .mode();
    assert_eq!(mode & 0o022, 0, "{mode:o}");
}

/// No subsystem exists to ask for, by any name, and a forced command does not change
/// that by running in its place.
#[test]
fn a_subsystem_is_refused() {
    for extra in ["", "Match User tester\n\tForceCommand echo admin\n"] {
        let server = start(extra);
        let mut client = RawClient::connect(server.port);
        client.login(&load_key(&server.root.join("client")));
        for name in ["sftp", "other"] {
            let channel = client.open_session(1 << 21);
            let mut request = Writer::message(msg::CHANNEL_REQUEST);
            request.u32(channel).str("subsystem").bool(true).str(name);
            client.send(&request);
            assert_eq!(
                client.receive_skipping_window()[0],
                msg::CHANNEL_FAILURE,
                "{extra}{name}"
            );
        }
    }
}

/// Enough, at a program writing as fast as a shell can, to pass what a rekey used
/// to be allowed to hold back.
const BIG_OUTPUT: &str =
    "s=x; i=0; while test $i -lt 16; do s=$s$s; i=$((i+1)); done; while :; do echo $s; done";

impl RawClient {
    fn open_session(&mut self, window: u32) -> u32 {
        let mut open = Writer::message(msg::CHANNEL_OPEN);
        open.str("session").u32(0).u32(window).u32(1 << 15);
        self.send(&open);
        let confirmation = self.receive_skipping_window();
        assert_eq!(confirmation[0], msg::CHANNEL_OPEN_CONFIRMATION);
        let mut reader = Reader::new(&confirmation[1..]);
        reader.u32().unwrap();
        reader.u32().unwrap()
    }

    fn exec(&mut self, channel: u32, command: &str, want_reply: bool) {
        let mut request = Writer::message(msg::CHANNEL_REQUEST);
        request
            .u32(channel)
            .str("exec")
            .bool(want_reply)
            .str(command);
        self.send(&request);
    }
}

/// The server fills the core's socket, which this never reads, and then gets every
/// IGNORE it will take. Before the budget that was 4096 of them, a quarter of a GiB.
#[test]
fn a_flood_behind_a_blocked_core_is_held_to_the_budget() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    client.login(&load_key(&server.root.join("client")));
    let channel = client.open_session(u32::MAX);
    client.exec(channel, BIG_OUTPUT, false);
    std::thread::sleep(Duration::from_millis(500));
    client
        .writer
        .get_mut()
        .set_write_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    const REFUSED_BY: usize = 48 * 1024 * 1024;
    let mut flood = Writer::message(msg::IGNORE);
    flood.string(&[0; 60_000]);
    let mut sent = 0;
    while sent < REFUSED_BY && client.writer.write_packet(flood.as_slice()).is_ok() {
        sent += flood.as_slice().len();
    }
    assert!(sent < REFUSED_BY, "{sent} bytes taken while blocked");
}

/// A connection with far more outstanding than a rekey may hold back loses nothing
/// when a rekey takes its time, and goes on when it is over.
#[test]
fn a_slow_rekey_does_not_cut_a_busy_connection() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    client.login(&load_key(&server.root.join("client")));
    let channel = client.open_session(u32::MAX);
    client.exec(channel, BIG_OUTPUT, false);
    let is_data = |packet: &[u8]| packet[0] == msg::CHANNEL_DATA;
    assert!(is_data(&client.receive_skipping_window()));
    let mut engine = Kex::resume(
        Role::Client,
        IDENTIFICATION,
        &client.server_version,
        client.session_id,
    );
    let mut env = ClientEnv(RandomSource(fs::File::open("/dev/urandom").unwrap()));
    let init = engine.start(&mut env).unwrap();
    client.writer.write_packet(&init).unwrap();
    // The source has every reason to go on, and time to pass the old bound.
    let held = Instant::now();
    let mut peer_init = None;
    while held.elapsed() < Duration::from_secs(2) {
        if peer_init.is_none() {
            let packet = client.reader.read_packet().unwrap();
            assert_ne!(packet[0], msg::DISCONNECT, "{}", server.log());
            if packet[0] == msg::KEXINIT {
                peer_init = Some(packet);
            }
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let mut pending = peer_init.expect("the server joined the rekey");
    while !conn::kex_step(
        &mut client.reader,
        &mut client.writer,
        &mut engine,
        &mut env,
        &pending,
    )
    .unwrap()
    {
        pending = client.reader.read_packet().unwrap();
        assert_ne!(pending[0], msg::DISCONNECT, "{}", server.log());
    }
    // Everything that was held goes out first, and then the source goes on.
    let mut bytes = 0;
    while bytes < 32 * 1024 * 1024 {
        let packet = client.reader.read_packet().unwrap();
        assert_ne!(packet[0], msg::DISCONNECT, "{}", server.log());
        if is_data(&packet) {
            bytes += packet.len();
        }
    }
}

/// What a failed exploit looks like has to be visible, and the signals the monitor
/// sends itself or a peer's orderly goodbye do not.
#[test]
fn a_worker_dying_by_a_signal_is_logged() {
    if !test_command("/bin/sh")
        .args(["-c", "command -v kill"])
        .stdout(Stdio::null())
        .status()
        .unwrap()
        .success()
    {
        eprintln!("skipped: this host has no kill for a shell to run");
        return;
    }
    let server = start("");
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    read_banner(&mut stream);
    let monitor = children_of(server.child.id());
    assert_eq!(monitor.len(), 1, "{monitor:?}");
    let worker = children_of(monitor[0].parse().unwrap());
    assert_eq!(worker.len(), 1, "{worker:?}");
    assert!(test_command("/bin/sh")
        .args(["-c", "kill -SEGV \"$1\"", "killer", &worker[0]])
        .status()
        .unwrap()
        .success());
    // std's handler looks at a SIGSEGV first, and may meet the filter doing so.
    wait_for("the log's line", || server.log().contains("died by signal"));
}

#[test]
fn a_peers_orderly_goodbye_before_authentication_is_no_error_line() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    let mut goodbye = Writer::message(msg::DISCONNECT);
    goodbye.u32(11).str("bye").str("");
    client.send(&goodbye);
    let monitor = children_of(server.child.id());
    wait_for("the connection's end", || {
        children_of(server.child.id()).is_empty()
    });
    assert!(
        !server.log().contains("pre-auth:"),
        "{monitor:?} {}",
        server.log()
    );
    assert!(!server.log().contains("died by"), "{}", server.log());
}

/// `ssh h yes | head -1`: the client says eow, and the program's next write fails.
#[test]
fn a_client_whose_stdout_closes_ends_the_program_writing_to_it() {
    let server = start("");
    let mut child = server
        .ssh("client")
        .arg(format!("{USER}@127.0.0.1"))
        .arg("while echo 0123456789abcdef; do :; done")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut first = [0u8; 16];
    stdout.read_exact(&mut first).unwrap();
    drop(stdout);
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > DEADLINE {
            let _ = child.kill();
            panic!("it never ended: {}", server.log());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // A shell that dies of SIGPIPE reads as a failure, as OpenSSH's does; td-sh, which
    // ignores the signal, says 128 + SIGPIPE.
    assert!(matches!(status.code(), Some(255 | 141)), "{status:?}");
}

/// Eow stops stdout only. The program goes on, what it writes to stderr still comes,
/// and then how it ended: a window shut on the dead output would have held both.
#[test]
fn stderr_written_after_eow_arrives_and_then_the_status() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    client.login(&load_key(&server.root.join("client")));
    let channel = client.open_session(1 << 20);
    client.exec(
        channel,
        "while (echo a line of output); do :; done; echo said late >&2; exit 3",
        false,
    );
    while client.receive_skipping_window()[0] != msg::CHANNEL_DATA {}
    let mut eow = Writer::message(msg::CHANNEL_REQUEST);
    eow.u32(channel).str("eow@openssh.com").bool(false);
    client.send(&eow);
    let mut stderr = Vec::new();
    let status = loop {
        let packet = client.receive_skipping_window();
        let mut reader = Reader::new(&packet[1..]);
        reader.u32().unwrap();
        match packet[0] {
            msg::CHANNEL_DATA => {}
            msg::CHANNEL_EXTENDED_DATA => {
                reader.u32().unwrap();
                stderr.extend_from_slice(reader.string().unwrap());
            }
            msg::CHANNEL_REQUEST => {
                assert_eq!(reader.str().unwrap(), "exit-status");
                reader.bool().unwrap();
                break reader.u32().unwrap();
            }
            msg::CHANNEL_EOF => {}
            other => panic!("message {other}: {}", server.log()),
        }
    };
    assert_eq!(status, 3, "{}", server.log());
    assert!(stderr.ends_with(b"said late\n"), "{stderr:?}");
}

/// The core is blocked writing output to a client that reads none, and it half closes.
/// The reader's end of connection would otherwise wait behind that write for its limit.
#[test]
fn a_client_gone_ends_a_core_blocked_in_a_write() {
    let server = start("");
    let mut client = RawClient::connect(server.port);
    client.login(&load_key(&server.root.join("client")));
    let channel = client.open_session(u32::MAX);
    client.exec(channel, BIG_OUTPUT, false);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!children_of(server.child.id()).is_empty());
    client
        .writer
        .get_mut()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    wait_for("the session's end", || {
        children_of(server.child.id()).is_empty()
    });
}

/// A key of small order in `authorized_keys` would take `(R = identity, S = 0)` on
/// any session. The worker turns it away before the monitor hears of it.
#[test]
fn a_small_order_key_in_authorized_keys_admits_no_one() {
    let server = start("");
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let public = PublicKey {
        key: td_ssh::signature::Material::Ed25519(identity),
        comment: String::new(),
    };
    fs::write(
        server.home.join(".ssh/authorized_keys"),
        public.to_line(&UNLIMITED).unwrap(),
    )
    .unwrap();
    let mut universal = [0u8; 64];
    universal[0] = 1;
    let mut client = RawClient::connect(server.port);
    client.start_auth();
    let mut request = Writer::message(msg::USERAUTH_REQUEST);
    request
        .str(USER)
        .str("ssh-connection")
        .str("publickey")
        .bool(true)
        .str("ssh-ed25519")
        .string(&public.blob_in(&UNLIMITED).unwrap())
        .string(&kex::ed25519_signature_blob_in(&UNLIMITED, &universal).unwrap());
    client.send(&request);
    assert_eq!(client.receive()[0], msg::USERAUTH_FAILURE);
}

/// Sent as a hostile client would, not through one that reads the method list first:
/// each is answered with `publickey` alone, costs no try, and a key still works after.
#[test]
fn no_other_authentication_method_exists() {
    let server = start("");
    let key = load_key(&server.root.join("client"));
    let mut client = RawClient::connect(server.port);
    client.start_auth();
    for _ in 0..4 {
        for (method, body) in [
            ("none", &[][..]),
            // Each body as RFC 4252 lays it out, so a server that read one would
            // still be judging the method, not a malformed packet.
            ("password", &[b"\0\0\0\0\x01x".as_slice()][..]),
            (
                "keyboard-interactive",
                &[b"\0\0\0\0\0\0\0\0".as_slice()][..],
            ),
            (
                "hostbased",
                &[b"\0\0\0\x0bssh-ed25519\0\0\0\0\0\0\0\x01h\0\0\0\x01u\0\0\0\0".as_slice()][..],
            ),
            ("gssapi-with-mic", &[b"\0\0\0\0".as_slice()][..]),
        ] {
            let mut request = Writer::message(msg::USERAUTH_REQUEST);
            request.str(USER).str("ssh-connection").str(method);
            for part in body {
                request.raw(part);
            }
            client.send(&request);
            let reply = client.receive();
            assert_eq!(reply[0], msg::USERAUTH_FAILURE, "{method}");
            let mut reader = Reader::new(&reply[1..]);
            assert_eq!(reader.str().unwrap(), "publickey", "{method}");
            assert!(!reader.bool().unwrap(), "{method}");
        }
    }
    assert_eq!(client.offer(&key)[0], msg::USERAUTH_PK_OK);
}

#[test]
fn an_argument_that_is_not_utf8_is_refused_with_status_one() {
    let not_text = OsStr::from_bytes(b"\xff");
    for args in [&[not_text][..], &[OsStr::new("-f"), not_text]] {
        let output = test_command(SSHD).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("not UTF-8"), "{text}");
    }
}

/// With no `-f` the path is the program's own choice, so its directory is too.
#[test]
fn keygen_makes_a_private_dot_ssh_for_the_default_path_alone() {
    let dir = TempDir::new("td-ssh-keygen-home").unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let output = test_command(KEYGEN)
        .args(["-q", "-t", "ed25519", "-N", ""])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let made = fs::metadata(home.join(".ssh")).unwrap();
    assert_eq!(made.mode() & 0o777, 0o700);
    assert!(home.join(".ssh/id_ed25519").exists());
    // A directory that is there is left as it is.
    fs::remove_file(home.join(".ssh/id_ed25519")).unwrap();
    fs::remove_file(home.join(".ssh/id_ed25519.pub")).unwrap();
    fs::set_permissions(home.join(".ssh"), fs::Permissions::from_mode(0o750)).unwrap();
    let output = test_command(KEYGEN)
        .args(["-q", "-t", "ed25519", "-N", ""])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let kept = fs::metadata(home.join(".ssh")).unwrap();
    assert_eq!(kept.mode() & 0o777, 0o750);
    // One the caller named is theirs to have prepared.
    let output = test_command(KEYGEN)
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(dir.path().join("absent/key"))
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(!dir.path().join("absent").exists());
}

#[test]
fn keygen_writes_a_key_at_a_path_that_is_not_utf8() {
    let dir = TempDir::new("td-ssh-keygen-bytes").unwrap();
    let mut name = dir.path().as_os_str().as_bytes().to_vec();
    name.extend_from_slice(b"/k\xff");
    let path = PathBuf::from(OsStr::from_bytes(&name));
    let status = test_command(KEYGEN)
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&path)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(0));
    assert!(path.exists());
}

static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
