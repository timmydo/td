use super::*;
use crate::{
    admission::{timers::NetworkLimits, DiskLimits, ViewMode, WorkLimits},
    config::{endpoint::Origin, listener::Kind},
    http_auth,
    https::{BoundListener, Https},
    ids::{AccountId, DeviceId},
    limits::Limits,
    ports::{Deadline, FlushProgress, Handshake, IoProgress, TlsTransport, Transport},
    smtp_receiving::Control,
    transport::TcpTransport,
};
use std::{
    net::{TcpListener, TcpStream},
    sync::{atomic::AtomicU64, Mutex},
    time::{Duration, Instant},
};
struct Now(Instant, AtomicU64);
fn since(start: Instant) -> Arc<Now> {
    Arc::new(Now(start, AtomicU64::new(0)))
}
fn now() -> Arc<Now> {
    since(Instant::now())
}
/// A clock that only a test moves, so that a loaded machine reaches no limit.
fn still() -> Arc<Now> {
    since(Instant::now() + Duration::from_secs(24 * 3600))
}
impl Clock for Now {
    fn sample(&self) -> Result<Time, Error> {
        Ok(Time {
            utc_ms: 1_800_000_000_000,
            monotonic: Tick(self.0.elapsed().as_millis() as u64 + self.1.load(Ordering::Relaxed)),
        })
    }
}
struct Stop<'a>(&'a Control);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}
fn wait(mut test: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(60);
    while !test() {
        assert!(Instant::now() < until, "HTTPS progress timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}
fn client(
    address: std::net::SocketAddr,
    lease: &GenerationLease<TlsPolicies>,
    clock: &Arc<Now>,
) -> TlsConnection<Box<[u8; TLS_WIRE_BYTES]>> {
    let pool = HandshakePool::new(1).unwrap();
    let (input, output) = buffers();
    let cap = Deadline::after(clock.sample().unwrap().monotonic, 20_000).unwrap();
    let absolute = Deadline::after(clock.sample().unwrap().monotonic, 3_600_000).unwrap();
    let reserved = TlsPolicies::reserve_session(
        lease.clone(),
        TlsPolicies::relay(lease).unwrap(),
        &pool,
        input,
        output,
    )
    .unwrap()
    .construct()
    .unwrap();
    let mut client = reserved
        .handoff(
            TcpTransport::from_stream(TcpStream::connect(address).unwrap()).unwrap(),
            &[],
            Arc::<Now>::clone(clock),
            absolute,
            cap,
        )
        .unwrap();
    wait(|| matches!(client.handshake(cap).unwrap(), Handshake::Complete(_)));
    client
}
fn send(client: &mut (impl Transport + ?Sized), request: &[u8]) {
    let mut sent = 0;
    wait(|| {
        if sent < request.len() {
            match client.write(&request[sent..]).unwrap() {
                IoProgress::Bytes(n) => sent += n,
                IoProgress::Pending => (),
                IoProgress::Closed => panic!("HTTPS closed before request"),
            }
            false
        } else {
            client.flush().unwrap() == FlushProgress::Complete
        }
    });
}
fn request(client: &mut impl Transport, request: &[u8]) -> String {
    send(client, request);
    head(client)
}
/// Reads through the end of a response head; an event stream's first event
/// may follow in the same read.
fn head(client: &mut impl Transport) -> String {
    let mut reply = Vec::new();
    let mut scratch = [0; 1024];
    wait(|| {
        match client.read(&mut scratch).unwrap() {
            IoProgress::Bytes(n) => reply.extend_from_slice(&scratch[..n]),
            IoProgress::Pending => (),
            IoProgress::Closed => panic!("HTTPS closed before response"),
        }
        reply.windows(4).any(|w| w == b"\r\n\r\n")
    });
    String::from_utf8(reply).unwrap()
}
fn basic_authorization(password: &[u8]) -> String {
    base64(&[b"private-user:".as_slice(), password].concat())
}
fn local_origin(address: std::net::SocketAddr) -> String {
    format!("https://localhost:{}", address.port())
}
/// The shared fixture configuration, served at this listener's address.
fn local_source(address: std::net::SocketAddr, origin_text: &str) -> String {
    source(false)
        .replace("https://localhost", origin_text)
        .replace("127.0.0.1:443", &address.to_string())
}
pub(crate) fn base64(bytes: &[u8]) -> String {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for group in bytes.chunks(3) {
        let bits = (u32::from(group[0]) << 16)
            | (u32::from(group.get(1).copied().unwrap_or(0)) << 8)
            | u32::from(group.get(2).copied().unwrap_or(0));
        out.push(char::from(alphabet[(bits >> 18) as usize]));
        out.push(char::from(alphabet[((bits >> 12) & 63) as usize]));
        out.push(if group.len() > 1 {
            char::from(alphabet[((bits >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if group.len() > 2 {
            char::from(alphabet[(bits & 63) as usize])
        } else {
            '='
        });
    }
    out
}
#[test]
fn https_enforces_auth_origin_framing_revocation_and_idle_deadlines() {
    let _serial = serial();
    let mut devices = TestCredentials::new(AccountId::from_bytes([0xaa; 16]));
    let (id, password) = devices
        .create(
            "client",
            1,
            &mut td_crypto::SystemEntropy::try_new().unwrap(),
        )
        .unwrap();
    let authorization = basic_authorization(password.expose());
    let mut incorrect = password.expose().to_vec();
    let last = incorrect.last_mut().unwrap();
    *last = if *last == b'0' { b'1' } else { b'0' };
    let incorrect = base64(&[b"private-user:".as_slice(), &incorrect].concat());
    let devices = Mutex::new(devices);
    struct Delayed<'a> {
        inner: &'a Mutex<TestCredentials>,
        armed: AtomicBool,
        entered: AtomicBool,
        released: AtomicBool,
        maintenance_busy: AtomicBool,
        maintained: AtomicBool,
        closed: AtomicBool,
    }
    impl http_auth::Authenticator for Delayed<'_> {
        fn maintain(&self) -> Result<(), Error> {
            assert_eq!(std::thread::current().name(), Some("https-auth"));
            if self.maintenance_busy.swap(false, Ordering::AcqRel) {
                return Err(Error::Busy);
            }
            self.maintained.store(true, Ordering::Release);
            Ok(())
        }
        fn close(&self) -> Result<(), Error> {
            assert_eq!(std::thread::current().name(), Some("https-auth"));
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
        fn authenticate(
            &self,
            username: &str,
            password: &[u8],
            deadline: Deadline,
        ) -> Result<Option<http_auth::Principal>, Error> {
            assert_eq!(std::thread::current().name(), Some("https-auth"));
            if self.armed.swap(false, Ordering::AcqRel) {
                self.entered.store(true, Ordering::Release);
                let until = Instant::now() + Duration::from_secs(5);
                while !self.released.load(Ordering::Acquire) {
                    if Instant::now() >= until {
                        return Err(Error::Deadline);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            http_auth::Authenticator::authenticate(self.inner, username, password, deadline)
        }
    }
    let authentication = Delayed {
        inner: &devices,
        armed: AtomicBool::new(false),
        entered: AtomicBool::new(false),
        released: AtomicBool::new(false),
        maintenance_busy: AtomicBool::new(true),
        maintained: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    };
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text);
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits {
        https_connections: 32,
        json_bytes: 256 * 1024,
        json_tokens: 4096,
        ..Limits::default()
    }
    .plan()
    .unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = still();
    let handshakes = HandshakePool::new(2).unwrap();
    let ready = AtomicBool::new(false);
    let (producer, log) = crate::application_log::Producer::new(
        Arc::new(crate::clock::RuntimeClock::new()),
        1,
        crate::observability::Severity::Info,
    )
    .unwrap();
    let control = Control::with_logging(producer);
    resolved
        .candidate()
        .with_graph(|records, graph| {
            let rows = records.view(graph).unwrap().listeners().unwrap();
            let row = (0..rows.len())
                .filter_map(|index| rows.listener(index).unwrap())
                .find(|row| row.kind == Kind::Https)
                .unwrap();
            let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
            let server = Https {
                backends: &[],
                listeners: &listeners,
                policies: &lease,
                handshakes: &handshakes,
                authentication: &authentication,
                origins: &[Origin::parse(&origin_text).unwrap()],
                mta_sts: &[],
                resources: &resource,
                timeouts: &timeouts,
                clock: clock.clone(),
                ready: &|| ready.store(true, Ordering::Release),
            };
            std::thread::scope(|scope| {
                use std::io::{Read, Write};
                let worker = scope.spawn(|| server.run(&control));
                let stop = Stop(&control);
                wait(|| {
                    assert!(
                        !worker.is_finished(),
                        "HTTPS worker stopped before readiness"
                    );
                    ready.load(Ordering::Acquire)
                });
                wait(|| authentication.maintained.load(Ordering::Acquire));
                // Idle TCP peers consume connection capacity but no handshake permit.
                let idle: Vec<_> = (0..31).map(|_| TcpStream::connect(address).unwrap()).collect();
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(handshakes.available(), 2);
                let mut excess = TcpStream::connect(address).unwrap();
                excess.set_nonblocking(true).unwrap();
                wait(|| match excess.read(&mut [0; 1]) {
                    Ok(0) => true,
                    Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                    Ok(_) => false,
                });
                for socket in &idle {
                    socket.set_nonblocking(true).unwrap();
                    assert_eq!(socket.peek(&mut [0; 1]).unwrap_err().kind(), io::ErrorKind::WouldBlock);
                }
                drop((idle, excess));
                std::thread::sleep(Duration::from_millis(50));
                // An admitted but incomplete TLS record must not monopolize the
                // bounded handshake pool or delay another connection's handshake.
                let mut stalled = TcpStream::connect(address).unwrap();
                stalled.write_all(&[22]).unwrap();
                wait(|| handshakes.available() == 1);
                let mut alongside = client(address, &lease, &clock);
                alongside.abort();
                clock.1.fetch_add(61_000, Ordering::Relaxed);
                wait(|| handshakes.available() == 2);
                stalled.set_nonblocking(true).unwrap();
                wait(|| match stalled.read(&mut [0]) {
                    Ok(0) => true,
                    Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                    _ => false,
                });
                drop(stalled);
                // One that is slow keeps its permit while others get through
                // with the free one.
                let mut slow = TcpStream::connect(address).unwrap();
                slow.write_all(&[22]).unwrap();
                wait(|| handshakes.available() == 1);
                clock.1.fetch_add(2_500, Ordering::Relaxed);
                for _ in 0..20 {
                    // The one before has its answer before its permit is back.
                    wait(|| handshakes.available() == 1);
                    client(address, &lease, &clock).abort();
                }
                slow.set_nonblocking(true).unwrap();
                let open = slow.read(&mut [0]);
                assert!(open.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
                drop(slow);
                wait(|| handshakes.available() == 2);
                // Two that hang keep both workers and permits only until another waits.
                let mut hanging = [(); 2].map(|()| {
                    let mut socket = TcpStream::connect(address).unwrap();
                    socket.write_all(&[22]).unwrap();
                    socket
                });
                wait(|| handshakes.available() == 0);
                clock.1.fetch_add(2_500, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(200));
                assert_eq!(handshakes.available(), 0);
                let mut third = client(address, &lease, &clock);
                third.abort();
                wait(|| hanging.iter_mut().any(|socket| {
                    socket.set_nonblocking(true).unwrap();
                    match socket.read(&mut [0]) {
                        Ok(read) => read == 0,
                        Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                    }
                }));
                drop(hanging);
                wait(|| handshakes.available() == 2);
                // A full shared pool delays ClientHello admission instead of closing TCP.
                let first = handshakes.reserve().unwrap();
                let second = handshakes.reserve().unwrap();
                let release = scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    drop((first, second));
                });
                let tls_before = crate::performance::snapshot(crate::performance::Phase::HttpTls).unwrap();
                let mut queued = client(address, &lease, &clock);
                // An answer shows that the handshake is counted.
                let refused = request(&mut queued, b"GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n");
                assert!(refused.starts_with("HTTP/1.1 421"), "{refused}");
                queued.abort();
                release.join().unwrap();
                let tls_after = crate::performance::snapshot(crate::performance::Phase::HttpTls).unwrap();
                assert!(tls_after.calls > tls_before.calls);
                assert!(tls_after.total_us > tls_before.total_us);
                assert_eq!(tls_after.failures, tls_before.failures);
                {
                    let mut plain = TcpStream::connect(address).unwrap();
                    plain
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    plain
                        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                        .unwrap();
                    let mut bytes = [0; 512];
                    match plain.read(&mut bytes) {
                        Ok(n) => assert!(!bytes[..n].starts_with(b"HTTP/")),
                        Err(error) => assert!(matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::ConnectionReset
                        )),
                    }
                    clock.1.fetch_add(11_000, Ordering::Relaxed);
                    plain.set_nonblocking(true).unwrap();
                    wait(|| match plain.read(&mut bytes) {
                        Ok(0) => true,
                        Ok(n) => {
                            assert!(!bytes[..n].starts_with(b"HTTP/"));
                            false
                        }
                        Err(error) => error.kind() != io::ErrorKind::WouldBlock,
                    });
                    // That waited for the rest of a long record. This one is whole.
                    plain = TcpStream::connect(address).unwrap();
                    plain.write_all(&[23, 3, 3, 0, 1, 0]).unwrap();
                    let refused = crate::observability::Kind::TlsFailed {
                        protocol: crate::observability::Protocol::Jmap,
                        peer: address.ip(),
                        reason: td_crypto::TlsError::Protocol,
                    };
                    wait(|| log.kinds().contains(&refused));
                }
                wait(|| crate::performance::snapshot(crate::performance::Phase::HttpTls)
                    .is_some_and(|sample| sample.failures > tls_after.failures));
                let host = format!("localhost:{}", address.port());
                // Refuse misdirected traffic even while credential publication holds the lock.
                let registry = devices.lock().unwrap();
                let mut wire = client(address, &lease, &clock);
                let head = "GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n";
                assert!(request(&mut wire, head.as_bytes()).starts_with("HTTP/1.1 421 "));
                wire.abort();
                drop(registry);
                std::thread::sleep(Duration::from_millis(20));
                // Retrying a busy registry charges this request only once.
                clock.1.fetch_add(2_000, Ordering::Relaxed);
                let registry = devices.lock().unwrap();
                authentication.armed.store(true, Ordering::Release);
                let reply = std::thread::scope(|waiting_scope| {
                    let waiting = waiting_scope.spawn(|| {
                        let mut wire = client(address, &lease, &clock);
                        let head = format!("GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic {authorization}\r\n\r\n");
                        request(&mut wire, head.as_bytes())
                    });
                    wait(|| authentication.entered.load(Ordering::Acquire));
                    // A blocked credential backend cannot stall handshakes or
                    // the reactor's origin refusal for another client.
                    let mut other = client(address, &lease, &clock);
                    assert!(request(&mut other, b"GET / HTTP/1.1\r\nHost: evil.test\r\n\r\n").starts_with("HTTP/1.1 421 "));
                    other.abort();
                    authentication.released.store(true, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(250));
                    drop(registry);
                    waiting.join().unwrap()
                });
                assert!(reply.starts_with("HTTP/1.1 404 "));
                std::thread::sleep(Duration::from_millis(20));
                // The late body arrives after the server has sent its refusal and close_notify.
                clock.1.fetch_add(2_000, Ordering::Relaxed);
                let mut post = client(address, &lease, &clock);
                let body = "x".repeat(32 * 1024);
                // Leave one byte outstanding so the peer is still draining when
                // this client sends close_notify. A complete frame releases its slot.
                let head = format!("POST /jmap HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic {authorization}\r\nContent-Length: {}\r\n\r\n", body.len() + 1);
                assert!(request(&mut post, head.as_bytes()).starts_with("HTTP/1.1 404 "));
                std::thread::sleep(Duration::from_millis(100));
                send(&mut post, body.as_bytes());
                wait(|| post.close().unwrap() == FlushProgress::Complete);
                wait(|| post.read(&mut [0; 32]).unwrap() == IoProgress::Closed);
                std::thread::sleep(Duration::from_millis(20));
                // Two unfinished bodies plus idle peers fill the cap. A trickle must not
                // renew the shared close/drain deadline when the fake clock advances.
                clock.1.fetch_add(2_000, Ordering::Relaxed);
                let mut silent = client(address, &lease, &clock);
                let mut trickle = client(address, &lease, &clock);
                let head = format!("POST /jmap HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic {authorization}\r\nContent-Length: 65536\r\n\r\n");
                assert!(request(&mut silent, head.as_bytes()).starts_with("HTTP/1.1 404 "));
                assert!(request(&mut trickle, head.as_bytes()).starts_with("HTTP/1.1 404 "));
                std::thread::sleep(Duration::from_millis(100));
                let idle: Vec<_> = (0..29).map(|_| TcpStream::connect(address).unwrap()).collect();
                std::thread::sleep(Duration::from_millis(100));
                let mut refused = TcpStream::connect(address).unwrap();
                refused.set_nonblocking(true).unwrap();
                wait(|| match refused.read(&mut [0; 1]) {
                    Ok(0) => true,
                    Err(error) => error.kind() == io::ErrorKind::ConnectionReset,
                    Ok(_) => false,
                });
                clock.1.fetch_add(4_000, Ordering::Relaxed);
                send(&mut trickle, b"x");
                std::thread::sleep(Duration::from_millis(50));
                clock.1.fetch_add(1_001, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(50));
                let mut released = client(address, &lease, &clock);
                released.abort();
                drop((silent, trickle, refused, post, idle));
                std::thread::sleep(Duration::from_millis(20));
                let oversized = "x".repeat(8192);
                let wrong_user = base64(b"wrong:password");
                let wrong_password = base64(b"private-user:bad-password");
                let cases = [
                    (
                        "/",
                        host.as_str(),
                        format!("Authorization: Basic {incorrect}\r\n"),
                        401,
                    ),
                    ("/", host.as_str(), String::new(), 401),
                    (
                        "/",
                        &host,
                        format!("Authorization: Basic {wrong_user}\r\n"),
                        401,
                    ),
                    (
                        "/",
                        &host,
                        format!("Authorization: Basic {wrong_password}\r\n"),
                        401,
                    ),
                    ("/", &host, format!("X: {oversized}\r\n"), 431),
                    ("/", "evil.test", String::new(), 421),
                    ("/", "localhost", String::new(), 421),
                    ("/", &host, "Origin: https://evil.test\r\n".into(), 403),
                    (
                        "/",
                        &host,
                        format!("Authorization: Basic {authorization}\r\n"),
                        404,
                    ),
                    (
                        "/",
                        &host,
                        format!(
                            "Origin: {origin_text}\r\nAuthorization: Basic {authorization}\r\n"
                        ),
                        404,
                    ),
                    (
                        "/.well-known/jmap",
                        &host,
                        format!("Authorization: Basic {authorization}\r\n"),
                        503,
                    ),
                    (
                        "/",
                        &host,
                        "Content-Length: 0\r\nTransfer-Encoding: chunked\r\n".into(),
                        400,
                    ),
                ];
                for (target, authority, fields, status) in cases {
                    clock.1.fetch_add(2_000, Ordering::Relaxed);
                    let head =
                        format!("GET {target} HTTP/1.1\r\nHost: {authority}\r\n{fields}\r\n");
                    let mut wire = client(address, &lease, &clock);
                    let reply = request(&mut wire, head.as_bytes());
                    assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
                    assert!(reply.contains("Connection: close\r\n"));
                    assert!(!reply.contains(&authorization));
                    if status == 401 {
                        assert!(reply.contains("WWW-Authenticate: Basic realm=\"td-mta\""));
                    }
                    wire.abort();
                    std::thread::sleep(Duration::from_millis(20));
                }
                devices.lock().unwrap().revoke(id, 2).unwrap();
                let mut wire = client(address, &lease, &clock);
                let head = format!(
                "GET / HTTP/1.1\r\nHost: {host}\r\nAuthorization: Basic {authorization}\r\n\r\n"
            );
                assert!(request(&mut wire, head.as_bytes()).starts_with("HTTP/1.1 401 "));
                wire.abort();
                std::thread::sleep(Duration::from_millis(20));
                let mut idle = client(address, &lease, &clock);
                let mut active = client(address, &lease, &clock);
                let head = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
                assert!(request(&mut active, head.as_bytes()).starts_with("HTTP/1.1 401 "));
                clock.1.fetch_add(31_000, Ordering::Relaxed);
                let mut scratch = [0; 1];
                wait(|| matches!(idle.read(&mut scratch), Err(_) | Ok(IoProgress::Closed)));
                let mut stopping = TcpStream::connect(address).unwrap();
                stopping.write_all(&[22]).unwrap();
                wait(|| handshakes.available() == 1);
                let stopping_at = std::time::Instant::now();
                drop(stop);
                assert!(worker.join().unwrap().is_ok());
                assert!(stopping_at.elapsed() < Duration::from_secs(2));
                drop(stopping);
                assert!(authentication.closed.load(Ordering::Acquire));
                assert_eq!(handshakes.available(), handshakes.capacity());
            });
        })
        .unwrap();
}

#[test]
fn stopped_upload_receipt_retires_after_expiry_or_shutdown() {
    for late in [false, true] {
        stopped_upload_receipt(Some(late));
    }
}
#[test]
fn uncertain_upload_closes_only_its_exchange_without_a_receipt() {
    stopped_upload_receipt(None);
}
fn stopped_upload_receipt(late: Option<bool>) {
    struct Late<'a>(&'a Now, Option<bool>);
    impl crate::https_upload::Backend for Late<'_> {
        fn account(&self) -> AccountId {
            AccountId::from_bytes([0xaa; 16])
        }
        fn receive(
            &self,
            request: crate::https_upload::Request<'_>,
            _: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_upload::Response, Error> {
            let Some(late) = self.1 else {
                return Ok(crate::https_upload::Response::uncertain());
            };
            if late {
                self.0
                     .1
                    .store(request.deadline.tick().0 + 1, Ordering::Relaxed);
            } else {
                control.stop();
            }
            Ok(crate::https_upload::Response::stopped_for_test())
        }
    }
    let _serial = serial();
    let account = AccountId::from_bytes([0xaa; 16]);
    let mut devices = TestCredentials::new(account);
    let (_, password) = devices
        .create("late", 1, &mut td_crypto::SystemEntropy::try_new().unwrap())
        .unwrap();
    let authorization = basic_authorization(password.expose());
    let devices = Mutex::new(devices);
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text);
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits::default().plan().unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = now();
    let late = Late(&clock, late);
    let ready = AtomicBool::new(false);
    let control = Control::default();
    let handshakes = HandshakePool::new(2).unwrap();
    resolved
        .candidate()
        .with_graph(|records, graph| {
            let rows = records.view(graph).unwrap().listeners().unwrap();
            let row = (0..rows.len())
                .filter_map(|i| rows.listener(i).unwrap())
                .find(|r| r.kind == Kind::Https)
                .unwrap();
            let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
            let server = Https {
                backends: &[&late],
                listeners: &listeners,
                policies: &lease,
                handshakes: &handshakes,
                authentication: &devices,
                origins: &[Origin::parse(&origin_text).unwrap()],
                mta_sts: &[],
                resources: &resource,
                timeouts: &timeouts,
                clock: clock.clone(),
                ready: &|| ready.store(true, Ordering::Release),
            };
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| server.run(&control));
                let _stop = Stop(&control);
                wait(|| ready.load(Ordering::Acquire));
                let mut wire = client(address, &lease, &clock);
                let mut account_bytes = [0; crate::wire::IdKind::WIRE_BYTES];
                let account_text = crate::wire::encode_id(account, &mut account_bytes).unwrap();
                let head = format!(
                    "POST /jmap/upload/{account_text} HTTP/1.1\r\n\
                Host: localhost:{}\r\n\
                Authorization: Basic {authorization}\r\n\
                Content-Length: 0\r\n\
                \r\n\
                ",
                    address.port()
                );
                send(&mut wire, head.as_bytes());
                if late.1.is_some() {
                    wait(|| worker.is_finished());
                }
                let mut bytes = [0; 4096];
                wait(|| match wire.read(&mut bytes) {
                    Ok(IoProgress::Pending) => false,
                    Ok(IoProgress::Bytes(_)) => panic!("expired exchange wrote a receipt"),
                    Ok(IoProgress::Closed) | Err(_) => true,
                });
                if late.1.is_none() {
                    assert!(!control.stop_requested());
                    assert!(!worker.is_finished());
                    let mut next = client(address, &lease, &clock);
                    send(&mut next, head.as_bytes());
                    wait(|| match next.read(&mut bytes) {
                        Ok(IoProgress::Pending) => false,
                        Ok(IoProgress::Bytes(_)) => panic!("uncertain upload wrote a receipt"),
                        Ok(IoProgress::Closed) | Err(_) => true,
                    });
                    assert!(!control.stop_requested());
                    control.stop();
                    worker.join().unwrap().unwrap();
                } else {
                    assert_eq!(worker.join().unwrap(), Err(Error::WriterStopped));
                }
            });
        })
        .unwrap();
}

#[test]
fn download_failures_release_shared_slot_and_shutdown_joins_streaming() {
    use crate::https_download::{Failure, Request};
    struct Script {
        mode: AtomicU64,
        entered: AtomicBool,
        release: AtomicBool,
    }
    impl crate::https_upload::Backend for Script {
        fn account(&self) -> AccountId {
            AccountId::from_bytes([0xaa; 16])
        }
        fn receive(
            &self,
            _: crate::https_upload::Request<'_>,
            _: &mut dyn Transport,
            _: &Control,
        ) -> Result<crate::https_upload::Response, Error> {
            Err(Error::Invalid)
        }
        fn api(
            &self,
            _: crate::https_api::Request<'_>,
            _: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_api::Completion, Failure> {
            self.entered.store(true, Ordering::Release);
            wait(|| control.stop_requested() || self.release.load(Ordering::Acquire));
            Err(Failure::Started(Error::Deadline))
        }
        fn download(
            &self,
            _: Request<'_>,
            transport: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_api::Completion, Failure> {
            match self.mode.load(Ordering::Acquire) {
                0 => Err(Failure::Before(Error::Corrupt)),
                1 => {
                    let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial";
                    let mut offset = 0;
                    wait(|| {
                        if offset < bytes.len() {
                            match transport.write(&bytes[offset..]).unwrap() {
                                IoProgress::Bytes(n) => offset += n,
                                IoProgress::Pending => (),
                                IoProgress::Closed => panic!("closed before scripted failure"),
                            }
                            false
                        } else {
                            transport.flush().unwrap() == FlushProgress::Complete
                        }
                    });
                    Err(Failure::Started(Error::Corrupt))
                }
                _ => {
                    self.entered.store(true, Ordering::Release);
                    wait(|| control.stop_requested() || self.release.load(Ordering::Acquire));
                    Err(Failure::Started(Error::Deadline))
                }
            }
        }
    }
    let _serial = serial();
    let account = AccountId::from_bytes([0xaa; 16]);
    let mut devices = TestCredentials::new(account);
    let (_, password) = devices
        .create("late", 1, &mut td_crypto::SystemEntropy::try_new().unwrap())
        .unwrap();
    let authorization = basic_authorization(password.expose());
    let devices = Mutex::new(devices);
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text);
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits {
        body_jobs: 1,
        ..Limits::default()
    }
    .plan()
    .unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = now();
    let late = Script {
        mode: AtomicU64::new(0),
        entered: AtomicBool::new(false),
        release: AtomicBool::new(false),
    };
    let ready = AtomicBool::new(false);
    let control = Control::default();
    let handshakes = HandshakePool::new(2).unwrap();
    resolved
        .candidate()
        .with_graph(|records, graph| {
            let rows = records.view(graph).unwrap().listeners().unwrap();
            let row = (0..rows.len())
                .filter_map(|i| rows.listener(i).unwrap())
                .find(|r| r.kind == Kind::Https)
                .unwrap();
            let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
            let server = Https {
                backends: &[&late],
                listeners: &listeners,
                policies: &lease,
                handshakes: &handshakes,
                authentication: &devices,
                origins: &[Origin::parse(&origin_text).unwrap()],
                mta_sts: &[],
                resources: &resource,
                timeouts: &timeouts,
                clock: clock.clone(),
                ready: &|| ready.store(true, Ordering::Release),
            };

            std::thread::scope(|scope| {
                let worker = scope.spawn(|| server.run(&control));
                let stop = Stop(&control);
                wait(|| ready.load(Ordering::Acquire));
                let account = format!("a{}", "aa".repeat(16));
                let get = format!(
                    "GET /jmap/download/{account}/b{}/a?type=text%2Fplain HTTP/1.1\r\n\
                     Host: localhost:{}\r\nAuthorization: Basic {authorization}\r\n\r\n",
                    "11".repeat(16),
                    address.port()
                );
                let mut first = client(address, &lease, &clock);
                send(&mut first, get.as_bytes());
                assert_eq!(upload_reply(&mut first).0, 503);
                first.abort();
                std::thread::sleep(Duration::from_millis(30));
                late.mode.store(1, Ordering::Release);
                let mut broken = client(address, &lease, &clock);
                send(&mut broken, get.as_bytes());
                let mut received = Vec::new();
                let mut bytes = [0; 1024];
                wait(|| match broken.read(&mut bytes) {
                    Ok(IoProgress::Bytes(n)) => {
                        received.extend_from_slice(&bytes[..n]);
                        false
                    }
                    Ok(IoProgress::Pending) => false,
                    Ok(IoProgress::Closed) | Err(_) => true,
                });
                assert_eq!(
                    received,
                    b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npartial"
                );
                std::thread::sleep(Duration::from_millis(30));
                late.mode.store(2, Ordering::Release);
                let mut blocked = client(address, &lease, &clock);
                send(&mut blocked, get.as_bytes());
                wait(|| late.entered.load(Ordering::Acquire));
                let busy_before = crate::performance::snapshot(crate::performance::Phase::HttpBodyBusy).unwrap();
                let mut upload = client(address, &lease, &clock);
                let post = format!(
                    "POST /jmap/upload/{account} HTTP/1.1\r\nHost: localhost:{}\r\n\
                     Authorization: Basic {authorization}\r\nContent-Length: 0\r\n\r\n",
                    address.port()
                );
                send(&mut upload, post.as_bytes());
                let refused = full_reply(&mut upload);
                assert_eq!(refused.0, 429);
                assert!(refused.1.lines().any(|line| line == "Retry-After: 1"));
                upload.abort();
                let api_head = format!(
                    "POST /jmap/api HTTP/1.1\r\nHost: localhost:{}\r\n\
                     Authorization: Basic {authorization}\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n",
                    address.port()
                );
                let mut api = client(address, &lease, &clock);
                send(&mut api, api_head.as_bytes());
                let refused = full_reply(&mut api);
                assert_eq!(refused.0, 429);
                assert!(refused.1.lines().any(|line| line == "Retry-After: 1"));
                assert!(refused.2.contains("maxConcurrentRequests"));
                api.abort();
                late.release.store(true, Ordering::Release);
                wait(|| matches!(blocked.read(&mut bytes), Ok(IoProgress::Closed) | Err(_)));
                std::thread::sleep(Duration::from_millis(30));
                clock.1.fetch_add(1_001, Ordering::Relaxed);
                late.entered.store(false, Ordering::Release);
                late.release.store(false, Ordering::Release);
                let mut api = client(address, &lease, &clock);
                send(&mut api, api_head.as_bytes());
                wait(|| late.entered.load(Ordering::Acquire));
                for request in [&get, &post, &api_head] {
                    let mut other = client(address, &lease, &clock);
                    send(&mut other, request.as_bytes());
                    let refused = full_reply(&mut other);
                    assert_eq!(refused.0, 429);
                    assert!(refused.1.lines().any(|line| line == "Retry-After: 1"));
                    other.abort();
                }
                let busy_after = crate::performance::snapshot(crate::performance::Phase::HttpBodyBusy).unwrap();
                assert_eq!(busy_after.calls - busy_before.calls, 5);
                assert_eq!(busy_after.busy - busy_before.busy, 5);
                assert_eq!(busy_after.total_us, 0);
                let mut abandoned = client(address, &lease, &clock);
                send(&mut abandoned, api_head.as_bytes());
                wait(|| crate::performance::snapshot(crate::performance::Phase::HttpBodyBusy)
                    .is_some_and(|sample| sample.calls == busy_after.calls + 1));
                // The decision is observable without consuming the refusal response.
                abandoned.abort();
                late.release.store(true, Ordering::Release);
                wait(|| matches!(api.read(&mut bytes), Ok(IoProgress::Closed) | Err(_)));
                std::thread::sleep(Duration::from_millis(30));
                late.mode.store(0, Ordering::Release);
                let mut again = client(address, &lease, &clock);
                send(&mut again, get.as_bytes());
                assert_eq!(upload_reply(&mut again).0, 503);
                again.abort();
                std::thread::sleep(Duration::from_millis(30));
                late.entered.store(false, Ordering::Release);
                late.release.store(false, Ordering::Release);
                late.mode.store(2, Ordering::Release);
                let mut shutdown = client(address, &lease, &clock);
                send(&mut shutdown, get.as_bytes());
                wait(|| late.entered.load(Ordering::Acquire));
                drop(stop);
                wait(|| worker.is_finished());
                assert!(worker.join().unwrap().is_ok());
                assert_eq!(handshakes.available(), handshakes.capacity());
            });
        })
        .unwrap();
}

struct TestCredentials {
    account: AccountId,
    credential: Option<crate::device_credentials::Credential>,
}
impl TestCredentials {
    fn new(account: AccountId) -> Self {
        Self {
            account,
            credential: None,
        }
    }
    fn create(
        &mut self,
        _: &str,
        _: u64,
        entropy: &mut impl td_crypto::Entropy,
    ) -> Result<(DeviceId, crate::device_credentials::DevicePassword), Error> {
        let (credential, password) = crate::device_credentials::generate(self.account, entropy)
            .map_err(|_| Error::Invalid)?;
        let id = credential.id;
        self.credential = Some(credential);
        Ok((id, password))
    }
    fn revoke(&mut self, id: DeviceId, _: u64) -> Result<(), Error> {
        if self.credential.as_ref().map(|c| c.id) != Some(id) {
            return Err(Error::NotFound);
        }
        self.credential = None;
        Ok(())
    }
}
impl http_auth::Authenticator for Mutex<TestCredentials> {
    fn authenticate(
        &self,
        username: &str,
        password: &[u8],
        _: Deadline,
    ) -> Result<Option<http_auth::Principal>, Error> {
        if username != "private-user" {
            return Ok(None);
        }
        let registry = self.try_lock().map_err(|_| Error::Busy)?;
        let Some(credential) = &registry.credential else {
            return Ok(None);
        };
        let Some(presented) = crate::device_credentials::Presented::parse(password) else {
            return Ok(None);
        };
        Ok((presented.id() == credential.id
            && presented
                .matches(registry.account, &credential.salt, &credential.verifier)
                .map_err(|_| Error::Invalid)?)
        .then_some(http_auth::Principal {
            account: registry.account,
            device: credential.id,
        }))
    }
}
fn upload_reply(client: &mut impl Transport) -> (u16, String) {
    let (status, _, body) = full_reply(client);
    (status, body)
}
fn full_reply(client: &mut impl Transport) -> (u16, String, String) {
    framed_reply(client, &mut Vec::new())
}
fn framed_reply(client: &mut impl Transport, bytes: &mut Vec<u8>) -> (u16, String, String) {
    let mut response_length = 0;
    let mut scratch = [0; 1024];
    wait(|| {
        match client.read(&mut scratch).unwrap() {
            IoProgress::Bytes(n) => bytes.extend_from_slice(&scratch[..n]),
            IoProgress::Pending => (),
            IoProgress::Closed => panic!("upload closed before complete response"),
        }
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            return false;
        };
        let head = std::str::from_utf8(&bytes[..end]).unwrap();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        response_length = end + 4 + length;
        bytes.len() >= response_length
    });
    let response = String::from_utf8(bytes.drain(..response_length).collect()).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    (
        head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        head.to_owned(),
        body.to_owned(),
    )
}

#[test]
fn account_and_allowed_origin_select_private_session_and_backend() {
    struct Accounts;
    impl http_auth::Authenticator for Accounts {
        fn authenticate(
            &self,
            username: &str,
            password: &[u8],
            _: Deadline,
        ) -> Result<Option<http_auth::Principal>, Error> {
            let account = match (username, password) {
                ("first", b"first-password") => AccountId::from_bytes([0xaa; 16]),
                ("second", b"second-password") => AccountId::from_bytes([0xbb; 16]),
                _ => return Ok(None),
            };
            Ok(Some(http_auth::Principal {
                account,
                device: DeviceId::from_bytes([7; 16]),
            }))
        }
    }
    struct Backend {
        account: AccountId,
        session: crate::jmap_session::Session,
        calls: AtomicU64,
        api_calls: AtomicU64,
    }
    struct Api<'a>(&'a Backend);
    impl crate::https_api::Worker for Api<'_> {
        fn api(
            &mut self,
            request: crate::https_api::Request<'_>,
            transport: &mut dyn Transport,
            _: &Control,
        ) -> Result<crate::https_api::Completion, crate::https_download::Failure> {
            assert_eq!(
                request.credentials.username(),
                if self.0.account == AccountId::from_bytes([0xaa; 16]) {
                    "first"
                } else {
                    "second"
                }
            );
            let state = self.0.session.state().unwrap();
            let body = format!("{{\"sessionState\":\"{state}\"}}");
            send(
                transport,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            self.0.api_calls.fetch_add(1, Ordering::Release);
            Ok(crate::https_api::Completion::closed())
        }
    }
    impl crate::https_upload::Backend for Backend {
        fn account(&self) -> AccountId {
            self.account
        }
        fn session(&self) -> Option<&crate::jmap_session::Session> {
            Some(&self.session)
        }
        fn api_worker(&self) -> Option<Box<dyn crate::https_api::Worker + '_>> {
            Some(Box::new(Api(self)))
        }
        fn receive(
            &self,
            request: crate::https_upload::Request<'_>,
            _: &mut dyn Transport,
            _: &Control,
        ) -> Result<crate::https_upload::Response, Error> {
            assert_eq!(request.account, self.account);
            assert_eq!(request.device, DeviceId::from_bytes([7; 16]));
            assert_eq!(
                request.credentials.username(),
                if self.account == AccountId::from_bytes([0xaa; 16]) {
                    "first"
                } else {
                    "second"
                }
            );
            self.calls.fetch_add(1, Ordering::Relaxed);
            crate::https_upload::Response::created(
                self.account,
                crate::ids::BlobId::from_bytes([8; 16]),
                0,
                "text/plain",
                false,
            )
        }
    }
    let _serial = serial();
    let material = Material::with_names(&["localhost", "alias.test"]);
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let alias_text = format!("https://alias.test:{}", address.port());
    let source = source(false)
        .replace(
            "[server]",
            &format!("[server]\njmap_origin_aliases = \"{alias_text}\""),
        )
        .replace("https://localhost", &origin_text)
        .replace("127.0.0.1:443", &address.to_string());
    let lease = material.published(&source);
    let alias_lease = material.published(&source.replace(
        "[relay]\nhost = \"localhost\"",
        "[relay]\nhost = \"alias.test\"",
    ));
    let resolved = resolved(&source);
    let resource = Limits {
        body_jobs: 1,
        ..Limits::default()
    }
    .plan()
    .unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = now();
    let ready = AtomicBool::new(false);
    let control = Control::default();
    let handshakes = HandshakePool::new(2).unwrap();
    let make = |id, username, origin: &str| Backend {
        account: id,
        session: crate::jmap_session::Session::mail_submission(
            Origin::parse(origin).unwrap(),
            crate::config::identities::AccountView {
                id,
                username,
                name: username,
            },
            &resource,
            crate::jmap_session::Concurrency {
                uploads: 1,
                requests: resource.https_body_workers(),
            },
        )
        .unwrap(),
        calls: AtomicU64::new(0),
        api_calls: AtomicU64::new(0),
    };
    let first = make(AccountId::from_bytes([0xaa; 16]), "first", &origin_text);
    let first_alias = make(AccountId::from_bytes([0xaa; 16]), "first", &alias_text);
    let second = make(AccountId::from_bytes([0xbb; 16]), "second", &origin_text);
    let second_alias = make(AccountId::from_bytes([0xbb; 16]), "second", &alias_text);
    resolved.candidate().with_graph(|records, graph| {
        let rows = records.view(graph).unwrap().listeners().unwrap();
        let row = (0..rows.len()).filter_map(|i| rows.listener(i).unwrap()).find(|r| r.kind == Kind::Https).unwrap();
        let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
        let server = Https { backends: &[&first, &second, &first_alias, &second_alias], listeners: &listeners, policies: &lease,
            handshakes: &handshakes, authentication: &Accounts, origins: &[Origin::parse(&origin_text).unwrap(), Origin::parse(&alias_text).unwrap()], mta_sts: &[],
            resources: &resource, timeouts: &timeouts, clock: clock.clone(), ready: &|| ready.store(true, Ordering::Release) };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| server.run(&control));
            let stop = Stop(&control);
            wait(|| ready.load(Ordering::Acquire));
            // Two pipelined discovery requests must select authority afresh,
            // even when account and allowed origin change on the same TLS connection.
            let request = |path: &str, username: &str, password: &str, host: &str| {
                let authorization = base64(format!("{username}:{password}").as_bytes());
                format!("GET {path} HTTP/1.1\r\nHost: {host}:{}\r\nAuthorization: Basic {authorization}\r\n\r\n", address.port())
            };
            let discovery = |username: &str, password: &str, host: &str| {
                request("/.well-known/jmap", username, password, host)
            };
            let mut peer = client(address, &lease, &clock);
            let pipeline = discovery("first", "first-password", "localhost")
                + &discovery("second", "second-password", "alias.test");
            send(&mut peer, pipeline.as_bytes());
            let mut buffered = Vec::new();
            for expected in [&first.session, &second_alias.session] {
                let (status, head, body) = framed_reply(&mut peer, &mut buffered);
                assert_eq!(status, 200);
                assert!(head.contains("Connection: keep-alive"));
                assert_eq!(body.as_bytes(), expected.bytes());
            }
            send(&mut peer, discovery("first", "wrong-password", "localhost").as_bytes());
            let (status, head, _) = framed_reply(&mut peer, &mut buffered);
            assert_eq!(status, 401);
            assert!(head.contains("Connection: close"));
            drop(peer);
            // Successful authentication refunds per-peer admission; the request
            // count still retires this connection after its thirty-second response.
            let mut peer = client(address, &lease, &clock);
            for index in 1..=32 {
                clock.1.fetch_add(1_000, Ordering::Relaxed);
                send(&mut peer, discovery("first", "first-password", "localhost").as_bytes());
                let (status, head, _) = full_reply(&mut peer);
                assert_eq!(status, 200);
                assert!(head.contains(if index == 32 { "Connection: close" } else { "Connection: keep-alive" }));
            }
            wait(|| matches!(peer.read(&mut [0]), Ok(IoProgress::Closed) | Err(_)));
            drop(peer);
            let mut peer = client(address, &lease, &clock);
            send(&mut peer, discovery("first", "first-password", "localhost").as_bytes());
            assert_eq!(full_reply(&mut peer).0, 200);
            std::thread::sleep(Duration::from_millis(50));
            clock.1.fetch_add(5_001, Ordering::Relaxed);
            wait(|| matches!(peer.read(&mut [0]), Ok(IoProgress::Closed) | Err(_)));
            drop(peer);
            for (username, password, host, client_lease, expected) in [
                ("first", "first-password", "localhost", &lease, &first),
                ("first", "first-password", "alias.test", &alias_lease, &first_alias),
                ("first", "first-password", "localhost", &lease, &first),
                ("second", "second-password", "alias.test", &alias_lease, &second_alias),
                ("first", "first-password", "alias.test", &alias_lease, &first_alias),
            ] {
                let before = expected.api_calls.load(Ordering::Acquire);
                let authorization = base64(format!("{username}:{password}").as_bytes());
                let mut peer = client(address, client_lease, &clock);
                send(&mut peer, format!("POST /jmap/api HTTP/1.1\r\nHost: {host}:{}\r\nAuthorization: Basic {authorization}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}", address.port()).as_bytes());
                let (status, _, body) = full_reply(&mut peer);
                assert_eq!(status, 200);
                let value = td_json::parse(&body).unwrap();
                assert_eq!(value["sessionState"].as_str(), Some(expected.session.state().unwrap()));
                wait(|| expected.api_calls.load(Ordering::Acquire) == before + 1);
            }
            for (origin, host, client_lease, offset) in [(&origin_text, "localhost", &lease, 0), (&alias_text, "alias.test", &alias_lease, 1)] {
            for (username, password, own, other) in [
                ("first", "first-password", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "abbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                ("second", "second-password", "abbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            ] {
                std::thread::sleep(Duration::from_millis(250));
                let authorization = base64(format!("{username}:{password}").as_bytes());
                let mut peer = client(address, client_lease, &clock);
                send(&mut peer, format!("GET /.well-known/jmap HTTP/1.1\r\nHost: {host}:{}\r\nAuthorization: Basic {authorization}\r\n\r\n", address.port()).as_bytes());
                let (status, _, body) = full_reply(&mut peer);
                assert_eq!(status, 200);
                let value = td_json::parse(&body).unwrap();
                assert_eq!(value["apiUrl"].as_str(), Some(format!("{origin}/jmap/api").as_str()));
                let expected = match (username, offset) {
                    ("first", 0) => &first.session,
                    ("first", _) => &first_alias.session,
                    (_, 0) => &second.session,
                    (_, _) => &second_alias.session,
                };
                assert_eq!(value["state"].as_str(), Some(expected.state().unwrap()));
                assert!(body.contains(own), "{body}");
                assert!(!body.contains(other), "{body}");
                drop(peer);
                for (target, expected) in [(other, 404), (own, 200)] {
                    std::thread::sleep(Duration::from_millis(250));
                    let mut peer = client(address, client_lease, &clock);
                    send(&mut peer, format!("POST /jmap/upload/{target} HTTP/1.1\r\nHost: {host}:{}\r\nAuthorization: Basic {authorization}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\n\r\n", address.port()).as_bytes());
                    assert_eq!(full_reply(&mut peer).0, expected);
                }
            }
            }
            let mut event_client = client(address, &lease, &clock);
            let event_request = request("/jmap/events?types=Mailbox&closeafter=state&ping=0", "first", "first-password", "localhost");
            send(&mut event_client, event_request.as_bytes());
            assert_eq!(full_reply(&mut event_client).0, 503);
            assert_ne!(first.session.state().unwrap(), first_alias.session.state().unwrap());
            for (host, origin, expected) in [("unlisted.test", &origin_text, 421), ("alias.test", &origin_text, 403), ("localhost", &alias_text, 403)] {
                std::thread::sleep(Duration::from_millis(250));
                let mut peer = client(address, &lease, &clock);
                let authorization = base64(b"first:first-password");
                send(&mut peer, format!("GET /.well-known/jmap HTTP/1.1\r\nHost: {host}:{}\r\nOrigin: {origin}\r\nAuthorization: Basic {authorization}\r\n\r\n", address.port()).as_bytes());
                assert_eq!(full_reply(&mut peer).0, expected);
            }
            assert_eq!(first_alias.calls.load(Ordering::Relaxed), 1);
            assert_eq!(second_alias.calls.load(Ordering::Relaxed), 1);
            assert_eq!(first.calls.load(Ordering::Relaxed), 1);
            assert_eq!(second.calls.load(Ordering::Relaxed), 1);
            drop(stop);
            worker.join().unwrap().unwrap();
        });
    }).unwrap();
}

#[test]
fn a_policy_is_served_to_everybody_under_its_own_name_and_path_only() {
    use crate::{config::policy::Mode, mta_sts::Policy};
    struct Nobody;
    impl http_auth::Authenticator for Nobody {
        fn authenticate(
            &self,
            _: &str,
            _: &[u8],
            _: Deadline,
        ) -> Result<Option<http_auth::Principal>, Error> {
            Ok(None)
        }
    }
    let _serial = serial();
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text);
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits::default().plan().unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = now();
    let handshakes = HandshakePool::new(2).unwrap();
    let budget = td_alloc::Budget::new(1 << 20).unwrap();
    let policy =
        |domain, mode, age| Policy::new(&budget, domain, mode, "mx.example.test", age).unwrap();
    let policies = [
        policy("one.test", Mode::Testing, 86400),
        policy("two.test", Mode::Enforce, 60),
    ];
    let ready = AtomicBool::new(false);
    let control = Control::default();
    resolved
        .candidate()
        .with_graph(|records, graph| {
            let rows = records.view(graph).unwrap().listeners().unwrap();
            let row = (0..rows.len())
                .filter_map(|index| rows.listener(index).unwrap())
                .find(|row| row.kind == Kind::Https)
                .unwrap();
            let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
            let server = Https {
                backends: &[],
                listeners: &listeners,
                policies: &lease,
                handshakes: &handshakes,
                authentication: &Nobody,
                origins: &[Origin::parse(&origin_text).unwrap()],
                mta_sts: &policies,
                resources: &resource,
                timeouts: &timeouts,
                clock: clock.clone(),
                ready: &|| ready.store(true, Ordering::Release),
            };
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| server.run(&control));
                let stop = Stop(&control);
                wait(|| ready.load(Ordering::Acquire));
                let ask = |line: &str, host: &str, more: &str| {
                    let mut peer = client(address, &lease, &clock);
                    let head = format!("{line} HTTP/1.1\r\nHost: {host}\r\n{more}\r\n");
                    send(&mut peer, head.as_bytes());
                    full_reply(&mut peer)
                };
                let get = "GET /.well-known/mta-sts.txt";
                for host in ["mta-sts.one.test", "MTA-STS.one.test:443"] {
                    let (status, head, body) = ask(get, host, "");
                    assert_eq!(status, 200);
                    let plain = "Content-Type: text/plain";
                    assert!(head.lines().any(|line| line == plain), "{head}");
                    assert_eq!(
                        body,
                        "version: STSv1\nmode: testing\nmx: mx.example.test\nmax_age: 86400\n"
                    );
                }
                let (status, _, body) = ask(get, "mta-sts.two.test", "");
                assert_eq!((status, body.as_str()), (200, policies[1].body.as_str()));
                assert!(body.contains("\nmode: enforce\n"));
                let here = format!("localhost:{}", address.port());
                let whole =
                    |scheme| format!("GET {scheme}://mta-sts.one.test/.well-known/mta-sts.txt");
                for (line, host, more, expected) in [
                    // No other host, and not the one of td-mail.
                    (get, "mta-sts.three.test", "", 421),
                    (get, "one.test", "", 421),
                    (get, "mta-sts.one.test:444", "", 421),
                    (get, here.as_str(), "", 401),
                    // A whole address in the request, whose scheme has no case.
                    (whole("HTTPS").as_str(), "mta-sts.one.test", "", 200),
                    (whole("http").as_str(), "mta-sts.one.test", "", 421),
                    // No other path or method.
                    ("GET /", "mta-sts.one.test", "", 404),
                    (
                        "GET /.well-known/mta-sts.txt?a",
                        "mta-sts.one.test",
                        "",
                        404,
                    ),
                    ("GET /.well-known/jmap", "mta-sts.one.test", "", 404),
                    (
                        "POST /jmap/api",
                        "mta-sts.one.test",
                        "Content-Length: 0\r\n",
                        404,
                    ),
                    (
                        "POST /.well-known/mta-sts.txt",
                        "mta-sts.one.test",
                        "Content-Length: 0\r\n",
                        405,
                    ),
                ] {
                    let (status, head, body) = ask(line, host, more);
                    assert_eq!(status, expected, "{line} {host}");
                    assert_eq!(body.is_empty(), status != 200, "{line} {host}");
                    let allowed = head.lines().any(|line| line == "Allow: GET");
                    assert_eq!(allowed, status == 405, "{head}");
                }
                drop(stop);
                worker.join().unwrap().unwrap();
            });
        })
        .unwrap();
}

#[test]
fn two_body_workers_keep_other_permits_when_an_exchange_fails() {
    exercise_body_pool(1);
}

#[test]
fn two_downloads_leave_api_capacity_after_an_exchange_fails() {
    exercise_body_pool(2);
}

fn exercise_body_pool(transfers: u64) {
    use crate::https_download::Failure;
    struct Parallel {
        entered: AtomicU64,
        release: AtomicBool,
        fail_next: AtomicBool,
    }
    impl Parallel {
        fn exchange(
            &self,
            transport: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_api::Completion, Failure> {
            if self.fail_next.swap(false, Ordering::AcqRel) {
                return Err(Failure::Before(Error::Corrupt));
            }
            self.entered.fetch_add(1, Ordering::AcqRel);
            wait(|| control.stop_requested() || self.release.load(Ordering::Acquire));
            if control.stop_requested() {
                return Err(Failure::Started(Error::Deadline));
            }
            let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            let mut offset = 0;
            wait(|| {
                if offset < bytes.len() {
                    match transport.write(&bytes[offset..]).unwrap() {
                        IoProgress::Bytes(n) => offset += n,
                        IoProgress::Pending => (),
                        IoProgress::Closed => panic!("closed before test response"),
                    }
                    false
                } else {
                    transport.flush().unwrap() == FlushProgress::Complete
                }
            });
            Ok(crate::https_api::Completion::closed())
        }
    }
    impl crate::https_upload::Backend for Parallel {
        fn account(&self) -> AccountId {
            AccountId::from_bytes([0xaa; 16])
        }
        fn receive(
            &self,
            _: crate::https_upload::Request<'_>,
            _: &mut dyn Transport,
            _: &Control,
        ) -> Result<crate::https_upload::Response, Error> {
            Err(Error::Invalid)
        }
        fn download(
            &self,
            _: crate::https_download::Request<'_>,
            transport: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_api::Completion, Failure> {
            self.exchange(transport, control)
        }
        fn api(
            &self,
            _: crate::https_api::Request<'_>,
            transport: &mut dyn Transport,
            control: &Control,
        ) -> Result<crate::https_api::Completion, Failure> {
            self.exchange(transport, control)
        }
    }
    let _serial = serial();
    let mut devices = TestCredentials::new(AccountId::from_bytes([0xaa; 16]));
    let (_, password) = devices
        .create(
            "parallel",
            1,
            &mut td_crypto::SystemEntropy::try_new().unwrap(),
        )
        .unwrap();
    let authorization = basic_authorization(password.expose());
    let devices = Mutex::new(devices);
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text);
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits {
        body_jobs: transfers as usize + 1,
        storage_views: 2 * (transfers as usize + 1),
        ..Limits::default()
    }
    .plan()
    .unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    let clock = now();
    let backend = Parallel {
        entered: AtomicU64::new(0),
        release: AtomicBool::new(false),
        fail_next: AtomicBool::new(false),
    };
    let ready = AtomicBool::new(false);
    let control = Control::default();
    let handshakes = HandshakePool::new(2).unwrap();
    resolved.candidate().with_graph(|records, graph| {
        let rows = records.view(graph).unwrap().listeners().unwrap();
        let row = (0..rows.len()).filter_map(|i| rows.listener(i).unwrap()).find(|r| r.kind == Kind::Https).unwrap();
        let listeners = [BoundListener::new(socket, row, &lease).unwrap()];
        let server = Https {
            backends: &[&backend], listeners: &listeners, policies: &lease,
            handshakes: &handshakes, authentication: &devices,
            origins: &[Origin::parse(&origin_text).unwrap()], mta_sts: &[], resources: &resource,
            timeouts: &timeouts, clock: clock.clone(), ready: &|| ready.store(true, Ordering::Release),
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| server.run(&control));
            let stop = Stop(&control);
            wait(|| ready.load(Ordering::Acquire));
            let account = format!("a{}", "aa".repeat(16));
            let get = format!("GET /jmap/download/{account}/b{}/a?type=text%2Fplain HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Basic {authorization}\r\n\r\n", "11".repeat(16), address.port());
            let api = format!("POST /jmap/api HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Basic {authorization}\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n", address.port());
            let mut downloads = Vec::new();
            for count in 1..=transfers {
                let mut download = client(address, &lease, &clock);
                send(&mut download, get.as_bytes());
                wait(|| backend.entered.load(Ordering::Acquire) == count);
                downloads.push(download);
            }
            let mut excess_transfer = client(address, &lease, &clock);
            send(&mut excess_transfer, get.as_bytes());
            assert_eq!(full_reply(&mut excess_transfer).0, 429);
            excess_transfer.abort();
            backend.fail_next.store(true, Ordering::Release);
            let mut failed = client(address, &lease, &clock);
            send(&mut failed, api.as_bytes());
            assert_eq!(full_reply(&mut failed).0, 503);
            let mut scratch = [0; 1024];
            wait(|| matches!(failed.read(&mut scratch), Ok(IoProgress::Closed) | Err(_)));
            let mut second = client(address, &lease, &clock);
            send(&mut second, api.as_bytes());
            wait(|| backend.entered.load(Ordering::Acquire) == transfers + 1);
            let mut full = client(address, &lease, &clock);
            send(&mut full, api.as_bytes());
            assert_eq!(full_reply(&mut full).0, 429);
            full.abort();
            backend.release.store(true, Ordering::Release);
            for download in &mut downloads {
                assert_eq!(full_reply(download).0, 200);
            }
            assert_eq!(full_reply(&mut second).0, 200);
            for connection in downloads.iter_mut().chain(std::iter::once(&mut second)) {
                wait(|| matches!(connection.read(&mut scratch), Ok(IoProgress::Closed) | Err(_)));
            }
            let mut again = client(address, &lease, &clock);
            send(&mut again, get.as_bytes());
            assert_eq!(full_reply(&mut again).0, 200);
            assert_eq!(backend.entered.load(Ordering::Acquire), transfers + 2);
            wait(|| matches!(again.read(&mut scratch), Ok(IoProgress::Closed) | Err(_)));
            drop(stop);
            worker.join().unwrap().unwrap();
        });
    }).unwrap();
}

#[test]
fn event_streams_at_their_cap_leave_ordinary_requests_admitted() {
    push_budget(true);
}

#[test]
fn ordinary_connections_at_their_cap_leave_push_admitted() {
    push_budget(false);
}

/// Five ordinary admissions and three stream slots, served to two peers:
/// IPv4 and IPv6 loopback, each limited to four connections (one fewer than
/// the ordinary budget). Every refusal below is a budget's own 429.
fn push_budget(streams_first: bool) {
    struct Pushing<'a>(&'a Mutex<TestCredentials>);
    impl http_auth::Authenticator for Pushing<'_> {
        fn observe_events(
            &self,
            principal: http_auth::Principal,
            _: http_auth::EventCredential<&[u8]>,
            _: Deadline,
        ) -> Result<http_auth::EventObservation, Error> {
            Ok(http_auth::EventObservation {
                identity: crate::ports::ViewIdentity {
                    account: principal.account,
                    epoch: crate::ids::StoreEpoch::from_bytes([2; 16]),
                    committed_sequence: crate::format::Sequence::from_u64(3),
                    history_floor: crate::format::Sequence::default(),
                },
                credential_stamp: [5; 32],
            })
        }
        fn authenticate(
            &self,
            username: &str,
            password: &[u8],
            deadline: Deadline,
        ) -> Result<Option<http_auth::Principal>, Error> {
            http_auth::Authenticator::authenticate(self.0, username, password, deadline)
        }
    }
    struct Backend(crate::jmap_session::Session);
    impl crate::https_upload::Backend for Backend {
        fn account(&self) -> AccountId {
            AccountId::from_bytes([0xaa; 16])
        }
        fn session(&self) -> Option<&crate::jmap_session::Session> {
            Some(&self.0)
        }
        fn event_snapshot(
            &self,
            identity: crate::ports::ViewIdentity,
        ) -> Result<crate::jmap_events::Snapshot, Error> {
            crate::jmap_events::Snapshot::mail(identity, false, None)
        }
        fn receive(
            &self,
            _: crate::https_upload::Request<'_>,
            _: &mut dyn Transport,
            _: &Control,
        ) -> Result<crate::https_upload::Response, Error> {
            Err(Error::Invalid)
        }
    }
    let _serial = serial();
    let mut devices = TestCredentials::new(AccountId::from_bytes([0xaa; 16]));
    let (_, password) = devices
        .create("push", 1, &mut td_crypto::SystemEntropy::try_new().unwrap())
        .unwrap();
    let authorization = basic_authorization(password.expose());
    let devices = Mutex::new(devices);
    let authentication = Pushing(&devices);
    let material = Material::new();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    // Every HTTPS listener shares the origin's port.
    let socket6 = TcpListener::bind(("::1", address.port())).unwrap();
    let address6 = socket6.local_addr().unwrap();
    let origin_text = local_origin(address);
    let source = local_source(address, &origin_text)
        + &format!("[listener \"https6\"]\nkind = \"https\"\nbind = \"{address6}\"\ncertificate = \"public\"\n");
    let lease = material.published(&source);
    let resolved = resolved(&source);
    let resource = Limits {
        https_connections: 5,
        event_streams: 3,
        ..Limits::default()
    }
    .plan()
    .unwrap();
    let admission = DiskLimits::default()
        .plan(&resource, WorkLimits::default(), ViewMode::OnlineBackground)
        .unwrap();
    let timeouts = NetworkLimits::default().plan(&admission).unwrap();
    // The connections that hold a budget are idle, and an idle one is closed
    // after five seconds.
    let clock = still();
    let backend = Backend(
        crate::jmap_session::Session::mail_submission(
            Origin::parse(&origin_text).unwrap(),
            crate::config::identities::AccountView {
                id: AccountId::from_bytes([0xaa; 16]),
                username: "private-user",
                name: "private-user",
            },
            &resource,
            crate::jmap_session::Concurrency {
                uploads: 1,
                requests: resource.https_body_workers(),
            },
        )
        .unwrap(),
    );
    let ready = AtomicBool::new(false);
    let control = Control::default();
    let handshakes = HandshakePool::new(2).unwrap();
    resolved.candidate().with_graph(|records, graph| {
        let rows = records.view(graph).unwrap().listeners().unwrap();
        let row = |bind| (0..rows.len()).filter_map(|i| rows.listener(i).unwrap()).find(|r| r.kind == Kind::Https && r.bind.tcp() == Some(bind)).unwrap();
        let listeners = [
            BoundListener::new(socket, row(address), &lease).unwrap(),
            BoundListener::new(socket6, row(address6), &lease).unwrap(),
        ];
        let server = Https {
            backends: &[&backend], listeners: &listeners, policies: &lease,
            handshakes: &handshakes, authentication: &authentication,
            origins: &[Origin::parse(&origin_text).unwrap()], mta_sts: &[], resources: &resource,
            timeouts: &timeouts, clock: clock.clone(), ready: &|| ready.store(true, Ordering::Release),
        };
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| server.run(&control));
            let stop = Stop(&control);
            wait(|| ready.load(Ordering::Acquire));
            let get = |path: &str| format!("GET {path} HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Basic {authorization}\r\n\r\n", address.port());
            let events = get("/jmap/events?types=Mailbox&closeafter=no&ping=0");
            let discovery = get("/.well-known/jmap");
            let open_stream = |at| {
                let mut stream = client(at, &lease, &clock);
                let head = request(&mut stream, events.as_bytes());
                assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
                assert!(head.contains("text/event-stream"), "{head}");
                stream
            };
            let ordinary = |at| {
                let mut peer = client(at, &lease, &clock);
                send(&mut peer, discovery.as_bytes());
                let (status, head, _) = full_reply(&mut peer);
                (peer, status, head)
            };
            let admitted = |at| {
                let (peer, status, head) = ordinary(at);
                assert_eq!(status, 200);
                assert!(head.contains("Connection: keep-alive"));
                peer
            };
            let served = |peer: &mut _| {
                send(peer, discovery.as_bytes());
                assert_eq!(full_reply(peer).0, 200);
            };
            if streams_first {
                let _streams = [(); 3].map(|()| open_stream(address));
                // Every ordinary admission is still available beside them.
                let mut first = admitted(address);
                let mut others = [(); 4].map(|()| admitted(address6));
                // A fourth stream meets its own budget on a keep-alive connection.
                let [rest @ .., last] = &mut others;
                send(last, events.as_bytes());
                let (status, head, _) = full_reply(last);
                assert_eq!(status, 429);
                assert!(head.contains("Retry-After: 1"));
                served(&mut first);
                for peer in rest {
                    served(peer);
                }
            } else {
                let mut held = [(); 4].map(|()| admitted(address));
                let mut promoted = admitted(address6);
                // Every ordinary admission is held; the keep-alive connection
                // still becomes a stream and hands its admission back.
                let head = request(&mut promoted, events.as_bytes());
                assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
                assert!(head.contains("text/event-stream"), "{head}");
                let mut released = admitted(address6);
                let _stream = open_stream(address6);
                let (_, status, head) = ordinary(address6);
                assert_eq!(status, 429);
                assert!(head.contains("Retry-After: 1"));
                served(&mut released);
                for peer in &mut held {
                    served(peer);
                }
            }
            drop(stop);
            worker.join().unwrap().unwrap();
        });
    }).unwrap();
}
