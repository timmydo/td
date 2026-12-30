//! Signatures that AWS-LC made while it was td's backend, and rows written with
//! Python's big integers (signature_answers.py), under each algorithm and kind
//! of key: taken by the signer's own alone, an EC key uncompressed or
//! compressed and in no other form, and no refused row by any. AWS-LC gave the
//! same answers but for one: it took the signature under Ed25519's identity
//! key, which is of small order.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use td_x509::{Algorithm as A, PublicKey};

const AWS_LC: &str = include_str!("../../td-crypto/src/fixtures/aws_lc_signatures.txt");
const ANSWERS: &str = include_str!("signature_answers.txt");

type Family = fn(&[u8]) -> Option<PublicKey<'_>>;
const P256: Family = |key| Some(PublicKey::P256(key));
const P384: Family = |key| Some(PublicKey::P384(key));
const P521: Family = |key| Some(PublicKey::P521(key));
const ED25519: Family = |key| key.try_into().ok().map(PublicKey::Ed25519);
const RSA: Family = |key| Some(PublicKey::Rsa(key));

const VERIFIERS: &[(&str, Family, A)] = &[
    ("ECDSA_P256_SHA256", P256, A::EcdsaSha256),
    ("ECDSA_P256_SHA384", P256, A::EcdsaSha384),
    ("ECDSA_P256_SHA512", P256, A::EcdsaSha512),
    ("ECDSA_P384_SHA256", P384, A::EcdsaSha256),
    ("ECDSA_P384_SHA384", P384, A::EcdsaSha384),
    ("ECDSA_P384_SHA512", P384, A::EcdsaSha512),
    ("ECDSA_P521_SHA256", P521, A::EcdsaSha256),
    ("ECDSA_P521_SHA384", P521, A::EcdsaSha384),
    ("ECDSA_P521_SHA512", P521, A::EcdsaSha512),
    ("ED25519", ED25519, A::Ed25519),
    ("RSA_PSS_SHA256", RSA, A::RsaPssSha256),
    ("RSA_PSS_SHA384", RSA, A::RsaPssSha384),
    ("RSA_PSS_SHA512", RSA, A::RsaPssSha512),
    ("RSA_PKCS1_SHA256", RSA, A::RsaPkcs1Sha256),
    ("RSA_PKCS1_SHA384", RSA, A::RsaPkcs1Sha384),
    ("RSA_PKCS1_SHA512", RSA, A::RsaPkcs1Sha512),
];

fn unhex(text: &str) -> Vec<u8> {
    let pairs = text.as_bytes().chunks(2);
    pairs
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

struct Signed {
    label: String,
    name: &'static str,
    public: Vec<u8>,
    message: Vec<u8>,
    signature: Vec<u8>,
}

fn signatures(text: &'static str, source: &str) -> Vec<Signed> {
    text.lines()
        .filter(|line| !line.starts_with("PGP_"))
        .map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            let [name, public, message, signature] = fields[..] else {
                panic!("malformed row: {line}");
            };
            let known = VERIFIERS.iter().any(|(verifier, ..)| *verifier == name);
            assert_ne!(known, name.starts_with("REFUSED_"), "{name}");
            Signed {
                label: format!("{source} {name}"),
                name,
                public: unhex(public),
                message: unhex(message),
                signature: unhex(signature),
            }
        })
        .collect()
}

/// The forms of a key, and whether each is that key.
fn forms(public: &[u8]) -> Vec<(&'static str, Vec<u8>, bool)> {
    let mut forms = vec![("as signed", public.to_vec(), true)];
    if public.first() != Some(&4) {
        return forms;
    }
    let odd = public[public.len() - 1] & 1;
    let short = |first: u8| [&[first], &public[1..=public.len() / 2]].concat();
    forms.push(("compressed", short(2 | odd), true));
    forms.push(("compressed, other y", short(3 ^ odd), false));
    forms.push(("hybrid", [&[6 | odd], &public[1..]].concat(), false));
    forms.push(("infinity", vec![0], false));
    forms.push(("truncated", public[..public.len() - 1].to_vec(), false));
    forms
}

#[test]
fn each_signature_is_taken_by_its_own_algorithm_and_key_alone() {
    let mut inputs = signatures(AWS_LC, "AWS-LC");
    assert_eq!(inputs.len(), 12);
    inputs.extend(signatures(ANSWERS, "answer"));
    // ECDSA r or s of 0 or n or more, or not strict DER; RSA moduli outside
    // 2048..8192 bits, exponents of 1, even or over 33 bits; Ed25519 S >= L
    // and a small-order key.
    let refused = inputs
        .iter()
        .filter(|input| input.name.starts_with("REFUSED_"))
        .count();
    assert_eq!(refused, 15);
    for (name, family, algorithm) in VERIFIERS {
        let verify = |key: &[u8], message: &[u8], signature: &[u8]| {
            family(key).is_some_and(|key| key.verify(*algorithm, message, signature).is_ok())
        };
        let mut exercised = 0;
        for input in &inputs {
            for (form, key, right) in forms(&input.public) {
                let context = format!("{} under {name}, key {form}", input.label);
                let taken = verify(&key, &input.message, &input.signature);
                assert_eq!(taken, input.name == *name && right, "{context}");
                if !taken {
                    continue;
                }
                exercised += 1;
                let mut message = input.message.clone();
                message[0] ^= 1;
                assert!(!verify(&key, &message, &input.signature), "{context}");
                let last = input.signature.len() - 1;
                for at in [0, last / 2, last] {
                    let mut signature = input.signature.clone();
                    signature[at] ^= 0x10;
                    assert!(
                        !verify(&key, &input.message, &signature),
                        "{context}, changed signature byte {at}"
                    );
                }
            }
        }
        let least = if name.starts_with("ECDSA_") { 2 } else { 1 };
        assert!(exercised >= least, "{name} is not exercised");
    }
}

/// An ML-DSA-44 root and the P-256 leaf it signed, which AWS-LC wrote.
#[test]
fn a_path_signed_with_ml_dsa_is_not_taken() {
    let line = include_str!("../../td-crypto/src/fixtures/ml_dsa_path.txt");
    let fields: Vec<&str> = line.trim_end().split(' ').collect();
    let [_, "ML_DSA_44", root, leaf] = fields[..] else {
        panic!("malformed row: {line}");
    };
    let (root, leaf) = (unhex(root), unhex(leaf));
    let judged = td_x509::Chain::parse([&leaf[..]]).and_then(|chain| {
        let anchors = td_x509::Anchors::Certificates(&root);
        let name = td_x509::ServerName::parse("localhost")?;
        let judged = chain.verify_server(anchors, &name, 1_800_000_000);
        judged.map(|_| ())
    });
    // A root whose key td cannot use is passed over.
    assert_eq!(judged, Err(td_x509::X509Error::Untrusted));
}
