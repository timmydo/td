// HTTP/2 over loopback TLS, against a small server written over td-h2's
// frame codec and HPACK: ALPN both ways, multiplexing, flow control, the
// retry rule, sharing, deadlines, redirects, the connection's lifetime and
// the pool's bound. td-fetchd's own HTTP/2 tests use the server too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::indexing_slicing)]
use super::super::{Client, Error, Payload, Redirects, Request, Response, Timing};
use super::*;
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;

use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use td_h2::frame::{self, Frame};
use td_h2::hpack::{Decoder, Encoder, Field, Limits};
use td_h2::ErrorCode;

const CA: &[u8] = include_bytes!("../../../../td-tls-provider/tests/fixtures/account-ca/ca.pem");
const CERT: &[u8] =
    include_bytes!("../../../../td-tls-provider/tests/fixtures/account-ca/server.pem");
const KEY: &[u8] =
    include_bytes!("../../../../td-tls-provider/tests/fixtures/account-ca/server.key");

pub(crate) const H2_FIRST: &[&[u8]] = &[b"h2", b"http/1.1"];
pub(crate) const ONLY_H2: &[&[u8]] = &[b"h2"];
const HTTP1: &[&[u8]] = &[b"http/1.1"];
const NONE: &[&[u8]] = &[];

/// The roots the test server's certificate (for `localhost`) chains to.
pub(crate) fn roots() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(CA).unwrap())
        .unwrap();
    super::super::with_roots(roots).unwrap()
}

fn server_tls(alpn: &[&[u8]]) -> Arc<ServerConfig> {
    let cert = CertificateDer::from_pem_slice(CERT).unwrap();
    let key = PrivateKeyDer::from_pem_slice(KEY).unwrap();
    let mut config = ServerConfig::builder_with_provider(td_tls_provider::shared())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Arc::new(config)
}

pub(crate) type Tls = StreamOwned<ServerConnection, TcpStream>;
/// A stream whose head came: its fields, its body so far, whether it ended.
type Opened = (u32, Vec<(String, String)>, Vec<u8>, bool);

/// What a test server's connection speaks.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Spoken {
    H2(Peer),
    Http1(Tls),
}

/// A TLS server on loopback taking up to `most` connections, each served
/// in a thread of its own by `serve` with its index.
pub(crate) struct Server {
    pub(crate) port: u16,
    accepted: Arc<AtomicUsize>,
    threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    acceptor: Option<JoinHandle<()>>,
}

impl Server {
    pub(crate) fn start(
        alpn: &[&[u8]],
        most: usize,
        serve: impl Fn(usize, Spoken) + Send + Sync + 'static,
    ) -> Server {
        Server::start_settings(alpn, &[], most, serve)
    }

    /// As `start`, the server's SETTINGS frame carrying `settings`.
    pub(crate) fn start_settings(
        alpn: &[&[u8]],
        settings: &'static [(u16, u32)],
        most: usize,
        serve: impl Fn(usize, Spoken) + Send + Sync + 'static,
    ) -> Server {
        let config = server_tls(alpn);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let serve = Arc::new(serve);
        let acceptor = {
            let accepted = Arc::clone(&accepted);
            let threads = Arc::clone(&threads);
            std::thread::spawn(move || {
                let ends = Instant::now() + Duration::from_secs(20);
                while accepted.load(Ordering::SeqCst) < most && Instant::now() < ends {
                    let Ok((socket, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let index = accepted.fetch_add(1, Ordering::SeqCst);
                    let config = Arc::clone(&config);
                    let serve = Arc::clone(&serve);
                    threads.lock().unwrap().push(std::thread::spawn(move || {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .unwrap();
                        let mut tls =
                            StreamOwned::new(ServerConnection::new(config).unwrap(), socket);
                        while tls.conn.is_handshaking() {
                            if tls.conn.complete_io(&mut tls.sock).is_err() {
                                return;
                            }
                        }
                        let h2 = tls.conn.alpn_protocol() == Some(b"h2".as_slice());
                        serve(
                            index,
                            if h2 {
                                Spoken::H2(Peer::start(tls, settings))
                            } else {
                                Spoken::Http1(tls)
                            },
                        );
                    }));
                }
            })
        };
        Server {
            port,
            accepted,
            threads,
            acceptor: Some(acceptor),
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("https://localhost:{}{path}", self.port)
    }

    pub(crate) fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// Wait for every connection's thread, so their assertions count.
    pub(crate) fn join(mut self) {
        // The acceptor ends at its count or its own bound.
        let threads = std::mem::take(&mut *self.threads.lock().unwrap());
        for thread in threads {
            thread.join().unwrap();
        }
        if let Some(acceptor) = self.acceptor.take() {
            drop(acceptor);
        }
    }
}

/// A request as the test server read it.
#[derive(Debug)]
pub(crate) struct Asked {
    pub(crate) stream: u32,
    pub(crate) fields: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Asked {
    pub(crate) fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Something the client sent, beside connection housekeeping.
#[derive(Debug)]
pub(crate) enum Heard {
    Request(Asked),
    /// A request head whose body is to come.
    Opened(u32),
    Reset(u32, ErrorCode),
    GoAway,
    Window,
    Closed,
}

/// The server's side of an HTTP/2 connection.
pub(crate) struct Peer {
    tls: Tls,
    input: Vec<u8>,
    encoder: Encoder<4096>,
    decoder: Decoder<4096>,
    initial: i64,
    window: i64,
    windows: Vec<(u32, i64)>,
    /// Streams whose head came, with their body so far and whether it ended.
    open: Vec<Opened>,
    block: Vec<u8>,
    block_stream: u32,
    block_end: bool,
    /// The client acknowledged this side's SETTINGS.
    acked: bool,
}

impl Peer {
    fn start(mut tls: Tls, settings: &[(u16, u32)]) -> Peer {
        let mut preface = [0u8; 24];
        tls.read_exact(&mut preface).unwrap();
        assert_eq!(&preface, frame::PREFACE);
        let mut peer = Peer {
            tls,
            input: Vec::new(),
            encoder: Encoder::new(true),
            decoder: Decoder::new(4096),
            initial: 65_535,
            window: 65_535,
            windows: Vec::new(),
            open: Vec::new(),
            block: Vec::new(),
            block_stream: 0,
            block_end: false,
            acked: false,
        };
        let mut out = [0u8; 64];
        let n = frame::write_settings(&mut out, settings).unwrap();
        peer.send(&out[..n]);
        peer
    }

    fn send(&mut self, bytes: &[u8]) {
        let _ = self.tls.write_all(bytes);
        let _ = self.tls.flush();
    }

    /// A WINDOW_UPDATE of `increment` for `stream` (0, the connection).
    pub(crate) fn grant(&mut self, stream: u32, increment: u32) {
        let mut out = [0u8; 16];
        let n = frame::write_window_update(&mut out, stream, increment).unwrap();
        self.send(&out[..n]);
    }

    /// The next frame, or `None` at the connection's end.
    fn frame(&mut self) -> Option<(frame::Header, Vec<u8>)> {
        loop {
            if let Some((header, payload, used)) = frame::split(&self.input, 1 << 20).unwrap() {
                let payload = payload.to_vec();
                self.input.drain(..used);
                return Some((header, payload));
            }
            let mut buf = [0u8; 16 * 1024];
            match self.tls.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.input.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn stream_window(&mut self, stream: u32) -> &mut i64 {
        if !self.windows.iter().any(|(s, _)| *s == stream) {
            self.windows.push((stream, self.initial));
        }
        &mut self
            .windows
            .iter_mut()
            .find(|(s, _)| *s == stream)
            .unwrap()
            .1
    }

    /// The next thing the client did that a test sees.
    pub(crate) fn hear(&mut self) -> Heard {
        loop {
            if let Some(heard) = self.step() {
                return heard;
            }
        }
    }

    /// Read on until the client acknowledged this side's SETTINGS, so it
    /// has acted on them; window updates are passed over.
    pub(crate) fn settled(&mut self) {
        while !self.acked {
            match self.step() {
                None | Some(Heard::Window) => {}
                Some(other) => panic!("before the acknowledgement: {other:?}"),
            }
        }
    }

    /// One frame taken: what it shows a test, if anything.
    fn step(&mut self) -> Option<Heard> {
        let Some((header, payload)) = self.frame() else {
            return Some(Heard::Closed);
        };
        match frame::decode(header, &payload).unwrap() {
            Frame::Settings { ack: true, .. } => self.acked = true,
            Frame::Settings { ack: false, params } => {
                for (id, value) in params.iter() {
                    if id == frame::SETTINGS_INITIAL_WINDOW_SIZE {
                        let delta = i64::from(value) - self.initial;
                        self.initial = i64::from(value);
                        for (_, window) in &mut self.windows {
                            *window += delta;
                        }
                    }
                }
                let mut out = [0u8; 16];
                let n = frame::write_settings_ack(&mut out).unwrap();
                self.send(&out[..n]);
            }
            Frame::Ping {
                ack: false,
                payload,
            } => {
                let mut out = [0u8; 32];
                let n = frame::write_ping(&mut out, true, &payload).unwrap();
                self.send(&out[..n]);
            }
            Frame::WindowUpdate { stream, increment } => {
                if stream == 0 {
                    self.window += i64::from(increment);
                } else {
                    *self.stream_window(stream) += i64::from(increment);
                }
                return Some(Heard::Window);
            }
            Frame::Headers {
                stream,
                fragment,
                end_stream,
                end_headers,
                ..
            } => {
                self.block = fragment.to_vec();
                self.block_stream = stream;
                self.block_end = end_stream;
                if end_headers {
                    return Some(self.head_done());
                }
            }
            Frame::Continuation {
                fragment,
                end_headers,
                ..
            } => {
                self.block.extend_from_slice(fragment);
                if end_headers {
                    return Some(self.head_done());
                }
            }
            Frame::Data {
                stream,
                data,
                end_stream,
                flow_len,
            } => {
                // Granted straight back, so bodies flow.
                let mut out = [0u8; 32];
                if flow_len > 0 {
                    let n = frame::write_window_update(&mut out, 0, flow_len).unwrap();
                    let m = frame::write_window_update(&mut out[n..], stream, flow_len).unwrap();
                    self.send(&out[..n + m]);
                }
                let entry = self.open.iter_mut().find(|(s, ..)| *s == stream).unwrap();
                entry.2.extend_from_slice(data);
                entry.3 = end_stream;
                if end_stream {
                    let index = self.open.iter().position(|(s, ..)| *s == stream).unwrap();
                    let (stream, fields, body, _) = self.open.remove(index);
                    return Some(Heard::Request(Asked {
                        stream,
                        fields,
                        body,
                    }));
                }
            }
            Frame::RstStream { stream, code } => return Some(Heard::Reset(stream, code)),
            Frame::GoAway { .. } => return Some(Heard::GoAway),
            _ => {}
        }
        None
    }

    /// A header block is whole: a request whose head ends its stream, or
    /// one whose body is to come.
    fn head_done(&mut self) -> Heard {
        let mut fields = Vec::new();
        let mut scratch = td_alloc::filled_vec(
            &td_alloc::Alloc::UNLIMITED,
            td_url::BROWSER.max_bytes(),
            0u8,
        )
        .unwrap();
        let block = std::mem::take(&mut self.block);
        self.decoder
            .decode(
                &block,
                &mut scratch,
                Limits {
                    max_list_size: 1 << 20,
                    max_fields: 256,
                },
                |name, value| {
                    fields.push((
                        String::from_utf8(name.to_vec()).unwrap(),
                        String::from_utf8_lossy(value).into_owned(),
                    ));
                    Ok(())
                },
            )
            .unwrap();
        let stream = self.block_stream;
        self.stream_window(stream);
        if self.block_end {
            Heard::Request(Asked {
                stream,
                fields,
                body: Vec::new(),
            })
        } else {
            self.open.push((stream, fields, Vec::new(), false));
            Heard::Opened(stream)
        }
    }

    /// The next thing heard but a window update.
    pub(crate) fn besides_windows(&mut self) -> Heard {
        loop {
            match self.hear() {
                Heard::Window => {}
                other => return other,
            }
        }
    }

    /// The next whole request, skipping window updates and bodies' heads.
    pub(crate) fn request(&mut self) -> Option<Asked> {
        loop {
            match self.hear() {
                Heard::Request(asked) => return Some(asked),
                Heard::Window | Heard::Opened(_) => {}
                _ => return None,
            }
        }
    }

    /// A response head.
    pub(crate) fn head(&mut self, stream: u32, status: u16, fields: &[(&str, &[u8])], end: bool) {
        let status = status.to_string();
        let mut all = vec![Field {
            name: b":status",
            value: status.as_bytes(),
            sensitive: false,
        }];
        all.extend(fields.iter().map(|(name, value)| Field {
            name: name.as_bytes(),
            value,
            sensitive: false,
        }));
        let mut block = vec![0u8; Encoder::<4096>::block_bound(&[&all])];
        let n = self.encoder.encode(&[&all], &mut block).unwrap();
        let mut out = vec![0u8; n.min(16384) + 9];
        let mut parts = block[..n].chunks(16384).enumerate().peekable();
        while let Some((i, part)) = parts.next() {
            let m =
                frame::write_headers(&mut out, stream, part, i == 0, end, parts.peek().is_none())
                    .unwrap();
            self.send(&out[..m]);
        }
    }

    /// As much of `data` as the windows let go now, ending the stream with
    /// its last octet when `end`; the octets sent.
    pub(crate) fn data_upto(&mut self, stream: u32, data: &[u8], end: bool) -> usize {
        let mut sent = 0;
        loop {
            let window = (*self.stream_window(stream)).min(self.window).max(0) as usize;
            let take = window.min(16 * 1024).min(data.len() - sent);
            let last = end && sent + take == data.len();
            if take == 0 && !last {
                return sent;
            }
            let mut out = vec![0u8; take + 9];
            let n = frame::write_data(&mut out, stream, &data[sent..sent + take], last).unwrap();
            self.send(&out[..n]);
            sent += take;
            *self.stream_window(stream) -= take as i64;
            self.window -= take as i64;
            if last {
                return sent;
            }
        }
    }

    /// All of `data`, waiting on the client's window updates as need be.
    pub(crate) fn data(&mut self, stream: u32, data: &[u8]) {
        let mut sent = 0;
        loop {
            sent += self.data_upto(stream, &data[sent..], true);
            if sent == data.len() {
                return;
            }
            match self.hear() {
                Heard::Window => {}
                other => panic!("waiting for a window: {other:?}"),
            }
        }
    }

    /// A whole response.
    pub(crate) fn respond(
        &mut self,
        stream: u32,
        status: u16,
        fields: &[(&str, &[u8])],
        body: &[u8],
    ) {
        self.head(stream, status, fields, body.is_empty());
        if !body.is_empty() {
            self.data(stream, body);
        }
    }

    pub(crate) fn reset(&mut self, stream: u32, code: ErrorCode) {
        let mut out = [0u8; 16];
        let n = frame::write_rst_stream(&mut out, stream, code).unwrap();
        self.send(&out[..n]);
    }

    pub(crate) fn goaway(&mut self, last: u32) {
        let mut out = [0u8; 32];
        let n = frame::write_goaway(&mut out, last, ErrorCode::NO_ERROR, &[]).unwrap();
        self.send(&out[..n]);
    }

    /// Answer every request with 200 and its path as the body until the
    /// client goes; whether its last word was a GOAWAY.
    pub(crate) fn echo(&mut self) -> bool {
        loop {
            match self.hear() {
                Heard::Request(asked) => {
                    let path = asked.field(":path").unwrap_or_default().to_string();
                    self.respond(asked.stream, 200, &[], path.as_bytes());
                }
                Heard::GoAway => return true,
                Heard::Closed => return false,
                Heard::Window | Heard::Reset(..) | Heard::Opened(_) => {}
            }
        }
    }
}

/// Answer one HTTP/1.1 request with `body`, the request line handed back.
pub(crate) fn http1(mut tls: Tls, body: &str) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        if tls.read(&mut byte).unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = tls.write_all(reply.as_bytes());
    let _ = tls.flush();
    let head = String::from_utf8_lossy(&head).into_owned();
    head.lines().next().unwrap_or_default().to_string()
}

fn client(pool: &Arc<Pool>, share: &[u8]) -> Client {
    Client::new(roots(), Duration::from_secs(5)).with_h2(Arc::clone(pool), share)
}

fn within(millis: u64) -> Timing {
    Timing {
        deadline: Some(Instant::now() + Duration::from_millis(millis)),
        ..Timing::default()
    }
}

fn get(
    client: &Client,
    url: &str,
    fields: &[(&str, &str)],
    millis: u64,
) -> Result<Response, Error> {
    let url = td_url::Url::parse(url).unwrap();
    client.send(
        Request {
            method: "GET",
            url: &url,
            fields,
            body: None,
        },
        within(millis),
    )
}

fn body(response: Response) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    response.into_body().read_to_end(&mut body)?;
    Ok(body)
}

fn reset(heard: Heard) -> (u32, ErrorCode) {
    match heard {
        Heard::Reset(stream, code) => (stream, code),
        other => panic!("not a reset: {other:?}"),
    }
}

fn value<'a>(response: &'a Response, name: &str) -> Option<&'a [u8]> {
    response.header_values(name).next()
}

/// The server chooses h2 and the exchange goes over it: the head's
/// pseudo-header fields and fields as HTTP/2 carries them, a body held
/// whole sent with its length, and the second request on the first
/// one's connection.
#[test]
fn h2_chosen_by_alpn_carries_the_exchange() {
    let (seen, heard) = mpsc::channel();
    let server = Server::start(H2_FIRST, 1, move |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("the client did not speak h2");
        };
        let asked = peer.request().unwrap();
        peer.respond(
            asked.stream,
            200,
            &[
                ("content-type", b"text/plain"),
                ("x-many", b"1"),
                ("x-many", b"2"),
            ],
            b"hello",
        );
        seen.send(asked).unwrap();
        let asked = peer.request().unwrap();
        peer.respond(asked.stream, 201, &[], b"");
        seen.send(asked).unwrap();
    });
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let response = get(
        &client,
        &server.url("/p?q=1"),
        &[("X-Asked", "yes"), ("Authorization", "Bearer t")],
        5000,
    )
    .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        value(&response, "content-type"),
        Some(b"text/plain".as_slice())
    );
    let many: Vec<&[u8]> = response.header_values("x-many").collect();
    assert_eq!(many, [b"1".as_slice(), b"2".as_slice()]);
    assert!(response.delimited());
    assert_eq!(body(response).unwrap(), b"hello");
    let asked = heard.recv().unwrap();
    assert_eq!(asked.field(":method"), Some("GET"));
    assert_eq!(asked.field(":scheme"), Some("https"));
    assert_eq!(
        asked.field(":authority"),
        Some(format!("localhost:{}", server.port).as_str())
    );
    assert_eq!(asked.field(":path"), Some("/p?q=1"));
    assert_eq!(asked.field("x-asked"), Some("yes"));
    assert_eq!(asked.field("authorization"), Some("Bearer t"));
    assert_eq!(asked.field("user-agent"), Some("td-net/1"));
    assert_eq!(asked.field("accept"), Some("*/*"));
    assert_eq!(asked.field("content-length"), None);

    let url = td_url::Url::parse(&server.url("/post")).unwrap();
    let response = client
        .send(
            Request {
                method: "POST",
                url: &url,
                fields: &[],
                body: Some(Payload::Bytes(b"four")),
            },
            within(5000),
        )
        .unwrap();
    assert_eq!(response.status, 201);
    assert_eq!(body(response).unwrap(), b"");
    let asked = heard.recv().unwrap();
    assert_eq!(asked.field(":method"), Some("POST"));
    assert_eq!(asked.field("content-length"), Some("4"));
    assert_eq!(asked.body, b"four");
    server.join();
}

/// A server that does not choose h2, by naming http/1.1 or nothing, is
/// spoken to in HTTP/1.1 on the connection just made; and a client that
/// does not offer h2 never gets it.
#[test]
fn http1_is_spoken_where_the_server_does_not_choose_h2() {
    for alpn in [HTTP1, NONE] {
        let (seen, heard) = mpsc::channel();
        let server = Server::start(alpn, 1, move |_, spoken| {
            let Spoken::Http1(tls) = spoken else {
                panic!("h2 without the server choosing it");
            };
            seen.send(http1(tls, "one")).unwrap();
        });
        let pool = Arc::new(Pool::default());
        let response = get(&client(&pool, b"a"), &server.url("/x"), &[], 5000).unwrap();
        assert_eq!(body(response).unwrap(), b"one");
        assert_eq!(heard.recv().unwrap(), "GET /x HTTP/1.1");
        server.join();
    }
    let server = Server::start(H2_FIRST, 1, |_, spoken| {
        let Spoken::Http1(tls) = spoken else {
            panic!("h2 to a client that did not offer it");
        };
        http1(tls, "plain");
    });
    let plain = Client::new(roots(), Duration::from_secs(5));
    let response = get(&plain, &server.url("/"), &[], 5000).unwrap();
    assert_eq!(body(response).unwrap(), b"plain");
    server.join();
    // An exchange bounded on each read and write, as td-fetchd's streams
    // are, or with no deadline at all, stays on HTTP/1.1 from a client
    // that offers h2.
    for timing in [
        Timing {
            deadline: None,
            read: Some(Duration::from_secs(5)),
            write: Some(Duration::from_secs(5)),
        },
        Timing::default(),
    ] {
        let server = Server::start(H2_FIRST, 1, |_, spoken| {
            let Spoken::Http1(tls) = spoken else {
                panic!("h2 for an exchange without a whole deadline alone");
            };
            http1(tls, "bounded");
        });
        let pool = Arc::new(Pool::default());
        let url = td_url::Url::parse(&server.url("/")).unwrap();
        let response = client(&pool, b"a")
            .send(
                Request {
                    method: "GET",
                    url: &url,
                    fields: &[],
                    body: None,
                },
                timing,
            )
            .unwrap();
        assert_eq!(body(response).unwrap(), b"bounded", "{timing:?}");
        server.join();
    }
}

/// Requests at once to one origin share its kept connection: both heads
/// reach the server before it answers either, and it answers out of
/// order. (Requests that find none kept each make one.)
#[test]
fn requests_at_once_share_one_connection() {
    let server = Server::start(ONLY_H2, 1, |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        let warm = peer.request().unwrap();
        peer.respond(warm.stream, 200, &[], b"warm");
        let first = peer.request().unwrap();
        let second = peer.request().unwrap();
        for asked in [second, first] {
            let path = asked.field(":path").unwrap().to_string();
            peer.respond(asked.stream, 200, &[], path.as_bytes());
        }
        assert!(peer.echo());
    });
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let warm = get(&client, &server.url("/"), &[], 5000).unwrap();
    assert_eq!(body(warm).unwrap(), b"warm");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = ["/one", "/two"]
        .into_iter()
        .map(|path| {
            let client = client.clone();
            let url = server.url(path);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                body(get(&client, &url, &[], 5000).unwrap()).unwrap()
            })
        })
        .collect();
    let bodies: Vec<Vec<u8>> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(bodies, [b"/one".to_vec(), b"/two".to_vec()]);
    assert_eq!(server.accepted(), 1);
    drop(client);
    drop(pool);
    server.join();
}

/// A request for which the kept connection has no stream to spare (the
/// server allows one at a time, and one is open) makes a connection of
/// its own rather than wait.
#[test]
fn a_request_the_connection_has_no_room_for_makes_its_own() {
    let (go, hold) = mpsc::channel::<()>();
    let hold = Mutex::new(hold);
    let (opened, first_open) = mpsc::channel::<()>();
    let server = Server::start_settings(
        ONLY_H2,
        &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 1)],
        2,
        move |index, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("h2");
            };
            if index == 0 {
                let first = peer.request().unwrap();
                // The client acted on the limit, and its stream is open:
                // the connection has no room.
                peer.settled();
                opened.send(()).unwrap();
                hold.lock().unwrap().recv().unwrap();
                peer.respond(first.stream, 200, &[], b"/first");
            }
            peer.echo();
        },
    );
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let first = {
        let client = client.clone();
        let url = server.url("/first");
        std::thread::spawn(move || body(get(&client, &url, &[], 10_000).unwrap()).unwrap())
    };
    first_open.recv().unwrap();
    let second = get(&client, &server.url("/second"), &[], 5000).unwrap();
    assert_eq!(body(second).unwrap(), b"/second");
    assert_eq!(server.accepted(), 2);
    go.send(()).unwrap();
    assert_eq!(first.join().unwrap(), b"/first");
    drop(client);
    drop(pool);
    server.join();
}

/// A response that ends before its request's body (a refusal of the
/// upload) ends the request's sending too: once the response is dropped,
/// its stream is reset, so it holds no place on the connection.
#[test]
fn a_response_ending_before_its_body_frees_its_stream() {
    let (seen, heard) = mpsc::channel();
    let server = Server::start_settings(
        ONLY_H2,
        &[(frame::SETTINGS_MAX_CONCURRENT_STREAMS, 1)],
        1,
        move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("h2");
            };
            let Heard::Opened(upload) = peer.besides_windows() else {
                panic!("not an upload's head");
            };
            peer.respond(upload, 413, &[], b"");
            let reset = loop {
                match peer.hear() {
                    Heard::Window => {}
                    other => break other,
                }
            };
            seen.send(reset).unwrap();
            peer.echo();
        },
    );
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let url = td_url::Url::parse(&server.url("/upload")).unwrap();
    let large = vec![7u8; 1 << 20];
    let refused = client
        .send(
            Request {
                method: "POST",
                url: &url,
                fields: &[],
                body: Some(Payload::Bytes(&large)),
            },
            within(5000),
        )
        .unwrap();
    assert_eq!(refused.status, 413);
    assert_eq!(body(refused).unwrap(), b"");
    assert_eq!(
        reset(heard.recv_timeout(Duration::from_secs(5)).unwrap()),
        (1, ErrorCode::CANCEL)
    );
    std::thread::sleep(Duration::from_millis(100));
    let next = get(&client, &server.url("/next"), &[], 5000).unwrap();
    assert_eq!(body(next).unwrap(), b"/next");
    assert_eq!(server.accepted(), 1);
    drop(client);
    drop(pool);
    server.join();
}

/// A response its reader does not read holds back only itself: the
/// server can send it one stream window, the other response on the
/// connection completes meanwhile, and the first goes on once read.
#[test]
fn an_unread_response_holds_back_its_own_stream_alone() {
    let big: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let expected = big.clone();
    let (sent, first_sent) = mpsc::channel();
    let (arrived, first_arrived) = mpsc::channel();
    let server = Server::start(ONLY_H2, 1, move |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        let a = peer.request().unwrap();
        arrived.send(()).unwrap();
        let b = peer.request().unwrap();
        let (big_asked, small) = if a.field(":path") == Some("/big") {
            (a, b)
        } else {
            (b, a)
        };
        peer.head(big_asked.stream, 200, &[], false);
        let mut at = peer.data_upto(big_asked.stream, &big, true);
        sent.send(at).unwrap();
        peer.respond(small.stream, 200, &[], b"small");
        while at < big.len() {
            match peer.hear() {
                Heard::Window => at += peer.data_upto(big_asked.stream, &big[at..], true),
                other => panic!("{other:?}"),
            }
        }
        // Closing with unread WINDOW_UPDATEs can reset the last DATA in flight.
        while !matches!(peer.hear(), Heard::Closed | Heard::GoAway) {}
    });
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let reader = {
        let client = client.clone();
        let url = server.url("/big");
        std::thread::spawn(move || get(&client, &url, &[], 10_000).unwrap())
    };
    // Its connection is kept by now.
    first_arrived.recv().unwrap();
    let small = get(&client, &server.url("/small"), &[], 10_000).unwrap();
    assert_eq!(body(small).unwrap(), b"small");
    assert_eq!(first_sent.recv().unwrap(), STREAM_WINDOW as usize);
    let held = reader.join().unwrap();
    assert_eq!(body(held).unwrap(), expected);
    drop(client);
    drop(pool);
    server.join();
}

/// A request the server did not process (a GOAWAY naming an earlier
/// stream, or REFUSED_STREAM before its head) is sent once more, on a
/// new connection, a body held whole with it.
#[test]
fn a_request_the_server_did_not_process_is_sent_again_once() {
    for refusal in ["goaway", "refused"] {
        let (seen, heard) = mpsc::channel();
        let server = Server::start(ONLY_H2, 2, move |index, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("h2");
            };
            let asked = peer.request().unwrap();
            if index == 0 {
                match refusal {
                    "goaway" => peer.goaway(0),
                    _ => peer.reset(asked.stream, ErrorCode::REFUSED_STREAM),
                }
                // Read on until the client goes.
                while !matches!(peer.hear(), Heard::Closed | Heard::GoAway) {}
                return;
            }
            peer.respond(asked.stream, 200, &[], b"again");
            seen.send(asked.body).unwrap();
            peer.echo();
        });
        let pool = Arc::new(Pool::default());
        let url = td_url::Url::parse(&server.url("/p")).unwrap();
        let response = client(&pool, b"a")
            .send(
                Request {
                    method: "POST",
                    url: &url,
                    fields: &[],
                    body: Some(Payload::Bytes(b"payload")),
                },
                within(5000),
            )
            .unwrap();
        assert_eq!(body(response).unwrap(), b"again", "{refusal}");
        assert_eq!(heard.recv().unwrap(), b"payload", "{refusal}");
        assert_eq!(server.accepted(), 2, "{refusal}");
        drop(pool);
        server.join();
    }
}

/// A request is not sent again when the server may have processed it, or
/// when its body went to it from a reader that cannot give it again.
#[test]
fn a_request_the_server_may_have_processed_is_not_sent_again() {
    for case in ["reset", "processed", "reader"] {
        let server = Server::start(ONLY_H2, 2, move |_, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("h2");
            };
            let asked = peer.request().unwrap();
            match case {
                "reset" => peer.reset(asked.stream, ErrorCode::INTERNAL_ERROR),
                "processed" => peer.goaway(asked.stream),
                _ => peer.goaway(0),
            }
            if case == "processed" {
                // Gone without the response it owed.
                return;
            }
            while !matches!(peer.hear(), Heard::Closed | Heard::GoAway) {}
        });
        let pool = Arc::new(Pool::default());
        let client = client(&pool, b"a");
        let url = td_url::Url::parse(&server.url("/p")).unwrap();
        let mut reader: &[u8] = b"from a reader";
        let result = client.send(
            Request {
                method: "POST",
                url: &url,
                fields: &[],
                body: Some(match case {
                    "reader" => Payload::Reader(&mut reader, Some(13)),
                    _ => Payload::Bytes(b"held whole"),
                }),
            },
            within(3000),
        );
        assert!(result.is_err(), "{case}");
        assert_eq!(server.accepted(), 1, "{case}");
        drop(client);
        drop(pool);
        server.join();
    }
}

/// Connections are shared under one share key alone: clients giving
/// another key to the same origin get a connection of their own.
#[test]
fn a_connection_is_shared_under_its_share_key_alone() {
    let server = Server::start(ONLY_H2, 2, |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        peer.echo();
    });
    let pool = Arc::new(Pool::default());
    for (share, path) in [
        (b"public".as_slice(), "/1"),
        (b"public", "/2"),
        (b"account", "/3"),
    ] {
        let response = get(&client(&pool, share), &server.url(path), &[], 5000).unwrap();
        assert_eq!(body(response).unwrap(), path.as_bytes());
    }
    assert_eq!(server.accepted(), 2);
    let again = get(&client(&pool, b"account"), &server.url("/4"), &[], 5000).unwrap();
    assert_eq!(body(again).unwrap(), b"/4");
    assert_eq!(server.accepted(), 2);
    drop(pool);
    server.join();
}

/// A request past its deadline stops waiting, its stream reset and the
/// connection going on for the next; a body past it fails its read.
#[test]
fn a_request_past_its_deadline_is_reset_and_the_connection_goes_on() {
    let (seen, heard) = mpsc::channel();
    let server = Server::start(ONLY_H2, 1, move |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        let warm = peer.request().unwrap();
        peer.respond(warm.stream, 200, &[], b"warm");
        let silent = peer.request().unwrap();
        // Answered once its deadline has long gone.
        let late = peer.besides_windows();
        seen.send(late).unwrap();
        let next = peer.request().unwrap();
        peer.respond(next.stream, 200, &[], b"next");
        let slow = peer.request().unwrap();
        peer.head(slow.stream, 200, &[], false);
        let late = peer.besides_windows();
        seen.send(late).unwrap();
        peer.respond(silent.stream, 200, &[], b"late");
        peer.echo();
    });
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    // A deadline during TLS setup leaves no HTTP/2 stream to reset.
    let warm = get(&client, &server.url("/warm"), &[], 5000).unwrap();
    assert_eq!(body(warm).unwrap(), b"warm");
    let started = Instant::now();
    let silent = get(&client, &server.url("/silent"), &[], 300);
    assert!(
        matches!(silent, Err(Error::Timeout(_))),
        "{:?}",
        silent.map(|r| r.status)
    );
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(reset(heard.recv().unwrap()), (3, ErrorCode::CANCEL));
    let next = get(&client, &server.url("/next"), &[], 5000).unwrap();
    assert_eq!(body(next).unwrap(), b"next");
    let slow = get(&client, &server.url("/slow"), &[], 300).unwrap();
    let started = Instant::now();
    let error = body(slow).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(started.elapsed() < Duration::from_millis(1500));
    assert_eq!(reset(heard.recv().unwrap()), (7, ErrorCode::CANCEL));
    assert_eq!(server.accepted(), 1);
    drop(client);
    drop(pool);
    server.join();
}

/// Redirects followed over HTTP/2 keep the transport's rules: the
/// credentials are dropped at the first hop, the hops share the
/// connection, and several locations, or one to plain http, are refused.
#[test]
fn redirects_over_h2_keep_the_transports_rules() {
    let (seen, heard) = mpsc::channel();
    let server = Server::start(ONLY_H2, 1, move |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        while let Some(asked) = peer.request() {
            let path = asked.field(":path").unwrap_or_default().to_string();
            match path.as_str() {
                "/from" => peer.respond(asked.stream, 302, &[("location", b"/to")], b""),
                "/twice" => peer.respond(
                    asked.stream,
                    302,
                    &[("location", b"/to"), ("location", b"/other")],
                    b"",
                ),
                "/down" => peer.respond(
                    asked.stream,
                    301,
                    &[("location", b"http://localhost/")],
                    b"",
                ),
                _ => peer.respond(asked.stream, 200, &[], b"arrived"),
            }
            seen.send(asked).unwrap();
        }
    });
    let pool = Arc::new(Pool::default());
    let client = client(&pool, b"a");
    let follow = |path: &str| {
        let url = td_url::Url::parse(&server.url(path)).unwrap();
        client.send_following(
            Request {
                method: "GET",
                url: &url,
                fields: &[
                    ("authorization", "Bearer t"),
                    ("cookie", "c=1"),
                    ("x-kept", "k"),
                ],
                body: None,
            },
            within(5000),
            Redirects {
                follow: 5,
                past_is_error: true,
            },
        )
    };
    assert_eq!(body(follow("/from").unwrap()).unwrap(), b"arrived");
    let first = heard.recv().unwrap();
    assert_eq!(first.field("authorization"), Some("Bearer t"));
    let second = heard.recv().unwrap();
    assert_eq!(second.field(":path"), Some("/to"));
    assert_eq!(second.field("authorization"), None);
    assert_eq!(second.field("cookie"), None);
    assert_eq!(second.field("x-kept"), Some("k"));
    assert!(matches!(follow("/twice"), Err(Error::Redirect(_))));
    assert!(matches!(follow("/down"), Err(Error::Redirect(_))));
    assert_eq!(server.accepted(), 1);
    drop(client);
    drop(pool);
    server.join();
}

/// No new stream starts on a connection `LIFETIME` old: the pool hands it
/// out until then and not after.
#[test]
fn a_connection_takes_no_new_stream_once_old() {
    let server = Server::start(ONLY_H2, 1, |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        peer.echo();
    });
    // A write under way stalls nothing within the instants asked about.
    let pool = Arc::new(Pool::bounded(POOLED, IDLE, 2 * LIFETIME));
    let url = server.url("/");
    let response = get(&client(&pool, b"a"), &url, &[], 5000).unwrap();
    assert_eq!(body(response).unwrap(), b"/");
    let key = Key {
        browser: false,
        reach: Reach {
            origin: td_url::Url::parse(&url).unwrap().origin().to_string(),
            proxy: None,
            unix: None,
        },
        share: Arc::from(b"a".as_slice()),
    };
    let born = pool.take(&key, Instant::now()).unwrap().born;
    let last = born + LIFETIME - Duration::from_nanos(1);
    assert!(pool.take(&key, last).is_some());
    assert!(pool.take(&key, born + LIFETIME).is_none());
    // Too old, it left the pool, and closes as it carries nothing.
    assert!(pool.take(&key, Instant::now()).is_none());
    server.join();
}

/// A pool keeps at most its bound: a connection made past it carries its
/// own exchange and closes once that is done, while the kept one stays for
/// the next; a kept one closes when its pool goes, or once idle.
#[test]
fn the_pool_is_bounded_and_an_idle_connection_closes() {
    let (seen, heard) = mpsc::channel();
    let server = Server::start(ONLY_H2, 4, move |index, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        let started = Instant::now();
        let goaway = peer.echo();
        seen.send((index, goaway, started.elapsed())).unwrap();
    });
    let pool = Arc::new(Pool::bounded(1, Duration::from_secs(60), STALL));
    let kept = get(&client(&pool, b"a"), &server.url("/a"), &[], 5000).unwrap();
    assert_eq!(body(kept).unwrap(), b"/a");
    let unkept = get(&client(&pool, b"b"), &server.url("/b"), &[], 5000).unwrap();
    assert_eq!(body(unkept).unwrap(), b"/b");
    // The unkept one said GOAWAY once its exchange was done, the kept one
    // carries the next.
    let (index, goaway, _) = heard.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((index, goaway), (1, true));
    let again = get(&client(&pool, b"a"), &server.url("/c"), &[], 5000).unwrap();
    assert_eq!(body(again).unwrap(), b"/c");
    assert_eq!(server.accepted(), 2);
    assert!(heard.try_recv().is_err());
    drop(pool);
    let (index, goaway, _) = heard.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((index, goaway), (0, true));
    // Idle for its bound, a kept connection closes, and the next request
    // makes another.
    let idle = Duration::from_millis(300);
    let pool = Arc::new(Pool::bounded(1, idle, STALL));
    let kept = get(&client(&pool, b"a"), &server.url("/d"), &[], 5000).unwrap();
    assert_eq!(body(kept).unwrap(), b"/d");
    let (index, goaway, open) = heard.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((index, goaway), (2, true));
    assert!(open >= idle, "{open:?}");
    let next = get(&client(&pool, b"a"), &server.url("/e"), &[], 5000).unwrap();
    assert_eq!(body(next).unwrap(), b"/e");
    assert_eq!(server.accepted(), 4);
    drop(pool);
    server.join();
}

/// A request the server refuses again on the second connection fails:
/// it is not sent a third time.
#[test]
fn a_request_refused_again_is_not_sent_a_third_time() {
    let server = Server::start(ONLY_H2, 3, |_, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        let asked = peer.request().unwrap();
        peer.reset(asked.stream, ErrorCode::REFUSED_STREAM);
        while !matches!(peer.hear(), Heard::Closed | Heard::GoAway) {}
    });
    let pool = Arc::new(Pool::default());
    let url = td_url::Url::parse(&server.url("/p")).unwrap();
    let result = client(&pool, b"a").send(
        Request {
            method: "POST",
            url: &url,
            fields: &[],
            body: Some(Payload::Bytes(b"payload")),
        },
        within(3000),
    );
    assert!(
        matches!(&result, Err(Error::Protocol(why)) if why.contains("did not process")),
        "{:?}",
        result.map(|r| r.status)
    );
    assert_eq!(server.accepted(), 2);
    drop(pool);
    server.join();
}

/// The pool's one connection for the test server's origin.
fn only_link(pool: &Pool) -> Arc<Link> {
    let entries = pool.entries.lock().unwrap();
    assert_eq!(entries.len(), 1);
    Arc::clone(&entries[0].1)
}

/// Wait, at most 10 s, until `done`.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "waiting until {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A connection whose server went silent, without closing it, takes no
/// new request once one has waited on it `STALL` with nothing heard: the
/// next request makes a connection of its own while the first still
/// waits, and the first ends when the silent connection does.
#[test]
fn a_silent_connection_takes_no_new_request() {
    let (release, silence) = mpsc::channel::<()>();
    let silence = Mutex::new(silence);
    let server = Server::start(ONLY_H2, 2, move |index, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        if index == 0 {
            let warm = peer.request().unwrap();
            peer.respond(warm.stream, 200, &[], b"warm");
            // Silent from here, reading nothing, until the test is done.
            let _ = silence.lock().unwrap().recv();
            return;
        }
        peer.echo();
    });
    let stall = Duration::from_millis(300);
    let pool = Arc::new(Pool::bounded(POOLED, IDLE, stall));
    let client = client(&pool, b"a");
    let warm = get(&client, &server.url("/warm"), &[], 5000).unwrap();
    assert_eq!(body(warm).unwrap(), b"warm");
    let link = only_link(&pool);
    let waiting = {
        let client = client.clone();
        let url = server.url("/unanswered");
        std::thread::spawn(move || get(&client, &url, &[], 10_000).map(|r| r.status))
    };
    wait_until("the silent connection stalls", || {
        !link.lock().unwrap().taking
    });
    let next = get(&client, &server.url("/next"), &[], 5000).unwrap();
    assert_eq!(body(next).unwrap(), b"/next");
    assert_eq!(server.accepted(), 2);
    release.send(()).unwrap();
    assert!(waiting.join().unwrap().is_err());
    drop(client);
    drop(pool);
    server.join();
}

/// Requests whose deadlines are shorter than the stall bound, gone
/// unanswered on a silent connection, still stall it: their waits stay on
/// the board once they are forgotten, so the next request makes a
/// connection of its own.
#[test]
fn requests_gone_unanswered_stall_a_silent_connection() {
    let (release, silence) = mpsc::channel::<()>();
    let silence = Mutex::new(silence);
    let server = Server::start(ONLY_H2, 2, move |index, spoken| {
        let Spoken::H2(mut peer) = spoken else {
            panic!("h2");
        };
        if index == 0 {
            let warm = peer.request().unwrap();
            peer.respond(warm.stream, 200, &[], b"warm");
            let _ = silence.lock().unwrap().recv();
            return;
        }
        peer.echo();
    });
    let stall = Duration::from_millis(300);
    let pool = Arc::new(Pool::bounded(POOLED, IDLE, stall));
    let client = client(&pool, b"a");
    let warm = get(&client, &server.url("/warm"), &[], 5000).unwrap();
    assert_eq!(body(warm).unwrap(), b"warm");
    let link = only_link(&pool);
    for path in ["/one", "/two"] {
        let short = get(&client, &server.url(path), &[], 100);
        assert!(matches!(short, Err(Error::Timeout(_))), "{path}");
    }
    wait_until("the forgotten waits stall the connection", || {
        let board = link.lock().unwrap();
        board.exchanges.is_empty() && board.stalled(Instant::now(), stall)
    });
    let next = get(&client, &server.url("/next"), &[], 5000).unwrap();
    assert_eq!(body(next).unwrap(), b"/next");
    assert_eq!(server.accepted(), 2);
    release.send(()).unwrap();
    drop(client);
    drop(pool);
    server.join();
}

/// Heads are opened in one pass while the output is below `HEADS_ROOM`;
/// the rest are left, said to be left, for the next pass.
#[test]
fn heads_past_the_room_of_one_pass_wait_for_the_next() {
    let (mut block, mut field) = buffers(false).unwrap();
    let mut client = H2::with_buffers(config(false), &mut block, &mut field).unwrap();
    let url = td_url::Url::parse("https://localhost/").unwrap();
    let big = vec![b'v'; 100 * 1024];
    let fields: &[(&[u8], &[u8])] = &[(b"x-big", &big)];
    let head = Head::new("GET", "localhost", &url, fields, None, false);
    let now = Instant::now();
    let mut board = Board {
        over: None,
        taking: true,
        room: true,
        pooled: false,
        served: 0,
        next: 0,
        heard: now,
        writing: None,
        unanswered: None,
        exchanges: (0..4)
            .map(|ticket| Exchange {
                ticket,
                head: Some(head.clone()),
                stream: None,
                deadline: None,
                outbound: Vec::new(),
                body_done: true,
                sent_end: false,
                fields: Vec::new(),
                status: None,
                inbound: Vec::new(),
                released: 0,
                waiting: None,
                end: None,
                gone: false,
            })
            .collect(),
    };
    let opened = |board: &Board| {
        board
            .exchanges
            .iter()
            .filter(|x| x.stream.is_some())
            .count()
    };
    let mut out = Vec::new();
    assert!(open_streams(&mut client, &mut board, &mut out, now));
    assert_eq!(opened(&board), 3);
    assert!(out.len() >= HEADS_ROOM);
    out.clear();
    assert!(!open_streams(&mut client, &mut board, &mut out, now));
    assert_eq!(opened(&board), 4);
}

/// A connection whose server stopped reading, so the driver's write is
/// held, takes no new request once the write has been under way `STALL`
/// with nothing heard, even when no request on it waits on the server
/// alone (its response came and is not yet read): the next request makes
/// a connection of its own rather than queue behind the write.
#[test]
fn a_connection_the_server_stopped_reading_takes_no_new_request() {
    let (release, deaf) = mpsc::channel::<()>();
    let deaf = Mutex::new(deaf);
    let server = Server::start_settings(
        ONLY_H2,
        &[(frame::SETTINGS_INITIAL_WINDOW_SIZE, 0x7fff_ffff)],
        2,
        move |index, spoken| {
            let Spoken::H2(mut peer) = spoken else {
                panic!("h2");
            };
            if index == 0 {
                peer.grant(0, 0x7fff_ffff - 65_535);
                let Heard::Opened(upload) = peer.besides_windows() else {
                    panic!("not an upload's head");
                };
                // A response begun, then nothing more read.
                peer.head(upload, 200, &[], false);
                peer.data_upto(upload, b"begun", false);
                let _ = deaf.lock().unwrap().recv();
                return;
            }
            peer.echo();
        },
    );
    let stall = Duration::from_millis(300);
    let pool = Arc::new(Pool::bounded(POOLED, IDLE, stall));
    let client = client(&pool, b"a");
    let upload = {
        let client = client.clone();
        let url = td_url::Url::parse(&server.url("/upload")).unwrap();
        std::thread::spawn(move || {
            let large = vec![7u8; 64 << 20];
            client
                .send(
                    Request {
                        method: "POST",
                        url: &url,
                        fields: &[],
                        body: Some(Payload::Bytes(&large)),
                    },
                    within(10_000),
                )
                .map_err(|error| error.to_string())
                .and_then(|response| body(response).map_err(|error| error.to_string()))
        })
    };
    wait_until("a write is held", || {
        let entries = pool.entries.lock().unwrap();
        entries.first().is_some_and(|(_, link)| {
            link.lock()
                .unwrap()
                .writing
                .is_some_and(|since| since.elapsed() >= stall)
        })
    });
    let next = get(&client, &server.url("/next"), &[], 3000).unwrap();
    assert_eq!(body(next).unwrap(), b"/next");
    assert_eq!(server.accepted(), 2);
    // Its write fails as the server goes: the response begun fails too.
    release.send(()).unwrap();
    assert!(upload.join().unwrap().is_err());
    drop(client);
    drop(pool);
    server.join();
}
