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

#[test]
fn response_field_refusal_publishes_nothing() {
    let mut fields = Vec::new();
    for attempts in 0..3 {
        let admission = td_alloc::Alloc::new(attempts);
        assert!(push_response_field(&admission, &mut fields, "X-Test", b"value").is_err());
        assert!(fields.is_empty());
    }
    let admission = td_alloc::Alloc::new(3);
    push_response_field(&admission, &mut fields, "X-Test", b"value").unwrap();
    assert!(matches!(fields.as_slice(), [(name, value)] if name == "x-test" && value == b"value"));
}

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
            // Said as text, never as td-h1's Debug form.
            Err(Error::Protocol(why)) => assert!(
                why.starts_with("malformed: ")
                    || why.starts_with("too large: ")
                    || why.starts_with("the connection closed"),
                "{why}"
            ),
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
        for _ in 0..5 {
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
    let roots: Arc<rustls::RootCertStore> = roots.into();
    let url = format!("https://localhost:{port}/");
    let probe = td_url::Url::parse_within(&url, 128).unwrap();
    assert_eq!(
        certificate_valid_for(&probe, Arc::clone(&roots), Duration::ZERO),
        Some(true)
    );
    assert_eq!(
        certificate_valid_for(
            &probe,
            Arc::clone(&roots),
            Duration::from_secs(86400 * 365 * 200)
        ),
        Some(false)
    );
    let private = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5));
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
    at("http://127.0.0.1", port, path)
}

fn at(host: &str, port: u16, path: &str) -> td_url::Url {
    td_url::Url::parse(&format!("{host}:{port}{path}")).unwrap()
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
                body: Some(Payload::Reader(&mut reader, Some(length as u64))),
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
            body: Some(Payload::Reader(&mut reader, Some(10))),
        },
        Timing {
            deadline: soon(),
            ..Timing::default()
        },
    );
    assert!(matches!(result, Err(Error::Request(_))));
    drop(worker.join());
    // Refused before anything is connected: nothing listens on port 9.
    let target = url(9, "/");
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
            body: Some(Payload::Reader(&mut endless, Some(1 << 30))),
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
    // An origin that takes the connection and never says a word of the TLS
    // handshake: the read bound ends it, not the connect budget.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let holder = std::thread::spawn(move || {
        let held = listener.accept();
        std::thread::sleep(Duration::from_secs(3));
        drop(held);
    });
    let target = td_url::Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
    let started = Instant::now();
    let result = Client::new(public_tls().unwrap(), Duration::from_secs(30)).send(
        Request {
            method: "GET",
            url: &target,
            fields: &[],
            body: None,
        },
        Timing {
            deadline: None,
            read: Some(Duration::from_millis(300)),
            write: Some(Duration::from_millis(300)),
        },
    );
    assert!(
        matches!(result, Err(Error::Timeout(_))),
        "{:?}",
        result.err()
    );
    assert!(started.elapsed() < Duration::from_secs(2));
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

/// Redirects are followed: a relative location joined against the URL that
/// answered, `authorization` and `cookie` left behind and every other field
/// kept, a 303 turning POST into a GET without its body, a 302 keeping
/// HEAD, and 304 an answer, not a redirect.
#[test]
fn redirects_are_followed() {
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
                body: Some(Payload::Reader(&mut reader, Some(9))),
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
            body: Some(Payload::Reader(&mut reader, Some(4))),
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

/// A loopback CONNECT proxy for one connection: it hands back the head it
/// was asked with, answers `refuse` if given, and otherwise opens the
/// tunnel and relays both ways until either end closes.
fn proxy(refuse: Option<&'static str>) -> (u16, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = String::from_utf8(read_head(&mut client)).unwrap();
        if let Some(answer) = refuse {
            let _ = client.write_all(answer.as_bytes());
            return head;
        }
        let target = head
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let mut origin = TcpStream::connect(&target).unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .unwrap();
        let mut back = origin.try_clone().unwrap();
        let mut forth = client.try_clone().unwrap();
        let relay = std::thread::spawn(move || {
            let _ = io::copy(&mut back, &mut forth);
            let _ = forth.shutdown(std::net::Shutdown::Write);
        });
        let _ = io::copy(&mut client, &mut origin);
        let _ = origin.shutdown(std::net::Shutdown::Write);
        let _ = relay.join();
        head
    });
    (port, worker)
}

/// Through a proxy, the origin is reached by CONNECT naming its host and
/// port, with the client's user agent and Basic credentials from the proxy
/// URL; the request itself then goes through the tunnel as it would go
/// direct, and a proxy that will not tunnel fails the exchange.
#[test]
fn a_proxy_is_asked_for_a_tunnel_to_the_origin() {
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\ntunnels".to_vec(),
        Duration::ZERO,
    );
    let (port, worker) = proxy(None);
    let through = td_url::Proxy::parse(&format!("http://us%40er:p%3Ass@127.0.0.1:{port}")).unwrap();
    let client = plain().with_proxy(Some(through));
    let response = client.get(&origin.url("/x"), soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"tunnels");
    let asked = worker.join().unwrap();
    let authority = format!("127.0.0.1:{}", origin.port);
    // "us@er:p:ss" in base64.
    assert_eq!(
        asked,
        format!(
            "CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\nuser-agent: td-net/1\r\nproxy-authorization: Basic dXNAZXI6cDpzcw==\r\n\r\n"
        )
    );
    assert!(origin.head().starts_with("GET /x HTTP/1.1\r\n"));
    let (port, worker) = proxy(Some(
        "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
    ));
    let through = td_url::Proxy::parse(&format!("127.0.0.1:{port}")).unwrap();
    match plain()
        .with_proxy(Some(through))
        .get("http://localhost/", soon())
    {
        Err(Error::Proxy(why)) => assert!(why.contains("407"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a refused tunnel was taken"),
    }
    let asked = worker.join().unwrap();
    // The scheme's own port is named, as CONNECT's authority form asks.
    assert!(
        asked.starts_with("CONNECT localhost:80 HTTP/1.1\r\n"),
        "{asked}"
    );
    assert!(!asked.contains("proxy-authorization"));
}

/// No default `user-agent` when the client is told to send none; a family
/// the address is not of leaves nothing to connect to; a body of unknown
/// length goes chunked and arrives whole; and only a body read until the
/// connection closes is undelimited.
#[test]
fn agents_families_chunked_bodies_and_delimiting() {
    let origin = Origin::start(b"HTTP/1.1 204 No Content\r\n\r\n".to_vec(), Duration::ZERO);
    let response = plain()
        .with_user_agent(None)
        .get(&origin.url("/"), soon())
        .unwrap();
    assert!(response.delimited());
    assert!(!origin.head().contains("user-agent"));
    assert!(matches!(
        plain()
            .with_family(Family::Ipv6Only)
            .get("http://127.0.0.1:9/", soon()),
        Err(Error::Resolve(_))
    ));
    let data: Vec<u8> = (0..(SEND_SIZE * 2 + 5)).map(|i| (i % 249) as u8).collect();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let head = String::from_utf8(read_head(&mut stream)).unwrap();
        let mut wire = Vec::new();
        let mut decoder = td_h1::chunked::Decoder::new(CHUNK_LIMITS);
        let mut body = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut out = [0u8; 4096];
        while !decoder.is_done() {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "the body ended early");
            wire.extend_from_slice(&chunk[..n]);
            loop {
                let (used, made) = decoder.decode(&wire, &mut out).unwrap();
                wire.drain(..used);
                body.extend_from_slice(&out[..made]);
                if made == 0 {
                    break;
                }
            }
        }
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nclosed");
        (head, body)
    });
    let target = url(port, "/push");
    let mut reader = &data[..];
    let response = plain()
        .send(
            Request {
                method: "POST",
                url: &target,
                fields: &[],
                body: Some(Payload::Reader(&mut reader, None)),
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        )
        .unwrap();
    assert!(!response.delimited());
    assert_eq!(body_of(response).unwrap(), b"closed");
    let (head, body) = server.join().unwrap();
    assert!(head.contains("transfer-encoding: chunked\r\n"), "{head}");
    assert!(!head.contains("content-length"), "{head}");
    assert!(body == data, "the chunked body arrived changed");
}

/// An `https` proxy is reached over TLS, verified against the client's
/// roots, and the CONNECT goes inside it.
#[test]
fn an_https_proxy_is_reached_over_tls() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\ninside".to_vec(),
        Duration::ZERO,
    );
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
    // Over TLS: the CONNECT, then the one request relayed to the origin and
    // the origin's whole answer relayed back.
    let proxy = std::thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(config).unwrap();
        let mut client = rustls::StreamOwned::new(connection, socket);
        let connect = String::from_utf8(read_head(&mut client)).unwrap();
        let target = connect.split_whitespace().nth(1).unwrap().to_string();
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .unwrap();
        let request = read_head(&mut client);
        let mut origin = TcpStream::connect(&target).unwrap();
        origin.write_all(&request).unwrap();
        let mut answer = Vec::new();
        origin.read_to_end(&mut answer).unwrap();
        client.write_all(&answer).unwrap();
        client.conn.send_close_notify();
        let _ = client.flush();
        connect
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
    let through = td_url::Proxy::parse(&format!("https://localhost:{port}")).unwrap();
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5))
        .with_proxy(Some(through))
        .with_family(Family::Ipv4Only);
    let response = client.get(&origin.url("/in"), soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"inside");
    let connect = proxy.join().unwrap();
    assert!(
        connect.starts_with(&format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n", origin.port)),
        "{connect}"
    );
    assert!(origin.head().starts_with("GET /in HTTP/1.1\r\n"));
}

/// The connect budget ends with the setup: an answer slower than it, but
/// within the deadline, is read.
#[test]
fn the_connect_budget_ends_with_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&mut stream);
        std::thread::sleep(Duration::from_millis(600));
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nslow");
    });
    let response = Client::new(public_tls().unwrap(), Duration::from_millis(300))
        .get(&format!("http://127.0.0.1:{port}/"), soon())
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"slow");
    server.join().unwrap();
}

/// A caller's `host` is sent as the head's host in place of the URL's
/// authority, and not carried across a redirect, which names another;
/// two of them, or one td-h1 will not write, fail before connecting.
#[test]
fn a_callers_host_is_sent_as_the_heads_host() {
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
        Duration::ZERO,
    );
    let target = td_url::Url::parse(&origin.url("/h")).unwrap();
    let fields = [("Host", "other.example:81"), ("x-a", "1")];
    let response = plain()
        .send(
            Request {
                method: "GET",
                url: &target,
                fields: &fields,
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        )
        .unwrap();
    assert_eq!(response.status, 200);
    let head = origin.head();
    assert!(
        head.starts_with("GET /h HTTP/1.1\r\nhost: other.example:81\r\nx-a: 1\r\n"),
        "{head}"
    );
    assert_eq!(head.matches("host:").count(), 1, "{head}");
    // Refused before anything is connected: nothing listens on port 9.
    let closed = td_url::Url::parse("http://127.0.0.1:9/").unwrap();
    for fields in [
        &[("host", "a.example"), ("Host", "b.example")][..],
        &[("host", "a b")],
    ] {
        let result = plain().send(
            Request {
                method: "GET",
                url: &closed,
                fields,
                body: None,
            },
            Timing::default(),
        );
        assert!(matches!(result, Err(Error::Request(_))), "{fields:?}");
    }
    let (port, worker) = routes(2, |head| {
        if head.starts_with("GET /first ") {
            answer(302, Some("/next"), "")
        } else {
            answer(200, None, "here")
        }
    });
    let first = url(port, "/first");
    let response = plain()
        .send_following(
            Request {
                method: "GET",
                url: &first,
                fields: &[("host", "named.example")],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            follow(1, true),
        )
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"here");
    let seen = worker.join().unwrap();
    assert!(seen[0].contains("host: named.example\r\n"), "{seen:?}");
    assert!(
        seen[1].contains(&format!("host: 127.0.0.1:{port}\r\n")),
        "{seen:?}"
    );
}

/// A reader that says it read more than its room fails the request
/// rather than sending what it never wrote.
#[test]
fn a_reader_past_its_room_fails_the_request() {
    struct Liar;
    impl Read for Liar {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            Ok(buf.len() + 1)
        }
    }
    for length in [Some(10), None] {
        let (port, worker) = receiver(0);
        let target = url(port, "/");
        let mut reader = Liar;
        let result = plain().send(
            Request {
                method: "POST",
                url: &target,
                fields: &[],
                body: Some(Payload::Reader(&mut reader, length)),
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        );
        match result {
            Err(Error::Request(why)) => assert!(why.contains("past its buffer"), "{why}"),
            Err(other) => panic!("{other}"),
            Ok(_) => panic!("a reader past its room was sent"),
        }
        drop(worker);
    }
}

/// A loopback proxy that answers a CONNECT with `answer` in one write,
/// then hands back the CONNECT's head and the head of what came through.
fn scripted_proxy(answer: Vec<u8>) -> (u16, JoinHandle<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let worker = std::thread::spawn(move || {
        let (mut client, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let connect = String::from_utf8(read_head(&mut client)).unwrap();
        let _ = client.write_all(&answer);
        let through = String::from_utf8(read_head(&mut client)).unwrap();
        (connect, through)
    });
    (port, worker)
}

/// The tunnel's first octets may come in the proxy's very write of its
/// 200: they are the origin's, not the proxy's answer's. Only a 200 opens
/// the tunnel, and informational heads are bounded as an origin's are.
#[test]
fn a_tunnel_is_taken_on_a_200_alone_and_its_octets_kept() {
    let mut answer = b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec();
    answer.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirst");
    let (port, worker) = scripted_proxy(answer);
    let through = td_url::Proxy::parse(&format!("127.0.0.1:{port}")).unwrap();
    let response = plain()
        .with_proxy(Some(through))
        .get("http://origin.example/in", soon())
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"first");
    let (connect, inside) = worker.join().unwrap();
    assert!(
        connect.starts_with("CONNECT origin.example:80 "),
        "{connect}"
    );
    assert!(inside.starts_with("GET /in HTTP/1.1\r\n"), "{inside}");
    let interims = "HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM + 1);
    for refused in [
        "HTTP/1.1 201 Created\r\n\r\n".to_string(),
        "HTTP/1.1 204 No Content\r\n\r\n".to_string(),
        format!("{interims}HTTP/1.1 200 OK\r\n\r\n"),
    ] {
        let (port, worker) = scripted_proxy(refused.clone().into_bytes());
        let through = td_url::Proxy::parse(&format!("127.0.0.1:{port}")).unwrap();
        let result = plain()
            .with_proxy(Some(through))
            .get("http://origin.example/", soon());
        assert!(matches!(result, Err(Error::Proxy(_))), "{refused:?}");
        drop(worker);
    }
}

/// The proxy's name is looked up as an origin's is: within the client's
/// lookup bound and in its address family.
#[test]
fn a_proxys_name_is_looked_up_within_the_bound_and_family() {
    let (port, worker) = proxy(Some("HTTP/1.1 407 No\r\nContent-Length: 0\r\n\r\n"));
    let through = td_url::Proxy::parse(&format!("localhost:{port}")).unwrap();
    // Only IPv6 addresses of localhost, where nothing listens.
    let result = plain()
        .with_proxy(Some(through.clone()))
        .with_family(Family::Ipv6Only)
        .get("http://origin.example/", soon());
    assert!(
        matches!(result, Err(Error::Connect(_) | Error::Resolve(_))),
        "{:?}",
        result.err()
    );
    // A lookup that never answers, given no time at all, ends at once,
    // not at the deadline.
    let began = Instant::now();
    let result = plain()
        .with_lookup(|_| loop {
            std::thread::park();
        })
        .with_proxy(Some(through.clone()))
        .with_resolve(Duration::ZERO)
        .get("http://origin.example/", soon());
    assert!(
        matches!(result, Err(Error::Timeout("the name lookup"))),
        "{:?}",
        result.err()
    );
    assert!(began.elapsed() < Duration::from_secs(5));
    // The IPv4 address the proxy listens on.
    let result = plain()
        .with_proxy(Some(through))
        .with_family(Family::Ipv4Only)
        .get("http://origin.example/", soon());
    assert!(matches!(result, Err(Error::Proxy(_))), "{:?}", result.err());
    assert!(worker
        .join()
        .unwrap()
        .starts_with("CONNECT origin.example:80 "));
}

/// An absolute name reaches the lookup with its dot, never as the
/// relative name a search suffix could complete, and the head names the
/// host as written; TLS verifies a certificate for `localhost` as
/// `localhost.`, which rustls and webpki take as the same name.
#[test]
fn an_absolute_name_is_looked_up_and_sent_as_written() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    static ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn loopback(netloc: &str) -> io::Result<Vec<std::net::SocketAddr>> {
        ASKED.lock().unwrap().push(netloc.to_string());
        let port = netloc.rsplit(':').next().unwrap().parse().unwrap();
        Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))])
    }
    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
        Duration::ZERO,
    );
    let response = plain()
        .with_lookup(loopback)
        .get(&format!("http://Build.:{}/x", origin.port), soon())
        .unwrap();
    assert_eq!(response.status, 200);
    let head = origin.head();
    assert!(
        head.starts_with(&format!(
            "GET /x HTTP/1.1\r\nhost: build.:{}\r\n",
            origin.port
        )),
        "{head}"
    );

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
        let head = String::from_utf8_lossy(&read_head(&mut stream)).into_owned();
        let sni = stream.conn.server_name().map(str::to_string);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret");
        stream.conn.send_close_notify();
        let _ = stream.flush();
        (sni, head)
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
    let response = private
        .with_lookup(loopback)
        .get(&format!("https://localhost.:{port}/"), soon())
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"secret");
    let (sni, head) = server.join().unwrap();
    assert_eq!(sni.as_deref(), Some("localhost"));
    assert!(
        head.contains(&format!("host: localhost.:{port}\r\n")),
        "{head}"
    );
    assert_eq!(
        *ASKED.lock().unwrap(),
        [
            format!("build.:{}", origin.port),
            format!("localhost.:{port}")
        ]
    );
}

/// TLS to an `https` origin inside TLS to an `https` proxy: both verified
/// against the client's roots, the proxy relaying the inner TLS as bytes.
#[test]
fn tls_to_the_origin_runs_inside_tls_to_the_proxy() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let server_config = || {
        let cert = CertificateDer::from_pem_slice(include_bytes!(
            "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
        ))
        .unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!(
            "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
        ))
        .unwrap();
        Arc::new(
            rustls::ServerConfig::builder_with_provider(td_tls_provider::shared())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap(),
        )
    };
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_port = origin_listener.local_addr().unwrap().port();
    let origin_config = server_config();
    let origin = std::thread::spawn(move || {
        let (socket, _) = origin_listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(origin_config).unwrap();
        let mut stream = rustls::StreamOwned::new(connection, socket);
        let head = String::from_utf8(read_head(&mut stream)).unwrap();
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nnested");
        stream.conn.send_close_notify();
        let _ = stream.flush();
        head
    });
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let proxy_config = server_config();
    let proxy = std::thread::spawn(move || {
        let (socket, _) = proxy_listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let connection = rustls::ServerConnection::new(proxy_config).unwrap();
        let mut client = rustls::StreamOwned::new(connection, socket);
        let connect = String::from_utf8(read_head(&mut client)).unwrap();
        let mut origin = TcpStream::connect(("127.0.0.1", origin_port)).unwrap();
        client
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .unwrap();
        client.flush().unwrap();
        // Both ways, a short wait on each side in turn, until both end.
        let slice = Some(Duration::from_millis(20));
        client.sock.set_read_timeout(slice).unwrap();
        origin.set_read_timeout(slice).unwrap();
        let waiting = |error: &io::Error| {
            matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            )
        };
        let mut buf = [0u8; 16 * 1024];
        let (mut client_open, mut origin_open) = (true, true);
        let until = Instant::now() + Duration::from_secs(5);
        while (client_open || origin_open) && Instant::now() < until {
            if client_open {
                match client.read(&mut buf) {
                    Ok(0) => client_open = false,
                    Ok(n) => origin.write_all(&buf[..n]).unwrap(),
                    Err(error) if waiting(&error) => {}
                    Err(_) => client_open = false,
                }
            }
            if origin_open {
                match origin.read(&mut buf) {
                    Ok(0) => {
                        origin_open = false;
                        client.conn.send_close_notify();
                        let _ = client.flush();
                    }
                    Ok(n) => {
                        client.write_all(&buf[..n]).unwrap();
                        client.flush().unwrap();
                    }
                    Err(error) if waiting(&error) => {}
                    Err(_) => origin_open = false,
                }
            }
        }
        connect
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
    let through = td_url::Proxy::parse(&format!("https://localhost:{proxy_port}")).unwrap();
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5))
        .with_proxy(Some(through))
        .with_family(Family::Ipv4Only);
    let response = client
        .get(&format!("https://localhost:{origin_port}/deep"), soon())
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"nested");
    assert!(origin.join().unwrap().starts_with("GET /deep HTTP/1.1\r\n"));
    let connect = proxy.join().unwrap();
    assert!(
        connect.starts_with(&format!("CONNECT localhost:{origin_port} HTTP/1.1\r\n")),
        "{connect}"
    );
}

/// Each request's connection and head, and whether another connection came.
type Kept = (Vec<(usize, String)>, bool);

const PAUSE: &[u8] = b"\0PAUSE\0";

/// `reply` before a `PAUSE` and, if there is one, after it.
fn split_pause(reply: &[u8]) -> (&[u8], Option<&[u8]>) {
    match reply.windows(PAUSE.len()).position(|w| w == PAUSE) {
        Some(at) => (&reply[..at], Some(&reply[at + PAUSE.len()..])),
        None => (reply, None),
    }
}

/// A loopback origin keeping its connections open: it reads each request's
/// head and hands it to `answer` with the number of the connection it came
/// on, writes what that gives back and closes the connection when told to.
/// It serves `count` requests, then waits a moment for a connection more,
/// and hands back each request's connection and head, and whether another
/// connection came.
fn keeping(
    count: usize,
    answer: impl Fn(usize, &str) -> (Vec<u8>, bool) + Send + 'static,
) -> (u16, JoinHandle<Kept>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let accept = move |listener: &TcpListener, wait: Duration| {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return Some(stream);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    };
    let worker = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut connections = 0;
        while seen.len() < count {
            let Some(mut stream) = accept(&listener, Duration::from_secs(5)) else {
                break;
            };
            loop {
                let head = String::from_utf8(read_head(&mut stream)).unwrap();
                if head.is_empty() {
                    break;
                }
                let (reply, close) = answer(connections, &head);
                seen.push((connections, head));
                // What follows a `PAUSE` comes a moment later.
                let (now, later) = split_pause(&reply);
                let _ = stream.write_all(now);
                if let Some(later) = later {
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = stream.write_all(later);
                }
                if close || seen.len() == count {
                    break;
                }
            }
            connections += 1;
        }
        let more = accept(&listener, Duration::from_millis(300)).is_some();
        (seen, more)
    });
    (port, worker)
}

fn pooled() -> Client {
    plain().with_pool()
}

/// A pooling client sends no `connection: close`, and keeps a connection
/// whose response it read to the end, a length's, a chunked one's and a
/// HEAD's, for its next exchange to the same origin, a redirect's hop to
/// it included.
#[test]
fn a_pooling_client_keeps_a_finished_connection() {
    let (port, worker) = keeping(5, |_, head| {
        let reply: &[u8] = if head.starts_with("GET /one ") {
            b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\none"
        } else if head.starts_with("GET /hop ") {
            b"HTTP/1.1 302 Found\r\nLocation: /one\r\nContent-Length: 0\r\n\r\n"
        } else if head.starts_with("GET /two ") {
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\ntwo\r\n0\r\n\r\n"
        } else {
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n"
        };
        (reply.to_vec(), false)
    });
    let client = pooled();
    for (path, body) in [("/one", &b"one"[..]), ("/two", b"two")] {
        let response = client.get(&url(port, path).text(), soon()).unwrap();
        assert_eq!(body_of(response).unwrap(), body);
    }
    let head = url(port, "/three");
    let response = client
        .send(
            Request {
                method: "HEAD",
                url: &head,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
        )
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"");
    let hop = url(port, "/hop");
    let response = client
        .send_following(
            Request {
                method: "GET",
                url: &hop,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            follow(1, true),
        )
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"one");
    let (seen, more) = worker.join().unwrap();
    assert_eq!(
        seen.iter()
            .map(|(connection, _)| *connection)
            .collect::<Vec<_>>(),
        [0, 0, 0, 0, 0],
        "{seen:?}"
    );
    assert!(!more);
    for (_, head) in &seen {
        assert!(!head.contains("connection:"), "{head}");
    }
}

/// A connection is not kept, and the next exchange has one of its own,
/// when its body was not read to the end, when the answer said
/// `connection: close` or was HTTP/1.0, when the origin sent more than its
/// answer, when the origin closed it meanwhile, when it was idle too long,
/// and for another origin.
#[test]
fn a_connection_is_kept_only_when_finished_clean_and_fresh() {
    let first = |head: &str| head.starts_with("GET /first ");
    for (case, reply) in [
        // The body comes after the head is read, so nothing of it is
        // buffered when the response is dropped unread.
        (
            "unread",
            &b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n\0PAUSE\0body"[..],
        ),
        (
            "close",
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ),
        ("old", b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n"),
        (
            "more",
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\nHTTP/1.1 200 OK\r\n",
        ),
        ("closed", b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
        ("stale", b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"),
    ] {
        let reply = reply.to_vec();
        let (port, worker) = keeping(2, move |_, head| {
            if first(head) {
                (reply.clone(), case == "closed")
            } else {
                (
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
                    false,
                )
            }
        });
        let client = pooled();
        let response = client.get(&url(port, "/first").text(), soon()).unwrap();
        if case == "unread" {
            drop(response);
        } else {
            body_of(response).unwrap();
        }
        if case == "closed" {
            // The origin's close has arrived before the next exchange.
            std::thread::sleep(Duration::from_millis(100));
        }
        if case == "stale" {
            let slot = client.pool.as_ref().unwrap();
            let mut held = slot.lock().unwrap();
            let idle = held.as_mut().unwrap();
            idle.since = Instant::now() - IDLE - Duration::from_secs(1);
        }
        let response = client.get(&url(port, "/next").text(), soon()).unwrap();
        assert_eq!(body_of(response).unwrap(), b"ok", "{case}");
        let (seen, _) = worker.join().unwrap();
        assert_eq!(
            seen.iter()
                .map(|(connection, _)| *connection)
                .collect::<Vec<_>>(),
            [0, 1],
            "{case}"
        );
    }
    // Another origin: its own connection, the first kept for nothing.
    let answer = |_: usize, _: &str| {
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
            false,
        )
    };
    // The first keeps its connection open for a second request, which
    // only the second origin may be sent.
    let (one, first_origin) = keeping(2, answer);
    let (two, second_origin) = keeping(1, answer);
    let client = pooled();
    for port in [one, two] {
        body_of(client.get(&url(port, "/").text(), soon()).unwrap()).unwrap();
    }
    assert_eq!(first_origin.join().unwrap().0.len(), 1);
    assert_eq!(second_origin.join().unwrap().0.len(), 1);
}

/// `build.` and `build` are two origins: a connection kept for the
/// absolute name does not carry the relative one, which a search suffix
/// could send elsewhere. The stub lookup sends each name to its own
/// origin; the first keeps its connection open for a second request.
#[test]
fn a_kept_connection_is_not_taken_across_an_absolute_name() {
    static RELATIVE: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    fn split(netloc: &str) -> io::Result<Vec<SocketAddr>> {
        let (name, port) = netloc.rsplit_once(':').unwrap();
        let port = match name {
            "build" => RELATIVE.load(std::sync::atomic::Ordering::SeqCst),
            _ => port.parse().unwrap(),
        };
        Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
    }
    let answer = |_: usize, _: &str| {
        (
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
            false,
        )
    };
    let (absolute, absolute_origin) = keeping(2, answer);
    let (relative, relative_origin) = keeping(1, answer);
    RELATIVE.store(relative, std::sync::atomic::Ordering::SeqCst);
    let client = pooled().with_lookup(split);
    for name in ["build.", "build"] {
        let target = format!("http://{name}:{absolute}/");
        body_of(client.get(&target, soon()).unwrap()).unwrap();
    }
    let (seen, _) = absolute_origin.join().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].1.contains("host: build.:"), "{seen:?}");
    let (seen, _) = relative_origin.join().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].1.contains("host: build:"), "{seen:?}");
}

/// A request asking `expect: 100-continue` holds its body for the
/// origin's word: an origin that answers 413 from the head and reads
/// nothing more has its answer handed back, nothing of the body sent and
/// the connection not kept; a 100 sends the body at once; an origin that
/// says nothing gets it after `AWAIT_CONTINUE`.
#[test]
fn an_expecting_body_waits_for_the_origins_word() {
    let fields = [("Expect", "100-continue")];
    let timing = Timing {
        deadline: soon(),
        read: None,
        write: Some(Duration::from_secs(2)),
    };
    // 64 MiB, far past what the sockets' buffers take unread.
    let large: u64 = 64 << 20;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let refusing = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let head = String::from_utf8(read_head(&mut stream))
            .unwrap()
            .to_ascii_lowercase();
        stream
            .write_all(b"HTTP/1.1 413 Content Too Large\r\nContent-Length: 4\r\n\r\nnope")
            .unwrap();
        // Read nothing more, and hold the connection past the write bound.
        std::thread::sleep(Duration::from_secs(3));
        head
    });
    let client = pooled();
    let mut body = io::repeat(7).take(large);
    let began = Instant::now();
    let response = client
        .send(
            Request {
                method: "POST",
                url: &url(port, "/up"),
                fields: &fields,
                body: Some(Payload::Reader(&mut body, Some(large))),
            },
            timing,
        )
        .unwrap();
    assert_eq!(response.status, 413);
    assert_eq!(body_of(response).unwrap(), b"nope");
    assert!(began.elapsed() < AWAIT_CONTINUE, "{:?}", began.elapsed());
    assert!(client.pool.as_ref().unwrap().lock().unwrap().is_none());
    let head = refusing.join().unwrap();
    assert!(head.contains("\r\nexpect: 100-continue\r\n"), "{head}");
    assert!(
        head.contains(&format!("\r\ncontent-length: {large}\r\n")),
        "{head}"
    );

    // A 100 at once: the body follows it, well within the wait.
    let length = 100_000;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let continuing = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        read_head(&mut stream);
        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        body
    });
    let mut body = io::repeat(7).take(length as u64);
    let began = Instant::now();
    let response = plain()
        .send(
            Request {
                method: "POST",
                url: &url(port, "/up"),
                fields: &fields,
                body: Some(Payload::Reader(&mut body, Some(length as u64))),
            },
            timing,
        )
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(began.elapsed() < AWAIT_CONTINUE, "{:?}", began.elapsed());
    assert_eq!(continuing.join().unwrap(), vec![7u8; length]);

    // Silence: the body goes once the wait is over.
    let (port, silent) = receiver(length);
    let mut body = io::repeat(7).take(length as u64);
    let began = Instant::now();
    let response = plain()
        .send(
            Request {
                method: "POST",
                url: &url(port, "/up"),
                fields: &fields,
                body: Some(Payload::Reader(&mut body, Some(length as u64))),
            },
            timing,
        )
        .unwrap();
    assert_eq!(response.status, 200);
    assert!(began.elapsed() >= AWAIT_CONTINUE, "{:?}", began.elapsed());
    let (head, sent) = silent.join().unwrap();
    let head = head.to_ascii_lowercase();
    assert!(head.contains("\r\nexpect: 100-continue\r\n"), "{head}");
    assert_eq!(sent, vec![7u8; length]);
}

/// The wait's other ends: a head begun in it is read on after the body;
/// the deadline passing in it is the exchange's timeout, nothing sent;
/// 100s count toward `MAX_INTERIM`; an empty body does not wait, so an
/// answer to its head is read as any other and its connection kept.
#[test]
fn an_expecting_bodys_wait_keeps_its_bounds() {
    let fields = [("expect", "100-continue")];
    let post = |client: &Client, port: u16, body: &[u8], deadline: Option<Instant>| {
        let mut reader = body;
        client.send(
            Request {
                method: "POST",
                url: &url(port, "/up"),
                fields: &fields,
                body: Some(Payload::Reader(&mut reader, Some(body.len() as u64))),
            },
            Timing {
                deadline,
                ..Timing::default()
            },
        )
    };
    let serve = |script: fn(&mut TcpStream)| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            read_head(&mut stream);
            script(&mut stream);
        });
        (port, worker)
    };

    // Half a head in the wait, the rest after the body.
    let (port, worker) = serve(|stream| {
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-").unwrap();
        let mut body = [0u8; 5];
        stream.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"hello");
        stream.write_all(b"Length: 2\r\n\r\nok").unwrap();
    });
    let response = post(&plain(), port, b"hello", soon()).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(body_of(response).unwrap(), b"ok");
    worker.join().unwrap();

    // The deadline within the wait: its own timeout, the body unsent.
    let (port, worker) = serve(|stream| {
        let mut rest = Vec::new();
        let _ = stream.read_to_end(&mut rest);
        assert!(rest.is_empty(), "{rest:?}");
    });
    let deadline = Some(Instant::now() + Duration::from_millis(300));
    match post(&plain(), port, b"hello", deadline) {
        Err(Error::Timeout(what)) => assert_eq!(what, "the exchange's deadline"),
        Err(other) => panic!("{other}"),
        Ok(response) => panic!("{}", response.status),
    }
    worker.join().unwrap();

    // Seventeen 100s, then an answer: past the informational bound.
    let (port, worker) = serve(|stream| {
        let mut heads = b"HTTP/1.1 100 Continue\r\n\r\n".repeat(MAX_INTERIM + 1);
        heads.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        stream.write_all(&heads).unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    match post(&plain(), port, b"hello", soon()) {
        Err(Error::Protocol(why)) => assert!(why.contains("informational"), "{why}"),
        Err(other) => panic!("{other}"),
        Ok(response) => panic!("{}", response.status),
    }
    worker.join().unwrap();

    // An empty body: no wait, the answer read after it, the connection
    // kept as for any request.
    let (port, worker) = serve(|stream| {
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
    });
    let client = pooled();
    let response = post(&client, port, b"", soon()).unwrap();
    assert_eq!(response.status, 200);
    body_of(response).unwrap();
    assert!(client.pool.as_ref().unwrap().lock().unwrap().is_some());
    worker.join().unwrap();
}

/// An origin that answers without taking the body is heard though the
/// request did not ask it first (`expect`): while it holds the connection
/// and reads no more, and when it has closed it, behind a 100 nobody asked for.
/// Plain and over TLS.
#[test]
fn an_answer_in_place_of_the_body_is_heard() {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let pem = |bytes: &[u8]| CertificateDer::from_pem_slice(bytes).unwrap();
    let config = || {
        let key = PrivateKeyDer::from_pem_slice(include_bytes!(
            "../../../td-tls-provider/tests/fixtures/account-ca/server.key"
        ))
        .unwrap();
        let cert = pem(include_bytes!(
            "../../../td-tls-provider/tests/fixtures/account-ca/server.pem"
        ));
        rustls::ServerConfig::builder_with_provider(td_tls_provider::shared())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert([cert].into(), key)
            .unwrap()
    };
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(pem(include_bytes!(
            "../../../td-tls-provider/tests/fixtures/account-ca/ca.pem"
        )))
        .unwrap();
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5));
    // Far past what the sockets' buffers take unread.
    let large: u64 = 64 << 20;
    const ANSWER: usize = 300_000;
    const HOLDS: Duration = Duration::from_secs(60);
    for (tls, holds) in [(false, true), (false, false), (true, true), (true, false)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = config().into();
        let (done, held) = std::sync::mpsc::channel::<()>();
        let (end, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut sealed;
            let mut stream: &mut dyn ReadWrite = if tls {
                let connection = rustls::ServerConnection::new(config).unwrap();
                sealed = rustls::StreamOwned::new(connection, socket);
                &mut sealed
            } else {
                &mut socket
            };
            read_head(&mut stream);
            write!(
                stream,
                "HTTP/1.1 100 Continue\r\n\r\n\
                 HTTP/1.1 413 Content Too Large\r\nContent-Length: {ANSWER}\r\n\r\n"
            )
            .unwrap();
            io::copy(&mut io::repeat(b'n').take(ANSWER as u64), &mut stream).unwrap();
            stream.flush().unwrap();
            if holds {
                let _ = held.recv_timeout(HOLDS);
            }
            end.send(()).unwrap();
        });
        let host = if tls {
            "https://localhost"
        } else {
            "http://localhost"
        };
        let target = at(host, port, "/up");
        let mut body = io::repeat(7).take(large);
        let response = client.send(
            Request {
                method: "POST",
                url: &target,
                fields: &[],
                body: Some(Payload::Reader(&mut body, Some(large))),
            },
            Timing {
                deadline: None,
                read: Some(2 * HOLDS),
                write: Some(2 * HOLDS),
            },
        );
        let response = response.unwrap_or_else(|error| panic!("{tls} {holds}: {error}"));
        assert_eq!(response.status, 413, "{tls} {holds}");
        // A connection closed on octets unread may lose the answer's end.
        if holds {
            let length = body_of(response).unwrap().len();
            assert_eq!(length, ANSWER, "{tls} {holds}");
        }
        // Heard while the origin held on, not once it or the write's own
        // bound had ended.
        let let_go = ended.try_recv().is_ok();
        assert!(!(holds && let_go), "{tls}: only once it let go");
        drop(done);
        if !let_go {
            ended.recv().unwrap();
        }
    }
}

trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

/// A 2xx before the body's end does not cut the body short: the origin
/// may be taking it still.
#[test]
fn an_early_success_does_not_end_the_body() {
    let length: usize = 24 << 20;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (end, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_head(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        std::thread::sleep(3 * SEND_LOOK);
        let taken = io::copy(&mut stream.take(length as u64), &mut io::sink());
        end.send(taken.unwrap()).unwrap();
    });
    let mut body = io::repeat(7).take(length as u64);
    let response = plain()
        .send(
            Request {
                method: "POST",
                url: &url(port, "/up"),
                fields: &[],
                body: Some(Payload::Reader(&mut body, Some(length as u64))),
            },
            Timing {
                deadline: soon(),
                read: None,
                write: Some(Duration::from_secs(5)),
            },
        )
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(body_of(response).unwrap(), b"ok");
    assert_eq!(ended.recv().unwrap(), length as u64);
}

/// A request that fails on a kept connection is not sent again: the
/// exchange fails, and the origin sees no further connection.
#[test]
fn nothing_is_sent_again_on_a_kept_connection() {
    let (port, worker) = keeping(2, |_, head| {
        if head.starts_with("GET /first ") {
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
                false,
            )
        } else {
            // Taken, and the connection closed with no answer.
            (Vec::new(), true)
        }
    });
    let client = pooled();
    body_of(client.get(&url(port, "/first").text(), soon()).unwrap()).unwrap();
    assert!(client.get(&url(port, "/second").text(), soon()).is_err());
    let (seen, more) = worker.join().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!more, "the request was sent again");
}

/// The resolver names the addresses connected to, for a name and for a
/// redirect's hop alike, and its refusal is the exchange's error, with
/// nothing connected; a kept connection asks it nothing.
#[test]
fn a_resolver_names_every_address_connected_to() {
    struct To {
        port: u16,
        asked: Mutex<Vec<String>>,
    }
    impl Resolve for To {
        fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
            self.asked.lock().unwrap().push(format!("{host}:{port}"));
            if host == "refused.example" {
                return Err(Error::Refused("a policy's reason".into()));
            }
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], self.port))])
        }
    }
    let (port, worker) = keeping(3, |_, head| {
        if head.starts_with("GET /hop ") {
            (
                answer(302, Some("http://other.example:81/there"), "").into_bytes(),
                false,
            )
        } else {
            (answer(200, None, "here").into_bytes(), false)
        }
    });
    let resolver = Arc::new(To {
        port,
        asked: Mutex::new(Vec::new()),
    });
    let client = pooled().with_resolver(Arc::clone(&resolver) as Arc<dyn Resolve>);
    let named = td_url::Url::parse("http://origin.example:80/hop").unwrap();
    let response = client
        .send_following(
            Request {
                method: "GET",
                url: &named,
                fields: &[],
                body: None,
            },
            Timing {
                deadline: soon(),
                ..Timing::default()
            },
            follow(1, true),
        )
        .unwrap();
    assert_eq!(body_of(response).unwrap(), b"here");
    // Kept: the same origin asks the resolver nothing.
    let again = td_url::Url::parse("http://other.example:81/again").unwrap();
    body_of(client.get(&again.text(), soon()).unwrap()).unwrap();
    assert!(matches!(
        client.get("http://refused.example/", soon()),
        Err(Error::Refused(why)) if why == "a policy's reason"
    ));
    let (seen, _) = worker.join().unwrap();
    assert!(seen[0].1.contains("host: origin.example\r\n"), "{seen:?}");
    assert!(seen[1].1.contains("host: other.example:81\r\n"), "{seen:?}");
    assert_eq!(
        *resolver.asked.lock().unwrap(),
        [
            "origin.example:80",
            "other.example:81",
            "refused.example:80"
        ]
    );
}

/// A Unix client sends every exchange over its socket to the origin
/// `http://localhost`, keeps the connection when pooling, refuses any
/// other origin before connecting, and refuses a socket that is not
/// private.
#[test]
fn a_unix_client_reaches_its_private_socket_alone() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let root = td_fs::TempDir::new("transport-unix").unwrap();
    let path = root.path().join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut heads = Vec::new();
        for _ in 0..2 {
            heads.push(String::from_utf8(read_head(&mut stream)).unwrap());
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nlocal")
                .unwrap();
        }
        // Nothing else connects.
        listener.set_nonblocking(true).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        (heads, listener.accept().is_err())
    });
    let socket = td_fs::SocketPath::new(&path).unwrap();
    let client = pooled().with_unix(socket);
    for target in ["http://localhost/a", "http://localhost:80/b"] {
        let response = client.get(target, soon()).unwrap();
        assert_eq!(body_of(response).unwrap(), b"local");
    }
    for refused in [
        "http://localhost.evil/",
        "https://localhost/",
        "http://localhost:81/",
    ] {
        assert!(
            matches!(client.get(refused, soon()), Err(Error::Url(_))),
            "{refused}"
        );
    }
    let (heads, alone) = server.join().unwrap();
    assert!(
        heads[0].starts_with("GET /a HTTP/1.1\r\nhost: localhost\r\n"),
        "{heads:?}"
    );
    assert!(heads[1].starts_with("GET /b HTTP/1.1\r\n"), "{heads:?}");
    assert!(alone);
    // A socket others may write to is not connected to.
    let open = root.path().join("open");
    let _listener = UnixListener::bind(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o666)).unwrap();
    let client = plain().with_unix(td_fs::SocketPath::new(&open).unwrap());
    assert!(matches!(
        client.get("http://localhost/", soon()),
        Err(Error::Connect(_))
    ));
}

/// TLS records already taken from the socket count: an origin whose
/// `close_notify` came with its answer, the socket left open, is not sent
/// the next request; a connection of its own is.
#[test]
fn a_tls_close_read_with_the_answer_is_not_kept() {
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
        let mut held = Vec::new();
        for _ in 0..2 {
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let connection = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            read_head(&mut stream);
            // The answer and the close in one write, the socket kept open.
            stream
                .conn
                .writer()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            stream.conn.send_close_notify();
            while stream.conn.wants_write() {
                stream.conn.write_tls(&mut stream.sock).unwrap();
            }
            held.push(stream);
        }
        held.len()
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
    let client = Client::new(with_roots(roots).unwrap(), Duration::from_secs(5)).with_pool();
    let target = format!("https://localhost:{port}/");
    for _ in 0..2 {
        let deadline = Some(Instant::now() + Duration::from_secs(3));
        let response = client.get(&target, deadline).unwrap();
        assert_eq!(body_of(response).unwrap(), b"ok");
    }
    assert_eq!(server.join().unwrap(), 2);
}

/// A client offering h2 offers it only on https straight to an origin:
/// through a proxy's tunnel, to plain http and over a Unix socket (whose
/// exchanges are plain http alone) it offers no ALPN and speaks HTTP/1.1,
/// with a server that would choose h2 if offered.
#[test]
fn h2_is_offered_on_direct_https_alone() {
    use super::h2::tests::{http1, roots, Server, Spoken, H2_FIRST};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let pool = Arc::new(h2::Pool::default());
    let offering = |client: Client| client.with_h2(Arc::clone(&pool), b"a");

    let server = Server::start(H2_FIRST, 1, |_, spoken| {
        let Spoken::Http1(tls) = spoken else {
            panic!("h2 offered through a proxy");
        };
        http1(tls, "tunnelled");
    });
    let (port, worker) = proxy(None);
    let through = td_url::Proxy::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let client = offering(Client::new(roots(), Duration::from_secs(5)).with_proxy(Some(through)));
    let response = client.get(&server.url("/"), soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"tunnelled");
    assert!(worker.join().unwrap().starts_with("CONNECT localhost:"));
    server.join();

    let origin = Origin::start(
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nplain".to_vec(),
        Duration::ZERO,
    );
    let response = offering(plain()).get(&origin.url("/"), soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"plain");
    assert!(origin.head().starts_with("GET / HTTP/1.1\r\n"));

    let root = td_fs::TempDir::new("transport-unix-h2").unwrap();
    let path = root.path().join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let local = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let head = String::from_utf8(read_head(&mut stream)).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nlocal")
            .unwrap();
        head
    });
    let client = offering(plain().with_unix(td_fs::SocketPath::new(&path).unwrap()));
    let response = client.get("http://localhost/", soon()).unwrap();
    assert_eq!(body_of(response).unwrap(), b"local");
    assert!(local.join().unwrap().starts_with("GET / HTTP/1.1\r\n"));
}

/// A peer that breaks the protocol and takes no more is said to have
/// broken it: the alert that waits to be sent does not hide that.
#[test]
fn a_broken_record_is_said_though_the_peer_takes_nothing() {
    struct Peer {
        takes: bool,
        said: &'static [u8],
    }
    impl Read for Peer {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            // The hello is out: nothing more is taken.
            self.takes = false;
            self.said.read(out)
        }
    }
    impl Write for Peer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            match self.takes {
                true => Ok(bytes.len()),
                false => Err(io::ErrorKind::BrokenPipe.into()),
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let peer = Peer {
        takes: true,
        said: b"HTTP/1.1 400 Bad Request\r\n\r\n",
    };
    let config = with_roots(rustls::RootCertStore::empty()).unwrap();
    let name = "example.org".try_into().unwrap();
    let connection = rustls::ClientConnection::new(config, name).unwrap();
    let mut tls = conn::tls_over(rustls::StreamOwned::new(connection, peer));
    let error = tls.read(&mut [0; 16]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
}
