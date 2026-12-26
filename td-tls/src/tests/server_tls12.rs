//! The server against a TLS 1.2 client that follows a script, right or wrong.
#![allow(clippy::panic, clippy::type_complexity)]
use super::super::client::MAX_FLIGHT;
use super::super::connection::{Connection, Failure};
use super::super::exchange::Group;
use super::super::message::{Alpn, Protocol};
use super::super::peer::Progress;
use super::super::prf::MasterSecret;
use super::super::proof::Trust;
use super::super::record::{Kind, Opener, Sealer};
use super::super::schedule::Transcript;
use super::super::signature::Side;
use super::super::suite::{Suite, Version};
use super::super::{ClientHandshake, Entropy, Error, ServerHandshake};
use super::mutate::Mutator;
use super::server::{
    fresh, key, named, protocols, serve_from, Hello, ALPN, CCS, GROUPS, NAME, SCHEMES, SHARES,
    VERSIONS,
};
use super::{chain, deliver, extension, message, open, records, root, rounds, run, seal, NOW};
use td_x509::{Anchor, Anchors, ServerName};

const POINTS: u16 = 11;
const BOUND: u16 = 23;
const FRESH: u16 = 0xff01;
const CHACHA: [u8; 2] = [0xcc, 0xa9];

type Records = Vec<Vec<u8>>;

fn hello() -> Hello {
    let mut hello = Hello::new();
    hello.remove(VERSIONS);
    hello.remove(SHARES);
    hello.suites = CHACHA.to_vec();
    hello.set(BOUND, vec![]);
    hello.set(FRESH, vec![0]);
    hello
}

fn plain(kind: Kind, content: &[u8]) -> Vec<u8> {
    [&[kind.code(), 3, 3], &run(2, content)[..]].concat()
}

struct Script {
    hello: Hello,
    alpn: Alpn,
    asks: bool,
    group: Group,
    share: fn(&mut Vec<u8>),
    finished: fn(&mut Vec<u8>),
    /// The records of ClientKeyExchange, ChangeCipherSpec and Finished, and a
    /// sealer of the same key for more.
    last: Last,
    /// How many messages the server can make.
    messages: usize,
    /// An alert before the hello, and one before those last records.
    early: Option<Vec<u8>>,
    late: Option<Vec<u8>>,
}

struct Played {
    connection: Connection,
    protocol: Option<Protocol>,
    suite: Suite,
    /// The extensions of its ServerHello.
    extensions: Vec<u8>,
    sealer: Sealer,
    opener: Opener,
}

type Refused = (Failure, Vec<u8>);

impl Script {
    fn new() -> Self {
        Self::of(hello())
    }

    fn of(hello: Hello) -> Self {
        Self {
            hello,
            alpn: Alpn::None,
            asks: false,
            group: Group::X25519,
            share: |_| {},
            finished: |_| {},
            last: |_, records| records,
            messages: usize::MAX,
            early: None,
            late: None,
        }
    }

    fn play(self) -> Result<Option<Played>, Refused> {
        let greeting = message(1, &self.hello.body());
        let record = plain(Kind::Handshake, &greeting);
        let lend = |handshake, record: &[u8]| {
            serve_from(Version::Tls12, handshake, record, self.alpn, self.asks)
        };
        let mut start = fresh();
        start.fail_after(self.messages);
        if let Some(alert) = &self.early {
            start = match lend(start, &plain(Kind::Alert, alert))? {
                (Progress::More(handshake, _), _) => handshake,
                _ => panic!("it is over early"),
            };
        }
        let (mut handshake, out) = match lend(start, &record)? {
            (Progress::More(handshake, _), out) => (handshake, out),
            _ => panic!("it is over early"),
        };

        // Four messages in the clear, a record each.
        let flight = records(&out);
        assert!(flight.iter().all(|record| record[..3] == [22, 3, 3]));
        let kinds: Vec<_> = flight.iter().map(|record| record[5]).collect();
        assert_eq!(kinds, [2, 11, 12, 14]);
        let said: Vec<_> = flight.iter().map(|record| record[9..].to_vec()).collect();
        let random: [u8; 32] = said[0][2..34].try_into().unwrap();
        assert_eq!(random[..24], [3; 24]);
        assert_eq!(random[24..], *b"DOWNGRD\x01");
        // TLS 1.2, no session, this suite and no compression.
        assert_eq!(said[0][..2], [3, 3]);
        assert_eq!(said[0][34], 0);
        let code = u16::from_be_bytes([said[0][35], said[0][36]]);
        let suite = Suite::from_tls12(code).unwrap().0;
        assert_eq!(said[0][37], 0);
        let extensions = said[0][38..].to_vec();
        assert_eq!(extensions, run(2, &extensions[2..]));
        let list: Vec<u8> = chain().iter().flat_map(|der| run(3, der)).collect();
        assert_eq!(said[1], run(3, &list));
        let own = key(self.group);
        let length = 4 + own.public.as_bytes().len();
        let params = &said[2][..length];
        assert_eq!(params[0], 3);
        assert_eq!(params[1..3], self.group.code().to_be_bytes());
        assert_eq!(usize::from(params[3]), length - 4);
        assert_eq!(said[2][length..length + 2], [4, 3]);
        let leaf = chain().remove(0);
        let leaf = td_x509::Certificate::parse(&leaf).unwrap();
        let signature = &said[2][length + 4..];
        assert_eq!(said[2][length + 2..], run(2, signature));
        let signed = [&[9; 32], &random, params].concat();
        leaf.public_key()
            .unwrap()
            .verify(td_x509::Algorithm::EcdsaSha256, &signed, signature)
            .unwrap();
        assert!(said[3].is_empty());

        let mut transcript = Transcript::new().choose(suite.hash()).unwrap();
        transcript.update(&greeting);
        flight
            .iter()
            .for_each(|record| transcript.update(&record[5..]));
        let mut share = run(1, own.public.as_bytes());
        (self.share)(&mut share);
        let exchange = message(16, &share);
        transcript.update(&exchange);
        let shared = own.agree(&params[4..]).unwrap();
        let hash = transcript.digest().unwrap();
        let master = MasterSecret::new(suite, shared.as_bytes(), &hash);
        let [client, server] = master.traffic(&[9; 32], &random).unwrap();
        let mut sealer = Sealer::tls12(suite, &client).unwrap();
        let mut opener = Opener::tls12(suite, &server).unwrap();
        let mut verify = master.finished(Side::Client, &hash).to_vec();
        (self.finished)(&mut verify);
        let finished = message(20, &verify);
        transcript.update(&finished);
        let last = vec![
            plain(Kind::Handshake, &exchange),
            CCS.to_vec(),
            seal(&mut sealer, Kind::Handshake, &finished),
        ];
        let mut spare = Sealer::tls12(suite, &client).unwrap();
        let mut last = (self.last)(&mut spare, last);
        if let Some(alert) = &self.late {
            last.insert(0, plain(Kind::Alert, alert));
        }
        for (at, record) in last.iter().enumerate() {
            let (established, out) = match lend(handshake, record)? {
                (Progress::More(more, _), out) => {
                    assert!(out.is_empty());
                    handshake = more;
                    continue;
                }
                (Progress::Done(established, _), out) => (established, out),
            };
            assert_eq!(at + 1, last.len());
            let [change, finished] = &records(&out)[..] else {
                panic!("not two records");
            };
            assert_eq!(change, CCS);
            let verify = master.finished(Side::Server, &transcript.digest().unwrap());
            let expected = (Kind::Handshake, message(20, &verify));
            assert_eq!(open(&mut opener, finished), expected);
            assert!(established.peer.certificates().unwrap().is_none());
            return Ok(Some(Played {
                connection: established.connection,
                protocol: established.protocol,
                suite: established.suite,
                extensions: extensions[2..].to_vec(),
                sealer,
                opener,
            }));
        }
        Ok(None)
    }

    fn done(self) -> Played {
        match self.play() {
            Ok(Some(played)) => played,
            Ok(None) => panic!("it waits for more"),
            Err((failure, _)) => panic!("{:?}", failure.error),
        }
    }

    fn error(self) -> Option<Error> {
        self.play().err().map(|(failure, _)| failure.error)
    }
}

fn talk(played: &mut Played) {
    for data in [&b"one"[..], b"another"] {
        let record = seal(&mut played.sealer, Kind::Application, data);
        let heard = deliver(&mut played.connection, &record);
        assert_eq!(heard, Ok(Some(data.to_vec())));
        let mut out = vec![0; data.len() + Connection::ROOM];
        let length = played.connection.send(data, &mut out).unwrap();
        let heard = open(&mut played.opener, &out[..length]);
        assert_eq!(heard, (Kind::Application, data.to_vec()));
    }
}

#[test]
pub(super) fn every_suite_and_group() {
    for (code, suite) in [
        (0xc02c_u16, Suite::Aes256GcmSha384),
        (0xc02b, Suite::Aes128GcmSha256),
        (0xcca9, Suite::ChaCha20Poly1305Sha256),
    ] {
        // P-256 must be there for the key, and td has it before P-384.
        for group in [Group::X25519, Group::P256] {
            let groups = [group, Group::P256].map(|group| group.code().to_be_bytes());
            let mut hello = hello().with(GROUPS, run(2, &groups.concat()));
            hello.suites = code.to_be_bytes().to_vec();
            let mut script = Script::of(hello);
            script.group = group;
            let mut played = script.done();
            assert_eq!(played.suite, suite);
            assert_eq!(played.connection.version(), Version::Tls12);
            talk(&mut played);
        }
    }
}

#[test]
fn what_a_hello_must_have() {
    let refused = |change: &dyn Fn(&mut Hello)| {
        let mut hello = hello();
        change(&mut hello);
        Script::of(hello).error()
    };
    assert_eq!(refused(&|_| {}), None);
    // Versions: as the extension has it, or without one the older field.
    let versions = |list: &[u8]| {
        let list = run(1, list);
        refused(&|h| h.set(VERSIONS, list.clone()))
    };
    assert_eq!(versions(&[3, 3]), None);
    assert_eq!(versions(&[0x3a, 0x3a, 3, 3, 3, 2]), None);
    assert_eq!(versions(&[3, 2, 3, 1]), Some(Error::Version));
    assert_eq!(refused(&|h| h.legacy = [3, 4]), None);
    assert_eq!(refused(&|h| h.legacy = [3, 2]), Some(Error::Version));
    assert_eq!(refused(&|h| h.legacy = [3, 0]), Some(Error::Version));
    // RSA's suites, CBC, TLS 1.3's: none of them for this.
    for suites in [
        &[0xc0, 0x2f][..],
        &[0xcc, 0xa8],
        &[0xc0, 9],
        &[0, 0x9c],
        &[0x13, 1],
    ] {
        let refused = refused(&|h| h.suites = suites.to_vec());
        assert_eq!(refused, Some(Error::Negotiation), "{suites:x?}");
    }
    assert_eq!(refused(&|h| h.compression = vec![1, 0]), None);
    assert_eq!(refused(&|h| h.compression = vec![1]), Some(Error::Illegal));
    assert_eq!(refused(&|h| h.remove(BOUND)), Some(Error::Unbound));
    assert_eq!(refused(&|h| h.set(BOUND, vec![0])), Some(Error::Decode));
    // One that renegotiates, and one that does not know what that is.
    let renewed = refused(&|h| h.set(FRESH, run(1, &[1; 12])));
    assert_eq!(renewed, Some(Error::Renegotiation));
    assert_eq!(refused(&|h| h.set(FRESH, vec![])), Some(Error::Decode));
    // TLS 1.3's share is read, though there is no use for it here.
    assert_eq!(refused(&|h| h.set(SHARES, vec![0, 0])), None);
    assert_eq!(refused(&|h| h.set(SHARES, vec![0])), Some(Error::Decode));
    assert_eq!(refused(&|h| h.remove(FRESH)), None);
    assert_eq!(refused(&|h| h.set(POINTS, vec![2, 1, 0])), None);
    assert_eq!(
        refused(&|h| h.set(POINTS, vec![1, 1])),
        Some(Error::Illegal)
    );
    assert_eq!(refused(&|h| h.set(POINTS, vec![2, 0])), Some(Error::Decode));
    let groups = refused(&|h| h.set(GROUPS, run(2, &[0, 30])));
    assert_eq!(groups, Some(Error::Negotiation));
    // Its key's curve too, whatever group the shares are of.
    let groups = refused(&|h| h.set(GROUPS, run(2, &[0, 29, 0, 24])));
    assert_eq!(groups, Some(Error::Negotiation));
    assert_eq!(refused(&|h| h.remove(GROUPS)), Some(Error::Negotiation));
    let schemes = refused(&|h| h.set(SCHEMES, run(2, &[8, 4, 5, 3])));
    assert_eq!(schemes, Some(Error::Negotiation));
    assert_eq!(refused(&|h| h.remove(SCHEMES)), Some(Error::Negotiation));
    let other = refused(&|h| h.set(NAME, named(b"other.example")));
    assert_eq!(other, Some(Error::Host));
}

#[test]
fn its_hello_answers_what_was_offered() {
    let answered = |hello: Hello, alpn: Alpn| {
        let played = Script {
            alpn,
            ..Script::of(hello)
        }
        .done();
        (played.extensions, played.protocol)
    };
    let all = hello()
        .with(POINTS, vec![1, 0])
        .with(ALPN, protocols(&[b"h3", b"http/1.1", b"h2"]));
    let (bound, fresh) = (extension(BOUND, &[]), extension(FRESH, &[0]));
    let whole = [
        &bound[..],
        &fresh,
        &extension(POINTS, &[1, 0]),
        &extension(NAME, &[]),
        &extension(ALPN, &protocols(&[b"h2"])),
    ]
    .concat();
    let expected = (whole, Some(Protocol::Http2));
    assert_eq!(answered(all, Alpn::Http2OrHttp1), expected);
    let mut least = hello();
    least.remove(FRESH);
    least.remove(NAME);
    assert_eq!(answered(least.clone(), Alpn::Http1), (bound.clone(), None));
    // The same asked by a suite that is none.
    least.suites = vec![0, 0xff, 0xcc, 0xa9];
    let both = [bound, fresh].concat();
    assert_eq!(answered(least, Alpn::None), (both, None));
    let script = Script {
        alpn: Alpn::Http1,
        ..Script::of(hello().with(ALPN, protocols(&[b"h3"])))
    };
    assert_eq!(script.error(), Some(Error::Protocol));
}

#[test]
fn who_is_not_served_tls12() {
    // A service of TLS 1.3 alone, and one that wants a client's certificate.
    let record = plain(Kind::Handshake, &message(1, &hello().body()));
    for (oldest, asks) in [(Version::Tls13, false), (Version::Tls12, true)] {
        let refused = serve_from(oldest, fresh(), &record, Alpn::None, asks);
        let (failure, told) = refused.err().unwrap();
        assert_eq!(failure.error, Error::Version);
        assert_eq!(told, [21, 3, 3, 0, 2, 2, 70]);
    }
    // One that was asked for a TLS 1.3 share.
    let newer = Hello::new().with(SHARES, vec![0, 0]);
    let record = plain(Kind::Handshake, &message(1, &newer.body()));
    let again = serve_from(Version::Tls12, fresh(), &record, Alpn::None, false);
    let Ok((Progress::More(handshake, _), _)) = again else {
        panic!("no retry");
    };
    let record = plain(Kind::Handshake, &message(1, &hello().body()));
    let refused = serve_from(Version::Tls12, handshake, &record, Alpn::None, false);
    assert_eq!(refused.err().unwrap().0.error, Error::Illegal);
}

/// TLS 1.3 for a client that offers it, whatever else either has.
#[test]
fn the_newer_version_comes_first() {
    let mut both = Hello::new().with(VERSIONS, run(1, &[3, 3, 3, 4]));
    both.suites.splice(0..0, CHACHA);
    both.set(BOUND, vec![]);
    let shares = both.extensions.iter().position(|(kind, _)| *kind == SHARES);
    let shares = both.extensions.remove(shares.unwrap());
    both.extensions.push(shares);
    let record = plain(Kind::Handshake, &message(1, &both.body()));
    let served = serve_from(Version::Tls12, fresh(), &record, Alpn::None, false);
    let (_, out) = served.ok().unwrap();
    let hello = records(&out).remove(0);
    // It has a version extension, and no mark at the end of its random.
    assert!(hello.windows(6).any(|part| part == [0, 43, 0, 2, 3, 4]));
    assert_eq!(hello[11..43], [3; 32]);
}

#[test]
fn a_share_is_judged() {
    let refused = |group: Group, share: fn(&mut Vec<u8>)| {
        let groups = [group, Group::P256].map(|group| group.code().to_be_bytes());
        let hello = hello().with(GROUPS, run(2, &groups.concat()));
        Script {
            group,
            share,
            ..Script::of(hello)
        }
        .error()
    };
    let illegal = Some(Error::Illegal);
    assert_eq!(refused(Group::X25519, |s| s[1..].fill(0)), illegal);
    assert_eq!(refused(Group::P256, |s| s[1] = 2), illegal);
    assert_eq!(refused(Group::P256, |s| s[9] ^= 1), illegal);
    assert_eq!(refused(Group::X25519, |s| *s = run(1, &[9; 31])), illegal);
    let decode = Some(Error::Decode);
    assert_eq!(refused(Group::X25519, |s| *s = vec![0]), decode);
    assert_eq!(refused(Group::X25519, |s| s.push(0)), decode);
    assert_eq!(refused(Group::X25519, |s| s.clear()), decode);
    // Another's: the keys differ, so the Finished does not open.
    let other = refused(Group::X25519, |s| s[1..].fill(9));
    assert_eq!(other, Some(Error::Record));
}

type Last = fn(&mut Sealer, Records) -> Records;

#[test]
fn a_clients_records_in_their_order() {
    let unexpected = Some(Error::Unexpected);
    let cases: &[(Last, Option<Error>)] = &[
        // Something left out, said twice, or before its time.
        (|_, r| r[1..].to_vec(), unexpected),
        (|_, r| vec![r[0].clone(), r[2].clone()], unexpected),
        (|_, r| vec![r[0].clone(), r[0].clone()], unexpected),
        (
            |_, r| vec![r[0].clone(), r[1].clone(), r[1].clone()],
            unexpected,
        ),
        (|_, r| r[..2].to_vec(), None),
        // A Finished in the clear, behind its keys or beside the exchange.
        (
            |_, r| vec![r[0].clone(), plain(Kind::Handshake, &message(20, &[0; 12]))],
            unexpected,
        ),
        (
            |_, r| {
                let both = [&r[0][5..], &message(20, &[0; 12])].concat();
                vec![plain(Kind::Handshake, &both)]
            },
            unexpected,
        ),
        // A certificate nobody asked for, a hello, data.
        (
            |_, _| vec![plain(Kind::Handshake, &message(11, &[0; 3]))],
            unexpected,
        ),
        (
            |_, _| vec![plain(Kind::Handshake, &message(1, &hello().body()))],
            unexpected,
        ),
        (|_, _| vec![plain(Kind::Application, b"data")], unexpected),
        (
            |s, r| {
                vec![
                    r[0].clone(),
                    r[1].clone(),
                    seal(s, Kind::Application, b"data"),
                ]
            },
            unexpected,
        ),
        (
            |s, r| {
                let hello = message(1, &hello().body());
                vec![r[0].clone(), r[1].clone(), seal(s, Kind::Handshake, &hello)]
            },
            unexpected,
        ),
        // Leaves, before its keys and under them; a warning says nothing.
        (
            |_, _| vec![plain(Kind::Alert, &[1, 0])],
            Some(Error::Closed),
        ),
        (
            |_, _| vec![plain(Kind::Alert, &[2, 48])],
            Some(Error::Alert(48)),
        ),
        (
            |s, r| vec![r[0].clone(), r[1].clone(), seal(s, Kind::Alert, &[2, 48])],
            Some(Error::Alert(48)),
        ),
        (
            |_, r| [vec![plain(Kind::Alert, &[1, 41])], r].concat(),
            None,
        ),
        // Once it has a key, nothing comes without.
        (
            |_, r| vec![r[0].clone(), r[1].clone(), plain(Kind::Alert, &[1, 0])],
            Some(Error::Record),
        ),
    ];
    for (at, (last, error)) in cases.iter().enumerate() {
        let script = Script {
            last: *last,
            ..Script::new()
        };
        assert_eq!(script.error(), *error, "{at}");
    }
}

#[test]
fn a_clients_alerts() {
    for (content, expected) in super::alerts() {
        let met = |script: Script| script.error().map_or(Ok(()), Err);
        let early = Script {
            early: Some(content.clone()),
            ..Script::new()
        };
        assert_eq!(met(early), expected.before_tls12, "{content:?} before");
        let late = Script {
            late: Some(content.clone()),
            ..Script::new()
        };
        assert_eq!(met(late), expected.tls12, "{content:?} in the handshake");
        let mut played = Script::new().done();
        let record = seal(&mut played.sealer, Kind::Alert, &content);
        let met = deliver(&mut played.connection, &record).map(|_| ());
        assert_eq!(met, expected.tls12, "{content:?} after it");
        let closed = expected.tls12 == Err(Error::Closed);
        assert_eq!(played.connection.is_peer_closed(), closed);
    }
}

#[test]
fn a_finished_is_exact() {
    let finished = |finished: fn(&mut Vec<u8>)| {
        Script {
            finished,
            ..Script::new()
        }
        .play()
        .err()
        .unwrap()
    };
    let (failure, told) = finished(|v| v[0] ^= 1);
    assert_eq!(failure.error, Error::Finished);
    // This side's key is not in use yet, as it has not said so.
    assert_eq!(told, [21, 3, 3, 0, 2, 2, 51]);
    assert_eq!(finished(|v| v[11] ^= 0x80).0.error, Error::Finished);
    assert_eq!(finished(|v| v.truncate(11)).0.error, Error::Decode);
    assert_eq!(finished(|v| v.push(0)).0.error, Error::Decode);
    assert_eq!(finished(|v| v.extend([0; 5])).0.error, Error::Decode);
}

#[test]
fn a_flight_that_fails_is_told_in_the_clear() {
    let play = |messages| {
        Script {
            messages,
            ..Script::new()
        }
        .play()
    };
    // The last is its Finished, lost with the ChangeCipherSpec before it.
    for messages in 0..5 {
        let (failure, told) = play(messages).err().unwrap();
        assert_eq!(failure.error, Error::Limit);
        assert_eq!(told, [21, 3, 3, 0, 2, 2, 80], "{messages}");
    }
    assert!(play(5).is_ok());
}

#[test]
fn after_the_handshake() {
    let refused = |kind: Kind, content: &[u8]| {
        let mut played = Script::new().done();
        let record = seal(&mut played.sealer, kind, content);
        deliver(&mut played.connection, &record).unwrap_err()
    };
    // A new handshake, which is a renegotiation.
    let again = message(1, &hello().body());
    assert_eq!(refused(Kind::Handshake, &again), Error::Unexpected);
    // A HelloRequest, which a client alone is asked, and may answer with no.
    assert_eq!(refused(Kind::Handshake, &[0; 4]), Error::Unexpected);
    assert_eq!(refused(Kind::Alert, &[1, 0]), Error::Closed);
    assert_eq!(refused(Kind::Alert, &[2, 40]), Error::Alert(40));
}

/// td's client and td's server, by the version each takes.
#[test]
fn td_speaks_to_itself() {
    let anchors = [Anchor::from_certificate(root()).unwrap()];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: NOW,
    };
    let name = ServerName::parse("host.example").unwrap();
    for (client, server) in [
        (Version::Tls12, Version::Tls12),
        (Version::Tls12, Version::Tls13),
        (Version::Tls13, Version::Tls12),
    ] {
        let mut out = vec![0; MAX_FLIGHT];
        let entropy = Entropy::fixed(8);
        let storage = vec![0; 1 << 16];
        let started = ClientHandshake::start(&name, client, Alpn::None, entropy, storage, &mut out);
        let (handshake, length) = started.unwrap();
        let hello = out[..length].to_vec();
        let answer = serve_from(server, fresh(), &hello, Alpn::None, false);
        let (_, flight) = answer.ok().unwrap();
        // Both have TLS 1.3, and it is what they take.
        let mut handshake = Some(handshake);
        for mut record in records(&flight) {
            let taken = handshake
                .take()
                .unwrap()
                .receive(&mut record, &trust, &mut out);
            match taken.ok().unwrap() {
                Progress::More(more, _) => handshake = Some(more),
                Progress::Done(established, _) => {
                    assert_eq!(established.connection.version(), Version::Tls13);
                }
            }
        }
        assert!(handshake.is_none());
    }
}

#[test]
fn damaged_clients_are_survived() {
    let mut served = 0;
    let total = rounds(4_000);
    for round in 0..total {
        let mut mutator = Mutator::new(round as u64);
        let mut greeting = message(1, &hello().body());
        let other = chain().concat();
        let first = round % 2 == 0;
        if first {
            mutator.damage(&mut greeting, &other);
        }
        let size = [1, 60, 1 << 14][round % 3];
        let mut handshake = Some(ServerHandshake::new(Entropy::fixed(3), vec![0; 1 << 14]));
        let mut exchange = message(16, &run(1, key(Group::X25519).public.as_bytes()));
        if !first {
            mutator.damage(&mut exchange, &other);
        }
        for part in greeting.chunks(size).chain(exchange.chunks(size)) {
            let Some(taken) = handshake.take() else {
                break;
            };
            let record = plain(Kind::Handshake, part);
            let lent = serve_from(Version::Tls12, taken, &record, Alpn::None, false);
            if let Ok((Progress::More(more, _), _)) = lent {
                handshake = Some(more);
            }
        }
        served += usize::from(handshake.is_some());
    }
    // One cut short is waited for, and some damage says nothing.
    assert!((1..total / 2).contains(&served), "{served}");
}
