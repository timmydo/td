//! Test-only local identity shared by TLS consumers.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
use std::sync::Arc;
use td_crypto::{Crypto, P256Key, Provider, ServerIdentity, P256_PKCS8_CAPACITY};

#[path = "tls_certificate_fixture.rs"]
pub(crate) mod certificate_fixture;
use certificate_fixture::certificate_names;
pub(crate) use certificate_fixture::pem;

pub(crate) fn certificate(key: &P256Key, signer: &P256Key, ca: bool) -> Vec<u8> {
    certificate_with_serial(key, signer, ca, if ca { 1 } else { 2 })
}
pub(crate) fn certificate_with_serial(
    key: &P256Key,
    signer: &P256Key,
    ca: bool,
    serial: u8,
) -> Vec<u8> {
    certificate_names(key, signer, ca, serial, &["localhost"], false)
}
pub(crate) fn identity_material() -> (Arc<ServerIdentity>, Vec<u8>) {
    let provider = Provider;
    let mut raw = [0; P256_PKCS8_CAPACITY];
    let count = provider.generate_p256(&mut raw).unwrap();
    let root = provider.load_p256(&raw[..count]).unwrap();
    let ca = pem("CERTIFICATE", &certificate(&root, &root, true));
    let count = provider.generate_p256(&mut raw).unwrap();
    let key = provider.load_p256(&raw[..count]).unwrap();
    let leaf = pem("CERTIFICATE", &certificate(&key, &root, false));
    let identity = Arc::new(
        ServerIdentity::from_pem(
            &[leaf, ca.clone()].concat(),
            &pem("PRIVATE KEY", &raw[..count]),
            &["localhost"],
            Some(1_800_000_000),
        )
        .unwrap(),
    );
    (identity, ca)
}
