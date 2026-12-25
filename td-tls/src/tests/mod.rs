//! The handshake as a whole, for tests that look inside it.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

mod client;
#[allow(dead_code)]
#[path = "../../../td-x509/tests/mint/mod.rs"]
mod mint;
#[path = "../../../td-x509/tests/mint/mutate.rs"]
mod mutate;
mod mutation;
mod server;
mod trace;

use super::record::{self, Kind, Opener, Sealer, OVERHEAD};
use super::suite::Suite;
use mint::Cert;
use mutate::Mutator;
use std::sync::OnceLock;

const NOW: u64 = 1_893_456_000;
const SUITE: Suite = Suite::ChaCha20Poly1305Sha256;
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

/// How often a test with random damage goes round: less where td-tls-provider
/// mounts these sources, which it builds without optimisation.
const fn rounds(here: usize) -> usize {
    if env!("CARGO_PKG_NAME").len() == "td-tls".len() {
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
    let mut out = vec![0; content.len() + OVERHEAD];
    sealer.seal(kind, content, &mut out).unwrap();
    out
}

fn open(opener: &mut Opener, record: &[u8]) -> (Kind, Vec<u8>) {
    let mut record = record.to_vec();
    let (_, header, body) = record::split(&mut record).unwrap();
    let (kind, content) = opener.open(&header, body).unwrap();
    (kind, content.to_vec())
}
