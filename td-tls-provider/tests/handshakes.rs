//! td-tls against Rustls, as client and as server: every suite and group, both
//! directions of data, key updates, and each refusing what it should. The
//! sources are mounted, not depended on, as this crate's manifest and lock are
//! pinned (builder/src/crypto_policy.rs).
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
#![allow(dead_code, unused_imports, clippy::duplicate_mod)] // Of what is mounted.

extern crate self as td_x509;

#[path = "../../td-x509/tests/mint/mod.rs"]
mod mint;
#[path = "../../td-x509/src/lib.rs"]
mod mounted;
#[path = "../../td-tls/src/lib.rs"]
mod td_tls;

pub use mounted::*;

use mint::{tlv, Cert};
use rustls::crypto::{ActiveKeyExchange, SharedSecret, SupportedKxGroup};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::version::{TLS12, TLS13};
use rustls::{AlertDescription, CipherSuite, NamedGroup, ProtocolVersion, RootCertStore};
use rustls::{ClientConfig, ClientConnection, ConnectionCommon, SideData};
use rustls::{ServerConfig, ServerConnection};
use std::io::{Read, Write};
use std::sync::Arc;
use td_tls::{
    frame, room_for, Alpn, Asked, ClientHandshake, Connection, Entropy, Error as TlsError,
    Established, Failure, Identity, Progress, Protocol, Received, ServerHandshake, Service, Suite,
    Trust, Version, MAX_CONTENT, MAX_FLIGHT, MAX_RECORD,
};

const OLDER: &[&rustls::SupportedProtocolVersion] = &[&TLS12];
const NEWER: &[&rustls::SupportedProtocolVersion] = &[&TLS13];
const BOTH: &[&rustls::SupportedProtocolVersion] = &[&TLS12, &TLS13];
/// 2030-01-01.
const NOW: u64 = 1_893_456_000;

fn chain() -> Vec<CertificateDer<'static>> {
    vec![
        Cert::leaf("middle", 8).der().into(),
        Cert::authority("middle", 8, "root", 9).der().into(),
    ]
}

/// Key 1 of the mint as PKCS#8.
fn private_key() -> PrivatePkcs8KeyDer<'static> {
    let public = mint::key(1).public_key().unwrap();
    let key = tlv(
        0x30,
        &[
            b"\x02\x01\x01",
            &tlv(4, &[&[1; 32]]),
            &tlv(0xa1, &[&tlv(3, &[&[0], &public])]),
        ],
    );
    let algorithm = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
    let whole = [
        b"\x02\x01\0",
        &tlv(0x30, &[algorithm])[..],
        &tlv(4, &[&key]),
    ];
    tlv(0x30, &whole).into()
}

#[derive(Clone)]
struct Server {
    suite: Option<CipherSuite>,
    group: Option<NamedGroup>,
    asks: bool,
    alpn: Vec<Vec<u8>>,
    versions: &'static [&'static rustls::SupportedProtocolVersion],
}

impl Server {
    const ANY: Self = Self {
        suite: None,
        group: None,
        asks: false,
        alpn: vec![],
        versions: NEWER,
    };

    fn start(self) -> ServerConnection {
        let mut provider = (*td_tls_provider::shared()).clone();
        provider
            .cipher_suites
            .retain(|suite| self.suite.is_none_or(|only| suite.suite() == only));
        provider
            .kx_groups
            .retain(|group| self.group.is_none_or(|only| group.name() == only));
        let provider = Arc::new(provider);
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(self.versions)
            .unwrap();
        let builder = if self.asks {
            let mut roots = RootCertStore::empty();
            roots
                .add(Cert::authority("root", 9, "root", 9).der().into())
                .unwrap();
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .allow_unauthenticated()
                .build();
            builder.with_client_cert_verifier(verifier.unwrap())
        } else {
            builder.with_no_client_auth()
        };
        let mut config = builder
            .with_single_cert(chain(), private_key().into())
            .unwrap();
        config.alpn_protocols = self.alpn;
        ServerConnection::new(Arc::new(config)).unwrap()
    }
}

/// Everything Rustls's side has to say.
fn drain<T: SideData>(peer: &mut ConnectionCommon<T>) -> Vec<u8> {
    let mut bytes = vec![];
    while peer.wants_write() {
        peer.write_tls(&mut bytes).unwrap();
    }
    bytes
}

fn hear<T: SideData>(
    peer: &mut ConnectionCommon<T>,
    mut bytes: &[u8],
) -> Result<(), rustls::Error> {
    while !bytes.is_empty() {
        peer.read_tls(&mut bytes).unwrap();
        peer.process_new_packets()?;
    }
    Ok(())
}

/// The first record of `bytes`, taken off it.
fn next(bytes: &mut Vec<u8>) -> Option<Vec<u8>> {
    let length = frame(bytes).unwrap()?;
    assert!(length <= MAX_RECORD);
    let rest = bytes.split_off(length);
    Some(std::mem::replace(bytes, rest))
}

type Done = (Established<Vec<u8>>, ServerConnection, Vec<u8>);

/// Run a handshake for `name`; what is left is what the server sent after it.
fn connect(server: Server, name: &str, alpn: Alpn) -> Result<Done, (Failure, rustls::Error)> {
    connect_from(Version::Tls13, server, name, alpn)
}

fn connect_from(
    oldest: Version,
    server: Server,
    name: &str,
    alpn: Alpn,
) -> Result<Done, (Failure, rustls::Error)> {
    let root = Cert::authority("root", 9, "root", 9).der();
    let anchors = [Anchor::from_certificate(&root).unwrap()];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: NOW,
    };
    let mut server = server.start();
    let mut out = [0; MAX_FLIGHT];
    let (mut handshake, length) = ClientHandshake::start(
        &ServerName::parse(name).unwrap(),
        oldest,
        alpn,
        Entropy::system().unwrap(),
        vec![0; 1 << 16],
        &mut out,
    )
    .unwrap();
    let mut refusal = hear(&mut server, &out[..length]).err();
    let mut said = drain(&mut server);
    loop {
        if said.is_empty() {
            said = drain(&mut server);
        }
        let mut record = next(&mut said).unwrap();
        match handshake.receive(&mut record, &trust, &mut out) {
            Ok(Progress::More(more, length)) => {
                refusal = refusal.or(hear(&mut server, &out[..length]).err());
                handshake = more;
            }
            Ok(Progress::Done(established, length)) => {
                hear(&mut server, &out[..length]).unwrap();
                assert!(!server.is_handshaking());
                said.extend(drain(&mut server));
                return Ok((established, server, said));
            }
            Err(failure) => {
                let heard = hear(&mut server, &out[..failure.written]).err();
                return Err((failure, refusal.or(heard).unwrap()));
            }
        }
    }
}

/// What td reads from its peer's records, all of them.
fn read(connection: &mut Connection, mut said: Vec<u8>) -> Vec<u8> {
    let mut data = vec![];
    while let Some(mut record) = next(&mut said) {
        match connection.receive(&mut record, &mut [0; 64]).unwrap() {
            Received::Data(bytes) => data.extend_from_slice(bytes),
            Received::Answer(_) | Received::Nothing => {}
            Received::Closed => assert!(said.is_empty()),
        }
    }
    data
}

fn write<T: SideData>(
    connection: &mut Connection,
    peer: &mut ConnectionCommon<T>,
    data: &[u8],
) -> Vec<u8> {
    let mut out = vec![0; MAX_CONTENT + Connection::ROOM];
    let mut heard = vec![];
    for part in data.chunks(MAX_CONTENT) {
        let length = connection.send(part, &mut out).unwrap();
        hear(peer, &out[..length]).unwrap();
        let mut plain = vec![0; part.len()];
        peer.reader().read_exact(&mut plain).unwrap();
        heard.extend(plain);
    }
    heard
}

/// Data both ways, across key updates of either side if the version has them,
/// to an orderly close.
fn converse<T: SideData>(mut connection: Connection, server: &mut ConnectionCommon<T>) {
    let long: Vec<u8> = (0..40_000u32).map(|n| (n % 251) as u8).collect();
    for round in 0..2 {
        assert_eq!(write(&mut connection, server, b"question"), b"question");
        assert_eq!(write(&mut connection, server, &long), long);
        for part in long.chunks(30_000) {
            server.writer().write_all(part).unwrap();
        }
        let said = drain(server);
        assert_eq!(read(&mut connection, said), long, "{round}");
        if connection.version() == Version::Tls12 {
            continue;
        }
        // Asks for ours in return.
        server.refresh_traffic_keys().unwrap();
        let said = drain(server);
        assert_eq!(read(&mut connection, said), b"");
    }
    server.send_close_notify();
    let said = drain(server);
    read(&mut connection, said);
    assert!(connection.is_peer_closed());
    let mut out = [0; 64];
    let length = connection.close(&mut out).unwrap();
    hear(server, &out[..length]).unwrap();
    assert_eq!(server.reader().read(&mut [0]).unwrap(), 0);
}

#[test]
fn every_suite_and_group_carries_data() {
    for (suite, ours) in [
        (
            CipherSuite::TLS13_AES_256_GCM_SHA384,
            Suite::Aes256GcmSha384,
        ),
        (
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            Suite::Aes128GcmSha256,
        ),
        (
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            Suite::ChaCha20Poly1305Sha256,
        ),
    ] {
        for group in [
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ] {
            let server = Server {
                suite: Some(suite),
                group: Some(group),
                asks: group == NamedGroup::secp256r1,
                ..Server::ANY
            };
            let (established, mut server, said) =
                connect(server, "host.example", Alpn::None).ok().unwrap();
            assert_eq!(established.suite, ours);
            assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
            assert_eq!(server.negotiated_cipher_suite().unwrap().suite(), suite);
            assert_eq!(
                server.negotiated_key_exchange_group().unwrap().name(),
                group
            );
            assert_eq!(server.server_name(), Some("host.example"));
            // Asked for a certificate, the client had none.
            assert!(server.peer_certificates().is_none());
            let presented = established.peer.certificates().unwrap().unwrap();
            assert!(presented.eq(chain().iter().map(|der| der.as_ref())));
            let mut connection = established.connection;
            // Rustls's tickets, which are dropped.
            assert_eq!(read(&mut connection, said), b"");
            converse(connection, &mut server);
        }
    }
}

/// With the ECDSA suites, as the mint has no RSA key; td-tls's own tests have
/// the rest.
#[test]
fn an_older_server_in_every_group() {
    for (suite, ours) in [
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            Suite::Aes256GcmSha384,
        ),
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            Suite::Aes128GcmSha256,
        ),
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            Suite::ChaCha20Poly1305Sha256,
        ),
    ] {
        for group in [
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ] {
            let server = Server {
                suite: Some(suite),
                group: Some(group),
                asks: group == NamedGroup::secp256r1,
                alpn: vec![b"h2".to_vec()],
                versions: OLDER,
            };
            let alpn = Alpn::Http2OrHttp1;
            let done = connect_from(Version::Tls12, server, "host.example", alpn);
            let (established, mut server, said) = done.ok().unwrap();
            assert!(said.is_empty());
            assert_eq!(established.suite, ours);
            assert_eq!(established.protocol, Some(Protocol::Http2));
            assert_eq!(established.connection.version(), Version::Tls12);
            assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_2));
            assert_eq!(server.negotiated_cipher_suite().unwrap().suite(), suite);
            assert_eq!(server.server_name(), Some("host.example"));
            assert!(server.peer_certificates().is_none());
            let presented = established.peer.certificates().unwrap().unwrap();
            assert!(presented.eq(chain().iter().map(|der| der.as_ref())));
            converse(established.connection, &mut server);
        }
    }
}

#[test]
fn a_client_that_takes_both_versions() {
    // The newer where the server has it, by way of a retry or not.
    for group in [NamedGroup::X25519, NamedGroup::secp384r1] {
        let server = Server {
            group: Some(group),
            versions: BOTH,
            ..Server::ANY
        };
        let done = connect_from(Version::Tls12, server, "host.example", Alpn::None);
        let (established, mut server, said) = done.ok().unwrap();
        assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
        let mut connection = established.connection;
        assert_eq!(connection.version(), Version::Tls13);
        assert_eq!(read(&mut connection, said), b"");
        converse(connection, &mut server);
    }
    // An older one of another name hears why it is refused.
    let server = Server {
        versions: OLDER,
        ..Server::ANY
    };
    let refused = connect_from(Version::Tls12, server, "other.example", Alpn::None);
    let (failure, theirs) = refused.err().unwrap();
    assert_eq!(failure.error, TlsError::Certificate(X509Error::Name));
    assert_eq!(
        theirs,
        rustls::Error::AlertReceived(AlertDescription::BadCertificate)
    );
}

#[test]
fn application_protocols() {
    for (offer, names, agreed) in [
        (
            Alpn::Http2OrHttp1,
            &["h2", "http/1.1"][..],
            Some(Protocol::Http2),
        ),
        (Alpn::Http2OrHttp1, &["http/1.1"], Some(Protocol::Http1)),
        (Alpn::Http1, &["h2", "http/1.1"], Some(Protocol::Http1)),
        (Alpn::None, &["h2"], None),
        (Alpn::Http1, &[], None),
    ] {
        let server = Server {
            alpn: names.iter().map(|name| name.as_bytes().to_vec()).collect(),
            ..Server::ANY
        };
        let (established, server, _) = connect(server, "host.example", offer).ok().unwrap();
        assert_eq!(established.protocol, agreed);
        let theirs = server.alpn_protocol().map(<[u8]>::len);
        assert_eq!(
            theirs,
            agreed.map(|protocol| match protocol {
                Protocol::Http1 => 8,
                Protocol::Http2 => 2,
            })
        );
    }
}

#[test]
fn each_side_says_why_it_refuses() {
    let refused = |server, name| {
        let (failure, theirs) = connect(server, name, Alpn::Http1).err().unwrap();
        (failure.error, theirs)
    };
    // Ours of the server, which hears it under the handshake's keys.
    let (ours, theirs) = refused(Server::ANY, "other.example");
    assert_eq!(ours, TlsError::Certificate(X509Error::Name));
    assert_eq!(
        theirs,
        rustls::Error::AlertReceived(AlertDescription::BadCertificate)
    );
    // Theirs of us, which we hear as an alert.
    let server = Server {
        versions: OLDER,
        ..Server::ANY
    };
    let (ours, _) = refused(server, "host.example");
    assert_eq!(
        ours,
        TlsError::Alert(u8::from(AlertDescription::ProtocolVersion))
    );
    let server = Server {
        alpn: vec![b"h3".to_vec()],
        ..Server::ANY
    };
    let (ours, _) = refused(server, "host.example");
    assert_eq!(
        ours,
        TlsError::Alert(u8::from(AlertDescription::NoApplicationProtocol))
    );
}

/// A group td does not have, for a client to send its first share of.
#[derive(Debug)]
struct Foreign;

impl SupportedKxGroup for Foreign {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(Self))
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::secp521r1
    }
}

impl ActiveKeyExchange for Foreign {
    fn complete(self: Box<Self>, _: &[u8]) -> Result<SharedSecret, rustls::Error> {
        Err(rustls::Error::General("never agreed on".into()))
    }

    fn pub_key(&self) -> &[u8] {
        &[4; 133]
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::secp521r1
    }
}

#[derive(Clone)]
struct Client {
    suite: Option<CipherSuite>,
    group: Option<NamedGroup>,
    /// Whether its first share is of a group td has.
    direct: bool,
    certified: bool,
    alpn: Vec<Vec<u8>>,
    versions: &'static [&'static rustls::SupportedProtocolVersion],
    name: &'static str,
}

impl Client {
    const ANY: Self = Self {
        suite: None,
        group: None,
        direct: true,
        certified: false,
        alpn: vec![],
        versions: &[&TLS12, &TLS13],
        name: "host.example",
    };

    fn start(self) -> ClientConnection {
        let mut provider = (*td_tls_provider::shared()).clone();
        provider
            .cipher_suites
            .retain(|suite| self.suite.is_none_or(|only| suite.suite() == only));
        provider
            .kx_groups
            .retain(|group| self.group.is_none_or(|only| group.name() == only));
        if !self.direct {
            provider.kx_groups.insert(0, &Foreign);
        }
        let mut roots = RootCertStore::empty();
        roots
            .add(Cert::authority("root", 9, "root", 9).der().into())
            .unwrap();
        let builder = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(self.versions)
            .unwrap()
            .with_root_certificates(roots);
        let mut config = if self.certified {
            builder
                .with_client_auth_cert(chain(), private_key().into())
                .unwrap()
        } else {
            builder.with_no_client_auth()
        };
        config.alpn_protocols = self.alpn;
        ClientConnection::new(Arc::new(config), self.name.try_into().unwrap()).unwrap()
    }
}

type Served = (Established<Vec<u8>>, ClientConnection);

/// Serve `client` as host.example, and tell how each side took it.
fn accept(client: Client, alpn: Alpn, asks: bool) -> Result<Served, (Failure, rustls::Error)> {
    accept_from(Version::Tls13, client, alpn, asks)
}

fn accept_from(
    oldest: Version,
    client: Client,
    alpn: Alpn,
    asks: bool,
) -> Result<Served, (Failure, rustls::Error)> {
    let root = Cert::authority("root", 9, "root", 9).der();
    let anchors = [Anchor::from_certificate(&root).unwrap()];
    let certificates: Vec<u8> = chain().iter().flat_map(|der| der.to_vec()).collect();
    let key = mint::key(1);
    let mine = Identity {
        chain: &certificates,
        key: &key,
    };
    mine.check().unwrap();
    let service = Service {
        identity: &|asked| (asked == Asked::Name("host.example")).then_some(mine),
        oldest,
        alpn,
        clients: asks.then_some(Trust {
            anchors: Anchors::Listed(&anchors),
            now: NOW,
        }),
    };
    let mut client = client.start();
    let mut handshake = ServerHandshake::new(Entropy::system().unwrap(), vec![0; 1 << 16]);
    let mut out = vec![0; room_for(1 << 11)];
    let mut said = drain(&mut client);
    let mut refusal = None;
    loop {
        if said.is_empty() {
            said = drain(&mut client);
        }
        let mut record = next(&mut said).unwrap();
        match handshake.receive(&mut record, &service, &mut out) {
            Ok(Progress::More(more, length)) => {
                refusal = refusal.or(hear(&mut client, &out[..length]).err());
                handshake = more;
            }
            Ok(Progress::Done(established, length)) => {
                // In TLS 1.2 the server's Finished comes last.
                let last = established.connection.version() == Version::Tls12;
                assert_eq!((length > 0, said.len()), (last, 0));
                assert_eq!(client.is_handshaking(), last);
                hear(&mut client, &out[..length]).unwrap();
                assert!(!client.is_handshaking());
                return Ok((established, client));
            }
            Err(failure) => {
                let heard = hear(&mut client, &out[..failure.written]).err();
                return Err((failure, refusal.or(heard).unwrap()));
            }
        }
    }
}

#[test]
fn every_suite_and_group_is_served() {
    for (suite, ours) in [
        (
            CipherSuite::TLS13_AES_256_GCM_SHA384,
            Suite::Aes256GcmSha384,
        ),
        (
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            Suite::Aes128GcmSha256,
        ),
        (
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            Suite::ChaCha20Poly1305Sha256,
        ),
    ] {
        for (group, direct, asks) in [
            (NamedGroup::X25519, true, false),
            (NamedGroup::X25519, false, true),
            (NamedGroup::secp256r1, true, true),
            (NamedGroup::secp384r1, false, false),
        ] {
            let client = Client {
                suite: Some(suite),
                group: Some(group),
                direct,
                certified: asks,
                versions: NEWER,
                ..Client::ANY
            };
            let (established, mut client) = accept(client, Alpn::None, asks).ok().unwrap();
            assert_eq!(established.suite, ours);
            assert_eq!(client.protocol_version(), Some(ProtocolVersion::TLSv1_3));
            assert_eq!(client.negotiated_cipher_suite().unwrap().suite(), suite);
            assert_eq!(
                client.negotiated_key_exchange_group().unwrap().name(),
                group
            );
            let retried = rustls::HandshakeKind::FullWithHelloRetryRequest;
            assert_eq!(client.handshake_kind() == Some(retried), !direct);
            assert_eq!(client.peer_certificates().unwrap(), chain());
            let presented = established.peer.certificates().unwrap();
            assert_eq!(presented.is_some(), asks);
            assert!(presented.is_none_or(|all| all.eq(chain().iter().map(|der| der.as_ref()))));
            converse(established.connection, &mut client);
        }
    }
}

#[test]
fn an_older_client_is_served() {
    for (suite, ours) in [
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            Suite::Aes256GcmSha384,
        ),
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            Suite::Aes128GcmSha256,
        ),
        (
            CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            Suite::ChaCha20Poly1305Sha256,
        ),
    ] {
        // No other, as td's key needs P-256 among the client's groups.
        for (group, agreed) in [
            (None, NamedGroup::X25519),
            (Some(NamedGroup::secp256r1), NamedGroup::secp256r1),
        ] {
            let client = Client {
                suite: Some(suite),
                group,
                alpn: vec![b"http/1.1".to_vec()],
                versions: OLDER,
                ..Client::ANY
            };
            let served = accept_from(Version::Tls12, client, Alpn::Http1, false);
            let (established, mut client) = served.ok().unwrap();
            assert_eq!(established.suite, ours);
            assert_eq!(established.protocol, Some(Protocol::Http1));
            assert_eq!(client.protocol_version(), Some(ProtocolVersion::TLSv1_2));
            assert_eq!(client.negotiated_cipher_suite().unwrap().suite(), suite);
            let group = client.negotiated_key_exchange_group().unwrap().name();
            assert_eq!(group, agreed);
            assert_eq!(client.peer_certificates().unwrap(), chain());
            assert!(established.peer.certificates().unwrap().is_none());
            converse(established.connection, &mut client);
        }
    }
}

/// The newer version where the client has it, and no client certificate in the
/// older one.
#[test]
fn a_server_that_takes_both_versions() {
    let served = accept_from(Version::Tls12, Client::ANY, Alpn::None, false);
    let (established, mut client) = served.ok().unwrap();
    assert_eq!(established.connection.version(), Version::Tls13);
    converse(established.connection, &mut client);
    let older = Client {
        versions: OLDER,
        certified: true,
        ..Client::ANY
    };
    let refused = accept_from(Version::Tls12, older, Alpn::None, true);
    let (failure, theirs) = refused.err().unwrap();
    assert_eq!(failure.error, TlsError::Version);
    let told = rustls::Error::AlertReceived(AlertDescription::ProtocolVersion);
    assert_eq!(theirs, told);
}

#[test]
fn application_protocols_are_served() {
    for (offer, takes, agreed) in [
        (&["h2", "http/1.1"][..], Alpn::Http1, Some(Protocol::Http1)),
        (
            &["http/1.1", "h2"],
            Alpn::Http2OrHttp1,
            Some(Protocol::Http2),
        ),
        (&["h2"], Alpn::None, None),
        (&[], Alpn::Http1, None),
    ] {
        let client = Client {
            alpn: offer.iter().map(|name| name.as_bytes().to_vec()).collect(),
            ..Client::ANY
        };
        let (established, client) = accept(client, takes, false).ok().unwrap();
        assert_eq!(established.protocol, agreed);
        let theirs = client.alpn_protocol().map(<[u8]>::len);
        assert_eq!(
            theirs,
            agreed.map(|protocol| match protocol {
                Protocol::Http1 => 8,
                Protocol::Http2 => 2,
            })
        );
    }
}

#[test]
fn each_side_says_why_it_will_not_be_served() {
    let refused = |client, asks| {
        let (failure, theirs) = accept(client, Alpn::Http1, asks).err().unwrap();
        (failure.error, theirs)
    };
    let told = |alert| rustls::Error::AlertReceived(alert);
    let other = Client {
        name: "other.example",
        ..Client::ANY
    };
    let (ours, theirs) = refused(other, false);
    assert_eq!(ours, TlsError::Host);
    assert_eq!(theirs, told(AlertDescription::UnrecognisedName));
    let older = Client {
        versions: OLDER,
        ..Client::ANY
    };
    let (ours, theirs) = refused(older, false);
    assert_eq!(ours, TlsError::Version);
    assert_eq!(theirs, told(AlertDescription::ProtocolVersion));
    let http2 = Client {
        alpn: vec![b"h2".to_vec()],
        ..Client::ANY
    };
    let (ours, theirs) = refused(http2, false);
    assert_eq!(ours, TlsError::Protocol);
    assert_eq!(theirs, told(AlertDescription::NoApplicationProtocol));
    // The client is done by the time it hears this.
    let (ours, theirs) = refused(Client::ANY, true);
    assert_eq!(ours, TlsError::Uncertified);
    assert_eq!(theirs, told(AlertDescription::CertificateRequired));
}

/// The client's own refusal, of a name the server's certificate has not.
#[test]
fn a_client_that_refuses_the_server_is_heard() {
    let root = Cert::authority("root", 7, "root", 7).der();
    let mut roots = RootCertStore::empty();
    roots.add(root.into()).unwrap();
    let config = ClientConfig::builder_with_provider(td_tls_provider::shared())
        .with_protocol_versions(NEWER)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = "host.example".try_into().unwrap();
    let mut client = ClientConnection::new(Arc::new(config), name).unwrap();
    let certificates: Vec<u8> = chain().iter().flat_map(|der| der.to_vec()).collect();
    let key = mint::key(1);
    let mine = Identity {
        chain: &certificates,
        key: &key,
    };
    let service = Service {
        identity: &|_| Some(mine),
        oldest: Version::Tls13,
        alpn: Alpn::None,
        clients: None,
    };
    let mut out = vec![0; room_for(1 << 11)];
    let mut said = drain(&mut client);
    let mut handshake = ServerHandshake::new(Entropy::system().unwrap(), vec![0; 1 << 16]);
    let failure = loop {
        if said.is_empty() {
            said = drain(&mut client);
        }
        let mut record = next(&mut said).unwrap();
        match handshake.receive(&mut record, &service, &mut out) {
            Ok(Progress::More(more, length)) => {
                handshake = more;
                assert_eq!(hear(&mut client, &out[..length]).is_err(), length > 0);
            }
            Ok(Progress::Done(..)) => panic!("served all the same"),
            Err(failure) => break failure,
        }
    };
    assert!(matches!(failure.error, TlsError::Alert(_)));
}
