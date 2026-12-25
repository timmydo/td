//! td-tls's client against Rustls's server: every suite and group, both
//! directions of data, key updates, and each refusing what it should. The
//! sources are mounted, not depended on, as this crate's manifest and lock are
//! pinned (builder/src/crypto_policy.rs).
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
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
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::version::{TLS12, TLS13};
use rustls::{AlertDescription, CipherSuite, NamedGroup, ProtocolVersion, RootCertStore};
use rustls::{ServerConfig, ServerConnection};
use std::io::{Read, Write};
use std::sync::Arc;
use td_tls::{
    frame, Alpn, ClientHandshake, Connection, Entropy, Error as TlsError, Established, Failure,
    Progress, Protocol, Received, Suite, Trust, MAX_CONTENT, MAX_FLIGHT, MAX_RECORD,
};

const OLDER: &[&rustls::SupportedProtocolVersion] = &[&TLS12];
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
        versions: &[&TLS13],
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

/// Everything the server has to say.
fn drain(server: &mut ServerConnection) -> Vec<u8> {
    let mut bytes = vec![];
    while server.wants_write() {
        server.write_tls(&mut bytes).unwrap();
    }
    bytes
}

fn hear(server: &mut ServerConnection, mut bytes: &[u8]) -> Result<(), rustls::Error> {
    while !bytes.is_empty() {
        server.read_tls(&mut bytes).unwrap();
        server.process_new_packets()?;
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
    let root = Cert::authority("root", 9, "root", 9).der();
    let anchors = [Anchor::from_certificate(&root).unwrap()];
    let trust = Trust {
        anchors: &anchors,
        now: NOW,
    };
    let mut server = server.start();
    let mut out = [0; MAX_FLIGHT];
    let (mut handshake, length) = ClientHandshake::start(
        &ServerName::parse(name).unwrap(),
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

/// What the client reads from the server's records, all of them.
fn read(connection: &mut Connection, mut said: Vec<u8>) -> Vec<u8> {
    let mut data = vec![];
    while let Some(mut record) = next(&mut said) {
        match connection.receive(&mut record, &mut [0; 64]).unwrap() {
            Received::Data(bytes) => data.extend_from_slice(bytes),
            Received::Nothing => {}
            Received::Closed => assert!(said.is_empty()),
        }
    }
    data
}

fn write(connection: &mut Connection, server: &mut ServerConnection, data: &[u8]) -> Vec<u8> {
    let mut out = vec![0; MAX_CONTENT + Connection::ROOM];
    let mut heard = vec![];
    for part in data.chunks(MAX_CONTENT) {
        let length = connection.send(part, &mut out).unwrap();
        hear(server, &out[..length]).unwrap();
        let mut plain = vec![0; part.len()];
        server.reader().read_exact(&mut plain).unwrap();
        heard.extend(plain);
    }
    heard
}

/// Data both ways, across key updates of either side, to an orderly close.
fn converse(done: Done) {
    let (established, mut server, said) = done;
    let mut connection = established.connection;
    // Rustls's tickets are among this, and are dropped.
    assert_eq!(read(&mut connection, said), b"");
    let long: Vec<u8> = (0..40_000u32).map(|n| (n % 251) as u8).collect();
    for round in 0..2 {
        assert_eq!(
            write(&mut connection, &mut server, b"question"),
            b"question"
        );
        assert_eq!(write(&mut connection, &mut server, &long), long);
        for part in long.chunks(30_000) {
            server.writer().write_all(part).unwrap();
        }
        let said = drain(&mut server);
        assert_eq!(read(&mut connection, said), long, "{round}");
        // Asks for ours in return.
        server.refresh_traffic_keys().unwrap();
        let said = drain(&mut server);
        assert_eq!(read(&mut connection, said), b"");
    }
    server.send_close_notify();
    let said = drain(&mut server);
    read(&mut connection, said);
    assert!(connection.is_peer_closed());
    let mut out = [0; 64];
    let length = connection.close(&mut out).unwrap();
    hear(&mut server, &out[..length]).unwrap();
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
            let done = connect(server, "host.example", Alpn::None).ok().unwrap();
            assert_eq!(done.0.suite, ours);
            let server = &done.1;
            assert_eq!(server.protocol_version(), Some(ProtocolVersion::TLSv1_3));
            assert_eq!(server.negotiated_cipher_suite().unwrap().suite(), suite);
            assert_eq!(
                server.negotiated_key_exchange_group().unwrap().name(),
                group
            );
            assert_eq!(server.server_name(), Some("host.example"));
            // Asked for a certificate, the client had none.
            assert!(server.peer_certificates().is_none());
            let presented = done.0.peer.certificates().unwrap();
            assert!(presented.eq(chain().iter().map(|der| der.as_ref())));
            converse(done);
        }
    }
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
    assert_eq!(ours, TlsError::Certificate(Error::Name));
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
