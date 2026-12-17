//! Fixed propagation delay for the encrypted loopback stream.
use super::*;
use std::net::Shutdown;
use std::sync::atomic::{AtomicU64, AtomicUsize};

#[derive(Default)]
pub(super) struct Traffic {
    connections: AtomicUsize,
    sent: AtomicU64,
    received: AtomicU64,
}

impl Traffic {
    pub(super) fn report(&self, elapsed: Duration) {
        let connections = self.connections.load(Ordering::Relaxed);
        let sent = self.sent.load(Ordering::Relaxed);
        let received = self.received.load(Ordering::Relaxed);
        assert!(connections > 0 && sent > 0 && received > 0);
        let rate = received as f64 / elapsed.as_secs_f64() / 1048576.;
        println!(
            "tls_connections={connections} sent={sent} received={received} receive_mib_s={rate:.2}"
        );
    }
}

fn direction(
    mut from: &TcpStream,
    mut to: &TcpStream,
    delay: Duration,
    bytes: &AtomicU64,
    progress: &std::sync::Mutex<Instant>,
) {
    // Schedule each read against its arrival, so a long response pays one
    // propagation delay per flight. Bound the outstanding bytes to 16 MiB.
    let (tx, rx) = mpsc::sync_channel::<(Instant, Vec<u8>)>(512);
    thread::scope(|scope| {
        scope.spawn(move || {
            let mut buf = [0; 32 << 10];
            loop {
                match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        *progress.lock().unwrap() = Instant::now();
                        if tx
                            .send((Instant::now() + delay, buf[..n].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break,
                    // The client can be silent for the entire pack download.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ) && progress.lock().unwrap().elapsed() < WAIT =>
                    {
                        continue
                    }
                    Err(e) => panic!("relay read: {e}"),
                }
            }
        });
        for (at, data) in rx {
            if let Some(wait) = at.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
            if let Err(e) = to.write_all(&data) {
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ),
                    "relay write: {e}"
                );
                let _ = from.shutdown(Shutdown::Read);
                break;
            }
            bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
        let _ = to.shutdown(Shutdown::Write);
    });
}

struct Stop<'a>(SocketAddr, &'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.0, WAIT);
    }
}

pub(super) fn via<T>(
    listener: &TcpListener,
    backend: SocketAddr,
    rtt: Duration,
    run: impl FnOnce(u16) -> T,
) -> (T, Traffic) {
    assert!(backend.ip().is_loopback());
    let addr = listener.local_addr().unwrap();
    assert!(addr.ip().is_loopback());
    let delay = rtt / 2;
    let done = AtomicBool::new(false);
    let traffic = Traffic::default();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            for peer in listener.incoming() {
                let client = peer.unwrap();
                if done.load(Ordering::Acquire) {
                    break;
                }
                assert!(traffic.connections.fetch_add(1, Ordering::Relaxed) < 32);
                let counts = &traffic;
                scope.spawn(move || {
                    let server = TcpStream::connect_timeout(&backend, WAIT).unwrap();
                    for socket in [&client, &server] {
                        socket.set_nodelay(true).unwrap();
                        socket.set_read_timeout(Some(WAIT)).unwrap();
                        socket.set_write_timeout(Some(WAIT)).unwrap();
                    }
                    let progress = std::sync::Mutex::new(Instant::now());
                    thread::scope(|both| {
                        both.spawn(|| direction(&client, &server, delay, &counts.sent, &progress));
                        direction(&server, &client, delay, &counts.received, &progress);
                    });
                });
            }
        });
        let _stop = Stop(addr, &done);
        run(addr.port())
    });
    (result, traffic)
}

#[test]
fn pipelined_bytes_and_half_close_cross_both_directions() {
    let backend = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = backend.local_addr().unwrap();
    let body = vec![42; 300_000];
    let rtt = Duration::from_millis(21);
    thread::scope(|s| {
        s.spawn(|| {
            let (mut peer, _) = backend.accept().unwrap();
            peer.set_read_timeout(Some(WAIT)).unwrap();
            let mut data = Vec::new();
            peer.read_to_end(&mut data).unwrap();
            assert_eq!(data, body);
            peer.write_all(&data).unwrap();
        });
        let local = TcpListener::bind("127.0.0.1:0").unwrap();
        let (_, counts) = via(&local, addr, rtt, |port| {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let start = Instant::now();
            stream.write_all(&body).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).unwrap();
            assert!(start.elapsed() >= rtt);
            assert_eq!(reply, body);
        });
        assert_eq!(counts.connections.into_inner(), 1);
        assert_eq!(counts.sent.into_inner(), body.len() as u64);
        assert_eq!(counts.received.into_inner(), body.len() as u64);
    });
}
