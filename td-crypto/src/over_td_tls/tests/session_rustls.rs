//! Sessions over td-tls with the facade over Rustls and with Rustls itself, for
//! as long as td has either. The scripted peer is held to Rustls here, so that
//! it can stand in that one's place afterwards.
use super::peers::{presented, version, SUITES};
use super::*;
use crate::scripted_peer::{Peer, Presented, Suite};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use std::io::{Cursor, Read, Write};

end!(crate::TlsSession);

impl End for rustls::Connection {
    fn drain(&mut self, output: &mut [u8]) -> Result<usize, TlsError> {
        if !self.wants_write() {
            return Ok(0);
        }
        Ok(self.write_tls(&mut Cursor::new(output)).unwrap())
    }

    fn give(&mut self, record: &[u8], _: bool) -> Result<bool, TlsError> {
        let mut input = Cursor::new(record);
        while input.position() < record.len() as u64 {
            assert!(self.read_tls(&mut input).unwrap() > 0);
            self.process_new_packets().map_err(|_| TlsError::Invalid)?;
        }
        Ok(true)
    }

    fn open(&self) -> Option<TlsVersion> {
        if self.is_handshaking() || self.wants_write() {
            return None;
        }
        match self.protocol_version()? {
            rustls::ProtocolVersion::TLSv1_2 => Some(TlsVersion::V12),
            rustls::ProtocolVersion::TLSv1_3 => Some(TlsVersion::V13),
            _ => None,
        }
    }

    fn write(&mut self, data: &[u8]) -> bool {
        self.writer().write_all(data).unwrap();
        true
    }

    fn read(&mut self, output: &mut [u8]) -> Option<usize> {
        match self.reader().read(output) {
            Ok(0) => None,
            Ok(count) => Some(count),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Some(0),
            Err(error) => panic!("{error}"),
        }
    }

    fn close(&mut self) {
        self.send_close_notify();
    }
}

type Versions = &'static [&'static rustls::SupportedProtocolVersion];
const ONLY_12: Versions = &[&rustls::version::TLS12];
const ONLY_13: Versions = &[&rustls::version::TLS13];
const EACH: [(Versions, TlsVersion); 2] = [(ONLY_12, TlsVersion::V12), (ONLY_13, TlsVersion::V13)];
const BOTH: Versions = &[&rustls::version::TLS13, &rustls::version::TLS12];

fn der(pem: &[u8]) -> Vec<CertificateDer<'static>> {
    let mut pem = crate::PemCertificates::chain(pem).unwrap();
    let mut found = Vec::new();
    let mut scratch = vec![0; crate::CERTIFICATE_DER_CAPACITY];
    while let Some(length) = pem.decode_next(&mut scratch).unwrap() {
        found.push(CertificateDer::from(scratch[..length].to_vec()));
    }
    found
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(crate::tls_policy::provider().unwrap())
}

fn time() -> Arc<crate::tls_clock::BackendClock> {
    Arc::new(crate::tls_clock::BackendClock(Clock::new().handle))
}

fn roots(authority: &Authority) -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(authority.root.clone().into()).unwrap();
    roots
}

fn native_client(authority: &Authority, versions: Versions) -> rustls::Connection {
    let config = rustls::ClientConfig::builder_with_details(provider(), time())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots(authority))
        .with_no_client_auth();
    let name = "localhost".try_into().unwrap();
    rustls::ClientConnection::new(Arc::new(config), name)
        .unwrap()
        .into()
}

/// One that wants a certificate of its client if `mutual`.
fn server_config(authority: &Authority, versions: Versions, mutual: bool) -> rustls::ServerConfig {
    let certified = authority.localhost();
    let secret = crate::pem::private_key(&certified.secret, |der| Ok(der.to_vec())).unwrap();
    let builder = rustls::ServerConfig::builder_with_details(provider(), time())
        .with_protocol_versions(versions)
        .unwrap();
    let builder = if mutual {
        let roots = Arc::new(roots(authority));
        let verifier =
            rustls::server::WebPkiClientVerifier::builder_with_provider(roots, provider());
        builder.with_client_cert_verifier(verifier.build().unwrap())
    } else {
        builder.with_no_client_auth()
    };
    let mut config = builder
        .with_single_cert(
            der(&certified.chain),
            PrivatePkcs8KeyDer::from(secret).into(),
        )
        .unwrap();
    config.require_ems = true;
    // Gives a TLS 1.2 session an id.
    config.session_storage = rustls::server::ServerSessionMemoryCache::new(32);
    config
}

fn serve(config: rustls::ServerConfig) -> rustls::Connection {
    rustls::ServerConnection::new(Arc::new(config))
        .unwrap()
        .into()
}

fn td_client(authority: &Authority) -> TlsSession {
    let config = authority.client(&Clock::new(), TlsProtocol::Smtp);
    TlsSession::client(config, "localhost").unwrap()
}

#[test]
fn each_version_is_spoken_with_rustls_in_either_role() {
    let authority = Authority::new();
    let identity = authority.localhost().identity();
    for (versions, version) in EACH {
        let mut server = serve(server_config(&authority, versions, false));
        assert_eq!(exchange(&mut td_client(&authority), &mut server), version);
        let mut client = native_client(&authority, versions);
        let mut server = TlsSession::server(smtp(identity.clone(), &Clock::new())).unwrap();
        assert_eq!(exchange(&mut client, &mut server), version);
        let info = server.status().handshake.unwrap();
        assert_eq!(info.peer, PeerEvidence::Unauthenticated);
    }
}

#[test]
fn the_scripted_peer_speaks_with_rustls() {
    let authority = Authority::new();
    let client = || native_client(&authority, BOTH);
    for suite in SUITES.iter().map(|code| Suite::of(*code)) {
        let mut server = Peer::server(suite, presented(&authority));
        assert_eq!(exchange(&mut client(), &mut server), version(suite));
        let mut server = serve(server_config(&authority, BOTH, false));
        let mut peer = Peer::client(suite, "localhost", None);
        assert_eq!(exchange(&mut peer, &mut server), version(suite));
    }
    let mut server = Peer::server(Suite::TLS13, presented(&authority)).retrying();
    let mut client = client();
    exchange(&mut client, &mut server);
    let kind = rustls::HandshakeKind::FullWithHelloRetryRequest;
    assert_eq!(client.handshake_kind(), Some(kind));
}

#[test]
fn the_scripted_peer_has_a_certificate_and_new_keys_for_rustls() {
    let authority = Authority::new();
    let (_, signing) = key();
    let mut parameters = f::Parameters::new(false);
    parameters.extensions[3] =
        f::extension(0x25, false, f::seq(&[f::oid(&[0x2b, 6, 1, 5, 5, 7, 3, 2])]));
    let leaf = f::make(&signing, &authority.key, &parameters).unwrap();
    let own = Presented::new(vec![leaf.clone()], signing);
    let mut client = Peer::client(Suite::TLS13, "localhost", Some(own));
    let mut server = serve(server_config(&authority, ONLY_13, true));
    connect(&mut client, &mut server).unwrap();
    assert_eq!(server.peer_certificates(), Some(&[leaf.into()][..]));
    client.renew();
    client.write(b"new keys");
    for record in records(&mut client) {
        server.give(&record, false).unwrap();
    }
    let mut bytes = [0; 8];
    assert_eq!(server.read(&mut bytes), Some(8));
    assert_eq!(&bytes, b"new keys");
    assert!(server.write(b"new keys"));
    for record in records(&mut server) {
        client.give(&record);
    }
    assert_eq!((client.updates, client.read(&mut bytes)), (1, Some(8)));
}

/// Counts the tickets a server makes.
#[derive(Debug, Default)]
struct Tickets(AtomicUsize);

impl rustls::server::ProducesTickets for Tickets {
    fn enabled(&self) -> bool {
        true
    }

    fn lifetime(&self) -> u32 {
        3600
    }

    fn encrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Some(vec![0x5a; 16_000])
    }

    fn decrypt(&self, _: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

#[test]
fn a_client_that_never_resumes_is_sent_no_ticket() {
    let authority = Authority::new();
    let mut config = server_config(&authority, ONLY_13, false);
    let tickets = Arc::new(Tickets::default());
    config.ticketer = tickets.clone();
    config.send_tls13_tickets = 2;
    exchange(&mut td_client(&authority), &mut serve(config.clone()));
    assert_eq!(tickets.0.load(Ordering::SeqCst), 0);
    // One that resumes has them of the same server.
    exchange(&mut native_client(&authority, ONLY_13), &mut serve(config));
    assert_eq!(tickets.0.load(Ordering::SeqCst), 2);
}

#[test]
fn the_two_facades_speak_with_each_other() {
    let authority = Authority::new();
    let certified = authority.localhost();
    for protocol in [TlsProtocol::Smtp, TlsProtocol::Http1] {
        let selection = match protocol {
            TlsProtocol::Smtp => IdentitySelection::DefaultIdentity,
            TlsProtocol::Http1 => IdentitySelection::RequiredName,
        };
        let handle = || Clock::new().handle;
        let old = crate::ServerIdentity::from_pem(
            &certified.chain,
            &certified.secret,
            &["localhost"],
            Some(NOW),
        );
        let old = [Arc::new(old.unwrap())];
        let old = crate::ServerConfig::new(&old, protocol, selection, None, handle()).unwrap();
        let mut old = crate::TlsSession::server(Arc::new(old)).unwrap();
        let mut new =
            TlsSession::client(authority.client(&Clock::new(), protocol), "localhost").unwrap();
        assert_eq!(exchange(&mut new, &mut old), TlsVersion::V13);

        let trust = crate::TrustStore::from_pem(&authority.pem()).unwrap();
        let old = crate::ClientConfig::new(&trust, handle(), protocol).unwrap();
        let mut old = crate::TlsSession::client(Arc::new(old), "localhost").unwrap();
        let new = [certified.identity()];
        let new = ServerConfig::new(&new, protocol, selection, None, handle()).unwrap();
        let mut new = TlsSession::server(Arc::new(new)).unwrap();
        assert_eq!(exchange(&mut old, &mut new), TlsVersion::V13);
    }
}
