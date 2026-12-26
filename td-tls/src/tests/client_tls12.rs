//! The client against a TLS 1.2 server that follows a script, right or wrong.
#![allow(clippy::panic)]
use super::super::client::{room_to_read, ClientHandshake, MAX_FLIGHT};
use super::super::codec::Writer;
use super::super::connection::{Connection, Received};
use super::super::entropy::Entropy;
use super::super::exchange::{Group, KeyShare};
use super::super::message::{self as said, Alpn, Protocol, MAX_MESSAGE, MAX_REQUEST};
use super::super::peer::Progress;
use super::super::prf::MasterSecret;
use super::super::proof::Trust;
use super::super::record::{Kind, Opener, Sealer};
use super::super::schedule::Transcript;
use super::super::signature::Side;
use super::super::suite::{Suite, Version};
use super::super::Error;
use super::mutate::Mutator;
use super::server::longest;
use super::sign::{Hash, How, Key};
use super::{chain, chain_of, deliver, extension, message, open, records, root, rounds, run, seal};
use super::{NOW, SESSION, SIGNATURES};
use td_x509::{Anchor, Anchors, ServerName};

const ECDSA_CHACHA: u16 = 0xcca9;
const RSA_CHACHA: u16 = 0xcca8;

/// What makes a TLS 1.2 handshake sound, as every script but one that leaves it
/// out has it: extended_master_secret and renegotiation_info.
fn sound() -> Vec<Vec<u8>> {
    vec![extension(23, &[]), extension(0xff01, &[0])]
}

type Messages = Vec<Vec<u8>>;
type Records = Vec<Vec<u8>>;
type Last = fn(&mut Sealer, Records) -> Records;

/// All a server says and how, each part free to be wrong.
struct Script {
    host: &'static str,
    alpn: Alpn,
    legacy: [u8; 2],
    random: [u8; 32],
    session: fn(&[u8]) -> Vec<u8>,
    suite: u16,
    compression: u8,
    extensions: Vec<Vec<u8>>,
    chain: Vec<Vec<u8>>,
    key: Key,
    how: How,
    scheme: u16,
    group: Group,
    /// Its curve, share and all, before it is signed; and what is signed.
    params: fn(&mut Vec<u8>),
    signed: fn(&mut Vec<u8>),
    /// The messages before the client's turn.
    flight: fn(&mut Messages),
    damage: Option<(usize, Mutator)>,
    /// The records those go in.
    packed: fn(Records) -> Records,
    finished: fn(&mut Vec<u8>),
    /// What its record has behind that.
    behind: Vec<u8>,
    /// The records after the client's turn: ChangeCipherSpec and Finished.
    last: Last,
    /// How many messages the client can make in its turn.
    turn: usize,
}

impl Script {
    fn new() -> Self {
        Self {
            host: "host.example",
            alpn: Alpn::None,
            legacy: [3, 3],
            random: [7; 32],
            session: |_| vec![],
            suite: ECDSA_CHACHA,
            compression: 0,
            extensions: sound(),
            chain: chain(),
            key: Key::Mint(1),
            how: How::Ecdsa(Hash::Sha256),
            scheme: 0x0403,
            group: Group::X25519,
            params: |_| {},
            signed: |_| {},
            flight: |_| {},
            damage: None,
            packed: |records| records,
            finished: |_| {},
            behind: vec![],
            last: |_, records| records,
            turn: usize::MAX,
        }
    }

    fn signing(key: Key, how: How, scheme: u16) -> Self {
        Self {
            suite: match key {
                Key::Rsa => RSA_CHACHA,
                _ => ECDSA_CHACHA,
            },
            chain: chain_of(key),
            key,
            how,
            scheme,
            ..Self::new()
        }
    }

    fn hello(&self, session: &[u8]) -> Vec<u8> {
        let body = [
            &self.legacy[..],
            &self.random,
            &run(1, &(self.session)(session)),
            &self.suite.to_be_bytes(),
            &[self.compression],
            &run(2, &self.extensions.concat()),
        ]
        .concat();
        message(2, &body)
    }

    fn exchange(&self, client: &[u8]) -> Vec<u8> {
        let key = KeyShare::new(self.group, &[0x42; 48]).unwrap();
        let mut params = [
            &[3][..],
            &self.group.code().to_be_bytes(),
            &run(1, key.public.as_bytes()),
        ]
        .concat();
        (self.params)(&mut params);
        let mut signed = [client, &self.random, &params].concat();
        (self.signed)(&mut signed);
        let signature = self.key.sign(self.how, &signed);
        let body = [&params, &self.scheme.to_be_bytes()[..], &run(2, &signature)].concat();
        message(12, &body)
    }

    /// The first flight's messages.
    fn messages(&mut self, hello: &[u8]) -> Messages {
        let list: Vec<u8> = self.chain.iter().flat_map(|der| run(3, der)).collect();
        let mut messages = vec![
            self.hello(&hello[SESSION..SESSION + 32]),
            message(11, &run(3, &list)),
            self.exchange(&hello[11..43]),
            message(14, &[]),
        ];
        (self.flight)(&mut messages);
        for message in &mut messages {
            super::damage(&mut self.damage, message);
        }
        messages
    }

    fn play(self) -> Result<Played, (Error, Vec<u8>)> {
        let (mut handshake, hello) = start(self.host, Version::Tls12, self.alpn);
        handshake.fail_after(self.turn);
        self.play_from(handshake, &hello)
    }

    /// The whole handshake, or the error that ends it and what is told of it.
    fn play_from(mut self, handshake: Handshake, hello: &[u8]) -> Result<Played, (Error, Vec<u8>)> {
        let messages = self.messages(hello);
        let records = messages.iter().map(|m| plain(Kind::Handshake, m));
        let first = (self.packed)(records.collect());
        let (handshake, answer) = feed(handshake, &first)?;
        // The server has said all it will.
        let handshake = handshake.map_err(|_| (Error::Closed, vec![]))?;
        let Some(answer) = answer else {
            return Err((Error::Closed, vec![]));
        };

        // What the client answers, read as a server would.
        let (suite, _) = Suite::from_tls12(self.suite).unwrap();
        let mut transcript = Transcript::new().choose(suite.hash()).unwrap();
        transcript.update(&hello[5..]);
        messages
            .iter()
            .for_each(|message| transcript.update(message));
        let mut answer = records_of(&answer);
        let finished = answer.pop().unwrap();
        assert_eq!(answer.pop().unwrap(), [20, 3, 3, 0, 1, 1]);
        answer.iter().for_each(|record| {
            assert_eq!(record[..3], [22, 3, 3]);
            transcript.update(&record[5..]);
        });
        let exchange = answer.pop().unwrap();
        assert_eq!(exchange[5], 16);
        assert_eq!(usize::from(exchange[9]), exchange.len() - 10);
        // Never the share the hello showed.
        let own = KeyShare::new(self.group, &[5; 48]).unwrap();
        assert_eq!(&exchange[10..], own.public.as_bytes());
        let key = KeyShare::new(self.group, &[0x42; 48]).unwrap();
        let shared = key.agree(&exchange[10..]).unwrap();
        let digest = transcript.digest().unwrap();
        let master = MasterSecret::new(suite, shared.as_bytes(), &digest);
        let random = hello[11..43].try_into().unwrap();
        let [client, server] = master.traffic(random, &self.random).unwrap();
        let mut opener = Opener::tls12(suite, &client).unwrap();
        let mut sealer = Sealer::tls12(suite, &server).unwrap();
        let verify = master.finished(Side::Client, &transcript.digest().unwrap());
        let finished = open(&mut opener, &finished);
        assert_eq!(finished, (Kind::Handshake, message(20, &verify)));
        transcript.update(&finished.1);

        let verify = master.finished(Side::Server, &transcript.digest().unwrap());
        let mut verify = verify.to_vec();
        (self.finished)(&mut verify);
        let mut spare = Sealer::tls12(suite, &server).unwrap();
        let finished = [message(20, &verify), self.behind].concat();
        let last = vec![
            vec![20, 3, 3, 0, 1, 1],
            seal(&mut sealer, Kind::Handshake, &finished),
        ];
        let last = (self.last)(&mut spare, last);
        match feed(handshake, &last)? {
            (Err(established), None) => Ok(Played {
                protocol: established.protocol,
                suite: established.suite,
                certificates: {
                    let certificates = established.peer.certificates().unwrap().unwrap();
                    certificates.map(<[u8]>::to_vec).collect()
                },
                connection: established.connection,
                sealer,
                opener,
                between: answer,
            }),
            (Ok(_), None) => Err((Error::Closed, vec![])),
            _ => panic!("it said more after its Finished"),
        }
    }

    fn error(self) -> Error {
        match self.play() {
            Ok(_) => panic!("the handshake was completed"),
            Err((error, _)) => error,
        }
    }
}

struct Played {
    connection: Connection,
    protocol: Option<Protocol>,
    suite: Suite,
    certificates: Vec<Vec<u8>>,
    sealer: Sealer,
    opener: Opener,
    /// What the client said before its ClientKeyExchange.
    between: Records,
}

type Handshake = ClientHandshake<Vec<u8>>;
type Established = super::super::peer::Established<Vec<u8>>;

fn records_of(bytes: &[u8]) -> Records {
    records(bytes)
}

fn plain(kind: Kind, content: &[u8]) -> Vec<u8> {
    [&[kind.code(), 3, 3], &run(2, content)[..]].concat()
}

fn start(host: &str, oldest: Version, alpn: Alpn) -> (Handshake, Vec<u8>) {
    let mut out = vec![0; MAX_FLIGHT];
    let name = ServerName::parse(host).unwrap();
    let storage = vec![0; 1 << 16];
    let (handshake, length) =
        ClientHandshake::start(&name, oldest, alpn, Entropy::fixed(3), storage, &mut out).unwrap();
    out.truncate(length);
    (handshake, out)
}

type Fed = (Result<Handshake, Established>, Option<Vec<u8>>);

/// Lend it these records: where that leaves it and what it says, which it may
/// only after the last of them.
fn feed(handshake: Handshake, records: &[Vec<u8>]) -> Result<Fed, (Error, Vec<u8>)> {
    let anchors = [Anchor::from_certificate(root()).unwrap()];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: NOW,
    };
    let mut handshake = handshake;
    for (at, record) in records.iter().enumerate() {
        let mut out = vec![0; MAX_FLIGHT];
        let last = at + 1 == records.len();
        match handshake.receive(&mut record.clone(), &trust, &mut out) {
            Err(failure) => {
                out.truncate(failure.written);
                return Err((failure.error, out));
            }
            Ok(Progress::Done(established, written)) => {
                assert!(last && written == 0);
                return Ok((Err(established), None));
            }
            Ok(Progress::More(more, 0)) => handshake = more,
            Ok(Progress::More(more, written)) => {
                assert!(last, "it spoke early");
                out.truncate(written);
                return Ok((Ok(more), Some(out)));
            }
        }
    }
    Ok((Ok(handshake), None))
}

/// The longest chain and behind it the longest CertificateRequest, in the least
/// storage a caller is told to lend.
#[test]
fn the_longest_chain_and_request_are_taken() {
    let long = longest();
    let room = room_to_read(long.concat().len(), Version::Tls12);
    let judge = |room| {
        let mut out = vec![0; MAX_FLIGHT];
        let name = ServerName::parse("host.example").unwrap();
        let (entropy, storage) = (Entropy::fixed(3), vec![0; room]);
        let started = ClientHandshake::start(
            &name,
            Version::Tls12,
            Alpn::None,
            entropy,
            storage,
            &mut out,
        );
        let (handshake, length) = started.unwrap();
        let script = Script {
            chain: longest(),
            flight: |m| {
                m.insert(3, message(13, &long_request(MAX_MESSAGE)));
            },
            packed: |records| {
                let messages: Vec<u8> = records.iter().flat_map(|r| r[5..].to_vec()).collect();
                let parts = messages.chunks(1 << 14);
                parts.map(|part| plain(Kind::Handshake, part)).collect()
            },
            ..Script::new()
        };
        let played = script.play_from(handshake, &out[..length]);
        played.map(|played| played.certificates)
    };
    assert_eq!(judge(room), Ok(long));
    let short = room - 2048;
    assert!(matches!(judge(short), Err((Error::Limit, _))));
}

/// Behind a short chain the same storage holds a request of 64 KiB.
#[test]
fn a_long_request_is_taken_behind_a_short_chain() {
    let ask = |length: usize| {
        let (handshake, hello) = roomy();
        let script = Script {
            flight: if length == MAX_REQUEST {
                |m| m.insert(3, message(13, &long_request(MAX_REQUEST)))
            } else {
                |m| m.insert(3, message(13, &long_request(MAX_REQUEST + 1)))
            },
            packed: |records| {
                let messages: Vec<u8> = records.iter().flat_map(|r| r[5..].to_vec()).collect();
                let parts = messages.chunks(1 << 14);
                parts.map(|part| plain(Kind::Handshake, part)).collect()
            },
            ..Script::new()
        };
        let played = script.play_from(handshake, &hello);
        played.map(|_| ()).map_err(|(error, _)| error)
    };
    assert_eq!(ask(MAX_REQUEST), Ok(()));
    assert_eq!(ask(MAX_REQUEST + 1), Err(Error::Limit));
}

fn roomy() -> (Handshake, Vec<u8>) {
    let mut out = vec![0; MAX_FLIGHT];
    let name = ServerName::parse("host.example").unwrap();
    let storage = vec![0; room_to_read(1 << 16, Version::Tls12)];
    let (entropy, oldest) = (Entropy::fixed(3), Version::Tls12);
    let started = ClientHandshake::start(&name, oldest, Alpn::None, entropy, storage, &mut out);
    let (handshake, length) = started.unwrap();
    out.truncate(length);
    (handshake, out)
}

/// A CertificateRequest's body of this length.
fn long_request(length: usize) -> Vec<u8> {
    let name = run(2, &vec![0x30; length - 10]);
    let body = [run(1, &[64]), run(2, &[4, 3]), run(2, &name)].concat();
    assert_eq!(body.len(), length);
    body
}

/// Data one way and the other.
fn talk(played: &mut Played) {
    for data in [&b"one"[..], b"another"] {
        let record = seal(&mut played.sealer, Kind::Application, data);
        assert_eq!(
            deliver(&mut played.connection, &record),
            Ok(Some(data.to_vec()))
        );
        let mut out = vec![0; data.len() + Connection::ROOM];
        let length = played.connection.send(data, &mut out).unwrap();
        let heard = open(&mut played.opener, &out[..length]);
        assert_eq!(heard, (Kind::Application, data.to_vec()));
    }
}

#[test]
fn every_suite_group_and_length_of_record() {
    for (code, suite, _) in Suite::TLS12 {
        for group in [Group::X25519, Group::P256, Group::P384] {
            let sign = match code {
                0xc02c | 0xc02b | 0xcca9 => SIGNATURES[0],
                _ => SIGNATURES[4],
            };
            let mut script = Script::signing(sign.0, sign.1, sign.2);
            (script.suite, script.group) = (*code, group);
            let mut played = script.play().map_err(|(error, _)| error).unwrap();
            assert_eq!(played.suite, *suite);
            assert_eq!(played.connection.version(), Version::Tls12);
            assert_eq!(played.protocol, None);
            assert!(played.between.is_empty());
            talk(&mut played);
        }
    }
    let played = Script::new().play().map_err(|(error, _)| error).unwrap();
    assert_eq!(played.certificates, chain());
}

#[test]
pub(super) fn every_kind_of_signature() {
    let hashes = [(Hash::Sha256, 4), (Hash::Sha384, 5), (Hash::Sha512, 6)];
    let mut signatures = SIGNATURES.to_vec();
    for (hash, code) in hashes {
        // Any curve with any hash, and the older padding.
        for key in [Key::P256, Key::P384, Key::P521] {
            signatures.push((key, How::Ecdsa(hash), code << 8 | 3));
        }
        signatures.push((Key::Rsa, How::Pkcs1(hash), code << 8 | 1));
    }
    for (key, how, scheme) in signatures {
        let played = Script::signing(key, how, scheme).play();
        assert!(played.is_ok(), "{key:?} {how:?} {scheme:x}");
        // Of the other kind of suite.
        let script = Script::signing(key, how, scheme);
        let suite = ECDSA_CHACHA ^ RSA_CHACHA ^ script.suite;
        let error = Script { suite, ..script }.error();
        assert_eq!(error, Error::Illegal, "{key:?} {how:?} {scheme:x}");
        // Over another handshake's randoms, shares or nothing.
        for signed in [
            |signed: &mut Vec<u8>| signed[0] ^= 1,
            |signed: &mut Vec<u8>| signed[32] ^= 1,
            |signed: &mut Vec<u8>| signed.rotate_left(32),
            |signed: &mut Vec<u8>| *signed.last_mut().unwrap() ^= 1,
            |signed: &mut Vec<u8>| drop(signed.drain(..64)),
        ] {
            let script = Script::signing(key, how, scheme);
            let error = Script { signed, ..script }.error();
            assert_eq!(error, Error::Signature, "{key:?} {how:?} {scheme:x}");
        }
    }
}

#[test]
fn a_signature_is_what_it_is_called() {
    let pss = How::Pss(Hash::Sha256, 32);
    let ecdsa = How::Ecdsa(Hash::Sha256);
    for (key, how, scheme, error) in [
        (Key::Rsa, How::Pkcs1(Hash::Sha256), 0x0804, Error::Signature),
        (Key::Rsa, pss, 0x0401, Error::Signature),
        (
            Key::Rsa,
            How::Pss(Hash::Sha256, 20),
            0x0804,
            Error::Signature,
        ),
        (Key::Rsa, pss, 0x0403, Error::Illegal),
        (Key::P256, ecdsa, 0x0503, Error::Signature),
        (Key::P256, ecdsa, 0x0807, Error::Illegal),
        (Key::P256, ecdsa, 0x0401, Error::Illegal),
        (Key::Ed25519, How::Ed25519, 0x0403, Error::Illegal),
        // SHA-1's, SHA-224's and none at all.
        (Key::P256, ecdsa, 0x0203, Error::Illegal),
        (Key::Rsa, How::Pkcs1(Hash::Sha256), 0x0201, Error::Illegal),
        (Key::P256, ecdsa, 0x0303, Error::Illegal),
        (Key::P256, ecdsa, 0, Error::Illegal),
    ] {
        let refused = Script::signing(key, how, scheme).error();
        assert_eq!(refused, error, "{key:?} {how:?} {scheme:x}");
    }
    // By another key than the certificate's.
    let script = Script {
        key: Key::Mint(2),
        ..Script::new()
    };
    assert_eq!(script.error(), Error::Signature);
}

fn hello(change: impl Fn(&mut Script)) -> Result<Option<Protocol>, Error> {
    let mut script = Script::new();
    change(&mut script);
    script
        .play()
        .map(|played| played.protocol)
        .map_err(|(error, _)| error)
}

fn adding(kind: u16, value: &[u8]) -> Result<Option<Protocol>, Error> {
    hello(|script| script.extensions.push(extension(kind, value)))
}

#[test]
fn a_hello_is_judged_whole() {
    assert_eq!(hello(|s| s.legacy = [3, 2]), Err(Error::Version));
    assert_eq!(hello(|s| s.legacy = [3, 1]), Err(Error::Version));
    assert_eq!(hello(|s| s.legacy = [3, 4]), Err(Error::Version));
    assert_eq!(hello(|s| s.compression = 1), Err(Error::Illegal));
    // A session of the server's own, and one taken up again.
    assert_eq!(hello(|s| s.session = |_| vec![1; 32]), Ok(None));
    assert_eq!(hello(|s| s.session = |_| vec![1; 5]), Ok(None));
    assert_eq!(hello(|s| s.session = |_| vec![1; 33]), Err(Error::Decode));
    let again = hello(|s| s.session = <[u8]>::to_vec);
    assert_eq!(again, Err(Error::Illegal));
    // CBC, no forward secrecy, finite-field, TLS 1.3's, the SCSV.
    for suite in [
        0xc009, 0xc013, 0xc023, 0x009c, 0x002f, 0x009e, 0x1301, 0x1303, 0xff, 0,
    ] {
        assert_eq!(hello(|s| s.suite = suite), Err(Error::Illegal), "{suite:x}");
    }
}

#[test]
fn a_server_that_was_made_to_settle_is_refused() {
    let marked = |mark: &'static [u8; 8]| hello(move |s| s.random[24..].copy_from_slice(mark));
    assert_eq!(marked(b"DOWNGRD\x01"), Err(Error::Illegal));
    assert_eq!(marked(b"DOWNGRD\x00"), Err(Error::Illegal));
    // Chance.
    assert_eq!(marked(b"DOWNGRD\x02"), Ok(None));
    assert_eq!(marked(b"DOWNGRE\x01"), Ok(None));
    // Elsewhere it says nothing.
    assert_eq!(
        hello(|s| s.random[..8].copy_from_slice(b"DOWNGRD\x01")),
        Ok(None)
    );
}

#[test]
fn the_extensions_a_server_must_and_may_send() {
    let [bound, fresh] = sound().try_into().unwrap();
    let only = |list: &[&Vec<u8>]| {
        let list: Vec<_> = list.iter().map(|one| one.to_vec()).collect();
        hello(|s| s.extensions = list.clone())
    };
    assert_eq!(only(&[&fresh, &bound]), Ok(None));
    assert_eq!(only(&[&fresh]), Err(Error::Unbound));
    assert_eq!(only(&[&bound]), Err(Error::Renegotiation));
    assert_eq!(only(&[]), Err(Error::Unbound));
    assert_eq!(only(&[&bound, &fresh, &fresh]), Err(Error::Illegal));
    let wrong = extension(23, &[0]);
    assert_eq!(only(&[&wrong, &fresh]), Err(Error::Decode));
    // An earlier handshake's Finished, where there was none.
    let wrong = extension(0xff01, &[1, 7]);
    assert_eq!(only(&[&bound, &wrong]), Err(Error::Renegotiation));

    assert_eq!(adding(0, &[]), Ok(None));
    assert_eq!(adding(0, &[0]), Err(Error::Decode));
    assert_eq!(adding(11, &[1, 0]), Ok(None));
    assert_eq!(adding(11, &[3, 1, 0, 2]), Ok(None));
    assert_eq!(adding(11, &[1, 1]), Err(Error::Illegal));
    assert_eq!(adding(11, &[0]), Err(Error::Decode));
    assert_eq!(adding(11, &[2, 0]), Err(Error::Decode));
    assert_eq!(adding(10, &[0, 2, 0, 29]), Ok(None));
    assert_eq!(adding(10, &[0, 1, 0]), Err(Error::Decode));
    // Not offered: a status, a protocol, tickets, encrypt-then-MAC; and what
    // is only of TLS 1.3.
    for kind in [5, 16, 18, 22, 35, 13, 44, 45, 51, 0x3374] {
        assert_eq!(adding(kind, &[]), Err(Error::Extension), "{kind}");
    }

    let h2 = extension(16, &run(2, &run(1, b"h2")));
    let http1 = extension(16, &run(2, &run(1, b"http/1.1")));
    let protocol = |alpn: Alpn, list: &Vec<u8>| {
        hello(|s| {
            s.alpn = alpn;
            s.extensions.push(list.clone());
        })
    };
    assert_eq!(protocol(Alpn::Http2OrHttp1, &h2), Ok(Some(Protocol::Http2)));
    assert_eq!(protocol(Alpn::Http1, &http1), Ok(Some(Protocol::Http1)));
    assert_eq!(protocol(Alpn::Http1, &h2), Err(Error::Illegal));
}

#[test]
fn an_address_is_not_named() {
    let answered = hello(|s| {
        s.host = "192.0.2.7";
        s.extensions.push(extension(0, &[]));
    });
    assert_eq!(answered, Err(Error::Extension));
}

#[test]
fn a_client_of_tls_13_alone_takes_nothing_older() {
    let (handshake, hello) = start("host.example", Version::Tls13, Alpn::None);
    let refused = Script::new().play_from(handshake, &hello).map(|_| ());
    let (error, told) = refused.unwrap_err();
    assert_eq!((error, told), (Error::Version, vec![21, 3, 3, 0, 2, 2, 70]));
}

/// It has asked for a TLS 1.3 hello, and the client has sent one.
#[test]
fn a_retry_settles_the_version() {
    let (handshake, hello) = start("host.example", Version::Tls12, Alpn::None);
    let mut retry = [0; 128];
    let mut w = Writer::new(&mut retry);
    said::retry(
        &mut w,
        &hello[SESSION..SESSION + 32],
        Suite::ALL[0],
        Group::P256,
    )
    .unwrap();
    let length = w.len();
    let retry = &retry[..length];
    let retry = plain(Kind::Handshake, retry);
    let (warned, _) = feed(handshake, std::slice::from_ref(&retry)).unwrap();
    let warned = feed(warned.ok().unwrap(), &[plain(Kind::Alert, &[1, 112])]);
    assert_eq!(warned.map(|_| ()).unwrap_err().0, Error::Alert(112));
    let (handshake, _) = start("host.example", Version::Tls12, Alpn::None);
    let (handshake, second) = feed(handshake, &[retry]).unwrap();
    let second = records(&second.unwrap()).remove(1);
    let refused = Script::new().play_from(handshake.ok().unwrap(), &second);
    assert_eq!(refused.map(|_| ()).unwrap_err().0, Error::Illegal);
}

#[test]
fn the_longest_hello_fits() {
    let label = "a".repeat(63);
    let host = [&label[..], &label, &label, &label[..61]].join(".");
    let (handshake, hello) = start(&host, Version::Tls12, Alpn::Http2OrHttp1);
    let mut retry = vec![0; 2048];
    let mut w = Writer::new(&mut retry);
    said::retry(
        &mut w,
        &hello[SESSION..SESSION + 32],
        Suite::ALL[0],
        Group::P384,
    )
    .unwrap();
    let length = w.len();
    retry.truncate(length);
    // The longest cookie there may be, as one more extension.
    let cookie = extension(44, &run(2, &[9; 1024]));
    let list = 4 + 2 + 32 + 33 + 2 + 1;
    let extensions = [&retry[list + 2..], &cookie].concat();
    let body = [&retry[4..list], &run(2, &extensions)].concat();
    let record = plain(Kind::Handshake, &message(2, &body));
    let (_, said) = feed(handshake, &[record])
        .map_err(|(error, _)| error)
        .ok()
        .unwrap();
    assert!(said.unwrap().len() > 1024 + 253 + 97);
}

/// What the client offers, and that the rest of the hello is as it was.
#[test]
fn the_hello_offers_both() {
    let (_, older) = start("host.example", Version::Tls12, Alpn::None);
    let (_, newer) = start("host.example", Version::Tls13, Alpn::None);
    let at = SESSION + 32;
    let suites = [
        0x1303, 0x1302, 0x1301, 0xc02c, 0xc030, 0xc02b, 0xc02f, 0xcca9, 0xcca8,
    ];
    let count = usize::from(older[at + 1]) / 2;
    let mut offered: Vec<_> = older[at + 2..][..2 * count]
        .chunks(2)
        .map(|code| u16::from_be_bytes([code[0], code[1]]))
        .collect();
    let ours: Vec<_> = Suite::ALL.iter().map(|suite| suite.code()).collect();
    assert_eq!(offered[..3], ours);
    offered.sort_unstable();
    let mut sorted = suites.to_vec();
    sorted.sort_unstable();
    assert_eq!(offered, sorted);
    let has = |hello: &[u8], part: &[u8]| hello.windows(part.len()).any(|at| at == part);
    for part in [
        &[0, 43, 0, 5, 4, 3, 4, 3, 3][..],
        &extension(23, &[]),
        &extension(0xff01, &[0]),
        &extension(11, &[1, 0]),
    ] {
        assert!(has(&older, part));
        assert!(!has(&newer, part));
    }
    assert!(has(&newer, &[0, 43, 0, 3, 2, 3, 4]));
}

#[test]
fn an_exchange_is_judged_whole() {
    let exchange = |params: fn(&mut Vec<u8>)| {
        Script {
            params,
            ..Script::new()
        }
        .error()
    };
    // Explicit curves; one not offered; X25519's with P-256's share.
    assert_eq!(exchange(|p| p[0] = 1), Error::Illegal);
    assert_eq!(exchange(|p| p[0] = 2), Error::Illegal);
    assert_eq!(exchange(|p| p[2] = 30), Error::Illegal);
    assert_eq!(exchange(|p| p[2] = 23), Error::Illegal);
    // A share that is short, long, of low order.
    assert_eq!(exchange(|p| drop(p.splice(3.., [31; 32]))), Error::Illegal);
    assert_eq!(exchange(|p| drop(p.splice(3.., [33; 34]))), Error::Illegal);
    assert_eq!(exchange(|p| drop(p.splice(3.., [0]))), Error::Decode);
    // Longer than any group's.
    assert_eq!(exchange(|p| drop(p.splice(3.., [98; 99]))), Error::Illegal);
    assert_eq!(exchange(|p| p[4..].fill(0)), Error::Illegal);
    let compressed = Script {
        group: Group::P256,
        params: |p| p[4] = 2,
        ..Script::new()
    };
    assert_eq!(compressed.error(), Error::Illegal);

    let flight = |flight: fn(&mut Messages)| {
        Script {
            flight,
            ..Script::new()
        }
        .error()
    };
    let longer = flight(|m| {
        m[2].push(0);
        m[2][3] += 1;
    });
    assert_eq!(longer, Error::Decode);
}

#[test]
fn every_message_in_its_order() {
    let flight = |flight: fn(&mut Messages)| {
        Script {
            flight,
            ..Script::new()
        }
        .error()
    };
    let unexpected: &[fn(&mut Messages)] = &[
        // One left out, said twice, or before its time.
        |m| drop(m.remove(0)),
        |m| drop(m.remove(1)),
        |m| drop(m.remove(2)),
        |m| m.insert(1, m[0].clone()),
        |m| m.insert(2, m[1].clone()),
        |m| m.insert(3, m[2].clone()),
        |m| m.swap(1, 2),
        |m| m.swap(2, 3),
        // HelloRequest, NewSessionTicket, EncryptedExtensions,
        // CertificateStatus, a Finished in the clear, TLS 1.3's KeyUpdate.
        |m| m.insert(1, message(0, &[])),
        |m| m.insert(3, message(0, &[])),
        |m| m.insert(3, message(4, &[0; 6])),
        |m| m.insert(1, message(8, &[0; 2])),
        |m| m.insert(2, message(22, &[1, 0, 0, 0])),
        |m| m.insert(3, message(20, &[0; 12])),
        |m| m.insert(3, message(24, &[0])),
        // Asked for a certificate twice, or before the exchange.
        |m| drop(m.splice(3..3, [request(), request()])),
        |m| m.insert(2, request()),
    ];
    for (at, change) in unexpected.iter().enumerate() {
        assert_eq!(flight(*change), Error::Unexpected, "{at}");
    }
    assert_eq!(flight(|m| drop(m.pop())), Error::Closed);
    assert_eq!(flight(|m| m[3] = message(14, &[0])), Error::Decode);
    assert_eq!(flight(|m| m[1] = message(11, &run(3, &[]))), Error::Decode);
    // TLS 1.3's form of the same list.
    let newer = |m: &mut Messages| m[1] = message(11, &[&[0], &m[1][4..]].concat());
    assert_eq!(flight(newer), Error::Decode);
}

/// A CertificateRequest for an ECDSA certificate of a named authority.
fn request() -> Vec<u8> {
    let names = run(2, &[0x30, 0]);
    let body = [run(1, &[64]), run(2, &[4, 3, 8, 4]), run(2, &names)].concat();
    message(13, &body)
}

#[test]
fn a_certificate_asked_for_is_refused_politely() {
    let script = Script {
        flight: |m| m.insert(3, request()),
        ..Script::new()
    };
    let mut played = script.play().map_err(|(error, _)| error).unwrap();
    // A Certificate with none.
    assert_eq!(
        played.between,
        [plain(Kind::Handshake, &[11, 0, 0, 3, 0, 0, 0])]
    );
    talk(&mut played);

    let malformed: &[fn(&mut Messages)] = &[
        |m| m.insert(3, message(13, &[])),
        |m| m.insert(3, message(13, &[0, 0, 2, 4, 3, 0, 0])),
        |m| m.insert(3, message(13, &[1, 64, 0, 1, 4, 0, 0])),
        |m| m.insert(3, message(13, &[1, 64, 0, 2, 4, 3, 0, 1, 0])),
        |m| m.insert(3, message(13, &[1, 64, 0, 2, 4, 3, 0, 0, 0])),
        // An authority of no name.
        |m| m.insert(3, message(13, &[1, 64, 0, 2, 4, 3, 0, 2, 0, 0])),
    ];
    for (at, flight) in malformed.iter().enumerate() {
        let script = Script {
            flight: *flight,
            ..Script::new()
        };
        assert_eq!(script.error(), Error::Decode, "{at}");
    }
}

#[test]
fn a_servers_alerts() {
    for (content, expected) in super::alerts() {
        let alert = plain(Kind::Alert, &content);
        for (at, expected) in [(0, expected.before_tls12), (1, expected.tls12)] {
            let (handshake, hello) = start("host.example", Version::Tls12, Alpn::None);
            let messages = Script::new().messages(&hello);
            let mut records: Vec<_> = messages
                .iter()
                .map(|message| plain(Kind::Handshake, message))
                .collect();
            records.insert(at, alert.clone());
            let met = feed(handshake, &records).map(|_| ());
            let met = met.map_err(|(error, _)| error);
            assert_eq!(met, expected, "{content:?} at {at}");
        }
        let mut played = connected();
        let record = seal(&mut played.sealer, Kind::Alert, &content);
        let met = deliver(&mut played.connection, &record).map(|_| ());
        assert_eq!(met, expected.tls12, "{content:?} after it");
        let closed = expected.tls12 == Err(Error::Closed);
        assert_eq!(played.connection.is_peer_closed(), closed);
    }
}

/// Servers without a name for the client's say so with a warning, some before
/// their hello (RFC 6066 3).
#[test]
fn a_warning_before_the_hello_is_let_by() {
    let warned = |oldest, content: &[u8], count| {
        let (handshake, hello) = start("host.example", oldest, Alpn::None);
        let mut script = Script::new();
        let mut records = vec![plain(Kind::Alert, content); count];
        let flight = script.messages(&hello).concat();
        records.push(plain(Kind::Handshake, &flight));
        feed(handshake, &records)
            .map(|_| ())
            .map_err(|(error, _)| error)
    };
    let unnamed = [1, 112];
    assert_eq!(warned(Version::Tls12, &unnamed, 1), Ok(()));
    assert_eq!(warned(Version::Tls12, &unnamed, 32), Ok(()));
    assert_eq!(warned(Version::Tls12, &unnamed, 33), Err(Error::Limit));
}

#[test]
fn messages_come_in_any_records() {
    let packed = |packed: fn(Records) -> Records| {
        let script = Script {
            packed,
            ..Script::new()
        };
        script.play().map(|_| ()).map_err(|(error, _)| error)
    };
    fn joined(records: &Records) -> Vec<u8> {
        records.iter().flat_map(|r| r[5..].to_vec()).collect()
    }
    assert_eq!(
        packed(|r| vec![plain(Kind::Handshake, &joined(&r))]),
        Ok(())
    );
    let bytes = packed(|r| {
        let all = joined(&r);
        all.chunks(1).map(|b| plain(Kind::Handshake, b)).collect()
    });
    assert_eq!(bytes, Ok(()));
    // Nothing behind ServerHelloDone, whose answer it cannot know.
    let more = packed(|r| {
        let all = [joined(&r), message(0, &[])].concat();
        vec![plain(Kind::Handshake, &all)]
    });
    assert_eq!(more, Err(Error::Unexpected));
    let finished = packed(|r| {
        let all = [joined(&r), message(20, &[0; 12])].concat();
        vec![plain(Kind::Handshake, &all)]
    });
    assert_eq!(finished, Err(Error::Unexpected));
    let half = packed(|r| {
        let all = [joined(&r), vec![20]].concat();
        vec![plain(Kind::Handshake, &all)]
    });
    assert_eq!(half, Err(Error::Unexpected));
    // An empty one, data, and a kind there is not.
    let empty = packed(|mut r| {
        r.insert(1, plain(Kind::Handshake, &[]));
        r
    });
    assert_eq!(empty, Err(Error::Unexpected));
    let data = packed(|mut r| {
        r.insert(1, plain(Kind::Application, b"data"));
        r
    });
    assert_eq!(data, Err(Error::Unexpected));
}

/// A key taken into use before it is agreed on would be one anyone knows
/// (CVE-2014-0224).
#[test]
fn change_cipher_spec_has_one_place() {
    const CHANGE: [u8; 6] = [20, 3, 3, 0, 1, 1];
    let early: &[fn(Records) -> Records] = &[
        // Before the hello, where a TLS 1.3 server's would be let by.
        |r| [vec![CHANGE.to_vec()], r].concat(),
        |r| [vec![r[0].clone(), CHANGE.to_vec()], r[1..].to_vec()].concat(),
        |r| [r[..2].to_vec(), vec![CHANGE.to_vec()], r[2..].to_vec()].concat(),
        |r| [r[..3].to_vec(), vec![CHANGE.to_vec()], r[3..].to_vec()].concat(),
    ];
    for (at, packed) in early.iter().enumerate() {
        let script = Script {
            packed: *packed,
            ..Script::new()
        };
        assert_eq!(script.error(), Error::Unexpected, "{at}");
    }
    let late: &[(Last, Error)] = &[
        // None, two, or one that says something else.
        (|_, r| r[1..].to_vec(), Error::Unexpected),
        (|_, r| vec![r[0].clone(), r[0].clone()], Error::Unexpected),
        (|_, _| vec![vec![20, 3, 3, 0, 1, 0]], Error::Unexpected),
        (|_, _| vec![vec![20, 3, 3, 0, 2, 1, 1]], Error::Unexpected),
        (|_, _| vec![vec![20, 3, 3, 0, 0]], Error::Unexpected),
        // A message in the clear after it, or in its place.
        (
            |_, r| vec![r[0].clone(), plain(Kind::Handshake, &message(20, &[0; 12]))],
            Error::Record,
        ),
        (
            |_, _| vec![plain(Kind::Handshake, &message(20, &[0; 12]))],
            Error::Unexpected,
        ),
        (
            |_, _| vec![plain(Kind::Handshake, &message(4, &[0; 6]))],
            Error::Unexpected,
        ),
        // Data, and another message, under the key but before the Finished.
        (
            |s, r| vec![r[0].clone(), seal(s, Kind::Application, b"data")],
            Error::Unexpected,
        ),
        (
            |s, r| vec![r[0].clone(), seal(s, Kind::Handshake, &message(0, &[]))],
            Error::Unexpected,
        ),
        // The Finished never comes.
        (|_, r| r[..1].to_vec(), Error::Closed),
        (
            |s, r| vec![r[0].clone(), seal(s, Kind::Alert, &[1, 0])],
            Error::Closed,
        ),
    ];
    for (at, (last, error)) in late.iter().enumerate() {
        let script = Script {
            last: *last,
            ..Script::new()
        };
        assert_eq!(script.error(), *error, "{at}");
    }
}

#[test]
fn a_finished_is_exact() {
    let finished = |finished: fn(&mut Vec<u8>)| {
        Script {
            finished,
            ..Script::new()
        }
        .error()
    };
    assert_eq!(finished(|v| v[0] ^= 1), Error::Finished);
    assert_eq!(finished(|v| v[11] ^= 0x80), Error::Finished);
    assert_eq!(finished(|v| v.fill(0)), Error::Finished);
    assert_eq!(finished(|v| v.truncate(11)), Error::Decode);
    assert_eq!(finished(|v| v.push(0)), Error::Decode);
    assert_eq!(finished(|v| v.clear()), Error::Decode);
    // Nothing shares its record.
    let script = Script {
        behind: message(0, &[]),
        ..Script::new()
    };
    assert_eq!(script.error(), Error::Unexpected);
}

#[test]
fn a_certificate_is_for_the_host_and_from_the_root() {
    let judged = |change: fn(&mut Script)| hello(change).unwrap_err();
    let error = judged(|s| s.host = "other.example");
    assert_eq!(error, Error::Certificate(td_x509::X509Error::Name));
    let error = judged(|s| s.chain.truncate(1));
    assert!(matches!(error, Error::Certificate(_)), "{error:?}");
}

#[test]
fn a_failure_is_told_under_the_keys_in_use() {
    let refused = |script: Script| script.play().map(|_| ()).unwrap_err().1;
    let hello = Script {
        extensions: vec![],
        ..Script::new()
    };
    assert_eq!(refused(hello), [21, 3, 3, 0, 2, 2, 40]);
    // The client's key has sealed its Finished, and seals this.
    let finished = Script {
        finished: |v| v[0] ^= 1,
        ..Script::new()
    };
    let told = refused(finished);
    assert_eq!(told[..5], [21, 3, 3, 0, 18]);
    // A turn that failed is lost whole, and with it the ChangeCipherSpec.
    for turn in 0..2 {
        let lost = Script {
            turn,
            ..Script::new()
        };
        assert_eq!(refused(lost), [21, 3, 3, 0, 2, 2, 80], "{turn}");
    }
    let whole = Script {
        turn: 2,
        ..Script::new()
    };
    assert!(whole.play().is_ok());
}

fn connected() -> Played {
    Script::new().play().map_err(|(error, _)| error).unwrap()
}

#[test]
fn what_an_established_connection_takes_and_refuses() {
    let refused = |kind: Kind, content: &[u8]| {
        let mut played = connected();
        let record = seal(&mut played.sealer, kind, content);
        deliver(&mut played.connection, &record).unwrap_err()
    };
    // Whatever it is: another handshake, a ticket, TLS 1.3's KeyUpdate.
    for (kind, body) in [
        (0, vec![0]),
        (1, vec![0; 40]),
        (4, vec![0; 6]),
        (24, vec![0]),
    ] {
        let error = refused(Kind::Handshake, &message(kind, &body));
        assert_eq!(error, Error::Unexpected);
    }
    assert_eq!(refused(Kind::Handshake, &[]), Error::Unexpected);
    assert_eq!(refused(Kind::Handshake, &[0; 3]), Error::Unexpected);
    assert_eq!(refused(Kind::Alert, &[2, 80]), Error::Alert(80));
    assert_eq!(refused(Kind::Alert, &[2, 100]), Error::Alert(100));
    assert_eq!(refused(Kind::Alert, &[1]), Error::Decode);
    assert_eq!(refused(Kind::Alert, &[1, 0]), Error::Closed);

    // The limit is for the content, whatever sealing adds to it.
    let long = vec![0; 1 << 14];
    assert_eq!(refused(Kind::Handshake, &long), Error::Unexpected);
    assert_eq!(refused(Kind::Alert, &long), Error::Decode);
    let mut played = connected();
    let mut record = seal(&mut played.sealer, Kind::Handshake, &long);
    record.push(0);
    record[4] += 1;
    let refused_too = deliver(&mut played.connection, &record).unwrap_err();
    assert_eq!(refused_too, Error::Overflow);

    // A warning is one more record that says nothing.
    let mut played = connected();
    for _ in 0..2 {
        for _ in 0..32 {
            let record = seal(&mut played.sealer, Kind::Alert, &[1, 100]);
            assert_eq!(deliver(&mut played.connection, &record), Ok(None));
        }
        talk(&mut played);
    }
    for _ in 0..32 {
        let record = seal(&mut played.sealer, Kind::Application, &[]);
        assert_eq!(deliver(&mut played.connection, &record), Ok(None));
    }
    let record = seal(&mut played.sealer, Kind::Alert, &[1, 100]);
    assert_eq!(deliver(&mut played.connection, &record), Err(Error::Limit));

    // In the clear, or a second change of keys.
    for record in [
        plain(Kind::Application, b"data"),
        plain(Kind::Application, &[0; 40]),
        plain(Kind::Alert, &[1, 0]),
    ] {
        assert_eq!(
            deliver(&mut connected().connection, &record),
            Err(Error::Record)
        );
    }
    let change = plain(Kind::ChangeCipherSpec, &[1]);
    assert_eq!(
        deliver(&mut connected().connection, &change),
        Err(Error::Unexpected)
    );
}

/// It is told no, once, and may go on; after this side's close it is told
/// nothing.
#[test]
fn a_server_that_asks_for_another_handshake_is_refused_it_once() {
    let ask = |played: &mut Played, out: &mut [u8]| {
        let mut record = seal(&mut played.sealer, Kind::Handshake, &[0; 4]);
        let received = played.connection.receive(&mut record, out);
        match received.map_err(|failure| failure.error)? {
            Received::Answer(length) => Ok(length),
            Received::Nothing => Ok(0),
            other => panic!("{other:?}"),
        }
    };
    let mut played = connected();
    let mut out = [0; Connection::ROOM];
    let length = ask(&mut played, &mut out).unwrap();
    let answer = open(&mut played.opener, &out[..length]);
    assert_eq!(answer, (Kind::Alert, vec![1, 100]));
    talk(&mut played);
    assert_eq!(ask(&mut played, &mut out), Err(Error::Unexpected));

    let mut played = connected();
    let length = played.connection.close(&mut [0; 99]).unwrap();
    assert!(length > 0);
    assert_eq!(ask(&mut played, &mut out), Ok(0));

    // A key with one record left keeps it for the close.
    let mut played = connected();
    played.connection.wear(1);
    assert_eq!(ask(&mut played, &mut out), Ok(0));
    assert!(played.connection.close(&mut [0; 99]).is_ok());
}

/// TLS 1.2 has no half of a connection: the answer to a close is another.
#[test]
fn a_close_is_only_answered() {
    let mut played = connected();
    let record = seal(&mut played.sealer, Kind::Alert, &[1, 0]);
    assert_eq!(deliver(&mut played.connection, &record), Err(Error::Closed));
    assert!(played.connection.is_peer_closed());
    let mut out = [0; 99];
    assert_eq!(
        played.connection.send(b"late", &mut out),
        Err(Error::Closed)
    );
    let length = played.connection.close(&mut out).unwrap();
    let close = open(&mut played.opener, &out[..length]);
    assert_eq!(close, (Kind::Alert, vec![1, 0]));
    assert_eq!(played.connection.close(&mut out), Err(Error::Closed));
}

/// A random that says "hello again" is TLS 1.3's, which says its version too.
#[test]
fn a_retry_is_not_of_tls12() {
    let retry = [
        0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8,
        0x91, 0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8,
        0x33, 0x9c,
    ];
    assert_eq!(hello(|s| s.random = retry), Err(Error::Missing));
    let mut other = retry;
    other[31] ^= 1;
    assert_eq!(hello(|s| s.random = other), Ok(None));
}

#[test]
fn a_worn_key_only_says_goodbye() {
    let mut played = connected();
    played.connection.wear(2);
    played.opener.wear(2);
    assert!(!played.connection.is_worn());
    let mut out = [0; 99];
    let length = played.connection.send(b"last", &mut out).unwrap();
    assert!(played.connection.is_worn());
    let heard = open(&mut played.opener, &out[..length]);
    assert_eq!(heard, (Kind::Application, b"last".to_vec()));
    assert_eq!(played.connection.send(b"data", &mut out), Err(Error::Worn));
    // Again, and it may still listen.
    assert_eq!(played.connection.send(b"data", &mut out), Err(Error::Worn));
    let record = seal(&mut played.sealer, Kind::Application, b"data");
    assert_eq!(
        deliver(&mut played.connection, &record),
        Ok(Some(b"data".to_vec()))
    );
    let length = played.connection.close(&mut out).unwrap();
    let close = open(&mut played.opener, &out[..length]);
    assert_eq!(close, (Kind::Alert, vec![1, 0]));
}

#[test]
fn damaged_flights_are_survived() {
    let (mut answered, total) = (0, rounds(1_000));
    for round in 0..total {
        let mut script = Script {
            damage: Some((round % 4, Mutator::new(round as u64 + 1))),
            ..Script::new()
        };
        let (handshake, hello) = start("host.example", Version::Tls12, Alpn::None);
        let all = script.messages(&hello).concat();
        let size = [1, 700, 1 << 14][round % 3];
        let mut state = Ok((Ok(handshake), None));
        for part in all.chunks(size) {
            let Ok((Ok(handshake), None)) = state else {
                break;
            };
            state = feed(handshake, &[plain(Kind::Handshake, part)]);
        }
        answered += usize::from(matches!(state, Ok((_, Some(_)))));
    }
    // A session or a random that is only another is no damage.
    assert!(answered < total / 10, "{answered}");
}
