//! Sessions over td-tls with the facade over Rustls and with Rustls itself,
//! for as long as td has either.
use super::*;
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

fn der(pem: &[u8]) -> Vec<CertificateDer<'static>> {
    let mut pem = crate::PemCertificates::chain(pem).unwrap();
    let mut found = Vec::new();
    let mut scratch = vec![0; crate::CERTIFICATE_DER_CAPACITY];
    while let Some(length) = pem.decode_next(&mut scratch).unwrap() {
        found.push(CertificateDer::from(scratch[..length].to_vec()));
    }
    found
}

fn provider() -> rustls::crypto::CryptoProvider {
    crate::tls_policy::provider().unwrap()
}

fn time() -> Arc<crate::tls_clock::BackendClock> {
    Arc::new(crate::tls_clock::BackendClock(Clock::new().handle))
}

/// A certificate and its PKCS#8 key.
type Presented = (Vec<CertificateDer<'static>>, Vec<u8>);

fn native_client(
    authority: &Authority,
    provider: rustls::crypto::CryptoProvider,
    versions: Versions,
    presented: Option<Presented>,
) -> rustls::Connection {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(authority.root.clone().into()).unwrap();
    let builder = rustls::ClientConfig::builder_with_details(Arc::new(provider), time())
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots);
    let config = match presented {
        None => builder.with_no_client_auth(),
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, PrivatePkcs8KeyDer::from(key).into())
            .unwrap(),
    };
    let name = "localhost".try_into().unwrap();
    rustls::ClientConnection::new(Arc::new(config), name)
        .unwrap()
        .into()
}

fn native_server(
    certified: &Certified,
    provider: rustls::crypto::CryptoProvider,
    versions: Versions,
) -> rustls::Connection {
    let secret = crate::pem::private_key(&certified.secret, |der| Ok(der.to_vec())).unwrap();
    serve(server_config(
        der(&certified.chain),
        secret,
        provider,
        versions,
    ))
}

fn serve(config: rustls::ServerConfig) -> rustls::Connection {
    rustls::ServerConnection::new(Arc::new(config))
        .unwrap()
        .into()
}

fn server_config(
    chain: Vec<CertificateDer<'static>>,
    secret: Vec<u8>,
    provider: rustls::crypto::CryptoProvider,
    versions: Versions,
) -> rustls::ServerConfig {
    let mut config = rustls::ServerConfig::builder_with_details(Arc::new(provider), time())
        .with_protocol_versions(versions)
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, PrivatePkcs8KeyDer::from(secret).into())
        .unwrap();
    config.require_ems = true;
    // Gives a TLS 1.2 session an id.
    config.session_storage = rustls::server::ServerSessionMemoryCache::new(32);
    config
}

fn td_client(authority: &Authority) -> TlsSession {
    let config = authority.client(&Clock::new(), TlsProtocol::Smtp);
    TlsSession::client(config, "localhost").unwrap()
}

fn td_server(certified: &Certified) -> TlsSession {
    TlsSession::server(smtp(certified.identity(), &Clock::new())).unwrap()
}

#[test]
fn each_version_is_spoken_with_rustls_in_either_role() {
    let authority = Authority::new();
    let certified = authority.localhost();
    for (versions, version) in EACH {
        let mut server = native_server(&certified, provider(), versions);
        assert_eq!(exchange(&mut td_client(&authority), &mut server), version);
        let mut client = native_client(&authority, provider(), versions, None);
        let mut server = td_server(&certified);
        assert_eq!(exchange(&mut client, &mut server), version);
        let info = server.status().handshake.unwrap();
        assert_eq!(info.peer, PeerEvidence::Unauthenticated);
    }
}

/// Four certificates of nearly 16 KiB, the last its own issuer.
#[test]
fn a_chain_of_nearly_64_kib_is_read() {
    let keys: Vec<_> = (0..4).map(|_| key()).collect();
    let names: [&[u8]; 4] = [b"leaf", b"first", b"second", b"root"];
    let chain: Vec<_> = (0..4)
        .map(|index| {
            let issuer = (index + 1).min(3);
            let mut parameters = f::Parameters::new(index != 0);
            parameters.subject = names[index].to_vec();
            parameters.issuer = names[issuer].to_vec();
            let padding = f::extension(120, false, vec![0; 15_800]);
            parameters.extensions.push(padding);
            f::make(&keys[index].1, &keys[issuer].1, &parameters).unwrap()
        })
        .collect();
    let total: usize = chain.iter().map(Vec::len).sum();
    assert!((64_000..=65_000).contains(&total), "{total}");
    let authority = Authority {
        key: key().1,
        root: chain[3].clone(),
    };
    for (versions, version) in EACH {
        let chain = chain.iter().cloned().map(CertificateDer::from).collect();
        let mut server = serve(server_config(
            chain,
            keys[0].0.clone(),
            provider(),
            versions,
        ));
        assert_eq!(exchange(&mut td_client(&authority), &mut server), version);
    }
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
    let certified = authority.localhost();
    let secret = crate::pem::private_key(&certified.secret, |der| Ok(der.to_vec())).unwrap();
    let mut config = server_config(der(&certified.chain), secret, provider(), ONLY_13);
    let tickets = Arc::new(Tickets::default());
    config.ticketer = tickets.clone();
    config.send_tls13_tickets = 2;
    exchange(&mut td_client(&authority), &mut serve(config.clone()));
    assert_eq!(tickets.0.load(Ordering::SeqCst), 0);
    // One that resumes has them of the same server.
    let mut client = native_client(&authority, provider(), ONLY_13, None);
    exchange(&mut client, &mut serve(config));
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

#[test]
fn a_client_follows_a_retry() {
    let authority = Authority::new();
    let certified = authority.localhost();
    let mut provider = provider();
    // A client's one share is of X25519.
    provider
        .kx_groups
        .retain(|group| group.name() == rustls::NamedGroup::secp384r1);
    let mut server = native_server(&certified, provider, ONLY_13);
    exchange(&mut td_client(&authority), &mut server);
    assert_eq!(
        server.handshake_kind(),
        Some(rustls::HandshakeKind::FullWithHelloRetryRequest)
    );
}

#[test]
fn a_key_update_is_answered_with_the_next_data() {
    let authority = Authority::new();
    let certified = authority.localhost();
    let mut client = td_client(&authority);
    let mut server = native_server(&certified, provider(), ONLY_13);
    connect(&mut client, &mut server).unwrap();
    server.refresh_traffic_keys().unwrap();
    server.writer().write_all(b"new keys").unwrap();
    for record in records(&mut server) {
        assert!(client.give(&record, false).unwrap());
    }
    // Unlike Rustls, which sends the answer alone.
    assert_eq!(client.status().ciphertext_pending, 0);
    let mut bytes = [0; 8];
    assert_eq!(client.read(&mut bytes), Some(8));
    assert_eq!(&bytes, b"new keys");
    for (text, sent) in [(b"first", 2), (b"again", 1)] {
        assert!(client.write(text));
        let wire = records(&mut client);
        assert_eq!(wire.len(), sent);
        for record in wire {
            server.give(&record, false).unwrap();
        }
        let mut bytes = [0; 5];
        assert_eq!(server.read(&mut bytes), Some(5));
        assert_eq!(&bytes, text);
    }
}

#[test]
fn tls12_answers_a_close_at_once_or_fails() {
    let authority = Authority::new();
    let certified = authority.localhost();
    let open = || {
        let mut client = td_client(&authority);
        let mut server = native_server(&certified, provider(), ONLY_12);
        assert_eq!(connect(&mut client, &mut server), Ok(TlsVersion::V12));
        (client, server)
    };
    let (mut client, mut server) = open();
    server.send_close_notify();
    let close = records(&mut server).concat();
    assert!(client.give(&close, false).unwrap());
    let status = client.status();
    assert!(status.read_closed && status.write_closed && status.ciphertext_pending > 0);
    assert_eq!(client.transport_eof(), Ok(()));
    for record in records(&mut client) {
        server.give(&record, false).unwrap();
    }
    assert_eq!(server.read(&mut [0; 1]), None);
    assert_eq!(client.status().phase, TlsPhase::Closed);
    // The answer would come after what is not yet sent.
    for tail in [false, true] {
        let (mut client, mut server) = open();
        assert!(client.write(b"pending"));
        if tail {
            records(&mut client);
        }
        server.send_close_notify();
        let close = records(&mut server).concat();
        assert_eq!(client.give(&close, tail), Err(TlsError::Protocol));
        assert_failed(&mut client, TlsError::Protocol);
    }
    // A close of its own before, and only one is sent.
    let (mut client, mut server) = open();
    client.close().unwrap();
    assert_eq!(records(&mut client).len(), 1);
    server.send_close_notify();
    let close = records(&mut server).concat();
    assert!(client.give(&close, false).unwrap());
    assert_eq!(client.status().ciphertext_pending, 0);
    assert_eq!(client.status().phase, TlsPhase::Closed);
}

#[test]
fn a_client_certificate_is_judged_and_its_leaf_reported() {
    let authority = Authority::new();
    let certified = authority.localhost();
    for kind in [
        "valid",
        "missing",
        "foreign",
        "expired",
        "wrong-usage",
        "bad-signature",
        "too-many",
        "oversized",
        "tls12",
    ] {
        let (secret, signing) = key();
        let mut parameters = f::Parameters::new(false);
        if kind != "wrong-usage" {
            parameters.extensions[3] =
                f::extension(0x25, false, f::seq(&[f::oid(&[0x2b, 6, 1, 5, 5, 7, 3, 2])]));
        }
        if kind == "expired" {
            parameters.not_after = b"250201000000Z".to_vec();
        }
        if kind == "foreign" {
            parameters.issuer = b"foreign-root".to_vec();
        }
        if kind == "oversized" {
            // Rustls's facade stops at half of this.
            let value = vec![0; super::super::super::x509::MAX_CERTIFICATE];
            parameters.extensions.push(f::extension(120, false, value));
        }
        let mut leaf = f::make(&signing, &authority.key, &parameters).unwrap();
        if kind == "bad-signature" {
            *leaf.last_mut().unwrap() ^= 1;
        }
        let mut expected = Sha256::try_new().unwrap();
        expected.update(&leaf).unwrap();
        let expected = expected.finish().unwrap();
        let root = CertificateDer::from(authority.root.clone());
        let mut chain = vec![CertificateDer::from(leaf), root.clone()];
        if kind == "too-many" {
            chain.extend((0..7).map(|_| root.clone()));
        }
        let presented = (kind != "missing").then_some((chain, secret));
        let versions: Versions = if kind == "tls12" { ONLY_12 } else { ONLY_13 };
        let mut client = native_client(&authority, provider(), versions, presented);
        let config = ServerConfig::new(
            &[certified.identity()],
            TlsProtocol::Smtp,
            IdentitySelection::MatchPresentName,
            Some(&authority.trust()),
            Clock::new().handle,
        );
        let mut server = TlsSession::server(Arc::new(config.unwrap())).unwrap();
        let result = connect(&mut client, &mut server);
        let error = match kind {
            // Rustls's facade refuses more than eight; td-tls reads eight.
            "valid" | "too-many" => {
                assert_eq!(result, Ok(TlsVersion::V13), "{kind}");
                let peer = server.status().handshake.unwrap().peer;
                assert_eq!(peer, PeerEvidence::VerifiedClientLeaf(expected));
                assert!(server.write(b"accepted"));
                continue;
            }
            "missing" => TlsError::Verification(V::Missing),
            "foreign" => TlsError::Verification(V::Untrusted),
            "expired" => TlsError::Verification(V::Expired),
            "wrong-usage" => TlsError::Verification(V::Usage),
            "bad-signature" => TlsError::Verification(V::Signature),
            "oversized" => TlsError::Capacity,
            _ => TlsError::Protocol,
        };
        assert_eq!(result, Err(error), "{kind}");
        assert_failed(&mut server, error);
    }
}
