//! A td-fetch socket for the native cases: the protocol td-web's client
//! speaks to td-fetchd (`td-fetch 1`, a head of `method`, `url`, `header`,
//! `limit`, `redirects`, `public`, `deadline`, `bulk`, `navigation` and `body N` lines, then the
//! body; a reply of `status`, `header` and `body N` lines and the bytes),
//! served from a thread at `RUNTIME/td-fetch/socket` and answered from a
//! fixed table of URLs, a `404` for any other, each with any headers
//! given for its URL. One fixed socket peer echoes the three messages
//! of the WebSocket case over the service's local stream.
//! No test reaches the network.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const PROTOCOL: &str = "td-fetch 1";

/// One URL's answer: its type and body.
pub type Page = (&'static str, &'static str, Vec<u8>);

/// A header one URL's answer carries besides its type: the URL and the
/// header's `name: value`.
pub type Header = (&'static str, &'static str);

/// Each request: its URL and the `name: value` of each header it sent.
type Asked = Mutex<Vec<(String, String, Vec<String>)>>;

pub struct MockFetch {
    stop: Arc<AtomicBool>,
    asked: Arc<Asked>,
    cancelled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MockFetch {
    /// Serves `pages` at `runtime/td-fetch/socket`; the test hands
    /// `runtime` to td-web as `XDG_RUNTIME_DIR`.
    pub fn start(runtime: &Path, pages: Vec<Page>) -> Self {
        Self::start_with(runtime, pages, Vec::new())
    }

    /// `start`, each answer carrying the `headers` given for its URL.
    pub fn start_with(runtime: &Path, pages: Vec<Page>, headers: Vec<Header>) -> Self {
        let directory = runtime.join("td-fetch");
        std::fs::create_dir(&directory).unwrap();
        let listener = UnixListener::bind(directory.join("socket")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let site = Arc::new((pages, headers));
        let cancelled = Arc::new(AtomicBool::new(false));
        let thread = {
            let cancelled = Arc::clone(&cancelled);
            let (stop, asked) = (Arc::clone(&stop), Arc::clone(&asked));
            thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (site, asked) = (Arc::clone(&site), Arc::clone(&asked));
                            let cancelled = Arc::clone(&cancelled);
                            thread::spawn(move || {
                                serve(stream, &site.0, &site.1, &asked, &cancelled)
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            stop,
            asked,
            cancelled,
            thread: Some(thread),
        }
    }

    /// The URLs asked so far, in the order they came.
    pub fn asked(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        asked.iter().map(|(url, _, _)| url.clone()).collect()
    }

    pub fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn methods(&self) -> Vec<String> {
        self.asked
            .lock()
            .unwrap()
            .iter()
            .map(|(_, method, _)| method.clone())
            .collect()
    }

    /// The `cookie` header each request of `url` sent, in the order they
    /// came, none where it sent none (an empty one is `Some("")`).
    pub fn cookies(&self, url: &str) -> Vec<Option<String>> {
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .filter(|(asked, _, _)| asked == url)
            .map(|(_, _, headers)| {
                headers
                    .iter()
                    .find_map(|header| header.strip_prefix("cookie:"))
                    .map(|value| value.trim_start().to_string())
            })
            .collect()
    }
}

impl Drop for MockFetch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(
    stream: UnixStream,
    pages: &[Page],
    headers: &[Header],
    asked: &Asked,
    cancelled: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut protocol = String::new();
    if reader.read_line(&mut protocol).is_err() {
        return;
    }
    if protocol == "td-websocket 1\n" {
        let _ = echo(&mut reader, &mut writer, asked);
        return;
    }
    if protocol.strip_suffix('\n') != Some(PROTOCOL) {
        return;
    }
    let reply = match request_of(&mut reader) {
        Ok((url, method, sent, live)) => {
            let preflight = method == "OPTIONS";
            asked.lock().unwrap().push((url.clone(), method, sent));
            let (status, kind, body) = match pages.iter().find(|(at, _, _)| *at == url) {
                Some(("https://example.org/poll", kind, body)) => (202, *kind, body.as_slice()),
                Some((_, kind, body)) => (200, *kind, body.as_slice()),
                None => (404, "text/plain", &b"not here"[..]),
            };
            let (status, body) = if preflight {
                (204, &[][..])
            } else {
                (status, body)
            };
            let mut head = format!("{PROTOCOL}\nstatus {status}\nheader content-type: {kind}\n");
            for (_, header) in headers.iter().filter(|(at, _)| *at == url) {
                head.push_str(&format!("header {header}\n"));
            }
            if live {
                head.push_str("stream\n\n");
                if url == "https://example.org/refused.bin" {
                    let _ = writer.write_all(head.as_bytes());
                    let _ = writer
                        .write_all(b"chunk 3\nabcerror refused: response over 67108864 bytes\n");
                    return;
                }
                if url == "https://example.org/cut.bin" {
                    let _ = writer.write_all(head.as_bytes());
                    let _ = writer.write_all(b"chunk 3\nabcend\n");
                    return;
                }
                if url == "https://example.org/large.bin" {
                    let _ = writer.write_all(head.as_bytes());
                    for _ in 0..257 {
                        if writer
                            .write_all(b"chunk 65536\n")
                            .and_then(|_| writer.write_all(&[42; 65536]))
                            .is_err()
                        {
                            return;
                        }
                    }
                    let _ = writer.write_all(b"end\n");
                    return;
                }
                if url == "https://example.org/pause.bin" {
                    head.push_str("chunk 3\nabc");
                }
                if matches!(
                    url.as_str(),
                    "https://example.org/stall" | "https://example.org/pause.bin"
                ) {
                    let _ = writer.write_all(head.as_bytes());
                    let _ = reader
                        .get_ref()
                        .set_read_timeout(Some(Duration::from_secs(15)));
                    if matches!(reader.read(&mut [0]), Ok(0)) {
                        cancelled.store(true, Ordering::Release);
                    }
                    return;
                }
                if url == "https://example.org/live" {
                    let _ = writer.write_all(head.as_bytes());
                    // Withhold even the first frame until the page reacts to headers.
                    let end = std::time::Instant::now() + Duration::from_secs(10);
                    while !asked
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(u, _, _)| u == "https://example.org/ready")
                    {
                        if std::time::Instant::now() >= end {
                            return;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    let _ = writer.write_all(b"chunk 1\nA");
                    if matches!(reader.read(&mut [0]), Ok(0)) {
                        cancelled.store(true, Ordering::Release);
                    }
                    return;
                }
                let mut wire = head.into_bytes();
                let size = if body.len() > 65536 {
                    65536
                } else if url == "https://example.org/fragments" {
                    1024
                } else {
                    2
                };
                for frame in body.chunks(size) {
                    wire.extend_from_slice(format!("chunk {}\n", frame.len()).as_bytes());
                    wire.extend_from_slice(frame);
                }
                wire.extend_from_slice(b"end\n");
                let _ = writer.write_all(&wire);
                return;
            }
            let mut head = head.into_bytes();
            head.extend_from_slice(format!("body {}\n\n", body.len()).as_bytes());
            head.extend_from_slice(body);
            head
        }
        Err(why) => format!("{PROTOCOL}\nerror malformed: {why}\n\n").into_bytes(),
    };
    let _ = writer.write_all(&reply);
    let _ = writer.flush();
    let _ = writer.shutdown(std::net::Shutdown::Write);
}

fn echo(reader: &mut impl Read, writer: &mut impl Write, asked: &Asked) -> std::io::Result<()> {
    const HEAD: &[u8] = b"url wss://example.org/events\n\n";
    let mut head = [0u8; HEAD.len()];
    reader.read_exact(&mut head)?;
    if head != HEAD {
        return Ok(());
    }
    asked
        .lock()
        .unwrap()
        .push(("wss://example.org/events".into(), "WSS".into(), Vec::new()));
    writer.write_all(b"td-fetch 1\nwebsocket\n\n")?;
    let frames: &[&[u8]] = &[
        b"\x01\0\0\0\x02go",
        b"\x02\0\0\0\x02\0\xff",
        b"\x08\0\0\0\x04\x03\xe8ok",
    ];
    for &expected in frames {
        let mut bytes = [0u8; 16];
        let frame = &mut bytes[..expected.len()];
        reader.read_exact(frame)?;
        if frame != expected {
            return Ok(());
        }
        writer.write_all(frame)?;
    }
    Ok(())
}

/// The request's URL and the `name: value` of each header it sent, its
/// head and body read whole. The script submission fixture additionally
/// requires a public, deadline-bound POST without service redirects.
fn request_of(reader: &mut impl BufRead) -> Result<(String, String, Vec<String>, bool), String> {
    let mut line = String::new();
    let mut next = |line: &mut String| -> Result<(), String> {
        line.clear();
        match reader.read_line(line) {
            Ok(0) => Err("closed before the head ended".into()),
            Ok(_) => {
                line.truncate(line.trim_end_matches('\n').len());
                Ok(())
            }
            Err(error) => Err(format!("read: {error}")),
        }
    };
    let mut decoded = false;
    let (mut live, mut bulk) = (false, false);
    let mut wire_deadline = false;
    let mut method = String::new();
    let mut cap = 0;
    let (mut url, mut get, mut body, mut sent) = (None, false, 0usize, Vec::new());
    let (mut post, mut public, mut deadline, mut direct, mut bounded) =
        (false, false, false, false, false);
    loop {
        next(&mut line)?;
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match key {
            "method" => {
                method = value.to_string();
                get = value == "GET";
                post = value == "POST"
            }
            "url" => url = Some(value.to_string()),
            "body" => body = value.parse().map_err(|_| format!("body {value:?}"))?,
            "header" => sent.push(value.to_string()),
            "limit" => {
                cap = value.parse::<u64>().unwrap_or_default();
                bounded = value == "4194300";
            }
            "redirects" => direct = value == "0",
            "public" => public = true,
            "stream" => live = true,
            "navigation" => decoded = true,
            "bulk" => bulk = true,
            "deadline" => {
                wire_deadline = true;
                deadline = matches!(value.parse::<u64>(), Ok(1..=30000));
            }
            other => return Err(format!("head key {other:?}")),
        }
    }
    let mut rest = vec![0u8; body];
    reader
        .read_exact(&mut rest)
        .map_err(|error| format!("body: {error}"))?;
    let url = url.ok_or("no url")?;
    let download = matches!(
        url.as_str(),
        "https://example.org/large.bin"
            | "https://example.org/pause.bin"
            | "https://example.org/cut.bin"
            | "https://example.org/refused.bin"
    );
    // A save has no bound of its own: it is written as it arrives.
    let navigation = !download
        && sent
            .iter()
            .any(|h| h.starts_with("accept: text/html, application/xhtml+xml,"));
    if decoded != navigation {
        return Err("only navigations request content decoding".into());
    }
    if bulk != (download || navigation) {
        return Err("only saves and navigations are bulk".into());
    }
    if bulk && !(live && get && direct && !wire_deadline && cap == u64::MAX && body == 0) {
        return Err("unexpected save request".into());
    }
    if live && !bulk && !(get && public && direct && deadline && cap == 4194304 && body == 0) {
        return Err("unexpected live request".into());
    }
    if !live
        && matches!(
            url.as_str(),
            "https://example.org/live" | "https://example.org/ready"
        )
    {
        return Err("expected stream".into());
    }
    if url == "https://example.org:444/submit" {
        if !(post
            && public
            && direct
            && bounded
            && deadline
            && rest == b"save"
            && sent.iter().any(|h| h == "origin: https://example.org")
            && sent
                .iter()
                .any(|h| h == "content-type: text/plain;charset=UTF-8")
            && !sent
                .iter()
                .any(|h| h.starts_with("cookie:") || h.starts_with("referer:")))
        {
            return Err("unexpected script submission".into());
        }
    } else if url == "https://example.org:444/edit" {
        let has = |s: &str| sent.iter().any(|h| h == s);
        let valid = match method.as_str() {
            "OPTIONS" => {
                rest.is_empty()
                    && cap == 65536
                    && has("access-control-request-method: PATCH")
                    && has("access-control-request-headers: content-type")
                    && !sent.iter().any(|h| h.starts_with("content-type:"))
            }
            "PATCH" => {
                rest == b"edit"
                    && bounded
                    && has("content-type: application/json")
                    && !sent
                        .iter()
                        .any(|h| h.starts_with("access-control-request-"))
            }
            _ => false,
        };
        if !(valid && public && direct && deadline && has("origin: https://example.org"))
            || sent
                .iter()
                .any(|h| h.starts_with("cookie:") || h.starts_with("referer:"))
        {
            return Err("unexpected preflight or edit".into());
        }
    } else if !get {
        return Err("only GET is served".into());
    }
    Ok((url, method, sent, live))
}

#[test]
fn a_save_and_a_navigation_can_send_the_same_accept_header() {
    for (path, flag) in [("large.bin", ""), ("report", "navigation\n")] {
        let wire = format!(
            "method GET\nurl https://example.org/{path}\n\
             header accept: text/html, application/xhtml+xml, text/plain;q=0.9\n\
             limit {}\nredirects 0\nstream\nbulk\n{flag}body 0\n\n",
            u64::MAX,
        );
        let (_, _, _, live) = request_of(&mut wire.as_bytes()).unwrap();
        assert!(live);
    }
}
