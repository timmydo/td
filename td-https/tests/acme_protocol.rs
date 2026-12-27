#![deny(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
extern crate alloc as td_std;
use td_alloc as allocation;
#[path = "../../engine/src/crc32.rs"]
pub mod crc32;
#[path = "../../td-inflate/src/gzip.rs"]
pub mod gzip;
use std::sync::{Arc, Mutex};
use td_acme::{
    self as acme,
    http::{Exchange, Response},
    order::{Persistence, Settings, State},
    Error,
};
use td_crypto::{Crypto, Provider};
use td_json::{Json, ObjectBuilder};
#[path = "../../td-transport/tests/support/tls_certificate_fixture.rs"]
mod certificate;
#[path = "support/forge_https.rs"]
mod forge_https;
const NOW: i64 = 1792483200000;
fn response(status: u16, value: Json) -> Response {
    Response {
        status,
        nonce: None,
        location: None,
        retry_after: None,
        content_type: Some("application/json".into()),
        body: value.to_vec(),
    }
}
fn decode64(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut word = 0u32;
    let mut bits = 0;
    for b in text.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => panic!("invalid base64"),
        };
        word = (word << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((word >> bits) as u8);
        }
    }
    out
}
#[derive(Default)]
struct Saved {
    bytes: Vec<u8>,
    pair: Option<(Vec<u8>, Vec<u8>)>,
    acknowledged: bool,
    finalized: bool,
    account_calls: usize,
    order_calls: usize,
}
struct Store(
    Arc<Mutex<Saved>>,
    Option<Arc<std::sync::RwLock<acme::challenge::Current>>>,
);
impl Persistence for Store {
    fn save(&mut self, state: &State, pair: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        if let Some(current) = &self.1 {
            let mut current = current.write().unwrap();
            current.token = state.token.clone();
            current.authorization = state.key_authorization.clone();
        }
        let mut saved = self.0.lock().unwrap();
        saved.bytes = state.encode();
        if let Some((chain, key)) = pair {
            saved.pair = Some((chain.to_vec(), key.to_vec()));
        }
        Ok(())
    }
}
struct Ca {
    host: &'static str,
    saved: Arc<Mutex<Saved>>,
    bad_nonce: bool,
    issued: Vec<u8>,
    origin: String,
    challenge_address: Option<std::net::SocketAddr>,
}
impl Ca {
    fn order(&self) -> Json {
        let saved = self.saved.lock().unwrap();
        ObjectBuilder::new()
            .set(
                "status",
                if saved.finalized {
                    "valid"
                } else if saved.acknowledged {
                    "ready"
                } else {
                    "pending"
                },
            )
            .set(
                "identifiers",
                Json::Arr(vec![ObjectBuilder::new()
                    .set("type", "dns")
                    .set("value", self.host)
                    .build()]),
            )
            .set(
                "authorizations",
                Json::Arr(vec![Json::Str(format!("{}/auth", self.origin))]),
            )
            .set("finalize", format!("{}/finalize", self.origin))
            .set("certificate", format!("{}/cert", self.origin))
            .build()
    }
}
impl Exchange for Ca {
    fn exchange(&mut self, method: &str, url: &str, body: &[u8]) -> Result<Response, Error> {
        let path = url.strip_prefix(&self.origin).unwrap();
        if path == "/directory" {
            assert_eq!(method, "GET");
            return Ok(response(
                200,
                ObjectBuilder::new()
                    .set("newNonce", format!("{}/nonce", self.origin))
                    .set("newAccount", format!("{}/account", self.origin))
                    .set("newOrder", format!("{}/new-order", self.origin))
                    .build(),
            ));
        }
        if path == "/nonce" {
            assert_eq!(method, "HEAD");
            let mut r = response(200, Json::Null);
            r.body.clear();
            r.nonce = Some("nonce-fixture".into());
            return Ok(r);
        }
        assert_eq!(method, "POST");
        let jws = td_json::parse_slice(body).unwrap();
        let protected =
            td_json::parse_slice(&decode64(jws.get("protected").unwrap().as_str().unwrap()))
                .unwrap();
        assert_eq!(protected.get("url").and_then(Json::as_str), Some(url));
        assert_eq!(
            decode64(jws.get("signature").unwrap().as_str().unwrap()).len(),
            64
        );
        let payload = decode64(jws.get("payload").unwrap().as_str().unwrap());
        if self.bad_nonce {
            self.bad_nonce = false;
            return Ok(response(
                400,
                ObjectBuilder::new()
                    .set("type", "urn:ietf:params:acme:error:badNonce")
                    .build(),
            ));
        }
        match path {
            "/account" => {
                assert!(protected.get("jwk").is_some());
                self.saved.lock().unwrap().account_calls += 1;
                let mut r = response(201, ObjectBuilder::new().set("status", "valid").build());
                r.location = Some(url.into());
                Ok(r)
            }
            "/new-order" => {
                self.saved.lock().unwrap().order_calls += 1;
                let mut r = response(201, self.order());
                r.location = Some(format!("{}/order", self.origin));
                Ok(r)
            }
            "/order" => {
                assert!(payload.is_empty());
                Ok(response(200, self.order()))
            }
            "/auth" => Ok(response(
                200,
                ObjectBuilder::new()
                    .set("status", "pending")
                    .set(
                        "identifier",
                        ObjectBuilder::new()
                            .set("type", "dns")
                            .set("value", self.host)
                            .build(),
                    )
                    .set(
                        "challenges",
                        Json::Arr(vec![ObjectBuilder::new()
                            .set("type", "http-01")
                            .set("status", "pending")
                            .set("token", "abcdefghijklmnopqrstuvwxyz123456")
                            .set("url", format!("{}/challenge", self.origin))
                            .build()]),
                    )
                    .build(),
            )),
            "/challenge" => {
                assert_eq!(payload, b"{}");
                let mut saved = self.saved.lock().unwrap();
                let state = State::decode(&saved.bytes).unwrap();
                assert!(!state.key_authorization.is_empty());
                if let Some(address) = self.challenge_address {
                    use std::io::{Read, Write};
                    // The check runs inside the client's /challenge exchange,
                    // so that exchange's ceiling bounds it; the production
                    // responder keeps its own shorter limit.
                    let mut socket = std::net::TcpStream::connect_timeout(
                        &address,
                        acme::http::EXCHANGE_DURATION,
                    )
                    .unwrap();
                    socket
                        .set_read_timeout(Some(acme::http::EXCHANGE_DURATION))
                        .unwrap();
                    write!(
                        socket,
                        "GET /.well-known/acme-challenge/{} HTTP/1.1\r\nHost: {}\r\n\r\n",
                        state.token, self.host
                    )
                    .unwrap();
                    let mut response = String::new();
                    socket.take(4096).read_to_string(&mut response).unwrap();
                    assert!(response.starts_with("HTTP/1.1 200"));
                    assert!(response.ends_with(&state.key_authorization));
                }
                saved.acknowledged = true;
                Ok(response(
                    200,
                    ObjectBuilder::new().set("status", "processing").build(),
                ))
            }
            "/finalize" => {
                let payload = td_json::parse_slice(&payload).unwrap();
                let csr = decode64(payload.get("csr").unwrap().as_str().unwrap());
                assert_eq!(csr.first(), Some(&0x30));
                assert!(csr
                    .windows(self.host.len())
                    .any(|w| w == self.host.as_bytes()));
                self.saved.lock().unwrap().finalized = true;
                Ok(response(200, self.order()))
            }
            "/cert" => {
                let mut r = response(200, Json::Null);
                r.content_type = Some("application/pem-certificate-chain".into());
                r.body = self.issued.clone();
                Ok(r)
            }
            _ => panic!("unexpected local fixture endpoint"),
        }
    }
}
fn issue(state: &State) -> Vec<u8> {
    issue_for(state, "localhost")
}
fn issue_for(state: &State, name: &str) -> Vec<u8> {
    let key = Provider
        .load_p256_pem(state.certificate_key.as_bytes())
        .unwrap();
    let mut raw = [0; td_crypto::P256_PKCS8_CAPACITY];
    let n = Provider.generate_p256(&mut raw).unwrap();
    let root = Provider.load_p256(&raw[..n]).unwrap();
    let mut issued = certificate::pem(
        "CERTIFICATE",
        &certificate::certificate_names(&key, &root, false, 2, &[name], false),
    );
    issued.extend(certificate::pem(
        "CERTIFICATE",
        &certificate::certificate_names(&root, &root, true, 1, &[], false),
    ));
    issued
}

fn setup() -> (Settings, State, Store, Ca) {
    let state = State::initial().unwrap();
    let issued = issue(&state);
    let saved = Arc::new(Mutex::new(Saved::default()));
    let mut store = Store(saved.clone(), None);
    store.save(&state, None).unwrap();
    (
        Settings {
            directory: "https://localhost/directory".into(),
            contact: "operator@example.test".into(),
            names: vec!["localhost".into()],
        },
        state,
        store,
        Ca {
            host: "localhost",
            saved,
            bad_nonce: true,
            issued,
            origin: "https://localhost".into(),
            challenge_address: None,
        },
    )
}
#[test]
fn issuance_survives_restart_at_every_checkpoint_and_keeps_pair_together() {
    let (settings, mut state, mut store, mut ca) = setup();
    let mut now = NOW;
    for _ in 0..8 {
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, now).unwrap();
        state = State::decode(&store.0.lock().unwrap().bytes).unwrap();
        now = now.max(state.next_ms);
        if store.0.lock().unwrap().pair.is_some() {
            break;
        }
    }
    let saved = store.0.lock().unwrap();
    let (chain, key) = saved.pair.as_ref().unwrap();
    td_crypto::ServerIdentity::from_pem(chain, key, &["localhost"], Some((NOW / 1000) as u64))
        .unwrap();
    assert!(state.order.is_empty());
    assert!(state.token.is_empty());
    assert!(state.next_ms > NOW + 86400000);
    assert_eq!(saved.account_calls, 1);
    assert_eq!(saved.order_calls, 1);
    assert_ne!(key.as_slice(), state.certificate_key.as_bytes());
}
struct FailPublication<'a> {
    store: &'a mut Store,
    committed: bool,
}
impl Persistence for FailPublication<'_> {
    fn save(&mut self, state: &State, pair: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        if pair.is_some() {
            if self.committed {
                self.store.save(state, pair)?;
            }
            return Err(Error::Database);
        }
        self.store.save(state, pair)
    }
}
#[test]
fn publication_failure_preserves_pending_key_and_durable_outcome() {
    for committed in [false, true] {
        let (settings, mut state, mut store, mut ca) = setup();
        state.account = "https://localhost/account".into();
        state.order = "https://localhost/order".into();
        state.order_started_ms = NOW;
        store.save(&state, None).unwrap();
        store.0.lock().unwrap().finalized = true;
        let pending_key = state.certificate_key.clone();
        assert_eq!(
            acme::order::advance(
                &settings,
                &mut state,
                &mut ca,
                &mut FailPublication {
                    store: &mut store,
                    committed
                },
                NOW
            ),
            Err(Error::Database)
        );
        assert_eq!(state.certificate_key, pending_key);
        assert!(!state.order.is_empty());
        // The worker reclaims and reloads before writing any failure metadata.
        state = State::decode(&store.0.lock().unwrap().bytes).unwrap();
        if committed {
            assert!(state.order.is_empty());
            assert!(state.next_ms > NOW);
            assert!(store.0.lock().unwrap().pair.is_some());
        } else {
            state.failed(NOW);
            store.save(&state, None).unwrap();
            assert_eq!(state.certificate_key, pending_key);
            assert!(!state.order.is_empty());
            let next = state.next_ms;
            acme::order::advance(&settings, &mut state, &mut ca, &mut store, next).unwrap();
            assert!(store.0.lock().unwrap().pair.is_some());
        }
        assert_eq!(store.0.lock().unwrap().order_calls, 0);
    }
}
#[test]
fn delayed_completed_order_is_published_or_retired_when_expired() {
    for expired in [false, true] {
        let (settings, mut state, mut store, mut ca) = setup();
        let identity = td_crypto::ServerIdentity::from_pem(
            &ca.issued,
            state.certificate_key.as_bytes(),
            &["localhost"],
            Some((NOW / 1000) as u64),
        )
        .unwrap();
        let (start, end) = identity.validity();
        let now = if expired {
            (end + 1) * 1000
        } else {
            (start + (end - start) * 3 / 4) * 1000
        } as i64;
        state.account = "https://localhost/account".into();
        state.order = "https://localhost/order".into();
        store.0.lock().unwrap().finalized = true;
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, now).unwrap();
        assert!(state.order.is_empty());
        assert_eq!(state.next_ms, now);
        assert_eq!(store.0.lock().unwrap().pair.is_some(), !expired);
    }
}
#[test]
fn multi_name_authorization_retains_answer_until_validation_finishes() {
    struct Delayed {
        ca: Ca,
        polls: usize,
        second: bool,
    }
    impl Exchange for Delayed {
        fn exchange(&mut self, method: &str, url: &str, body: &[u8]) -> Result<Response, Error> {
            if url.ends_with("/order") {
                return Ok(response(200, td_json::parse(r#"{"status":"pending","identifiers":[{"type":"dns","value":"localhost"},{"type":"dns","value":"second.test"}],"authorizations":["https://localhost/auth","https://localhost/auth2"]}"#).unwrap()));
            }
            if url.ends_with("/auth") {
                self.polls += 1;
                if self.polls > 1 {
                    let saved = self.ca.saved.lock().unwrap();
                    let state = State::decode(&saved.bytes).unwrap();
                    assert_eq!(state.token, "abcdefghijklmnopqrstuvwxyz123456");
                }
                if self.polls >= 4 {
                    return Ok(response(
                        200,
                        td_json::parse(
                            r#"{"status":"valid","identifier":{"type":"dns","value":"localhost"}}"#,
                        )
                        .unwrap(),
                    ));
                }
            }
            if url.ends_with("/auth2") {
                assert!(
                    self.polls >= 4,
                    "first challenge was replaced during validation"
                );
                self.second = true;
                return Ok(response(
                    200,
                    td_json::parse(
                        r#"{"status":"valid","identifier":{"type":"dns","value":"second.test"}}"#,
                    )
                    .unwrap(),
                ));
            }
            self.ca.exchange(method, url, body)
        }
    }
    let (mut settings, mut state, mut store, mut ca) = setup();
    ca.bad_nonce = false;
    settings.names.push("second.test".into());
    state.account = "https://localhost/account".into();
    state.order = "https://localhost/order".into();
    let mut ca = Delayed {
        ca,
        polls: 0,
        second: false,
    };
    let mut now = NOW;
    for _ in 0..5 {
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, now).unwrap();
        state = State::decode(&store.0.lock().unwrap().bytes).unwrap();
        now = state.next_ms;
    }
    assert!(ca.second);
}
#[test]
fn ambiguous_new_order_is_not_immediately_reissued() {
    let (settings, mut state, mut store, mut ca) = setup();
    state.account = "https://localhost/account".into();
    state.order_started_ms = NOW;
    acme::order::advance(&settings, &mut state, &mut ca, &mut store, NOW + 1000).unwrap();
    assert_eq!(store.0.lock().unwrap().order_calls, 0);
    assert!(state.next_ms >= NOW + 86400000);
}
/// Answers some paths with a status of its own, or not at all.
struct Refusing {
    ca: Ca,
    answers: Vec<(&'static str, Result<Response, Error>)>,
}
impl Exchange for Refusing {
    fn exchange(&mut self, method: &str, url: &str, body: &[u8]) -> Result<Response, Error> {
        match self
            .answers
            .iter()
            .position(|(path, _)| url.ends_with(path))
        {
            Some(at) => self.answers.remove(at).1,
            None => self.ca.exchange(method, url, body),
        }
    }
}
#[test]
fn refused_new_order_may_be_asked_for_again_and_a_lost_one_may_not() {
    let refused = |status| Ok(response(status, Json::Null));
    for (answers, again) in [
        (vec![("/nonce", Err(Error::Transport))], true),
        (vec![("/new-order", refused(403))], true),
        (vec![("/new-order", refused(429))], true),
        (vec![("/new-order", refused(500))], true),
        (vec![("/new-order", Err(Error::Transport))], false),
        (vec![("/new-order", refused(201))], false),
    ] {
        let (settings, mut state, mut store, mut ca) = setup();
        ca.bad_nonce = false;
        state.account = "https://localhost/account".into();
        store.save(&state, None).unwrap();
        let mut ca = Refusing { ca, answers };
        let case = format!("{:?}", ca.answers[0].0);
        let now = NOW + 1000;
        assert!(
            acme::order::advance(&settings, &mut state, &mut ca, &mut store, NOW).is_err(),
            "{case}"
        );
        state = State::decode(&store.0.lock().unwrap().bytes).unwrap();
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, now).unwrap();
        assert_eq!(!state.order.is_empty(), again, "{case}");
        assert_eq!(state.next_ms > now, !again, "{case}");
    }
}
/// Allows one nonce, and then refuses more for an hour.
struct Hurried(Ca, bool);
impl Exchange for Hurried {
    fn exchange(&mut self, method: &str, url: &str, body: &[u8]) -> Result<Response, Error> {
        if method == "HEAD" && std::mem::replace(&mut self.1, true) {
            let mut busy = response(429, Json::Null);
            busy.retry_after = Some("3600".into());
            return Ok(busy);
        }
        self.0.exchange(method, url, body)
    }
}
#[test]
fn how_long_to_wait_for_another_nonce_is_told() {
    for order in ["", "https://localhost/order"] {
        let (settings, mut state, mut store, ca) = setup();
        state.account = "https://localhost/account".into();
        state.order = order.into();
        store.save(&state, None).unwrap();
        let asked = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let mut ca = Hurried(ca, false);
        let result = acme::order::advance(&settings, &mut state, &mut ca, &mut store, NOW);
        assert!(
            matches!(result, Err(Error::RetryAt(at)) if at >= asked + 3_600_000),
            "{order:?}: {result:?}"
        );
        // An order that was refused may be asked for again.
        assert_eq!(state.order_started_ms, 0, "{order:?}");
        assert_eq!(state.order, order);
    }
}
#[test]
fn order_that_cannot_end_in_a_certificate_is_given_up_as_a_failure() {
    let invalid = r#"{"status":"invalid","identifiers":[{"type":"dns","value":"localhost"}]}"#;
    let invalid = response(200, td_json::parse(invalid).unwrap());
    for (path, answer, finalized) in [
        ("/order", invalid, false),
        ("/order", response(404, Json::Null), false),
        ("/order", response(410, Json::Null), false),
        ("/cert", response(404, Json::Null), true),
    ] {
        let (settings, mut state, mut store, mut ca) = setup();
        ca.bad_nonce = false;
        state.account = "https://localhost/account".into();
        state.order = "https://localhost/order".into();
        state.order_started_ms = NOW;
        store.0.lock().unwrap().finalized = finalized;
        let key = state.certificate_key.clone();
        let answers = vec![(path, Ok(answer))];
        let mut ca = Refusing { ca, answers };
        assert_eq!(
            acme::order::advance(&settings, &mut state, &mut ca, &mut store, NOW),
            Err(Error::Refused)
        );
        state = State::decode(&store.0.lock().unwrap().bytes).unwrap();
        assert!(state.order.is_empty() && state.certificate_key != key);
        state.failed(NOW);
        assert_eq!((state.failures, state.next_ms), (1, NOW + 60_000));
        let next = state.next_ms;
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, next).unwrap();
        assert!(!state.order.is_empty());
    }
}
#[test]
fn foreign_order_url_is_refused_before_network() {
    let (settings, mut state, mut store, mut ca) = setup();
    state.order = "https://evil.test/order".into();
    assert_eq!(
        acme::order::advance(&settings, &mut state, &mut ca, &mut store, NOW),
        Err(Error::Protocol)
    );
    assert_eq!(store.0.lock().unwrap().account_calls, 0);
}

#[test]
fn issued_certificate_requires_exact_dns_identifiers() {
    let (_, state, _, _) = setup();
    let key = Provider
        .load_p256_pem(state.certificate_key.as_bytes())
        .unwrap();
    let mut raw = [0; td_crypto::P256_PKCS8_CAPACITY];
    let n = Provider.generate_p256(&mut raw).unwrap();
    let root = Provider.load_p256(&raw[..n]).unwrap();
    for names in [
        vec!["localhost"],
        vec!["localhost", "extra.example.test"],
        vec!["localhost", "localhost"],
    ] {
        let mut chain = certificate::pem(
            "CERTIFICATE",
            &certificate::certificate_names(&key, &root, false, 2, &names, false),
        );
        chain.extend(certificate::pem(
            "CERTIFICATE",
            &certificate::certificate_names(&root, &root, true, 1, &[], false),
        ));
        let identity = td_crypto::ServerIdentity::from_pem(
            &chain,
            state.certificate_key.as_bytes(),
            &["localhost"],
            Some((NOW / 1000) as u64),
        )
        .unwrap();
        assert_eq!(identity.check_exact_dns_names().is_ok(), names.len() == 1);
    }
}

#[test]
fn complete_issuance_over_verified_local_https() {
    use acme::http::{ATTEMPT_DURATION, EXCHANGE_DURATION};
    use std::{
        net::TcpListener,
        path::Path,
        time::{Duration, Instant},
    };
    use td_crypto::{
        ClockHandle, IdentitySelection, ServerConfig, ServerIdentity, TlsProtocol, TlsSession,
        TrustStore,
    };
    use td_transport::{
        clock::{RuntimeClock, TlsClockSource},
        ports::{Clock, Deadline, FlushProgress, IoProgress, Transport},
        tls_io::{TlsIo, TLS_WIRE_BYTES},
        transport::TcpTransport,
    };
    // Production's allowances, not host speed, bound each step: one attempt per
    // advance as the service makes, at most eight attempts in all.
    const ATTEMPTS: u32 = 8;
    let (mut settings, mut state, mut store, mut ca) = setup();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    ca.origin = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    settings.directory = format!("{}/directory", ca.origin);
    let second = ca
        .issued
        .windows(b"-----BEGIN CERTIFICATE-----".len())
        .enumerate()
        .filter(|(_, b)| *b == b"-----BEGIN CERTIFICATE-----")
        .nth(1)
        .unwrap()
        .0;
    let trust = TrustStore::from_pem(&ca.issued[second..]).unwrap();
    let clock: Arc<dyn Clock> = Arc::new(RuntimeClock::new());
    let identity = ServerIdentity::from_pem(
        &ca.issued,
        state.certificate_key.as_bytes(),
        &["localhost"],
        Some((NOW / 1000) as u64),
    )
    .unwrap();
    let config = Arc::new(
        ServerConfig::new(
            &[Arc::new(identity)],
            TlsProtocol::Http1,
            IdentitySelection::RequiredName,
            None,
            Arc::new(ClockHandle::new(TlsClockSource::new(clock.clone()))),
        )
        .unwrap(),
    );
    let challenge_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    ca.challenge_address = Some(challenge_listener.local_addr().unwrap());
    let current = Arc::new(std::sync::RwLock::new(acme::challenge::Current {
        names: vec!["localhost".into()],
        token: String::new(),
        authorization: String::new(),
        expires: Instant::now() + ATTEMPT_DURATION * ATTEMPTS,
    }));
    let directory = td_fs::TempDir::new("https-order").unwrap();
    let path = directory.join("checkpoint");
    let challenge = current.clone();
    let alloc = td_alloc::Alloc::UNLIMITED;
    {
        let mut account = td_https::Account::open(&path, &settings, &challenge, &alloc).unwrap();
        account.save(&state, None).unwrap();
    }
    let stop = Arc::new(acme::challenge::Control::default());
    let http_stop = stop.clone();
    let http_worker = std::thread::spawn(move || {
        acme::challenge::run(challenge_listener, &current, &http_stop).unwrap()
    });
    let child_stop = stop.clone();
    let worker = std::thread::spawn(move || {
        let limit = Instant::now() + ATTEMPT_DURATION * ATTEMPTS;
        while !child_stop.stopped() && Instant::now() < limit {
            let socket = match listener.accept() {
                Ok((s, _)) => s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            // The client abandons an exchange at this ceiling; serve as long.
            let cap = Deadline::after(
                clock.sample().unwrap().monotonic,
                EXCHANGE_DURATION.as_millis() as u64,
            )
            .unwrap();
            let mut io = TlsIo::new(
                TcpTransport::from_stream(socket).unwrap(),
                TlsSession::server(config.clone()).unwrap(),
                clock.clone(),
                cap,
                cap,
                Box::new([0; TLS_WIRE_BYTES]),
                Box::new([0; TLS_WIRE_BYTES]),
            )
            .unwrap();
            while io.handshake().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut input = Vec::new();
            let mut buffer = [0; 4096];
            let (header_end, length) = loop {
                match io.read(&mut buffer).unwrap() {
                    IoProgress::Bytes(n) => input.extend_from_slice(&buffer[..n]),
                    IoProgress::Pending => std::thread::sleep(Duration::from_millis(1)),
                    _ => panic!("early EOF"),
                }
                assert!(input.len() < 65536);
                if let Some(end) = input.windows(4).position(|p| p == b"\r\n\r\n") {
                    let head = std::str::from_utf8(&input[..end]).unwrap();
                    let length = head
                        .split("\r\n")
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .map(|s| s.parse::<usize>().unwrap())
                        .unwrap_or(0);
                    if input.len() >= end + 4 + length {
                        break (end, length);
                    }
                }
            };
            let head = std::str::from_utf8(&input[..header_end]).unwrap();
            let mut first = head.lines().next().unwrap().split(' ');
            let method = first.next().unwrap();
            let path = first.next().unwrap();
            let mut response = ca
                .exchange(
                    method,
                    &format!("{}{path}", ca.origin),
                    &input[header_end + 4..header_end + 4 + length],
                )
                .unwrap();
            if method == "HEAD" {
                response.body.clear();
            }
            let mut output = format!(
                "HTTP/1.1 {} Fixture\r\nContent-Length: {}\r\nConnection: close\r\n",
                response.status,
                response.body.len()
            )
            .into_bytes();
            for (key, value) in [
                ("Replay-Nonce", response.nonce),
                ("Location", response.location),
                ("Content-Type", response.content_type),
            ] {
                if let Some(value) = value {
                    output.extend_from_slice(format!("{key}: {value}\r\n").as_bytes());
                }
            }
            output.extend_from_slice(b"\r\n");
            output.extend(response.body);
            let mut sent = 0;
            while sent < output.len() {
                match io.write(&output[sent..]).unwrap() {
                    IoProgress::Bytes(n) => sent += n,
                    IoProgress::Pending => std::thread::sleep(Duration::from_millis(1)),
                    _ => panic!("write closed"),
                }
            }
            while io.flush().unwrap() != FlushProgress::Complete {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    });
    struct Stop(
        Arc<acme::challenge::Control>,
        Vec<std::thread::JoinHandle<()>>,
    );
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.stop();
            for worker in self.1.drain(..) {
                let _ = worker.join();
            }
        }
    }
    let guard = Stop(stop, vec![worker, http_worker]);
    let mut now = NOW;
    for _ in 0..ATTEMPTS {
        let mut https = acme::http::Https {
            executable: Path::new(env!("CARGO_BIN_EXE_td-https")),
            directory: &settings.directory,
            trust: &trust,
            deadline: Instant::now() + ATTEMPT_DURATION,
        };
        let mut account = td_https::Account::open(&path, &settings, &challenge, &alloc).unwrap();
        state = account.resume().unwrap();
        acme::order::advance(
            &settings,
            &mut state,
            &mut https,
            &mut Recorder(&mut account, &mut store),
            now,
        )
        .unwrap();
        assert_eq!(account.resume().unwrap().encode(), state.encode());
        now = now.max(state.next_ms);
        if store.0.lock().unwrap().pair.is_some() {
            break;
        }
    }
    assert!(store.0.lock().unwrap().pair.is_some());
    drop(guard);
    verify_https(&settings, &path, &trust);
}

struct Recorder<'a, 'b>(&'a mut td_https::Account<'b>, &'a mut Store);
impl Persistence for Recorder<'_, '_> {
    fn save(&mut self, state: &State, pair: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        self.0.save(state, pair)?;
        self.1.save(state, pair)
    }
}

#[test]
fn renewed_pair_survives_failure_and_restart() {
    use td_https::Account;
    let dir = td_fs::TempDir::new("https-renew").unwrap();
    let path = dir.join("state");
    let (mut settings, mut state, mut store, mut ca) = setup();
    let current = std::sync::RwLock::new(acme::challenge::Current {
        names: settings.names.clone(),
        token: String::new(),
        authorization: String::new(),
        expires: std::time::Instant::now(),
    });
    let alloc = td_alloc::Alloc::UNLIMITED;
    assert!(matches!(
        Account::open(&path, &settings, &current, &td_alloc::Alloc::new(0)),
        Err(Error::Capacity)
    ));
    let mut account = Account::open(&path, &settings, &current, &alloc).unwrap();
    assert!(matches!(
        Account::open(&path, &settings, &current, &alloc),
        Err(Error::Conflict)
    ));
    account.save(&state, None).unwrap();
    let mut now = NOW;
    for generation in 1..=2 {
        let previous = account.pair().unwrap().0.to_vec();
        let mut saved = store.0.lock().unwrap();
        saved.acknowledged = false;
        saved.finalized = false;
        saved.pair = None;
        drop(saved);
        ca.issued = issue(&state);
        for _ in 0..8 {
            acme::order::advance(
                &settings,
                &mut state,
                &mut ca,
                &mut Recorder(&mut account, &mut store),
                now,
            )
            .unwrap();
            drop(account);
            current.write().unwrap().token.clear();
            account = Account::open(&path, &settings, &current, &alloc).unwrap();
            state = account.resume().unwrap();
            assert_eq!(state.token, current.read().unwrap().token);
            now = now.max(state.next_ms);
            if store.0.lock().unwrap().pair.is_some() {
                break;
            }
            assert_eq!(account.pair().unwrap().0, previous);
        }
        assert_eq!(account.pair().unwrap().0, ca.issued);
        assert_ne!(account.pair().unwrap().0, previous);
        assert_eq!(store.0.lock().unwrap().order_calls, generation);
        assert_eq!(store.0.lock().unwrap().account_calls, 1);
        state.failed(now);
        account.save(&state, None).unwrap();
        assert_eq!(account.pair().unwrap().0, ca.issued);
        now = state.next_ms;
    }
    drop(account);
    settings.contact = "different@example.test".into();
    assert!(matches!(
        Account::open(&path, &settings, &current, &alloc),
        Err(Error::Conflict)
    ));
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..50]).unwrap();
    settings.contact = "operator@example.test".into();
    assert!(Account::open(&path, &settings, &current, &alloc).is_err());
}

fn verify_https(settings: &Settings, path: &std::path::Path, trust: &td_crypto::TrustStore) {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        os::{fd::AsRawFd, unix::net::UnixListener},
        time::{Duration, Instant},
    };
    use td_http::outbound_http::{Client, Request};
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let https = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("https://localhost:{}/", https.local_addr().unwrap().port());
    let dir = std::fs::File::open(path.parent().unwrap()).unwrap();
    let socket = std::path::PathBuf::from(format!("/proc/self/fd/{}/application", dir.as_raw_fd()));
    let app = UnixListener::bind(&socket).unwrap();
    app.set_nonblocking(true).unwrap();
    let stop = acme::challenge::Control::default();
    struct Stop<'a>(&'a acme::challenge::Control);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    std::thread::scope(|scope| {
        let _stop = Stop(&stop);
        scope.spawn(|| {
            let result = td_https::run(
                settings,
                path,
                td_https::Application::public(&socket),
                http,
                https,
                &stop,
            );
            assert!(stop.stopped(), "{result:?}");
        });
        scope.spawn(|| {
            while Instant::now() < deadline && !stop.stopped() {
                match app.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut request = String::new();
                        stream.read_to_string(&mut request).unwrap();
                        assert!(request.contains("REQUEST_METHOD\0GET\0PATH_INFO\0/\0"));
                        assert!(!request.contains("private"));
                        stream
                            .write_all(b"Status: 200 OK\r\nContent-Length: 4\r\n\r\nmain")
                            .unwrap();
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(e) => panic!("{e}"),
                }
            }
        });
        let client = Client {
            trust,
            executable: std::path::Path::new(env!("CARGO_BIN_EXE_td-https")),
            origin: &origin,
            deadline,
        };
        let mut body = Vec::new();
        loop {
            let result = client.exchange_success(
                Request {
                    method: "GET",
                    url: &origin,
                    body: &[],
                    body_limit: 8,
                    content_type: "text/plain",
                    accept: "text/plain",
                    authorization: Some("Basic private"),
                },
                |chunk| {
                    body.extend_from_slice(chunk);
                    Ok(())
                },
            );
            if result.is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline && !stop.stopped(),
                "{:?}",
                result.err()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(body, b"main");
    });
}

#[test]
fn gateway_requires_terms_and_exact_resolver_invocation() {
    let base = &[
        "localhost",
        "operator@example.test",
        "https://localhost/directory",
        "/missing/state",
        "/missing/socket",
        "127.0.0.1:1027",
        "127.0.0.1:1028",
    ];
    for extra in [
        &["--internal-resolve", "extra"][..],
        &[],
        &["--accept-terms", "--git-protocol"],
        &["--accept-terms", "--unknown"],
        &["--accept-terms", "--git-protocol", "extra"],
        &["--accept-terms", "--session-cookie"],
        &["--accept-terms", "--session-cookie", "unprefixed"],
        &["--accept-terms", "--session-cookie", "__Host-", "extra"],
        &[
            "--accept-terms",
            "--session-cookie",
            "__Host-browser",
            "--git-protocol",
        ],
    ] {
        let args = if extra.first() == Some(&"--internal-resolve") {
            extra.to_vec()
        } else {
            [&base[..], extra].concat()
        };
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_td-https"))
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("usage: td-https"));
    }
}

/// A pair that cannot be served, of another key here, is as none: the program
/// stays and orders another, which this directory does not answer.
#[test]
fn a_kept_pair_that_is_refused_is_ordered_anew() {
    use std::{io::BufRead, os::unix::fs::PermissionsExt, process::Stdio};
    let dir = td_fs::TempDir::new("td-https-refused").unwrap();
    let private = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir.path(), private).unwrap();
    let path = dir.path().join("state");
    let settings = Settings {
        directory: "https://localhost:1/directory".into(),
        contact: "operator@example.test".into(),
        names: vec!["localhost".into()],
    };
    let current = std::sync::RwLock::new(acme::challenge::Current {
        names: settings.names.clone(),
        token: String::new(),
        authorization: String::new(),
        expires: std::time::Instant::now(),
    });
    let alloc = allocation::Alloc::UNLIMITED;
    let mut state = State::initial().unwrap();
    let chain = issue_for(&state, "localhost");
    let other = State::initial().unwrap();
    state.expires_ms = 2_051_222_400_000;
    state.next_ms = state.expires_ms - 86_400_000;
    let mut account = td_https::Account::open(&path, &settings, &current, &alloc).unwrap();
    account
        .save(&state, Some((&chain, other.certificate_key.as_bytes())))
        .unwrap();
    drop(account);
    let run = || {
        // The program refuses port 0, so take two that are free.
        let free = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let [http, https] = free.map(|held| held.local_addr().unwrap().to_string());
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_td-https"))
            .args(["localhost", &settings.contact, &settings.directory])
            .arg(&path)
            .args(["/missing/socket", &http, &https])
            .arg("--accept-terms")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let said = std::io::BufReader::new(child.stderr.take().unwrap());
        let said: Vec<_> = said.lines().take(2).map(Result::unwrap).collect();
        let running = child.try_wait().unwrap().is_none();
        child.kill().unwrap();
        child.wait().unwrap();
        (said, running)
    };
    // Another process may take a port before the program does.
    let (said, running) = std::iter::repeat_with(run)
        .find(|(said, _)| !said.iter().any(|line| line.contains("cannot bind")))
        .unwrap();
    assert!(
        said[0].contains("the certificate of localhost is of no use"),
        "{said:?}"
    );
    assert!(said[1].contains("ACME"), "{said:?}");
    assert!(running);
}

#[test]
fn inherited_listeners_replace_both_bindings() {
    use std::process::{Command, Stdio};
    let run = |extra: &[&str], stdin: Stdio| {
        let out = Command::new(env!("CARGO_BIN_EXE_td-https"))
            .args([
                "localhost",
                "operator@example.test",
                "https://localhost/directory",
                "/missing/state",
                "/missing/socket",
                "--inherited",
            ])
            .args(extra)
            .stdin(stdin)
            .output()
            .unwrap();
        assert!(!out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    let cookie = ["--accept-terms", "--session-cookie", "__Host-td-review"];
    assert!(run(&["127.0.0.1:1028", "--accept-terms"], Stdio::null()).contains("usage: td-https"));
    let loopback = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stderr = run(&cookie, Stdio::from(std::os::fd::OwnedFd::from(loopback)));
    assert!(
        stderr.contains("wrong inherited listener address"),
        "{stderr}"
    );
}
