#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! td-fetchd's streamed replies end to end over the built td-net: each
//! test runs the service as a process of its own, `td-net fetchd run`
//! with `--allow-loopback` and the test-only bounds, since a streamed
//! request's exchange runs in a `td-fetchd origin` process the service
//! starts from its own binary. The origins are scripted per connection on
//! loopback.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const TD_NET: &str = env!("CARGO_BIN_EXE_td-net");
const PROTOCOL: &str = "td-fetch 1";
/// The service's frame bound.
const MAX_CHUNK: usize = 64 * 1024;
/// How long a scripted origin waits for its one connection.
const ORIGIN_PATIENCE: Duration = Duration::from_secs(20);

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The service, killed with its directory when the test is done.
struct Service {
    child: Child,
    socket: PathBuf,
    _dir: td_fs::TempDir,
}

impl Service {
    /// The lenient service with the given test bounds.
    fn start(tag: &str, bounds: &[&str]) -> Service {
        let mut flags = vec!["--allow-loopback"];
        flags.extend_from_slice(bounds);
        Service::with_flags(tag, &flags)
    }

    fn with_flags(tag: &str, flags: &[&str]) -> Service {
        let dir = td_fs::TempDir::new(&format!("td-fetch-stream-{tag}")).unwrap();
        let socket = dir.join("td-fetch").join("socket");
        let child = Command::new(TD_NET)
            .args(["fetchd", "run", "--socket"])
            .arg(&socket)
            .args(flags)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        // Held before the wait, so a service that never listens is killed.
        let service = Service {
            child,
            socket,
            _dir: dir,
        };
        until("the service's socket", || {
            UnixStream::connect(&service.socket).is_ok()
        });
        service
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One origin connection on loopback, answered by `script` once its
/// request is read; the request comes back through the handle. `None`
/// where the sandbox has no loopback to bind.
fn scripted_origin(
    script: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> Option<(u16, std::thread::JoinHandle<Vec<u8>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    listener.set_nonblocking(true).ok()?;
    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + ORIGIN_PATIENCE;
        loop {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                    let raw = read_http_request(&mut conn);
                    script(&mut conn);
                    return raw;
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return Vec::new(),
            }
        }
    });
    Some((port, handle))
}

fn read_http_request(conn: &mut TcpStream) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = conn.read(&mut chunk) {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if raw.len() >= end + 4 + length {
                break;
            }
        }
    }
    raw
}

/// Waits, up to five seconds, for the origin's connection to close under
/// it, and says when it did.
fn closed_under(conn: &mut TcpStream) -> Option<Instant> {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
    let mut scratch = [0u8; 64];
    loop {
        match conn.read(&mut scratch) {
            Ok(0) => return Some(Instant::now()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                return Some(Instant::now())
            }
            Err(_) => return None,
        }
    }
}

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn chunked_head(extra: &str) -> String {
    format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n{extra}\r\n")
}

fn http_chunk(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("{:x}\r\n", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
    out
}

fn request_bytes(head: &str, body: &[u8]) -> Vec<u8> {
    let mut bytes = format!("{PROTOCOL}\n{head}\n").into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn open_stream(socket: &Path, head: &str, body: &[u8]) -> BufReader<UnixStream> {
    let mut stream = UnixStream::connect(socket).unwrap();
    // A service that never answers fails the test rather than hanging it.
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    stream.write_all(&request_bytes(head, body)).unwrap();
    BufReader::new(stream)
}

fn stream_get(port: u16, path: &str) -> String {
    format!("method GET\nurl http://127.0.0.1:{port}{path}\nstream\n")
}

/// A counted request's reply: its head lines and its body.
fn ask(socket: &Path, head: &str) -> (Vec<String>, Vec<u8>) {
    let mut reader = open_stream(socket, head, b"");
    let lines = read_head(&mut reader);
    let mut body = Vec::new();
    reader.read_to_end(&mut body).unwrap();
    (lines, body)
}

/// The reply's head lines, up to the blank line.
fn read_head(reader: &mut impl BufRead) -> Vec<String> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end_matches('\n').to_string();
        if line.is_empty() {
            return lines;
        }
        lines.push(line);
    }
}

/// One frame's bytes, or the line that ended the stream. Every frame
/// keeps the bound.
fn read_frame(reader: &mut impl BufRead) -> Result<Vec<u8>, String> {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let line = line.trim_end_matches('\n');
    let Some(count) = line.strip_prefix("chunk ") else {
        return Err(line.to_string());
    };
    let count: usize = count.parse().unwrap();
    assert!((1..=MAX_CHUNK).contains(&count), "a frame of {count}");
    let mut bytes = vec![0u8; count];
    reader.read_exact(&mut bytes).unwrap();
    Ok(bytes)
}

/// At least `count` bytes of frames, however the service cut them.
fn read_bytes(reader: &mut impl BufRead, count: usize) -> Vec<u8> {
    let mut got = Vec::new();
    while got.len() < count {
        match read_frame(reader) {
            Ok(bytes) => got.extend_from_slice(&bytes),
            Err(last) => panic!("{last:?} after {} of {count} bytes", got.len()),
        }
    }
    got
}

/// The rest of the frames' bytes and the line that ended them, after
/// which the service has closed.
fn read_rest(reader: &mut impl BufRead) -> (Vec<u8>, String) {
    let mut body = Vec::new();
    loop {
        match read_frame(reader) {
            Ok(bytes) => body.extend_from_slice(&bytes),
            Err(last) => {
                let mut after = Vec::new();
                reader.read_to_end(&mut after).unwrap();
                assert!(after.is_empty(), "{after:?} after {last:?}");
                return (body, last);
            }
        }
    }
}

fn last_line(reader: &mut impl BufRead) -> Option<String> {
    read_head(reader).last().cloned()
}

#[test]
fn a_streamed_request_is_refused_as_a_counted_one_is() {
    // The strict service, as units run it.
    let service = Service::with_flags("refused", &[]);
    for (head, line) in [
        (
            "method GET\nurl http://127.0.0.1:1/\nstream\n",
            "error refused: loopback address".to_string(),
        ),
        (
            "method GET\nurl ftp://h/\nstream\n",
            "error refused: scheme \"ftp\"".to_string(),
        ),
        (
            // td-url refuses this authority before anything is resolved; a
            // naive split would read it as a public host.
            "method GET\nurl http://0.0.0.1:1\\@203.0.113.34/\nstream\n",
            "error transport: http://0.0.0.1:1\\@203.0.113.34/: bad URL: the URL has a backslash"
                .to_string(),
        ),
        (
            "method GET\nurl http://h/\nredirects 6\nstream\n",
            "error refused: redirects over 5".to_string(),
        ),
        (
            "method POST\nurl http://h/\nredirects 1\nstream\nbody 0\n",
            "error malformed: a POST with redirects".to_string(),
        ),
        (
            "method GET\nurl http://h/\nlimit 0\nstream\n",
            "error malformed: limit \"0\"".to_string(),
        ),
    ] {
        let (lines, body) = ask(&service.socket, head);
        assert_eq!(lines, [PROTOCOL.to_string(), line], "{head:?}");
        assert!(body.is_empty(), "{head:?}");
    }
    // The test bounds are refused to a strict service.
    let refused = Command::new(TD_NET)
        .args([
            "fetchd",
            "run",
            "--socket",
            "/nonexistent/s",
            "--stream-total-ms",
            "5",
        ])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("needs --allow-loopback"));
}

#[test]
fn a_stream_is_relayed_frame_by_frame_as_it_arrives() {
    let service = Service::start("frames", &[]);
    let rest = vec![b'x'; 3 * MAX_CHUNK / 2 + 7];
    let sent = rest.clone();
    let (go, wait) = mpsc::channel::<()>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("Content-Type: text/event-stream\r\n").as_bytes());
        let _ = conn.write_all(&http_chunk(b"data: one\n\n"));
        let _ = conn.flush();
        // The rest only once the client holds the first piece: what it
        // read was relayed as it came, not gathered.
        let _ = wait.recv_timeout(Duration::from_secs(10));
        let _ = conn.write_all(&http_chunk(&sent));
        let _ = conn.write_all(b"0\r\n\r\n");
        let _ = conn.flush();
    }) else {
        return;
    };
    let mut reader = open_stream(
        &service.socket,
        &format!(
            "method POST\nurl http://127.0.0.1:{port}/chat\nheader content-type: application/json\nstream\nbody 2\n"
        ),
        b"{}",
    );
    assert_eq!(
        read_head(&mut reader),
        [
            PROTOCOL,
            "status 200",
            "header content-type: text/event-stream",
            "stream"
        ]
    );
    assert_eq!(read_bytes(&mut reader, 11), b"data: one\n\n");
    go.send(()).unwrap();
    let (body, last) = read_rest(&mut reader);
    assert_eq!(body, rest);
    assert_eq!(last, "end");
    let request = String::from_utf8_lossy(&origin.join().unwrap()).to_ascii_lowercase();
    assert!(request.starts_with("post /chat http/1.1"), "{request}");
    assert!(request.contains("accept-encoding: identity"), "{request}");
    assert!(request.contains("user-agent: td-fetchd/1"), "{request}");
    assert!(
        request.contains("content-type: application/json"),
        "{request}"
    );
    assert!(request.ends_with("{}"), "{request}");
    // An answer over 400 streams as well, a counted body as a chunked one.
    let Some((port, origin)) = scripted_origin(|conn| {
        let _ = conn.write_all(response("429 Too Many Requests", "", "slow down").as_bytes());
    }) else {
        return;
    };
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    let head = read_head(&mut reader);
    assert_eq!(head.get(1).map(String::as_str), Some("status 429"));
    assert_eq!(head.last().map(String::as_str), Some("stream"));
    assert_eq!(
        read_rest(&mut reader),
        (b"slow down".to_vec(), "end".to_string())
    );
    let _ = origin.join();
}

#[test]
fn a_streamed_body_keeps_the_limit_over_the_sum_of_its_frames() {
    let service = Service::start("limit", &[]);
    for (limit, last) in [
        (120, "end"),
        (100, "error refused: response over 100 bytes"),
    ] {
        let (go, wait) = mpsc::channel::<()>();
        let Some((port, origin)) = scripted_origin(move |conn| {
            let _ = conn.write_all(chunked_head("").as_bytes());
            let _ = conn.write_all(&http_chunk(&[b'a'; 60]));
            let _ = conn.flush();
            let _ = wait.recv_timeout(Duration::from_secs(10));
            let _ = conn.write_all(&http_chunk(&[b'b'; 60]));
            let _ = conn.write_all(b"0\r\n\r\n");
        }) else {
            return;
        };
        let mut reader = open_stream(
            &service.socket,
            &format!("method GET\nurl http://127.0.0.1:{port}/\nlimit {limit}\nstream\n"),
            b"",
        );
        assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
        assert_eq!(read_bytes(&mut reader, 60), [b'a'; 60]);
        go.send(()).unwrap();
        let (rest, ended) = read_rest(&mut reader);
        assert_eq!(ended, last, "limit {limit}");
        // What the client is given never passes the limit.
        if limit == 120 {
            assert_eq!(rest, [b'b'; 60]);
        } else {
            assert!(rest.is_empty(), "{rest:?}");
        }
        let _ = origin.join();
    }
}

#[test]
fn an_origin_that_breaks_off_mid_body_ends_the_stream_in_an_error_line() {
    let service = Service::start("broken", &[]);
    for (answer, received) in [
        // Ten bytes of a hundred promised, then the connection closes.
        (
            vec![
                "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n0123456789"
                    .to_string(),
            ],
            &b"0123456789"[..],
        ),
        // A chunk size that is not one, after a chunk that was, arriving
        // in a read of its own: the chunk before it is relayed first.
        (
            vec![
                format!("{}5\r\nhello\r\n", chunked_head("")),
                "zz\r\n".to_string(),
            ],
            &b"hello"[..],
        ),
    ] {
        let Some((port, origin)) = scripted_origin(move |conn| {
            for part in answer {
                let _ = conn.write_all(part.as_bytes());
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(100));
            }
        }) else {
            return;
        };
        let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
        assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
        let (body, last) = read_rest(&mut reader);
        assert_eq!(body, received);
        assert!(last.starts_with("error transport: read body: "), "{last}");
        let _ = origin.join();
    }
}

#[test]
fn a_silent_origin_ends_the_stream_at_the_idle_deadline() {
    let service = Service::start("idle", &["--stream-idle-ms", "300"]);
    // Silent mid-body: the frames so far, then the idle error line.
    let Some((port, origin)) = scripted_origin(|conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let _ = conn.write_all(&http_chunk(b"abc"));
        let _ = conn.flush();
        std::thread::sleep(Duration::from_secs(3));
    }) else {
        return;
    };
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    assert_eq!(read_bytes(&mut reader, 3), b"abc");
    let silent = Instant::now();
    let (rest, last) = read_rest(&mut reader);
    assert!(rest.is_empty(), "{rest:?}");
    assert_eq!(last, "error transport: the origin sent nothing for 300ms");
    assert!(
        silent.elapsed() < Duration::from_secs(2),
        "{:?}",
        silent.elapsed()
    );
    let _ = origin.join();
    // Silent before its head: the `error` head a counted request gets.
    let Some((port, origin)) = scripted_origin(|_| std::thread::sleep(Duration::from_secs(3)))
    else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    let head = read_head(&mut reader);
    assert_eq!(head.len(), 2, "{head:?}");
    assert!(head[1].starts_with("error transport: "), "{head:?}");
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    let _ = origin.join();
}

/// A redirect answered on a kept-alive connection is not followed on that
/// connection: the streamed exchange keeps nothing, so the next hop is a
/// connection of its own under the same idle deadline.
#[test]
fn a_redirect_on_a_kept_connection_keeps_the_idle_deadline() {
    let service = Service::start(
        "redirect",
        &["--stream-idle-ms", "300", "--stream-total-ms", "5000"],
    );
    // A pooling client asks for the second hop here and waits on this
    // silence; one that pools nothing asks on a new connection, which the
    // listener's backlog holds unanswered.
    let Some((port, origin)) = scripted_origin(|conn| {
        let _ =
            conn.write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\n\r\n");
        let _ = conn.flush();
        let _ = read_http_request(conn);
        std::thread::sleep(Duration::from_secs(3));
    }) else {
        return;
    };
    let started = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/first"), b"");
    let head = read_head(&mut reader);
    assert_eq!(head.len(), 2, "{head:?}");
    assert!(head[1].starts_with("error transport: "), "{head:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let _ = origin.join();
}

#[test]
fn an_origin_that_never_falls_silent_ends_at_the_total() {
    let service = Service::start(
        "total",
        &["--stream-idle-ms", "2000", "--stream-total-ms", "1000"],
    );
    // A piece every 50 ms, never idle, for three seconds; the origin sees
    // its connection go when the total kills the exchange.
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        for _ in 0..60 {
            if conn.write_all(&http_chunk(b"a")).is_err() {
                let _ = closed.send(Instant::now());
                return;
            }
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = conn.write_all(b"0\r\n\r\n");
    }) else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    let (body, last) = read_rest(&mut reader);
    assert_eq!(last, "error transport: the stream ran past its 1s total");
    assert!(!body.is_empty() && body.len() < 60, "{}", body.len());
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    let when = heard.recv_timeout(Duration::from_secs(4)).unwrap();
    assert!(when.duration_since(asked) < Duration::from_secs(3));
    let _ = origin.join();
    // A head a byte at a time is answered at the total too, and the
    // origin's connection goes with the exchange rather than outliving it.
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let head = format!("HTTP/1.1 200 OK\r\nX-Pad: {}\r\n\r\n", "p".repeat(40));
        for byte in head.as_bytes() {
            if conn.write_all(&[*byte]).is_err() {
                let _ = closed.send(Instant::now());
                return;
            }
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(50));
        }
    }) else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(
        read_head(&mut reader),
        [
            PROTOCOL,
            "error transport: the stream ran past its 1s total"
        ]
    );
    assert!(
        asked.elapsed() < Duration::from_secs(3),
        "{:?}",
        asked.elapsed()
    );
    let when = heard.recv_timeout(Duration::from_secs(4)).unwrap();
    assert!(when.duration_since(asked) < Duration::from_secs(3));
    let _ = origin.join();
}

/// A client that stops reading but keeps its connection open does not keep
/// the origin's exchange past the total: writing to it is held to the
/// total as well as to the client's budget, here the longer.
#[test]
fn a_client_that_stops_reading_does_not_hold_the_origin_past_the_total() {
    let service = Service::start(
        "stalled",
        &[
            "--client-ms",
            "8000",
            "--stream-idle-ms",
            "5000",
            "--stream-total-ms",
            "1000",
        ],
    );
    // As fast as it can, until its connection goes.
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let piece = http_chunk(&[b'z'; 16 * 1024]);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            if conn.write_all(&piece).is_err() {
                let _ = closed.send(Instant::now());
                return;
            }
        }
    }) else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    // Read nothing more, and hold the connection open.
    let when = heard
        .recv_timeout(Duration::from_secs(10))
        .expect("the origin's connection outlived the total");
    assert!(
        when.duration_since(asked) < Duration::from_secs(4),
        "{:?}",
        when.duration_since(asked)
    );
    drop(reader);
    let _ = origin.join();
}

/// A client that hangs up while the relay waits to write to it, having
/// stopped reading, is seen to go as promptly as one that hangs up during
/// the origin's silence; closing only its writing half is a hang-up.
#[test]
fn a_client_that_hangs_up_while_a_write_waits_ends_the_stream() {
    let service = Service::start(
        "stalled-hangup",
        &[
            "--client-ms",
            "8000",
            "--stream-idle-ms",
            "10000",
            "--stream-total-ms",
            "20000",
        ],
    );
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let piece = http_chunk(&[b'z'; 16 * 1024]);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            if conn.write_all(&piece).is_err() {
                let _ = closed.send(Instant::now());
                return;
            }
        }
    }) else {
        return;
    };
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    // Every buffer between the relay and here fills, and its write waits.
    std::thread::sleep(Duration::from_secs(1));
    reader
        .get_ref()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    let hung_up = Instant::now();
    let when = heard
        .recv_timeout(Duration::from_secs(12))
        .expect("the origin's connection outlived the client's");
    assert!(
        when.duration_since(hung_up) < Duration::from_secs(3),
        "{:?}",
        when.duration_since(hung_up)
    );
    drop(reader);
    let _ = origin.join();
}

/// The transport holds a chunk-size line to 4 KiB (td-h1's line bound); an
/// origin that sends an endless one at full speed is refused there, well inside the
/// origin process's memory bound and before any deadline, and its
/// connection goes with the process.
#[test]
fn an_endless_chunk_size_line_is_refused_within_the_memory_bound() {
    let service = Service::start(
        "memory",
        &[
            "--stream-memory-mib",
            "32",
            "--stream-idle-ms",
            "5000",
            "--stream-total-ms",
            "20000",
        ],
    );
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let digits = vec![b'1'; 64 * 1024];
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            if conn.write_all(&digits).is_err() {
                let _ = closed.send(Instant::now());
                return;
            }
        }
    }) else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    let (body, last) = read_rest(&mut reader);
    assert!(body.is_empty());
    assert!(last.starts_with("error transport: read body: "), "{last}");
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "{:?}",
        asked.elapsed()
    );
    heard.recv_timeout(Duration::from_secs(5)).unwrap();
    let _ = origin.join();
}

/// The memory bound end to end: an origin process past it exits with its
/// own status, and the relay names the bound. One MiB is less than the
/// process holds from its start, so it ends at its first look, wherever the
/// exchange has got to, and the reply carries the bound either as its error
/// head or as the stream's last line.
#[test]
fn an_origin_process_past_its_memory_bound_is_refused_by_name() {
    let service = Service::start("swollen", &["--stream-memory-mib", "1"]);
    let Some((port, origin)) = scripted_origin(|conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let _ = conn.flush();
        std::thread::sleep(Duration::from_secs(5));
    }) else {
        return;
    };
    let asked = Instant::now();
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    let mut reply = String::new();
    reader.read_to_string(&mut reply).unwrap();
    let bound = "error refused: the exchange with the origin passed its 1 MiB memory bound";
    assert!(reply.lines().any(|line| line == bound), "{reply:?}");
    assert!(
        asked.elapsed() < Duration::from_secs(5),
        "{:?}",
        asked.elapsed()
    );
    // The origin may never have been reached; its thread is not waited on.
    drop(origin);
}

/// The client's budget is for writing to it, not for the origin's wait: a
/// head slower than the budget, within the idle deadline, is relayed.
#[test]
fn a_head_slower_than_the_client_budget_is_relayed() {
    let service = Service::start("slow-head", &["--client-ms", "1000"]);
    let Some((port, origin)) = scripted_origin(|conn| {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = conn.write_all(response("200 OK", "", "late").as_bytes());
    }) else {
        return;
    };
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(
        read_head(&mut reader),
        [PROTOCOL, "status 200", "header content-length: 4", "stream"]
    );
    assert_eq!(
        read_rest(&mut reader),
        (b"late".to_vec(), "end".to_string())
    );
    let _ = origin.join();
}

/// A client that hangs up ends its exchange, the origin's connection with
/// it, whether the origin is sending or silent: a silent one is seen to go
/// between the relay's waits rather than at the next frame.
#[test]
fn a_client_that_hangs_up_closes_the_origin_connection() {
    let service = Service::start("hangup", &["--stream-idle-ms", "10000"]);
    for silent in [false, true] {
        let (closed, heard) = mpsc::channel::<Instant>();
        let Some((port, origin)) = scripted_origin(move |conn| {
            let _ = conn.write_all(chunked_head("").as_bytes());
            let _ = conn.write_all(&http_chunk(b"tick"));
            let _ = conn.flush();
            if silent {
                if let Some(when) = closed_under(conn) {
                    let _ = closed.send(when);
                }
                return;
            }
            for _ in 0..200 {
                if conn.write_all(&http_chunk(b"tick")).is_err() {
                    let _ = closed.send(Instant::now());
                    return;
                }
                let _ = conn.flush();
                std::thread::sleep(Duration::from_millis(25));
            }
        }) else {
            return;
        };
        let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
        assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
        read_bytes(&mut reader, 4);
        drop(reader);
        let hung_up = Instant::now();
        let when = heard
            .recv_timeout(Duration::from_secs(4))
            .expect("the origin's connection outlived the client's");
        assert!(
            when.duration_since(hung_up) < Duration::from_secs(2),
            "silent {silent}"
        );
        let _ = origin.join();
    }
    // The service goes on.
    let (lines, _) = ask(&service.socket, "method GET\nurl ftp://127.0.0.1/\n");
    assert_eq!(lines[1], "error refused: scheme \"ftp\"");
}

/// Streams do not hold the service's workers: with every stream place
/// taken, twice the workers, each stream's head, a counted request and a
/// ninth stream's refusal are answered at once.
#[test]
fn open_streams_leave_the_workers_to_counted_requests() {
    let service = Service::start(
        "workers",
        &["--stream-idle-ms", "20000", "--stream-total-ms", "30000"],
    );
    let mut open = Vec::new();
    for _ in 0..8 {
        // Each origin holds its stream open until the test lets it go.
        let (release, held) = mpsc::channel::<()>();
        let Some((port, origin)) = scripted_origin(move |conn| {
            let _ = conn.write_all(chunked_head("").as_bytes());
            let _ = conn.flush();
            let _ = held.recv_timeout(Duration::from_secs(20));
        }) else {
            return;
        };
        let asked = Instant::now();
        let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
        assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
        assert!(
            asked.elapsed() < Duration::from_secs(2),
            "stream {}: {:?}",
            open.len(),
            asked.elapsed()
        );
        open.push((reader, release, origin));
    }
    let asked = Instant::now();
    let (lines, _) = ask(&service.socket, "method GET\nurl ftp://127.0.0.1/\n");
    assert_eq!(lines[1], "error refused: scheme \"ftp\"");
    let (lines, body) = ask(&service.socket, &stream_get(1, "/"));
    assert_eq!(
        lines,
        [
            PROTOCOL,
            "error refused: all 8 places for streamed exchanges are taken"
        ]
    );
    assert!(body.is_empty());
    assert!(
        asked.elapsed() < Duration::from_secs(1),
        "{:?}",
        asked.elapsed()
    );
    for (reader, release, origin) in open {
        drop(reader);
        drop(release);
        let _ = origin.join();
    }
}

/// The origin process dies with the service: killed outright, the service
/// signals nothing, and the process sees its parent go and ends, closing
/// the origin's connection.
#[test]
fn an_origin_process_ends_with_the_service() {
    let mut service = Service::start("parent", &["--stream-idle-ms", "10000"]);
    let (closed, heard) = mpsc::channel::<Instant>();
    let Some((port, origin)) = scripted_origin(move |conn| {
        let _ = conn.write_all(chunked_head("").as_bytes());
        let _ = conn.flush();
        if let Some(when) = closed_under(conn) {
            let _ = closed.send(when);
        }
    }) else {
        return;
    };
    let mut reader = open_stream(&service.socket, &stream_get(port, "/"), b"");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    service.child.kill().unwrap();
    service.child.wait().unwrap();
    let killed = Instant::now();
    let when = heard
        .recv_timeout(Duration::from_secs(4))
        .expect("the origin process outlived the service");
    assert!(when.duration_since(killed) < Duration::from_secs(2));
    let _ = origin.join();
}

/// The caller sees the first frame before the last compressed byte
/// arrives. The plaintext never fits the worker's 32 MiB allowance.
#[test]
fn navigation_compression_streams_past_worker_memory() {
    let service = Service::start(
        "compressed-navigation",
        &["--websockets", "--stream-memory-mib", "32"],
    );
    let member = td_inflate::deflate::gzip(&vec![b'x'; 1 << 20], 1);
    let (resume, paused) = mpsc::channel();
    let Some((port, origin)) = scripted_origin(move |conn| {
        write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            member.len() * 100
        )
        .unwrap();
        conn.write_all(&member).unwrap();
        paused.recv_timeout(Duration::from_secs(10)).unwrap();
        for _ in 1..100 {
            conn.write_all(&member).unwrap();
        }
    }) else {
        return;
    };
    let head = format!(
        "method POST\nurl http://127.0.0.1:{port}/once\nlimit {}\n\
         redirects 0\nstream\nbulk\nnavigation\nbody 3\n",
        u64::MAX,
    );
    let mut reader = open_stream(&service.socket, &head, b"x=y");
    assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
    let first = read_frame(&mut reader).unwrap();
    assert!(first.iter().all(|&b| b == b'x'));
    resume.send(()).unwrap();
    let mut bytes = first.len();
    loop {
        match read_frame(&mut reader) {
            Ok(frame) => {
                assert!(frame.iter().all(|&b| b == b'x'));
                bytes += frame.len();
            }
            Err(line) => {
                assert_eq!(line, "end");
                break;
            }
        }
    }
    assert_eq!(bytes, 100 << 20);
    let raw = origin.join().unwrap();
    assert!(raw.starts_with(b"POST /once ") && raw.ends_with(b"x=y"));
}

/// Failures after the first frame must cross the worker pipe. Dropping a
/// provisional body must close the origin even if it withholds the trailer.
#[test]
fn navigation_compression_late_errors_and_hangup() {
    let service = Service::start("compressed-end", &["--websockets"]);
    let plain = vec![b'y'; td_inflate::WINDOW_BYTES];
    let member = td_inflate::deflate::gzip(&plain, 1);
    let mut corrupt = member.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut trailing = vec![0x78, 0x9c];
    trailing.extend(td_inflate::deflate::compress(&plain, 1));
    trailing.extend(td_inflate::adler32(&plain).to_be_bytes());
    trailing.push(0);
    let mut cut = member;
    cut.truncate(cut.len() - 1);
    for (coding, wire, disconnect) in [
        ("gzip", corrupt, false),
        ("deflate", trailing, false),
        ("gzip", cut.clone(), false),
        ("gzip", cut, true),
    ] {
        let Some((port, origin)) = scripted_origin(move |conn| {
            let head = chunked_head(&format!("Content-Encoding: {coding}\r\n"));
            conn.write_all(head.as_bytes()).unwrap();
            conn.write_all(&http_chunk(&wire)).unwrap();
            if disconnect {
                assert!(
                    closed_under(conn).is_some(),
                    "the origin connection outlived the client"
                );
            } else {
                conn.write_all(b"0\r\n\r\n").unwrap();
            }
        }) else {
            return;
        };
        let head = format!(
            "{}redirects 0\nbulk\nnavigation\n",
            stream_get(port, "/once")
        );
        let mut client = open_stream(&service.socket, &head, b"");
        assert_eq!(last_line(&mut client).as_deref(), Some("stream"));
        assert_eq!(read_frame(&mut client).unwrap(), plain);
        if !disconnect {
            let (more, last) = read_rest(&mut client);
            assert!(more.is_empty());
            assert!(
                last.starts_with("error refused: content decoding:"),
                "{last}"
            );
        }
        drop(client);
        origin.join().unwrap();
    }
}

#[test]
fn navigation_compression_requires_a_browser_service() {
    let service = Service::start("navigation-scope", &[]);
    let (lines, _) = ask(
        &service.socket,
        "method GET\nurl http://127.0.0.1:1/\nredirects 0\nstream\nbulk\nnavigation\n",
    );
    assert_eq!(
        lines,
        [
            PROTOCOL,
            "error refused: navigation requires the browser service"
        ]
    );
}

/// A bulk download has no total, of time or of bytes: it goes on past the
/// stream total and the held response cap, and the same request without
/// the line is held to both.
#[test]
fn a_bulk_download_ends_with_its_bytes_and_not_at_a_total() {
    const HELD: usize = 64 << 20;
    let service = Service::start("bulk-get", &["--stream-total-ms", "400"]);
    for bulk in [true, false] {
        let Some((port, origin)) = scripted_origin(move |conn| {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", HELD + 9);
            let _ = conn.write_all(head.as_bytes());
            let _ = conn.write_all(b"first");
            std::thread::sleep(Duration::from_millis(800));
            let step = vec![b'x'; 1 << 20];
            for _ in 0..HELD >> 20 {
                if conn.write_all(&step).is_err() {
                    return;
                }
            }
            let _ = conn.write_all(b"last");
        }) else {
            return;
        };
        let line = if bulk { "bulk\n" } else { "" };
        let mut reader = open_stream(
            &service.socket,
            &format!(
                "method GET\nurl http://127.0.0.1:{port}/iso\nlimit {}\nredirects 0\nstream\n{line}",
                u64::MAX
            ),
            b"",
        );
        assert_eq!(last_line(&mut reader).as_deref(), Some("stream"));
        let mut read = 0usize;
        let last = loop {
            match read_frame(&mut reader) {
                Ok(bytes) => read += bytes.len(),
                Err(last) => break last,
            }
        };
        if bulk {
            assert_eq!((read, last.as_str()), (HELD + 9, "end"));
        } else {
            assert_eq!(read, 5);
            assert!(
                last.starts_with("error transport: the stream ran past"),
                "{last}"
            );
        }
        drop(reader);
        origin.join().unwrap();
    }
}

/// A bulk body reaches the origin whole while no process holds it: it is
/// larger than an origin process may be. Without the line the service
/// refuses its length before reading it.
#[test]
fn a_bulk_upload_passes_through_a_memory_bound_smaller_than_it() {
    const LENGTH: usize = 80 << 20;
    let service = Service::start("bulk-post", &["--stream-memory-mib", "32"]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = std::thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&conn);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        let read = std::io::copy(
            &mut reader.by_ref().take(LENGTH as u64),
            &mut std::io::sink(),
        )
        .unwrap();
        let _ = (&conn).write_all(response("201 Created", "", "kept").as_bytes());
        (head.to_ascii_lowercase(), read)
    });
    let head = |line: &str| {
        format!(
            "method POST\nurl http://127.0.0.1:{port}/in\nredirects 0\nstream\n{line}body {LENGTH}\n"
        )
    };
    let (lines, _) = ask(&service.socket, &head(""));
    assert_eq!(
        lines,
        [PROTOCOL, "error refused: request body over 33554432 bytes"]
    );
    let mut reader = open_stream(&service.socket, &head("bulk\n"), b"");
    let step = vec![b'x'; 1 << 20];
    for _ in 0..LENGTH >> 20 {
        reader.get_mut().write_all(&step).unwrap();
    }
    let lines = read_head(&mut reader);
    assert_eq!(lines.get(1).map(String::as_str), Some("status 201"));
    assert_eq!(read_rest(&mut reader), (b"kept".to_vec(), "end".into()));
    let (head, read) = origin.join().unwrap();
    assert!(
        head.contains(&format!("content-length: {LENGTH}")),
        "{head}"
    );
    assert_eq!(read, LENGTH as u64);
}

/// A client that goes before its body is through ends the exchange, and
/// the origin sees its connection close short rather than a whole body.
#[test]
fn a_client_that_leaves_an_upload_closes_the_origin_connection() {
    let service = Service::start("bulk-left", &[]);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        closed_under(&mut conn).is_some()
    });
    let mut reader = open_stream(
        &service.socket,
        &format!("method POST\nurl http://127.0.0.1:{port}/in\nredirects 0\nstream\nbulk\nbody 1000000\n"),
        b"",
    );
    reader.get_mut().write_all(&[b'x'; 100_000]).unwrap();
    drop(reader);
    assert!(
        origin.join().unwrap(),
        "the origin's connection stayed open"
    );
}

/// An origin that answers at once, takes nothing of the body and holds the
/// connection until `held` ends.
fn answers_early(
    answer: Vec<u8>,
) -> (
    u16,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (hold, held) = std::sync::mpsc::channel();
    let origin = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8];
        while !head.ends_with(b"\r\n\r\n") {
            conn.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        conn.write_all(&answer).unwrap();
        let _ = held.recv_timeout(Duration::from_secs(60));
    });
    (port, hold, origin)
}

/// An origin that answers without taking the body, asked first (`expect`)
/// or not, is heard to the end of an answer larger than the pipes and
/// buffers between, and the place is free afterwards.
#[test]
fn an_early_answer_to_a_bulk_upload_is_relayed_whole() {
    const ANSWER: usize = 1 << 20;
    const LENGTH: u64 = 1 << 30;
    let service = Service::start("bulk-early", &["--workers", "1"]);
    let answer = response("413 Content Too Large", "", &"n".repeat(ANSWER));
    // Past the eight places, should one stay taken.
    for round in 0..10 {
        let expect = if round % 2 == 0 {
            "header expect: 100-continue\n"
        } else {
            ""
        };
        let (port, hold, origin) = answers_early(answer.clone().into_bytes());
        let mut reader = open_stream(
            &service.socket,
            &format!("method POST\nurl http://127.0.0.1:{port}/in\n{expect}redirects 0\nstream\nbulk\nbody {LENGTH}\n"),
            b"",
        );
        let mut sender = reader.get_ref().try_clone().unwrap();
        let sending = std::thread::spawn(move || {
            let step = vec![b'x'; 1 << 20];
            let mut sent = 0u64;
            while sent < LENGTH && sender.write_all(&step).is_ok() {
                sent += step.len() as u64;
            }
            sent
        });
        let lines = read_head(&mut reader);
        assert_eq!(
            lines.get(1).map(String::as_str),
            Some("status 413"),
            "{round}"
        );
        // Not to the close, which the unread body may make a reset.
        let mut read = 0;
        let last = loop {
            match read_frame(&mut reader) {
                Ok(bytes) => read += bytes.len(),
                Err(last) => break last,
            }
        };
        assert_eq!((read, last.as_str()), (ANSWER, "end"), "{round}");
        assert!(sending.join().unwrap() < LENGTH, "{round}");
        drop(hold);
        origin.join().unwrap();
    }
}

/// A client that leaves while its body waits, nobody taking it, gives its
/// place back at once and not at the idle bound.
#[test]
fn a_client_that_leaves_a_stuck_upload_gives_its_place_back() {
    let service = Service::start("bulk-stuck", &["--workers", "1"]);
    let mut held = Vec::new();
    for _ in 0..8 {
        let (port, hold, origin) = answers_early(Vec::new());
        let mut reader = open_stream(
            &service.socket,
            &format!(
                "method POST\nurl http://127.0.0.1:{port}/in\nredirects 0\nstream\nbulk\nbody {}\n",
                1u64 << 30
            ),
            b"",
        );
        // Until every buffer on the way is full.
        let client = reader.get_mut();
        client
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let step = vec![b'x'; 1 << 20];
        while client.write_all(&step).is_ok() {}
        held.push((reader, hold, origin));
    }
    let refused = |lines: &[String]| {
        lines
            .iter()
            .any(|line| line.contains("places for streamed exchanges are taken"))
    };
    let (lines, _) = ask(&service.socket, &stream_get(9, "/"));
    assert!(refused(&lines), "{lines:?}");
    let origins: Vec<_> = held
        .into_iter()
        .map(|(reader, hold, origin)| {
            drop(reader);
            (hold, origin)
        })
        .collect();
    until("a place", || {
        !refused(&ask(&service.socket, &stream_get(9, "/")).0)
    });
    for (hold, origin) in origins {
        drop(hold);
        origin.join().unwrap();
    }
}

#[test]
fn a_bulk_line_takes_one_shape() {
    let service = Service::start("bulk-shape", &[]);
    let odd =
        "error malformed: bulk requires a streamed GET or POST with redirects 0 and no deadline";
    for (rest, line) in [
        ("redirects 0\nbulk\n", odd),
        ("stream\nbulk\n", odd),
        ("redirects 1\nstream\nbulk\n", odd),
        ("redirects 0\nstream\nbulk\npublic\ndeadline 9\n", odd),
        (
            "redirects 0\nstream\nbulk 1\n",
            "error malformed: bulk takes no value",
        ),
    ] {
        let (lines, _) = ask(
            &service.socket,
            &format!("method GET\nurl https://127.0.0.1:1/\n{rest}"),
        );
        assert_eq!(lines, [PROTOCOL, line], "{rest:?}");
    }
}
