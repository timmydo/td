//! The server against a client that does as it is told, right or wrong.
#![allow(clippy::panic)]
use super::super::client::{ClientHandshake, MAX_FLIGHT};
use super::super::connection::{Connection, Failure};
use super::super::entropy::Entropy;
use super::super::exchange::{Group, KeyShare};
use super::super::message::{Alpn, Asked, Certificates, Greeting, Protocol};
use super::super::peer;
use super::super::proof::Trust;
use super::super::record::{self, Kind, Opener, Sealer};
use super::super::schedule::{HandshakeSecrets, Transcript};
use super::super::server::{room_for, Identity, ServerHandshake, Service, MAX_CHAIN, MAX_HELLO};
use super::super::suite::{Suite, Version};
use super::super::Error;
use super::mint::{self, Cert};
use super::mutate::Mutator;
use super::sign::{Hash, How, Key};
use super::{chain, deliver, extension, message, open, records, root, rounds, run, seal};
use super::{chain_of, MISUSED, NOW, SESSION, SIGNATURES, SUITE};
use td_x509::{Anchor, Anchors, ServerName};

pub(super) const NAME: u16 = 0;
pub(super) const GROUPS: u16 = 10;
pub(super) const SCHEMES: u16 = 13;
pub(super) const ALPN: u16 = 16;
const PRE_SHARED_KEY: u16 = 41;
const PSK_MODES: u16 = 45;
pub(super) const VERSIONS: u16 = 43;
pub(super) const SHARES: u16 = 51;
pub(super) const CCS: &[u8] = &[20, 3, 3, 0, 1, 1];
const ROOM: usize = room_for(MAX_CHAIN);

/// The client's side of the key exchange, always the same.
pub(super) fn key(group: Group) -> KeyShare {
    KeyShare::new(group, &[0x24; 48]).unwrap()
}

/// So many tickets, and so many binders for them.
fn tickets(tickets: usize, binders: usize) -> Vec<u8> {
    let ticket = [run(2, b"t"), vec![0; 4]].concat();
    let binder = run(1, &[7; 32]);
    [
        run(2, &ticket.repeat(tickets)),
        run(2, &binder.repeat(binders)),
    ]
    .concat()
}

fn shares(groups: &[Group]) -> Vec<u8> {
    let entries: Vec<u8> = groups
        .iter()
        .flat_map(|group| {
            let share = run(2, key(*group).public.as_bytes());
            [&group.code().to_be_bytes()[..], &share].concat()
        })
        .collect();
    run(2, &entries)
}

pub(super) fn named(name: &[u8]) -> Vec<u8> {
    run(2, &[&[0][..], &run(2, name)].concat())
}

pub(super) fn protocols(names: &[&[u8]]) -> Vec<u8> {
    let names: Vec<u8> = names.iter().flat_map(|name| run(1, name)).collect();
    run(2, &names)
}

/// A ClientHello's parts, each free to be wrong.
#[derive(Clone)]
pub(super) struct Hello {
    pub(super) legacy: [u8; 2],
    pub(super) session: Vec<u8>,
    pub(super) suites: Vec<u8>,
    pub(super) compression: Vec<u8>,
    pub(super) extensions: Vec<(u16, Vec<u8>)>,
    pub(super) tail: Vec<u8>,
}

impl Hello {
    pub(super) fn new() -> Self {
        Self {
            legacy: [3, 3],
            session: vec![6; 32],
            suites: SUITE.code().to_be_bytes().to_vec(),
            compression: vec![0],
            extensions: vec![
                (NAME, named(b"host.example")),
                (VERSIONS, run(1, &[3, 4])),
                (GROUPS, run(2, &[0, 29, 0, 23, 0, 24])),
                (SCHEMES, run(2, &[4, 3])),
                (SHARES, shares(&[Group::X25519])),
            ],
            tail: vec![],
        }
    }

    pub(super) fn body(&self) -> Vec<u8> {
        let extensions: Vec<u8> = self
            .extensions
            .iter()
            .flat_map(|(kind, value)| extension(*kind, value))
            .collect();
        [
            &self.legacy[..],
            &[9; 32],
            &run(1, &self.session),
            &run(2, &self.suites),
            &run(1, &self.compression),
            &run(2, &extensions),
            &self.tail,
        ]
        .concat()
    }

    pub(super) fn set(&mut self, kind: u16, value: Vec<u8>) {
        self.remove(kind);
        self.extensions.push((kind, value));
    }

    pub(super) fn remove(&mut self, kind: u16) {
        self.extensions.retain(|(other, _)| *other != kind);
    }

    pub(super) fn with(mut self, kind: u16, value: Vec<u8>) -> Self {
        self.set(kind, value);
        self
    }
}

pub(super) type Handshake = ServerHandshake<Vec<u8>>;
pub(super) type Progress = peer::Progress<Handshake, Vec<u8>>;
type Established = peer::Established<Vec<u8>>;

fn serve(handshake: Handshake, record: &[u8], alpn: Alpn, asks: bool) -> Outcome {
    serve_from(Version::Tls13, handshake, record, alpn, asks)
}

pub(super) type Outcome = Result<(Progress, Vec<u8>), (Failure, Vec<u8>)>;

/// Lend the handshake one record, as a server of host.example.
pub(super) fn serve_from(
    oldest: Version,
    handshake: Handshake,
    record: &[u8],
    alpn: Alpn,
    asks: bool,
) -> Outcome {
    let root = root();
    let anchors = [Anchor::from_certificate(root).unwrap()];
    let (chain, key) = (chain().concat(), mint::key(1));
    let identity = |asked: Asked<'_>| {
        let own = match asked {
            Asked::Name(name) => name.eq_ignore_ascii_case("host.example"),
            Asked::Nobody | Asked::Address(_) => true,
        };
        own.then_some(Identity {
            chain: &chain,
            key: &key,
        })
    };
    let service = Service {
        identity: &identity,
        oldest,
        alpn,
        clients: asks.then_some(Trust {
            anchors: Anchors::Listed(&anchors),
            now: NOW,
        }),
    };
    let mut out = vec![0; ROOM];
    let progress = match handshake.receive(&mut record.to_vec(), &service, &mut out) {
        Ok(progress) => progress,
        Err(failure) => {
            out.truncate(failure.written);
            return Err((failure, out));
        }
    };
    let (Progress::More(_, written) | Progress::Done(_, written)) = &progress;
    out.truncate(*written);
    Ok((progress, out))
}

pub(super) fn fresh() -> Handshake {
    ServerHandshake::new(Entropy::fixed(3), vec![0; 1 << 16])
}

struct Client {
    suite: Suite,
    group: Group,
    transcript: Transcript,
    sealer: Option<Sealer>,
    opener: Option<Opener>,
    application: Option<(Sealer, Opener)>,
    /// What the server said, but for its ServerHello.
    said: Vec<Vec<u8>>,
    /// Damages one message, after letting so many by.
    damage: Option<(usize, Mutator)>,
}

impl Client {
    fn new() -> Self {
        Self {
            suite: SUITE,
            group: Group::X25519,
            transcript: Transcript::new(),
            sealer: None,
            opener: None,
            application: None,
            said: vec![],
            damage: None,
        }
    }

    fn say(&mut self, hello: &Hello) -> Vec<u8> {
        let hello = message(1, &hello.body());
        self.transcript.update(&hello);
        plain(&hello)
    }

    /// Take the ServerHello and the flight behind it, checking its Finished.
    fn hear(&mut self, flight: &[u8], retried: bool, session: &[u8]) {
        let mut flight = records(flight).into_iter();
        let hello = flight.next().unwrap();
        assert_eq!(hello[..3], [22, 3, 3]);
        let echoed = &hello[SESSION - 1..SESSION + session.len()];
        assert_eq!(echoed, run(1, session));
        if !retried && !session.is_empty() {
            assert_eq!(flight.next().unwrap(), CCS);
        }
        self.transcript.update(&hello[5..]);
        let transcript = std::mem::replace(&mut self.transcript, Transcript::new());
        self.transcript = transcript.choose(self.suite.hash()).unwrap();
        // The key share is the last extension.
        let own = key(self.group);
        let share = &hello[hello.len() - own.public.as_bytes().len()..];
        let shared = own.agree(share).unwrap();
        let hash = self.transcript.digest().unwrap();
        let secrets = HandshakeSecrets::new(self.suite, shared.as_bytes(), &hash).unwrap();
        self.sealer = Some(Sealer::new(self.suite, secrets.client).unwrap());
        let mut opener = Opener::new(self.suite, secrets.server).unwrap();
        for record in flight {
            let (kind, message) = open(&mut opener, &record);
            assert_eq!(kind, Kind::Handshake);
            let before = self.transcript.digest().unwrap();
            if message[0] == 20 {
                let expected = opener.finished(&before).unwrap();
                assert_eq!(&message[4..], expected.as_bytes());
            }
            if message[0] == 15 {
                verify_server(&message, before.as_bytes());
            }
            self.transcript.update(&message);
            self.said.push(message);
        }
        let hash = self.transcript.digest().unwrap();
        let secrets = secrets.master.application(&hash).unwrap();
        self.application = Some((
            Sealer::new(self.suite, secrets.client).unwrap(),
            Opener::new(self.suite, secrets.server).unwrap(),
        ));
        self.opener = Some(opener);
    }

    /// The step's message, in the transcript.
    fn message(&mut self, step: &Step) -> Vec<u8> {
        let transcript = self.transcript.digest().unwrap();
        let mut message = match step {
            Step::Certificate(chain) => {
                let list: Vec<u8> = chain
                    .iter()
                    .flat_map(|der| [run(3, der), vec![0, 0]].concat())
                    .collect();
                message(11, &[run(1, &[]), run(3, &list)].concat())
            }
            Step::Verify {
                key,
                how,
                scheme,
                side,
            } => {
                let signed = signed(side, transcript.as_bytes());
                let signature = key.sign(*how, &signed);
                message(
                    15,
                    &[&scheme.to_be_bytes()[..], &run(2, &signature)].concat(),
                )
            }
            Step::Finished(tweak) => {
                let verify = self.sealer.as_ref().unwrap().finished(&transcript).unwrap();
                let mut body = verify.as_bytes().to_vec();
                tweak(&mut body);
                message(20, &body)
            }
            Step::Raw(message) => message.clone(),
        };
        super::damage(&mut self.damage, &mut message);
        self.transcript.update(&message);
        message
    }

    fn seal(&mut self, kind: Kind, content: &[u8]) -> Vec<u8> {
        seal(self.sealer.as_mut().unwrap(), kind, content)
    }
}

fn signed(side: &str, transcript: &[u8]) -> Vec<u8> {
    let context = format!("TLS 1.3, {side} CertificateVerify\0");
    [&[b' '; 64][..], context.as_bytes(), transcript].concat()
}

fn verify_server(message: &[u8], transcript: &[u8]) {
    let leaf = chain().remove(0);
    let leaf = td_x509::Certificate::parse(&leaf).unwrap();
    let key = leaf.public_key().unwrap();
    assert_eq!(message[4..6], [4, 3]);
    let signed = signed("server", transcript);
    key.verify(td_x509::Algorithm::EcdsaSha256, &signed, &message[8..])
        .unwrap();
}

fn plain(message: &[u8]) -> Vec<u8> {
    let mut out = vec![0; message.len() + 5];
    record::plain(Kind::Handshake, 1, message, &mut out).unwrap();
    out
}

#[derive(Clone)]
enum Step {
    Certificate(Vec<Vec<u8>>),
    Verify {
        key: Key,
        how: How,
        scheme: u16,
        side: &'static str,
    },
    Finished(fn(&mut Vec<u8>)),
    Raw(Vec<u8>),
}

const VERIFY: Step = Step::Verify {
    key: Key::Mint(1),
    how: P256_SHA256,
    scheme: 0x0403,
    side: "client",
};
const P256_SHA256: How = How::Ecdsa(Hash::Sha256);
const FINISHED: Step = Step::Finished(|_| {});

fn certified() -> Vec<Step> {
    vec![Step::Certificate(chain()), VERIFY, FINISHED]
}

/// A handshake up to the client's turn, at which it has sent nothing sealed.
fn greet(hello: &Hello, asks: bool) -> (Client, Handshake) {
    let mut client = Client::new();
    let record = client.say(hello);
    let Ok((Progress::More(handshake, _), out)) = serve(fresh(), &record, Alpn::None, asks) else {
        panic!("the hello was not answered");
    };
    client.hear(&out, false, &hello.session);
    (client, handshake)
}

/// Feed records until one ends it, for better or worse.
fn feed(
    mut handshake: Handshake,
    records: &[Vec<u8>],
    asks: bool,
) -> Result<Established, (Error, Vec<u8>)> {
    for (at, record) in records.iter().enumerate() {
        match serve(handshake, record, Alpn::None, asks) {
            Ok((Progress::More(next, _), out)) => {
                assert!(out.is_empty());
                handshake = next;
            }
            Ok((Progress::Done(established, _), out)) => {
                assert!(out.is_empty());
                assert_eq!(at + 1, records.len(), "it ended early");
                return Ok(established);
            }
            Err((failure, out)) => return Err((failure.error, out)),
        }
    }
    // The client has said all it will.
    Err((Error::Closed, vec![]))
}

/// A whole handshake in which the client takes these steps, a record each.
fn play(asks: bool, steps: &[Step]) -> (Client, Result<Established, (Error, Vec<u8>)>) {
    let (mut client, handshake) = greet(&Hello::new(), asks);
    let mut records = vec![];
    for step in steps {
        let message = client.message(step);
        records.push(client.seal(Kind::Handshake, &message));
    }
    let outcome = feed(handshake, &records, asks);
    (client, outcome)
}

fn error(asks: bool, steps: &[Step]) -> Error {
    match play(asks, steps).1 {
        Ok(_) => panic!("the handshake was completed"),
        Err((error, _)) => error,
    }
}

#[test]
fn every_suite_and_group_completes() {
    for suite in Suite::ALL {
        for group in Group::ALL {
            for (retried, asks, session) in [
                (false, false, 32),
                (true, false, 0),
                (false, true, 0),
                (true, true, 32),
            ] {
                let mut client = Client::new();
                client.suite = *suite;
                client.group = *group;
                let mut hello = Hello::new()
                    .with(GROUPS, run(2, &group.code().to_be_bytes()))
                    .with(ALPN, protocols(&[b"h3", b"http/1.1", b"h2"]))
                    .with(SHARES, shares(&[*group]));
                hello.suites = suite.code().to_be_bytes().to_vec();
                hello.session.truncate(session);
                let mut handshake = fresh();
                let alpn = Alpn::Http2OrHttp1;
                if retried {
                    let without = hello.clone().with(SHARES, shares(&[]));
                    let record = client.say(&without);
                    let transcript = std::mem::replace(&mut client.transcript, Transcript::new());
                    client.transcript = transcript.retry(suite.hash()).unwrap();
                    let Ok((Progress::More(next, _), out)) = serve(handshake, &record, alpn, asks)
                    else {
                        panic!("no retry");
                    };
                    handshake = next;
                    let all = records(&out);
                    let asked = extension(SHARES, &group.code().to_be_bytes());
                    assert!(all[0].ends_with(&asked));
                    assert_eq!(all.len(), 1 + usize::from(session > 0));
                    assert!(all.iter().skip(1).all(|record| record == CCS));
                    client.transcript.update(&all[0][5..]);
                }
                let record = client.say(&hello);
                let Ok((Progress::More(handshake, _), out)) = serve(handshake, &record, alpn, asks)
                else {
                    panic!("no answer");
                };
                client.hear(&out, retried, &hello.session);
                let kinds: Vec<u8> = client.said.iter().map(|message| message[0]).collect();
                let expected = if asks {
                    &[8, 13, 11, 15, 20][..]
                } else {
                    &[8, 11, 15, 20]
                };
                assert_eq!(kinds, expected);
                let named = extension(NAME, &[]);
                let http2 = extension(ALPN, &protocols(&[b"h2"]));
                let extensions = run(2, &[named, http2].concat());
                assert_eq!(client.said[0], message(8, &extensions));
                let certificate = &client.said[kinds.len() - 3];
                let sent = Certificates::parse(&certificate[4..], Version::Tls13).unwrap();
                assert!(sent.eq(chain().iter().map(Vec::as_slice)));

                let steps = if asks { certified() } else { vec![FINISHED] };
                // All in one record.
                let messages: Vec<u8> = steps.iter().flat_map(|s| client.message(s)).collect();
                let sealed = client.seal(Kind::Handshake, &messages);
                let done = feed(handshake, &[CCS.to_vec(), sealed], asks);
                let established = done.ok().unwrap();
                assert_eq!(established.suite, *suite);
                assert_eq!(established.protocol, Some(Protocol::Http2));
                let presented = established.peer.certificates().unwrap();
                assert_eq!(presented.is_some(), asks);
                let chain = chain();
                assert!(presented.is_none_or(|all| all.eq(chain.iter().map(Vec::as_slice))));

                let mut connection = established.connection;
                let (mut sealer, mut opener) = client.application.unwrap();
                let record = seal(&mut sealer, Kind::Application, b"question");
                let heard = deliver(&mut connection, &record);
                assert_eq!(heard, Ok(Some(b"question".to_vec())));
                let mut out = [0; 6 + Connection::ROOM];
                let length = connection.send(b"answer", &mut out).unwrap();
                let answer = open(&mut opener, &out[..length]);
                assert_eq!(answer, (Kind::Application, b"answer".to_vec()));
            }
        }
    }
}

#[test]
fn messages_come_in_one_order() {
    let whole = certified();
    assert!(play(true, &whole).1.is_ok());
    assert!(play(false, &whole[2..]).1.is_ok());
    // A certificate nobody asked for.
    assert_eq!(error(false, &whole), Error::Unexpected);
    for at in 0..whole.len() {
        let mut skipped = whole.clone();
        skipped.remove(at);
        let expected = match at {
            2 => Error::Closed,
            _ => Error::Unexpected,
        };
        assert_eq!(error(true, &skipped), expected, "without {at}");
        for other in at + 1..whole.len() {
            let mut swapped = whole.clone();
            swapped.swap(at, other);
            assert_eq!(error(true, &swapped), Error::Unexpected, "{at} {other}");
        }
        if at < 2 {
            let mut twice = whole.clone();
            twice.insert(at, whole[at].clone());
            assert_eq!(error(true, &twice), Error::Unexpected, "{at} twice");
        }
        // Every other type of message, a second hello and early data's end
        // among them.
        for kind in [0, 1, 2, 3, 4, 5, 8, 12, 13, 14, 16, 21, 22, 24, 254, 255] {
            let mut steps = whole.clone();
            steps.insert(at, Step::Raw(message(kind, &[0])));
            assert_eq!(error(true, &steps), Error::Unexpected, "{kind} at {at}");
        }
    }
    for kind in [2, 11, 20] {
        let first = serve(fresh(), &plain(&message(kind, &[0; 32])), Alpn::None, true);
        assert_eq!(first.err().unwrap().0.error, Error::Unexpected);
    }
}

#[test]
fn a_client_is_authenticated() {
    let with = |at: usize, step: Step| {
        let mut steps = certified();
        steps[at] = step;
        error(true, &steps)
    };
    let verify = |key, scheme, side| {
        let (key, how) = (Key::Mint(key), P256_SHA256);
        with(
            1,
            Step::Verify {
                key,
                how,
                scheme,
                side,
            },
        )
    };
    assert_eq!(verify(8, 0x0403, "client"), Error::Signature);
    assert_eq!(verify(1, 0x0403, "server"), Error::Signature);
    for scheme in [0x0503, 0x0804, 0x0401, 0x0203, 0xfefe] {
        assert_eq!(verify(1, scheme, "client"), Error::Illegal);
    }
    use td_x509::X509Error as X;
    let leaf = |leaf: Cert| {
        let chain = vec![leaf.der(), chain().remove(1)];
        with(0, Step::Certificate(chain))
    };
    let forged = Cert {
        signer: 7,
        ..Cert::leaf("middle", 8)
    };
    assert_eq!(leaf(forged), Error::Certificate(X::Signature));
    let server = Cert::leaf("middle", 8).with(mint::extended_usage(&[1]));
    assert_eq!(leaf(server), Error::Certificate(X::Usage));
    let old = Cert {
        not_after: (0x17, "210101000000Z"),
        ..Cert::leaf("middle", 8)
    };
    assert_eq!(leaf(old), Error::Certificate(X::Expired));
    let lone = vec![chain().remove(0)];
    let untrusted = with(0, Step::Certificate(lone));
    assert_eq!(untrusted, Error::Certificate(X::Untrusted));
    assert_eq!(with(0, Step::Certificate(vec![])), Error::Uncertified);
    assert_eq!(with(0, Step::Certificate(vec![vec![]])), Error::Decode);
    // One with a client's usage needs no name of the server's.
    let client = Cert {
        extensions: vec![mint::extended_usage(&[2])],
        ..Cert::leaf("middle", 8)
    };
    let mut steps = certified();
    steps[0] = Step::Certificate(vec![client.der(), chain().remove(1)]);
    assert!(play(true, &steps).1.is_ok());
}

/// Every kind of key and signature, in a whole handshake.
#[test]
pub(super) fn every_signature_kind_authenticates_a_client() {
    let steps = |key, how, scheme| {
        let side = "client";
        let mut steps = certified();
        steps[0] = Step::Certificate(chain_of(key));
        steps[1] = Step::Verify {
            key,
            how,
            scheme,
            side,
        };
        steps
    };
    for &(key, how, scheme) in SIGNATURES {
        let (_, outcome) = play(true, &steps(key, how, scheme));
        assert!(outcome.is_ok(), "{key:?} {how:?}");
    }
    for &(key, how, scheme, expected) in MISUSED {
        let error = error(true, &steps(key, how, scheme));
        assert_eq!(error, expected, "{key:?} {how:?} {scheme:04x}");
    }
}

/// A server that asked must still be able to judge the answer.
#[test]
fn a_service_that_stops_asking_lets_nobody_in() {
    let (mut client, handshake) = greet(&Hello::new(), true);
    let messages: Vec<u8> = certified().iter().flat_map(|s| client.message(s)).collect();
    let record = client.seal(Kind::Handshake, &messages);
    let refused = feed(handshake, &[record], false).err().unwrap().0;
    assert_eq!(refused, Error::Unexpected);
}

#[test]
fn a_finished_is_exact() {
    let with = |tweak| error(false, &[Step::Finished(tweak)]);
    assert_eq!(with(|body| body[0] ^= 1), Error::Finished);
    assert_eq!(with(|body| body[31] ^= 0x80), Error::Finished);
    assert_eq!(with(|body| body.truncate(31)), Error::Decode);
    assert_eq!(with(|body| body.clear()), Error::Decode);
    assert_eq!(with(|body| body.push(0)), Error::Decode);
    assert_eq!(with(|body| body.resize(1029, 0)), Error::Decode);
}

fn answer(hello: &Hello, alpn: Alpn) -> Result<Vec<u8>, Error> {
    match serve(fresh(), &plain(&message(1, &hello.body())), alpn, false) {
        Ok((_, out)) => Ok(out),
        Err((failure, _)) => Err(failure.error),
    }
}

#[test]
fn hellos() {
    let judge = |tweak: &dyn Fn(&mut Hello)| {
        let mut hello = Hello::new();
        tweak(&mut hello);
        answer(&hello, Alpn::None).map(|_| ())
    };
    // What td does not know, GREASE of every sort among it, is let by.
    type Tweak<'t> = &'t dyn Fn(&mut Hello);
    let taken: &[Tweak<'_>] = &[
        &|_| {},
        &|h| h.legacy = [3, 1],
        &|h| h.legacy = [9, 9],
        &|h| h.session.clear(),
        &|h| h.suites = [&[0x0a, 0x0a, 0xc0, 0x2f], &h.suites[..], &[0, 0xff]].concat(),
        &|h| h.extensions.insert(0, (0x2a2a, vec![])),
        &|h| {
            h.set(PSK_MODES, vec![1, 1]);
            h.set(PRE_SHARED_KEY, tickets(1, 1));
        },
        &|h| {
            h.set(PSK_MODES, vec![2, 0, 9]);
            h.set(PRE_SHARED_KEY, tickets(3, 3));
        },
        &|h| h.set(PSK_MODES, vec![1, 1]),
        &|h| h.extensions.extend([(23, vec![]), (42, vec![])]),
        // What only TLS 1.2 heeds: compressed points alone, an earlier
        // connection's Finished.
        &|h| h.extensions.push((11, vec![1, 1])),
        &|h| h.extensions.push((0xff01, vec![1, 7])),
        &|h| h.set(VERSIONS, run(1, &[0x7a, 0x7a, 3, 3, 3, 4])),
        &|h| h.set(GROUPS, run(2, &[0x3a, 0x3a, 0x11, 0xec, 0, 29])),
        &|h| h.set(SCHEMES, run(2, &[8, 4, 4, 3, 2, 1])),
        &|h| {
            let grease = [&[0x3a, 0x3a][..], &run(2, &[0])].concat();
            let list = [&grease, &shares(&[Group::X25519])[2..]].concat();
            h.set(SHARES, run(2, &list));
        },
    ];
    for (at, tweak) in taken.iter().enumerate() {
        assert_eq!(judge(tweak), Ok(()), "case {at}");
    }
    let refused: &[(Tweak<'_>, Error)] = &[
        (&|h| h.legacy = [3, 0], Error::Version),
        (&|h| h.legacy = [2, 0], Error::Version),
        (&|h| h.extensions.clear(), Error::Version),
        (&|h| h.remove(VERSIONS), Error::Version),
        (&|h| h.set(VERSIONS, run(1, &[3, 3])), Error::Version),
        (&|h| h.set(VERSIONS, run(1, &[])), Error::Decode),
        (&|h| h.set(VERSIONS, run(1, &[3, 4, 3])), Error::Decode),
        (&|h| h.set(VERSIONS, vec![2, 3, 4, 0]), Error::Decode),
        (&|h| h.session.push(0), Error::Decode),
        (&|h| h.suites.clear(), Error::Decode),
        (&|h| h.suites.push(0), Error::Decode),
        (&|h| h.suites = vec![0xc0, 0x2f], Error::Negotiation),
        (&|h| h.compression.clear(), Error::Decode),
        (&|h| h.compression.push(1), Error::Illegal),
        (&|h| h.compression = vec![1], Error::Illegal),
        (&|h| h.tail.push(0), Error::Decode),
        (&|h| h.remove(GROUPS), Error::Missing),
        (&|h| h.remove(SCHEMES), Error::Missing),
        (&|h| h.remove(SHARES), Error::Missing),
        (&|h| h.set(GROUPS, run(2, &[])), Error::Decode),
        (&|h| h.set(GROUPS, run(2, &[1, 0])), Error::Negotiation),
        (&|h| h.set(GROUPS, vec![0, 2, 0, 29, 0]), Error::Decode),
        (&|h| h.set(SCHEMES, run(2, &[8, 4])), Error::Negotiation),
        (&|h| h.set(SCHEMES, run(2, &[4])), Error::Decode),
        (
            &|h| h.extensions.push((NAME, named(b"host.example"))),
            Error::Illegal,
        ),
        (
            &|h| {
                h.set(PRE_SHARED_KEY, tickets(1, 1));
                h.set(PSK_MODES, vec![1, 1]);
            },
            Error::Illegal,
        ),
        (&|h| h.set(PRE_SHARED_KEY, tickets(1, 1)), Error::Missing),
        // Twice, though it is not one td knows.
        (
            &|h| h.extensions.extend([(9, vec![]), (9, vec![])]),
            Error::Illegal,
        ),
        (
            &|h| h.extensions.extend((100..160).map(|n| (n, vec![]))),
            Error::Limit,
        ),
        (
            &|h| h.set(SHARES, shares(&[Group::X25519; 2])),
            Error::Illegal,
        ),
        (
            &|h| h.set(SHARES, run(2, &[0, 29, 0, 1, 7])),
            Error::Illegal,
        ),
        (
            &|h| h.set(SHARES, run(2, &[&[0, 29], &run(2, &[0; 32])[..]].concat())),
            Error::Illegal,
        ),
        // The form of a whole list is read before what is in it is judged.
        (
            &|h| {
                let twice = shares(&[Group::X25519; 2]);
                h.set(SHARES, run(2, &[&twice[2..], &[0]].concat()));
            },
            Error::Decode,
        ),
        (&|h| h.set(SHARES, run(2, &[0, 29, 0, 0])), Error::Decode),
        (&|h| h.set(SHARES, run(2, &[0, 29, 0])), Error::Decode),
        (&|h| h.set(NAME, named(b"other.example")), Error::Host),
        // An extended master secret and early data that say more than that.
        (&|h| h.extensions.push((23, vec![0])), Error::Decode),
        (&|h| h.extensions.push((42, vec![0; 4])), Error::Decode),
        // What td does not use, in a form it cannot have: none, an empty list,
        // too short a one and something after it.
        (&|h| h.set(PSK_MODES, vec![]), Error::Decode),
        (&|h| h.set(PSK_MODES, vec![0]), Error::Decode),
        (&|h| h.set(PSK_MODES, vec![3, 1]), Error::Decode),
        (&|h| h.set(PSK_MODES, vec![1, 1, 0]), Error::Decode),
        (&|h| h.extensions.push((11, vec![0])), Error::Decode),
        (&|h| h.extensions.push((11, vec![1, 0, 0])), Error::Decode),
        (&|h| h.extensions.push((0xff01, vec![])), Error::Decode),
        (&|h| h.extensions.push((0xff01, vec![0, 0])), Error::Decode),
    ];
    for (at, (tweak, error)) in refused.iter().enumerate() {
        assert_eq!(judge(tweak), Err(*error), "case {at}");
    }
}

/// Though they are not used: td keeps none.
#[test]
fn a_clients_tickets_are_whole() {
    let judge = |offered: Vec<u8>| {
        let hello = Hello::new().with(PSK_MODES, vec![1, 1]);
        answer(&hello.with(PRE_SHARED_KEY, offered), Alpn::None).map(|_| ())
    };
    assert_eq!(judge(tickets(2, 2)), Ok(()));
    for (count, binders) in [(1, 2), (2, 1)] {
        assert_eq!(judge(tickets(count, binders)), Err(Error::Illegal));
    }
    let ticket = run(2, &[&run(2, b"t")[..], &[0; 4]].concat());
    let nameless = run(2, &[0; 6]);
    let binder = run(2, &run(1, &[7; 32]));
    let short = run(2, &run(1, &[7; 31]));
    // One pair is whole and then either list goes on, however wrongly.
    let more = |ticket: &[u8], binder: &[u8]| {
        let pair = tickets(1, 1);
        let (first, second) = pair.split_at(2 + usize::from(pair[1]));
        [
            run(2, &[&first[2..], ticket].concat()),
            run(2, &[&second[2..], binder].concat()),
        ]
        .concat()
    };
    assert_eq!(judge(more(&[], &[])), Ok(()));
    for malformed in [
        more(&[9], &[]),
        more(&[0; 6], &[]),
        more(&[], &[9]),
        more(&[], &run(1, &[7; 31])),
        vec![],
        tickets(0, 0),
        tickets(1, 0),
        tickets(0, 1),
        ticket.clone(),
        [&ticket[..], &short].concat(),
        [&nameless[..], &binder].concat(),
        [&run(2, &run(2, b"t"))[..], &binder].concat(),
        [&tickets(1, 1)[..], &[0]].concat(),
    ] {
        assert_eq!(
            judge(malformed.clone()),
            Err(Error::Decode),
            "{malformed:x?}"
        );
    }
}

/// The name an identity is chosen by.
#[test]
fn server_names() {
    let read = |value: Vec<u8>| {
        let body = Hello::new().with(NAME, value).body();
        let greeting = Greeting::parse(&body, Version::Tls13)?;
        Ok(match greeting.asked {
            Asked::Nobody => "nobody".into(),
            Asked::Name(name) => format!("name {name}"),
            Asked::Address(address) => format!("address {address}"),
        })
    };
    // As it was sent, so that a program can refuse what no client should send.
    for name in ["host.example", "HOST.example", "host.example."] {
        assert_eq!(read(named(name.as_bytes())), Ok(format!("name {name}")));
    }
    for address in ["192.0.2.7", "2001:db8::7"] {
        let expected = Ok(format!("address {address}"));
        assert_eq!(read(named(address.as_bytes())), expected);
    }
    assert_eq!(read(named(b"")), Err(Error::Decode));
    for bad in [
        "a b",
        "a\0.example",
        "*.example",
        "host.1",
        "\u{e9}.example",
    ] {
        assert_eq!(read(named(bad.as_bytes())), Err(Error::Illegal), "{bad:?}");
    }
    let one = named(b"a.b")[2..].to_vec();
    assert_eq!(
        read(run(2, &[&one[..], &one].concat())),
        Err(Error::Illegal)
    );
    for tail in [&[0][..], &[0, 0, 9, b'a'], &[0, 0, 0], &[1, 0]] {
        let list = [&one[..], tail].concat();
        assert_eq!(read(run(2, &list)), Err(Error::Decode), "{tail:?}");
    }
    // Only a host's name may not be empty.
    let empty = [&one[..], &[1, 0, 0]].concat();
    assert_eq!(read(run(2, &empty)), Err(Error::Illegal));
    let mut other = named(b"a.b");
    other[2] = 1;
    assert_eq!(read(other), Err(Error::Illegal));
    assert_eq!(read(run(2, &[1, 0, 0])), Err(Error::Illegal));
    assert_eq!(read(vec![]), Err(Error::Decode));
    assert_eq!(read(run(2, &[])), Err(Error::Decode));
    assert_eq!(read([named(b"a.b"), vec![0]].concat()), Err(Error::Decode));
    let mut hello = Hello::new();
    hello.remove(NAME);
    let greeting = hello.body();
    let greeting = Greeting::parse(&greeting, Version::Tls13).unwrap();
    assert_eq!(greeting.asked, Asked::Nobody);
    // No name, and none acknowledged; nor is an address.
    for hello in [hello, Hello::new().with(NAME, named(b"192.0.2.7"))] {
        let (client, _) = greet(&hello, false);
        assert_eq!(client.said[0], message(8, &[0, 0]));
    }
}

#[test]
fn application_protocols() {
    let judge = |alpn, value: Vec<u8>| {
        let body = Hello::new().with(ALPN, value).body();
        Greeting::parse(&body, Version::Tls13)?.protocol(alpn)
    };
    let (http1, both) = (Alpn::Http1, Alpn::Http2OrHttp1);
    let (one, two) = (Some(Protocol::Http1), Some(Protocol::Http2));
    let every = || protocols(&[b"h3", b"http/1.1", b"h2"]);
    assert_eq!(judge(both, every()), Ok(two));
    assert_eq!(judge(http1, every()), Ok(one));
    assert_eq!(judge(both, protocols(&[b"http/1.1"])), Ok(one));
    assert_eq!(judge(Alpn::None, every()), Ok(None));
    assert_eq!(judge(http1, protocols(&[b"h2"])), Err(Error::Protocol));
    for bad in [
        vec![],
        protocols(&[]),
        protocols(&[b"h2", b""]),
        vec![0, 2, 5, 1],
    ] {
        // Whether or not the server cares for any.
        assert_eq!(judge(Alpn::None, bad), Err(Error::Decode));
    }
    let hello = Hello::new();
    assert!(answer(&hello, both).is_ok());
    let refused = answer(&hello.with(ALPN, protocols(&[b"h3"])), both);
    assert_eq!(refused, Err(Error::Protocol));
}

#[test]
fn key_shares_are_each_of_a_group() {
    let share = |code: u16, key: &[u8]| [&code.to_be_bytes()[..], &run(2, key)].concat();
    let own = |group: Group| share(group.code(), key(group).public.as_bytes());
    let (x25519, p256, p384) = (own(Group::X25519), own(Group::P256), own(Group::P384));
    let grease = share(0x3a3a, &[0]);
    let judge = |entries: &[&Vec<u8>]| {
        let list: Vec<u8> = entries.iter().flat_map(|entry| entry.to_vec()).collect();
        let hello = Hello::new().with(SHARES, run(2, &list));
        answer(&hello, Alpn::None).map(|_| ())
    };
    // One td does not know is let by, wherever it is.
    assert_eq!(judge(&[&grease, &x25519, &p256, &p384]), Ok(()));
    for twice in [
        &[&x25519, &x25519][..],
        // Behind the one chosen, or of a group td does not know.
        &[&x25519, &p256, &p256],
        &[&p384, &x25519, &p384],
        &[&grease, &x25519, &grease],
    ] {
        assert_eq!(judge(twice), Err(Error::Illegal));
    }
    let many: Vec<_> = (0..65).map(|code| share(0x4000 + code, &[0])).collect();
    let many: Vec<_> = many.iter().collect();
    assert_eq!(judge(&many), Err(Error::Limit));
}

/// The ServerHello is lost with the flight, so the client has no keys.
#[test]
fn a_flight_that_fails_is_told_in_the_clear() {
    let hello = plain(&message(1, &Hello::new().body()));
    let refused = |handshake: Handshake, asks: bool| {
        let (failure, told) = serve(handshake, &hello, Alpn::None, asks).err()?;
        assert_eq!(told, [21, 3, 3, 0, 2, 2, 80], "{:?}", failure.error);
        Some(failure.error)
    };
    // At each message: ServerHello, EncryptedExtensions, CertificateRequest,
    // Certificate, CertificateVerify and Finished.
    for (asks, messages) in [(false, 5), (true, 6)] {
        for said in 0..messages {
            let mut handshake = fresh();
            handshake.fail_after(said);
            assert_eq!(refused(handshake, asks), Some(Error::Limit), "{said}");
        }
        let mut handshake = fresh();
        handshake.fail_after(messages);
        assert_eq!(refused(handshake, asks), None);
    }
    // By itself: storage too small for the certificates.
    let least = (hello.len() - 5..1 << 16)
        .find(|size| {
            let handshake = ServerHandshake::new(Entropy::fixed(3), vec![0; *size]);
            refused(handshake, false).is_none()
        })
        .unwrap();
    assert!(least > chain().concat().len(), "{least}");
}

/// As the client's does, and an established connection.
#[test]
fn a_header_refused_is_answered() {
    for (header, error, code) in [
        (&b"GET / HTTP/1.1"[..], Error::Unexpected, 10),
        (&[22, 2, 0, 0, 9], Error::Version, 70),
        (&[22, 3, 1, 0x41, 1], Error::Overflow, 22),
        (&[20, 2, 0, 0, 1], Error::Version, 70),
        (&[20, 3, 3, 0x40, 1], Error::Overflow, 22),
        (CCS, Error::Unexpected, 10),
    ] {
        let framed = record::frame(header).err();
        assert!(framed.is_none_or(|framed| framed == error));
        let refused = serve(fresh(), header, Alpn::None, false).err().unwrap();
        assert_eq!(refused.0.error, error, "{header:?}");
        assert_eq!(refused.1, [21, 3, 3, 0, 2, 2, code]);
    }
}

#[test]
fn one_retry_that_is_answered() {
    let retried_with = |kind, value| {
        let hello = Hello::new().with(SHARES, shares(&[])).with(kind, value);
        let record = plain(&message(1, &hello.body()));
        match serve(fresh(), &record, Alpn::None, false) {
            Ok((Progress::More(handshake, _), _)) => handshake,
            _ => panic!("no retry"),
        }
    };
    let retried = || retried_with(SHARES, shares(&[]));
    let second = |tweak: &dyn Fn(&mut Hello)| {
        let mut hello = Hello::new();
        tweak(&mut hello);
        let record = plain(&message(1, &hello.body()));
        match serve(retried(), &record, Alpn::None, false) {
            Ok(_) => Ok(()),
            Err((failure, _)) => Err(failure.error),
        }
    };
    assert_eq!(second(&|_| {}), Ok(()));
    let illegal: &[&dyn Fn(&mut Hello)] = &[
        // Still without the share asked for, or with another's.
        &|h| h.set(SHARES, shares(&[])),
        &|h| h.set(SHARES, shares(&[Group::P256])),
        // Or beside it, known or not.
        &|h| h.set(SHARES, shares(&[Group::X25519, Group::P256])),
        &|h| h.set(SHARES, shares(&[Group::P256, Group::X25519])),
        &|h| {
            let own = shares(&[Group::X25519]).split_off(2);
            h.set(SHARES, run(2, &[&own[..], &[0x3a, 0x3a, 0, 1, 0]].concat()));
        },
        // A group it no longer offers.
        &|h| h.set(GROUPS, run(2, &[0, 23])),
        // Another suite, of the same hash and not.
        &|h| h.suites = vec![0x13, 1],
        &|h| h.suites = vec![0x13, 2],
    ];
    for (at, tweak) in illegal.iter().enumerate() {
        assert_eq!(second(tweak), Err(Error::Illegal), "case {at}");
    }
    // Whatever else it may not change (RFC 8446 4.1.2).
    let changed: &[&dyn Fn(&mut Hello)] = &[
        &|h| h.remove(NAME),
        &|h| h.legacy = [3, 1],
        &|h| h.session = vec![7; 32],
        &|h| h.session = vec![],
        &|h| h.suites.extend([0x13, 1]),
        &|h| h.set(SCHEMES, run(2, &[4, 3, 8, 4])),
        &|h| h.set(ALPN, protocols(&[b"http/1.1"])),
        &|h| h.set(VERSIONS, run(1, &[3, 4, 3, 3])),
        &|h| h.extensions[0].1 = named(b"HOST.example"),
        &|h| h.extensions.swap(0, 1),
        // One td does not know, and a cookie it did not give.
        &|h| h.set(0x3a3a, vec![]),
        &|h| h.set(44, vec![0, 1, 9]),
        // Early data is over, whether it was offered before or not.
        &|h| h.set(42, vec![]),
    ];
    for (at, tweak) in changed.iter().enumerate() {
        assert_eq!(second(tweak), Err(Error::Illegal), "change {at}");
    }
    let mut other = message(1, &Hello::new().body());
    other[4 + 2] ^= 1;
    let refused = serve(retried(), &plain(&other), Alpn::None, false).err();
    assert_eq!(refused.unwrap().0.error, Error::Illegal);
    // Padding, tickets and an encrypted hello are made anew.
    for kind in [21, 0xfe0d] {
        assert_eq!(second(&|h| h.set(kind, vec![0; 9])), Ok(()), "{kind}");
    }
    let mut hello = Hello::new().with(PSK_MODES, vec![1, 1]);
    hello.set(PRE_SHARED_KEY, tickets(1, 1));
    let record = plain(&message(1, &hello.body()));
    let retried_with_modes = retried_with(PSK_MODES, vec![1, 1]);
    assert!(serve(retried_with_modes, &record, Alpn::None, false).is_ok());
    let record = plain(&message(1, &Hello::new().body()));
    assert!(serve(retried_with(42, vec![]), &record, Alpn::None, false).is_ok());
    // One unknown extension for another.
    let hello = Hello::new().with(0x4a4a, vec![]);
    let record = plain(&message(1, &hello.body()));
    let refused = serve(retried_with(0x3a3a, vec![]), &record, Alpn::None, false).err();
    assert_eq!(refused.unwrap().0.error, Error::Illegal);
    assert!(serve(retried_with(0x4a4a, vec![]), &record, Alpn::None, false).is_ok());
    // It is asked for the first of td's groups it knows.
    let mut hello = Hello::new().with(SHARES, shares(&[]));
    hello.set(GROUPS, run(2, &[0, 24, 0, 23]));
    let out = answer(&hello, Alpn::None).unwrap();
    assert!(records(&out)[0].ends_with(&extension(SHARES, &[0, 23])));
}

/// What another share would not mend is refused at once (RFC 8446 4.1.4).
#[test]
fn no_retry_is_in_vain() {
    let refused = |kind, value, alpn| {
        let hello = Hello::new().with(SHARES, shares(&[])).with(kind, value);
        answer(&hello, alpn).err()
    };
    let other = named(b"other.example");
    assert_eq!(refused(NAME, other, Alpn::None), Some(Error::Host));
    let http2 = protocols(&[b"h2"]);
    assert_eq!(refused(ALPN, http2, Alpn::Http1), Some(Error::Protocol));
    let rsa = run(2, &[8, 4]);
    assert_eq!(refused(SCHEMES, rsa, Alpn::None), Some(Error::Negotiation));
}

#[test]
fn nothing_shares_a_record_with_the_end_of_a_flight() {
    let hello = message(1, &Hello::new().body());
    let two = plain(&[&hello[..], &hello[..1]].concat());
    let refused = serve(fresh(), &two, Alpn::None, false).err().unwrap();
    assert_eq!(refused.0.error, Error::Unexpected);

    let (mut client, handshake) = greet(&Hello::new(), false);
    let mut last = client.message(&FINISHED);
    last.push(24);
    let record = client.seal(Kind::Handshake, &last);
    let refused = feed(handshake, &[record], false).err().unwrap().0;
    assert_eq!(refused, Error::Unexpected);
}

#[test]
fn other_records_during_the_handshake() {
    let first = |record: &[u8]| {
        let refused = serve(fresh(), record, Alpn::None, false).err().unwrap();
        refused.0.error
    };
    assert_eq!(first(CCS), Error::Unexpected);
    assert_eq!(first(&[23, 3, 3, 0, 1, 0]), Error::Unexpected);
    assert_eq!(first(&[21, 3, 3, 0, 2, 2, 40]), Error::Alert(40));
    // What another protocol says first.
    assert!(record::frame(b"GET / HTTP/1.1\r\n").is_err());

    let after = |records: &dyn Fn(&mut Client) -> Vec<Vec<u8>>| {
        let (mut client, handshake) = greet(&Hello::new(), false);
        let all = records(&mut client);
        feed(handshake, &all, false).map(|_| ()).map_err(|(e, _)| e)
    };
    let sealed = |kind, content: &[u8]| after(&|client| vec![client.seal(kind, content)]);
    assert_eq!(sealed(Kind::Alert, &[2, 42]), Err(Error::Alert(42)));
    assert_eq!(sealed(Kind::Alert, &[1, 0]), Err(Error::Closed));
    assert_eq!(sealed(Kind::Application, b"early"), Err(Error::Unexpected));
    assert_eq!(sealed(Kind::Handshake, b""), Err(Error::Unexpected));
    // A client that could not read the ServerHello says so in the clear, but
    // only until it has shown that it could.
    let clear = [21, 3, 3, 0, 2, 2, 47];
    assert_eq!(after(&|_| vec![clear.to_vec()]), Err(Error::Alert(47)));
    let late = after(&|client| {
        let half = client.message(&FINISHED)[..5].to_vec();
        vec![client.seal(Kind::Handshake, &half), clear.to_vec()]
    });
    assert_eq!(late, Err(Error::Unexpected));
    let hello = plain(&message(1, &Hello::new().body()));
    assert_eq!(after(&|_| vec![hello.clone()]), Err(Error::Unexpected));

    let several = |count| {
        after(&|client| {
            let mut all = vec![CCS.to_vec(); count];
            let message = client.message(&FINISHED);
            all.extend(message.chunks(3).map(|p| client.seal(Kind::Handshake, p)));
            all
        })
    };
    assert_eq!(several(32), Ok(()));
    assert_eq!(several(33), Err(Error::Limit));
}

#[test]
fn a_clients_alerts() {
    let clear = |content: &[u8]| [&[21, 3, 3][..], &run(2, content)].concat();
    let lend = |oldest, handshake, record: &[u8]| {
        let (progress, out) = serve_from(oldest, handshake, record, Alpn::None, false)
            .map_err(|(failure, _)| failure.error)?;
        match progress {
            Progress::More(handshake, _) => Ok((handshake, out)),
            Progress::Done(..) => panic!("it is over early"),
        }
    };
    for (content, expected) in super::alerts() {
        // A server hears which version it is from the hello alone.
        for oldest in [Version::Tls12, Version::Tls13] {
            let met = lend(oldest, fresh(), &clear(&content)).and_then(|(handshake, _)| {
                let mut client = Client::new();
                let hello = client.say(&Hello::new());
                let (handshake, out) = lend(oldest, handshake, &hello)?;
                client.hear(&out, false, &Hello::new().session);
                let finished = client.message(&FINISHED);
                let record = client.seal(Kind::Handshake, &finished);
                let done = feed(handshake, &[record], false);
                done.map(|_| ()).map_err(|(error, _)| error)
            });
            assert_eq!(met, expected.before_tls13, "{content:?} before {oldest:?}");
        }
        let mut hello = Hello::new().with(SHARES, shares(&[]));
        hello.set(GROUPS, run(2, &[0, 23]));
        let hello = Client::new().say(&hello);
        let (retried, _) = lend(Version::Tls12, fresh(), &hello).ok().unwrap();
        let met = lend(Version::Tls12, retried, &clear(&content)).map(|_| ());
        assert_eq!(met, expected.tls13, "{content:?} after a retry");

        let within = |sealed: bool| {
            let (mut client, handshake) = greet(&Hello::new(), false);
            let alert = match sealed {
                true => client.seal(Kind::Alert, &content),
                false => clear(&content),
            };
            let finished = client.message(&FINISHED);
            let finished = client.seal(Kind::Handshake, &finished);
            let done = feed(handshake, &[alert, finished], false);
            done.map(|_| ()).map_err(|(error, _)| error)
        };
        assert_eq!(within(true), expected.tls13, "{content:?} in the handshake");
        // In the clear it has no proof of its sender: at best it is the end.
        let end = expected.tls13.and(Err(Error::Closed));
        assert_eq!(within(false), end, "{content:?} in the clear");

        let (client, outcome) = play(false, &[FINISHED]);
        let mut connection = outcome.ok().unwrap().connection;
        let (mut sealer, _) = client.application.unwrap();
        let record = seal(&mut sealer, Kind::Alert, &content);
        let met = deliver(&mut connection, &record).map(|_| ());
        assert_eq!(met, expected.tls13, "{content:?} after it");
        let closed = expected.tls13 == Err(Error::Closed);
        assert_eq!(connection.is_peer_closed(), closed);
    }
}

/// The client hears why under the keys it reads with when it hears it.
#[test]
fn an_error_is_told_under_the_keys_in_force() {
    let refused = serve(fresh(), &plain(&message(2, &[])), Alpn::None, false);
    assert_eq!(refused.err().unwrap().1, [21, 3, 3, 0, 2, 2, 10]);
    let hello = Hello::new().with(NAME, named(b"other.example"));
    let refused = serve(
        fresh(),
        &plain(&message(1, &hello.body())),
        Alpn::None,
        false,
    );
    assert_eq!(refused.err().unwrap().1, [21, 3, 3, 0, 2, 2, 112]);

    let (client, outcome) = play(true, &[Step::Certificate(vec![])]);
    let (_, told) = outcome.err().unwrap();
    let (_, mut opener) = client.application.unwrap();
    assert_eq!(open(&mut opener, &told), (Kind::Alert, vec![2, 116]));
}

#[test]
fn a_client_sends_no_tickets() {
    let (client, outcome) = play(false, &[FINISHED]);
    let mut connection = outcome.ok().unwrap().connection;
    let (mut sealer, _) = client.application.unwrap();
    let record = seal(&mut sealer, Kind::Handshake, &message(4, &[0; 9]));
    assert_eq!(deliver(&mut connection, &record), Err(Error::Unexpected));
}

#[test]
fn an_identity_belongs_together() {
    let check = |chain: &[u8], key| {
        let key = mint::key(key);
        Identity { chain, key: &key }.check()
    };
    let whole = chain().concat();
    assert_eq!(check(&whole, 1), Ok(()));
    let unsupported = Error::Certificate(td_x509::X509Error::Unsupported);
    assert_eq!(check(&whole, 2), Err(unsupported));
    // Its issuer first.
    let turned = [chain().remove(1), chain().remove(0)].concat();
    assert_eq!(check(&turned, 1), Err(unsupported));
    assert_eq!(check(&[], 1), Err(Error::Uncertified));
    let encoding = Err(Error::Certificate(td_x509::X509Error::Encoding));
    assert_eq!(check(&whole[..whole.len() - 1], 1), encoding);
    // Its key may be written compressed.
    let point = mint::key(1).public_key().unwrap();
    let compressed = |tag| Cert {
        public: Some(mint::p256(&[&[tag], &point[1..33]].concat())),
        ..Cert::leaf("middle", 8)
    };
    let tag = 2 + (point[64] & 1);
    assert_eq!(check(&compressed(tag).der(), 1), Ok(()));
    assert_eq!(check(&compressed(tag ^ 1).der(), 1), Err(unsupported));
    let of = |count: usize| [chain().remove(0), chain()[1].repeat(count - 1)].concat();
    assert_eq!(check(&of(8), 1), Ok(()));
    assert_eq!(check(&of(9), 1), Err(Error::Limit));
    let long = longest().concat();
    assert_eq!(check(&long, 1), Ok(()));
    let longer = [&long[..], &chain()[1]].concat();
    assert_eq!(check(&longer, 1), Err(Error::Limit));
}

/// Eight certificates, of which a path needs the first two, as long as a chain
/// may be to a few bytes.
pub(super) fn longest() -> Vec<Vec<u8>> {
    let filler = |length| {
        let filling = mint::extension(0x63, false, &vec![0; length]);
        Cert::authority("other", 7, "root", 9).with(filling).der()
    };
    let mut long = chain();
    long.extend(vec![filler(10_000); 5]);
    let left = MAX_CHAIN - long.concat().len();
    let around = filler(left).len() - left;
    long.push(filler(left - around - 4));
    assert!((MAX_CHAIN - 8..=MAX_CHAIN).contains(&long.concat().len()));
    long
}

/// Lend a server of this chain one record and so much room.
fn serve_chain(
    chain: &[u8],
    lent: usize,
    handshake: Handshake,
    record: &[u8],
    asks: bool,
) -> Result<(Progress, Vec<u8>), (Error, Vec<u8>)> {
    let anchors = [Anchor::from_certificate(root()).unwrap()];
    let key = mint::key(1);
    let identity = |_: Asked<'_>| Some(Identity { chain, key: &key });
    let service = Service {
        identity: &identity,
        oldest: if asks { Version::Tls13 } else { Version::Tls12 },
        alpn: Alpn::None,
        clients: asks.then_some(Trust {
            anchors: Anchors::Listed(&anchors),
            now: NOW,
        }),
    };
    let mut out = vec![0; lent];
    match handshake.receive(&mut record.to_vec(), &service, &mut out) {
        Ok(progress) => {
            let (Progress::More(_, written) | Progress::Done(_, written)) = &progress;
            out.truncate(*written);
            Ok((progress, out))
        }
        Err(failure) => {
            out.truncate(failure.written);
            Err((failure.error, out))
        }
    }
}

/// Neither one of nothing nor one that is no certificates. The client is told
/// that the fault is not its own.
#[test]
fn a_useless_chain_is_not_served() {
    let own = chain().concat();
    let mut older = Hello::new().with(23, vec![]);
    older.suites = vec![0xcc, 0xa9];
    older.remove(VERSIONS);
    for hello in [Hello::new(), older] {
        let hello = plain(&message(1, &hello.body()));
        for chain in [&[][..], &own[..own.len() - 1]] {
            let refused = serve_chain(chain, ROOM, fresh(), &hello, false).err();
            let told = vec![21, 3, 3, 0, 2, 2, 80];
            assert_eq!(refused, Some((Error::Identity, told)));
        }
    }
}

/// The longest chain there may be, in the room a caller is told to lend.
#[test]
fn the_longest_chain_is_served() {
    let long = longest().concat();
    let room = room_for(long.len());
    let fresh = |storage| ServerHandshake::new(Entropy::fixed(3), vec![0; storage]);
    let newer = Hello::new().with(SHARES, shares(&[Group::P384]));
    let mut older = Hello::new().with(23, vec![]);
    older.suites = vec![0xcc, 0xa9];
    older.remove(VERSIONS);
    for (hello, asks) in [(newer, true), (older, false)] {
        let hello = plain(&message(1, &hello.body()));
        let judge = |storage, lent| serve_chain(&long, lent, fresh(storage), &hello, asks);
        let answered = judge(room, room);
        assert!(answered.is_ok_and(|(_, said)| said.len() > long.len()));
        // With less, it fails and says so, if it can.
        let failed = Some((Error::Buffer, vec![21, 3, 3, 0, 2, 2, 80]));
        assert_eq!(judge(room, long.len()).err(), failed);
        assert_eq!(judge(long.len(), room).err(), failed);
        let mute = Some((Error::Buffer, vec![]));
        assert_eq!(judge(room, room_for(0) - 1).err(), mute);
    }
}

/// The longest hello, and one byte more, in the least storage; which the
/// program has back when the handshake is done.
#[test]
fn storage_is_for_a_hello_and_returned() {
    let own = chain().concat();
    assert!(room_for(own.len()) < MAX_HELLO);
    let judge = |storage, length: usize| {
        let around = message(1, &Hello::new().with(21, vec![]).body()).len();
        let hello = Hello::new().with(21, vec![0; length - around]);
        let hello = message(1, &hello.body());
        assert_eq!(hello.len(), length);
        let mut handshake = ServerHandshake::new(Entropy::fixed(3), vec![0; storage]);
        for part in hello.chunks(1 << 14) {
            match serve_chain(&own, ROOM, handshake, &plain(part), false) {
                Ok((Progress::More(next, 0), _)) => handshake = next,
                Ok(_) => return Ok(()),
                Err((error, _)) => return Err(error),
            }
        }
        panic!("the hello was not answered");
    };
    assert_eq!(judge(MAX_HELLO, MAX_HELLO), Ok(()));
    assert_eq!(judge(MAX_HELLO - 1, MAX_HELLO), Err(Error::Limit));
    assert_eq!(judge(MAX_HELLO + 1, MAX_HELLO + 1), Err(Error::Limit));

    let established = play(true, &certified()).1.ok().unwrap();
    assert_eq!(established.peer.into_storage().len(), 1 << 16);
}

/// And taken, by a client and by a server.
#[test]
fn the_longest_chain_is_taken() {
    let anchors = [Anchor::from_certificate(root()).unwrap()];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: NOW,
    };
    let long = longest().concat();
    let room = room_for(long.len());
    let name = ServerName::parse("host.example").unwrap();
    let mut out = vec![0; MAX_FLIGHT];
    let entropy = Entropy::fixed(8);
    let storage = vec![0; room];
    let started = ClientHandshake::start(
        &name,
        Version::Tls13,
        Alpn::None,
        entropy,
        storage,
        &mut out,
    );
    let (client, length) = started.unwrap();
    let served = serve_chain(&long, room, fresh(), &out[..length], false);
    // Its storage is of 64 KiB, less than it needs.
    assert_eq!(served.err().unwrap().0, Error::Buffer);
    let fresh = || ServerHandshake::new(Entropy::fixed(3), vec![0; room]);
    let served = serve_chain(&long, room, fresh(), &out[..length], false);
    let (_, said) = served.ok().unwrap();
    let mut client = Some(client);
    for mut record in records(&said) {
        let taken = client
            .take()
            .unwrap()
            .receive(&mut record, &trust, &mut out);
        if let peer::Progress::More(next, _) = taken.ok().unwrap() {
            client = Some(next);
        }
    }
    assert!(client.is_none());

    let mut client = Client::new();
    let hello = client.say(&Hello::new());
    let own = chain().concat();
    let answered = serve_chain(&own, room, fresh(), &hello, true);
    let Ok((Progress::More(server, _), said)) = answered else {
        panic!("the hello was not answered");
    };
    client.hear(&said, false, &[6; 32]);
    let mut server = Some(server);
    for step in [Step::Certificate(longest()), VERIFY, FINISHED] {
        let message = client.message(&step);
        for part in message.chunks(1 << 14) {
            let record = client.seal(Kind::Handshake, part);
            let taken = serve_chain(&own, room, server.take().unwrap(), &record, true);
            if let Progress::More(next, _) = taken.ok().unwrap().0 {
                server = Some(next);
            }
        }
    }
    assert!(server.is_none());
}

/// td's client and td's server, each as its callers use it.
#[test]
fn td_speaks_to_itself() {
    let trust = Trust {
        // As a program keeps a private root.
        anchors: Anchors::Certificates(root()),
        now: NOW,
    };
    let name = ServerName::parse("host.example").unwrap();
    let mut out = vec![0; MAX_FLIGHT];
    let entropy = Entropy::fixed(8);
    let (mut client, length) = ClientHandshake::start(
        &name,
        Version::Tls13,
        Alpn::Http1,
        entropy,
        vec![0; 1 << 16],
        &mut out,
    )
    .unwrap();
    let served = serve(fresh(), &out[..length], Alpn::Http2OrHttp1, false);
    let Ok((Progress::More(mut server, _), said)) = served else {
        panic!("no answer");
    };
    let mut ours = None;
    for mut record in records(&said) {
        match client.receive(&mut record, &trust, &mut out).ok().unwrap() {
            peer::Progress::More(next, 0) => client = next,
            peer::Progress::More(..) => panic!("the client spoke early"),
            peer::Progress::Done(established, length) => {
                ours = Some((established, records(&out[..length])));
                break;
            }
        }
    }
    let (ours, last) = ours.unwrap();
    let mut theirs = None;
    for record in last {
        match serve(server, &record, Alpn::Http2OrHttp1, false) {
            Ok((Progress::More(next, _), _)) => server = next,
            Ok((Progress::Done(established, _), _)) => {
                theirs = Some(established);
                break;
            }
            Err((failure, _)) => panic!("{failure}"),
        }
    }
    let mut theirs = theirs.unwrap();
    let mut ours = ours;
    assert_eq!(ours.suite, theirs.suite);
    assert_eq!(ours.protocol, Some(Protocol::Http1));
    assert_eq!(theirs.protocol, Some(Protocol::Http1));
    let mut out = [0; 8 + Connection::ROOM];
    for _ in 0..3 {
        let length = ours.connection.send(b"question", &mut out).unwrap();
        let heard = deliver(&mut theirs.connection, &out[..length]);
        assert_eq!(heard, Ok(Some(b"question".to_vec())));
        let length = theirs.connection.send(b"answer", &mut out).unwrap();
        let heard = deliver(&mut ours.connection, &out[..length]);
        assert_eq!(heard, Ok(Some(b"answer".to_vec())));
    }
    let length = ours.connection.close(&mut out).unwrap();
    let heard = deliver(&mut theirs.connection, &out[..length]);
    assert_eq!(heard, Err(Error::Closed));
}

/// Whatever a client makes of its messages, the server returns, and lets it in
/// only with the certificate that is its own.
#[test]
fn damaged_flights_are_survived() {
    const ROUNDS: usize = rounds(1_000);
    let (mut taken, mut refused) = (0, 0);
    for seed in 0..ROUNDS as u64 {
        let mut mutator = Mutator::new(0x7d50_0000 + 2 * seed);
        let at = mutator.below(3);
        let cut = [1 << 14, 200, 7][mutator.below(3)];
        let (mut client, handshake) = greet(&Hello::new(), true);
        client.damage = Some((at, mutator));
        let messages: Vec<u8> = certified()
            .iter()
            .flat_map(|step| client.message(step))
            .collect();
        let parts = messages.chunks(cut);
        let records: Vec<_> = parts.map(|p| client.seal(Kind::Handshake, p)).collect();
        match feed(handshake, &records, true) {
            Ok(established) => {
                let mut sent = established.peer.certificates().unwrap().unwrap();
                assert_eq!(sent.next().unwrap(), chain()[0]);
                taken += 1;
            }
            Err((error, _)) => {
                assert!(!matches!(error, Error::Buffer | Error::Random));
                refused += 1;
            }
        }
    }
    assert!(taken > 0 && refused > ROUNDS / 2, "{taken} {refused}");
}
