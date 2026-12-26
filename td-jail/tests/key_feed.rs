//! Security keys that come and go in a jail, over real mount namespaces.
//! Ordinary files stand in for the devices, so it needs no hardware and no
//! root, only an unprivileged user namespace. It has no test harness: a
//! process with a second thread cannot enter one.
//!
//! The roles, each started by the one before: `main` (a user namespace that
//! may mount), `host` (plugs and unplugs, and judges), `stage1`, `stage2`
//! and `app`.
#![allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]

#[allow(dead_code, unused_imports)]
#[path = "../../td-alloc/src/lib.rs"]
mod allocation;
#[path = "../../td-fs/src/device.rs"]
mod device;
#[allow(dead_code, unused_imports)]
#[path = "../../td-fido/src/hid_descriptor.rs"]
mod hid_descriptor;
#[allow(dead_code, unused_imports)]
#[path = "../src/key_feed.rs"]
mod key_feed;
#[path = "../src/liveness.rs"]
mod liveness;
#[allow(dead_code, unused_imports)]
#[path = "../../td-fido/shared/security_key.rs"]
mod security_key;
#[allow(dead_code, unused_imports)]
#[path = "../src/sys.rs"]
mod sys;

use key_feed::{Feed, Host, IdleReader, Keys, Mounted, SecurityKey, PLAN_CHECKED};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const ALLOC: allocation::Alloc = allocation::Alloc::UNLIMITED;
/// The jail's root in the scratch tmpfs, as td-jail places it.
const ROOT: &str = "/tmp/td-jail-root";
/// The stand-in for the host. Cargo made it, and nothing mounts over it.
const HOST: &str = env!("CARGO_TARGET_TMPDIR");
const LIMIT: Duration = Duration::from_secs(30);

const FIDO: &[u8] = &[
    0x06, 0xd0, 0xf1, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x20, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
    0x95, 0x40, 0x81, 0x02, 0x09, 0x21, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x40, 0x91,
    0x02, 0xc0,
];
/// A boot keyboard's first items.
const KEYBOARD: &[u8] = &[0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, 0x05, 0x07, 0xc0];

fn text_in(
    admission: &impl allocation::Reservations,
    args: std::fmt::Arguments<'_>,
) -> io::Result<String> {
    allocation::format_in(admission, args).map_err(|_| io::ErrorKind::OutOfMemory.into())
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("host") => host(),
        Some("stage1") => stage1(),
        Some("stage2") => stage2(),
        Some("app") => {
            io::stderr().write_all(b".").unwrap();
            loop {
                std::thread::sleep(LIMIT);
            }
        }
        _ => {
            // An execve keeps the capabilities of ID 0 alone.
            if let Err(error) = enter_user_namespace(0) {
                println!("key_feed: SKIPPED, no unprivileged user namespace: {error}");
                return;
            }
            let status = role("host").status().unwrap();
            assert!(status.success(), "{status}");
            println!("key_feed: ok");
        }
    }
}

fn role(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.arg(name);
    command
}

/// One account inside, as td-jail maps one. The namespace itself may be
/// refused; what follows may not.
fn enter_user_namespace(inside: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let me = fs::metadata("/proc/self")?;
    sys::unshare_namespaces(false)?;
    fs::write("/proc/self/setgroups", "deny\n").unwrap();
    fs::write("/proc/self/uid_map", format!("{inside} {} 1\n", me.uid())).unwrap();
    fs::write("/proc/self/gid_map", format!("{inside} {} 1\n", me.gid())).unwrap();
    Ok(())
}

fn mount(target: &str, filesystem: Option<&str>, flags: usize) {
    let target_text = CString::new(target).unwrap();
    let filesystem = filesystem.map(|name| CString::new(name).unwrap());
    sys::mount(
        filesystem.as_deref(),
        &target_text,
        filesystem.as_deref(),
        flags,
        None,
    )
    .unwrap_or_else(|error| panic!("mount {target}: {error}"));
}

fn leaf(port: &str, index: u8) -> String {
    format!("{HOST}/devices/{port}/0003:1/hidraw/hidraw{index}")
}

fn plug(port: &str, index: u8, descriptor: &[u8]) {
    let leaf = leaf(port, index);
    fs::create_dir_all(&leaf).unwrap();
    fs::write(format!("{leaf}/name"), port).unwrap();
    fs::write(format!("{leaf}/report_descriptor"), descriptor).unwrap();
    // Whole when it appears, as a device node is.
    let whole = format!("{HOST}/new");
    fs::write(&whole, port).unwrap();
    fs::rename(whole, format!("{HOST}/dev/hidraw{index}")).unwrap();
}

fn unplug(port: &str, index: u8) {
    fs::remove_file(format!("{HOST}/dev/hidraw{index}")).unwrap();
    fs::remove_dir_all(leaf(port, index)).unwrap();
}

/// Stage 2's lines until one is `expected`. No line may tell of a keyboard
/// or of something the jail could change.
fn expect(lines: &Receiver<String>, step: &str, expected: &str) {
    let end = Instant::now() + LIMIT;
    let mut last = String::new();
    while let Ok(line) = lines.recv_timeout(end.saturating_duration_since(Instant::now())) {
        assert!(
            !line.contains("keyboard") && !line.contains("bad"),
            "{step}: {line}"
        );
        if line == expected {
            println!("key_feed: {step}");
            return;
        }
        last = line;
    }
    panic!("{step}: expected {expected:?}, last saw {last:?}");
}

fn host() {
    mount("/", None, sys::MS_REC | sys::MS_PRIVATE);
    mount(HOST, Some("tmpfs"), 0);
    for name in ["dev", "dev/pts", "devices", "numbers"] {
        fs::create_dir(format!("{HOST}/{name}")).unwrap();
    }
    fs::write(format!("{HOST}/secret"), "host").unwrap();
    // A mount a user namespace may not leave out, as /dev holds.
    mount(&format!("{HOST}/dev/pts"), Some("tmpfs"), 0);
    plug("keyboard", 1, KEYBOARD);

    let mut stage1 = role("stage1").stdout(Stdio::piped()).spawn().unwrap();
    let (sender, lines) = mpsc::channel();
    let output = stage1.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if sender.send(line.unwrap()).is_err() {
                return;
            }
        }
    });

    let one = |port: &str, index: u8| {
        format!("dev=[hidraw{index}] keys=[hidraw{index}={port}/{port}] ports=[{port}]")
    };
    let none = "dev=[] keys=[] ports=[]";
    expect(&lines, "starts without a key", none);
    plug("alpha", 3, FIDO);
    expect(&lines, "first plug after the start", &one("alpha", 3));
    unplug("alpha", 3);
    expect(&lines, "unplug while held open", none);
    plug("alpha", 4, FIDO);
    expect(&lines, "replug at a new number", &one("alpha", 4));
    plug("beta", 5, FIDO);
    expect(
        &lines,
        "two keys",
        "dev=[hidraw4 hidraw5] keys=[hidraw4=alpha/alpha hidraw5=beta/beta] ports=[alpha beta]",
    );
    // Between two looks: the number names a keyboard when stage 1 looks.
    unplug("alpha", 4);
    plug("keyboard", 4, KEYBOARD);
    expect(&lines, "a keyboard takes the number", &one("beta", 5));
    unplug("beta", 5);
    plug("gamma", 5, FIDO);
    expect(&lines, "another key takes the number", &one("gamma", 5));
    // Long enough for several looks at the two keyboards.
    if let Ok(line) = lines.recv_timeout(Duration::from_millis(500)) {
        panic!("the view changed by itself: {line}");
    }

    stage1.kill().unwrap();
    stage1.wait().unwrap();
    // Stage 2 and the application hold the pipe: its end is theirs.
    match lines.recv_timeout(LIMIT) {
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            println!("key_feed: the jail ends with stage 1");
        }
        other => panic!("the jail outlived stage 1: {other:?}"),
    }
}

/// What `security_key::open` does for a device, by the files that stand in.
fn open(index: u8) -> io::Result<Option<SecurityKey>> {
    let path = format!("/dev/hidraw{index}");
    let Ok(node) = File::open(&path) else {
        return Ok(None);
    };
    let port = fs::read_to_string(&path)?;
    let syspath = format!("/sys/devices/{port}/0003:1/hidraw/hidraw{index}");
    let descriptor = fs::read(format!("{syspath}/report_descriptor"))?;
    if hid_descriptor::descriptor(&descriptor).is_err() {
        return Ok(None);
    }
    let sysfs = File::open(&syspath)?;
    Ok(Some(SecurityKey::new(index, node, sysfs, syspath.into())))
}

/// The production mounts, with each failure said: the feed only retries.
struct Loud<K>(K);

impl<K: Keys> Keys for Loud<K> {
    type Key = K::Key;
    fn index(key: &K::Key) -> u8 {
        K::index(key)
    }
    fn open(&mut self, index: u8) -> io::Result<Option<K::Key>> {
        self.0
            .open(index)
            .inspect_err(|error| eprintln!("key_feed: open {index}: {error}"))
    }
    fn attached(&mut self, key: &K::Key) -> bool {
        self.0.attached(key)
    }
    fn show(&mut self, key: &K::Key) -> io::Result<()> {
        self.0
            .show(key)
            .inspect_err(|error| eprintln!("key_feed: show {}: {error}", K::index(key)))
    }
    fn hide(&mut self, key: &K::Key) -> io::Result<()> {
        self.0
            .hide(key)
            .inspect_err(|error| eprintln!("key_feed: hide {}: {error}", K::index(key)))
    }
}

fn stage1() {
    enter_user_namespace(1000).unwrap();
    mount("/", None, sys::MS_REC | sys::MS_PRIVATE);
    mount("/tmp", Some("tmpfs"), sys::MS_NOSUID | sys::MS_NODEV);
    fs::create_dir(ROOT).unwrap();
    mount(ROOT, Some("tmpfs"), sys::MS_NOSUID | sys::MS_NODEV);
    for name in ["dev", "oldroot"] {
        fs::create_dir(format!("{ROOT}/{name}")).unwrap();
    }
    mount(
        &format!("{ROOT}/dev"),
        Some("tmpfs"),
        sys::MS_NOSUID | sys::MS_NOEXEC,
    );
    fs::create_dir(format!("{ROOT}/dev/pts")).unwrap();
    mount(&format!("{ROOT}/dev/pts"), Some("tmpfs"), 0);
    fs::write(format!("{ROOT}/dev/pts/ptmx"), "").unwrap();
    key_feed::prepare_sysfs(&ALLOC, ROOT).unwrap();
    key_feed::share(&ALLOC, ROOT).unwrap();

    sys::clear_ambient_capabilities().unwrap();
    let current = sys::capabilities().unwrap();
    sys::set_capabilities(sys::CapabilitySets {
        inheritable: 1 << sys::CAP_SYS_ADMIN,
        ..current
    })
    .unwrap();
    sys::raise_ambient_sys_admin().unwrap();
    let (proof, mut token) = io::pipe().unwrap();
    let (mut said, says) = UnixStream::pair().unwrap();
    let mut command = role("stage2");
    command.stdin(proof).stderr(OwnedFd::from(says));
    let mut child = command.spawn().unwrap();
    drop(command);

    let numbers = format!("{HOST}/numbers");
    let host = Host {
        dev: &format!("{HOST}/dev"),
        devices: &format!("{HOST}/devices"),
        numbers: &numbers,
    };
    key_feed::enter(&ALLOC, &host, ROOT).unwrap();
    for gone in [
        HOST,
        "/proc",
        "/etc",
        "/tmp",
        "/old",
        "/sys/fs",
        "/sys/class",
    ] {
        assert!(!Path::new(gone).exists(), "stage 1 still sees {gone}");
    }
    for fixed in ["/dev/x", "/sys/devices/x"] {
        let error = File::create(fixed).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ReadOnlyFilesystem, "{fixed}");
    }

    token.write_all(b"t").unwrap();
    let mut first = [0];
    said.read_exact(&mut first).unwrap();
    if first != [PLAN_CHECKED] {
        said.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut rest = String::new();
        let _ = said.read_to_string(&mut rest);
        panic!("stage 2: {}{rest}", char::from(first[0]));
    }
    let mut keys = Loud(Mounted {
        admission: &ALLOC,
        open,
    });
    let mut feed = Feed::new();
    said.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut rest = String::new();
    IdleReader {
        stream: &said,
        idle: || feed.tick(&ALLOC, &mut keys),
    }
    .read_to_string(&mut rest)
    .unwrap();
    panic!("stage 2 ended: {} {rest}", child.wait().unwrap());
}

fn names(path: &str) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn stage2() {
    io::stdin().read_exact(&mut [0]).unwrap();
    // The pivot below moves it too, since it shares this mount namespace. Its
    // byte says that it has loaded: after the pivot it would find no library.
    let mut app = role("app")
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    app.stderr.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    key_feed::receive(&ALLOC, ROOT).unwrap();
    let path = |text: &str| CString::new(text).unwrap();
    sys::pivot_root(&path(ROOT), &path(&format!("{ROOT}/oldroot"))).unwrap();
    std::env::set_current_dir("/").unwrap();
    sys::umount_detach(&path("/oldroot")).unwrap();
    sys::set_capabilities(sys::CapabilitySets {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    })
    .unwrap();
    assert_eq!(names("/sys/class/hidraw"), [""; 0]);
    io::stderr().write_all(&[PLAN_CHECKED]).unwrap();
    liveness::start_stage1_liveness_watcher().unwrap();

    let read_only = |result: io::Result<()>| {
        result.is_err_and(|error| error.kind() == io::ErrorKind::ReadOnlyFilesystem)
    };
    let mut held = Vec::new();
    let mut last = String::new();
    loop {
        let mut wrong = String::new();
        if app.try_wait().unwrap().is_some() {
            wrong = " bad=app".into();
        }
        for path in ["/dev/x", "/sys/devices/x", "/sys/class/hidraw/x"] {
            if !read_only(File::create(path).map(drop)) {
                wrong = format!(" bad={path}");
            }
        }
        if !Path::new("/dev/pts/ptmx").exists() {
            wrong = " bad=pts".into();
        }
        let mut keys = Vec::new();
        for name in names("/sys/class/hidraw") {
            let node = format!("/dev/{name}");
            let leaf = format!("/sys/class/hidraw/{name}");
            for path in [node.clone(), format!("{leaf}/name")] {
                let opened = OpenOptions::new().write(true).open(&path);
                if opened.is_ok() {
                    wrong = format!(" bad={path}");
                }
            }
            let read = |path: &str| fs::read_to_string(path).unwrap_or_else(|_| "?".into());
            keys.push(format!(
                "{name}={}/{}",
                read(&node),
                read(&format!("{leaf}/name"))
            ));
        }
        let mut nodes = names("/dev");
        nodes.retain(|name| name != "pts");
        let view = format!(
            "dev=[{}] keys=[{}] ports=[{}]{wrong}",
            nodes.join(" "),
            keys.join(" "),
            names("/sys/devices").join(" ")
        );
        if view != last {
            // As a browser does with a key it talks to.
            held.extend(nodes.iter().map(|name| File::open(format!("/dev/{name}"))));
            println!("{view}");
            last = view;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
