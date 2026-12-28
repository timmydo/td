//! Disposable guest proof using the target browser and real mount flags.
use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;

pub(super) const PROOF: &str =
    "TD-WEB-SAVE-VM: page and attachment uid=1000 mode=0600 ro=refused absent=refused";
const VIEW: &str = "/home/td/Downloads";
const HUMAN: &str = "/home/alice/Downloads";
const PAGE: &[u8] = b"<title>Report</title><p>Local document";
const FILE: &[u8] = b"chosen attachment";

fn init(args: &[&str]) {
    assert!(
        Command::new("/bin/td-init")
            .args(args)
            .status()
            .unwrap()
            .success(),
        "{args:?}"
    );
}

fn request(socket: &Path, words: &str) -> String {
    let mut peer = UnixStream::connect(socket).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let message = format!("1\t1\t{words}");
    peer.write_all(&(message.len() as u32).to_be_bytes())
        .unwrap();
    peer.write_all(message.as_bytes()).unwrap();
    let mut size = [0; 4];
    peer.read_exact(&mut size).unwrap();
    let count = u32::from_be_bytes(size) as usize;
    assert!(count <= 65536);
    let mut bytes = vec![0; count];
    peer.read_exact(&mut bytes).unwrap();
    let answer = String::from_utf8(bytes).unwrap();
    assert!(answer.starts_with("1\t1\tok\t"), "{answer}");
    answer
}

fn until(socket: &Path, check: impl Fn(&str) -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if socket.exists() {
            let state = request(socket, "state");
            if check(&state) {
                return;
            }
            assert!(Instant::now() < end, "{state}");
        }
        assert!(Instant::now() < end, "no control socket");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn answer(listener: &UnixListener, url: &str, page: bool) {
    let end = Instant::now() + Duration::from_secs(15);
    let mut peer = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10))
            }
            other => panic!("waiting for {url}: {other:?}"),
        }
    };
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut input = BufReader::new(&peer).take(65536);
    let mut head = String::new();
    while !head.ends_with("\n\n") {
        assert_ne!(input.read_line(&mut head).unwrap(), 0);
    }
    assert!(
        head.starts_with(&format!("td-fetch 1\nmethod GET\nurl {url}\n")),
        "{head}"
    );
    assert!(head.contains("\nstream\nbulk\n"), "{head}");
    let bytes = if page { PAGE } else { FILE };
    peer.write_all(b"td-fetch 1\nstatus 200\nheader content-type: text/html\n")
        .unwrap();
    if !page {
        peer.write_all(b"header content-disposition: attachment; filename=report.bin\n")
            .unwrap();
    }
    write!(peer, "stream\n\nchunk {}\n", bytes.len()).unwrap();
    peer.write_all(bytes).unwrap();
    peer.write_all(b"end\n").unwrap();
}

#[test]
fn initial_page_and_attachment_use_bulk_stream_framing() {
    let dir = temp_dir::TempDir::new("web-stream").unwrap();
    let socket = dir.path().join("fetch");
    let listener = UnixListener::bind(&socket).unwrap();
    for (page, url, bytes) in [
        (true, "https://example.org/page.html", PAGE),
        (false, "https://example.org/file", FILE),
    ] {
        let mut peer = UnixStream::connect(&socket).unwrap();
        write!(peer, "td-fetch 1\nmethod GET\nurl {url}\nstream\nbulk\n\n").unwrap();
        answer(&listener, url, page);
        let mut reply = String::new();
        peer.read_to_string(&mut reply).unwrap();
        let (headers, body) = reply.split_once("\n\n").unwrap();
        assert!(headers.ends_with("\nstream"), "{headers}");
        assert_eq!(headers.contains("content-disposition: attachment"), !page);
        assert_eq!(
            body,
            format!(
                "chunk {}\n{}end\n",
                bytes.len(),
                std::str::from_utf8(bytes).unwrap()
            )
        );
    }
}

fn runtime(tag: &str) -> temp_dir::TempDir {
    let dir = temp_dir::TempDir::new_in(Path::new("/run/user/1000"), tag).unwrap();
    // TempDir keeps the fixture inside a private outer directory.
    for path in [dir.path().parent().unwrap(), dir.path()] {
        std::os::unix::fs::chown(path, Some(1000), Some(1000)).unwrap();
    }
    dir
}

fn assert_empty() {
    for path in [HUMAN, VIEW] {
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
    }
}

fn save(display: &Path, page: bool, refusal: Option<&str>) {
    let runtime = runtime("web");
    let socket = runtime.path().join("control");
    let fetch = runtime.path().join("td-fetch");
    fs::create_dir(&fetch).unwrap();
    let listener = UnixListener::bind(fetch.join("socket")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for path in [&fetch, &fetch.join("socket")] {
        std::os::unix::fs::chown(path, Some(1000), Some(1000)).unwrap();
    }
    let url = if page {
        "https://example.org/page.html"
    } else {
        "https://example.org/file"
    };
    let mut browser = Guest(
        Command::new("/bin/td-web")
            .args(["--private", "--no-script", "--control-socket"])
            .arg(&socket)
            .arg(url)
            .env_clear()
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("TMPDIR", runtime.path())
            .env("XDG_CONFIG_HOME", runtime.path().join("config"))
            .env("HOME", "/home/td")
            .env("WAYLAND_DISPLAY", display)
            .env("TD_UI_FACE", "bitmap")
            .uid(1000)
            .gid(1000)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    answer(&listener, url, page);
    until(&socket, |state| {
        state.contains("\tloading=none\t") && state.contains("\tstatus=200\t")
    });
    assert_empty();
    request(&socket, "action\tsave");
    if let Some(reason) = refusal {
        until(&socket, |state| {
            state.contains(reason) && state.contains("td-ctl grant application web rw Downloads")
        });
        assert_empty();
    } else {
        if page {
            answer(&listener, url, true);
        }
        until(&socket, |state| state.contains("\tline=saved "));
        let name = if page { "page.html" } else { "report.bin" };
        let path = Path::new(HUMAN).join(name);
        let meta = fs::symlink_metadata(&path).unwrap();
        assert!(meta.is_file());
        assert_eq!((meta.uid(), meta.mode() & 0o7777), (1000, 0o600));
        assert_eq!(fs::read(&path).unwrap(), if page { PAGE } else { FILE });
        assert_eq!(fs::read_dir(HUMAN).unwrap().count(), 1);
        fs::remove_file(path).unwrap();
    }
    request(&socket, "action\tclose");
    assert!(wait(&mut browser.0).success());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

pub(super) fn run() {
    let root = runtime("web-seat");
    let session = root.path().join("session");
    let mut seat = Guest(
        Command::new("/bin/td-compositor")
            .args(["headless", "--session-dir"])
            .arg(&session)
            .args(["--width", "800", "--height", "600"])
            .uid(1000)
            .gid(1000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    BufReader::new(seat.0.stdout.take().unwrap())
        .take(4096)
        .read_line(&mut ready)
        .unwrap();
    assert!(ready.starts_with("TD-COMPOSITOR-HEADLESS-READY version=2 "));
    let display = session.join("wayland-0");
    fs::create_dir_all(VIEW).unwrap();
    fs::create_dir_all(HUMAN).unwrap();
    init(&["mount", "-t", "tmpfs", "none", HUMAN]);
    std::os::unix::fs::chown(HUMAN, Some(1000), Some(1000)).unwrap();
    std::os::unix::fs::chown(VIEW, Some(1000), Some(1000)).unwrap();
    init(&["mount", "-o", "bind", HUMAN, VIEW]);
    for page in [true, false] {
        save(&display, page, None);
    }
    init(&["mount", "-o", "remount,bind,ro", VIEW]);
    for page in [true, false] {
        save(&display, page, Some("is read-only"));
    }
    init(&["umount", VIEW]);
    for page in [true, false] {
        save(&display, page, Some("no grant"));
    }
    init(&["umount", HUMAN]);
    drop(seat.0.stdin.take());
    assert!(wait(&mut seat.0).success());
    println!("{PROOF}");
}
