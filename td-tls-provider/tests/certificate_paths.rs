//! td-x509 held to rustls-webpki: one verdict on every path in td-x509's own
//! table, but for those the table marks as td being stricter. The sources are
//! mounted rather than depended on, as this crate's manifest and lock are
//! pinned (builder/src/crypto_policy.rs).
#![allow(clippy::unwrap_used, clippy::indexing_slicing, dead_code)]

extern crate self as td_x509;

#[path = "../../td-x509/tests/mint/cases.rs"]
mod cases;
#[path = "../../td-x509/tests/mint/mod.rs"]
mod mint;
#[path = "../../td-x509/src/lib.rs"]
mod mounted;

use cases::{Case, NOW};
pub use mounted::*;
use rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::{ParsedCertificate, WebPkiClientVerifier};
use rustls::{CertificateError, RootCertStore};
use std::sync::Arc;
use std::time::Duration;

fn webpki(case: &Case) -> Result<(), rustls::Error> {
    let mut roots = RootCertStore::empty();
    for anchor in &case.anchors {
        roots.add(CertificateDer::from(anchor.clone()))?;
    }
    let mut chain = case.chain.iter().cloned().map(CertificateDer::from);
    let leaf = chain.next().unwrap();
    let others: Vec<_> = chain.collect();
    let now = UnixTime::since_unix_epoch(Duration::from_secs(case.now));
    let provider = td_tls_provider::shared();
    if case.client {
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build();
        return verifier
            .unwrap()
            .verify_client_cert(&leaf, &others, now)
            .map(|_| ());
    }
    let parsed = ParsedCertificate::try_from(&leaf)?;
    let algorithms = provider.signature_verification_algorithms.all;
    verify_server_cert_signed_by_trust_anchor(&parsed, &roots, &others, now, algorithms)?;
    verify_server_name(&parsed, &case.server.try_into().unwrap())
}

fn td(case: &Case) -> Result<(), X509Error> {
    let anchors: Vec<_> = case
        .anchors
        .iter()
        .map(|der| Anchor::from_certificate(der).unwrap())
        .collect();
    let chain = Chain::parse(case.chain.iter().map(Vec::as_slice))?;
    if case.client {
        return chain
            .verify_client(Anchors::Listed(&anchors), case.now)
            .map(|_| ());
    }
    let name = ServerName::parse(case.server)?;
    chain
        .verify_server(Anchors::Listed(&anchors), &name, case.now)
        .map(|_| ())
}

#[test]
fn both_judge_every_path_alike() {
    let mut wrong = vec![];
    for case in cases::cases() {
        let (ours, theirs) = (td(&case), webpki(&case));
        assert_eq!(ours, case.expected, "{}", case.about);
        let expected = ours.is_ok() || case.strict;
        if theirs.is_ok() != expected {
            wrong.push((case.about, ours, theirs));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Names alone, over what a certificate may hold and a program may ask for.
#[test]
fn both_match_every_name_alike() {
    let labels = ["a", "b", "example", "A", "x_y", "1", "xn--a"];
    let mut asked: Vec<String> = vec!["localhost".into(), "192.0.2.7".into(), "::1".into()];
    let mut held: Vec<String> = vec!["*".into(), "localhost".into(), "".into(), ".".into()];
    for one in labels {
        for two in labels {
            asked.push(format!("{one}.{two}.example"));
            held.push(format!("{one}.{two}.example"));
            held.push(format!("*.{two}.example"));
            held.push(format!("{one}*.{two}.example"));
            held.push(format!("{one}.*.example"));
            held.push(format!("{one}.{two}.example."));
        }
    }
    let mut compared = 0;
    for held in &held {
        let leaf = mint::Cert {
            extensions: vec![mint::alternative_names(&[mint::dns(held)])],
            ..mint::Cert::leaf("root", 9)
        }
        .der();
        let ours = Certificate::parse(&leaf).unwrap();
        let leaf = CertificateDer::from(leaf.clone());
        let theirs = ParsedCertificate::try_from(&leaf).unwrap();
        for asked in &asked {
            let ours = ours.check_name(&ServerName::parse(asked).unwrap());
            let theirs = verify_server_name(&theirs, &asked.as_str().try_into().unwrap());
            assert_eq!(ours.is_ok(), theirs.is_ok(), "held {held:?} asked {asked}");
            compared += 1;
        }
    }
    assert!(compared > 10_000);
}

/// A table whose rustls half refused everything would agree too often.
#[test]
fn webpki_takes_the_plain_path() {
    let case = &cases::cases()[0];
    assert_eq!(case.now, NOW);
    assert_eq!(webpki(case), Ok(()));
    let expired = Case {
        now: 2_524_608_000,
        ..cases::cases().swap_remove(0)
    };
    assert!(matches!(
        webpki(&expired),
        Err(rustls::Error::InvalidCertificate(
            CertificateError::Expired | CertificateError::ExpiredContext { .. }
        ))
    ));
}
