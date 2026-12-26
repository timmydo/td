//! The handshake as a whole, for tests that look inside it.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod client;
mod client_tls12;
mod forms;
#[allow(dead_code)]
#[path = "../../../td-x509/tests/mint/mod.rs"]
mod mint;
#[path = "../../../td-x509/tests/mint/mutate.rs"]
mod mutate;
mod mutation;
mod room;
mod server;
mod server_tls12;
#[path = "../../../td-x509/tests/mint/sign.rs"]
mod sign;
mod trace;

use super::connection::{Connection, Received};
use super::record::{self, Kind, Opener, Sealer, OVERHEAD_TLS12};
use super::suite::Suite;
use super::Error;
use mint::Cert;
use mutate::Mutator;
use sign::{Hash, How, Key};
use std::sync::OnceLock;

const NOW: u64 = 1_893_456_000;
const SUITE: Suite = Suite::ChaCha20Poly1305Sha256;

/// Each kind of CertificateVerify a peer may make, and its scheme.
const SIGNATURES: &[(Key, How, u16)] = &[
    (Key::P256, How::Ecdsa(Hash::Sha256), 0x0403),
    (Key::P384, How::Ecdsa(Hash::Sha384), 0x0503),
    (Key::P521, How::Ecdsa(Hash::Sha512), 0x0603),
    (Key::Ed25519, How::Ed25519, 0x0807),
    (Key::Rsa, How::Pss(Hash::Sha256, 32), 0x0804),
    (Key::Rsa, How::Pss(Hash::Sha384, 48), 0x0805),
    (Key::Rsa, How::Pss(Hash::Sha512, 64), 0x0806),
];

/// Sound signatures that are not for TLS 1.3, or not what they are called.
const MISUSED: &[(Key, How, u16, Error)] = &[
    // PKCS#1 v1.5.
    (Key::Rsa, How::Pkcs1(Hash::Sha256), 0x0401, Error::Illegal),
    (Key::Rsa, How::Pkcs1(Hash::Sha384), 0x0501, Error::Illegal),
    (Key::Rsa, How::Pkcs1(Hash::Sha512), 0x0601, Error::Illegal),
    (Key::Rsa, How::Pkcs1(Hash::Sha256), 0x0804, Error::Signature),
    // A curve with another's hash.
    (Key::P256, How::Ecdsa(Hash::Sha384), 0x0503, Error::Illegal),
    (Key::P256, How::Ecdsa(Hash::Sha512), 0x0603, Error::Illegal),
    (Key::P384, How::Ecdsa(Hash::Sha256), 0x0403, Error::Illegal),
    (Key::P384, How::Ecdsa(Hash::Sha512), 0x0603, Error::Illegal),
    (Key::P521, How::Ecdsa(Hash::Sha256), 0x0403, Error::Illegal),
    (Key::P521, How::Ecdsa(Hash::Sha384), 0x0503, Error::Illegal),
    (
        Key::P384,
        How::Ecdsa(Hash::Sha256),
        0x0503,
        Error::Signature,
    ),
    // A salt of another length than the hash.
    (
        Key::Rsa,
        How::Pss(Hash::Sha256, 0),
        0x0804,
        Error::Signature,
    ),
    (
        Key::Rsa,
        How::Pss(Hash::Sha256, 20),
        0x0804,
        Error::Signature,
    ),
    (
        Key::Rsa,
        How::Pss(Hash::Sha256, 33),
        0x0804,
        Error::Signature,
    ),
    (
        Key::Rsa,
        How::Pss(Hash::Sha256, 222),
        0x0804,
        Error::Signature,
    ),
    (
        Key::Rsa,
        How::Pss(Hash::Sha512, 32),
        0x0806,
        Error::Signature,
    ),
    // Another hash than the scheme's.
    (
        Key::Rsa,
        How::Pss(Hash::Sha384, 48),
        0x0804,
        Error::Signature,
    ),
    (
        Key::Rsa,
        How::Pss(Hash::Sha256, 32),
        0x0805,
        Error::Signature,
    ),
    // Another family's scheme, and one td does not offer.
    (Key::Rsa, How::Pss(Hash::Sha256, 32), 0x0403, Error::Illegal),
    (Key::Rsa, How::Pss(Hash::Sha256, 32), 0x0809, Error::Illegal),
    (Key::Ed25519, How::Ed25519, 0x0403, Error::Illegal),
    (Key::Ed25519, How::Ed25519, 0x0804, Error::Illegal),
    (Key::P256, How::Ecdsa(Hash::Sha256), 0x0807, Error::Illegal),
];

/// The chain of host.example with this key.
fn chain_of(key: Key) -> Vec<Vec<u8>> {
    let leaf = Cert {
        public: Some(key.public()),
        ..Cert::leaf("middle", 8)
    };
    vec![leaf.der(), chain().remove(1)]
}
/// Where a hello's session is: record and message headers, version, random,
/// and its length.
const SESSION: usize = 5 + 4 + 2 + 32 + 1;

fn message(kind: u8, body: &[u8]) -> Vec<u8> {
    let length = (body.len() as u32).to_be_bytes();
    [&[kind], &length[1..], body].concat()
}

/// A run behind a length of `width` bytes.
fn run(width: usize, bytes: &[u8]) -> Vec<u8> {
    let length = (bytes.len() as u32).to_be_bytes();
    [&length[4 - width..], bytes].concat()
}

fn extension(kind: u16, value: &[u8]) -> Vec<u8> {
    [&kind.to_be_bytes()[..], &run(2, value)].concat()
}

/// Of host.example, whose key is number 1, under the root of key 9.
fn chain() -> Vec<Vec<u8>> {
    static CHAIN: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    let make = || {
        vec![
            Cert::leaf("middle", 8).der(),
            Cert::authority("middle", 8, "root", 9).der(),
        ]
    };
    CHAIN.get_or_init(make).clone()
}

fn root() -> &'static [u8] {
    static ROOT: OnceLock<Vec<u8>> = OnceLock::new();
    ROOT.get_or_init(|| Cert::authority("root", 9, "root", 9).der())
}

/// Not where td-tls-provider mounts these sources, which it builds without
/// optimisation.
const HERE: bool = env!("CARGO_PKG_NAME").len() == "td-tls".len();

/// How often a test with random damage goes round.
const fn rounds(here: usize) -> usize {
    if HERE {
        here
    } else {
        here / 50
    }
}

/// Let a message by, or damage it if it is the one.
fn damage(plan: &mut Option<(usize, Mutator)>, message: &mut Vec<u8>) {
    match plan.take() {
        Some((0, mut mutator)) => {
            let other = chain().concat();
            mutator.damage(message, &other);
        }
        Some((more, mutator)) => *plan = Some((more - 1, mutator)),
        None => {}
    }
}

/// DESIGN.md's table of a peer's alerts, by what is known of its version when
/// the alert comes: nothing, and TLS 1.3 or 1.2 follows, or that it is one of
/// them. `Ok` is an alert that is passed over.
struct Alerts {
    before_tls13: Result<(), Error>,
    before_tls12: Result<(), Error>,
    tls13: Result<(), Error>,
    tls12: Result<(), Error>,
}

fn alerts() -> Vec<(Vec<u8>, Alerts)> {
    let row = |content: &[u8], [before_tls13, before_tls12, tls13, tls12]: [_; 4]| {
        let alerts = Alerts {
            before_tls13,
            before_tls12,
            tls13,
            tls12,
        };
        (content.to_vec(), alerts)
    };
    let (passed, closed) = (Ok(()), Err(Error::Closed));
    let told = |code| Err(Error::Alert(code));
    let mut rows = vec![
        // close_notify and user_canceled, which are no errors.
        row(&[1, 0], [closed; 4]),
        row(&[2, 0], [told(0), told(0), closed, told(0)]),
        row(&[1, 90], [passed; 4]),
        row(&[2, 90], [told(90), told(90), passed, told(90)]),
        row(&[], [Err(Error::Unexpected); 4]),
        row(&[1], [Err(Error::Decode); 4]),
        row(&[1, 0, 0], [Err(Error::Decode); 4]),
        row(&[1, 112, 1, 0], [Err(Error::Decode); 4]),
    ];
    // Errors, among them ones TLS 1.2 has always fatal, and one unknown.
    for code in [10, 40, 80, 100, 112, 255] {
        let warned = [told(code), passed, told(code), passed];
        rows.push(row(&[1, code], warned));
        rows.push(row(&[2, code], [told(code); 4]));
    }
    for level in [0, 3, 255] {
        for code in [0, 90, 40] {
            rows.push(row(&[level, code], [Err(Error::Illegal); 4]));
        }
    }
    rows
}

/// The records in what one side sent.
fn records(mut bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut all = vec![];
    while !bytes.is_empty() {
        let length = record::frame(bytes).unwrap().unwrap();
        all.push(bytes[..length].to_vec());
        bytes = &bytes[length..];
    }
    all
}

fn seal(sealer: &mut Sealer, kind: Kind, content: &[u8]) -> Vec<u8> {
    let mut out = vec![0; content.len() + OVERHEAD_TLS12];
    let length = sealer.seal(kind, content, &mut out).unwrap();
    out.truncate(length);
    out
}

fn open(opener: &mut Opener, record: &[u8]) -> (Kind, Vec<u8>) {
    let mut record = record.to_vec();
    let (outer, header, body) = record::split(&mut record).unwrap();
    let (kind, content) = opener.open(outer, &header, body).unwrap();
    (kind, content.to_vec())
}

/// Lend a connection one record, for its data if it has any.
fn deliver(connection: &mut Connection, record: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    let mut record = record.to_vec();
    match connection.receive(&mut record, &mut [0; 64]) {
        Ok(Received::Data(data)) => Ok(Some(data.to_vec())),
        Ok(Received::Answer(_) | Received::Nothing) => Ok(None),
        Ok(Received::Closed) => Err(Error::Closed),
        Err(failure) => Err(failure.error),
    }
}
