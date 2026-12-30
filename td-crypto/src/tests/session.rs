#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
//! Sessions over td-tls with each other. What needs another peer, TLS 1.2 and
//! client certificates among it, is in `session_peer`.
use super::*;
use crate::{
    certificate_fixtures as f, certificate_fixtures::TestKey, pem::tests::pem, IdentitySelection,
    TrustStore, UtcClock, VerificationFailure as V,
};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

#[path = "session_contention.rs"]
mod contention;
#[path = "session_peer.rs"]
mod peers;
#[path = "signatures.rs"]
mod signatures;

const NOW: u64 = 1_800_000_000;
/// After the fixtures' short certificates end, and after all do.
const LATER: u64 = 1_900_000_000;
const LAST: u64 = 2_100_000_000;

struct Source {
    time: Arc<AtomicU64>,
    calls: Arc<AtomicUsize>,
}

impl UtcClock for Source {
    fn now(&self) -> Option<u64> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let time = self.time.load(Ordering::SeqCst);
        assert_ne!(time, u64::MAX, "synthetic clock callback panic");
        (time != 0).then_some(time)
    }
}

struct Clock {
    time: Arc<AtomicU64>,
    calls: Arc<AtomicUsize>,
    handle: Arc<ClockHandle>,
}

impl Clock {
    fn new() -> Self {
        let time = Arc::new(AtomicU64::new(NOW));
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = Arc::new(ClockHandle::new(Source {
            time: time.clone(),
            calls: calls.clone(),
        }));
        Self {
            time,
            calls,
            handle,
        }
    }

    fn set(&self, time: u64) {
        self.time.store(time, Ordering::SeqCst);
    }
}

fn key() -> (Vec<u8>, TestKey) {
    let document = TestKey::generate_pkcs8().unwrap();
    let key = TestKey::from_pkcs8(&document).unwrap();
    (document, key)
}

/// A CA, and what it certifies, in PEM.
struct Authority {
    key: TestKey,
    root: Vec<u8>,
}

struct Certified {
    chain: Vec<u8>,
    secret: Vec<u8>,
    name: &'static str,
}

impl Authority {
    fn new() -> Self {
        let (_, key) = key();
        let root = f::make(&key, &key, &f::Parameters::new(true)).unwrap();
        Self { key, root }
    }

    fn pem(&self) -> Vec<u8> {
        pem("CERTIFICATE", &self.root)
    }

    fn trust(&self) -> TrustStore {
        TrustStore::from_pem(&self.pem()).unwrap()
    }

    fn certify(&self, name: &'static str, end: &[u8]) -> Certified {
        let (secret, leaf) = key();
        let mut parameters = f::Parameters::new(false);
        parameters.not_after = end.to_vec();
        parameters.extensions[2] =
            f::extension(0x11, false, f::seq(&[f::der(0x82, name.as_bytes())]));
        let leaf = f::make(&leaf, &self.key, &parameters).unwrap();
        Certified {
            chain: [pem("CERTIFICATE", &leaf), self.pem()].concat(),
            secret: pem("PRIVATE KEY", &secret),
            name,
        }
    }

    fn localhost(&self) -> Certified {
        self.certify("localhost", b"350101000000Z")
    }

    fn client(&self, clock: &Clock, protocol: TlsProtocol) -> Arc<ClientConfig> {
        Arc::new(ClientConfig::new(&self.trust(), clock.handle.clone(), protocol).unwrap())
    }
}

impl Certified {
    fn identity(&self) -> Arc<ServerIdentity> {
        let names = [self.name];
        Arc::new(ServerIdentity::from_pem(&self.chain, &self.secret, &names, Some(NOW)).unwrap())
    }
}

fn smtp(identity: Arc<ServerIdentity>, clock: &Clock) -> Arc<ServerConfig> {
    let selection = IdentitySelection::DefaultIdentity;
    let handle = clock.handle.clone();
    let config = ServerConfig::new(&[identity], TlsProtocol::Smtp, selection, None, handle);
    Arc::new(config.unwrap())
}

/// One end of a connection, over whatever TLS.
trait End {
    /// Some of what it has to send.
    fn drain(&mut self, output: &mut [u8]) -> Result<usize, TlsError>;
    /// Whether it took one whole record.
    fn give(&mut self, record: &[u8], tail: bool) -> Result<bool, TlsError>;
    /// The version, once its handshake is done and sent.
    fn open(&self) -> Option<TlsVersion>;
    /// Whether it took all of `data`, at most a record's.
    fn write(&mut self, data: &[u8]) -> bool;
    /// `None` once the peer has closed.
    fn read(&mut self, output: &mut [u8]) -> Option<usize>;
    fn close(&mut self);
}

impl End for TlsSession {
    fn drain(&mut self, output: &mut [u8]) -> Result<usize, TlsError> {
        self.drain_ciphertext(output)
    }

    fn give(&mut self, record: &[u8], tail: bool) -> Result<bool, TlsError> {
        match self.receive_record(record, tail)? {
            TlsProgress::Bytes(count) => {
                assert_eq!(count, record.len());
                Ok(true)
            }
            TlsProgress::Blocked(_) => Ok(false),
            TlsProgress::Eof => panic!("record intake returned EOF"),
        }
    }

    fn open(&self) -> Option<TlsVersion> {
        let status = self.status();
        let done = status.handshake.filter(|_| status.ciphertext_pending == 0);
        done.map(|info| info.version)
    }

    fn write(&mut self, data: &[u8]) -> bool {
        match self.queue_plaintext(data).unwrap() {
            TlsProgress::Bytes(count) => {
                assert_eq!(count, data.len());
                true
            }
            _ => false,
        }
    }

    fn read(&mut self, output: &mut [u8]) -> Option<usize> {
        match self.read_plaintext(output).unwrap() {
            TlsProgress::Bytes(count) => Some(count),
            TlsProgress::Blocked(_) => Some(0),
            TlsProgress::Eof => None,
        }
    }

    fn close(&mut self) {
        TlsSession::close(self).unwrap();
    }
}

/// One way between two ends: a caller's tail of 37 bytes, a pipe of seven, and
/// reads of one.
struct Way {
    tail: VecDeque<u8>,
    pipe: VecDeque<u8>,
    record: Vec<u8>,
}

impl Way {
    fn new() -> Self {
        Self {
            tail: VecDeque::new(),
            pipe: VecDeque::new(),
            record: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.tail.is_empty() && self.pipe.is_empty() && self.record.is_empty()
    }

    fn whole(&self) -> bool {
        self.record.len() >= 5
            && self.record.len()
                == 5 + usize::from(u16::from_be_bytes([self.record[3], self.record[4]]))
    }

    /// Whether anything moved.
    fn step(&mut self, from: &mut dyn End, to: &mut dyn End, back: bool) -> Result<bool, TlsError> {
        let mut moved = false;
        if self.tail.is_empty() {
            let mut bytes = [0; 37];
            let count = from.drain(&mut bytes)?;
            self.tail.extend(&bytes[..count]);
        }
        while self.pipe.len() < 7 {
            let Some(byte) = self.tail.pop_front() else {
                break;
            };
            self.pipe.push_back(byte);
            moved = true;
        }
        if !self.whole() {
            if let Some(byte) = self.pipe.pop_front() {
                self.record.push(byte);
                moved = true;
            }
        }
        if self.whole() && to.give(&self.record, back)? {
            self.record.clear();
            moved = true;
        }
        Ok(moved)
    }
}

struct Line {
    out: Way,
    back: Way,
}

impl Line {
    fn new() -> Self {
        Self {
            out: Way::new(),
            back: Way::new(),
        }
    }

    fn step(&mut self, client: &mut dyn End, server: &mut dyn End) -> Result<bool, TlsError> {
        let out = self.out.step(client, server, !self.back.tail.is_empty())?;
        let back = self.back.step(server, client, !self.out.tail.is_empty())?;
        Ok(out || back)
    }

    fn quiet(&self) -> bool {
        self.out.is_empty() && self.back.is_empty()
    }

    fn settle(&mut self, client: &mut dyn End, server: &mut dyn End) -> Result<(), TlsError> {
        for _ in 0..1_000_000 {
            if !self.step(client, server)? && self.quiet() {
                return Ok(());
            }
        }
        panic!("the line does not settle")
    }
}

/// A whole handshake.
fn connect(client: &mut dyn End, server: &mut dyn End) -> Result<TlsVersion, TlsError> {
    let mut line = Line::new();
    line.settle(client, server)?;
    let version = client.open().unwrap();
    assert_eq!(server.open(), Some(version));
    Ok(version)
}

/// A whole handshake, a full record each way at once, and both closed.
fn exchange(client: &mut dyn End, server: &mut dyn End) -> TlsVersion {
    let version = connect(client, server).unwrap();
    let mut line = Line::new();
    for round in 0..3 {
        let (sent, answered) = ([0x51 + round; 16_384], [0xa2 + round; 16_384]);
        assert!(client.write(&sent) && server.write(&answered));
        let (mut at_client, mut at_server) = (Vec::new(), Vec::new());
        for _ in 0..1_000_000 {
            line.step(client, server).unwrap();
            let mut bytes = [0; 113];
            let count = client.read(&mut bytes).unwrap();
            at_client.extend_from_slice(&bytes[..count]);
            let count = server.read(&mut bytes).unwrap();
            at_server.extend_from_slice(&bytes[..count]);
            if at_client.len() >= 16_384 && at_server.len() >= 16_384 {
                break;
            }
        }
        assert!(at_client == answered && at_server == sent);
        line.settle(client, server).unwrap();
    }
    client.close();
    line.settle(client, server).unwrap();
    assert_eq!(server.read(&mut [0; 1]), None);
    server.close();
    line.settle(client, server).unwrap();
    assert_eq!(client.read(&mut [0; 1]), None);
    version
}

/// All `from` has to send, record by record.
fn records(from: &mut dyn End) -> Vec<Vec<u8>> {
    let mut wire = Vec::new();
    let mut bytes = [0; 4096];
    loop {
        let count = from.drain(&mut bytes).unwrap();
        if count == 0 {
            break;
        }
        wire.extend_from_slice(&bytes[..count]);
    }
    let mut records = Vec::new();
    let mut rest = wire.as_slice();
    while !rest.is_empty() {
        let end = 5 + usize::from(u16::from_be_bytes([rest[3], rest[4]]));
        records.push(rest[..end].to_vec());
        rest = &rest[end..];
    }
    records
}

/// Two sessions, not yet connected, and their clocks.
struct Pair {
    client: TlsSession,
    server: TlsSession,
    clocks: [Clock; 2],
    configs: (Arc<ClientConfig>, Arc<ServerConfig>),
}

impl Pair {
    fn new() -> Self {
        Self::named("localhost")
    }

    fn named(name: &str) -> Self {
        let authority = Authority::new();
        let clocks = [Clock::new(), Clock::new()];
        let configs = (
            authority.client(&clocks[0], TlsProtocol::Smtp),
            smtp(authority.localhost().identity(), &clocks[1]),
        );
        Self {
            client: TlsSession::client(configs.0.clone(), name).unwrap(),
            server: TlsSession::server(configs.1.clone()).unwrap(),
            clocks,
            configs,
        }
    }

    fn open() -> Self {
        let mut pair = Self::new();
        connect(&mut pair.client, &mut pair.server).unwrap();
        pair
    }
}

/// A failed session says nothing but its error, and keeps nothing.
fn assert_failed(session: &mut TlsSession, error: TlsError) {
    let status = session.status();
    assert_eq!(
        (status.phase, status.error),
        (TlsPhase::Failed, Some(error))
    );
    assert_eq!((status.handshake, status.ciphertext_pending), (None, 0));
    assert!(session.live.is_none());
    assert_eq!(session.drain_ciphertext(&mut [0; 64]), Err(error));
    assert_eq!(session.queue_plaintext(b"more"), Err(error));
    session.abort();
    assert_eq!(session.status().error, Some(error));
}

#[test]
fn a_pair_exchanges_over_narrow_pipes_and_closes() {
    let mut pair = Pair::new();
    assert_eq!(pair.client.status().phase, TlsPhase::Handshaking);
    assert!(pair.client.status().ciphertext_pending > 0);
    assert!(pair.server.status().wants_input);
    let version = exchange(&mut pair.client, &mut pair.server);
    assert_eq!(version, TlsVersion::V13);
    for (session, peer) in [
        (&pair.client, PeerEvidence::VerifiedServerName),
        (&pair.server, PeerEvidence::Unauthenticated),
    ] {
        assert_eq!(session.status().phase, TlsPhase::Closed);
        assert_eq!(session.status().handshake.unwrap().peer, peer);
        assert!(!format!("{session:?}").contains("live"));
    }
}

#[test]
fn an_open_session_keeps_a_record_each_way_and_no_handshake() {
    let mut pair = Pair::open();
    let limit = MAX_CONTENT + Connection::ROOM;
    for session in [&mut pair.client, &mut pair.server] {
        // As after a flight with a long chain.
        session.live.as_mut().unwrap().output.reserve(70_000);
        assert_eq!(
            session.queue_plaintext(&[7; 20_000]),
            Ok(TlsProgress::Bytes(16_384))
        );
        assert_eq!(
            session.queue_plaintext(b"more"),
            Ok(TlsProgress::Blocked(BlockedOn::DrainCiphertext))
        );
        records(session);
        let live = session.live.as_ref().unwrap();
        assert!(matches!(live.state, Some(State::Open(_))));
        assert!(
            live.output.capacity() <= limit,
            "{}",
            live.output.capacity()
        );
        assert!(live.input.capacity() <= limit, "{}", live.input.capacity());
    }
}

/// Told by a short record, nothing to read is no fault, also to a caller with
/// no room.
#[test]
fn an_empty_read_is_nothing_after_any_record() {
    let mut pair = Pair::open();
    for by_server in [false, true] {
        let (from, to) = match by_server {
            false => (&mut pair.client, &mut pair.server),
            true => (&mut pair.server, &mut pair.client),
        };
        for _ in 0..2 {
            assert_eq!(from.read_plaintext(&mut []), Ok(TlsProgress::Bytes(0)));
            assert!(from.write(&[7; 100]));
            for record in records(from) {
                assert!(to.give(&record, false).unwrap());
            }
            assert_eq!(to.read_plaintext(&mut []), Ok(TlsProgress::Bytes(0)));
            assert_eq!(to.read(&mut [0; 200]), Some(100));
            assert_eq!(to.read_plaintext(&mut []), Ok(TlsProgress::Bytes(0)));
            // One without data, shorter than where the last one's ended.
            let sealed = from.run(|live, _| live.seal(0, |open, out| open.send(&[], out)));
            assert_eq!(sealed, Ok(()));
            for record in records(from) {
                assert!(record.len() < 100);
                assert!(to.give(&record, false).unwrap());
            }
            assert_eq!(to.read_plaintext(&mut []), Ok(TlsProgress::Bytes(0)));
            assert_eq!(
                to.read_plaintext(&mut [0; 1]),
                Ok(TlsProgress::Blocked(BlockedOn::PeerInput))
            );
        }
    }
}

/// A server of TLS 1.3 has nothing to send when its handshake is done, so no
/// caller drains it then.
#[test]
fn a_finished_handshake_leaves_no_room_behind() {
    let authority = Authority::new();
    let clocks = [Clock::new(), Clock::new()];
    let (secret, leaf) = key();
    let mut parameters = f::Parameters::new(false);
    // An extension nobody knows, to have a long chain.
    let filler = f::extension(0x7f, false, vec![0; 15_000]);
    parameters.extensions.push(filler);
    let leaf = f::make(&leaf, &authority.key, &parameters).unwrap();
    let mut chain = pem("CERTIFICATE", &leaf);
    chain.extend_from_slice(&authority.pem());
    let long = Certified {
        chain,
        secret: pem("PRIVATE KEY", &secret),
        name: "localhost",
    };
    let config = smtp(long.identity(), &clocks[1]);
    let limit = MAX_CONTENT + Connection::ROOM;
    assert!(config.flight() > limit, "{}", config.flight());
    let trusting = authority.client(&clocks[0], TlsProtocol::Smtp);
    let mut client = TlsSession::client(trusting, "localhost").unwrap();
    let mut server = TlsSession::server(config).unwrap();
    for hello in records(&mut client) {
        assert!(server.give(&hello, false).unwrap());
    }
    for record in records(&mut server) {
        assert!(client.give(&record, false).unwrap());
    }
    for record in records(&mut client) {
        assert!(server.give(&record, false).unwrap());
    }
    for session in [&client, &server] {
        assert!(session.status().handshake.is_some());
        let live = session.live.as_ref().unwrap();
        assert!(matches!(live.state, Some(State::Open(_))));
        let held = (live.output.capacity(), live.input.capacity());
        assert!(held.0 <= limit && held.1 <= limit, "{held:?}");
    }
}

#[test]
fn a_handshake_waits_for_its_output() {
    let mut pair = Pair::new();
    assert_eq!(
        pair.client.queue_plaintext(b"credential"),
        Ok(TlsProgress::Blocked(BlockedOn::DrainCiphertext))
    );
    for hello in records(&mut pair.client) {
        assert!(!pair.server.give(&hello, true).unwrap());
        assert!(pair.server.give(&hello, false).unwrap());
    }
    assert_eq!(
        pair.client.read_plaintext(&mut [0; 8]),
        Ok(TlsProgress::Blocked(BlockedOn::PeerInput))
    );
    assert!(!pair.server.status().wants_input);
    let flight = records(&mut pair.server);
    assert!(pair.server.status().wants_input);
    assert_eq!(pair.server.status().handshake, None);
    for record in flight {
        assert!(pair.client.give(&record, false).unwrap());
    }
    // The client is done, but has its Finished to send first.
    assert!(pair.client.status().handshake.is_some());
    assert!(!pair.client.status().write_ready);
}

#[test]
fn a_name_is_checked_before_the_clock_and_against_the_leaf() {
    let Pair {
        configs: (config, _),
        clocks: [clock, _],
        ..
    } = Pair::new();
    let calls = clock.calls.load(Ordering::SeqCst);
    for name in [
        "",
        "127.0.0.1",
        "::1",
        "localhost.",
        "*.mail.test",
        "a_b",
        "-a",
    ] {
        let refused = TlsSession::client(config.clone(), name);
        assert_eq!(refused.err(), Some(TlsError::Invalid), "{name}");
    }
    assert_eq!(clock.calls.load(Ordering::SeqCst), calls);
    let mut pair = Pair::named("wrong.mail.test");
    let error = TlsError::Verification(V::Name);
    assert_eq!(connect(&mut pair.client, &mut pair.server), Err(error));
    assert_failed(&mut pair.client, error);
}

#[test]
fn a_server_is_believed_under_its_ca_and_in_its_time() {
    let mut pair = Pair::new();
    let other = Authority::new().client(&pair.clocks[0], TlsProtocol::Smtp);
    pair.client = TlsSession::client(other, "localhost").unwrap();
    // The authorities share a name, so the key is what differs.
    let result = connect(&mut pair.client, &mut pair.server);
    let error = result.unwrap_err();
    assert!(
        matches!(error, TlsError::Verification(V::Untrusted | V::Signature)),
        "{error:?}"
    );
    assert_failed(&mut pair.client, error);
    for (time, reason) in [(LAST, V::Expired), (1_000_000_000, V::NotYetValid)] {
        let mut pair = Pair::new();
        pair.clocks[0].set(time);
        let error = TlsError::Verification(reason);
        assert_eq!(connect(&mut pair.client, &mut pair.server), Err(error));
        assert_failed(&mut pair.client, error);
    }
}

#[test]
fn halves_close_apart_and_later_records_are_dropped() {
    let mut pair = Pair::open();
    pair.server.close().unwrap();
    let close = records(&mut pair.server).concat();
    assert_eq!(
        pair.client.receive_record(&close, false),
        Ok(TlsProgress::Bytes(close.len()))
    );
    let status = pair.client.status();
    assert!(status.read_closed && !status.write_closed && status.write_ready);
    assert_eq!(pair.client.read_plaintext(&mut []), Ok(TlsProgress::Eof));
    assert_eq!(pair.client.transport_eof(), Ok(()));
    assert!(pair.client.write(b"after peer close"));
    pair.client.close().unwrap();
    let queued = pair.client.status().ciphertext_pending;
    pair.client.close().unwrap();
    assert_eq!(pair.client.status().ciphertext_pending, queued);
    assert_eq!(pair.client.status().phase, TlsPhase::Closing);
    for record in records(&mut pair.client) {
        assert!(pair.server.give(&record, false).unwrap());
        let mut bytes = [0; 16];
        if pair.server.read(&mut bytes) == Some(16) {
            assert_eq!(&bytes, b"after peer close");
        }
    }
    assert_eq!(pair.server.read(&mut [0; 1]), None);
    for session in [&mut pair.client, &mut pair.server] {
        assert_eq!(session.status().phase, TlsPhase::Closed);
        let junk = [23, 3, 3, 0, 1, 0xff];
        assert!(session.give(&junk, false).unwrap());
        assert_eq!(session.status().phase, TlsPhase::Closed);
        assert_eq!(
            session.receive_record(&junk[..5], false),
            Err(TlsError::Protocol)
        );
        assert_failed(session, TlsError::Protocol);
    }
}

/// The data that wears a key out goes with the close behind it.
#[test]
fn a_worn_key_closes() {
    let mut pair = Pair::open();
    let queued = pair.client.run(|live, _| live.queue(b"last", |_| true));
    assert_eq!(queued, Ok(()));
    let status = pair.client.status();
    assert!(status.write_closed && !status.read_closed && !status.write_ready);
    assert_eq!(status.phase, TlsPhase::Closing);
    let [data, close] = records(&mut pair.client).try_into().unwrap();
    assert!(pair.server.give(&data, false).unwrap());
    let mut bytes = [0; 9];
    assert_eq!(pair.server.read(&mut bytes), Some(4));
    assert_eq!(&bytes[..4], b"last");
    assert!(pair.server.give(&close, false).unwrap());
    assert_eq!(pair.server.read(&mut bytes), None);
    assert_eq!(pair.server.transport_eof(), Ok(()));
    let refused = Err(TlsError::Invalid);
    assert_eq!(pair.client.queue_plaintext(b"more"), refused);
}

#[test]
fn a_cut_stream_and_a_misplaced_close_fail() {
    let mut pair = Pair::open();
    assert_eq!(pair.client.transport_eof(), Err(TlsError::Protocol));
    assert_failed(&mut pair.client, TlsError::Protocol);
    pair.server.close().unwrap();
    assert_eq!(
        pair.server.queue_plaintext(b"forbidden"),
        Err(TlsError::Invalid)
    );
    assert_failed(&mut pair.server, TlsError::Invalid);
    let mut pair = Pair::new();
    assert_eq!(pair.client.close(), Err(TlsError::Invalid));
    assert_failed(&mut pair.client, TlsError::Invalid);
    assert_eq!(pair.server.transport_eof(), Err(TlsError::Protocol));
    assert_failed(&mut pair.server, TlsError::Protocol);
    let mut pair = Pair::open();
    pair.client.abort();
    assert_failed(&mut pair.client, TlsError::Invalid);
}

#[test]
fn unread_plaintext_holds_the_next_record_back() {
    let mut pair = Pair::open();
    assert!(pair.server.write(b"first"));
    let first = records(&mut pair.server).concat();
    assert!(pair.server.write(b"second"));
    let second = records(&mut pair.server).concat();
    assert!(pair.client.give(&first, false).unwrap());
    let before = pair.client.status();
    assert_eq!((before.plaintext_pending, before.wants_input), (5, false));
    assert_eq!(
        pair.client.receive_record(&second, false),
        Ok(TlsProgress::Blocked(BlockedOn::DrainPlaintext))
    );
    assert_eq!(pair.client.status(), before);
    let mut bytes = [0; 6];
    assert_eq!(pair.client.read(&mut bytes[..2]), Some(2));
    assert_eq!(
        pair.client.read_plaintext(&mut []),
        Ok(TlsProgress::Bytes(0))
    );
    assert_eq!(pair.client.read(&mut bytes[2..]), Some(3));
    assert_eq!(&bytes[..5], b"first");
    assert!(pair.client.give(&second, false).unwrap());
    assert_eq!(pair.client.read(&mut bytes), Some(6));
    assert_eq!(&bytes, b"second");
    assert_eq!(pair.client.queue_plaintext(&[]), Ok(TlsProgress::Bytes(0)));
    assert_eq!(pair.client.drain_ciphertext(&mut []), Ok(0));
}

#[test]
fn records_that_are_not_one_whole_good_one_fail_and_say_nothing() {
    // Each before a handshake's end, and after.
    for open in [false, true] {
        for (about, wire) in [
            ("none", &[][..]),
            ("a cut header", &[22, 3, 3, 0]),
            ("a cut body", &[22, 3, 3, 0, 4, 1, 0]),
            ("one and a half", &[22, 3, 3, 0, 1, 1, 22, 3]),
            ("no such type", &[99, 3, 3, 0, 1, 0]),
            ("too long", &[23, 3, 3, 0x48, 0]),
            ("a close in the clear", &[21, 3, 3, 0, 2, 1, 0]),
            ("user_canceled in the clear", &[21, 3, 3, 0, 2, 1, 90]),
        ] {
            let mut pair = if open { Pair::open() } else { Pair::new() };
            if open {
                pair.server.close().unwrap();
            }
            let result = pair.server.receive_record(wire, false);
            assert!(
                matches!(result, Err(TlsError::Protocol | TlsError::Capacity)),
                "{about}: {result:?}"
            );
            assert_failed(&mut pair.server, result.unwrap_err());
        }
    }
    let mut pair = Pair::open();
    assert!(pair.server.write(b"changed on the way"));
    let mut wire = records(&mut pair.server).concat();
    *wire.last_mut().unwrap() ^= 1;
    let result = pair.client.receive_record(&wire, false);
    assert_eq!(result, Err(TlsError::Protocol));
    assert_failed(&mut pair.client, TlsError::Protocol);
}

#[test]
fn a_client_says_what_a_server_of_tls12_lacks() {
    for (extension, error) in [
        (&[0xff, 1, 0, 1, 0][..], TlsError::Unbound),
        (&[0, 0x17, 0, 0], TlsError::Renegotiation),
    ] {
        // A ServerHello of TLS 1.2: its random, no session, suite 0xc02f.
        let mut hello = vec![3, 3];
        hello.extend([7; 32]);
        hello.extend([0, 0xc0, 0x2f, 0, 0, extension.len() as u8]);
        hello.extend(extension);
        let length = hello.len() as u8;
        let mut wire = vec![22, 3, 3, 0, length + 4, 2, 0, 0, length];
        wire.extend(hello);
        let mut pair = Pair::new();
        assert!(!records(&mut pair.client).is_empty());
        assert_eq!(pair.client.receive_record(&wire, false), Err(error));
        assert_failed(&mut pair.client, error);
        assert!(error.to_string().starts_with("TLS 1.2 without "));
    }
}

/// So that a log counts the peers too old to be served.
#[test]
fn a_server_says_what_a_client_has_not_in_common() {
    // The extended master secret, secure renegotiation, P-256 and ECDSA.
    let extensions = [
        &[0, 0x17, 0, 0, 0xff, 1, 0, 1, 0, 0, 10, 0, 4, 0, 2, 0, 23][..],
        &[0, 13, 0, 4, 0, 2, 4, 3],
    ]
    .concat();
    for (version, suite, error) in [
        (1, [0xc0, 0x2b], Some(TlsError::Version)),
        (3, [0, 0x2f], Some(TlsError::Negotiation)),
        (3, [0xc0, 0x2b], None),
    ] {
        let mut hello = vec![3, version];
        hello.extend([7; 32]);
        hello.extend([0, 0, 2, suite[0], suite[1], 1, 0]);
        hello.extend([0, extensions.len() as u8]);
        hello.extend(&extensions);
        let length = hello.len() as u8;
        let mut wire = vec![22, 3, 1, 0, length + 4, 1, 0, 0, length];
        wire.extend(hello);
        let mut pair = Pair::new();
        let result = pair.server.receive_record(&wire, false);
        assert_eq!(result.err(), error);
        if let Some(error) = error {
            assert_failed(&mut pair.server, error);
            assert!(error.to_string().ends_with(" in common"));
        }
    }
}

#[test]
fn an_unwind_or_a_broken_clock_ends_what_it_should() {
    let mut pair = Pair::open();
    let result = pair.client.run::<()>(|_, _| panic!("synthetic unwind"));
    assert_eq!(result, Err(TlsError::Crypto));
    assert_failed(&mut pair.client, TlsError::Crypto);
    let (config, server_config) = pair.configs;
    let mut second = TlsSession::client(config.clone(), "localhost").unwrap();
    let mut third = TlsSession::client(config.clone(), "localhost").unwrap();
    let clock = &pair.clocks[0];
    // No time now: that call's session is lost, and no other.
    clock.set(0);
    assert_eq!(second.read_plaintext(&mut [0; 1]), Err(TlsError::Clock));
    clock.set(NOW);
    assert_failed(&mut second, TlsError::Clock);
    assert!(third.drain_ciphertext(&mut [0; 1]).is_ok());
    // A clock that unwinds is no clock again, for any session.
    clock.set(u64::MAX);
    assert_eq!(third.drain_ciphertext(&mut []), Err(TlsError::Crypto));
    clock.set(NOW);
    let after = TlsSession::client(config, "localhost");
    assert_eq!(after.err(), Some(TlsError::Crypto));
    pair.clocks[1].set(u64::MAX);
    assert_eq!(pair.server.read_plaintext(&mut []), Err(TlsError::Crypto));
    pair.clocks[1].set(NOW);
    let after = TlsSession::server(server_config);
    assert_eq!(after.err(), Some(TlsError::Crypto));
}

#[test]
fn a_clock_retired_during_a_call_fails_that_call() {
    let mut pair = Pair::open();
    let clock = pair.clocks[0].handle.clone();
    let time = pair.clocks[0].time.clone();
    let result = pair.client.run(|_, _| {
        time.store(u64::MAX, Ordering::SeqCst);
        assert_eq!(clock.now(), Err(TlsError::Crypto));
        Ok(())
    });
    assert_eq!(result, Err(TlsError::Crypto));
    assert_failed(&mut pair.client, TlsError::Crypto);
}

/// Two names of one CA's, the first with the shorter life.
fn routed() -> (Authority, [Arc<ServerIdentity>; 2]) {
    let authority = Authority::new();
    let identities = [
        authority.certify("old.test", b"280101000000Z").identity(),
        authority.certify("new.test", b"350101000000Z").identity(),
    ];
    (authority, identities)
}

fn https(identities: &[Arc<ServerIdentity>], clock: &Clock) -> Result<ServerConfig, TlsError> {
    let selection = IdentitySelection::RequiredName;
    let handle = clock.handle.clone();
    ServerConfig::new(identities, TlsProtocol::Http1, selection, None, handle)
}

#[test]
fn a_name_selects_its_identity_which_must_still_be_valid() {
    let (authority, identities) = routed();
    let clocks = [Clock::new(), Clock::new()];
    let config = Arc::new(https(&identities, &clocks[1]).unwrap());
    let trusting = authority.client(&clocks[0], TlsProtocol::Http1);
    let client = |name| TlsSession::client(trusting.clone(), name).unwrap();
    let server = || TlsSession::server(config.clone()).unwrap();
    for name in ["old.test", "new.test"] {
        assert_eq!(exchange(&mut client(name), &mut server()), TlsVersion::V13);
    }
    let mut unknown = server();
    let result = connect(&mut client("other.test"), &mut unknown);
    assert_eq!(result, Err(TlsError::Protocol));
    assert_failed(&mut unknown, TlsError::Protocol);

    let expired = TlsError::Verification(V::Expired);
    let (mut old, mut kept) = (client("old.test"), server());
    connect(&mut old, &mut kept).unwrap();
    // Chosen while valid, and no longer so at the client's Finished.
    let mut during = server();
    for record in records(&mut client("old.test")) {
        assert!(during.give(&record, false).unwrap());
    }
    clocks[1].set(LATER);
    assert_eq!(during.drain_ciphertext(&mut [0; 64]), Err(expired));
    assert_failed(&mut during, expired);
    let mut late = server();
    let hello = records(&mut client("old.test")).concat();
    assert_eq!(late.receive_record(&hello, false), Err(expired));
    assert_failed(&mut late, expired);
    connect(&mut client("new.test"), &mut server()).unwrap();
    assert!(kept.write(b"still authenticated"));
    assert_eq!(https(&identities, &clocks[1]).err(), Some(expired));
}

#[test]
fn an_only_identity_that_expired_starts_no_session() {
    let clock = Clock::new();
    let identity = Authority::new().certify("localhost", b"280101000000Z");
    let config = smtp(identity.identity(), &clock);
    clock.set(LATER);
    let error = TlsSession::server(config).err();
    assert_eq!(error, Some(TlsError::Verification(V::Expired)));
}

#[test]
fn a_name_is_matched_as_the_policy_says() {
    use IdentitySelection::{DefaultIdentity, MatchPresentName, RequiredName};
    let (_, identities) = routed();
    let clock = Clock::new();
    let one = &identities[1..];
    let of = |identities: &[_], protocol, selection| {
        ServerConfig::new(identities, protocol, selection, None, clock.handle.clone()).unwrap()
    };
    let required = of(&identities, TlsProtocol::Http1, RequiredName);
    let present = of(one, TlsProtocol::Smtp, MatchPresentName);
    let default = of(one, TlsProtocol::Smtp, DefaultIdentity);
    let refused = Err(TlsError::Protocol);
    for (name, by_required, by_present, by_default) in [
        (None, refused, Ok(0), Ok(0)),
        (Some("NEW.test"), Ok(1), Ok(0), Ok(0)),
        (Some("old.test"), Ok(0), refused, Ok(0)),
        (Some("sub.new.test"), refused, refused, Ok(0)),
        (Some("new.test."), refused, refused, refused),
        (Some("192.0.2.7"), refused, refused, refused),
        (Some(""), refused, refused, refused),
    ] {
        assert_eq!(required.select(name), by_required, "{name:?}");
        assert_eq!(present.select(name), by_present, "{name:?}");
        assert_eq!(default.select(name), by_default, "{name:?}");
    }
}

#[test]
fn an_address_asked_for_as_a_name_is_refused() {
    let mut pair = Pair::new();
    let mut hello = records(&mut pair.client).concat();
    let at = hello.windows(9).position(|bytes| bytes == b"localhost");
    let at = at.unwrap();
    hello[at..at + 9].copy_from_slice(b"127.0.0.1");
    let result = pair.server.receive_record(&hello, false);
    assert_eq!(result, Err(TlsError::Protocol));
    assert_failed(&mut pair.server, TlsError::Protocol);
}

#[test]
fn a_server_configuration_has_bounds_and_one_role() {
    use IdentitySelection::{DefaultIdentity, MatchPresentName, RequiredName};
    let clock = Clock::new();
    let (authority, identities) = routed();
    let of = |identities: &[_], protocol, selection, clients: Option<&TrustStore>| {
        ServerConfig::new(
            identities,
            protocol,
            selection,
            clients,
            clock.handle.clone(),
        )
    };
    let config = https(&identities, &clock).unwrap();
    assert_eq!((config.identity_count(), config.binding_count()), (2, 2));
    let one = &identities[..1];
    let twice = [identities[0].clone(), identities[0].clone()];
    let many: Vec<_> = (0..17).map(|_| identities[0].clone()).collect();
    for (about, identities, protocol, selection) in [
        ("none", &[][..], TlsProtocol::Http1, RequiredName),
        ("17", &many, TlsProtocol::Http1, RequiredName),
        ("a name twice", &twice, TlsProtocol::Http1, RequiredName),
        ("web by default", one, TlsProtocol::Http1, DefaultIdentity),
        ("web if named", one, TlsProtocol::Http1, MatchPresentName),
        ("mail by name", one, TlsProtocol::Smtp, RequiredName),
        (
            "mail for two",
            &identities,
            TlsProtocol::Smtp,
            MatchPresentName,
        ),
    ] {
        let refused = of(identities, protocol, selection, None);
        assert_eq!(refused.err(), Some(TlsError::Invalid), "{about}");
    }
    let public = TrustStore::public_roots().unwrap();
    let smtp = |trust| of(one, TlsProtocol::Smtp, DefaultIdentity, Some(trust));
    assert_eq!(smtp(&public).err(), Some(TlsError::Invalid));
    let private = authority.trust();
    let mutual = smtp(&private).unwrap();
    assert!(format!("{mutual:?}").contains("mandatory_client_auth: true"));
    assert!(mutual.storage() > config.storage());
    clock.set(0);
    assert_eq!(https(&identities, &clock).err(), Some(TlsError::Clock));
    let client = ClientConfig::new(&private, clock.handle.clone(), TlsProtocol::Smtp);
    assert_eq!(client.err(), Some(TlsError::Clock));
}

#[test]
fn a_required_client_certificate_is_missed() {
    let clock = Clock::new();
    let authority = Authority::new();
    let config = ServerConfig::new(
        &[authority.localhost().identity()],
        TlsProtocol::Smtp,
        IdentitySelection::DefaultIdentity,
        Some(&authority.trust()),
        clock.handle.clone(),
    );
    let mut server = TlsSession::server(Arc::new(config.unwrap())).unwrap();
    let trusting = authority.client(&clock, TlsProtocol::Smtp);
    let mut client = TlsSession::client(trusting, "localhost").unwrap();
    let error = TlsError::Verification(V::Missing);
    assert_eq!(connect(&mut client, &mut server), Err(error));
    assert_failed(&mut server, error);
}

#[test]
fn sessions_and_configurations_go_between_threads() {
    fn shareable<T: Send + Sync>() {}
    shareable::<ClientConfig>();
    shareable::<ServerConfig>();
    shareable::<ServerIdentity>();
    shareable::<TrustStore>();
    fn movable<T: Send>() {}
    movable::<TlsSession>();
}
