//! TLS handshakes between td-crypto's sessions and a rustls peer whose
//! handshake signatures come from `independent_signers`.
//!
//! Only signing is independent. The peer's key exchange, AEAD and transcript
//! hash are td-tls-provider's through td-crypto's policy, rustls runs both
//! ends, and the certificates' own signatures are td-primitives' P-256.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use super::{ClientConfig, ServerConfig, ServerIdentity, TlsSession, TrustStore};
use crate::certificate_fixtures::{self as f, TestKey};
use crate::independent_signers::{Corrupt, Hash, Key, Method};
use crate::pem::tests::pem;
use crate::{
    ClockHandle, IdentitySelection, PeerEvidence, TlsError, TlsProgress, TlsProtocol, TlsVersion,
    UtcClock, VerificationFailure as V,
};
use rustls::{CipherSuite as C, SignatureAlgorithm, SignatureScheme as S};
use std::io::{Cursor, Read, Write};
use std::sync::{Arc, Mutex};

const NOW: u64 = 1_800_000_000;

fn algorithm(key: Key) -> SignatureAlgorithm {
    match key {
        Key::Rsa => SignatureAlgorithm::RSA,
        Key::Ed25519 => SignatureAlgorithm::ED25519,
        _ => SignatureAlgorithm::ECDSA,
    }
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    key: Key,
    claim: S,
    method: Method,
    algorithm: SignatureAlgorithm,
    corrupt: Corrupt,
}

impl Plan {
    /// The key signing as `scheme` says.
    fn honest(key: Key, scheme: S) -> Self {
        let method = match scheme {
            S::RSA_PKCS1_SHA256 => Method::Pkcs1(Hash::Sha256),
            S::RSA_PKCS1_SHA384 => Method::Pkcs1(Hash::Sha384),
            S::RSA_PKCS1_SHA512 => Method::Pkcs1(Hash::Sha512),
            S::RSA_PSS_SHA256 => Method::Pss(Hash::Sha256),
            S::RSA_PSS_SHA384 => Method::Pss(Hash::Sha384),
            S::RSA_PSS_SHA512 => Method::Pss(Hash::Sha512),
            S::ECDSA_NISTP256_SHA256 => Method::Ecdsa(Hash::Sha256),
            S::ECDSA_NISTP384_SHA384 => Method::Ecdsa(Hash::Sha384),
            S::ECDSA_NISTP521_SHA512 => Method::Ecdsa(Hash::Sha512),
            S::ED25519 => Method::Ed25519,
            _ => panic!("no honest method for {scheme:?}"),
        };
        Self {
            key,
            claim: scheme,
            method,
            algorithm: algorithm(key),
            corrupt: Corrupt::No,
        }
    }

    /// The key signing by `method` while the handshake says `claim`.
    fn claiming(key: Key, claim: S, method: Method) -> Self {
        Self {
            key,
            claim,
            method,
            algorithm: algorithm(key),
            corrupt: Corrupt::No,
        }
    }

    fn corrupt(mut self, corrupt: Corrupt) -> Self {
        self.corrupt = corrupt;
        self
    }

    /// Advertise another algorithm, so rustls's own suite choice follows it.
    fn advertise(mut self, algorithm: SignatureAlgorithm) -> Self {
        self.algorithm = algorithm;
        self
    }

    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.key.sign(self.method, self.corrupt, message)
    }
}

#[derive(Debug, Default)]
struct Log {
    offered: Vec<Vec<S>>,
    signatures: usize,
}

#[derive(Debug)]
struct PeerKey {
    plan: Plan,
    log: Arc<Mutex<Log>>,
}

#[derive(Debug)]
struct PeerSigner {
    plan: Plan,
    log: Arc<Mutex<Log>>,
}

impl rustls::sign::SigningKey for PeerKey {
    // Signs whatever is offered, so a test controls the claimed scheme.
    fn choose_scheme(&self, offered: &[S]) -> Option<Box<dyn rustls::sign::Signer>> {
        self.log.lock().unwrap().offered.push(offered.to_vec());
        Some(Box::new(PeerSigner {
            plan: self.plan,
            log: self.log.clone(),
        }))
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        self.plan.algorithm
    }
}

impl rustls::sign::Signer for PeerSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        self.log.lock().unwrap().signatures += 1;
        Ok(self.plan.sign(message))
    }

    fn scheme(&self) -> S {
        self.plan.claim
    }
}

// ---- Certificates, configurations and transport ----

struct Clock;
impl UtcClock for Clock {
    fn now(&self) -> Option<u64> {
        Some(NOW)
    }
}

#[derive(Debug)]
struct Time;
impl rustls::time_provider::TimeProvider for Time {
    fn current_time(&self) -> Option<rustls::pki_types::UnixTime> {
        Some(rustls::pki_types::UnixTime::since_unix_epoch(
            std::time::Duration::from_secs(NOW),
        ))
    }
}

#[derive(Debug)]
struct ServerResolves(Arc<rustls::sign::CertifiedKey>);
impl rustls::server::ResolvesServerCert for ServerResolves {
    fn resolve(
        &self,
        _hello: rustls::server::ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

#[derive(Debug)]
struct ClientResolves(Arc<rustls::sign::CertifiedKey>);
impl rustls::client::ResolvesClientCert for ClientResolves {
    fn resolve(&self, _hints: &[&[u8]], _schemes: &[S]) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// A P-256 root (td-primitives signs the certificates; only the handshake
/// signatures are under test) and its trust store.
struct Authority {
    key: TestKey,
    root: Vec<u8>,
    trust: TrustStore,
}

impl Authority {
    fn native(&self) -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.root.clone().into()).unwrap();
        roots
    }
}

fn authority() -> Authority {
    let key = TestKey::generate();
    let root = f::make(&key, &key, &f::Parameters::new(true)).unwrap();
    let trust = TrustStore::from_pem(&pem("CERTIFICATE", &root)).unwrap();
    Authority { key, root, trust }
}

/// A `localhost` leaf for `key`, for server or client authentication.
fn leaf(authority: &Authority, key: Key, client: bool) -> Vec<u8> {
    let mut parameters = f::Parameters::new(false);
    if client {
        parameters.extensions[3] =
            f::extension(0x25, false, f::seq(&[f::oid(&[0x2b, 6, 1, 5, 5, 7, 3, 2])]));
    }
    f::build(key.spki(), f::signature_algorithm(), &parameters, |body| {
        authority.key.sign(body)
    })
    .unwrap()
}

fn certified(
    certificate: Vec<u8>,
    plan: Plan,
    log: &Arc<Mutex<Log>>,
) -> Arc<rustls::sign::CertifiedKey> {
    Arc::new(rustls::sign::CertifiedKey::new(
        vec![certificate.into()],
        Arc::new(PeerKey {
            plan,
            log: log.clone(),
        }),
    ))
}

/// td-crypto's policy provider, its suites cut to `suite` when given: the
/// peer's key exchange and AEAD.
fn peer_provider(suite: Option<C>) -> Arc<rustls::crypto::CryptoProvider> {
    let mut provider = crate::tls_policy::provider().unwrap();
    if let Some(suite) = suite {
        provider
            .cipher_suites
            .retain(|candidate| candidate.suite() == suite);
        assert_eq!(provider.cipher_suites.len(), 1);
    }
    Arc::new(provider)
}

#[derive(Debug, PartialEq)]
enum Failure {
    Local(TlsError),
    Peer(rustls::Error),
}

fn drain(session: &mut TlsSession, peer: &mut rustls::Connection) -> Result<(), Failure> {
    let mut buffer = [0u8; 4096];
    while session.status().ciphertext_pending != 0 {
        let count = session
            .drain_ciphertext(&mut buffer)
            .map_err(Failure::Local)?;
        let mut input = Cursor::new(&buffer[..count]);
        while (input.position() as usize) < count {
            assert!(peer.read_tls(&mut input).unwrap() > 0);
            peer.process_new_packets().map_err(Failure::Peer)?;
        }
    }
    Ok(())
}

fn pump(session: &mut TlsSession, peer: &mut rustls::Connection) -> Result<(), Failure> {
    drain(session, peer)?;
    let mut wire = Vec::new();
    while peer.wants_write() {
        peer.write_tls(&mut wire).unwrap();
    }
    let mut offset = 0;
    while offset < wire.len() {
        let end =
            offset + 5 + usize::from(u16::from_be_bytes([wire[offset + 3], wire[offset + 4]]));
        loop {
            match session
                .receive_record(&wire[offset..end], false)
                .map_err(Failure::Local)?
            {
                TlsProgress::Bytes(count) => {
                    assert_eq!(count, end - offset);
                    break;
                }
                TlsProgress::Blocked(crate::BlockedOn::DrainCiphertext) => drain(session, peer)?,
                other => panic!("unexpected record progress {other:?}"),
            }
        }
        offset = end;
        drain(session, peer)?;
    }
    Ok(())
}

fn handshake(session: &mut TlsSession, peer: &mut rustls::Connection) -> Result<(), Failure> {
    for _ in 0..32 {
        pump(session, peer)?;
        if session.status().handshake.is_some()
            && !peer.is_handshaking()
            && !peer.wants_write()
            && session.status().ciphertext_pending == 0
        {
            return Ok(());
        }
    }
    panic!("handshake turn ceiling")
}

/// Application data both ways over an established pair.
fn exchange(session: &mut TlsSession, peer: &mut rustls::Connection) {
    let outbound = b"from td-crypto";
    assert_eq!(
        session.queue_plaintext(outbound),
        Ok(TlsProgress::Bytes(outbound.len()))
    );
    drain(session, peer).unwrap();
    let mut received = [0u8; 14];
    peer.reader().read_exact(&mut received).unwrap();
    assert_eq!(&received, outbound);
    let inbound = b"from the peer";
    peer.writer().write_all(inbound).unwrap();
    pump(session, peer).unwrap();
    let mut received = [0u8; 13];
    assert_eq!(
        session.read_plaintext(&mut received),
        Ok(TlsProgress::Bytes(inbound.len()))
    );
    assert_eq!(&received, inbound);
}

#[derive(Debug)]
struct Negotiated {
    version: TlsVersion,
    suite: C,
    group: rustls::NamedGroup,
    offered: Vec<S>,
    signatures: usize,
    peer: PeerEvidence,
}

fn version_of(version: &rustls::SupportedProtocolVersion) -> TlsVersion {
    if version.version == rustls::ProtocolVersion::TLSv1_2 {
        TlsVersion::V12
    } else {
        TlsVersion::V13
    }
}

fn negotiated(
    session: &mut TlsSession,
    peer: &mut rustls::Connection,
    log: &Arc<Mutex<Log>>,
) -> Result<Negotiated, Failure> {
    handshake(session, peer)?;
    exchange(session, peer);
    let info = session.status().handshake.unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log.offered.len(), 1);
    Ok(Negotiated {
        version: info.version,
        suite: peer.negotiated_cipher_suite().unwrap().suite(),
        group: peer.negotiated_key_exchange_group().unwrap().name(),
        offered: log.offered[0].clone(),
        signatures: log.signatures,
        peer: info.peer,
    })
}

/// td-crypto's outbound session against a peer server signing by `plan`.
fn as_client(
    version: &'static rustls::SupportedProtocolVersion,
    suite: Option<C>,
    plan: Plan,
    certificate_key: Key,
) -> Result<Negotiated, Failure> {
    let authority = authority();
    let log = Arc::new(Mutex::new(Log::default()));
    let key = certified(leaf(&authority, certificate_key, false), plan, &log);
    let server = rustls::ServerConfig::builder_with_details(peer_provider(suite), Arc::new(Time))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(ServerResolves(key)));
    let mut peer =
        rustls::Connection::Server(rustls::ServerConnection::new(Arc::new(server)).unwrap());
    let config = ClientConfig::new(
        &authority.trust,
        Arc::new(ClockHandle::new(Clock)),
        TlsProtocol::Smtp,
    )
    .unwrap();
    let mut session = TlsSession::client(Arc::new(config), "localhost").unwrap();
    let result = negotiated(&mut session, &mut peer, &log);
    if result.is_err() {
        assert_eq!(session.status().handshake, None);
    }
    result
}

/// td-crypto's inbound session, requiring a client certificate under the
/// authority, against a peer client proving its key by `plan`.
fn as_server(
    version: &'static rustls::SupportedProtocolVersion,
    plan: Plan,
    certificate_key: Key,
) -> Result<(Negotiated, Vec<u8>), Failure> {
    let authority = authority();
    let identity_key = crate::certificate_fixtures::TestKey::generate_pkcs8().unwrap();
    let identity_leaf = f::make(
        &TestKey::from_pkcs8(&identity_key).unwrap(),
        &authority.key,
        &f::Parameters::new(false),
    )
    .unwrap();
    let identity = ServerIdentity::from_pem(
        &[
            pem("CERTIFICATE", &identity_leaf),
            pem("CERTIFICATE", &authority.root),
        ]
        .concat(),
        &pem("PRIVATE KEY", &identity_key),
        &["localhost"],
        Some(NOW),
    )
    .unwrap();
    let config = ServerConfig::new(
        &[Arc::new(identity)],
        TlsProtocol::Smtp,
        IdentitySelection::MatchPresentName,
        Some(&authority.trust),
        Arc::new(ClockHandle::new(Clock)),
    )
    .unwrap();
    let mut session = TlsSession::server(Arc::new(config)).unwrap();
    let log = Arc::new(Mutex::new(Log::default()));
    let client_leaf = leaf(&authority, certificate_key, true);
    let key = certified(client_leaf.clone(), plan, &log);
    let client = rustls::ClientConfig::builder_with_details(peer_provider(None), Arc::new(Time))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_root_certificates(authority.native())
        .with_client_cert_resolver(Arc::new(ClientResolves(key)));
    let mut peer = rustls::Connection::Client(
        rustls::ClientConnection::new(Arc::new(client), "localhost".try_into().unwrap()).unwrap(),
    );
    let result = negotiated(&mut session, &mut peer, &log);
    if result.is_err() {
        assert_eq!(session.status().handshake, None);
    }
    result.map(|negotiated| (negotiated, client_leaf))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Client,
    Server,
}

/// The rustls error behind a refusal: the same handshake between plain
/// rustls connections, the verifying side holding td-crypto's policy
/// provider and webpki verifier as its configurations do, and the other
/// side signing by `plan`. td-crypto maps this error to its own.
fn native_refusal(
    verifier: Side,
    version: &'static rustls::SupportedProtocolVersion,
    suite: Option<C>,
    plan: Plan,
    certificate_key: Key,
) -> rustls::Error {
    let authority = authority();
    let log = Arc::new(Mutex::new(Log::default()));
    let policy = Arc::new(crate::tls_policy::provider().unwrap());
    let roots = Arc::new(authority.native());
    let (client, server) = match verifier {
        Side::Client => {
            let key = certified(leaf(&authority, certificate_key, false), plan, &log);
            let server =
                rustls::ServerConfig::builder_with_details(peer_provider(suite), Arc::new(Time))
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_no_client_auth()
                    .with_cert_resolver(Arc::new(ServerResolves(key)));
            let client = rustls::ClientConfig::builder_with_details(policy, Arc::new(Time))
                .with_protocol_versions(&[version])
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            (client, server)
        }
        Side::Server => {
            let identity = TestKey::generate_pkcs8().unwrap();
            let identity_leaf = f::make(
                &TestKey::from_pkcs8(&identity).unwrap(),
                &authority.key,
                &f::Parameters::new(false),
            )
            .unwrap();
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                roots.clone(),
                policy.clone(),
            )
            .build()
            .unwrap();
            let server = rustls::ServerConfig::builder_with_details(policy, Arc::new(Time))
                .with_protocol_versions(&[version])
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(
                    vec![identity_leaf.into()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(identity).into(),
                )
                .unwrap();
            let key = certified(leaf(&authority, certificate_key, true), plan, &log);
            let client =
                rustls::ClientConfig::builder_with_details(peer_provider(suite), Arc::new(Time))
                    .with_protocol_versions(&[version])
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_client_cert_resolver(Arc::new(ClientResolves(key)));
            (client, server)
        }
    };
    let mut client =
        rustls::ClientConnection::new(Arc::new(client), "localhost".try_into().unwrap()).unwrap();
    let mut server = rustls::ServerConnection::new(Arc::new(server)).unwrap();
    for _ in 0..32 {
        let mut wire = Vec::new();
        while client.wants_write() {
            client.write_tls(&mut wire).unwrap();
        }
        let mut input = Cursor::new(&wire);
        while (input.position() as usize) < wire.len() {
            server.read_tls(&mut input).unwrap();
            if let Err(error) = server.process_new_packets() {
                assert_eq!(verifier, Side::Server, "{error:?}");
                return error;
            }
        }
        let mut wire = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut wire).unwrap();
        }
        let mut input = Cursor::new(&wire);
        while (input.position() as usize) < wire.len() {
            client.read_tls(&mut input).unwrap();
            if let Err(error) = client.process_new_packets() {
                assert_eq!(verifier, Side::Client, "{error:?}");
                return error;
            }
        }
    }
    panic!("{plan:?} was not refused")
}

const TLS12: &rustls::SupportedProtocolVersion = &rustls::version::TLS12;
const TLS13: &rustls::SupportedProtocolVersion = &rustls::version::TLS13;

fn assert_client_accepts(
    version: &'static rustls::SupportedProtocolVersion,
    suite: C,
    plan: Plan,
) -> Negotiated {
    let outcome = as_client(version, Some(suite), plan, plan.key)
        .unwrap_or_else(|failure| panic!("{plan:?} {suite:?}: {failure:?}"));
    assert_eq!(outcome.version, version_of(version), "{plan:?}");
    assert_eq!(outcome.suite, suite, "{plan:?}");
    assert_eq!(outcome.group, rustls::NamedGroup::secp384r1, "{plan:?}");
    assert_eq!(outcome.signatures, 1, "{plan:?}");
    assert_eq!(outcome.peer, PeerEvidence::VerifiedServerName);
    outcome
}

// ---- Tests ----

#[test]
fn td_client_verifies_independent_rsa_handshakes_in_tls12() {
    for suite in [
        C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        C::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    ] {
        for scheme in [
            S::RSA_PKCS1_SHA256,
            S::RSA_PKCS1_SHA384,
            S::RSA_PKCS1_SHA512,
            S::RSA_PSS_SHA256,
            S::RSA_PSS_SHA384,
            S::RSA_PSS_SHA512,
        ] {
            let outcome = assert_client_accepts(TLS12, suite, Plan::honest(Key::Rsa, scheme));
            assert!(outcome.offered.contains(&scheme), "{scheme:?}");
        }
    }
}

#[test]
fn td_client_verifies_independent_ecdsa_and_ed25519_handshakes_in_tls12() {
    for (key, scheme, suite) in [
        (
            Key::P256,
            S::ECDSA_NISTP256_SHA256,
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ),
        (
            Key::P384,
            S::ECDSA_NISTP384_SHA384,
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        ),
        (
            Key::P521,
            S::ECDSA_NISTP521_SHA512,
            C::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        ),
        (
            Key::Ed25519,
            S::ED25519,
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        ),
    ] {
        let outcome = assert_client_accepts(TLS12, suite, Plan::honest(key, scheme));
        assert!(outcome.offered.contains(&scheme), "{scheme:?}");
    }
}

#[test]
fn td_client_verifies_every_admitted_tls13_scheme() {
    for (index, (key, scheme)) in [
        (Key::P256, S::ECDSA_NISTP256_SHA256),
        (Key::P384, S::ECDSA_NISTP384_SHA384),
        (Key::P521, S::ECDSA_NISTP521_SHA512),
        (Key::Ed25519, S::ED25519),
        (Key::Rsa, S::RSA_PSS_SHA256),
        (Key::Rsa, S::RSA_PSS_SHA384),
        (Key::Rsa, S::RSA_PSS_SHA512),
    ]
    .into_iter()
    .enumerate()
    {
        let suite = [
            C::TLS13_AES_256_GCM_SHA384,
            C::TLS13_AES_128_GCM_SHA256,
            C::TLS13_CHACHA20_POLY1305_SHA256,
        ][index % 3];
        let outcome = assert_client_accepts(TLS13, suite, Plan::honest(key, scheme));
        assert!(outcome.offered.contains(&scheme), "{scheme:?}");
    }
}

/// Why a handshake signature is refused: rustls's own error, and td-crypto's
/// fixed mapping of it.
#[derive(Clone, Copy, Debug)]
enum Reason {
    /// webpki's signature check failed.
    BadSignature,
    /// The scheme's first verifier (TLS 1.3) or every verifier (TLS 1.2)
    /// names another key algorithm than the certificate's.
    KeyAlgorithm,
    /// A scheme the verifier did not advertise, or not one TLS 1.3 signs
    /// handshakes with.
    Unadvertised,
    /// A TLS 1.2 key exchange signed by another algorithm than the suite's.
    SuiteAlgorithm,
}

impl Reason {
    fn local(self) -> TlsError {
        match self {
            Reason::BadSignature => TlsError::Verification(V::Signature),
            Reason::KeyAlgorithm => TlsError::Verification(V::Other),
            Reason::Unadvertised | Reason::SuiteAlgorithm => TlsError::Protocol,
        }
    }

    fn native(self, error: &rustls::Error) -> bool {
        use rustls::{CertificateError as E, PeerMisbehaved as P};
        match self {
            Reason::BadSignature => {
                matches!(error, rustls::Error::InvalidCertificate(E::BadSignature))
            }
            Reason::KeyAlgorithm => matches!(
                error,
                rustls::Error::InvalidCertificate(
                    E::UnsupportedSignatureAlgorithmForPublicKeyContext { .. }
                )
            ),
            Reason::Unadvertised => matches!(
                error,
                rustls::Error::PeerMisbehaved(P::SignedHandshakeWithUnadvertisedSigScheme)
            ),
            Reason::SuiteAlgorithm => matches!(
                error,
                rustls::Error::PeerMisbehaved(P::SignedKxWithWrongAlgorithm)
            ),
        }
    }
}

/// td-crypto's session on `verifier`'s side refuses the peer's signature
/// with `reason`'s error, and plain rustls with td-crypto's policy refuses
/// the same handshake for that reason.
fn assert_refused(
    verifier: Side,
    version: &'static rustls::SupportedProtocolVersion,
    suite: Option<C>,
    plan: Plan,
    certificate_key: Key,
    reason: Reason,
) {
    let local = match verifier {
        Side::Client => as_client(version, suite, plan, certificate_key).map(|_| ()),
        Side::Server => as_server(version, plan, certificate_key).map(|_| ()),
    };
    assert_eq!(local, Err(Failure::Local(reason.local())), "{plan:?}");
    let native = native_refusal(verifier, version, suite, plan, certificate_key);
    assert!(reason.native(&native), "{plan:?}: {native:?}");
}

fn ecdsa(hash: Hash) -> Method {
    Method::Ecdsa(hash)
}

#[test]
fn td_client_refuses_corrupted_handshake_signatures() {
    for (version, suite, plan) in [
        (
            TLS12,
            C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            Plan::honest(Key::Rsa, S::RSA_PKCS1_SHA256),
        ),
        (
            TLS12,
            C::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            Plan::honest(Key::Rsa, S::RSA_PSS_SHA384),
        ),
        (
            TLS12,
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            Plan::honest(Key::P384, S::ECDSA_NISTP384_SHA384),
        ),
        (
            TLS12,
            C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            Plan::honest(Key::Ed25519, S::ED25519),
        ),
        (
            TLS13,
            C::TLS13_AES_128_GCM_SHA256,
            Plan::honest(Key::P256, S::ECDSA_NISTP256_SHA256),
        ),
        (
            TLS13,
            C::TLS13_AES_256_GCM_SHA384,
            Plan::honest(Key::P521, S::ECDSA_NISTP521_SHA512),
        ),
        (
            TLS13,
            C::TLS13_CHACHA20_POLY1305_SHA256,
            Plan::honest(Key::Ed25519, S::ED25519),
        ),
        (
            TLS13,
            C::TLS13_AES_256_GCM_SHA384,
            Plan::honest(Key::Rsa, S::RSA_PSS_SHA512),
        ),
    ] {
        for corrupt in [Corrupt::First, Corrupt::Second] {
            let plan = plan.corrupt(corrupt);
            assert_refused(
                Side::Client,
                version,
                Some(suite),
                plan,
                plan.key,
                Reason::BadSignature,
            );
        }
    }
}

#[test]
fn td_client_tls13_binds_curve_hash_and_scheme() {
    use Reason::{BadSignature as Bad, KeyAlgorithm as Key_, Unadvertised as Not};
    for (plan, reason) in [
        // A key on one curve claiming another curve's scheme.
        (
            Plan::claiming(Key::P384, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
            Key_,
        ),
        (
            Plan::claiming(Key::P256, S::ECDSA_NISTP384_SHA384, ecdsa(Hash::Sha384)),
            Key_,
        ),
        (
            Plan::claiming(Key::P521, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
            Key_,
        ),
        (
            Plan::claiming(Key::P521, S::ECDSA_NISTP384_SHA384, ecdsa(Hash::Sha384)),
            Key_,
        ),
        (
            Plan::claiming(Key::P256, S::ECDSA_NISTP521_SHA512, ecdsa(Hash::Sha512)),
            Key_,
        ),
        // The right curve and scheme over another hash.
        (
            Plan::claiming(Key::P256, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha384)),
            Bad,
        ),
        (
            Plan::claiming(Key::Rsa, S::RSA_PSS_SHA256, Method::Pss(Hash::Sha384)),
            Bad,
        ),
        // PSS claimed, PKCS#1 v1.5 padding sent.
        (
            Plan::claiming(Key::Rsa, S::RSA_PSS_SHA256, Method::Pkcs1(Hash::Sha256)),
            Bad,
        ),
        // PSS with a salt other than the hash's length.
        (
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA256,
                Method::PssSalt(Hash::Sha256, 0),
            ),
            Bad,
        ),
        (
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA384,
                Method::PssSalt(Hash::Sha384, 49),
            ),
            Bad,
        ),
        // PKCS#1 v1.5, which TLS 1.3 does not sign handshakes with.
        (Plan::honest(Key::Rsa, S::RSA_PKCS1_SHA256), Not),
        // Another key type's scheme.
        (
            Plan::claiming(Key::Ed25519, S::ECDSA_NISTP256_SHA256, Method::Ed25519),
            Key_,
        ),
        (
            Plan::claiming(Key::P256, S::ED25519, ecdsa(Hash::Sha512)),
            Key_,
        ),
        (
            Plan::claiming(Key::P256, S::RSA_PSS_SHA256, ecdsa(Hash::Sha256)),
            Key_,
        ),
        // Schemes the client never offered.
        (
            Plan::claiming(Key::P256, S::ECDSA_SHA1_Legacy, ecdsa(Hash::Sha256)),
            Not,
        ),
        (
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA1, Method::Pkcs1(Hash::Sha256)),
            Not,
        ),
        (
            Plan::claiming(Key::P256, S::ED448, ecdsa(Hash::Sha256)),
            Not,
        ),
    ] {
        let suite = Some(C::TLS13_AES_128_GCM_SHA256);
        assert_refused(Side::Client, TLS13, suite, plan, plan.key, reason);
    }
}

/// TLS 1.2 ECDSA schemes name a hash, not a curve: td-crypto's mapping
/// (TLS.md, ADMITTED_MAPPINGS) lets an ECDSA key on any admitted curve sign
/// under any admitted ECDSA scheme. This pins that contract, and the
/// refusals TLS 1.2 does make.
#[test]
fn td_client_tls12_binds_hash_not_curve() {
    let ecdsa_suite = C::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256;
    let rsa_suite = C::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256;
    for plan in [
        Plan::claiming(Key::P384, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
        Plan::claiming(Key::P256, S::ECDSA_NISTP384_SHA384, ecdsa(Hash::Sha384)),
        Plan::claiming(Key::P521, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
        Plan::claiming(Key::P384, S::ECDSA_NISTP521_SHA512, ecdsa(Hash::Sha512)),
    ] {
        assert_client_accepts(TLS12, ecdsa_suite, plan);
    }
    for (suite, plan, certificate, reason) in [
        // The scheme's hash still binds.
        (
            ecdsa_suite,
            Plan::claiming(Key::P256, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha384)),
            Key::P256,
            Reason::BadSignature,
        ),
        // RSA: the scheme's hash and padding bind, and PSS's salt length.
        (
            rsa_suite,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA256, Method::Pkcs1(Hash::Sha384)),
            Key::Rsa,
            Reason::BadSignature,
        ),
        (
            rsa_suite,
            Plan::claiming(Key::Rsa, S::RSA_PSS_SHA256, Method::Pkcs1(Hash::Sha256)),
            Key::Rsa,
            Reason::BadSignature,
        ),
        (
            rsa_suite,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA256, Method::Pss(Hash::Sha256)),
            Key::Rsa,
            Reason::BadSignature,
        ),
        (
            rsa_suite,
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA512,
                Method::PssSalt(Hash::Sha512, 0),
            ),
            Key::Rsa,
            Reason::BadSignature,
        ),
        (
            rsa_suite,
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA256,
                Method::PssSalt(Hash::Sha256, 33),
            ),
            Key::Rsa,
            Reason::BadSignature,
        ),
        // An RSA signature in an ECDHE-ECDSA suite, and the reverse.
        (
            ecdsa_suite,
            Plan::honest(Key::Rsa, S::RSA_PKCS1_SHA256).advertise(SignatureAlgorithm::ECDSA),
            Key::Rsa,
            Reason::SuiteAlgorithm,
        ),
        (
            rsa_suite,
            Plan::honest(Key::P256, S::ECDSA_NISTP256_SHA256).advertise(SignatureAlgorithm::RSA),
            Key::P256,
            Reason::SuiteAlgorithm,
        ),
        // A scheme of the suite's kind that does not fit the certificate key.
        (
            ecdsa_suite,
            Plan::claiming(Key::P256, S::ED25519, ecdsa(Hash::Sha512)),
            Key::P256,
            Reason::KeyAlgorithm,
        ),
        // Schemes the client never offered.
        (
            ecdsa_suite,
            Plan::claiming(Key::P256, S::ECDSA_SHA1_Legacy, ecdsa(Hash::Sha256)),
            Key::P256,
            Reason::Unadvertised,
        ),
        (
            rsa_suite,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA1, Method::Pkcs1(Hash::Sha256)),
            Key::Rsa,
            Reason::Unadvertised,
        ),
    ] {
        assert_refused(Side::Client, TLS12, Some(suite), plan, certificate, reason);
    }
}

#[test]
fn td_server_verifies_independent_client_proofs() {
    let mut cases = Vec::new();
    for scheme in [
        S::RSA_PKCS1_SHA256,
        S::RSA_PKCS1_SHA384,
        S::RSA_PKCS1_SHA512,
        S::RSA_PSS_SHA256,
        S::RSA_PSS_SHA384,
        S::RSA_PSS_SHA512,
    ] {
        cases.push((TLS12, Plan::honest(Key::Rsa, scheme)));
    }
    for scheme in [S::RSA_PSS_SHA256, S::RSA_PSS_SHA384, S::RSA_PSS_SHA512] {
        cases.push((TLS13, Plan::honest(Key::Rsa, scheme)));
    }
    for version in [TLS12, TLS13] {
        for (key, scheme) in [
            (Key::P256, S::ECDSA_NISTP256_SHA256),
            (Key::P384, S::ECDSA_NISTP384_SHA384),
            (Key::P521, S::ECDSA_NISTP521_SHA512),
            (Key::Ed25519, S::ED25519),
        ] {
            cases.push((version, Plan::honest(key, scheme)));
        }
    }
    // TLS 1.2 binds the hash, not the curve, here too.
    cases.push((
        TLS12,
        Plan::claiming(Key::P384, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
    ));
    for (version, plan) in cases {
        let (outcome, leaf) = as_server(version, plan, plan.key)
            .unwrap_or_else(|failure| panic!("{plan:?}: {failure:?}"));
        assert_eq!(outcome.version, version_of(version), "{plan:?}");
        // The server's own preference picks, for its P-256 identity.
        let suite = if version == TLS12 {
            C::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384
        } else {
            C::TLS13_AES_256_GCM_SHA384
        };
        assert_eq!(outcome.suite, suite, "{plan:?}");
        assert_eq!(outcome.group, rustls::NamedGroup::secp384r1, "{plan:?}");
        assert_eq!(outcome.signatures, 1, "{plan:?}");
        assert!(outcome.offered.contains(&plan.claim), "{plan:?}");
        assert_eq!(
            outcome.peer,
            PeerEvidence::VerifiedClientLeaf(Hash::Sha256.digest(&[&leaf]).try_into().unwrap())
        );
    }
}

#[test]
fn td_server_refuses_corrupted_and_mismatched_client_proofs() {
    use Reason::{BadSignature as Bad, KeyAlgorithm as Key_, Unadvertised as Not};
    for (version, plan, reason) in [
        (
            TLS12,
            Plan::honest(Key::Rsa, S::RSA_PKCS1_SHA512).corrupt(Corrupt::First),
            Bad,
        ),
        (
            TLS12,
            Plan::honest(Key::P521, S::ECDSA_NISTP521_SHA512).corrupt(Corrupt::Second),
            Bad,
        ),
        (
            TLS12,
            Plan::honest(Key::Ed25519, S::ED25519).corrupt(Corrupt::Second),
            Bad,
        ),
        (
            TLS13,
            Plan::honest(Key::Rsa, S::RSA_PSS_SHA384).corrupt(Corrupt::First),
            Bad,
        ),
        (
            TLS13,
            Plan::honest(Key::P384, S::ECDSA_NISTP384_SHA384).corrupt(Corrupt::First),
            Bad,
        ),
        (
            TLS13,
            Plan::honest(Key::Ed25519, S::ED25519).corrupt(Corrupt::First),
            Bad,
        ),
        (
            TLS13,
            Plan::claiming(Key::P384, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha256)),
            Key_,
        ),
        (
            TLS13,
            Plan::claiming(Key::P256, S::ECDSA_NISTP521_SHA512, ecdsa(Hash::Sha512)),
            Key_,
        ),
        (
            TLS13,
            Plan::claiming(Key::P256, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha384)),
            Bad,
        ),
        (
            TLS13,
            Plan::claiming(Key::Ed25519, S::ECDSA_NISTP256_SHA256, Method::Ed25519),
            Key_,
        ),
        (
            TLS13,
            Plan::claiming(Key::Rsa, S::RSA_PSS_SHA256, Method::Pkcs1(Hash::Sha256)),
            Bad,
        ),
        (TLS13, Plan::honest(Key::Rsa, S::RSA_PKCS1_SHA256), Not),
        (
            TLS13,
            Plan::claiming(Key::P256, S::ECDSA_SHA1_Legacy, ecdsa(Hash::Sha256)),
            Not,
        ),
        (
            TLS12,
            Plan::claiming(Key::P256, S::ECDSA_NISTP256_SHA256, ecdsa(Hash::Sha512)),
            Bad,
        ),
        (
            TLS12,
            Plan::claiming(Key::P256, S::ED25519, ecdsa(Hash::Sha512)),
            Key_,
        ),
        (
            TLS12,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA1, Method::Pkcs1(Hash::Sha256)),
            Not,
        ),
        (
            TLS12,
            Plan::claiming(Key::P256, S::ED448, ecdsa(Hash::Sha256)),
            Not,
        ),
        (
            TLS13,
            Plan::claiming(Key::P256, S::ED448, ecdsa(Hash::Sha256)),
            Not,
        ),
        (
            TLS12,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA256, Method::Pkcs1(Hash::Sha384)),
            Bad,
        ),
        (
            TLS12,
            Plan::claiming(Key::Rsa, S::RSA_PSS_SHA384, Method::Pkcs1(Hash::Sha384)),
            Bad,
        ),
        (
            TLS12,
            Plan::claiming(Key::Rsa, S::RSA_PKCS1_SHA384, Method::Pss(Hash::Sha384)),
            Bad,
        ),
        (
            TLS12,
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA256,
                Method::PssSalt(Hash::Sha256, 0),
            ),
            Bad,
        ),
        (
            TLS13,
            Plan::claiming(
                Key::Rsa,
                S::RSA_PSS_SHA512,
                Method::PssSalt(Hash::Sha512, 65),
            ),
            Bad,
        ),
        (
            TLS12,
            Plan::honest(Key::Rsa, S::RSA_PSS_SHA256).corrupt(Corrupt::Second),
            Bad,
        ),
    ] {
        assert_refused(Side::Server, version, None, plan, plan.key, reason);
    }
}
