//! A scripted smart host on real sockets and TLS, one failure per stage.
use super::*;
use crate::{
    admission::work::{Charge, Meter},
    clock::RuntimeClock,
    config::outbound::Transport as Mode,
    ports::{Deadline, FlushProgress, Handshake, IoProgress, TlsTransport, Transport},
    route_health::Failure,
    smtp_relay_auth as auth,
    smtp_relay_connect::{self as connector, open, Peer, Plan, Scratch, Stage},
    smtp_wire::LINE_BYTES,
    transport::TcpTransport,
};
use std::{
    net::{TcpListener, TcpStream},
    sync::atomic::AtomicU64,
};
use td_crypto::TlsError;

pub(super) type Wire = Box<[u8; TLS_WIRE_BYTES]>;
struct Script(AtomicU64);
impl Clock for Script {
    fn sample(&self) -> Result<Time, Error> {
        Ok(Time {
            utc_ms: 1_800_000_000_000,
            monotonic: Tick(self.0.load(Ordering::Acquire)),
        })
    }
}
fn cap() -> Deadline {
    Deadline::after(Tick(0), 1 << 40).unwrap()
}
fn meter() -> Meter {
    Meter::new(
        cap(),
        Charge {
            io_bytes: 1 << 50,
            output_bytes: 1 << 50,
            records: 1 << 50,
            unlinks: 0,
        },
    )
}
struct Fake;
impl Plan for Fake {
    type Refusal = ();
    fn clock(&self) -> Arc<RuntimeClock> {
        Arc::new(RuntimeClock::new())
    }
    fn accepts(&self, _: TlsPolicyId) -> bool {
        true
    }
    fn deadline(&self, _: &Meter) -> Result<Deadline, Error> {
        Ok(cap())
    }
    fn validate(&mut self, _: &mut Meter) -> Result<(), ()> {
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum At {
    Greeting,
    PlainEhlo,
    StartTls,
    Handshake,
    Ehlo,
    Auth,
    Done,
}
#[derive(Clone, Copy, Debug)]
enum Act {
    /// End the connection as a crash does.
    Close,
    /// End it in order, over TLS with its close_notify.
    Goodbye,
    Reply(&'static [u8]),
}
pub(super) fn sockets() -> (TcpTransport, TcpTransport) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let left = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (right, _) = listener.accept().unwrap();
    (
        TcpTransport::from_stream(left).unwrap(),
        TcpTransport::from_stream(right).unwrap(),
    )
}
pub(crate) fn send(peer: &mut impl Transport, mut bytes: &[u8]) {
    loop {
        if bytes.is_empty() {
            match peer.flush() {
                Ok(FlushProgress::Pending) => {}
                _ => return,
            }
        } else {
            match peer.write(bytes) {
                Ok(IoProgress::Bytes(n)) => bytes = &bytes[n..],
                Ok(IoProgress::Pending) => {}
                _ => return,
            }
        }
        std::thread::yield_now();
    }
}
pub(super) fn command(peer: &mut impl Transport) -> Vec<u8> {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        let mut bytes = [0; LINE_BYTES];
        match peer.read(&mut bytes) {
            Ok(IoProgress::Bytes(n)) => line.extend_from_slice(&bytes[..n]),
            Ok(IoProgress::Pending) => std::thread::yield_now(),
            _ => break,
        }
    }
    line
}
/// Answer one stage: true to go on, false once the scripted failure happened.
fn answer(peer: &mut impl Transport, here: bool, act: Act, normal: &[u8]) -> bool {
    if !here {
        send(peer, normal);
        return true;
    }
    if let Act::Goodbye = act {
        while matches!(peer.close(), Ok(FlushProgress::Pending)) {
            std::thread::yield_now();
        }
    }
    if let Act::Reply(bytes) = act {
        send(peer, bytes);
        // Hold the socket until the client has read the reply and left.
        while matches!(
            peer.read(&mut [0; LINE_BYTES]),
            Ok(IoProgress::Pending | IoProgress::Bytes(_))
        ) {
            std::thread::yield_now();
        }
    }
    false
}
fn host(
    mut plain: TcpTransport,
    held: SessionReservation<Wire>,
    clock: Arc<dyn Clock>,
    mode: Mode,
    at: At,
    act: Act,
) {
    if mode == Mode::RequiredStartTls {
        if !answer(&mut plain, at == At::Greeting, act, b"220 ready\r\n") {
            return;
        }
        assert_eq!(command(&mut plain), b"EHLO mx.example.test\r\n");
        let offer = b"250-host\r\n250 STARTTLS\r\n";
        if !answer(&mut plain, at == At::PlainEhlo, act, offer) {
            return;
        }
        assert_eq!(command(&mut plain), b"STARTTLS\r\n");
        if !answer(&mut plain, at == At::StartTls, act, b"220 go\r\n") {
            return;
        }
    }
    if at == At::Handshake {
        // Take the ClientHello first, so that the close is an orderly end.
        while matches!(plain.read(&mut [0; 4096]), Ok(IoProgress::Pending)) {
            std::thread::yield_now();
        }
        answer(&mut plain, true, act, b"");
        return;
    }
    let mut tls = held.handoff(plain, &[], clock, cap(), cap()).ok().unwrap();
    loop {
        match tls.handshake(cap()) {
            Ok(Handshake::Complete(_)) => break,
            Ok(Handshake::Pending) => std::thread::yield_now(),
            Err(_) => return,
        }
    }
    if mode == Mode::ImplicitTls && !answer(&mut tls, at == At::Greeting, act, b"220 ready\r\n") {
        return;
    }
    assert_eq!(command(&mut tls), b"EHLO mx.example.test\r\n");
    let capabilities = b"250-host\r\n250 AUTH PLAIN\r\n";
    if !answer(&mut tls, at == At::Ehlo, act, capabilities) {
        return;
    }
    assert!(command(&mut tls).starts_with(b"AUTH PLAIN "));
    answer(&mut tls, at == At::Auth, act, b"235 welcome\r\n");
    if at != At::Auth {
        // Keep the session until the client leaves.
        let _ = command(&mut tls);
    }
}
type Outcome = Result<(), connector::SocketFailure<Wire, ()>>;
fn attempt(
    material: &Material,
    clock: Arc<dyn Clock>,
    mode: Mode,
    trusted: bool,
    run: impl FnOnce(TcpTransport, SessionReservation<Wire>) + Send,
) -> Outcome {
    let text = match mode {
        Mode::ImplicitTls => source(false),
        Mode::RequiredStartTls => source(false).replace(
            "port = 465\n",
            "port = 587\ntransport = \"required_starttls\"\n",
        ),
    };
    let lease = material.published(&text);
    let stranger = Material::new();
    let other = stranger.published(&text);
    let pool = HandshakePool::new(2).unwrap();
    let hold = |lease: &GenerationLease<TlsPolicies>, id| {
        let (input, output) = buffers();
        TlsPolicies::reserve_session(lease.clone(), id, &pool, input, output)
            .unwrap()
            .construct()
            .unwrap()
    };
    let (client, server) = sockets();
    let served = if trusted { &lease } else { &other };
    let held = hold(served, TlsPolicies::listener(served, "smtp").unwrap());
    let reserved = hold(&lease, TlsPolicies::relay(&lease).unwrap());
    std::thread::scope(|scope| {
        scope.spawn(move || run(server, held));
        let mut cells = [[0; LINE_BYTES]; 5];
        let [input, first, second, third, command] = &mut cells;
        let mut plain = [0; auth::PLAIN_BYTES];
        let mut encoded = [0; auth::RESPONSE_BYTES];
        let mut dns = [0; crate::dns_transport::PACKET_BYTES];
        let mut cache = crate::dns_owner::Cache::default();
        let result = open(
            &mut Fake,
            clock,
            reserved,
            client,
            Peer {
                transport: mode,
                hostname: "mx.example.test",
                username: "private-relay",
                password: "password",
            },
            &mut Scratch {
                input,
                first,
                second,
                third,
                command,
                plain: &mut plain,
                encoded: &mut encoded,
                dns: &mut dns,
                dns_cache: &mut cache,
            },
            &mut meter(),
            &mut meter(),
        );
        // Closing the session lets the host's thread finish.
        result.map(|session| drop(session.into_buffers().unwrap()))
    })
}
fn scripted(material: &Material, mode: Mode, at: At, act: Act) -> Outcome {
    let clock = Arc::new(Script(AtomicU64::new(0)));
    let peer = clock.clone();
    attempt(material, clock, mode, true, move |plain, held| {
        host(plain, held, peer, mode, at, act)
    })
}
fn reason(outcome: Outcome) -> (Stage, Option<Failure>, Option<TlsError>) {
    let failure = outcome.err().unwrap();
    let route = failure.route(false);
    drop(failure.buffers.unwrap());
    let refused = failure.refused.map(|refused| {
        assert!(refused.peer.is_loopback());
        refused.reason
    });
    (failure.stage, route, refused)
}

#[test]
fn a_close_or_421_at_any_stage_backs_the_route_off() {
    let _serial = serial();
    let material = Material::new();
    let mut wrong = Vec::new();
    for (mode, stages) in [
        (
            Mode::RequiredStartTls,
            [
                At::Greeting,
                At::PlainEhlo,
                At::StartTls,
                At::Handshake,
                At::Ehlo,
                At::Auth,
            ]
            .as_slice(),
        ),
        (
            Mode::ImplicitTls,
            &[At::Handshake, At::Greeting, At::Ehlo, At::Auth],
        ),
    ] {
        for &at in stages {
            for act in [
                Act::Close,
                Act::Goodbye,
                Act::Reply(b"421 4.3.2 closing\r\n"),
                Act::Reply(b"421-4.3.2 busy\r\n421 4.3.2 closing\r\n"),
                Act::Reply(b"454 4.7.0 try again later\r\n"),
            ] {
                if at == At::Handshake && matches!(act, Act::Reply(_)) {
                    continue;
                }
                let (_, route, refused) = reason(scripted(&material, mode, at, act));
                if (route, refused) != (Some(Failure::Network), None) {
                    wrong.push(format!("{mode:?} {at:?} {act:?}: {route:?}, {refused:?}"));
                }
            }
        }
        assert!(scripted(&material, mode, At::Done, Act::Close).is_ok());
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_host_that_refuses_in_its_greeting_is_tried_again() {
    let _serial = serial();
    let material = Material::new();
    for mode in [Mode::RequiredStartTls, Mode::ImplicitTls] {
        for reply in [b"554 5.3.2 no service\r\n".as_slice(), b"521 no mail\r\n"] {
            let outcome = scripted(&material, mode, At::Greeting, Act::Reply(reply));
            assert_eq!(reason(outcome).1, Some(Failure::Network), "{mode:?}");
        }
    }
}

#[test]
fn a_real_tls_or_identity_failure_still_holds_the_route() {
    let _serial = serial();
    let material = Material::new();
    // The host presents a certificate from an authority we do not trust.
    for mode in [Mode::RequiredStartTls, Mode::ImplicitTls] {
        let clock = Arc::new(Script(AtomicU64::new(0)));
        let peer = clock.clone();
        let outcome = attempt(&material, clock, mode, false, move |plain, held| {
            host(plain, held, peer, mode, At::Done, Act::Close)
        });
        assert!(matches!(
            reason(outcome),
            (
                Stage::Handshake,
                Some(Failure::Tls),
                Some(TlsError::Verification(_))
            )
        ));
    }
    let mode = Mode::RequiredStartTls;
    for (at, reply, logged) in [
        // STARTTLS is missing from a complete, successful offer.
        (
            At::PlainEhlo,
            b"250-host\r\n250 SIZE 1\r\n".as_slice(),
            None,
        ),
        (At::StartTls, b"501 no\r\n", None),
        // A complete record that no server may answer the ClientHello with.
        (
            At::Handshake,
            b"\x17\x03\x03\x00\x01x",
            Some(TlsError::Protocol),
        ),
    ] {
        let (_, route, refused) = reason(scripted(&material, mode, at, Act::Reply(reply)));
        let expected = (Some(Failure::Tls), logged);
        assert_eq!((route, refused), expected, "{at:?}");
    }
    let replies = [
        b"530 5.7.0 no\r\n".as_slice(),
        b"534 5.7.9 no\r\n",
        b"535 5.7.8 wrong\r\n",
        b"538 5.7.11 no\r\n",
    ];
    for refused in replies {
        let refused = Act::Reply(refused);
        assert_eq!(
            reason(scripted(&material, mode, At::Auth, refused)),
            (Stage::Auth, Some(Failure::Auth), None)
        );
    }
    let later = Act::Reply(b"454 4.7.0 later\r\n");
    let (stage, route, _) = reason(scripted(&material, mode, At::Auth, later));
    assert_eq!(stage, Stage::Auth);
    assert_ne!(route, Some(Failure::Auth));
}
