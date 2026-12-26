//! A TLS peer for tests alone: TLS 1.3 and 1.2 in either role, one suite and
//! one group at a time, and signatures by whatever its test gives it. It is
//! written from the RFCs over td-primitives and shares no code with a TLS of
//! td's.
//!
//! It panics at what a right peer does not send. Whose certificate it is given
//! it does not ask, only whether that one's P-256 key signed the handshake.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use crate::certificate_fixtures::TestKey;
use std::collections::VecDeque;
use td_primitives::{
    aes_gcm::AesGcm,
    chacha20_poly1305,
    curve25519::x25519,
    ec::{p256, p384},
    hmac::mac,
    random,
    sha::{Digest, Sha256, Sha384},
};

const CLIENT_HELLO: u8 = 1;
const SERVER_HELLO: u8 = 2;
const NEW_SESSION_TICKET: u8 = 4;
const ENCRYPTED_EXTENSIONS: u8 = 8;
const CERTIFICATE: u8 = 11;
const SERVER_KEY_EXCHANGE: u8 = 12;
const CERTIFICATE_REQUEST: u8 = 13;
const SERVER_HELLO_DONE: u8 = 14;
const CERTIFICATE_VERIFY: u8 = 15;
const CLIENT_KEY_EXCHANGE: u8 = 16;
const FINISHED: u8 = 20;
const KEY_UPDATE: u8 = 24;

const CHANGE_CIPHER_SPEC: u8 = 20;
const ALERT: u8 = 21;
const HANDSHAKE: u8 = 22;
const DATA: u8 = 23;
const RECORD: usize = 16_384;

const X25519: [u8; 2] = [0, 29];
const P256: [u8; 2] = [0, 23];
const P384: [u8; 2] = [0, 24];
/// `ecdsa_secp256r1_sha256`, and what TLS 1.2 calls ECDSA with SHA-256.
const ECDSA: [u8; 2] = [4, 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Speaks {
    Tls12,
    Tls13,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hash {
    Sha256,
    Sha384,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cipher {
    Aes128,
    Aes256,
    ChaCha20,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Suite {
    code: u16,
    speaks: Speaks,
    hash: Hash,
    cipher: Cipher,
}

impl Suite {
    pub(crate) const TLS12: Self = Self::of(0xc02b);
    pub(crate) const TLS13: Self = Self::of(0x1301);

    /// By its number: RFC 8446 B.4, and those of RFC 5289 and RFC 7905 with
    /// ECDHE.
    pub(crate) const fn of(code: u16) -> Self {
        let (hash, cipher) = match code {
            0x1301 | 0xc02b | 0xc02f => (Hash::Sha256, Cipher::Aes128),
            0x1302 | 0xc02c | 0xc030 => (Hash::Sha384, Cipher::Aes256),
            0x1303 | 0xcca8 | 0xcca9 => (Hash::Sha256, Cipher::ChaCha20),
            _ => panic!("no such suite here"),
        };
        let speaks = match code >> 8 {
            0x13 => Speaks::Tls13,
            _ => Speaks::Tls12,
        };
        Self {
            code,
            speaks,
            hash,
            cipher,
        }
    }

    pub(crate) fn speaks(self) -> Speaks {
        self.speaks
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Client,
    Server,
}

/// Signs a message.
pub(crate) type Signer = Box<dyn Fn(&[u8]) -> Vec<u8>>;

/// A chain in DER, the leaf first, and what signs as the leaf.
pub(crate) struct Presented {
    pub(crate) chain: Vec<Vec<u8>>,
    /// The number that a signature is said to be of.
    pub(crate) scheme: u16,
    pub(crate) sign: Signer,
}

impl Presented {
    pub(crate) fn new(chain: Vec<Vec<u8>>, key: TestKey) -> Self {
        Self {
            chain,
            scheme: u16::from_be_bytes(ECDSA),
            sign: Box::new(move |message| key.sign(message).unwrap()),
        }
    }

    /// The scheme and the signature, as both versions write them.
    fn signed(&self, message: &[u8]) -> Vec<u8> {
        [
            &self.scheme.to_be_bytes()[..],
            &run(2, &(self.sign)(message)),
        ]
        .concat()
    }
}

fn digest<D: Digest>(parts: &[&[u8]]) -> D::Output {
    let mut hash = D::new();
    parts.iter().for_each(|part| hash.update(part));
    hash.finalize()
}

impl Hash {
    fn len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
        }
    }

    fn of(self, parts: &[&[u8]]) -> Vec<u8> {
        match self {
            Self::Sha256 => digest::<Sha256>(parts).to_vec(),
            Self::Sha384 => digest::<Sha384>(parts).to_vec(),
        }
    }

    fn hmac(self, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
        match self {
            Self::Sha256 => mac::<Sha256>(key, parts).to_vec(),
            Self::Sha384 => mac::<Sha384>(key, parts).to_vec(),
        }
    }

    /// HKDF-Expand-Label (RFC 8446 7.1) of one hash at most.
    fn expand(self, secret: &[u8], label: &str, context: &[u8], length: usize) -> Vec<u8> {
        assert!(length <= self.len());
        let label = format!("tls13 {label}");
        let info = [
            &(length as u16).to_be_bytes()[..],
            &run(1, label.as_bytes()),
            &run(1, context),
            &[1],
        ];
        self.hmac(secret, &info)[..length].to_vec()
    }

    fn derive(self, secret: &[u8], label: &str, said: &[u8]) -> Vec<u8> {
        self.expand(secret, label, &self.of(&[said]), self.len())
    }

    /// TLS 1.2's PRF (RFC 5246 5).
    fn prf(self, secret: &[u8], label: &str, seed: &[&[u8]], length: usize) -> Vec<u8> {
        let seed = [label.as_bytes(), &seed.concat()].concat();
        let mut out = Vec::new();
        let mut a = self.hmac(secret, &[&seed]);
        while out.len() < length {
            out.extend(self.hmac(secret, &[&a, &seed]));
            a = self.hmac(secret, &[&a]);
        }
        out.truncate(length);
        out
    }
}

enum Aead {
    Aes(Box<AesGcm>),
    ChaCha20([u8; 32]),
}

impl Cipher {
    fn key(self) -> usize {
        match self {
            Self::Aes128 => 16,
            Self::Aes256 | Self::ChaCha20 => 32,
        }
    }

    fn with(self, key: &[u8]) -> Aead {
        match self {
            Self::Aes128 => Aead::Aes(Box::new(AesGcm::new_128(key.try_into().unwrap()))),
            Self::Aes256 => Aead::Aes(Box::new(AesGcm::new_256(key.try_into().unwrap()))),
            Self::ChaCha20 => Aead::ChaCha20(key.try_into().unwrap()),
        }
    }
}

impl Aead {
    fn seal(&self, nonce: &[u8; 12], with: &[u8], data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        let tag = match self {
            Self::Aes(aes) => aes.seal(nonce, with, &mut data),
            Self::ChaCha20(key) => chacha20_poly1305::seal(key, nonce, with, &mut data),
        };
        data.extend(tag.unwrap());
        data
    }

    fn open(&self, nonce: &[u8; 12], with: &[u8], data: &[u8]) -> Vec<u8> {
        let (data, tag) = data.split_at(data.len() - 16);
        let (mut data, tag) = (data.to_vec(), tag.try_into().unwrap());
        match self {
            Self::Aes(aes) => aes.open(nonce, with, &mut data, tag),
            Self::ChaCha20(key) => chacha20_poly1305::open(key, nonce, with, &mut data, tag),
        }
        .unwrap();
        data
    }
}

/// `bytes` after their length in `width` octets.
fn run(width: usize, bytes: &[u8]) -> Vec<u8> {
    let length = (bytes.len() as u32).to_be_bytes();
    assert!(bytes.len() < 1 << (8 * width));
    [&length[4 - width..], bytes].concat()
}

fn extension(kind: u16, value: &[u8]) -> Vec<u8> {
    [&kind.to_be_bytes()[..], &run(2, value)].concat()
}

/// Takes `count` octets off the front.
fn take<'a>(from: &mut &'a [u8], count: usize) -> &'a [u8] {
    let (taken, rest) = from.split_at(count);
    *from = rest;
    taken
}

fn take_run<'a>(from: &mut &'a [u8], width: usize) -> &'a [u8] {
    let length = take(from, width)
        .iter()
        .fold(0, |length, byte| length << 8 | usize::from(*byte));
    take(from, length)
}

fn find(mut list: &[u8], kind: u16) -> Option<&[u8]> {
    while !list.is_empty() {
        let found = take(&mut list, 2) == kind.to_be_bytes();
        let value = take_run(&mut list, 2);
        if found {
            return Some(value);
        }
    }
    None
}

/// One direction's keys.
struct Keys {
    suite: Suite,
    aead: Aead,
    iv: [u8; 12],
    count: u64,
    /// TLS 1.3's traffic secret.
    secret: Vec<u8>,
}

impl Keys {
    fn tls13(suite: Suite, secret: &[u8]) -> Self {
        let key = suite.hash.expand(secret, "key", &[], suite.cipher.key());
        let iv = suite.hash.expand(secret, "iv", &[], 12);
        Self {
            suite,
            aead: suite.cipher.with(&key),
            iv: iv.try_into().unwrap(),
            count: 0,
            secret: secret.to_vec(),
        }
    }

    /// Of an IV that is all twelve octets, or GCM's first four.
    fn tls12(suite: Suite, key: &[u8], fixed: &[u8]) -> Self {
        let mut iv = [0; 12];
        iv[..fixed.len()].copy_from_slice(fixed);
        Self {
            suite,
            aead: suite.cipher.with(key),
            iv,
            count: 0,
            secret: Vec::new(),
        }
    }

    /// The keys after a KeyUpdate.
    fn renewed(&self) -> Self {
        let hash = self.suite.hash;
        let secret = hash.expand(&self.secret, "traffic upd", &[], hash.len());
        Self::tls13(self.suite, &secret)
    }

    /// Octets of the nonce that a record carries.
    fn explicit(&self) -> usize {
        match (self.suite.speaks, self.suite.cipher) {
            (Speaks::Tls12, Cipher::Aes128 | Cipher::Aes256) => 8,
            _ => 0,
        }
    }

    /// The next record's count and nonce.
    fn next(&mut self) -> ([u8; 8], [u8; 12]) {
        let count = self.count.to_be_bytes();
        self.count += 1;
        let mut nonce = self.iv;
        nonce
            .iter_mut()
            .skip(4)
            .zip(count)
            .for_each(|(n, c)| *n ^= c);
        (count, nonce)
    }

    fn seal(&mut self, kind: u8, content: &[u8]) -> Vec<u8> {
        let (count, nonce) = self.next();
        if self.suite.speaks == Speaks::Tls13 {
            let inner = [content, &[kind]].concat();
            let length = (inner.len() as u16 + 16).to_be_bytes();
            let header = [DATA, 3, 3, length[0], length[1]];
            return [&header[..], &self.aead.seal(&nonce, &header, &inner)].concat();
        }
        let length = (content.len() as u16).to_be_bytes();
        let with = [&count[..], &[kind, 3, 3], &length].concat();
        let sealed = self.aead.seal(&nonce, &with, content);
        let body = [&nonce[12 - self.explicit()..], &sealed].concat();
        [&[kind, 3, 3][..], &run(2, &body)].concat()
    }

    fn open(&mut self, record: &[u8]) -> (u8, Vec<u8>) {
        let (count, mut nonce) = self.next();
        let (header, body) = record.split_at(5);
        if self.suite.speaks == Speaks::Tls13 {
            let mut inner = self.aead.open(&nonce, header, body);
            let end = inner.iter().rposition(|byte| *byte != 0).unwrap();
            let kind = inner[end];
            inner.truncate(end);
            return (kind, inner);
        }
        let (explicit, body) = body.split_at(self.explicit());
        nonce[12 - explicit.len()..].copy_from_slice(explicit);
        let length = (body.len() as u16 - 16).to_be_bytes();
        let with = [&count[..], &[header[0], 3, 3], &length].concat();
        (header[0], self.aead.open(&nonce, &with, body))
    }
}

/// What the key exchange and the hellos leave.
#[derive(Default)]
struct Secrets {
    client_random: Vec<u8>,
    server_random: Vec<u8>,
    /// TLS 1.3's handshake secret, then its master secret.
    current: Vec<u8>,
    client: Vec<u8>,
    server: Vec<u8>,
    /// TLS 1.2's.
    master: Vec<u8>,
}

pub(crate) struct Peer {
    side: Side,
    suite: Suite,
    presented: Option<Presented>,
    /// What a server says of a TLS 1.3 connection without being asked.
    tickets: Vec<usize>,
    /// Whether a server has yet to ask for a share of P-384.
    retry: bool,
    retried: bool,
    secret: [u8; 32],
    session: Vec<u8>,
    secrets: Secrets,
    /// Every handshake message but those after the last Finished.
    said: Vec<u8>,
    leaf: Vec<u8>,
    /// The signature schemes that the other side named.
    pub(crate) offered: Vec<u16>,
    asked: bool,
    reader: Option<Keys>,
    next_reader: Option<Keys>,
    writer: Option<Keys>,
    incoming: Vec<u8>,
    out: VecDeque<u8>,
    plain: VecDeque<u8>,
    done: bool,
    closed: bool,
    pub(crate) updates: usize,
    /// How many times another handshake was refused to it.
    pub(crate) refusals: usize,
}

impl Peer {
    pub(crate) fn client(suite: Suite, name: &str, presented: Option<Presented>) -> Self {
        let mut peer = Self::new(Side::Client, suite, presented);
        let mut hello = [3, 3].to_vec();
        hello.extend_from_slice(&peer.secrets.client_random);
        hello.extend(run(1, &peer.session));
        hello.extend(run(2, &suite.code.to_be_bytes()));
        hello.extend([1, 0]);
        let name = [&[0][..], &run(2, name.as_bytes())].concat();
        let mut extensions = [
            extension(0, &run(2, &name)),
            // P-256 for the server's certificate (RFC 8422 5.1).
            extension(10, &run(2, &[X25519, P256].concat())),
            extension(13, &run(2, &ECDSA)),
        ]
        .concat();
        match suite.speaks {
            Speaks::Tls12 => {
                extensions.extend(extension(11, &[1, 0]));
                extensions.extend(extension(23, &[]));
                extensions.extend(extension(0xff01, &[0]));
            }
            Speaks::Tls13 => {
                let share = [&X25519[..], &run(2, &x25519::public_key(&peer.secret))].concat();
                extensions.extend(extension(43, &[2, 3, 4]));
                extensions.extend(extension(51, &run(2, &share)));
            }
        }
        hello.extend(run(2, &extensions));
        peer.say(CLIENT_HELLO, &hello);
        peer
    }

    pub(crate) fn server(suite: Suite, presented: Presented) -> Self {
        Self::new(Side::Server, suite, Some(presented))
    }

    /// Asks a client for another share than the one it sent.
    pub(crate) fn retrying(mut self) -> Self {
        assert_eq!(
            (self.side, self.suite.speaks),
            (Side::Server, Speaks::Tls13)
        );
        self.retry = true;
        self
    }

    /// Sends tickets of these lengths after the handshake, asked or not.
    pub(crate) fn with_tickets(mut self, tickets: &[usize]) -> Self {
        assert_eq!(
            (self.side, self.suite.speaks),
            (Side::Server, Speaks::Tls13)
        );
        self.tickets = tickets.to_vec();
        self
    }

    fn new(side: Side, suite: Suite, presented: Option<Presented>) -> Self {
        let bytes = || {
            let mut bytes = [0; 32];
            random::fill(&mut bytes).unwrap();
            bytes
        };
        let mut secrets = Secrets::default();
        match side {
            Side::Client => secrets.client_random = bytes().to_vec(),
            Side::Server => secrets.server_random = bytes().to_vec(),
        }
        Self {
            side,
            suite,
            presented,
            tickets: Vec::new(),
            retry: false,
            retried: false,
            secret: x25519::generate_secret().unwrap(),
            session: bytes().to_vec(),
            secrets,
            said: Vec::new(),
            leaf: Vec::new(),
            offered: Vec::new(),
            asked: false,
            reader: None,
            next_reader: None,
            writer: None,
            incoming: Vec::new(),
            out: VecDeque::new(),
            plain: VecDeque::new(),
            done: false,
            closed: false,
            updates: 0,
            refusals: 0,
        }
    }

    pub(crate) fn drain(&mut self, output: &mut [u8]) -> usize {
        let count = output.len().min(self.out.len());
        for (to, from) in output.iter_mut().zip(self.out.drain(..count)) {
            *to = from;
        }
        count
    }

    /// The version, once the handshake is done and its last flight drained.
    pub(crate) fn open(&self) -> Option<Speaks> {
        (self.done && self.out.is_empty()).then_some(self.suite.speaks)
    }

    /// At most a record's data.
    pub(crate) fn write(&mut self, data: &[u8]) {
        assert!(self.done);
        self.send(DATA, data);
    }

    /// `None` once the peer has closed.
    pub(crate) fn read(&mut self, output: &mut [u8]) -> Option<usize> {
        let count = output.len().min(self.plain.len());
        for (to, from) in output.iter_mut().zip(self.plain.drain(..count)) {
            *to = from;
        }
        (count > 0 || !self.closed).then_some(count)
    }

    pub(crate) fn close(&mut self) {
        self.send(ALERT, &[1, 0]);
    }

    /// New keys for what this side sends, and as many asked of the other.
    pub(crate) fn renew(&mut self) {
        self.send(HANDSHAKE, &[KEY_UPDATE, 0, 0, 1, 1]);
        self.writer = self.writer.as_ref().map(Keys::renewed);
    }

    /// A HelloRequest, which a client of TLS 1.2 refuses with a warning.
    pub(crate) fn ask_again(&mut self) {
        self.send(HANDSHAKE, &[0; 4]);
    }

    fn send(&mut self, kind: u8, content: &[u8]) {
        for content in content.chunks(RECORD) {
            let record = match &mut self.writer {
                Some(keys) => keys.seal(kind, content),
                None => [&[kind, 3, 3][..], &run(2, content)].concat(),
            };
            self.out.extend(record);
        }
    }

    fn change_cipher_spec(&mut self) {
        self.out.extend([CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1]);
    }

    fn say(&mut self, kind: u8, body: &[u8]) {
        let message = [&[kind][..], &run(3, body)].concat();
        self.said.extend_from_slice(&message);
        self.send(HANDSHAKE, &message);
    }

    /// Takes one whole record.
    pub(crate) fn give(&mut self, record: &[u8]) {
        let (kind, content) = match (record[0], &mut self.reader) {
            (CHANGE_CIPHER_SPEC, _) => {
                assert_eq!(record[5..], [1]);
                if self.suite.speaks == Speaks::Tls12 {
                    assert!(self.incoming.is_empty());
                    self.reader = Some(self.next_reader.take().unwrap());
                }
                return;
            }
            (_, Some(keys)) => keys.open(record),
            (kind, None) => (kind, record[5..].to_vec()),
        };
        assert!(!self.closed, "a record after close_notify");
        match kind {
            HANDSHAKE => self.incoming.extend(content),
            DATA => {
                assert!(self.done);
                self.plain.extend(content);
            }
            ALERT if content == [1, 100] => self.refusals += 1,
            ALERT => {
                assert_eq!(content[1], 0, "alert {content:?}");
                self.closed = true;
            }
            kind => panic!("a record of kind {kind}"),
        }
        while self.incoming.len() >= 4 {
            let mut rest = &self.incoming[1..];
            let length = usize::from(rest[0]) << 16 | usize::from(rest[1]) << 8;
            let length = length | usize::from(rest[2]);
            if rest.len() < 3 + length {
                break;
            }
            take(&mut rest, 3 + length);
            let rest = rest.to_vec();
            self.incoming.truncate(4 + length);
            let message = std::mem::replace(&mut self.incoming, rest);
            self.hear(message[0], &message[4..], &message);
        }
    }

    fn hear(&mut self, kind: u8, body: &[u8], message: &[u8]) {
        if self.done {
            assert_eq!((self.suite.speaks, kind), (Speaks::Tls13, KEY_UPDATE));
            self.updates += 1;
            self.reader = self.reader.as_ref().map(Keys::renewed);
            assert_eq!(body, [0], "a KeyUpdate that asks for one");
            return;
        }
        // These are judged by what was said before them.
        match kind {
            CERTIFICATE_VERIFY => {
                let other = match self.side {
                    Side::Client => Side::Server,
                    Side::Server => panic!("no certificate was asked for"),
                };
                self.verify(&self.proven(other), body);
            }
            FINISHED => {
                let other = match self.side {
                    Side::Client => Side::Server,
                    Side::Server => Side::Client,
                };
                assert_eq!(body, self.finished(other));
            }
            _ => {}
        }
        self.said.extend_from_slice(message);
        match (self.side, self.suite.speaks, kind) {
            (Side::Server, _, CLIENT_HELLO) => self.greeted(body),
            (Side::Client, _, SERVER_HELLO) => self.answered(body),
            (Side::Client, Speaks::Tls13, ENCRYPTED_EXTENSIONS) => {}
            (Side::Client, Speaks::Tls13, CERTIFICATE_REQUEST) => {
                let mut body = body;
                assert_eq!(take_run(&mut body, 1), []);
                self.offered = schemes(take_run(&mut body, 2));
                self.asked = true;
            }
            (Side::Client, _, CERTIFICATE) => self.leaf = public_key(body),
            (Side::Client, Speaks::Tls13, CERTIFICATE_VERIFY) => {}
            (Side::Client, Speaks::Tls13, FINISHED) => self.reply(),
            (Side::Client, Speaks::Tls12, SERVER_KEY_EXCHANGE) => {
                let mut rest = body;
                assert_eq!(take(&mut rest, 3), [3, X25519[0], X25519[1]]);
                let share = take_run(&mut rest, 1).to_vec();
                let exchange = &body[..body.len() - rest.len()];
                self.verify(&self.exchanged(exchange), rest);
                let shared = x25519::agree(&self.secret, share[..].try_into().unwrap());
                self.secrets.master = shared.unwrap().to_vec();
            }
            (Side::Client, Speaks::Tls12, SERVER_HELLO_DONE) => {
                let share = x25519::public_key(&self.secret);
                self.say(CLIENT_KEY_EXCHANGE, &run(1, &share));
                self.master();
                self.finish_tls12();
            }
            (Side::Server, Speaks::Tls12, CLIENT_KEY_EXCHANGE) => {
                let share: [u8; 32] = body[1..].try_into().unwrap();
                let shared = x25519::agree(&self.secret, &share).unwrap();
                self.secrets.master = shared.to_vec();
                self.master();
            }
            (Side::Client, Speaks::Tls12, FINISHED) => self.done = true,
            (Side::Server, Speaks::Tls12, FINISHED) => {
                self.finish_tls12();
                self.done = true;
            }
            (Side::Server, Speaks::Tls13, FINISHED) => {
                self.reader = self.next_reader.take();
                self.done = true;
                for length in std::mem::take(&mut self.tickets) {
                    let ticket = [
                        &[0, 0, 14, 16, 1, 2, 3, 4][..],
                        &run(1, &[7; 8]),
                        &run(2, &vec![0x5a; length]),
                        &[0, 0],
                    ]
                    .concat();
                    let message = [&[NEW_SESSION_TICKET][..], &run(3, &ticket)].concat();
                    self.send(HANDSHAKE, &message);
                }
            }
            (side, speaks, kind) => panic!("{side:?} {speaks:?} heard {kind}"),
        }
    }

    /// A server's whole first flight, or a retry.
    fn greeted(&mut self, mut hello: &[u8]) {
        take(&mut hello, 2);
        self.secrets.client_random = take(&mut hello, 32).to_vec();
        let session = take_run(&mut hello, 1);
        let suites = take_run(&mut hello, 2);
        let suite = self.suite.code.to_be_bytes();
        assert!(suites.chunks(2).any(|offered| offered == suite));
        take_run(&mut hello, 1);
        let extensions = take_run(&mut hello, 2);
        self.offered = schemes(extensions);
        if self.suite.speaks == Speaks::Tls12 {
            assert_eq!(find(extensions, 23), Some(&[][..]));
            let answers = [extension(23, &[]), extension(0xff01, &[0])].concat();
            let session = self.session.clone();
            let random = self.secrets.server_random.clone();
            self.say_hello(&random, &session, &answers);
            self.certify();
            let share = x25519::public_key(&self.secret);
            let exchange = [&[3][..], &X25519, &run(1, &share)].concat();
            let presented = self.presented.as_ref().unwrap();
            let signed = presented.signed(&self.exchanged(&exchange));
            self.say(SERVER_KEY_EXCHANGE, &[exchange, signed].concat());
            self.say(SERVER_HELLO_DONE, &[]);
            return;
        }
        let version = extension(43, &[3, 4]);
        let mut shares = find(extensions, 51).unwrap();
        let mut shares = take_run(&mut shares, 2);
        let group = take(&mut shares, 2);
        let share = take_run(&mut shares, 2);
        if self.retry {
            self.retry = false;
            self.retried = true;
            assert_eq!(group, X25519);
            let first = self.suite.hash.of(&[&self.said]);
            self.said = [&[254][..], &run(3, &first)].concat();
            // The random that says so (RFC 8446 4.1.3).
            let random = Hash::Sha256.of(&[b"HelloRetryRequest"]);
            let answers = [version, extension(51, &P384)].concat();
            self.say_hello(&random, session, &answers);
            return;
        }
        if self.retried {
            assert_eq!((group, shares), (&P384[..], &[][..]));
        }
        let (own, shared) = if group == P384 {
            let secret = p384::SecretKey::generate().unwrap();
            let shared = secret.agree(share).unwrap().to_vec();
            (secret.public_key().unwrap().to_vec(), shared)
        } else {
            assert_eq!(group, X25519);
            let shared = x25519::agree(&self.secret, share.try_into().unwrap());
            let own = x25519::public_key(&self.secret);
            (own.to_vec(), shared.unwrap().to_vec())
        };
        let own = [group, &run(2, &own)].concat();
        let answers = [version, extension(51, &own)].concat();
        let random = self.secrets.server_random.clone();
        self.say_hello(&random, session, &answers);
        self.change_cipher_spec();
        self.schedule(&shared);
        self.writer = Some(self.keys_tls13(&self.secrets.server));
        self.say(ENCRYPTED_EXTENSIONS, &[0, 0]);
        self.certify();
        let finished = self.finished(Side::Server);
        self.say(FINISHED, &finished);
        let [client, server] = self.application();
        self.writer = Some(self.keys_tls13(&server));
        // Until the client's Finished, its handshake keys are in use.
        self.reader = Some(self.keys_tls13(&self.secrets.client));
        self.next_reader = Some(self.keys_tls13(&client));
    }

    fn say_hello(&mut self, random: &[u8], session: &[u8], extensions: &[u8]) {
        let suite = self.suite.code.to_be_bytes();
        let session = run(1, session);
        let extensions = run(2, extensions);
        self.say(
            SERVER_HELLO,
            &[&[3, 3], random, &session, &suite, &[0], &extensions].concat(),
        );
    }

    /// What a server's hello says to a client.
    fn answered(&mut self, mut hello: &[u8]) {
        assert_eq!(take(&mut hello, 2), [3, 3]);
        self.secrets.server_random = take(&mut hello, 32).to_vec();
        let session = take_run(&mut hello, 1);
        assert_eq!(take(&mut hello, 2), self.suite.code.to_be_bytes());
        assert_eq!(take(&mut hello, 1), [0]);
        let extensions = take_run(&mut hello, 2);
        if self.suite.speaks == Speaks::Tls12 {
            assert_eq!(find(extensions, 23), Some(&[][..]));
            assert_eq!(find(extensions, 0xff01), Some(&[0][..]));
            assert_eq!(find(extensions, 43), None);
            return;
        }
        assert_eq!(session, self.session);
        assert_eq!(find(extensions, 43), Some(&[3, 4][..]));
        let mut share = find(extensions, 51).unwrap();
        assert_eq!(take(&mut share, 2), X25519);
        let share = take_run(&mut share, 2).try_into().unwrap();
        let shared = x25519::agree(&self.secret, share).unwrap();
        self.schedule(&shared);
        self.reader = Some(self.keys_tls13(&self.secrets.server));
    }

    fn keys_tls13(&self, secret: &[u8]) -> Keys {
        Keys::tls13(self.suite, secret)
    }

    /// TLS 1.3's handshake secrets, from the key exchange and the hellos.
    fn schedule(&mut self, shared: &[u8]) {
        let hash = self.suite.hash;
        let none = vec![0; hash.len()];
        let early = hash.hmac(&none, &[&none]);
        let current = hash.hmac(&hash.derive(&early, "derived", &[]), &[shared]);
        self.secrets.client = hash.derive(&current, "c hs traffic", &self.said);
        self.secrets.server = hash.derive(&current, "s hs traffic", &self.said);
        self.secrets.current = current;
    }

    /// The client's and the server's, once a server's Finished is said.
    fn application(&self) -> [Vec<u8>; 2] {
        let hash = self.suite.hash;
        let salt = hash.derive(&self.secrets.current, "derived", &[]);
        let master = hash.hmac(&salt, &[&vec![0; hash.len()]]);
        ["c ap traffic", "s ap traffic"].map(|label| hash.derive(&master, label, &self.said))
    }

    /// What a CertificateVerify is over (RFC 8446 4.4.3).
    fn proven(&self, side: Side) -> Vec<u8> {
        let side = match side {
            Side::Client => "client",
            Side::Server => "server",
        };
        let context = format!("TLS 1.3, {side} CertificateVerify");
        let said = self.suite.hash.of(&[&self.said]);
        [&[0x20; 64][..], context.as_bytes(), &[0], &said].concat()
    }

    /// What a ServerKeyExchange's signature is over (RFC 8422 5.4).
    fn exchanged(&self, exchange: &[u8]) -> Vec<u8> {
        let randoms = [&self.secrets.client_random, &self.secrets.server_random];
        [&randoms[0][..], randoms[1], exchange].concat()
    }

    /// The other side's signature, after its scheme.
    fn verify(&self, message: &[u8], mut signed: &[u8]) {
        assert_eq!(take(&mut signed, 2), ECDSA);
        let signature = take_run(&mut signed, 2);
        assert!(signed.is_empty());
        let message = digest::<Sha256>(&[message]);
        p256::verify(&self.leaf, &message, signature).unwrap();
    }

    /// A client's last flight in TLS 1.3.
    fn reply(&mut self) {
        let [client, server] = self.application();
        self.change_cipher_spec();
        self.writer = Some(self.keys_tls13(&self.secrets.client));
        if self.asked {
            self.certify();
        }
        let finished = self.finished(Side::Client);
        self.say(FINISHED, &finished);
        self.writer = Some(self.keys_tls13(&client));
        self.reader = Some(self.keys_tls13(&server));
        self.done = true;
    }

    /// The Certificate, and in TLS 1.3 its proof.
    fn certify(&mut self) {
        let chain = self.presented.iter().flat_map(|own| &own.chain);
        let tls13 = self.suite.speaks == Speaks::Tls13;
        let entries: Vec<u8> = chain
            .flat_map(|certificate| {
                let end: &[u8] = if tls13 { &[0, 0] } else { &[] };
                [&run(3, certificate), end].concat()
            })
            .collect();
        let context: &[u8] = if tls13 { &[0] } else { &[] };
        self.say(CERTIFICATE, &[context, &run(3, &entries)].concat());
        let Some(presented) = self.presented.as_ref().filter(|_| tls13) else {
            return;
        };
        let signed = presented.signed(&self.proven(self.side));
        self.say(CERTIFICATE_VERIFY, &signed);
    }

    /// `side`'s Finished over what was said until now.
    fn finished(&self, side: Side) -> Vec<u8> {
        let hash = self.suite.hash;
        let said = hash.of(&[&self.said]);
        let (label, secret) = match side {
            Side::Client => ("client finished", &self.secrets.client),
            Side::Server => ("server finished", &self.secrets.server),
        };
        match self.suite.speaks {
            Speaks::Tls12 => hash.prf(&self.secrets.master, label, &[&said], 12),
            Speaks::Tls13 => {
                let key = hash.expand(secret, "finished", &[], hash.len());
                hash.hmac(&key, &[&said])
            }
        }
    }

    /// TLS 1.2's master secret in place of the shared one (RFC 7627 4), and
    /// the keys of what the other side sends next.
    fn master(&mut self) {
        let hash = self.suite.hash;
        let said = hash.of(&[&self.said]);
        let label = "extended master secret";
        self.secrets.master = hash.prf(&self.secrets.master, label, &[&said], 48);
        let other = match self.side {
            Side::Client => Side::Server,
            Side::Server => Side::Client,
        };
        self.next_reader = Some(self.keys_tls12(other));
    }

    fn keys_tls12(&self, side: Side) -> Keys {
        let randoms: [&[u8]; 2] = [&self.secrets.server_random, &self.secrets.client_random];
        let key = self.suite.cipher.key();
        let iv = match self.suite.cipher {
            Cipher::ChaCha20 => 12,
            Cipher::Aes128 | Cipher::Aes256 => 4,
        };
        let master = &self.secrets.master;
        let length = 2 * (key + iv);
        let block = self
            .suite
            .hash
            .prf(master, "key expansion", &randoms, length);
        let (keys, ivs) = block.split_at(2 * key);
        let at = match side {
            Side::Client => 0,
            Side::Server => 1,
        };
        Keys::tls12(self.suite, &keys[at * key..][..key], &ivs[at * iv..][..iv])
    }

    fn finish_tls12(&mut self) {
        self.change_cipher_spec();
        self.writer = Some(self.keys_tls12(self.side));
        let finished = self.finished(self.side);
        self.say(FINISHED, &finished);
    }
}

/// Those of the signature_algorithms in a message's extensions.
fn schemes(extensions: &[u8]) -> Vec<u16> {
    let mut value = find(extensions, 13).unwrap();
    let schemes = take_run(&mut value, 2);
    let (schemes, _) = schemes.as_chunks::<2>();
    schemes.iter().map(|n| u16::from_be_bytes(*n)).collect()
}

/// The P-256 key of a Certificate's first one, by the form it has in all of
/// this crate's: a BIT STRING of an uncompressed point.
fn public_key(body: &[u8]) -> Vec<u8> {
    let start = [3, 0x42, 0, 4];
    let at = body.windows(4).position(|bytes| bytes == start).unwrap();
    body[at + 3..at + 68].to_vec()
}
