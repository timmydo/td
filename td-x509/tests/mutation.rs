//! Certificates, chains and names damaged at random, always the same way.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, dead_code)]

#[path = "mint/cases.rs"]
mod cases;
mod mint;
#[path = "mint/mutate.rs"]
mod mutate;

use mutate::Mutator;
use td_x509::{
    Anchor, Anchors, Certificate, Chain, Element, Purpose, Reader, ServerName, X509Error as Error,
};

/// Each some seconds with overflow checks on.
const CERTIFICATES: usize = 400_000;
const CHAINS: usize = 4_000;
const NAMES: usize = 400_000;

/// Every distinct certificate of the case table.
fn certificates() -> Vec<Vec<u8>> {
    let mut all: Vec<_> = cases::cases()
        .into_iter()
        .flat_map(|case| [case.chain, case.anchors].concat())
        .collect();
    all.sort();
    all.dedup();
    assert!(all.len() > 50);
    all
}

/// One that parses is a whole element, and every question about it returns.
fn hold(bytes: &[u8]) -> bool {
    let name = ServerName::parse("host.example").unwrap();
    let anchor = Anchor::from_certificate(bytes);
    let named = Anchor::from_named(bytes);
    if let Ok(anchor) = &anchor {
        let said = |of: &Anchor<'_>| (of.key().to_vec(), of.path_length());
        assert_eq!(named.as_ref().map(said), Ok(said(anchor)));
    }
    let Ok(certificate) = Certificate::parse(bytes) else {
        assert!(anchor.is_err());
        return false;
    };
    let mut reader = Reader::new(bytes);
    let Element { encoded, .. } = reader.any().unwrap();
    assert!(encoded == bytes && reader.is_empty());
    let _ = certificate.check_name(&name);
    let _ = certificate.check_time(cases::NOW);
    let _ = certificate.check_leaf_usage(Purpose::Client);
    if let Ok(anchor) = anchor {
        assert!(!anchor.subject().is_empty());
        let ends = [Purpose::Server, Purpose::Client];
        let allowed = ends.map(|end| certificate.check_authority_usage(end).is_ok());
        assert!(allowed.contains(&true));
        assert!(certificate.public_key().is_ok());
    }
    true
}

#[test]
fn damaged_certificates_are_survived() {
    let whole = certificates();
    let mut mutator = Mutator::new(0x7d50_9001);
    let mut parsed = 0;
    let mut bytes = vec![];
    for _ in 0..CERTIFICATES {
        bytes.clone_from(&whole[mutator.below(whole.len())]);
        let other = &whole[mutator.below(whole.len())];
        mutator.damage(&mut bytes, other);
        parsed += usize::from(hold(&bytes));
    }
    // Enough get past the first checks for the later ones to be reached.
    assert!(parsed > CERTIFICATES / 50, "{parsed}");
}

/// A damaged chain is taken only if what was signed is as it was.
#[test]
fn damaged_chains_prove_nothing_new() {
    let whole = certificates();
    let cases: Vec<_> = cases::cases()
        .into_iter()
        .filter(|case| case.expected.is_ok() && !case.client)
        .collect();
    let mut mutator = Mutator::new(0x7d50_9002);
    let (mut taken, mut refused) = (0, 0);
    for _ in 0..CHAINS {
        let case = &cases[mutator.below(cases.len())];
        let mut chain = case.chain.clone();
        let at = mutator.below(chain.len());
        let other = &whole[mutator.below(whole.len())];
        mutator.damage(&mut chain[at], other);
        let anchors: Vec<_> = case
            .anchors
            .iter()
            .map(|der| Anchor::from_certificate(der).unwrap())
            .collect();
        let name = ServerName::parse(case.server).unwrap();
        let judged = Chain::parse(chain.iter().map(Vec::as_slice)).and_then(|chain| {
            chain
                .verify_server(Anchors::Listed(&anchors), &name, case.now)
                .map(|_| ())
        });
        match judged {
            Err(error) => {
                assert_ne!(error, Error::Limit);
                refused += 1;
            }
            Ok(()) => {
                // Another of the table's own leaves, or this one.
                assert!(whole.contains(&chain[0]), "{case}", case = case.about);
                taken += 1;
            }
        }
    }
    assert!(
        taken > CHAINS / 50 && refused > CHAINS / 2,
        "{taken} {refused}"
    );
}

#[test]
fn damaged_names_are_survived() {
    let whole = [
        "www.host.example.",
        "192.0.2.7",
        "2001:db8::7",
        "xn--a_b.x-y.z1",
    ];
    let certificate = certificates();
    let certificate = Certificate::parse(&certificate[0]).unwrap();
    let mut mutator = Mutator::new(0x7d50_9003);
    let mut parsed = 0;
    let mut bytes = vec![];
    for _ in 0..NAMES {
        bytes.clear();
        bytes.extend(whole[mutator.below(whole.len())].bytes());
        let other = whole[mutator.below(whole.len())];
        mutator.damage(&mut bytes, other.as_bytes());
        let text = String::from_utf8_lossy(&bytes);
        if let Ok(name) = ServerName::parse(&text) {
            parsed += 1;
            assert!(text.is_ascii() && text.len() <= 254);
            let _ = certificate.check_name(&name);
        }
    }
    assert!(parsed > NAMES / 50, "{parsed}");
}
