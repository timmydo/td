//! The client against a server that does as it is told, right or wrong.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
#![allow(clippy::type_complexity)] // Tables of closures.
use super::super::client::{room_to_read, ClientHandshake, MAX_FLIGHT};
use super::super::connection::{Connection, Failure};
use super::super::entropy::Entropy;
use super::super::exchange::{Group, KeyShare};
use super::super::message::{Alpn, Protocol, MAX_MESSAGE, MAX_REQUEST};
use super::super::peer;
use super::super::proof::Trust;
use super::super::record::{self, Kind, Opener, Sealer, MAX_CONTENT};
use super::super::schedule::{HandshakeSecrets, Transcript};
use super::super::suite::{Suite, Version};
use super::super::Error;
use super::mint::{self, Cert};
use super::mutate::Mutator;
use super::server::CCS;
use super::sign::{Hash, How, Key};
use super::{chain, deliver, extension, message, open, records, root, rounds, run, seal};
use super::{chain_of, MISUSED, NOW, SESSION, SIGNATURES, SUITE};
use td_x509::{Anchor, Anchors, ServerName};

const VERSION: &[u8] = b"\0\x2b\0\x02\x03\x04";

/// A ServerHello's parts, each free to be wrong.
#[derive(Clone)]
struct Hello {
    legacy: [u8; 2],
    random: [u8; 32],
    session: Vec<u8>,
    suite: u16,
    compression: u8,
    extensions: Vec<Vec<u8>>,
}

impl Hello {
    fn message(&self) -> Vec<u8> {
        let body = [
            &self.legacy[..],
            &self.random,
            &run(1, &self.session),
            &self.suite.to_be_bytes(),
            &[self.compression],
            &run(2, &self.extensions.concat()),
        ]
        .concat();
        message(2, &body)
    }

    fn retry(mut self, extensions: &[Vec<u8>]) -> Self {
        self.random = [
            0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65,
            0xb8, 0x91, 0xc2, 0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2,
            0xc8, 0xa8, 0x33, 0x9c,
        ];
        self.extensions = [&[VERSION.to_vec()], extensions].concat();
        self
    }
}

struct Server {
    suite: Suite,
    group: Group,
    transcript: Transcript,
    session: Vec<u8>,
    share: Vec<u8>,
    sealer: Option<Sealer>,
    opener: Option<Opener>,
    application: Option<(Sealer, Opener)>,
    master: Option<super::super::schedule::Master>,
    /// Damages one message, after letting so many by.
    damage: Option<(usize, Mutator)>,
}

impl Server {
    fn new(suite: Suite, hello: &[u8]) -> Self {
        let mut server = Self {
            suite,
            group: Group::X25519,
            transcript: Transcript::new(),
            session: hello[SESSION..SESSION + 32].to_vec(),
            share: vec![],
            sealer: None,
            opener: None,
            application: None,
            master: None,
            damage: None,
        };
        server.hear(hello);
        server
    }

    /// A client's hello, whose key share is its last extension.
    fn hear(&mut self, hello: &[u8]) {
        assert_eq!(hello[0], 22);
        self.transcript.update(&hello[5..]);
        let length = match self.group {
            Group::X25519 => 32,
            Group::P256 => 65,
            Group::P384 => 97,
        };
        self.share = hello[hello.len() - length..].to_vec();
    }

    fn hello(&self) -> Hello {
        let key = KeyShare::new(self.group, &[0x42; 48]).unwrap();
        let share = [
            &self.group.code().to_be_bytes()[..],
            &run(2, key.public.as_bytes()),
        ]
        .concat();
        Hello {
            legacy: [3, 3],
            random: [7; 32],
            session: self.session.clone(),
            suite: self.suite.code(),
            compression: 0,
            extensions: vec![VERSION.to_vec(), extension(51, &share)],
        }
    }

    fn plain(&mut self, message: &[u8]) -> Vec<u8> {
        self.transcript.update(message);
        let mut out = vec![0; message.len() + 5];
        record::plain(Kind::Handshake, 3, message, &mut out).unwrap();
        out
    }

    fn retry(&mut self, group: Option<Group>, cookie: &[u8]) -> Vec<u8> {
        let mut extensions = vec![];
        if let Some(group) = group {
            self.group = group;
            extensions.push(extension(51, &group.code().to_be_bytes()));
        }
        if !cookie.is_empty() {
            extensions.push(extension(44, &run(2, cookie)));
        }
        let message = self.hello().retry(&extensions).message();
        let transcript = std::mem::replace(&mut self.transcript, Transcript::new());
        self.transcript = transcript.retry(self.suite.hash()).unwrap();
        self.plain(&message)
    }

    fn greet(&mut self) -> Vec<u8> {
        let record = self.plain(&self.hello().message());
        let transcript = std::mem::replace(&mut self.transcript, Transcript::new());
        self.transcript = transcript.choose(self.suite.hash()).unwrap();
        let key = KeyShare::new(self.group, &[0x42; 48]).unwrap();
        let shared = key.agree(&self.share).unwrap();
        let hash = self.transcript.digest().unwrap();
        let secrets = HandshakeSecrets::new(self.suite, shared.as_bytes(), &hash).unwrap();
        self.sealer = Some(Sealer::new(self.suite, secrets.server).unwrap());
        self.opener = Some(Opener::new(self.suite, secrets.client).unwrap());
        self.master = Some(secrets.master);
        record
    }

    fn seal(&mut self, kind: Kind, content: &[u8]) -> Vec<u8> {
        seal(self.sealer.as_mut().unwrap(), kind, content)
    }

    /// The step's message, in the transcript.
    fn message(&mut self, step: &Step) -> Vec<u8> {
        let transcript = self.transcript.digest().unwrap();
        let mut message = match step {
            Step::Extensions(extensions) => message(8, &run(2, &extensions.concat())),
            Step::Request(body) => message(13, body),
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
                let signed = [
                    &[b' '; 64][..],
                    format!("TLS 1.3, {side} CertificateVerify\0").as_bytes(),
                    transcript.as_bytes(),
                ]
                .concat();
                let signature = key.sign(*how, &signed);
                let body = [&scheme.to_be_bytes()[..], &run(2, &signature)].concat();
                message(15, &body)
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
        if matches!(step, Step::Finished(_)) {
            let hash = self.transcript.digest().unwrap();
            let secrets = self.master.as_ref().unwrap().application(&hash).unwrap();
            self.application = Some((
                Sealer::new(self.suite, secrets.server).unwrap(),
                Opener::new(self.suite, secrets.client).unwrap(),
            ));
        }
        message
    }
}

#[derive(Clone)]
enum Step {
    Extensions(Vec<Vec<u8>>),
    Request(Vec<u8>),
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
    side: "server",
};
const P256_SHA256: How = How::Ecdsa(Hash::Sha256);
const FINISHED: Step = Step::Finished(|_| {});

fn flight() -> Vec<Step> {
    vec![
        Step::Extensions(vec![]),
        Step::Certificate(chain()),
        VERIFY,
        FINISHED,
    ]
}

type Handshake = ClientHandshake<Vec<u8>>;
type Progress = peer::Progress<Handshake, Vec<u8>>;
type Established = peer::Established<Vec<u8>>;
type Outcome = Result<(Established, Vec<u8>), Error>;

fn start(alpn: Alpn) -> (Handshake, Vec<u8>) {
    start_from(Version::Tls13, alpn)
}

fn start_from(oldest: Version, alpn: Alpn) -> (Handshake, Vec<u8>) {
    let mut out = vec![0; MAX_FLIGHT];
    let name = ServerName::parse("host.example").unwrap();
    let (handshake, length) = ClientHandshake::start(
        &name,
        oldest,
        alpn,
        Entropy::fixed(3),
        vec![0; 1 << 16],
        &mut out,
    )
    .unwrap();
    out.truncate(length);
    (handshake, out)
}

/// Lend the handshake one record, as a caller with one trusted root.
fn receive(handshake: Handshake, record: &[u8]) -> Result<(Progress, Vec<u8>), Failure> {
    let root = root();
    let anchors = [Anchor::from_certificate(root).unwrap()];
    let trust = Trust {
        anchors: Anchors::Listed(&anchors),
        now: NOW,
    };
    let mut out = vec![0; MAX_FLIGHT];
    let mut record = record.to_vec();
    let progress = handshake.receive(&mut record, &trust, &mut out)?;
    let (Progress::More(_, written) | Progress::Done(_, written)) = &progress;
    out.truncate(*written);
    Ok((progress, out))
}

fn more(handshake: Handshake, record: &[u8]) -> Result<(Handshake, Vec<u8>), Error> {
    match receive(handshake, record).map_err(|failure| failure.error)? {
        (Progress::More(handshake, _), out) => Ok((handshake, out)),
        (Progress::Done(..), _) => panic!("the handshake is over early"),
    }
}

/// Feed records until one ends it, for better or worse.
fn feed(mut handshake: Handshake, records: &[Vec<u8>]) -> Outcome {
    for (at, record) in records.iter().enumerate() {
        match receive(handshake, record).map_err(|failure| failure.error)? {
            (Progress::More(next, _), out) => {
                assert!(out.is_empty());
                handshake = next;
            }
            (Progress::Done(established, _), out) => {
                assert_eq!(at + 1, records.len(), "it ended early");
                return Ok((established, out));
            }
        }
    }
    // The server has said all it will.
    Err(Error::Closed)
}

/// A whole handshake in which the server takes these steps, a record each.
fn play(steps: &[Step]) -> (Server, Outcome) {
    play_offering(Alpn::None, steps)
}

fn play_offering(alpn: Alpn, steps: &[Step]) -> (Server, Outcome) {
    let (handshake, hello) = start(alpn);
    let mut server = Server::new(SUITE, &hello);
    let mut records = vec![server.greet()];
    for step in steps {
        let message = server.message(step);
        records.push(server.seal(Kind::Handshake, &message));
    }
    let outcome = feed(handshake, &records);
    (server, outcome)
}

fn error(steps: &[Step]) -> Error {
    match play(steps).1 {
        Ok(_) => panic!("the handshake was completed"),
        Err(error) => error,
    }
}

/// The server's half of the end: the client's flight is what it should be.
fn check_flight(server: &mut Server, flight: &[u8], compatible: bool, asked: bool) {
    let mut flight = records(flight).into_iter();
    if !compatible {
        assert_eq!(flight.next().unwrap(), [20, 3, 3, 0, 1, 1]);
    }
    let opener = server.opener.as_mut().unwrap();
    if asked {
        let (kind, message) = open(opener, &flight.next().unwrap());
        assert_eq!(
            (kind, &message[..]),
            (Kind::Handshake, &b"\x0b\0\0\x04\0\0\0\0"[..])
        );
        server.transcript.update(&message);
    }
    let (kind, message) = open(opener, &flight.next().unwrap());
    let expected = opener
        .finished(&server.transcript.digest().unwrap())
        .unwrap();
    assert_eq!(kind, Kind::Handshake);
    assert_eq!(message[..4], [20, 0, 0, expected.as_bytes().len() as u8]);
    assert_eq!(&message[4..], expected.as_bytes());
    assert!(flight.next().is_none());
}

#[test]
fn every_suite_and_group_completes() {
    for oldest in [Version::Tls13, Version::Tls12] {
        every_suite_and_group_completes_from(oldest);
    }
}

fn every_suite_and_group_completes_from(oldest: Version) {
    for suite in Suite::ALL {
        for (group, cookie) in [
            (None, &b""[..]),
            (None, b"cookie"),
            (Some(Group::P256), b""),
            (Some(Group::P384), &[9; 1024]),
        ] {
            let (mut handshake, hello) = start_from(oldest, Alpn::Http2OrHttp1);
            let mut server = Server::new(*suite, &hello);
            let retried = group.is_some() || !cookie.is_empty();
            if retried {
                let retry = server.retry(group, cookie);
                let (next, out) = more(handshake, &retry).unwrap();
                handshake = next;
                let [compatible, hello] = &records(&out)[..] else {
                    panic!("not two records");
                };
                assert_eq!(compatible, &[20, 3, 3, 0, 1, 1]);
                assert_eq!(hello[..3], [22, 3, 3]);
                let sent = |bytes: &[u8]| hello.windows(bytes.len()).any(|w| w == bytes);
                assert!(cookie.is_empty() || sent(&extension(44, &run(2, cookie))));
                server.hear(hello);
                // A new share for a new group, and otherwise the same.
                let secret = if group.is_some() { 5 } else { 4 };
                let own = KeyShare::new(server.group, &[secret; 48]).unwrap();
                assert_eq!(server.share, own.public.as_bytes());
            }
            let greeting = server.greet();
            // Everything but the hello in one record.
            let alpn = extension(16, &run(2, &run(1, b"h2")));
            let mut steps = flight();
            steps[0] = Step::Extensions(vec![alpn, extension(0, &[])]);
            let request = [run(1, &[]), run(2, &extension(13, &run(2, &[4, 3])))].concat();
            steps.insert(1, Step::Request(request));
            let messages: Vec<u8> = steps.iter().flat_map(|step| server.message(step)).collect();
            let sealed = server.seal(Kind::Handshake, &messages);
            let (established, out) = feed(handshake, &[greeting, sealed]).ok().unwrap();
            assert_eq!(established.suite, *suite);
            assert_eq!(established.protocol, Some(Protocol::Http2));
            let certificates = established.peer.certificates().unwrap().unwrap();
            assert!(certificates.eq(chain().iter().map(Vec::as_slice)));
            check_flight(&mut server, &out, retried, true);
        }
    }
}

#[test]
fn messages_come_in_one_order() {
    let (mut server, outcome) = play(&flight());
    let (_, out) = outcome.ok().unwrap();
    check_flight(&mut server, &out, false, false);
    let whole = flight();
    for at in 0..whole.len() {
        let mut skipped = whole.clone();
        skipped.remove(at);
        let expected = match at {
            // Nothing follows for the client to refuse.
            3 => Error::Closed,
            _ => Error::Unexpected,
        };
        assert_eq!(error(&skipped), expected, "without {at}");
        for other in at + 1..whole.len() {
            let mut swapped = whole.clone();
            swapped.swap(at, other);
            assert_eq!(error(&swapped), Error::Unexpected, "{at} {other}");
        }
        if at < 3 {
            let mut twice = whole.clone();
            twice.insert(at, whole[at].clone());
            assert_eq!(error(&twice), Error::Unexpected, "{at} twice");
        }
    }
    // Every other type of message, at every place.
    for at in 0..=3 {
        for kind in [0, 1, 2, 3, 4, 5, 12, 14, 16, 21, 22, 24, 254, 255] {
            let mut steps = whole.clone();
            steps.insert(at, Step::Raw(message(kind, &[0])));
            assert_eq!(error(&steps), Error::Unexpected, "{kind} at {at}");
        }
    }
    let algorithms = extension(13, &run(2, &[4, 3]));
    let request = Step::Request([run(1, &[]), run(2, &algorithms)].concat());
    let mut twice = whole;
    twice.splice(1..1, [request.clone(), request]);
    assert_eq!(error(&twice), Error::Unexpected);
}

#[test]
fn the_server_is_authenticated() {
    let with = |at: usize, step: Step| {
        let mut steps = flight();
        steps[at] = step;
        error(&steps)
    };
    let verify = |key, scheme, side| {
        let (key, how) = (Key::Mint(key), P256_SHA256);
        with(
            2,
            Step::Verify {
                key,
                how,
                scheme,
                side,
            },
        )
    };
    assert_eq!(verify(8, 0x0403, "server"), Error::Signature);
    assert_eq!(verify(1, 0x0403, "client"), Error::Signature);
    // Another curve's, RSA's, PKCS#1's, SHA-1's and an unknown scheme.
    for scheme in [0x0503, 0x0804, 0x0401, 0x0203, 0xfefe] {
        assert_eq!(verify(1, scheme, "server"), Error::Illegal);
    }
    use td_x509::X509Error as X;
    let leaf = |leaf: Cert| with(1, Step::Certificate(vec![leaf.der(), chain().remove(1)]));
    let named = |name| Cert {
        extensions: vec![mint::alternative_names(&[mint::dns(name)])],
        ..Cert::leaf("middle", 8)
    };
    assert_eq!(leaf(named("other.example")), Error::Certificate(X::Name));
    let forged = Cert {
        signer: 7,
        ..Cert::leaf("middle", 8)
    };
    assert_eq!(leaf(forged), Error::Certificate(X::Signature));
    let client = Cert::leaf("middle", 8).with(mint::extended_usage(&[2]));
    assert_eq!(leaf(client), Error::Certificate(X::Usage));
    let lone = vec![chain().remove(0)];
    assert_eq!(
        with(1, Step::Certificate(lone)),
        Error::Certificate(X::Untrusted)
    );
    assert_eq!(with(1, Step::Certificate(vec![])), Error::Decode);
    assert_eq!(with(1, Step::Certificate(vec![vec![]])), Error::Decode);
    // A stapled response nobody asked for.
    let entry = [run(3, &chain()[0]), run(2, &extension(5, &[1]))].concat();
    let stapled = message(11, &[run(1, &[]), run(3, &entry)].concat());
    assert_eq!(with(1, Step::Raw(stapled)), Error::Extension);
}

/// Every kind of key and signature, in a whole handshake.
#[test]
pub(super) fn every_signature_kind_authenticates_the_server() {
    let steps = |key, how, scheme| {
        let side = "server";
        let mut steps = flight();
        steps[1] = Step::Certificate(chain_of(key));
        steps[2] = Step::Verify {
            key,
            how,
            scheme,
            side,
        };
        steps
    };
    for &(key, how, scheme) in SIGNATURES {
        let (mut server, outcome) = play(&steps(key, how, scheme));
        let (_, out) = outcome.ok().unwrap();
        check_flight(&mut server, &out, false, false);
    }
    for &(key, how, scheme, expected) in MISUSED {
        let error = error(&steps(key, how, scheme));
        assert_eq!(error, expected, "{key:?} {how:?} {scheme:04x}");
    }
}

/// As many certificates as are looked at, each but the last the next's.
#[test]
pub(super) fn the_longest_path_authenticates_the_server() {
    let name = |key: u8| match key {
        9 => "root".to_string(),
        key => format!("a{key}"),
    };
    let mut path = vec![Cert::leaf("a2", 2).der()];
    path.extend((2..9).map(|key| {
        let (own, issuer) = (name(key), name(key + 1));
        Cert::authority(&own, key, &issuer, key + 1).der()
    }));
    assert_eq!(path.len(), td_x509::MAX_CERTIFICATES);
    let mut steps = flight();
    steps[1] = Step::Certificate(path);
    assert!(play(&steps).1.is_ok());
}

/// The name the client was started with is the one the leaf must have.
#[test]
fn a_server_of_another_name_is_refused() {
    for (host, expected) in [
        ("HOST.example.", Ok(())),
        (
            "other.example",
            Err(Error::Certificate(td_x509::X509Error::Name)),
        ),
        (
            "192.0.2.7",
            Err(Error::Certificate(td_x509::X509Error::Name)),
        ),
    ] {
        let mut out = vec![0; MAX_FLIGHT];
        let name = ServerName::parse(host).unwrap();
        let (handshake, length) = ClientHandshake::start(
            &name,
            Version::Tls13,
            Alpn::None,
            Entropy::fixed(3),
            vec![0; 1 << 16],
            &mut out,
        )
        .unwrap();
        let mut server = Server::new(SUITE, &out[..length]);
        let mut all = vec![server.greet()];
        for step in flight() {
            let message = server.message(&step);
            all.push(server.seal(Kind::Handshake, &message));
        }
        assert_eq!(feed(handshake, &all).map(|_| ()), expected, "{host}");
    }
}

#[test]
fn a_certificate_request_names_its_algorithms_and_no_context() {
    let algorithms = extension(13, &run(2, &[4, 3]));
    for (context, extensions, refused) in [
        (&b""[..], vec![algorithms.clone()], None),
        // One it does not know is let by, as RFC 8446 4.3.2 has it.
        (b"", vec![algorithms.clone(), extension(99, &[])], None),
        (b"", vec![], Some(Error::Missing)),
        (b"", vec![extension(99, &[])], Some(Error::Missing)),
        (b"x", vec![algorithms.clone()], Some(Error::Illegal)),
        // No list, an empty one, half a code, and something after it.
        (b"", vec![extension(13, &[])], Some(Error::Decode)),
        (b"", vec![extension(13, &[0, 0])], Some(Error::Decode)),
        (b"", vec![extension(13, &[0, 1, 4])], Some(Error::Decode)),
        (
            b"",
            vec![extension(13, &[0, 2, 4, 3, 0])],
            Some(Error::Decode),
        ),
    ] {
        let mut steps = flight();
        let body = [run(1, context), run(2, &extensions.concat())].concat();
        steps.insert(1, Step::Request(body));
        assert_eq!(play(&steps).1.err(), refused);
    }
}

/// The longest message but a Certificate, in the least storage a caller is told
/// to lend for a short chain.
#[test]
fn storage_is_for_every_message() {
    let judge = |room, length| {
        let mut out = vec![0; MAX_FLIGHT];
        let name = ServerName::parse("host.example").unwrap();
        let (entropy, storage) = (Entropy::fixed(3), vec![0; room]);
        let started = ClientHandshake::start(
            &name,
            Version::Tls13,
            Alpn::None,
            entropy,
            storage,
            &mut out,
        );
        let (handshake, written) = started.unwrap();
        let mut server = Server::new(SUITE, &out[..written]);
        let mut records = vec![server.greet()];
        let known = extension(13, &run(2, &[4, 3]));
        let filling = extension(0x2a2a, &vec![0; length - known.len() - 7]);
        let body = [run(1, &[]), run(2, &[known, filling].concat())].concat();
        assert_eq!(body.len(), length);
        let mut steps = flight();
        steps.insert(1, Step::Request(body));
        let messages: Vec<u8> = steps.iter().flat_map(|step| server.message(step)).collect();
        for part in messages.chunks(1 << 14) {
            records.push(server.seal(Kind::Handshake, part));
        }
        feed(handshake, &records).err()
    };
    let room = room_to_read(chain().concat().len(), Version::Tls13);
    assert_eq!(judge(room, MAX_MESSAGE), None);
    assert_eq!(judge(room - 1, MAX_MESSAGE), Some(Error::Limit));
    // A request may have more, if as much is lent.
    let room = room_to_read(1 << 16, Version::Tls13);
    assert_eq!(judge(room, MAX_REQUEST), None);
    assert_eq!(judge(1 << 18, MAX_REQUEST + 1), Some(Error::Limit));
}

/// In every message that has extensions, the known and the unknown alike; and
/// none has more than any peer would send.
#[test]
fn no_message_repeats_an_extension() {
    use super::super::message::*;
    let (_, hello) = start(Alpn::None);
    let server = Server::new(SUITE, &hello);
    let session: [u8; 32] = server.session.clone().try_into().unwrap();
    type Parser<'p> = &'p dyn Fn(&[Vec<u8>]) -> Result<(), Error>;
    let greeting = server.hello();
    let hello = |extensions: &[Vec<u8>]| {
        let mut hello = greeting.clone();
        hello.extensions = extensions.to_vec();
        ServerHello::parse(&hello.message()[4..], &session).map(|_| ())
    };
    let retry = |extensions: &[Vec<u8>]| {
        let mut hello = greeting.clone().retry(&[]);
        hello.extensions = extensions.to_vec();
        ServerHello::parse(&hello.message()[4..], &session).map(|_| ())
    };
    let encrypted = |extensions: &[Vec<u8>]| {
        let body = run(2, &extensions.concat());
        encrypted_extensions(&body, true, Alpn::Http1).map(|_| ())
    };
    let request = |extensions: &[Vec<u8>]| {
        let body = [run(1, &[]), run(2, &extensions.concat())].concat();
        certificate_request(&body)
    };
    let share = extension(51, &[0, 23]);
    let cookie = extension(44, &run(2, b"a cookie"));
    let http1 = extension(16, &run(2, &run(1, b"http/1.1")));
    let algorithms = extension(13, &run(2, &[4, 3]));
    let messages: [(Parser<'_>, Vec<Vec<u8>>); 4] = [
        (&hello, greeting.extensions.clone()),
        (&retry, vec![VERSION.to_vec(), share, cookie]),
        (
            &encrypted,
            vec![extension(0, &[]), extension(10, &[0, 2, 0, 29]), http1],
        ),
        (
            &request,
            vec![algorithms, extension(47, &[0, 0]), extension(99, &[])],
        ),
    ];
    for (at, (parse, whole)) in messages.iter().enumerate() {
        assert_eq!(parse(whole), Ok(()), "{at}");
        for one in whole {
            let twice = [&whole[..], std::slice::from_ref(one)].concat();
            assert_eq!(parse(&twice), Err(Error::Illegal), "{at} {one:x?}");
        }
    }
    let foreign =
        |count: u16| -> Vec<_> { (100..100 + count).map(|n| extension(n, &[])).collect() };
    let algorithms = extension(13, &run(2, &[4, 3]));
    let with = |count| request(&[&[algorithms.clone()][..], &foreign(count)].concat());
    assert_eq!((with(63), with(64)), (Ok(()), Err(Error::Limit)));
}

#[test]
fn a_finished_is_exact() {
    let with = |tweak| {
        let mut steps = flight();
        steps[3] = Step::Finished(tweak);
        error(&steps)
    };
    assert_eq!(with(|body| body[0] ^= 1), Error::Finished);
    assert_eq!(with(|body| body[31] ^= 0x80), Error::Finished);
    assert_eq!(with(|body| body.truncate(31)), Error::Decode);
    assert_eq!(with(|body| body.clear()), Error::Decode);
    assert_eq!(with(|body| body.push(0)), Error::Decode);
    assert_eq!(with(|body| body.resize(1029, 0)), Error::Decode);
}

#[test]
fn nothing_shares_a_record_with_a_change_of_keys() {
    let (handshake, hello) = start(Alpn::None);
    let mut server = Server::new(SUITE, &hello);
    let mut greeting = server.hello().message();
    greeting.extend(message(8, &[0, 0]));
    let record = server.plain(&greeting);
    assert_eq!(more(handshake, &record).map(|_| ()), Err(Error::Unexpected));

    let (handshake, hello) = start(Alpn::None);
    let mut server = Server::new(SUITE, &hello);
    let greeting = server.greet();
    let mut messages: Vec<u8> = flight().iter().flat_map(|s| server.message(s)).collect();
    messages.extend(message(4, &[0; 9]));
    let sealed = server.seal(Kind::Handshake, &messages);
    let outcome = feed(handshake, &[greeting, sealed]);
    assert_eq!(outcome.map(|_| ()), Err(Error::Unexpected));
}

#[test]
fn encrypted_extensions_answer_only_the_offer() {
    let judge = |alpn, extensions: &[Vec<u8>]| {
        let mut steps = flight();
        steps[0] = Step::Extensions(extensions.to_vec());
        let (_, outcome) = play_offering(alpn, &steps);
        outcome.map(|(established, _)| established.protocol)
    };
    let alpn = |names: &[&[u8]]| {
        let names: Vec<u8> = names.iter().flat_map(|name| run(1, name)).collect();
        extension(16, &run(2, &names))
    };
    let both = Alpn::Http2OrHttp1;
    assert_eq!(judge(both, &[]), Ok(None));
    assert_eq!(judge(both, &[alpn(&[b"h2"])]), Ok(Some(Protocol::Http2)));
    let http1 = || alpn(&[b"http/1.1"]);
    assert_eq!(judge(both, &[http1()]), Ok(Some(Protocol::Http1)));
    // A list of groups is read and let by, whatever they are.
    let groups = |list: &[u8]| judge(both, &[extension(10, list)]);
    assert_eq!(groups(&[0, 4, 0, 29, 0x4a, 0x4a]), Ok(None));
    for list in [
        &[][..],
        &[0, 0],
        &[0, 1, 0],
        &[0, 2, 0, 29, 0],
        &[0, 3, 0, 29],
    ] {
        assert_eq!(groups(list), Err(Error::Decode), "{list:x?}");
    }
    for (offer, extensions, refused) in [
        (Alpn::None, vec![http1()], Error::Extension),
        (Alpn::Http1, vec![alpn(&[b"h2"])], Error::Illegal),
        (both, vec![alpn(&[b"h3"])], Error::Illegal),
        (both, vec![alpn(&[b"h2", b"http/1.1"])], Error::Decode),
        (both, vec![alpn(&[])], Error::Decode),
        (both, vec![http1(), http1()], Error::Illegal),
        (both, vec![extension(0, b"\0")], Error::Decode),
        (both, vec![VERSION.to_vec()], Error::Illegal),
        (both, vec![extension(42, &[])], Error::Extension),
        (both, vec![vec![0, 16, 0]], Error::Decode),
    ] {
        assert_eq!(judge(offer, &extensions), Err(refused), "{extensions:x?}");
    }
}

#[test]
fn server_hellos() {
    let answer = |tweak: &dyn Fn(&mut Hello)| {
        let (handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let mut hello = server.hello();
        tweak(&mut hello);
        let record = server.plain(&hello.message());
        more(handshake, &record).map(|_| ())
    };
    let share =
        |group: u16, key: &[u8]| extension(51, &[&group.to_be_bytes()[..], &run(2, key)].concat());
    assert_eq!(answer(&|_| {}), Ok(()));
    let cases: &[(&dyn Fn(&mut Hello), Error)] = &[
        // TLS 1.2 or older, with and without extensions.
        (&|h| h.extensions.clear(), Error::Version),
        (&|h| h.extensions = vec![extension(23, &[])], Error::Version),
        (&|h| h.extensions[0][5] = 3, Error::Illegal),
        (&|h| h.legacy = [3, 1], Error::Illegal),
        (&|h| h.session[31] ^= 1, Error::Illegal),
        (&|h| h.session.clear(), Error::Illegal),
        (&|h| h.compression = 1, Error::Illegal),
        // A TLS 1.2 suite, and one of 1.3 that was not offered.
        (&|h| h.suite = 0xc02f, Error::Illegal),
        (&|h| h.suite = 0x1304, Error::Illegal),
        (&|h| h.extensions.push(extension(42, &[])), Error::Illegal),
        (&|h| h.extensions.push(extension(44, &[])), Error::Illegal),
        (&|h| h.extensions.push(VERSION.to_vec()), Error::Illegal),
        (&|h| h.extensions.truncate(1), Error::Missing),
        // Groups offered and not, without a share having been sent.
        (&|h| h.extensions[1] = share(23, &[4; 65]), Error::Illegal),
        (&|h| h.extensions[1] = share(23, &[9; 32]), Error::Illegal),
        (&|h| h.extensions[1] = share(25, &[4; 133]), Error::Illegal),
        (&|h| h.extensions[1] = share(29, &[1; 31]), Error::Illegal),
        (&|h| h.extensions[1] = share(29, &[0; 32]), Error::Illegal),
        (&|h| h.extensions[1] = share(29, &[]), Error::Decode),
        (&|h| h.extensions[1].push(0), Error::Decode),
    ];
    for (at, (tweak, refused)) in cases.iter().enumerate() {
        assert_eq!(answer(tweak), Err(*refused), "case {at}");
    }
}

#[test]
fn one_retry_that_changes_something() {
    let group = |group: Group| extension(51, &group.code().to_be_bytes());
    let cookie = |bytes: &[u8]| extension(44, &run(2, bytes));
    let retry = |extensions: &[Vec<u8>]| {
        let (handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let message = server.hello().retry(extensions).message();
        let record = server.plain(&message);
        more(handshake, &record).map(|_| ())
    };
    assert_eq!(retry(&[group(Group::P256)]), Ok(()));
    // Without its version it is not one of an older version.
    let (handshake, hello) = start(Alpn::None);
    let mut server = Server::new(SUITE, &hello);
    let mut unversioned = server.hello().retry(&[group(Group::P256)]);
    unversioned.extensions.remove(0);
    let record = server.plain(&unversioned.message());
    let refused = more(handshake, &record).map(|_| ());
    assert_eq!(refused, Err(Error::Missing));
    for (extensions, refused) in [
        (vec![], Error::Illegal),
        (vec![group(Group::X25519)], Error::Illegal),
        (vec![extension(51, &[0, 25])], Error::Illegal),
        (vec![extension(51, &[0, 23, 0])], Error::Decode),
        (vec![cookie(b"")], Error::Decode),
        (vec![cookie(&[1; 1025])], Error::Limit),
        (vec![cookie(b"a"), cookie(b"b")], Error::Illegal),
        (vec![cookie(b"a"), extension(10, &[])], Error::Illegal),
    ] {
        assert_eq!(retry(&extensions), Err(refused), "{extensions:x?}");
    }

    let retried = || {
        let (handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let record = server.retry(Some(Group::P256), b"");
        let (handshake, out) = more(handshake, &record).unwrap();
        server.hear(&records(&out)[1]);
        (handshake, server)
    };
    let (handshake, mut server) = retried();
    let again = server.hello().retry(&[group(Group::P384)]).message();
    let record = server.plain(&again);
    assert_eq!(more(handshake, &record).map(|_| ()), Err(Error::Unexpected));
    // A hello of another suite, of the same hash, and for the first share.
    for tweak in [
        (|hello| hello.suite = Suite::Aes128GcmSha256.code()) as fn(&mut Hello),
        |hello| {
            let share = [&[0, 29, 0, 32], &[9; 32][..]].concat();
            hello.extensions[1] = extension(51, &share);
        },
    ] {
        let (handshake, mut server) = retried();
        let mut hello = server.hello();
        tweak(&mut hello);
        let record = server.plain(&hello.message());
        assert_eq!(more(handshake, &record).map(|_| ()), Err(Error::Illegal));
    }
}

/// Nothing changed in the clear goes unnoticed, though only the Finished
/// sees some of it.
#[test]
fn a_changed_server_hello_never_completes() {
    let (_, hello) = start(Alpn::None);
    let mut server = Server::new(SUITE, &hello);
    let greeting = server.greet();
    let mut rest = vec![];
    for step in flight() {
        let message = server.message(&step);
        rest.push(server.seal(Kind::Handshake, &message));
    }
    for at in 0..greeting.len() {
        for change in [1, 0x80, 0xff] {
            let mut records = vec![greeting.clone()];
            records[0][at] ^= change;
            records.extend(rest.iter().cloned());
            let outcome = feed(start(Alpn::None).0, &records);
            // The record's minor version is no part of the protocol.
            assert_eq!(outcome.is_ok(), at == 2, "{at}");
        }
    }
}

#[test]
fn other_records_during_the_handshake() {
    let ccs = vec![20, 3, 3, 0, 1, 1];
    let after = |sealed: bool, records_sent: &dyn Fn(&mut Server) -> Vec<Vec<u8>>| {
        let (handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let mut all = if sealed { vec![server.greet()] } else { vec![] };
        all.extend(records_sent(&mut server));
        feed(handshake, &all).map(|_| ())
    };
    let plain = |record: &[u8]| after(false, &|_| vec![record.to_vec()]);
    let sealed = |kind, content: &[u8]| after(true, &|server| vec![server.seal(kind, content)]);
    // The peer's own end is reported, and nothing else is let through.
    assert_eq!(plain(&[21, 3, 3, 0, 2, 2, 40]), Err(Error::Alert(40)));
    assert_eq!(sealed(Kind::Alert, &[2, 80]), Err(Error::Alert(80)));
    assert_eq!(sealed(Kind::Alert, &[1, 0]), Err(Error::Closed));
    assert_eq!(sealed(Kind::Alert, &[1]), Err(Error::Decode));
    assert_eq!(sealed(Kind::Alert, &[]), Err(Error::Unexpected));
    assert_eq!(plain(&[21, 3, 3, 0, 0]), Err(Error::Unexpected));
    assert_eq!(plain(&[23, 3, 3, 0, 1, 0]), Err(Error::Unexpected));
    assert_eq!(plain(&[20, 3, 3, 0, 1, 2]), Err(Error::Unexpected));
    assert_eq!(plain(&[22, 3, 3, 0, 0]), Err(Error::Unexpected));
    // `frame` lets by what sealing adds, which nothing in the clear may have.
    for kind in [21, 22] {
        let long = |length: u16| {
            let [high, low] = length.to_be_bytes();
            let head = [kind, 3, 3, high, low];
            plain(&[&head[..], &vec![0; length.into()]].concat())
        };
        assert_ne!(long(1 << 14), Err(Error::Overflow));
        assert_eq!(long((1 << 14) + 1), Err(Error::Overflow));
    }
    assert_eq!(sealed(Kind::Application, b"early"), Err(Error::Unexpected));
    assert_eq!(sealed(Kind::Handshake, b""), Err(Error::Unexpected));
    let clear = [22, 3, 3, 0, 6, 8, 0, 0, 2, 0, 0];
    let unprotected = after(true, &|_| vec![clear.to_vec()]);
    assert_eq!(unprotected, Err(Error::Unexpected));
    let alert = after(true, &|_| vec![vec![21, 3, 3, 0, 2, 2, 40]]);
    assert_eq!(alert, Err(Error::Unexpected));

    // The compatibility record may come, but not without end nor inside a
    // message, whose parts are otherwise as the server cuts them.
    let several = |count, at, inside: bool| {
        let (handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let mut all = vec![server.greet()];
        for step in flight() {
            let message = server.message(&step);
            for (at, part) in message.chunks(3).enumerate() {
                if inside && at == 1 {
                    all.push(ccs.clone());
                }
                all.push(server.seal(Kind::Handshake, part));
            }
        }
        all.splice(at..at, std::iter::repeat_n(ccs.clone(), count));
        feed(handshake, &all).map(|_| ())
    };
    assert_eq!(several(0, 1, false), Ok(()));
    // Before the ServerHello too, once the client has said hello (RFC 8446 5).
    for at in [0, 1] {
        assert_eq!(several(32, at, false), Ok(()));
        assert_eq!(several(33, at, false), Err(Error::Limit));
    }
    assert_eq!(several(0, 1, true), Err(Error::Unexpected));
}

#[test]
fn an_error_is_told_under_the_keys_in_force() {
    let (handshake, _) = start(Alpn::None);
    let root = [];
    let trust = Trust {
        anchors: Anchors::Listed(&root),
        now: NOW,
    };
    let mut out = vec![0; MAX_FLIGHT];
    let mut bad = [22, 3, 3, 0, 4, 11, 0, 0, 0];
    let failure = handshake.receive(&mut bad, &trust, &mut out).err().unwrap();
    assert_eq!(failure.error, Error::Unexpected);
    assert_eq!(out[..failure.written], [21, 3, 3, 0, 2, 2, 10]);

    // The ChangeCipherSpec goes before the first record under them, once.
    for retried in [false, true] {
        let (mut handshake, hello) = start(Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        if retried {
            let retry = server.retry(Some(Group::P256), &[]);
            let (next, answer) = more(handshake, &retry).unwrap();
            assert_eq!(answer[..CCS.len()], *CCS);
            server.hear(&answer[CCS.len()..]);
            handshake = next;
        }
        let (handshake, _) = more(handshake, &server.greet()).unwrap();
        let message = server.message(&FINISHED);
        let mut record = server.seal(Kind::Handshake, &message);
        let failure = handshake
            .receive(&mut record, &trust, &mut out)
            .err()
            .unwrap();
        let mut told = &out[..failure.written];
        if !retried {
            told = told.strip_prefix(CCS).unwrap();
        }
        let told = open(server.opener.as_mut().unwrap(), told);
        assert_eq!(told, (Kind::Alert, vec![2, 10]));
    }

    let (handshake, _) = start(Alpn::None);
    let failure = receive(handshake, &[21, 3, 3, 0, 2, 2, 40]).err().unwrap();
    assert_eq!(failure.written, 0);
}

/// `frame` has no alert to give, so what it refuses is lent all the same.
#[test]
fn a_header_refused_is_answered() {
    for (header, error, code) in [
        (&b"H"[..], Error::Unexpected, 10),
        (b"HTTP/1.1", Error::Unexpected, 10),
        (&[22, 2, 0, 0, 9], Error::Version, 70),
        (&[22, 3, 3, 0x41, 1], Error::Overflow, 22),
        (&[23, 3, 3, 0x41, 1], Error::Overflow, 22),
    ] {
        assert_eq!(record::frame(header), Err(error));
        let mut out = vec![0; MAX_FLIGHT];
        let trust = Trust {
            anchors: Anchors::Listed(&[]),
            now: NOW,
        };
        let (handshake, _) = start(Alpn::None);
        let failure = handshake.receive(&mut header.to_vec(), &trust, &mut out);
        let failure = failure.err().unwrap();
        assert_eq!(failure.error, error);
        assert_eq!(out[..failure.written], [21, 3, 3, 0, 2, 2, code]);

        let (mut connection, _, mut opener) = connected();
        let mut record = header.to_vec();
        let failure = connection.receive(&mut record, &mut out).unwrap_err();
        assert_eq!(failure.error, error);
        let told = open(&mut opener, &out[..failure.written]);
        assert_eq!(told, (Kind::Alert, vec![2, code]));
    }
}

#[test]
fn storage_bounds_the_certificates() {
    let judge = |storage: usize| {
        let mut out = vec![0; MAX_FLIGHT];
        let name = ServerName::parse("host.example").unwrap();
        let start = ClientHandshake::start(
            &name,
            Version::Tls13,
            Alpn::None,
            Entropy::fixed(3),
            vec![0; storage],
            &mut out,
        );
        let (handshake, length) = start.unwrap();
        let mut server = Server::new(SUITE, &out[..length]);
        let mut all = vec![server.greet()];
        for step in flight() {
            let message = server.message(&step);
            all.push(server.seal(Kind::Handshake, &message));
        }
        feed(handshake, &all).map(|_| ())
    };
    // The certificates and, behind them, the longest CertificateVerify of a
    // P-256 key.
    let certificates: usize = chain().iter().map(|der| der.len() + 5).sum::<usize>() + 8;
    assert_eq!(judge(certificates + 4 + 4 + 72), Ok(()));
    assert_eq!(judge(certificates + 40), Err(Error::Limit));
    assert_eq!(judge(certificates - 1), Err(Error::Limit));
}

/// The established connection and the server's keys for it.
fn connected() -> (Connection, Sealer, Opener) {
    let (server, outcome) = play(&flight());
    let (sealer, opener) = server.application.unwrap();
    (outcome.ok().unwrap().0.connection, sealer, opener)
}

fn sent(connection: &mut Connection, data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![0; data.len() + Connection::ROOM];
    let length = connection.send(data, &mut out).unwrap();
    records(&out[..length])
}

const TICKET: u8 = 4;
const KEY_UPDATE: u8 = 24;

#[test]
fn data_goes_both_ways_and_keys_change() {
    let (mut connection, mut sealer, mut opener) = connected();
    let long = vec![5; MAX_CONTENT];
    for data in [&b"one"[..], &long] {
        let record = seal(&mut sealer, Kind::Application, data);
        assert_eq!(deliver(&mut connection, &record), Ok(Some(data.to_vec())));
        let [record] = &sent(&mut connection, data)[..] else {
            panic!("not one record");
        };
        let whole = (Kind::Application, data.to_vec());
        assert_eq!(open(&mut opener, record), whole);
    }
    // Two updates are asked for, and one made in answer.
    for _ in 0..2 {
        let record = seal(&mut sealer, Kind::Handshake, &message(KEY_UPDATE, &[1]));
        sealer.update().unwrap();
        assert_eq!(deliver(&mut connection, &record), Ok(None));
    }
    let record = seal(&mut sealer, Kind::Application, b"next");
    assert_eq!(
        deliver(&mut connection, &record),
        Ok(Some(b"next".to_vec()))
    );
    let [update, record] = &sent(&mut connection, b"after")[..] else {
        panic!("not two records");
    };
    let answer = (Kind::Handshake, message(KEY_UPDATE, &[0]));
    assert_eq!(open(&mut opener, update), answer);
    opener.update().unwrap();
    let whole = (Kind::Application, b"after".to_vec());
    assert_eq!(open(&mut opener, record), whole);
    // One that asks for none is not answered.
    let record = seal(&mut sealer, Kind::Handshake, &message(KEY_UPDATE, &[0]));
    assert_eq!(deliver(&mut connection, &record), Ok(None));
    assert_eq!(sent(&mut connection, b"").len(), 1);
}

#[test]
fn a_worn_key_is_replaced() {
    let (mut connection, _, mut opener) = connected();
    connection.wear(1);
    let [update, record] = &sent(&mut connection, b"after")[..] else {
        panic!("not two records");
    };
    opener.wear(1);
    let answer = (Kind::Handshake, message(KEY_UPDATE, &[0]));
    assert_eq!(open(&mut opener, update), answer);
    opener.update().unwrap();
    let whole = (Kind::Application, b"after".to_vec());
    assert_eq!(open(&mut opener, record), whole);
}

/// A key that is past replacing stands for any error on the way out: where it
/// left the key is not known, so nothing goes out under it.
#[test]
fn a_failed_seal_ends_this_side() {
    let (mut connection, _, _) = connected();
    connection.wear(0);
    let mut out = [0; 99];
    assert_eq!(connection.send(b"data", &mut out), Err(Error::Limit));
    assert_eq!(connection.send(b"data", &mut out), Err(Error::Closed));
    assert_eq!(connection.close(&mut out), Err(Error::Closed));
}

#[test]
fn tickets_are_dropped_however_they_are_cut() {
    let tickets = |sizes: &[usize]| -> Vec<u8> {
        let ticket = |size| message(TICKET, &vec![7; size]);
        sizes.iter().flat_map(|size| ticket(*size)).collect()
    };
    let dropped = |tickets: &[u8], cut: usize| {
        let (mut connection, mut sealer, _) = connected();
        for part in tickets.chunks(cut) {
            let record = seal(&mut sealer, Kind::Handshake, part);
            assert_eq!(deliver(&mut connection, &record), Ok(None), "{cut}");
        }
        let record = seal(&mut sealer, Kind::Application, b"data");
        let data = deliver(&mut connection, &record);
        assert_eq!(data, Ok(Some(b"data".to_vec())), "{cut}");
    };
    // As many bytes as there may be records without data.
    let small = tickets(&[5, 0, 15]);
    assert_eq!(small.len(), 32);
    for cut in 1..=small.len() {
        dropped(&small, cut);
    }
    let large = tickets(&[300, 300, 300]);
    for cut in [30, 100, 303, 304, 305, 912] {
        dropped(&large, cut);
    }
    // The longest there can be.
    dropped(&tickets(&[131_337]), MAX_CONTENT);
}

#[test]
fn what_an_established_connection_refuses() {
    let refused = |records_sent: &[(Kind, Vec<u8>)]| {
        let (mut connection, mut sealer, _) = connected();
        for (kind, content) in records_sent {
            let record = seal(&mut sealer, *kind, content);
            if let Err(error) = deliver(&mut connection, &record) {
                // It stays refused, and sends nothing.
                assert_eq!(deliver(&mut connection, &record), Err(Error::Closed));
                assert_eq!(connection.send(b"", &mut [0; 99]), Err(Error::Closed));
                assert!(!connection.is_peer_closed());
                return error;
            }
        }
        panic!("nothing was refused")
    };
    let hand = |content: Vec<u8>| (Kind::Handshake, content);
    let update = |body: &[u8]| message(KEY_UPDATE, body);
    for (content, error) in [
        (update(&[2]), Error::Illegal),
        (update(&[]), Error::Decode),
        (update(&[0, 0]), Error::Decode),
        ([update(&[0]), update(&[0])].concat(), Error::Unexpected),
        (vec![], Error::Unexpected),
        (vec![TICKET, 0xff, 0xff, 0xff], Error::Limit),
        (vec![TICKET, 2, 1, 10], Error::Limit),
        (message(20, &[0; 32]), Error::Unexpected),
        // A certificate asked for after the handshake.
        (message(13, &[0; 9]), Error::Unexpected),
        (message(1, &[0; 9]), Error::Unexpected),
    ] {
        assert_eq!(refused(&[hand(content.clone())]), error, "{content:x?}");
    }
    let half = hand(message(TICKET, &[0; 9])[..7].to_vec());
    let data = (Kind::Application, b"data".to_vec());
    assert_eq!(refused(&[half.clone(), data]), Error::Unexpected);
    let close = (Kind::Alert, vec![1, 0]);
    assert_eq!(refused(&[half, close]), Error::Unexpected);
    assert_eq!(refused(&[(Kind::Alert, vec![2, 80])]), Error::Alert(80));
    assert_eq!(refused(&[(Kind::Alert, vec![])]), Error::Unexpected);
    assert_eq!(refused(&[(Kind::Alert, vec![1])]), Error::Decode);
    let empty = (Kind::Application, vec![]);
    assert_eq!(refused(&vec![empty.clone(); 33]), Error::Limit);

    let (mut connection, mut sealer, _) = connected();
    for _ in 0..3 {
        for _ in 0..32 {
            let record = seal(&mut sealer, empty.0, &empty.1);
            assert_eq!(deliver(&mut connection, &record), Ok(None));
        }
        let record = seal(&mut sealer, Kind::Application, b"data");
        assert!(deliver(&mut connection, &record).is_ok());
    }
    // The compatibility record has no place after the handshake.
    let ccs = [20, 3, 3, 0, 1, 1];
    assert_eq!(deliver(&mut connection, &ccs), Err(Error::Unexpected));
}

#[test]
fn a_servers_alerts() {
    let clear = |content: &[u8]| [&[21, 3, 3][..], &run(2, content)].concat();
    let finish = |handshake, mut server: Server, mut records: Vec<_>| {
        for step in flight() {
            let message = server.message(&step);
            records.push(server.seal(Kind::Handshake, &message));
        }
        feed(handshake, &records).map(|_| ())
    };
    for (content, expected) in super::alerts() {
        // By a client that would take either version, and one that would not.
        for (oldest, expected) in [
            (Version::Tls12, expected.before_tls13),
            (Version::Tls13, expected.tls13),
        ] {
            let (handshake, hello) = start_from(oldest, Alpn::None);
            let mut server = Server::new(SUITE, &hello);
            let records = vec![clear(&content), server.greet()];
            let met = finish(handshake, server, records);
            assert_eq!(met, expected, "{content:?} before {oldest:?}");
        }
        // A retry is asked for by TLS 1.3 alone, so it settles the version.
        let (handshake, hello) = start_from(Version::Tls12, Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let record = server.retry(Some(Group::P256), b"");
        let (handshake, out) = more(handshake, &record).unwrap();
        server.hear(&records(&out)[1]);
        let records = vec![clear(&content), server.greet()];
        let met = finish(handshake, server, records);
        assert_eq!(met, expected.tls13, "{content:?} after a retry");

        let (handshake, hello) = start_from(Version::Tls12, Alpn::None);
        let mut server = Server::new(SUITE, &hello);
        let records = vec![server.greet(), server.seal(Kind::Alert, &content)];
        let met = finish(handshake, server, records);
        assert_eq!(met, expected.tls13, "{content:?} in the handshake");

        let (mut connection, mut sealer, _) = connected();
        let record = seal(&mut sealer, Kind::Alert, &content);
        let met = deliver(&mut connection, &record).map(|_| ());
        assert_eq!(met, expected.tls13, "{content:?} after it");
        let closed = expected.tls13 == Err(Error::Closed);
        assert_eq!(connection.is_peer_closed(), closed);
    }
}

#[test]
fn a_failure_is_told_to_the_peer() {
    let (mut connection, mut sealer, mut opener) = connected();
    let mut record = seal(&mut sealer, Kind::Application, b"data");
    record[9] ^= 1;
    let mut out = [0; 64];
    let failure = connection.receive(&mut record, &mut out).unwrap_err();
    assert_eq!(failure.error, Error::Record);
    let told = open(&mut opener, &out[..failure.written]);
    assert_eq!(told, (Kind::Alert, vec![2, 20]));
}

#[test]
fn each_side_closes_for_itself() {
    let (mut connection, mut sealer, mut opener) = connected();
    assert!(!connection.is_peer_closed());
    let record = seal(&mut sealer, Kind::Alert, &[1, 0]);
    assert_eq!(deliver(&mut connection, &record), Err(Error::Closed));
    assert!(connection.is_peer_closed());
    // Nothing after it is read, and this side may still write.
    let record = seal(&mut sealer, Kind::Application, b"data");
    assert_eq!(deliver(&mut connection, &record), Err(Error::Closed));
    let record = sent(&mut connection, b"last").remove(0);
    assert_eq!(open(&mut opener, &record).1, b"last");
    let mut out = [0; 2 + Connection::ROOM];
    let length = connection.close(&mut out).unwrap();
    assert_eq!(open(&mut opener, &out[..length]), (Kind::Alert, vec![1, 0]));
    assert_eq!(connection.send(b"", &mut [0; 99]), Err(Error::Closed));
    assert_eq!(connection.close(&mut out), Err(Error::Closed));
}

#[test]
fn a_callers_mistake_changes_nothing() {
    let (mut connection, _, mut opener) = connected();
    let mut out = vec![0; MAX_CONTENT + 1 + Connection::ROOM];
    let short = connection.send(b"data", &mut out[..3 + Connection::ROOM]);
    assert_eq!(short, Err(Error::Buffer));
    let long = connection.send(&[0; MAX_CONTENT + 1], &mut out);
    assert_eq!(long, Err(Error::Overflow));
    let record = sent(&mut connection, b"data").remove(0);
    assert_eq!(open(&mut opener, &record).1, b"data");
}

/// The parsers of what a server sends: cut anywhere, a message is refused;
/// changed anywhere, it is read or refused, and never more than that.
#[test]
fn damaged_messages_are_survived() {
    use super::super::message::*;
    let (_, hello) = start(Alpn::None);
    let mut server = Server::new(SUITE, &hello);
    let session: [u8; 32] = server.session.clone().try_into().unwrap();
    let greeting = server.hello().message();
    let retry = server
        .hello()
        .retry(&[extension(51, &[0, 23]), extension(44, &run(2, b"a cookie"))])
        .message();
    server.greet();
    let alpn = extension(16, &run(2, &run(1, b"h2")));
    let extensions = server.message(&Step::Extensions(vec![alpn, extension(0, &[])]));
    let certificate = server.message(&Step::Certificate(chain()));
    let verify = server.message(&VERIFY);
    let request = [run(1, &[]), run(2, &extension(13, &run(2, &[4, 3])))].concat();
    type Parser<'p> = &'p dyn Fn(&[u8]) -> bool;
    let both = Alpn::Http2OrHttp1;
    // Cut before its extensions it is an older server's.
    let is_tls13 =
        |b: &[u8]| ServerHello::parse(b, &session).is_ok_and(|hello| hello != ServerHello::Older);
    let parsers: &[(&[u8], Parser<'_>)] = &[
        (&greeting[4..], &is_tls13),
        (&retry[4..], &is_tls13),
        (&extensions[4..], &|b| {
            encrypted_extensions(b, true, both).is_ok()
        }),
        (&request, &|b| certificate_request(b).is_ok()),
        (&certificate[4..], &|b| {
            Certificates::parse(b, Version::Tls13).is_ok_and(|all| all.count() > 0)
        }),
        (&verify[4..], &|b| certificate_verify(b).is_ok()),
    ];
    for (at, (whole, parse)) in parsers.iter().enumerate() {
        assert!(parse(whole), "{at}");
        for cut in 0..whole.len() {
            assert!(!parse(&whole[..cut]), "{at} cut to {cut}");
        }
        let longer = [whole, &[0][..]].concat();
        assert!(!parse(&longer), "{at} with a byte more");
        let mut bytes = whole.to_vec();
        for place in 0..whole.len() {
            for change in 1..=255 {
                bytes[place] = whole[place] ^ change;
                parse(&bytes);
            }
            bytes[place] = whole[place];
        }
    }
}

/// RFC 8448's own messages: what td offers is read, and what it does not is
/// refused. Its server's key is RSA of 1024 bits, which td does not take.
#[test]
fn the_rfcs_messages() {
    use super::super::message::*;
    use super::trace::{value, values};
    let hello = &values("simple", "server payload")[0];
    // This client sent no session, and td always does.
    let refused = ServerHello::parse(&hello[4..], &[0; 32]);
    assert_eq!(refused, Err(Error::Illegal));
    let share = value("simple", "server public");
    assert!(hello.windows(32).any(|part| part == share));

    let flight = &values("simple", "server payload")[1];
    let (extensions, rest) = flight.split_at(40);
    // Its record size limit was not offered.
    let parsed = encrypted_extensions(&extensions[4..], true, Alpn::None);
    assert_eq!(parsed, Err(Error::Extension));
    let (certificate, rest) = rest.split_at(445);
    let mut certificates = Certificates::parse(&certificate[4..], Version::Tls13).unwrap();
    let leaf = td_x509::Certificate::parse(certificates.next().unwrap()).unwrap();
    assert!(certificates.next().is_none());
    let key = leaf.public_key().unwrap();
    assert_eq!(
        leaf.check_signature(&key),
        Err(td_x509::X509Error::Signature)
    );
    let (scheme, signature) = certificate_verify(&rest[4..136]).unwrap();
    assert_eq!((scheme, signature.len()), (0x0804, 128));
}

#[test]
fn a_hello_says_what_the_design_says() {
    let (_, hello) = start(Alpn::Http1);
    assert_eq!(hello[..3], [22, 3, 1]);
    let has = |bytes: &[u8]| hello.windows(bytes.len()).any(|part| part == bytes);
    let name = [&[0][..], &run(2, b"host.example")].concat();
    assert!(has(&extension(0, &run(2, &name))));
    assert!(has(&run(2, &[0x13, 2, 0x13, 1, 0x13, 3])));
    assert!(has(&extension(43, &[2, 3, 4])));
    assert!(has(&extension(10, &run(2, &[0, 29, 0, 23, 0, 24]))));
    assert!(has(&extension(16, &run(2, &run(1, b"http/1.1")))));
    // No tickets are wanted, and none can be used.
    assert!(!has(&extension(45, &[1, 1])));

    let mut out = vec![0; MAX_FLIGHT];
    let long = format!("{}.example", ["a"; 122].join("."));
    for (host, named) in [("192.0.2.7", false), ("2001:db8::7", false), (&long, true)] {
        let name = ServerName::parse(host).unwrap();
        let entropy = Entropy::fixed(1);
        let (_, length) =
            ClientHandshake::start(&name, Version::Tls13, Alpn::None, entropy, [0; 9], &mut out)
                .unwrap();
        let sent = out[..length]
            .windows(host.len())
            .any(|part| part == host.as_bytes());
        assert_eq!(sent, named, "{host}");
    }
    let name = ServerName::parse("a.b").unwrap();
    let short = &mut out[1..];
    let refused = ClientHandshake::start(
        &name,
        Version::Tls13,
        Alpn::None,
        Entropy::fixed(1),
        [0; 9],
        short,
    );
    assert_eq!(refused.map(|_| ()).unwrap_err(), Error::Buffer);
}

#[test]
fn fixed_and_kernel_entropy() {
    let hello = |entropy| {
        let mut out = vec![0; MAX_FLIGHT];
        let name = ServerName::parse("a.b").unwrap();
        let (_, length) =
            ClientHandshake::start(&name, Version::Tls13, Alpn::None, entropy, [0; 9], &mut out)
                .unwrap();
        out.truncate(length);
        out
    };
    assert_eq!(hello(Entropy::fixed(1)), hello(Entropy::fixed(1)));
    let (one, other) = (
        hello(Entropy::system().unwrap()),
        hello(Entropy::system().unwrap()),
    );
    // Random, session and share each differ.
    assert_ne!(one[11..43], other[11..43]);
    assert_ne!(one[SESSION..SESSION + 32], other[SESSION..SESSION + 32]);
    assert_ne!(one[one.len() - 32..], other[other.len() - 32..]);
}

/// Whatever a server makes of its messages, the client returns, and takes only
/// the one whose certificate it is.
#[test]
fn damaged_flights_are_survived() {
    const ROUNDS: usize = rounds(1_000);
    let request = [run(1, &[]), run(2, &extension(13, &run(2, &[4, 3])))].concat();
    let mut steps = flight();
    steps.insert(1, Step::Request(request));
    let (mut taken, mut refused) = (0, 0);
    for seed in 0..ROUNDS as u64 {
        let mut mutator = Mutator::new(0x7d51_0000 + 2 * seed);
        let at = mutator.below(steps.len());
        let cut = [1 << 14, 200, 7][mutator.below(3)];
        let (handshake, hello) = start(Alpn::Http2OrHttp1);
        let mut server = Server::new(SUITE, &hello);
        let mut records = vec![server.greet()];
        server.damage = Some((at, mutator));
        let messages: Vec<u8> = steps.iter().flat_map(|step| server.message(step)).collect();
        for part in messages.chunks(cut) {
            records.push(server.seal(Kind::Handshake, part));
        }
        match feed(handshake, &records) {
            Ok((established, _)) => {
                let mut sent = established.peer.certificates().unwrap().unwrap();
                assert_eq!(sent.next().unwrap(), chain()[0]);
                taken += 1;
            }
            Err(error) => {
                assert!(!matches!(error, Error::Buffer | Error::Random));
                refused += 1;
            }
        }
    }
    assert!(taken > 0 && refused > ROUNDS / 2, "{taken} {refused}");
}

/// Records well sealed around anything at all, on a connection that is up.
#[test]
fn damaged_data_is_survived() {
    let ticket = message(TICKET, &[7; 90]);
    let whole = [
        message(KEY_UPDATE, &[1]),
        [&ticket[..], &message(KEY_UPDATE, &[0])].concat(),
        ticket,
    ];
    let mut mutator = Mutator::new(0x7d52_0001);
    let mut heard = 0;
    const ROUNDS: usize = rounds(200);
    for _ in 0..ROUNDS {
        let (mut connection, mut sealer, _) = connected();
        for _ in 0..40 {
            let mut content = whole[mutator.below(whole.len())].clone();
            if mutator.below(3) == 0 {
                mutator.damage(&mut content, &whole[1]);
            }
            let kinds = [Kind::Handshake, Kind::Handshake, Kind::Application];
            let kind = kinds[mutator.below(kinds.len())];
            let record = seal(&mut sealer, kind, &content);
            let Ok(data) = deliver(&mut connection, &record) else {
                break;
            };
            heard += 1;
            let data_sent = kind == Kind::Application && !content.is_empty();
            assert_eq!(data.is_some(), data_sent);
            let update = [0, 1].map(|asks| message(KEY_UPDATE, &[asks]));
            if !data_sent && update.iter().any(|update| content.ends_with(update)) {
                sealer.update().unwrap();
            }
        }
    }
    assert!(heard > ROUNDS, "{heard}");
}
