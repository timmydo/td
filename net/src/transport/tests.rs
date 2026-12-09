#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
use super::*;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::JoinHandle;

/// A loopback origin answering one connection: it records the request
/// head, writes `reply`, then holds the connection `hold` before closing.
struct Origin {
    port: u16,
    head: mpsc::Receiver<String>,
    worker: Option<JoinHandle<()>>,
}

impl Origin {
    fn start(reply: Vec<u8>, hold: Duration) -> Origin {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send, head) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let _ = send.send(String::from_utf8_lossy(&read_head(&mut stream)).into_owned());
            let _ = stream.write_all(&reply);
            std::thread::sleep(hold);
        });
        Origin {
            port,
            head,
            worker: Some(worker),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn head(&self) -> String {
        self.head.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        // Unblock an accept that never came.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_head(stream: &mut impl Read) -> Vec<u8> {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while head.len() < 8192 && !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    head
}

fn plain() -> Client {
    Client::new(public_tls().unwrap(), Duration::from_secs(5))
}

fn soon() -> Option<Instant> {
    Some(Instant::now() + Duration::from_secs(10))
}

fn body_of(response: Response) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    response.into_body().read_to_end(&mut body)?;
    Ok(body)
}

/// The head is td-h1's, for the path td-url normalised, closing the
/// connection; a length-framed body is read whole.
#[test]
fn a_get_sends_the_normalised_path_and_reads_its_body() {
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec(),
        Duration::ZERO,
    );
    let response = plain()
        .get(&origin.url("/a/../b?q=1#frag"), soon())
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(body_of(response).unwrap(), b"hello");
    assert_eq!(
        origin.head(),
        format!(
            "GET /b?q=1 HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nuser-agent: td-net/1\r\naccept: */*\r\nconnection: close\r\n\r\n",
            origin.port
        )
    );
}

/// Chunked and until-close bodies decode; an interim head is skipped; a
/// body short of its framing is an error, not its end.
#[test]
fn bodies_are_read_as_framed_and_a_short_one_fails() {
    for (reply, body) in [
        (
            &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n"[..],
            &b"abcde"[..],
        ),
        (b"HTTP/1.1 200 OK\r\n\r\nto the end", b"to the end"),
        (b"HTTP/1.1 204 No Content\r\nContent-Length: 4\r\n\r\n", b""),
        (b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\n\r\n", b""),
    ] {
        let origin = Origin::start(reply.to_vec(), Duration::ZERO);
        let response = plain().get(&origin.url("/"), soon()).unwrap();
        assert_eq!(body_of(response).unwrap(), body);
    }
    for reply in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhalf"[..],
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n",
    ] {
        let origin = Origin::start(reply.to_vec(), Duration::ZERO);
        let response = plain().get(&origin.url("/"), soon()).unwrap();
        let error = body_of(response).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{reply:?}");
    }
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(),
        Duration::ZERO,
    );
    let response = plain().get(&origin.url("/"), soon()).unwrap();
    assert_eq!(
        body_of(response).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

/// A redirect is the answer, its body read like any other; nothing else
/// is asked.
#[test]
fn a_redirect_is_handed_back() {
    let origin = Origin::start(
        b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 2\r\n\r\nno".to_vec(),
        Duration::ZERO,
    );
    let response = plain().get(&origin.url("/"), soon()).unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(body_of(response).unwrap(), b"no");
}

/// A head td-h1 refuses, or one past the bound, is a protocol error; so
/// is a connection that ends before its head does, and an endless run of
/// informational heads.
#[test]
fn a_head_that_is_not_http_is_refused() {
    // Informational heads without end hold no exchange: past MAX_INTERIM
    // they are refused.
    let endless = "HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM + 1);
    let long = format!("HTTP/1.1 200 OK\r\nx: {}\r\n\r\n", "v".repeat(MAX_HEAD));
    for reply in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"[..],
        b"SSH-2.0-OpenSSH\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nx: y",
        long.as_bytes(),
    ] {
        let origin = Origin::start(reply.to_vec(), Duration::ZERO);
        match plain().get(&origin.url("/"), soon()) {
            Err(Error::Protocol(_)) => {}
            Err(other) => panic!("{reply:?}: {other}"),
            Ok(_) => panic!("{reply:?} was taken"),
        }
    }
    // Held open after the run, so only the bound can end it.
    let origin = Origin::start(endless.into_bytes(), Duration::from_secs(3));
    match plain().get(&origin.url("/"), soon()) {
        Err(Error::Protocol(why)) => assert!(why.contains("informational"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("an endless run of interim heads was taken"),
    }
}

/// The deadline is the whole exchange's: a silent origin fails the head
/// at it, one that stops mid-body fails the read at it, and a deadline
/// already passed asks nothing.
#[test]
fn the_deadline_covers_the_head_and_the_body() {
    let started = Instant::now();
    let origin = Origin::start(Vec::new(), Duration::from_secs(3));
    let deadline = Some(Instant::now() + Duration::from_millis(300));
    match plain().get(&origin.url("/"), deadline) {
        Err(Error::Timeout(_)) => {}
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("answered"),
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\npart".to_vec(),
        Duration::from_secs(3),
    );
    let started = Instant::now();
    let deadline = Some(Instant::now() + Duration::from_millis(500));
    let response = plain().get(&origin.url("/"), deadline).unwrap();
    let error = body_of(response).unwrap_err();
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    let passed = Some(Instant::now() - Duration::from_millis(1));
    assert!(matches!(
        plain().get(&origin.url("/"), passed),
        Err(Error::Timeout(_))
    ));
    // A peer that takes the connection and never starts the TLS handshake:
    // with no deadline, the connect budget, shared with the handshake, ends
    // it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let holder = std::thread::spawn(move || {
        let held = listener.accept();
        std::thread::sleep(Duration::from_secs(3));
        drop(held);
    });
    let started = Instant::now();
    let result = Client::new(public_tls().unwrap(), Duration::from_millis(300))
        .get(&format!("https://127.0.0.1:{port}/"), None);
    assert!(
        matches!(result, Err(Error::Timeout(_))),
        "{:?}",
        result.err()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    holder.join().unwrap();
}

/// A URL td-url refuses is refused before anything is sent, and a closed
/// port is a connect failure.
#[test]
fn a_bad_url_or_a_closed_port_fails_plainly() {
    for url in [
        "http://user:pw@127.0.0.1/",
        "ftp://127.0.0.1/",
        "http://127.0.0.1\\@evil/",
    ] {
        assert!(
            matches!(plain().get(url, soon()), Err(Error::Url(_))),
            "{url}"
        );
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert!(matches!(
        plain().get(&format!("http://127.0.0.1:{port}/"), soon()),
        Err(Error::Connect(_))
    ));
}

/// TLS is verified against the client's roots: the account fixture's CA
/// reaches its localhost server, and the public roots refuse it.
#[test]
fn tls_is_verified_against_the_clients_roots() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let cert = CertificateDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
    ))
    .unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
    ))
    .unwrap();
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(td_tls_provider::shared())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for _ in 0..3 {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let connection = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            if read_head(&mut stream).is_empty() {
                continue;
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret");
            stream.conn.send_close_notify();
            let _ = stream.flush();
        }
    });
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(
            CertificateDer::from_pem_slice(include_bytes!(
                "../../../td-tls-provider/tests/fixtures/account-ca/ca.pem"
            ))
            .unwrap(),
        )
        .unwrap();
    let private = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5));
    let url = format!("https://localhost:{port}/");
    let response = private.get(&url, soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"secret");
    match plain().get(&url, soon()) {
        Err(Error::Tls(why)) => assert!(why.contains("certificate"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("an unknown issuer was trusted"),
    }
    // The same trusted server under an address its certificate does not
    // name: the name is verified, not only the chain.
    match private.get(&format!("https://127.0.0.1:{port}/"), soon()) {
        Err(Error::Tls(why)) => assert!(why.contains("certificate"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a certificate for localhost was taken for 127.0.0.1"),
    }
    server.join().unwrap();
}

/// A TLS peer that drips one record a byte at a time cannot hold a read
/// past the deadline: every raw read inside the record is armed again.
#[test]
fn a_dripping_tls_peer_is_held_to_the_deadline() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let cert = CertificateDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
    ))
    .unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
    ))
    .unwrap();
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(td_tls_provider::shared())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(config).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, socket);
        if read_head(&mut stream).is_empty() {
            return;
        }
        let mut answer = b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\n".to_vec();
        answer.extend_from_slice(&[b'x'; 64]);
        stream.conn.writer().write_all(&answer).unwrap();
        let mut records = Vec::new();
        while stream.conn.wants_write() {
            stream.conn.write_tls(&mut records).unwrap();
        }
        // A byte every 100 ms: the record takes seconds to arrive whole.
        for byte in records {
            if stream.sock.write_all(&[byte]).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(
            CertificateDer::from_pem_slice(include_bytes!(
                "../../../td-tls-provider/tests/fixtures/account-ca/ca.pem"
            ))
            .unwrap(),
        )
        .unwrap();
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5));
    let started = Instant::now();
    let deadline = Some(Instant::now() + Duration::from_millis(1500));
    let result = client
        .get(&format!("https://localhost:{port}/"), deadline)
        .and_then(|response| body_of(response).map_err(Error::Io));
    assert!(
        matches!(&result, Err(Error::Timeout(_) | Error::Io(_))),
        "{:?}",
        result.as_ref().err()
    );
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    drop(server.join());
}

/// A loopback origin that reads one request's head and `length` octets
/// of its body, hands both back, then answers 200.
fn receiver(length: usize) -> (u16, JoinHandle<(String, Vec<u8>)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = String::from_utf8(read_head(&mut stream)).unwrap();
        let mut body = vec![0u8; length];
        let _ = stream.read_exact(&mut body);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        (head, body)
    });
    (port, worker)
}

fn url(port: u16, path: &str) -> td_url::Url {
    td_url::Url::parse(&format!("http://127.0.0.1:{port}{path}")).unwrap()
}

/// A body of known length goes from the caller's reader whole, past one
/// send buffer, after a head carrying its length and the caller's fields
/// in order, the defaults only where the caller named none.
#[test]
fn a_body_is_sent_from_a_reader_in_bounded_pieces() {
    let length = SEND_SIZE * 3 + 7;
    let data: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
    let (port, worker) = receiver(length);
    let target = url(port, "/bucket/key");
    let mut reader = &data[..];
    let response = plain()
        .send(
            Request {
                method: "PUT",
                url: &target,
                fields: &[("x-amz-meta-sha256", "abc"), ("user-agent", "s3-test")],
                body: Some((&mut reader, length as u64)),
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        )
        .unwrap();
    assert_eq!(response.status, 200);
    let (head, body) = worker.join().unwrap();
    assert_eq!(
        head,
        format!(
            "PUT /bucket/key HTTP/1.1\r\nhost: 127.0.0.1:{port}\r\nx-amz-meta-sha256: abc\r\nuser-agent: s3-test\r\naccept: */*\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
        )
    );
    assert!(body == data, "the body arrived changed");
}

/// A reader that ends before the length the head promised fails the
/// exchange rather than sending a body short of it; a field td-h1 owns is
/// refused before anything is sent.
#[test]
fn a_short_reader_or_an_owned_field_fails_the_request() {
    let (port, worker) = receiver(0);
    let target = url(port, "/");
    let mut reader = &b"four"[..];
    let result = plain().send(
        Request {
            method: "PUT",
            url: &target,
            fields: &[],
            body: Some((&mut reader, 10)),
        },
        Timing {
            deadline: soon(),
            ..Timing::default()
        },
    );
    assert!(matches!(result, Err(Error::Request(_))));
    drop(worker.join());
    let (port, worker) = receiver(0);
    let target = url(port, "/");
    let result = plain().send(
        Request {
            method: "GET",
            url: &target,
            fields: &[("content-length", "5")],
            body: None,
        },
        Timing::default(),
    );
    assert!(matches!(result, Err(Error::Request(_))));
    drop(worker.join());
}

/// A HEAD's answer has no body whatever its length says, and its fields
/// are read in order, repeated ones each kept, as text only when visible.
#[test]
fn a_head_answer_keeps_its_fields_and_has_no_body() {
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\nETag: \"a\"\r\nX-Two: 1\r\nx-two: 2\r\nX-Bin: caf\xc3\xa9\r\n\r\n"
            .to_vec(),
        Duration::ZERO,
    );
    let target = td_url::Url::parse(&origin.url("/k")).unwrap();
    let response = plain()
        .send(
            Request {
                method: "HEAD",
                url: &target,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        )
        .unwrap();
    assert!(origin.head().starts_with("HEAD /k HTTP/1.1\r\n"));
    assert_eq!(
        response.header_values("content-length").collect::<Vec<_>>(),
        [b"12"]
    );
    assert_eq!(
        response.header_values("X-TWO").collect::<Vec<_>>(),
        [&b"1"[..], b"2"]
    );
    let etag = response.header_values("etag").next().unwrap();
    assert_eq!(header_text(etag), Some("\"a\""));
    let binary = response.header_values("x-bin").next().unwrap();
    assert_eq!(header_text(binary), None);
    assert_eq!(body_of(response).unwrap(), b"");
}

/// A read bound fails a stalled body long before the deadline, and a
/// write bound a body the origin never reads.
#[test]
fn reads_and_writes_are_each_bounded_within_the_deadline() {
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\npart".to_vec(),
        Duration::from_secs(3),
    );
    let target = td_url::Url::parse(&origin.url("/")).unwrap();
    let started = Instant::now();
    let response = plain()
        .send(
            Request {
                method: "GET",
                url: &target,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: Some(Instant::now() + Duration::from_secs(30)),
                read: Some(Duration::from_millis(300)),
                write: None,
            },
        )
        .unwrap();
    let error = body_of(response).unwrap_err();
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    // An origin that takes the connection and never reads it.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let holder = std::thread::spawn(move || {
        let held = listener.accept();
        std::thread::sleep(Duration::from_secs(4));
        drop(held);
    });
    let target = url(port, "/");
    let mut endless = io::repeat(7).take(1 << 30);
    let started = Instant::now();
    let result = plain().send(
        Request {
            method: "PUT",
            url: &target,
            fields: &[],
            body: Some((&mut endless, 1 << 30)),
        },
        Timing {
            deadline: Some(Instant::now() + Duration::from_secs(30)),
            read: None,
            write: Some(Duration::from_millis(300)),
        },
    );
    assert!(
        matches!(result, Err(Error::Timeout(_))),
        "{:?}",
        result.err()
    );
    assert!(started.elapsed() < Duration::from_secs(3));
    holder.join().unwrap();
}

/// A loopback origin answering up to `count` connections through `route`
/// (given the request head), handing back each head it saw.
fn routes(
    count: usize,
    route: impl Fn(&str) -> String + Send + 'static,
) -> (u16, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let worker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let until = Instant::now() + Duration::from_secs(3);
        while seen.len() < count && Instant::now() < until {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let head = String::from_utf8(read_head(&mut stream)).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |n| n.parse().unwrap());
            let mut body = vec![0u8; length];
            let _ = stream.read_exact(&mut body);
            let _ = stream.write_all(route(&head).as_bytes());
            seen.push(head);
        }
        seen
    });
    (port, worker)
}

fn answer(status: u16, location: Option<&str>, body: &str) -> String {
    let location = location.map_or(String::new(), |to| format!("Location: {to}\r\n"));
    format!(
        "HTTP/1.1 {status} X\r\n{location}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn follow(n: u32, past_is_error: bool) -> Redirects {
    Redirects {
        follow: n,
        past_is_error,
    }
}

/// Redirects are followed as ureq followed them: a relative location joined
/// against the URL that answered, `authorization` and `cookie` left behind
/// and every other field kept, a 303 turning POST into a GET without its
/// body, a 302 keeping HEAD, and 304 an answer, not a redirect.
#[test]
fn redirects_are_followed_as_ureq_followed_them() {
    let (port, worker) = routes(4, |head| {
        let line = head.lines().next().unwrap_or_default().to_string();
        if line.starts_with("POST /a/form ") {
            answer(303, Some("../b/seen?x=1"), "")
        } else if line.starts_with("GET /b/seen?x=1 ") {
            answer(200, None, "seen")
        } else if line.starts_with("HEAD /h ") {
            answer(302, Some("/h2"), "")
        } else if line.starts_with("HEAD /h2 ") {
            answer(200, None, "")
        } else {
            answer(500, None, "unexpected")
        }
    });
    let target = url(port, "/a/form");
    let mut reader = &b"sent once"[..];
    let response = plain()
        .send_following(
            Request {
                method: "POST",
                url: &target,
                fields: &[
                    ("authorization", "Bearer secret"),
                    ("Cookie", "id=1"),
                    ("x-kept", "yes"),
                ],
                body: Some((&mut reader, 9)),
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            follow(4, true),
        )
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"seen");
    let target = url(port, "/h");
    let response = plain()
        .send_following(
            Request {
                method: "HEAD",
                url: &target,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            follow(4, true),
        )
        .unwrap();
    assert_eq!(response.status, 200);
    let seen = worker.join().unwrap();
    assert_eq!(seen.len(), 4);
    let first = &seen[0];
    assert!(
        first.contains("authorization: Bearer secret\r\n"),
        "{first}"
    );
    assert!(first.contains("content-length: 9\r\n"), "{first}");
    let second = &seen[1];
    assert!(
        second.starts_with("GET /b/seen?x=1 HTTP/1.1\r\n"),
        "{second}"
    );
    assert!(second.contains("x-kept: yes\r\n"), "{second}");
    for gone in ["authorization", "cookie", "content-length"] {
        assert!(
            !second.to_ascii_lowercase().contains(gone),
            "{gone}: {second}"
        );
    }
    assert!(seen[3].starts_with("HEAD /h2 HTTP/1.1\r\n"));
    let (port, worker) = routes(1, |_| answer(304, Some("/elsewhere"), ""));
    let target = url(port, "/");
    let response = plain()
        .send_following(
            Request {
                method: "GET",
                url: &target,
                fields: &[],
                body: None,
            },
            Timing::default(),
            follow(4, true),
        )
        .unwrap();
    assert_eq!(response.status, 304);
    assert_eq!(worker.join().unwrap().len(), 1);
}

/// What is not followed: a redirect past the count (an error, or the 3xx
/// itself when so asked), one with no usable location, and a 307 that
/// would send a POST's body again.
#[test]
fn redirects_that_are_not_followed() {
    let get = |port: u16, path: &str, redirects: Redirects| {
        let target = url(port, path);
        plain().send_following(
            Request {
                method: "GET",
                url: &target,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            redirects,
        )
    };
    let (port, worker) = routes(2, |_| answer(302, Some("/again"), "moved"));
    match get(port, "/", follow(1, true)) {
        Err(Error::Redirect(why)) => assert!(why.contains("more than 1"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(response) => panic!("{} was taken", response.status),
    }
    assert_eq!(worker.join().unwrap().len(), 2);
    let (port, worker) = routes(1, |_| answer(302, Some("/again"), "moved"));
    let response = get(port, "/", follow(0, false)).unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(body_of(response).unwrap(), b"moved");
    assert_eq!(worker.join().unwrap().len(), 1);
    // Two locations: which one a parser follows differs, so neither is.
    let (port, worker) = routes(1, |_| {
        "HTTP/1.1 302 Found\r\nLocation: /a\r\nLocation: /b\r\nContent-Length: 0\r\n\r\n".into()
    });
    match get(port, "/", follow(4, true)) {
        Err(Error::Redirect(why)) => assert!(why.contains("one usable"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(response) => panic!("{} was taken", response.status),
    }
    assert_eq!(worker.join().unwrap().len(), 1);
    for location in [None, Some("https:evil"), Some("caf\u{e9}")] {
        let (port, worker) = routes(1, move |_| answer(301, location, ""));
        assert!(
            matches!(
                get(port, "/", follow(4, true)),
                Err(Error::Redirect(_) | Error::Url(_))
            ),
            "{location:?}"
        );
        assert_eq!(worker.join().unwrap().len(), 1);
    }
    let (port, worker) = routes(1, |_| answer(307, Some("/again"), ""));
    let target = url(port, "/");
    let mut reader = &b"body"[..];
    let result = plain().send_following(
        Request {
            method: "POST",
            url: &target,
            fields: &[],
            body: Some((&mut reader, 4)),
        },
        Timing::default(),
        follow(4, true),
    );
    assert!(matches!(result, Err(Error::Redirect(_))));
    assert_eq!(worker.join().unwrap().len(), 1);
}

/// A redirect from https to plain http is refused before anything is
/// asked of the plain origin.
#[test]
fn a_redirect_may_not_leave_https() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let (plain_port, plain_origin) = routes(1, |_| answer(200, None, "in the clear"));
    let cert = CertificateDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
    ))
    .unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!(
        "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
    ))
    .unwrap();
    let config = Arc::new(
        rustls::ServerConfig::builder_with_provider(td_tls_provider::shared())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(config).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, socket);
        read_head(&mut stream);
        let moved = answer(302, Some(&format!("http://127.0.0.1:{plain_port}/")), "");
        let _ = stream.write_all(moved.as_bytes());
        stream.conn.send_close_notify();
        let _ = stream.flush();
    });
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(
            CertificateDer::from_pem_slice(include_bytes!(
                "../../../td-tls-provider/tests/fixtures/account-ca/ca.pem"
            ))
            .unwrap(),
        )
        .unwrap();
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5));
    let target = td_url::Url::parse(&format!("https://localhost:{port}/")).unwrap();
    let result = client.send_following(
        Request {
            method: "GET",
            url: &target,
            fields: &[],
            body: None,
        },
        Timing {
            deadline: soon(),
            ..Timing::default()
        },
        follow(4, true),
    );
    match result {
        Err(Error::Redirect(why)) => assert!(why.contains("plain http"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(response) => panic!("{} was taken", response.status),
    }
    server.join().unwrap();
    // The plain origin was never asked.
    assert!(plain_origin.join().unwrap().is_empty());
}
