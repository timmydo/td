#![deny(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
//! Standalone host VM fixture. --run-vm takes td-vmm, kernel, authd, firstboot,
//! login, td-init and a new log, and boots the guest under that td-vmm.
//! Not shipped; built static only by the host-diagnostic
//! vm-fixture-runners recipe, never an input to an image or another recipe.
#[path = "../src/channel.rs"]
mod channel;
#[path = "../src/sys.rs"]
mod sys;
#[path = "launch_taskmgr_vm.rs"]
mod taskmgr;
#[path = "../../td-fs/src/temp_dir.rs"]
#[allow(dead_code, reason = "the VM fixture uses only the scratch guard")]
mod temp_dir;
#[path = "launch_web_vm.rs"]
mod web;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

fn park() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The name the human's listing holds and the peer then starts.
const ENTRY: &str = "Box 2 $(id)";

/// td-term's stand-in for request `37`: the listing, printed as the human.
fn entries() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert_eq!(args, ["entries", "--names"]);
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    let ids: Vec<_> = ids.unwrap().split_whitespace().collect();
    assert_eq!(ids, ["1000"; 4]);
    std::io::stdout().write_all(&listing()).unwrap();
}

fn listing() -> Vec<u8> {
    let length = u8::try_from(ENTRY.len()).unwrap();
    [&[0, 0, 0, 0, length][..], ENTRY.as_bytes()].concat()
}

fn terminal() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(matches!(args.len(), 5 | 7));
    assert_eq!(
        &args[..4],
        [
            "run",
            "--socket",
            "/run/td-compositor/1000/wayland-0",
            "--launch-socket"
        ]
    );
    assert!(args[4].starts_with("/run/user/1000/td-auth-terminal-"));
    let entry = args.get(5).is_some_and(|flag| flag == "--entry");
    let task = args.len() == 7 && !entry;
    let handle = if entry { 3 } else { 1 + u8::from(task) };
    assert!(args[4].ends_with(&format!("-{handle}.ready")));
    if entry {
        assert_eq!(&args[5..], ["--entry", ENTRY]);
    }
    if task {
        assert_eq!(
            &args[5..],
            ["--working-directory", "/home/alice/src/td-vm/work"]
        );
    }
    // td-authd starts td-term itself in the authority's fixed neutral
    // directory. The real td-term applies --working-directory only when it
    // spawns the shell; this stand-in never reaches that child-spawn layer.
    assert_eq!(std::env::current_dir().unwrap(), Path::new("/"));
    assert_eq!(
        fs::read_to_string("/proc/self/cgroup").unwrap(),
        "0::/td-user-1000/session\n"
    );
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let (_, fields) = stat.rsplit_once(") ").unwrap();
    assert_eq!(
        fields.split_whitespace().nth(2).unwrap(),
        std::process::id().to_string()
    );
    assert_eq!(fields.split_whitespace().nth(4).unwrap(), "0");
    let status = fs::read_to_string("/proc/self/status").unwrap();
    assert_eq!(
        status
            .lines()
            .find_map(|line| line.strip_prefix("Groups:"))
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["983", "1000"]
    );
    for key in ["Uid:", "Gid:"] {
        assert_eq!(
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["1000"; 4]
        );
    }
    for key in ["CapPrm:", "CapEff:", "CapAmb:"] {
        assert_eq!(
            status
                .lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap()
                .trim(),
            "0000000000000000"
        );
    }
    for fd in [0, 1, 2] {
        let metadata = fs::metadata(format!("/proc/self/fd/{fd}")).unwrap();
        assert!(metadata.file_type().is_char_device());
        assert_eq!(metadata.rdev(), 0x103);
    }
    let mut fds: Vec<u32> = fs::read_dir("/proc/self/fd")
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().parse().unwrap())
        .collect();
    fds.sort();
    assert_eq!(fds, [0, 1, 2, 3]);
    let mut keys: Vec<_> = std::env::vars().map(|(k, _)| k).collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "HOME",
            "LOGNAME",
            "PATH",
            "SHELL",
            "TD_CONTROL_SOCKET",
            "USER"
        ]
    );
    assert_eq!(
        std::env::var("TD_CONTROL_SOCKET").unwrap(),
        "/run/td-compositor/1000/td-control"
    );
    fs::write(
        if entry {
            "/run/user/1000/entry-evidence"
        } else if task {
            "/run/user/1000/task-terminal-evidence"
        } else {
            "/run/user/1000/terminal-evidence"
        },
        "uid 1000; null stdio; no authority descriptor\n",
    )
    .unwrap();
}

fn peer(denied: bool, placement_denied: bool) {
    let connection = channel::Channel::from_stdin(0);
    if denied {
        if let Ok(mut connection) = connection {
            if let Ok(version) = connection.receive() {
                assert_eq!(version, b"TDLA003\n");
                let _ = connection.send(b"TDLA003\n");
                assert!(connection.receive().is_err());
            }
        }
        return;
    }
    let mut connection = connection.unwrap();
    assert_eq!(connection.receive().unwrap(), b"TDLA003\n");
    connection.send(b"TDLA003\n").unwrap();
    assert_eq!(connection.receive().unwrap(), [0x80]);
    connection.send(&[3]).unwrap();
    assert_eq!(connection.receive().unwrap(), [0x83]);
    connection.send(&[0x1f]).unwrap();
    assert!(matches!(
        connection.receive().unwrap().as_slice(),
        [0x9f, 0, 0, 0xaf, 0 | 4]
    ));
    connection.send(&[1]).unwrap();
    let started = connection.receive().unwrap();
    assert_eq!(started, [0x81, 0, 0, 0, 0, 0, 0, 0, 1]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        connection.send(&[2, 0, 0, 0, 0, 0, 0, 0, 1]).unwrap();
        let status = connection.receive().unwrap();
        if status == [0x82, if placement_denied { 2 } else { 1 }] {
            break;
        }
        assert_eq!(status, [0x82, 0], "terminal failed: {status:?}");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    connection.send(&[4]).unwrap();
    let started = connection.receive().unwrap();
    assert_eq!(started, [0x81, 0, 0, 0, 0, 0, 0, 0, 2]);
    loop {
        connection.send(&[2, 0, 0, 0, 0, 0, 0, 0, 2]).unwrap();
        let status = connection.receive().unwrap();
        if status == [0x82, if placement_denied { 2 } else { 1 }] {
            break;
        }
        assert_eq!(status, [0x82, 0], "task terminal failed: {status:?}");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    // The human's own entries: listed by a program of theirs, and one of
    // them started by its name.
    let listed = loop {
        connection.send(&[0x37]).unwrap();
        let answer = connection.receive().unwrap();
        if answer != [0xb7, 0] {
            break answer;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    };
    // The reader needs no session cgroup, as no program is started.
    assert_eq!(listed, [&[0xb7, 1][..], &listing()].concat());
    connection
        .send(&[&[0x38][..], ENTRY.as_bytes()].concat())
        .unwrap();
    let started = connection.receive().unwrap();
    assert_eq!(started, [0x81, 0, 0, 0, 0, 0, 0, 0, 3]);
    loop {
        connection.send(&[2, 0, 0, 0, 0, 0, 0, 0, 3]).unwrap();
        let status = connection.receive().unwrap();
        if status == [0x82, if placement_denied { 2 } else { 1 }] {
            break;
        }
        assert_eq!(status, [0x82, 0], "entry failed: {status:?}");
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    // Refusal can kill the peer before send's final liveness check.
    let _ = connection.send(&[2, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert!(connection.receive().is_err());
}

fn wait(child: &mut Child) -> ExitStatus {
    wait_for(child, Duration::from_secs(20))
}

fn wait_for(child: &mut Child, timeout: Duration) -> ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("child wait timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn attempt(denied: bool, wrong_sender: bool, placement_denied: bool) {
    let (first, second) = UnixStream::pair().unwrap();
    let mut authority = Command::new("/bin/td-authd")
        .args(["terminal-serve", "--primary", "--peer-uid", "993"])
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(first)))
        .spawn()
        .unwrap();
    let mut client = Command::new("/bin/td-login")
        .args([
            if wrong_sender {
                "exec-as"
            } else {
                "exec-service-as"
            },
            if wrong_sender { "alice" } else { "tdc1000" },
            "--",
            "/pair-probe",
            if denied {
                "--peer-denied"
            } else if placement_denied {
                "--peer-placement-denied"
            } else {
                "--peer"
            },
        ])
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(second)))
        .spawn()
        .unwrap();
    assert!(
        wait(&mut client).success(),
        "terminal diagnostic: {:?}",
        fs::read_to_string("/run/user/1000/terminal-failure")
    );
    assert!(!wait(&mut authority).success());
}

fn portal_home() {
    let init = |args: &[&str]| {
        assert!(Command::new("/bin/td-init")
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    let run = |verb: &str| {
        Command::new("/bin/td-authd")
            .arg(verb)
            .stdin(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let home = Path::new("/var/home/alice");
    let view = Path::new("/var/td-portal-files/1000/home");
    init(&["mount", "-t", "tmpfs", "-o", "mode=0755", "none", "/var"]);
    fs::create_dir_all("/var/lib/td").unwrap();
    fs::write("/var/lib/td/grants.tsv", "td-grants-v1\n").unwrap();
    fs::set_permissions("/var/lib/td/grants.tsv", fs::Permissions::from_mode(0o600)).unwrap();
    for name in [".ssh", ".more data", "Documents", "media"] {
        fs::create_dir_all(home.join(name)).unwrap();
        fs::write(home.join(name).join("file"), b"private").unwrap();
    }
    let file = home.join("Documents/file");
    for path in [home, &file] {
        std::os::unix::fs::chown(path, Some(1000), Some(1000)).unwrap();
    }
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    init(&["mount", "-t", "tmpfs", "none", "/var/home/alice/media"]);
    fs::write(home.join("media/foreign"), b"nested mount").unwrap();
    for _ in 0..2 {
        assert!(run("prepare-portal-files"));
        let chosen = view.join("Documents/file");
        assert_eq!(fs::metadata(&chosen).unwrap().uid(), 991);
        assert_eq!(fs::read(&chosen).unwrap(), b"private");
        assert_eq!(
            fs::write(&chosen, b"changed").unwrap_err().raw_os_error(),
            Some(30)
        );
        for name in [".ssh", ".more data"] {
            assert_eq!(fs::read_dir(view.join(name)).unwrap().count(), 0);
            assert_eq!(fs::read(home.join(name).join("file")).unwrap(), b"private");
        }
        assert!(!view.join("media/foreign").exists());
        assert!(view.join("media/file").is_file());
        assert!(!view.with_file_name("Downloads").exists());
    }
    assert!(run("release-portal-files"));
    assert!(run("release-portal-files"));
    assert_eq!(fs::metadata(view).unwrap().uid(), 0);
    assert!(!fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .contains("/td-portal-files/"));
    init(&["umount", "/var/home/alice/media"]);
    init(&["umount", "/var"]);
    println!("TD-PORTAL-HOME-VM: PASS");
}

fn init() {
    assert!(Command::new("/bin/td-init")
        .args(["mount", "-t", "proc", "proc", "/proc"])
        .status()
        .unwrap()
        .success());

    if Path::new("/td-taskmgr-test-image").exists() {
        taskmgr::mount_image();
    }
    fs::create_dir_all("/sys/fs/cgroup").unwrap();
    assert!(Command::new("/bin/td-init")
        .args(["mount", "-t", "cgroup2", "none", "/sys/fs/cgroup"])
        .status()
        .unwrap()
        .success());
    fs::create_dir_all("/sys/fs/cgroup/td-user-1000/session").unwrap();
    for path in [
        "/var/lib/td",
        "/run/user/1000",
        "/home/alice/src/td-vm/work",
    ] {
        fs::create_dir_all(path).unwrap();
    }
    for path in ["/run/user/1000", "/home/alice"] {
        std::os::unix::fs::chown(path, Some(1000), Some(1000)).unwrap();
    }
    // The image reserves no application; the retained table keeps mail's
    // earlier reservation.
    let table = "td-principals-v1\nsession\t1000\t993\t992\t991\n";
    let retained =
        "td-principals-v1\nsession\t1000\t993\t992\t991\napplication\t1000\tmail\t65537\n";
    for (path,text,mode) in [
        ("/etc/td-principals.tsv",table,0o444),
        ("/var/lib/td/principals.tsv",retained,0o600),
        ("/etc/passwd","root:!:0:0:root:/root:/bin/false\nalice::1000:1000:Test:/home/alice:/bin/false\ntdc1000:!td-service:993:993:Compositor:/run:/bin/false\n",0o644),
        ("/etc/group","root:x:0:\nalice:x:1000:\ntdc1000:x:993:\n",0o644),
    ] { fs::write(path,text).unwrap();fs::set_permissions(path,fs::Permissions::from_mode(mode)).unwrap(); }
    // Unenrolled: td-login's console logins, login-primary among them, refuse
    // and park unless this root-owned 0700 directory lacks the record.
    fs::create_dir("/var/lib/td/login").unwrap();
    fs::set_permissions("/var/lib/td/login", fs::Permissions::from_mode(0o700)).unwrap();
    portal_home();
    primary_login_checks();
    primary_authority_refusals();
    assert!(Command::new("/bin/td-firstboot")
        .args(["check-launch-session", "alice", "1000", "993"])
        .status()
        .unwrap()
        .success());
    attempt(false, false, false);
    assert_eq!(
        fs::read_to_string("/run/user/1000/terminal-evidence").unwrap(),
        "uid 1000; null stdio; no authority descriptor\n"
    );
    assert_eq!(
        fs::read_to_string("/run/user/1000/task-terminal-evidence").unwrap(),
        "uid 1000; null stdio; no authority descriptor\n"
    );
    assert_eq!(
        fs::read_to_string("/run/user/1000/entry-evidence").unwrap(),
        "uid 1000; null stdio; no authority descriptor\n"
    );
    if Path::new("/bin/td-web").exists() {
        web::run();
    }
    if Path::new("/bin/td-taskmgr").exists() {
        taskmgr::run();
    }
    fs::remove_file("/run/user/1000/terminal-evidence").unwrap();
    fs::remove_file("/run/user/1000/entry-evidence").unwrap();
    fs::remove_file("/run/user/1000/task-terminal-evidence").unwrap();
    attempt(true, true, false);
    assert!(!Path::new("/run/user/1000/terminal-evidence").exists());
    fs::remove_dir("/sys/fs/cgroup/td-user-1000/session").unwrap();
    attempt(false, false, true);
    assert!(!Path::new("/run/user/1000/terminal-evidence").exists());
    fs::remove_file("/var/lib/td/principals.tsv").unwrap();
    attempt(true, false, false);
    assert!(!Path::new("/run/user/1000/terminal-evidence").exists());
    assert!(!Path::new("/var/lib/td/principals.tsv").exists());
    fs::remove_dir("/var/lib/td/login").unwrap();
    fs::remove_dir("/var/lib/td").unwrap();
    attempt(true, false, false);
    assert!(!Path::new("/var/lib/td").exists());
    assert!(!Path::new("/run/user/1000/terminal-evidence").exists());
    println!("TD-TERMINAL-VM: PASS");
    park();
}

fn primary_authority_refusals() {
    let original = fs::read_to_string("/etc/passwd").unwrap();
    for (passwd, diagnostic) in [
        (
            original.replace("1000:1000", "1001:1001"),
            "account database has no uid-1000 human",
        ),
        (
            format!("{original}alias:x:1000:1000:Alias:/home/alias:/bin/false\n"),
            "two account names claim one uid",
        ),
    ] {
        assert_ne!(
            passwd, original,
            "refusal fixture must change the account table"
        );
        fs::write("/etc/passwd", passwd).unwrap();
        let result = Command::new("/bin/td-authd")
            .args(["terminal-serve", "--primary", "--peer-uid", "993"])
            .output();
        fs::write("/etc/passwd", &original).unwrap();
        let result = result.unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(diagnostic),
            "unexpected primary authority refusal: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

fn primary_probe(login: bool) {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    for key in ["Uid:", "Gid:"] {
        let ids = status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap();
        assert_eq!(ids.split_whitespace().collect::<Vec<_>>(), ["1000"; 4]);
    }
    for key in ["CapPrm:", "CapEff:", "CapAmb:"] {
        assert_eq!(
            status
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .unwrap()
                .trim(),
            "0000000000000000"
        );
    }
    assert_eq!(
        status
            .lines()
            .find_map(|line| line.strip_prefix("Groups:"))
            .unwrap()
            .trim(),
        "1000"
    );
    for (key, value) in [
        ("USER", "alice"),
        ("LOGNAME", "alice"),
        ("HOME", "/home/alice"),
        ("PATH", "/bin"),
        ("SHELL", "/pair-probe"),
    ] {
        assert_eq!(std::env::var(key).unwrap(), value);
    }
    assert!(std::env::var_os("TD_PRIMARY_POISON").is_none());
    assert_eq!(
        std::env::var("TERM").ok(),
        login.then(|| "td-primary-test".to_string())
    );
    assert_eq!(std::env::vars_os().count(), if login { 6 } else { 5 });
    assert_eq!(
        std::env::current_dir().unwrap(),
        Path::new(if login { "/home/alice" } else { "/" })
    );
    let refused = Command::new("/bin/td-login")
        .arg("login-primary")
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("only root may use -f"));
    println!("TD-PRIMARY-LOGIN-PROBE-OK");
}

fn primary_login_checks() {
    let original = fs::read_to_string("/etc/passwd").unwrap();
    let passwd = original.replace("/home/alice:/bin/false", "/home/alice:/pair-probe");
    fs::write("/etc/passwd", &passwd).unwrap();
    let invoke = |args: &[&str]| {
        Command::new("/bin/td-login")
            .args(args)
            .env("USER", "root")
            .env("HOME", "/root")
            .env("TD_PRIMARY_POISON", "untrusted")
            .env("TERM", "td-primary-test")
            .output()
            .unwrap()
    };
    let commands: [&[&str]; 2] = [
        &["exec-primary", "--", "/pair-probe", "--primary-exec-probe"],
        &["login-primary"],
    ];
    for command in commands {
        let result = invoke(command);
        assert!(
            result.status.success(),
            "primary session failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            "TD-PRIMARY-LOGIN-PROBE-OK\n"
        );
    }
    let foreign = invoke(&[
        "exec-service-as",
        "tdc1000",
        "--",
        "/bin/td-login",
        "exec-primary",
        "--",
        "/pair-probe",
        "--primary-exec-probe",
    ]);
    assert!(!foreign.status.success());
    assert!(foreign.stdout.is_empty());
    let error = String::from_utf8_lossy(&foreign.stderr);
    assert!(
        error.contains("only root may switch credentials"),
        "{error}"
    );
    assert!(error.contains("[993, 993, 993, 993]"), "{error}");
    for marker in ["!", "!td-service"] {
        fs::write(
            "/etc/passwd",
            passwd.replace("alice::", &format!("alice:{marker}:")),
        )
        .unwrap();
        for command in commands {
            let result = invoke(command);
            assert!(!result.status.success(), "primary path admitted {marker}");
            assert!(result.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&result.stderr).contains(if marker == "!" {
                    "is locked"
                } else {
                    "is service-only"
                })
            );
        }
    }
    fs::write("/etc/passwd", &passwd).unwrap();
    for bad in [
        passwd.replace("1000:1000", "1001:1001"),
        format!("{passwd}alias:x:1000:1000:Alias:/home/alias:/pair-probe\n"),
    ] {
        fs::write("/etc/passwd", bad).unwrap();
        for command in commands {
            let result = invoke(command);
            assert!(!result.status.success());
            assert!(result.stdout.is_empty());
        }
    }
    fs::write("/etc/passwd", original).unwrap();
    println!("TD-PRIMARY-LOGIN-VM: PASS");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .get(1)
        .is_some_and(|a| matches!(a.as_str(), "--run-vm" | "--run-taskmgr-vm" | "--run-web-vm"))
    {
        run_vm(&args[1..]).unwrap();
        return;
    }
    assert!(
        Path::new("/td-terminal-test-vm").is_file(),
        "VM fixture only"
    );
    std::panic::set_hook(Box::new(|info| {
        eprintln!("TD-TERMINAL-VM: FAIL: {info}");
        let _ = fs::write("/run/user/1000/terminal-failure", info.to_string());
    }));
    if args.first().is_some_and(|a| {
        Path::new(a)
            .file_name()
            .is_some_and(|name| name == "td-term")
    }) {
        if args.get(1).is_some_and(|verb| verb == "entries") {
            entries();
        } else {
            terminal();
        }
        return;
    }
    match args.get(1).map(String::as_str) {
        Some("--primary-exec-probe") => primary_probe(false),
        None if args.first().is_some_and(|arg| arg == "-pair-probe") => primary_probe(true),
        Some("--taskmgr-peer") => taskmgr::peer(),
        Some("--taskmgr-driver") => taskmgr::driver(),
        Some("--taskmgr-owned") => taskmgr::owned(),
        Some("--peer") => peer(false, false),
        Some("--peer-denied") => peer(true, false),
        Some("--peer-placement-denied") => peer(false, true),
        None if std::process::id() == 1 => init(),
        _ => panic!("VM fixture only"),
    }
}

struct Guest(std::process::Child);
impl Drop for Guest {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn entry(
    archive: &mut Vec<u8>,
    inode: u32,
    name: &str,
    mode: u32,
    data: &[u8],
    major: u32,
    minor: u32,
) {
    archive.extend_from_slice(b"070701");
    for value in [
        inode as u64,
        mode as u64,
        0,
        0,
        1,
        1,
        data.len() as u64,
        0,
        0,
        major as u64,
        minor as u64,
        name.len() as u64 + 1,
        0,
    ] {
        archive.extend_from_slice(format!("{value:08x}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    archive.resize((archive.len() + 3) & !3, 0);
    archive.extend_from_slice(data);
    archive.resize((archive.len() + 3) & !3, 0);
}

fn artifact(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(128 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 128 * 1024 * 1024 {
        return Err(std::io::Error::other("VM artifact exceeds 128 MiB"));
    }
    Ok(bytes)
}

fn run_vm(arguments: &[String]) -> std::io::Result<()> {
    let browser = arguments.first().is_some_and(|mode| mode == "--run-web-vm");
    let (monitor, kernel, authority, firstboot, login, init, extra, image, log_path) = match arguments {
        [verb, monitor, kernel, authority, firstboot, login, init, log] if verb == "--run-vm" =>
            (monitor, kernel, authority, firstboot, login, init, None, None, log),
        [verb, monitor, kernel, authority, firstboot, login, init, compositor, taskmgr, log]
            if verb == "--run-taskmgr-vm" || browser =>
            (monitor, kernel, authority, firstboot, login, init, Some((compositor, taskmgr)), None, log),
        [verb, monitor, kernel, authority, firstboot, login, init, compositor, taskmgr, image, log]
            if verb == "--run-taskmgr-vm" =>
            (monitor, kernel, authority, firstboot, login, init, Some((compositor, taskmgr)), Some(image), log),
        _ => return Err(std::io::Error::other("usage: terminal-vm --run-vm TD-VMM KERNEL AUTHD FIRSTBOOT LOGIN TD-INIT NEW-LOG; --run-taskmgr-vm adds COMPOSITOR TASKMGR [IMAGE] and --run-web-vm adds COMPOSITOR WEB before NEW-LOG")),
    };
    for input in [monitor, kernel, authority, firstboot, login, init, log_path]
        .into_iter()
        .chain(
            extra
                .into_iter()
                .flat_map(|(compositor, taskmgr)| [compositor, taskmgr]),
        )
        .chain(image)
    {
        if !Path::new(input).is_absolute() {
            return Err(std::io::Error::other(
                "VM artifact, image and log paths must be absolute",
            ));
        }
    }
    // Refuse overwriting a prior proof or an arbitrary caller file.
    let mut saved = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(log_path)?;
    let scratch = temp_dir::TempDir::new("td-terminal-vm")?;
    let mut archive = Vec::new();
    let mut inode = 1;
    for name in [".", "bin", "dev", "proc", "sys", "run", "etc", "tmp"] {
        entry(
            &mut archive,
            inode,
            name,
            if name == "tmp" { 0o41777 } else { 0o40755 },
            &[],
            0,
            0,
        );
        inode += 1;
    }
    for (name, mode, data, major, minor) in [
        ("dev/console", 0o20600, Vec::new(), 5, 1),
        ("dev/null", 0o20666, Vec::new(), 1, 3),
        ("dev/urandom", 0o20666, Vec::new(), 1, 9),
        ("td-terminal-test-vm", 0o100600, Vec::new(), 0, 0),
        (
            "pair-probe",
            0o100755,
            artifact(&std::env::current_exe()?)?,
            0,
            0,
        ),
        ("init", 0o120777, b"/pair-probe".to_vec(), 0, 0),
        (
            "bin/td-authd",
            0o100755,
            artifact(Path::new(authority))?,
            0,
            0,
        ),
        ("bin/td-init", 0o100755, artifact(Path::new(init))?, 0, 0),
        ("bin/umount", 0o120777, b"td-init".to_vec(), 0, 0),
        (
            "bin/td-firstboot",
            0o100755,
            artifact(Path::new(firstboot))?,
            0,
            0,
        ),
        ("bin/td-login", 0o100755, artifact(Path::new(login))?, 0, 0),
        ("bin/td-term", 0o120777, b"/pair-probe".to_vec(), 0, 0),
    ] {
        entry(&mut archive, inode, name, mode, &data, major, minor);
        inode += 1;
    }
    if let Some((compositor, taskmgr)) = extra {
        for (name, source) in [
            ("bin/td-compositor", compositor),
            (
                if browser {
                    "bin/td-web"
                } else {
                    "bin/td-taskmgr"
                },
                taskmgr,
            ),
        ] {
            entry(
                &mut archive,
                inode,
                name,
                0o100755,
                &artifact(Path::new(source))?,
                0,
                0,
            );
            inode += 1;
        }
    }
    if image.is_some() {
        entry(
            &mut archive,
            inode,
            "td-taskmgr-test-image",
            0o100600,
            &[],
            0,
            0,
        );
        inode += 1;
    }
    entry(&mut archive, inode, "TRAILER!!!", 0, &[], 0, 0);
    let initramfs = scratch.path().join("initramfs.cpio");
    fs::write(&initramfs, archive)?;
    let output_path = scratch.path().join("serial");
    let output = fs::File::create(&output_path)?;
    let mut guest = Guest(
        Command::new(monitor)
            .arg(kernel)
            .arg(&initramfs)
            .args([
                "console=ttyS0 rdinit=/init panic=-1",
                "--acpi",
                "--memory-mib",
                "512",
            ])
            .args(
                image
                    .into_iter()
                    .flat_map(|image| ["--disk-ro", image.as_str()]),
            )
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output)
            .spawn()?,
    );
    let mut serial = fs::File::open(output_path)?;
    let deadline = Instant::now() + Duration::from_secs(if extra.is_some() { 240 } else { 120 });
    let mut report = Vec::new();
    let mut bytes = [0u8; 8192];
    let verdict = loop {
        let count = serial.read(&mut bytes)?;
        let chunk = bytes
            .get(..count)
            .ok_or_else(|| std::io::Error::other("invalid serial count"))?;
        saved.write_all(chunk)?;
        report.extend_from_slice(chunk);
        let text = String::from_utf8_lossy(&report);
        let proof = if browser {
            proof_verdict(&text).map(|pass| pass && text.lines().any(|line| line == web::PROOF))
        } else if extra.is_some() {
            taskmgr_verdict(&text, image.is_some())
        } else {
            proof_verdict(&text)
        };
        match proof {
            Some(true) => break Ok(()),
            Some(false) => break Err(std::io::Error::other("VM terminal authority check failed")),
            None => {}
        }
        if report.len() > 2 * 1024 * 1024 || Instant::now() >= deadline {
            break Err(std::io::Error::other("VM output or time limit exceeded"));
        }
        if count == 0 {
            if guest.0.try_wait()?.is_some() {
                break Err(std::io::Error::other("VM exited before its proof marker"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    drop(guest);
    saved.sync_all()?;
    verdict?;
    println!("TD-TERMINAL-VM: PASS; serial proof saved to {log_path}");
    Ok(())
}

fn proof_verdict(text: &str) -> Option<bool> {
    let complete = text
        .rfind('\n')
        .and_then(|end| text.get(..=end))
        .unwrap_or("");
    if complete
        .lines()
        .any(|line| line.starts_with("TD-TERMINAL-VM: FAIL:"))
    {
        Some(false)
    } else if complete.lines().any(|line| line == "TD-TERMINAL-VM: PASS") {
        Some(true)
    } else {
        None
    }
}

#[test]
fn streamed_proof_requires_the_complete_exact_verdict_line() {
    for ending in ["\n", "\r\n"] {
        let good = format!("booting\nTD-TERMINAL-VM: PASS{ending}");
        for end in 0..good.len() {
            assert_eq!(proof_verdict(&good[..end]), None, "prefix {end}");
        }
        assert_eq!(proof_verdict(&good), Some(true));
        let bad = format!("booting\nTD-TERMINAL-VM: PASS-BROKEN{ending}");
        for end in 0..=bad.len() {
            assert_eq!(proof_verdict(&bad[..end]), None, "false prefix {end}");
        }
        assert_eq!(
            proof_verdict(&format!("{good}TD-TERMINAL-VM: FAIL: bad{ending}")),
            Some(false)
        );
    }
}

fn taskmgr_verdict(text: &str, image: bool) -> Option<bool> {
    match proof_verdict(text) {
        Some(true) => {
            let taskmgr = text.lines().any(|line| {
                line.strip_prefix(taskmgr::PROOF_PREFIX)
                    .is_some_and(|hash| {
                        hash.len() == 16
                            && hash
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
            });
            Some(taskmgr && (!image || text.lines().any(|line| line == taskmgr::IMAGE_PROOF)))
        }
        other => other,
    }
}
#[test]
fn taskmgr_mode_requires_exact_resource_and_image_evidence() {
    let pass = "TD-TERMINAL-VM: PASS\n";
    assert_eq!(taskmgr_verdict(pass, false), Some(false));
    for hash in [
        "",
        "0123456789abcde",
        "0123456789abcdeg",
        "0123456789ABCDEF",
    ] {
        assert_eq!(
            taskmgr_verdict(&format!("{}{hash}\n{pass}", taskmgr::PROOF_PREFIX), false),
            Some(false)
        );
    }
    let taskmgr = format!("{}0123456789abcdef\n{pass}", taskmgr::PROOF_PREFIX);
    assert_eq!(taskmgr_verdict(&taskmgr, false), Some(true));
    assert_eq!(taskmgr_verdict(&taskmgr, true), Some(false));
    assert_eq!(
        taskmgr_verdict(&format!("{}-wrong\n{taskmgr}", taskmgr::IMAGE_PROOF), true),
        Some(false)
    );
    assert_eq!(
        taskmgr_verdict(&format!("{}\n{taskmgr}", taskmgr::IMAGE_PROOF), true),
        Some(true)
    );
    assert_eq!(
        taskmgr_verdict(&format!("{taskmgr}TD-TERMINAL-VM: FAIL: later\n"), false),
        Some(false)
    );
}
