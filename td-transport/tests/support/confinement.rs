//! Test-only source guards shared by the transport consumers.
#![allow(clippy::unwrap_used)]
use td_crypto::Digest;

pub fn words(source: &str, word: &str) -> usize {
    source
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|token| *token == word)
        .count()
}

#[allow(dead_code)] // Some consumers guard call sites only.
pub fn fingerprint(source: &str, expected: &str) {
    use std::fmt::Write;
    let mut digest = td_crypto::Sha256::try_new().unwrap();
    digest.update(source.as_bytes()).unwrap();
    let mut hex = String::new();
    for byte in digest.finish().unwrap() {
        write!(&mut hex, "{byte:02x}").unwrap();
    }
    assert_eq!(
        hex, expected,
        "review the full confined surface before repinning"
    );
}
