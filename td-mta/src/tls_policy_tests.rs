#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
#[path = "tls_policy_client_starttls_tests.rs"]
mod client_starttls_tests;
#[path = "tls_policy_client_tests.rs"]
mod client_tests;
#[path = "tls_policy_credentials_tests.rs"]
mod credentials_tests;
#[path = "tls_gateway_process_tests.rs"]
mod gateway_process_tests;
#[path = "https_tests.rs"]
pub(crate) mod https_tests;
#[path = "tls_policy_io_tests.rs"]
mod io_tests;
#[path = "smtp_relay_auth_tests.rs"]
mod relay_auth_tests;
#[path = "smtp_relay_body_tests.rs"]
pub(crate) mod relay_body_tests;
#[path = "smtp_relay_command_tests.rs"]
mod relay_command_tests;
#[path = "smtp_relay_connect_tests.rs"]
mod relay_connect_tests;
#[path = "smtp_relay_ehlo_tests.rs"]
mod relay_ehlo_tests;
#[path = "smart_host_tests.rs"]
pub(crate) mod smart_host;
#[path = "smtp_starttls_tests.rs"]
mod smtp_starttls_tests;
#[path = "tls_stack_tests.rs"]
mod stack_tests;
#[path = "tls_policy_starttls_tests.rs"]
mod starttls_tests;
use super::*;
use crate::{
    clock::TlsClockSource,
    config::{load, materialize, stanza, storage, stream, text},
    generations::GenerationSet,
    ports::{Clock, Tick, Time},
    tls_io::TLS_WIRE_BYTES,
    tls_test::{certificate, pem},
};
use std::{
    io::{self, Cursor},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use td_crypto::{Crypto, Provider, TlsPhase, P256_PKCS8_CAPACITY};

const PREFIX: &str = r#"version = 1
[server]
hostname = "localhost"
jmap_origin = "https://localhost"
[account "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
username = "private-user"
[domain "example.test"]
[alias "main@example.test"]
account = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
[identity "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"]
account = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
email = "main@example.test"
[resolver "primary"]
address = "127.0.0.1:53"
[relay]
host = "localhost"
port = 465
username = "private-relay"
password_file = "/password"
ca_file = "/relay-ca"
[certificate "public"]
mode = "files"
chain_file = "/chain"
key_file = "/key"
"#;
const SMTP: &str = r#"[listener "smtp"]
kind = "direct_smtp"
bind = "127.0.0.1:25"
server_name = "localhost"
certificate = "public"
session_limit = 1
per_peer_limit = 1
"#;
const HTTPS: &str = r#"[listener "https"]
kind = "https"
bind = "127.0.0.1:443"
certificate = "public"
"#;
fn source(gateway: bool) -> String {
    let mut source = format!("{PREFIX}{SMTP}{HTTPS}");
    if gateway {
        source += &format!(
            r#"[gateway "upstream"]
ca_file = "/gateway-ca"
client_cert_sha256 = "{}"
[gateway_peer "upstream"]
network = "192.0.2.0/24"
[listener "gateway"]
kind = "gateway_smtp"
bind = "127.0.0.1:2525"
server_name = "localhost"
certificate = "public"
gateway = "upstream"
session_limit = 1
per_peer_limit = 1
"#,
            "11".repeat(32)
        );
    }
    source
}
fn resolved(source: &str) -> ResolvedText {
    let _lock = text::TEST_CONSTRUCTION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut scratch = vec![0; stream::SCRATCH_BYTES];
    let loaded = load::read(
        storage::Storage::try_new().unwrap(),
        &mut stanza::Pending::new(),
        &mut scratch,
        &mut Cursor::new(source),
    )
    .unwrap();
    materialize::read_text(loaded, &mut scratch, |_| {
        Ok::<_, Error>(Cursor::new(b"password\n"))
    })
    .unwrap()
}
struct SwitchClock(AtomicBool);
impl Clock for SwitchClock {
    fn sample(&self) -> Result<Time, Error> {
        if self.0.load(Ordering::Relaxed) {
            return Err(Error::Busy);
        }
        Ok(Time {
            utc_ms: 1_800_000_000_000,
            monotonic: Tick(0),
        })
    }
}
struct Material {
    chain: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
    clock: Arc<ClockHandle>,
    source: Arc<SwitchClock>,
}
impl Material {
    fn new() -> Self {
        Self::with_names(&["localhost"])
    }
    fn with_names(names: &[&str]) -> Self {
        let mut root = [0; P256_PKCS8_CAPACITY];
        let mut leaf = [0; P256_PKCS8_CAPACITY];
        let r = Provider.generate_p256(&mut root).unwrap();
        let l = Provider.generate_p256(&mut leaf).unwrap();
        let root_key = Provider.load_p256(&root[..r]).unwrap();
        let leaf_key = Provider.load_p256(&leaf[..l]).unwrap();
        let ca_der = certificate(&root_key, &root_key, true);
        let ca = pem("CERTIFICATE", &ca_der);
        let chain = [
            pem(
                "CERTIFICATE",
                &crate::tls_test::certificate_fixture::certificate_names(
                    &leaf_key, &root_key, false, 2, names, false,
                ),
            ),
            ca.clone(),
        ]
        .concat();
        let key = pem("PRIVATE KEY", &leaf[..l]);
        let source = Arc::new(SwitchClock(AtomicBool::new(false)));
        Self {
            chain,
            key,
            ca,
            clock: Arc::new(ClockHandle::new(TlsClockSource::new(source.clone()))),
            source,
        }
    }
    fn open(&self, request: MaterialRequest<'_>) -> Result<Cursor<&[u8]>, Error> {
        assert!(!format!("{request:?}").contains("/"));
        match request.kind() {
            MaterialKind::Chain => {
                assert!(request.profile().is_some());
                Ok(Cursor::new(&self.chain))
            }
            MaterialKind::Key => Ok(Cursor::new(&self.key)),
            _ => Ok(Cursor::new(&self.ca)),
        }
    }
    fn prepare(
        &self,
        set: &GenerationSet<TlsPolicies>,
        source: &str,
    ) -> Result<PreparedGeneration<TlsPolicies>, Error> {
        let configuration = resolved(source);
        TlsPolicies::prepare(
            set.reserve()?,
            &configuration,
            self.clock.clone(),
            |request| self.open(request),
        )
    }
    fn published(&self, source: &str) -> GenerationLease<TlsPolicies> {
        let mut set = GenerationSet::at_startup();
        let p = self.prepare(&set, source).unwrap();
        drop(set.publish(p).unwrap());
        set.current().unwrap()
    }
}
fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::generations::TEST_CONSTRUCTION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
fn buffers() -> (Box<[u8; TLS_WIRE_BYTES]>, Box<[u8; TLS_WIRE_BYTES]>) {
    (
        vec![0x31; TLS_WIRE_BYTES]
            .into_boxed_slice()
            .try_into()
            .unwrap(),
        vec![0x42; TLS_WIRE_BYTES]
            .into_boxed_slice()
            .try_into()
            .unwrap(),
    )
}

fn resolved_profile(bits: u8) -> materialize::ResolvedProfile {
    let _lock = text::TEST_CONSTRUCTION_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let roles = crate::config::profile::Roles::from_bits(bits).unwrap();
    let mut source = if bits & 3 == 0 {
        PREFIX.split_once("[certificate ").unwrap().0.to_owned()
    } else {
        PREFIX.to_owned()
    };
    source = source.replace(
        "[domain \"example.test\"]",
        "[domain \"example.test\"]\nmx_host = \"localhost\"",
    );
    if roles.receive() {
        source.push_str(SMTP);
    }
    if roles.jmap() {
        source.push_str(HTTPS);
    }
    let mut scratch = vec![0; stream::SCRATCH_BYTES];
    let loaded = load::read_profile(
        storage::Storage::try_new().unwrap(),
        &mut stanza::Pending::new(),
        &mut scratch,
        &mut Cursor::new(source),
        roles,
    )
    .unwrap();
    materialize::read_profile_text(loaded, &mut scratch, |_| {
        Ok::<_, Error>(Cursor::new(b"password\n"))
    })
    .unwrap()
}

fn published_profile(
    material: &Material,
    profile: &materialize::ResolvedProfile,
) -> GenerationSet<TlsPolicies> {
    let mut set = GenerationSet::at_startup();
    let initial = TlsPolicies::prepare_profile(
        set.reserve().unwrap(),
        profile,
        material.clock.clone(),
        |r| material.open(r),
    )
    .unwrap();
    drop(set.publish(initial).unwrap());
    set
}

#[test]
fn selected_profiles_compile_only_selected_inbound_tls_roles() {
    let _serial = serial();
    let material = Material::new();
    for bits in 1..=7 {
        let profile = resolved_profile(bits);
        assert_eq!(profile.roles().bits(), bits);
        let set = published_profile(&material, &profile);
        let lease = set.current().unwrap();
        assert_eq!(lease.value().coverage(), PolicyCoverage::Complete);
        assert_eq!(
            lease.value().len(),
            1 + usize::from(bits & 1 != 0) + usize::from(bits & 2 != 0)
        );
        assert_eq!(
            TlsPolicies::listener(&lease, "smtp").is_ok(),
            profile.roles().receive()
        );
        assert_eq!(
            TlsPolicies::listener(&lease, "https").is_ok(),
            profile.roles().jmap()
        );
        assert!(TlsPolicies::relay(&lease).is_ok());
        assert_eq!(profile.relay_password().unwrap(), "password");
    }
}

#[test]
fn selected_profile_provider_failure_does_not_publish_or_consume_a_generation_slot() {
    let _serial = serial();
    let material = Material::new();
    let wrong_name = Material::with_names(&["wrong.example.test"]);
    let profile = resolved_profile(2);
    let mut set = GenerationSet::at_startup();
    assert!(TlsPolicies::prepare_profile(
        set.reserve().unwrap(),
        &profile,
        wrong_name.clock.clone(),
        |request| wrong_name.open(request),
    )
    .is_err());
    assert!(set.current().is_none());
    assert!(TlsPolicies::prepare_profile(
        set.reserve().unwrap(),
        &profile,
        material.clock.clone(),
        |_request| Ok(Cursor::new(b"invalid PEM".as_slice())),
    )
    .is_err());
    assert!(set.current().is_none());
    let prepared = TlsPolicies::prepare_profile(
        set.reserve().unwrap(),
        &profile,
        material.clock.clone(),
        |request| material.open(request),
    )
    .unwrap();
    drop(set.publish(prepared).unwrap());
    assert_eq!(set.current().unwrap().value().len(), 2);
}

#[test]
fn certificate_rotation_reuses_capacity_after_old_sessions_close() {
    let _serial = serial();
    let material = Material::new();
    let profile = resolved_profile(7);
    let set = published_profile(&material, &profile);
    let lease = set.current().unwrap();
    let policies = lease.value();
    let pool = HandshakePool::new(2).unwrap();
    let session = |name| {
        let (input, output) = buffers();
        let id = TlsPolicies::listener(&lease, name).unwrap();
        TlsPolicies::reserve_session(set.current().unwrap(), id, &pool, input, output)
            .unwrap()
            .construct()
            .unwrap()
    };
    let old = {
        let _publishing = policies.certificates.write().unwrap();
        let smtp = TlsPolicies::listener(&lease, "smtp").unwrap();
        TlsPolicies::check_receiving_certificate(&lease, smtp, 1_800_000_000_000).unwrap();
        assert_eq!(
            TlsPolicies::check_receiving_certificate(&lease, smtp, 0),
            Err(Error::Tls)
        );
        session("smtp")
    };
    let relay = TlsPolicies::relay(&lease).unwrap();
    {
        let table = policies.current_certificates().unwrap();
        for index in [relay.index, u16::MAX] {
            assert!(matches!(table.value().get(index), Err(Error::Invalid)));
        }
    }
    let replacement = Material::new();
    let renew = || policies.prepare_certificates(&profile, |r| replacement.open(r));
    policies.publish_certificates(renew().unwrap()).unwrap();
    let current = {
        let _publishing = policies.published_certificates.write().unwrap();
        session("https")
    };
    assert_ne!(
        old.lease.certificates.as_ref().unwrap().id(),
        current.lease.certificates.as_ref().unwrap().id()
    );
    assert_eq!(renew().unwrap_err(), Error::Busy);
    drop(old);
    policies.publish_certificates(renew().unwrap()).unwrap();
    assert_eq!(renew().unwrap_err(), Error::Busy);
    drop(current);
    for _ in 0..3 {
        policies.publish_certificates(renew().unwrap()).unwrap();
    }
    assert_eq!(TlsPolicies::relay(&lease).unwrap(), relay);
}

#[test]
fn compiled_policy_roles_bind_names_trust_and_generation_ids() {
    compiled_policy_roles_with(|pending| {
        std::thread::spawn(move || pending.construct().unwrap())
            .join()
            .unwrap()
    });
}

fn compiled_policy_roles_with(
    construct: impl Fn(
        SessionPreparation<Box<[u8; TLS_WIRE_BYTES]>>,
    ) -> SessionReservation<Box<[u8; TLS_WIRE_BYTES]>>,
) {
    let _serial = serial();
    let material = Material::new();
    let source = source(true) + "[listener \"fixture\"]\nkind = \"loopback_smtp_fixture\"\nbind = \"127.0.0.1:2526\"\nsession_limit = 1\nper_peer_limit = 1\n";
    let lease = material.published(&source);
    assert_eq!(lease.value().len(), 4);
    assert!(!lease.value().is_empty());
    assert_eq!(
        TlsPolicies::listener(&lease, "fixture"),
        Err(Error::NotFound)
    );
    assert_eq!(TlsPolicies::acme(&lease), Err(Error::NotFound));
    let pool = HandshakePool::new(1).unwrap();
    for (name, role) in [
        ("smtp", PolicyRole::DirectSmtp),
        ("https", PolicyRole::Https),
        ("gateway", PolicyRole::GatewaySmtp),
    ] {
        let id = TlsPolicies::listener(&lease, name).unwrap();
        assert_eq!(TlsPolicies::role(&lease, id), Ok(role));
        assert!(TlsPolicies::destination(&lease, id).unwrap().is_none());
        let (input, output) = buffers();
        let input_address = input.as_ptr();
        let output_address = output.as_ptr();
        let pending =
            TlsPolicies::reserve_session(lease.clone(), id, &pool, input, output).unwrap();
        assert_eq!(pool.available(), 0);
        let reservation = construct(pending);
        assert_eq!(reservation.role(), Ok(role));
        assert_eq!(reservation.policy_id(), id);
        assert_eq!(reservation.status().phase, TlsPhase::Handshaking);
        assert!(reservation.status().handshake.is_none());
        let (input, output) = reservation.into_buffers();
        assert_eq!(input.as_ptr(), input_address);
        assert_eq!(output.as_ptr(), output_address);
        assert_eq!(pool.available(), 1);
    }
    let id = TlsPolicies::relay(&lease).unwrap();
    assert_eq!(
        TlsPolicies::destination(&lease, id).unwrap(),
        Some(("localhost", 465, outbound::Transport::ImplicitTls))
    );
    let other = material.published(&source);
    assert_eq!(TlsPolicies::role(&other, id), Err(Error::Conflict));
    assert_eq!(
        TlsPolicies::role(
            &lease,
            TlsPolicyId {
                generation: id.generation,
                index: u16::MAX
            }
        ),
        Err(Error::NotFound)
    );
    assert_eq!(
        format!("{:?}", lease.value()),
        "TlsPolicies { count: 4, .. }"
    );
}

#[test]
fn queued_and_native_reservations_retain_capacity_and_recover_exact_buffers() {
    let _serial = serial();
    let material = Material::new();
    let mut set = GenerationSet::at_startup();
    drop(
        set.publish(material.prepare(&set, &source(false)).unwrap())
            .unwrap(),
    );
    let lease = set.current().unwrap();
    let id = TlsPolicies::relay(&lease).unwrap();
    let pool = HandshakePool::new(1).unwrap();
    let (input, output) = buffers();
    let prepared = TlsPolicies::reserve_session(lease.clone(), id, &pool, input, output).unwrap();
    let (input, output) = buffers();
    let address = input.as_ptr();
    let refused =
        TlsPolicies::reserve_session(lease.clone(), id, &pool, input, output).unwrap_err();
    assert_eq!(refused.error(), Error::Busy);
    assert_eq!(refused.into_buffers().0.as_ptr(), address);
    drop(
        set.publish(material.prepare(&set, &source(false)).unwrap())
            .unwrap(),
    );
    drop(lease);
    assert_eq!(set.available(), 0);
    assert_eq!(set.reserve().unwrap_err(), Error::Busy);
    let native = prepared.construct().unwrap();
    assert_eq!(set.available(), 0);
    assert_eq!(pool.available(), 0);
    let (input, output) = native.into_buffers();
    assert_eq!(set.available(), 1);
    assert_eq!(pool.available(), 1);
    let lease = set.current().unwrap();
    let refused =
        TlsPolicies::reserve_session(lease.clone(), id, &pool, input, output).unwrap_err();
    assert_eq!(refused.error(), Error::Conflict);
    assert_eq!(pool.available(), 1);
    let (input, output) = refused.into_buffers();
    let id = TlsPolicies::relay(&lease).unwrap();
    let queued = TlsPolicies::reserve_session(lease, id, &pool, input, output).unwrap();
    drop(
        set.publish(material.prepare(&set, &source(false)).unwrap())
            .unwrap(),
    );
    let pointers = (queued.input.as_ptr(), queued.output.as_ptr());
    material.source.0.store(true, Ordering::Relaxed);
    let refused = queued.construct().unwrap_err();
    assert_eq!(refused.error(), Error::Tls);
    let (input, output) = refused.into_buffers();
    assert_eq!((input.as_ptr(), output.as_ptr()), pointers);
    assert_eq!(set.available(), 1);
    assert_eq!(pool.available(), 1);
    material.source.0.store(false, Ordering::Relaxed);
    let lease = set.current().unwrap();
    let id = TlsPolicies::relay(&lease).unwrap();
    let queued = TlsPolicies::reserve_session(lease, id, &pool, input, output).unwrap();
    drop(
        set.publish(material.prepare(&set, &source(false)).unwrap())
            .unwrap(),
    );
    assert_eq!(set.available(), 0);
    assert_eq!(pool.available(), 0);
    let (input, output) = queued.into_buffers();
    assert_eq!((input.as_ptr(), output.as_ptr()), pointers);
    assert_eq!(set.available(), 1);
    assert_eq!(pool.available(), 1);
}

#[test]
fn gateway_comparison_survives_reordering_but_rejects_policy_or_binding_changes() {
    let _serial = serial();
    let material = Material::new();
    let original = source(true);
    let old = material.published(&original);
    let id = TlsPolicies::listener(&old, "gateway").unwrap();
    let equivalent = original.replace(&format!("{SMTP}{HTTPS}"), &format!("{HTTPS}{SMTP}"));
    let renewed = Material::new();
    let config = resolved(&equivalent);
    let mut set = GenerationSet::at_startup();
    let p = TlsPolicies::prepare(
        set.reserve().unwrap(),
        &config,
        renewed.clock.clone(),
        |r| {
            if r.kind() == MaterialKind::GatewayCa {
                Ok(Cursor::new(material.ca.as_slice()))
            } else {
                renewed.open(r)
            }
        },
    )
    .unwrap();
    drop(set.publish(p).unwrap());
    let current = set.current().unwrap();
    assert_ne!(
        TlsPolicies::listener(&old, "https").unwrap().index,
        TlsPolicies::listener(&current, "https").unwrap().index
    );
    assert!(TlsPolicies::gateway_unchanged(&old, id, &current).unwrap());
    assert_eq!(
        TlsPolicies::gateway_fingerprint(&old, id),
        TlsPolicies::gateway_fingerprint(
            &current,
            TlsPolicies::listener(&current, "gateway").unwrap()
        )
    );
    for changed in [
        original.replace("192.0.2.0/24", "192.0.0.0/16"),
        original.replace("127.0.0.1:2525", "127.0.0.1:2527"),
        original.replace(&"11".repeat(32), &"22".repeat(32)),
        source(false),
    ] {
        assert!(!TlsPolicies::gateway_unchanged(&old, id, &material.published(&changed)).unwrap());
    }
    assert!(!TlsPolicies::gateway_unchanged(&old, id, &renewed.published(&original)).unwrap());
}

#[test]
fn material_errors_never_publish_and_acme_requests_are_explicit() {
    let _serial = serial();
    let material = Material::new();
    let mut set = GenerationSet::at_startup();
    drop(
        set.publish(material.prepare(&set, &source(false)).unwrap())
            .unwrap(),
    );
    let before = set.current().unwrap().id();
    for bad in [
        MaterialKind::Chain,
        MaterialKind::Key,
        MaterialKind::RelayCa,
        MaterialKind::GatewayCa,
    ] {
        let config = resolved(&source(true));
        assert_eq!(
            TlsPolicies::prepare(
                set.reserve().unwrap(),
                &config,
                material.clock.clone(),
                |r| {
                    if r.kind() == bad {
                        Ok(Cursor::new(b"invalid".as_slice()))
                    } else {
                        material.open(r)
                    }
                }
            )
            .unwrap_err(),
            Error::Tls
        );
        assert_eq!(set.current().unwrap().id(), before);
        assert_eq!(set.available(), 1);
    }
    let wrong_name = source(false).replace("localhost", "other.test");
    assert_eq!(material.prepare(&set, &wrong_name).unwrap_err(), Error::Tls);
    let acme = source(false).replace(
        "mode = \"files\"\nchain_file = \"/chain\"\nkey_file = \"/key\"",
        "mode = \"acme\"",
    ) + r#"[acme]
directory = "https://localhost/directory"
contact = "main@example.test"
terms_accepted = true
ca_file = "/acme-ca"
[listener "http01"]
kind = "http01"
bind = "127.0.0.1:80"
"#;
    let config = resolved(&acme);
    let mut requests = Vec::new();
    let p = TlsPolicies::prepare(
        set.reserve().unwrap(),
        &config,
        material.clock.clone(),
        |r| {
            if matches!(r.kind(), MaterialKind::Chain | MaterialKind::Key) {
                assert_eq!(r.path(), None);
            }
            requests.push(r.kind());
            material.open(r)
        },
    )
    .unwrap();
    drop(set.publish(p).unwrap());
    assert!(requests.contains(&MaterialKind::AcmeCa));
    let current = set.current().unwrap();
    let id = TlsPolicies::acme(&current).unwrap();
    assert_eq!(TlsPolicies::role(&current, id), Ok(PolicyRole::Acme));
    assert_eq!(
        TlsPolicies::destination(&current, id).unwrap(),
        Some(("localhost", 443, outbound::Transport::ImplicitTls))
    );
}

#[test]
fn material_reader_caps_bytes_eof_and_interrupted_work() {
    let request = || MaterialRequest {
        kind: MaterialKind::Key,
        profile: Some("private"),
        path: Some("/secret"),
        managed_settings: None,
    };
    assert_eq!(
        read(request(), 4, &mut |_| Ok(Cursor::new(b"1234")))
            .unwrap()
            .0,
        b"1234"
    );
    assert_eq!(
        read(request(), 4, &mut |_| Ok(Cursor::new(b"12345"))).err(),
        Some(Error::Capacity)
    );
    struct Interrupted;
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::Interrupted.into())
        }
    }
    assert!(matches!(
        read(request(), 4, &mut |_| Ok(Interrupted)),
        Err(Error::Io {
            kind: io::ErrorKind::Interrupted,
            ..
        })
    ));
    struct Alternating {
        remaining: u32,
        progress: bool,
    }
    impl Read for Alternating {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Ok(0);
            }
            self.progress = !self.progress;
            if self.progress {
                output[0] = b'x';
                Ok(1)
            } else {
                self.remaining -= 1;
                Err(io::ErrorKind::Interrupted.into())
            }
        }
    }
    assert_eq!(
        read(request(), 40, &mut |_| Ok(Alternating {
            remaining: 32,
            progress: false
        }))
        .unwrap()
        .0
        .len(),
        32
    );
    assert!(matches!(
        read(request(), 40, &mut |_| Ok(Alternating {
            remaining: 33,
            progress: false
        })),
        Err(Error::Io {
            kind: io::ErrorKind::Interrupted,
            ..
        })
    ));
    struct Bad;
    impl Read for Bad {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Ok(usize::MAX)
        }
    }
    assert_eq!(
        read(request(), 4, &mut |_| Ok(Bad)).err(),
        Some(Error::Invalid)
    );
}

fn exchange(
    lease: &GenerationLease<TlsPolicies>,
    server: &str,
    source: Arc<SwitchClock>,
) -> Result<(), Error> {
    use crate::{ports::Deadline, tls_io::TlsIo, transport::TcpTransport};
    use std::net::{TcpListener, TcpStream};
    let relay = TlsPolicies::relay(lease)?;
    let server = TlsPolicies::listener(lease, server)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let left = TcpStream::connect(listener.local_addr()?)?;
    let (right, _) = listener.accept()?;
    let deadline = Deadline::after(Tick(0), 1000)?;
    let wrap = |stream, id| {
        let (input, output) = buffers();
        TlsIo::new(
            TcpTransport::from_stream(stream).unwrap(),
            TlsPolicies::resolve(lease, id)
                .unwrap()
                .session(lease.value().current_certificates().ok().as_ref(), id.index)
                .unwrap(),
            source.clone(),
            deadline,
            deadline,
            input,
            output,
        )
        .unwrap()
    };
    let mut client = wrap(left, relay);
    let mut server = wrap(right, server);
    for _ in 0..100_000 {
        let c = client.handshake()?;
        let s = server.handshake()?;
        if let (Some(c), Some(s)) = (c, s) {
            assert_eq!(c.peer, td_crypto::PeerEvidence::VerifiedServerName);
            assert_eq!(s.peer, td_crypto::PeerEvidence::Unauthenticated);
            return Ok(());
        }
        std::thread::yield_now();
    }
    panic!("local policy handshake did not finish");
}

#[test]
fn compiled_configs_enforce_relay_trust_protocol_and_gateway_client_auth() {
    let _serial = serial();
    let material = Material::new();
    let lease = material.published(&source(true));
    exchange(&lease, "smtp", material.source.clone()).unwrap();
    exchange(&lease, "https", material.source.clone()).unwrap(); // ALPN omission is permitted; application framing is separate.
    assert_eq!(
        exchange(&lease, "gateway", material.source.clone()),
        Err(Error::Tls)
    );
    let other = Material::new();
    let mut set = GenerationSet::at_startup();
    let config = resolved(&source(false));
    let prepared = TlsPolicies::prepare(
        set.reserve().unwrap(),
        &config,
        material.clock.clone(),
        |request| {
            if request.kind() == MaterialKind::RelayCa {
                Ok(Cursor::new(other.ca.as_slice()))
            } else {
                material.open(request)
            }
        },
    )
    .unwrap();
    drop(set.publish(prepared).unwrap());
    assert_eq!(
        exchange(&set.current().unwrap(), "smtp", material.source.clone()),
        Err(Error::Tls)
    );
    // Public roots are selected only by absence of the override, not its failure.
    let public = material.published(&source(false).replace("ca_file = \"/relay-ca\"\n", ""));
    assert_eq!(
        exchange(&public, "smtp", material.source.clone()),
        Err(Error::Tls)
    );
}

#[test]
fn https_profiles_narrow_shared_smtp_names_before_native_routing() {
    let _serial = serial();
    let material =
        Material::with_names(&["localhost", "smtp.example.test", "mta-sts.example.test"]);
    let alternate =
        Material::with_names(&["localhost", "smtp.example.test", "mta-sts.example.test"]);
    let source = source(false)
        .replace(
            "hostname = \"localhost\"",
            "hostname = \"smtp.example.test\"",
        )
        .replace(
            "server_name = \"localhost\"",
            "server_name = \"smtp.example.test\"",
        )
        .replace(
            "[domain \"example.test\"]",
            "[domain \"example.test\"]\nmta_sts = \"testing\"\nmta_sts_certificate = \"sts\"",
        )
        + r#"[certificate "sts"]
mode = "files"
chain_file = "/sts-chain"
key_file = "/sts-key"
[listener "smtp2"]
kind = "direct_smtp"
bind = "127.0.0.1:2527"
server_name = "smtp.example.test"
certificate = "sts"
session_limit = 1
per_peer_limit = 1
[listener "https-copy"]
kind = "https"
bind = "127.0.0.2:443"
certificate = "public"
[listener "https-sts"]
kind = "https"
bind = "127.0.0.3:443"
certificate = "sts"
[listener "https-sts-copy"]
kind = "https"
bind = "127.0.0.4:443"
certificate = "sts"
"#;
    let published = |source: &str, trust: &Material| {
        let mut set = GenerationSet::at_startup();
        let prepared = TlsPolicies::prepare(
            set.reserve().unwrap(),
            &resolved(source),
            material.clock.clone(),
            |request| match request.kind() {
                MaterialKind::Chain | MaterialKind::Key => {
                    if request.profile() == Some("sts") {
                        alternate.open(request)
                    } else {
                        material.open(request)
                    }
                }
                MaterialKind::RelayCa => trust.open(request),
                _ => panic!("unexpected HTTPS fixture material"),
            },
        )
        .unwrap();
        drop(set.publish(prepared).unwrap());
        set.current().unwrap()
    };
    for (trust, trusts_sts) in [(&material, false), (&alternate, true)] {
        let lease = published(&source, trust);
        for (listener, identities, serves_sts) in [
            ("https", 2, false),
            ("https-copy", 2, false),
            ("https-sts", 1, true),
            ("https-sts-copy", 1, true),
        ] {
            let id = TlsPolicies::listener(&lease, listener).unwrap();
            let certificates = lease.value().current_certificates().unwrap();
            let config = &certificates.value().get(id.index).unwrap().config;
            assert_eq!(config.identity_count(), identities);
            assert_eq!(config.binding_count(), 2);
            assert_eq!(
                exchange(&lease, listener, material.source.clone()),
                if trusts_sts == serves_sts {
                    Ok(())
                } else {
                    Err(Error::Tls)
                }
            );
        }
        // SMTP's default identity still serves without a localhost binding.
        assert_eq!(
            exchange(&lease, "smtp2", material.source.clone()),
            if trusts_sts { Ok(()) } else { Err(Error::Tls) }
        );
        for (name, allowed) in [("smtp.example.test", false), ("mta-sts.example.test", true)] {
            let named = published(
                &source.replace("host = \"localhost\"", &format!("host = \"{name}\"")),
                trust,
            );
            for listener in ["https", "https-copy", "https-sts", "https-sts-copy"] {
                assert_eq!(
                    exchange(&named, listener, material.source.clone()),
                    if allowed && trusts_sts {
                        Ok(())
                    } else {
                        Err(Error::Tls)
                    }
                );
            }
        }
    }
}

#[test]
fn jmap_aliases_require_certificate_coverage_before_publication() {
    let _serial = serial();
    let source = source(false).replace(
        "[server]",
        "[server]\njmap_origin_aliases = \"https://alias.test\"",
    );
    let set = GenerationSet::at_startup();
    assert!(Material::new().prepare(&set, &source).is_err());
    assert!(Material::with_names(&["localhost", "alias.test"])
        .prepare(&set, &source)
        .is_ok());
}

#[test]
fn smtp_aliases_require_certificate_coverage_before_publication() {
    let _serial = serial();
    let source = source(false).replace(
        "server_name = \"localhost\"",
        "server_name = \"localhost\"\nserver_name_aliases = \"alias.test\"",
    );
    let set = GenerationSet::at_startup();
    assert!(Material::new().prepare(&set, &source).is_err());
    assert!(Material::with_names(&["localhost", "alias.test"])
        .prepare(&set, &source)
        .is_ok());
}

#[cfg(test)]
mod receiving_startup {
    use super::*;
    use crate::{
        ids::AccountId,
        ports::Deadline,
        smtp_receiving::{BoundListener, Control, Receiving, State},
        smtp_storage::{Begin, Completion, Failure, Job, Recipient, Storage},
        tls_admission::HandshakePool,
    };
    use std::{
        io::{BufRead, BufReader, Write as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        time::Duration,
    };

    struct Idle;
    enum NoJob {}
    impl Job for NoJob {
        fn write(&mut self, _: &[u8]) -> Result<(), Failure> {
            match *self {}
        }
        fn prepare(&mut self, _: Deadline) -> Result<(), Failure> {
            match *self {}
        }
        fn commit(&mut self) -> Result<Completion, Failure> {
            match *self {}
        }
    }
    impl Storage for Idle {
        type Job<'a> = NoJob;
        fn capacity(&self) -> u64 {
            u64::MAX
        }
        fn ready(&self, _: AccountId, _: Deadline) -> Result<(), Error> {
            Ok(())
        }
        fn recipient(
            &self,
            _: AccountId,
            _: Option<u64>,
            _: Deadline,
        ) -> Result<Recipient, Failure> {
            Err(Failure::Refused(Error::Invalid))
        }
        fn stopped(&self) -> bool {
            false
        }
        fn begin(
            &self,
            _: Begin<'_, '_>,
            _: &mut td_crypto::SystemEntropy,
        ) -> Result<NoJob, Failure> {
            Err(Failure::Refused(Error::Invalid))
        }
    }

    struct Stop<'a>(&'a Control);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.stop()
        }
    }

    #[test]
    fn required_startup_precedes_optional_dns_and_connections_use_the_remaining_allowance() {
        let _guard = serial();
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let source = source(false)
            .replace("127.0.0.1:25", &address.to_string())
            .replace(
                "session_limit = 1\nper_peer_limit = 1",
                "session_limit = 2\nper_peer_limit = 2",
            );
        let material = Material::new();
        let mut set = GenerationSet::at_startup();
        let configuration = resolved(&source);
        let prepared = TlsPolicies::prepare(
            set.reserve().unwrap(),
            &configuration,
            material.clock.clone(),
            |request| material.open(request),
        )
        .unwrap();
        drop(set.publish(prepared).unwrap());
        let policies = set.current().unwrap();
        let candidate = configuration.candidate();
        let validated = candidate.resources();
        let pool = HandshakePool::new(validated.resources().limits().tls_handshakes).unwrap();
        candidate
            .with_graph(|records, graph| {
                let view = records.view(graph).unwrap();
                let listeners = view.listeners().unwrap();
                let row = (0..listeners.len())
                    .find_map(|i| {
                        listeners
                            .listener(i)
                            .unwrap()
                            .filter(|row| row.name == "smtp")
                    })
                    .unwrap();
                let bound = [BoundListener::new(socket, row, &policies).unwrap()];
                // Five required startup reservations, then the SPF pool and two reservations per DNS worker.
                let ready_cost =
                    5 + 1 + 2 * (crate::smtp_spf::WORKERS + crate::limits::SMTP_DATA_PER_PEER + 1);
                for limit in (0..=ready_cost + 2).chain([usize::MAX]) {
                    let admission = td_alloc::Alloc::new(limit);
                    let receiving = Receiving {
                        allocation: &admission,
                        storage: &Idle,
                        routes: records.routes(),
                        resources: validated.resources(),
                        admission: validated.admission(),
                        timeouts: validated.timeouts(),
                        policies: &policies,
                        handshakes: &pool,
                        listeners: &bound,
                        clock: material.source.clone(),
                        rates: crate::smtp_rate::Policy::DEFAULT,
                    };
                    let control = Control::default();
                    std::thread::scope(|scope| {
                        let (ready, rx) = mpsc::channel();
                        let server = scope.spawn(|| {
                            receiving.run_with_resolvers(
                                &control,
                                move || ready.send(()).map_err(|_| Error::Conflict),
                                &["127.0.0.1:53".parse().unwrap()],
                            )
                        });
                        let stop = Stop(&control);
                        let announced = rx.recv_timeout(Duration::from_secs(5));
                        if limit < 5 {
                            assert_eq!(announced, Err(mpsc::RecvTimeoutError::Disconnected));
                            assert_eq!(server.join().unwrap(), Err(Error::Capacity));
                            assert_eq!(control.state(), State::Failed);
                        } else {
                            announced.unwrap();
                            let mut clients = [None, None];
                            for (index, client) in clients.iter_mut().enumerate() {
                                let stream = TcpStream::connect(address).unwrap();
                                stream
                                    .set_read_timeout(Some(Duration::from_secs(5)))
                                    .unwrap();
                                let mut line = String::new();
                                let reader = client.insert(BufReader::new(stream));
                                reader.read_line(&mut line).unwrap();
                                if limit > ready_cost + index {
                                    assert_eq!(line, "220 localhost ESMTP ready\r\n");
                                } else {
                                    assert_eq!(line, "421 4.3.2 Service unavailable\r\n");
                                }
                            }
                            drop(clients);
                            drop(stop);
                            server.join().unwrap().unwrap();
                            assert_eq!(control.state(), State::Stopped);
                        }
                    });
                }
            })
            .unwrap();
    }

    /// Has two places for DATA, and says how much came in all.
    #[derive(Default)]
    struct Two {
        taken: AtomicUsize,
        bytes: AtomicUsize,
        /// Whether a recipient waits.
        busy: AtomicBool,
        /// Whether a verifier waits, as it does for DNS.
        verifying: AtomicBool,
    }
    impl Two {
        fn come(&self, bytes: usize) {
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while self.bytes.load(Ordering::SeqCst) < bytes {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
    struct Place<'a>(&'a Two);
    impl Drop for Place<'_> {
        fn drop(&mut self) {
            self.0.taken.fetch_sub(1, Ordering::SeqCst);
        }
    }
    impl Job for Place<'_> {
        fn write(&mut self, bytes: &[u8]) -> Result<(), Failure> {
            self.0.bytes.fetch_add(bytes.len(), Ordering::SeqCst);
            Ok(())
        }
        fn dkim_input(&self) -> Option<&[u8]> {
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while self.0.verifying.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            None
        }
        fn prepare(&mut self, _: Deadline) -> Result<(), Failure> {
            Ok(())
        }
        fn commit(&mut self) -> Result<Completion, Failure> {
            Err(Failure::Refused(Error::Invalid))
        }
    }
    impl Storage for Two {
        type Job<'a> = Place<'a>;
        fn capacity(&self) -> u64 {
            u64::MAX
        }
        fn ready(&self, _: AccountId, _: Deadline) -> Result<(), Error> {
            Ok(())
        }
        fn recipient(
            &self,
            _: AccountId,
            _: Option<u64>,
            _: Deadline,
        ) -> Result<Recipient, Failure> {
            if self.busy.load(Ordering::SeqCst) {
                return Err(Failure::Retry);
            }
            Ok(Recipient::Accepted)
        }
        fn stopped(&self) -> bool {
            false
        }
        fn begin(
            &self,
            _: Begin<'_, '_>,
            _: &mut td_crypto::SystemEntropy,
        ) -> Result<Place<'_>, Failure> {
            // Only the storage worker takes places.
            if self.taken.load(Ordering::SeqCst) == 2 {
                return Err(Failure::Full);
            }
            self.taken.fetch_add(1, Ordering::SeqCst);
            Ok(Place(self))
        }
    }

    /// Real time, and what a test adds to it.
    struct Ahead(std::time::Instant, AtomicU64);
    impl Clock for Ahead {
        fn sample(&self) -> Result<Time, Error> {
            let passed = self.0.elapsed().as_millis() as u64;
            Ok(Time {
                utc_ms: 1_800_000_000_000,
                monotonic: Tick(passed + self.1.load(Ordering::SeqCst)),
            })
        }
    }

    /// Send a command, if any, and read the reply to it.
    fn reply(client: &mut BufReader<TcpStream>, command: &str) -> String {
        client.get_mut().write_all(command.as_bytes()).unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(client.read_line(&mut line).unwrap(), 0, "{command}");
            if line.as_bytes().get(3) != Some(&b'-') {
                return line;
            }
        }
    }

    type Sender = BufReader<TcpStream>;

    /// A sender that has named itself and its recipient.
    fn sender(address: SocketAddr) -> Sender {
        let stream = TcpStream::connect(address).unwrap();
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout).unwrap();
        let mut sender = BufReader::new(stream);
        assert!(reply(&mut sender, "").starts_with("220 "));
        for command in [
            "EHLO sender.test\r\n",
            "MAIL FROM:<carol@sender.test>\r\n",
            "RCPT TO:<main@example.test>\r\n",
        ] {
            let line = reply(&mut sender, command);
            assert!(line.starts_with("250 "), "{line}");
        }
        sender
    }

    /// Whether the server closes the connection, and not only stays silent.
    fn closed(sender: &mut Sender) -> bool {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        match sender.read_line(&mut String::new()) {
            Ok(read) => read == 0,
            Err(error) => !matches!(error.kind(), TimedOut | WouldBlock),
        }
    }

    /// Run `test` against a server with these two places.
    fn served(storage: &Two, test: impl FnOnce(&Ahead, SocketAddr)) {
        verified(storage, &[], test);
    }

    fn verified(storage: &Two, dns: &[SocketAddr], test: impl FnOnce(&Ahead, SocketAddr)) {
        let _guard = serial();
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap();
        let source = source(false)
            .replace("127.0.0.1:25", &address.to_string())
            .replace(
                "session_limit = 1\nper_peer_limit = 1",
                "session_limit = 3\nper_peer_limit = 3",
            )
            + "[limits]\nsmtp_sessions = 8\nsmtp_per_peer = 4\n";
        let material = Material::new();
        let mut set = GenerationSet::at_startup();
        let configuration = resolved(&source);
        let prepared = TlsPolicies::prepare(
            set.reserve().unwrap(),
            &configuration,
            material.clock.clone(),
            |request| material.open(request),
        )
        .unwrap();
        drop(set.publish(prepared).unwrap());
        let policies = set.current().unwrap();
        let candidate = configuration.candidate();
        let validated = candidate.resources();
        let pool = HandshakePool::new(validated.resources().limits().tls_handshakes).unwrap();
        let clock = Arc::new(Ahead(std::time::Instant::now(), AtomicU64::new(0)));
        let allocation = td_alloc::Alloc::UNLIMITED;
        candidate
            .with_graph(|records, graph| {
                let view = records.view(graph).unwrap();
                let listeners = view.listeners().unwrap();
                let row = (0..listeners.len())
                    .find_map(|i| {
                        listeners
                            .listener(i)
                            .unwrap()
                            .filter(|row| row.name == "smtp")
                    })
                    .unwrap();
                let bound = [BoundListener::new(socket, row, &policies).unwrap()];
                let receiving = Receiving {
                    allocation: &allocation,
                    storage,
                    routes: records.routes(),
                    resources: validated.resources(),
                    admission: validated.admission(),
                    timeouts: validated.timeouts(),
                    policies: &policies,
                    handshakes: &pool,
                    listeners: &bound,
                    clock: clock.clone(),
                    rates: crate::smtp_rate::Policy::DEFAULT,
                };
                let control = Control::default();
                std::thread::scope(|scope| {
                    let (ready, rx) = mpsc::channel();
                    let server = scope.spawn(|| {
                        let ready = move || ready.send(()).map_err(|_| Error::Conflict);
                        receiving.run_with_resolvers(&control, ready, dns)
                    });
                    let stop = Stop(&control);
                    rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    test(&clock, address);
                    drop(stop);
                    server.join().unwrap().unwrap();
                });
            })
            .unwrap();
    }

    /// What a sender at the minimum rate sends in more than nine seconds.
    fn text() -> String {
        let line = "x".repeat(70) + "\r\n";
        line.repeat(600 * 1024 / line.len())
    }

    #[test]
    fn a_sender_that_is_too_slow_gives_its_place_to_one_that_waits() {
        let storage = Two::default();
        served(&storage, |clock, address| {
            let [mut quick, mut slow, mut third] = [(); 3].map(|()| sender(address));
            for sender in [&mut quick, &mut slow] {
                assert!(reply(sender, "DATA\r\n").starts_with("354 "));
            }
            slow.get_mut().write_all(b"Subject: Slow\r\n").unwrap();
            clock.1.fetch_add(6000, Ordering::SeqCst);
            let text = text();
            quick.get_mut().write_all(text.as_bytes()).unwrap();
            storage.come(text.len() + 15);
            third.get_mut().write_all(b"DATA\r\n").unwrap();
            // Nobody is too slow yet.
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(storage.taken.load(Ordering::SeqCst), 2);
            assert!(third.buffer().is_empty());
            clock.1.fetch_add(5000, Ordering::SeqCst);
            let line = reply(&mut third, "");
            assert!(line.starts_with("354 "), "{line}");
            assert!(closed(&mut slow));
            // The other one goes on.
            quick.get_mut().write_all(b"more\r\n").unwrap();
            storage.come(text.len() + 15 + 6);
        });
    }

    /// Two are too slow, and one place is enough.
    #[test]
    fn one_that_waits_for_a_place_ends_one_sender() {
        let storage = Two::default();
        served(&storage, |clock, address| {
            let [mut slowest, mut slow, mut third] = [(); 3].map(|()| sender(address));
            assert!(reply(&mut slowest, "DATA\r\n").starts_with("354 "));
            clock.1.fetch_add(1000, Ordering::SeqCst);
            assert!(reply(&mut slow, "DATA\r\n").starts_with("354 "));
            clock.1.fetch_add(12_000, Ordering::SeqCst);
            let line = reply(&mut third, "DATA\r\n");
            assert!(line.starts_with("354 "), "{line}");
            assert!(closed(&mut slowest));
            std::thread::sleep(Duration::from_millis(300));
            slow.get_mut().write_all(b"more\r\n").unwrap();
            storage.come(6);
            // Nor does the next one once a place is free.
            drop(third);
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while storage.taken.load(Ordering::SeqCst) == 2 {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut fourth = sender(address);
            let line = reply(&mut fourth, "DATA\r\n");
            assert!(line.starts_with("354 "), "{line}");
            std::thread::sleep(Duration::from_millis(300));
            slow.get_mut().write_all(b"more\r\n").unwrap();
            storage.come(12);
        });
    }

    /// One whose message is complete keeps its place while DNS is slow, and
    /// does not stand before the one that is ended.
    #[test]
    fn a_complete_message_is_not_the_slowest() {
        let storage = Two::default();
        storage.verifying.store(true, Ordering::SeqCst);
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dns = [silent.local_addr().unwrap()];
        verified(&storage, &dns, |clock, address| {
            let [mut complete, mut slow, mut third] = [(); 3].map(|()| sender(address));
            assert!(reply(&mut complete, "DATA\r\n").starts_with("354 "));
            clock.1.fetch_add(1000, Ordering::SeqCst);
            assert!(reply(&mut slow, "DATA\r\n").starts_with("354 "));
            clock.1.fetch_add(12_000, Ordering::SeqCst);
            // The verifier's time counts from what the network's round began with.
            std::thread::sleep(Duration::from_millis(300));
            let text = "From: <carol@sender.test>\r\n\r\nHi\r\n";
            let writer = complete.get_mut();
            writer
                .write_all((text.to_owned() + ".\r\n").as_bytes())
                .unwrap();
            storage.come(text.len());
            std::thread::sleep(Duration::from_millis(100));
            let line = reply(&mut third, "DATA\r\n");
            assert!(line.starts_with("354 "), "{line}");
            assert!(closed(&mut slow));
            storage.verifying.store(false, Ordering::SeqCst);
            // The store refuses it, which only the worker tells.
            let line = reply(&mut complete, "");
            assert!(line.starts_with('4') || line.starts_with('5'), "{line}");
        });
    }

    /// One that waited in vain for a place, and then waits for something
    /// else, takes nobody's.
    #[test]
    fn a_slow_sender_keeps_its_place_while_nobody_waits_for_one() {
        let storage = Two::default();
        served(&storage, |clock, address| {
            let [mut gone, mut slow, mut third] = [(); 3].map(|()| sender(address));
            for sender in [&mut gone, &mut slow] {
                assert!(reply(sender, "DATA\r\n").starts_with("354 "));
            }
            third.get_mut().write_all(b"DATA\r\n").unwrap();
            // Both keep up until the third has waited for too long.
            let text = text();
            for round in 1..=2 {
                std::thread::sleep(Duration::from_millis(100));
                clock.1.fetch_add(8000, Ordering::SeqCst);
                for sender in [&mut gone, &mut slow] {
                    sender.get_mut().write_all(text.as_bytes()).unwrap();
                }
                storage.come(2 * round * text.len());
            }
            let line = reply(&mut third, "");
            assert!(line.starts_with("451 "), "{line}");
            drop(gone);
            storage.busy.store(true, Ordering::SeqCst);
            assert!(reply(&mut third, "MAIL FROM:<carol@sender.test>\r\n").starts_with("250 "));
            third
                .get_mut()
                .write_all(b"RCPT TO:<main@example.test>\r\n")
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            clock.1.fetch_add(12_000, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(300));
            storage.busy.store(false, Ordering::SeqCst);
            assert!(reply(&mut third, "").starts_with("250 "));
            slow.get_mut().write_all(b"more\r\n").unwrap();
            storage.come(4 * text.len() + 6);
        });
    }
}
