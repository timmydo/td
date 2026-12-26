//! Private process peers for mail TLS fixtures, never a public crypto API.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use crate::{
    certificate_fixtures::TestKey,
    scripted_peer::{Peer, Presented, Suite},
    ClockHandle, PemCertificates, TrustStore, UtcClock, CERTIFICATE_DER_CAPACITY,
};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

/// When the other process is taken to hang: long, for a machine with much
/// other work.
const PATIENCE: Duration = Duration::from_secs(60);

struct FixtureClock;
impl UtcClock for FixtureClock {
    fn now(&self) -> Option<u64> {
        Some(1_800_000_000)
    }
}

/// The scripted peer over a socket.
struct Stream {
    peer: Peer,
    socket: TcpStream,
}

impl Stream {
    /// Sends what the peer has to send, then takes one record.
    fn turn(&mut self) {
        self.flush();
        let mut record = vec![0; 5];
        self.socket.read_exact(&mut record).unwrap();
        let length = u16::from_be_bytes([record[3], record[4]]);
        record.resize(5 + usize::from(length), 0);
        self.socket.read_exact(&mut record[5..]).unwrap();
        self.peer.give(&record);
    }

    fn flush(&mut self) {
        let mut bytes = [0; 4096];
        loop {
            let count = self.peer.drain(&mut bytes);
            if count == 0 {
                break;
            }
            self.socket.write_all(&bytes[..count]).unwrap();
        }
    }

    fn open(peer: Peer, socket: TcpStream) -> Self {
        let mut stream = Self { peer, socket };
        while stream.peer.open().is_none() {
            stream.turn();
            stream.flush();
        }
        stream
    }

    fn read_exact(&mut self, mut output: &mut [u8]) {
        while !output.is_empty() {
            let count = self.peer.read(output).unwrap();
            output = &mut output[count..];
            if count == 0 {
                self.turn();
            }
        }
    }

    fn write(&mut self, data: &[u8]) {
        self.peer.write(data);
        self.flush();
    }

    fn close(&mut self) {
        self.peer.close();
        self.flush();
    }
}

#[test]
#[ignore = "invoked only by the mail process fixture with synthetic material"]
fn gateway_client_process() {
    let address: SocketAddr = std::env::var("TD_MTA_TEST_PEER_ADDRESS")
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let directory = PathBuf::from(std::env::var_os("TD_MTA_TEST_PEER_MATERIAL").unwrap());
    let read = |name: &str| {
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join(name))
            .unwrap()
            .take(131_073)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() <= 131_072);
        bytes
    };
    let raw = read("client.pem");
    let mut certificates = PemCertificates::chain(&raw).unwrap();
    let mut chain = Vec::new();
    let mut scratch = [0; CERTIFICATE_DER_CAPACITY];
    while let Some(count) = certificates.decode_next(&mut scratch).unwrap() {
        chain.push(scratch[..count].to_vec());
    }
    let key = crate::pem::private_key(&read("client-key.pem"), |der| Ok(der.to_vec())).unwrap();
    let version = std::env::var("TD_MTA_TEST_PEER_VERSION").unwrap();
    let mut socket = TcpStream::connect_timeout(&address, PATIENCE).unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    socket.set_write_timeout(Some(PATIENCE)).unwrap();
    match std::env::var("TD_MTA_TEST_PEER_TRANSPORT")
        .unwrap()
        .as_str()
    {
        "implicit" => {}
        "starttls" => {
            socket.write_all(b"STARTTLS\r\n").unwrap();
            socket.flush().unwrap();
            let mut reply = [0; b"220 2.0.0 Ready to start TLS\r\n".len()];
            socket.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"220 2.0.0 Ready to start TLS\r\n");
        }
        _ => panic!("invalid fixture transport"),
    }
    let mut reply = [0; 8];
    match version.as_str() {
        "1.3" => {
            let presented = Presented::new(chain, TestKey::from_pkcs8(&key).unwrap());
            let peer = Peer::client(Suite::TLS13, "localhost", Some(presented));
            let mut stream = Stream::open(peer, socket);
            stream.write(b"EHLO gateway\r\n");
            stream.read_exact(&mut reply);
            assert_eq!(&reply, b"250 OK\r\n");
            stream.close();
        }
        "1.2" => {
            let trust = TrustStore::from_pem(&read("root.pem")).unwrap();
            let mut stream = rustls_client(&trust, chain, key, socket);
            stream.write_all(b"EHLO gateway\r\n").unwrap();
            stream.flush().unwrap();
            stream.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"250 OK\r\n");
            stream.conn.send_close_notify();
            stream.flush().unwrap();
        }
        _ => panic!("invalid fixture TLS version"),
    }
}

/// td-tls asks for no certificate over TLS 1.2, so this goes with Rustls.
fn rustls_client(
    trust: &TrustStore,
    chain: Vec<Vec<u8>>,
    key: Vec<u8>,
    socket: TcpStream,
) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
    let clock = Arc::new(ClockHandle::new(FixtureClock));
    let config = rustls::ClientConfig::builder_with_details(
        Arc::new(crate::tls_policy::provider().unwrap()),
        Arc::new(crate::tls_clock::BackendClock(clock)),
    )
    .with_protocol_versions(&[&rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(trust.roots.clone())
    .with_client_auth_cert(
        chain.into_iter().map(Into::into).collect(),
        rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
    )
    .unwrap();
    let name = "localhost".try_into().unwrap();
    let connection = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    rustls::StreamOwned::new(connection, socket)
}

#[test]
#[ignore = "invoked only by the memory controller with synthetic material"]
fn large_chain_server_process() {
    use std::net::TcpListener;
    let directory = PathBuf::from(std::env::var_os("TD_MTA_TEST_PEER_MATERIAL").unwrap());
    let read = |name: &str, limit: u64| {
        let mut bytes = Vec::new();
        std::fs::File::open(directory.join(name))
            .unwrap()
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() as u64 <= limit);
        bytes
    };
    // A remote fixture can exceed our local PEM input ceiling without changing it.
    let mut chain = Vec::new();
    let mut total = 0;
    for i in 0..4 {
        let bytes = read(&format!("cert{i}.der"), 16 * 1024);
        total += bytes.len();
        chain.push(bytes);
    }
    assert!(total > 63 * 1024 && total <= 65_000);
    let key = TestKey::from_pkcs8(&read("server-key.der", 4096)).unwrap();
    let presented = Presented::new(chain, key);
    let version = std::env::var("TD_MTA_TEST_PEER_VERSION").unwrap();
    let large = std::env::var("TD_MTA_TEST_PEER_LARGE_TICKET").unwrap();
    // The tickets are sent whether the client would resume or not.
    let peer = match (version.as_str(), large.as_str()) {
        ("1.2", "0") => Peer::server(Suite::TLS12, presented),
        ("1.3", "0") => Peer::server(Suite::TLS13, presented).with_tickets(&[16_000, 16_000]),
        ("1.3", "1") => Peer::server(Suite::TLS13, presented).with_tickets(&[65_000]),
        _ => panic!("invalid fixture TLS version or ticket mode"),
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::write(
        directory.join("address.tmp"),
        listener.local_addr().unwrap().to_string(),
    )
    .unwrap();
    std::fs::rename(directory.join("address.tmp"), directory.join("address")).unwrap();
    let start = std::time::Instant::now();
    let socket = loop {
        assert!(start.elapsed() < PATIENCE, "client never connected");
        match listener.accept() {
            Ok((socket, peer)) => {
                assert!(peer.ip().is_loopback());
                break socket;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("fixture accept: {e}"),
        }
    };
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    socket.set_write_timeout(Some(PATIENCE)).unwrap();
    let mut stream = Stream::open(peer, socket);
    let mut bytes = [0; 16_384];
    for value in 0..=32u8 {
        stream.read_exact(&mut bytes);
        assert!(bytes.iter().all(|&byte| byte == value));
        stream.write(&bytes);
    }
    stream.close();
}
