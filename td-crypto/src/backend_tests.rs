//! Persisted P-256 keys that AWS-LC, the backend before td-primitives, wrote or
//! checked. It is outside every closure now, so these fixtures, generated while
//! it was the backend, keep that compatibility pinned (td-mta/IMPLEMENTATION.md
//! F04). Its signatures and certificate paths are td-x509's tests' to judge.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
use crate::certificate_fixtures::{self as f, oracle_verifies, unhex};
use crate::{Crypto, Provider, P256_PKCS8_CAPACITY};
use td_primitives::ec::p256;
use td_primitives::sha::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
/// Keys AWS-LC generated: PKCS#8, public point, message, AWS-LC's raw r || s
/// signature through this facade, and its DER signature.
const AWS_LC_KEYS: &str = include_str!("fixtures/aws_lc_keys.txt");
/// Keys written in this backend's generated shape, from td-primitives scalars,
/// with td-primitives' DER signatures. AWS-LC loaded each to the same public
/// point and verified each signature when they were written.
const TD_KEYS: &str = include_str!("fixtures/td_keys.txt");
fn rows(text: &str, tag: &str) -> Vec<Vec<Vec<u8>>> {
    text.lines()
        .filter_map(|line| line.strip_prefix(tag))
        .map(|line| line.split(' ').map(unhex).collect())
        .collect()
}

fn fixed_verifies(public: &[u8; 65], message: &[u8], fixed: &[u8; 64]) -> bool {
    let der = f::seq(&[der_integer(&fixed[..32]), der_integer(&fixed[32..])]);
    oracle_verifies(public, message, &der)
}

fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let trimmed: Vec<u8> = bytes.iter().copied().skip_while(|b| *b == 0).collect();
    let mut body = Vec::new();
    if trimmed.first().is_some_and(|b| b & 0x80 != 0) {
        body.push(0);
    }
    body.extend_from_slice(&trimmed);
    f::der(2, &body)
}

fn tlv(tag: u8, bytes: &[u8]) -> Vec<u8> {
    let mut output = vec![tag];
    if bytes.len() >= 128 {
        output.push(0x81);
    }
    output.push(u8::try_from(bytes.len()).unwrap());
    output.extend_from_slice(bytes);
    output
}

/// td-crypto's four accepted shapes: optional inner curve, optional public.
fn shape(scalar: &[u8; 32], parameters: bool, public: Option<&[u8]>) -> Vec<u8> {
    let mut key = unhex("020101");
    key.extend(tlv(0x04, scalar));
    if parameters {
        key.extend(unhex("a00a06082a8648ce3d030107"));
    }
    if let Some(public) = public {
        let mut bits = vec![0];
        bits.extend_from_slice(public);
        key.extend(tlv(0xa1, &tlv(0x03, &bits)));
    }
    let mut info = unhex("020100301306072a8648ce3d020106082a8648ce3d030107");
    info.extend(tlv(0x04, &tlv(0x30, &key)));
    tlv(0x30, &info)
}

fn scalar(document: &[u8]) -> [u8; 32] {
    *crate::pkcs8::parse(document).unwrap().scalar
}

/// Keys AWS-LC wrote load here in all four accepted shapes, to its public
/// point; its signatures verify under td-fido's independent verifier and
/// td-primitives; this backend's signatures with them verify under the oracle.
#[test]
fn keys_aws_lc_wrote_load_and_sign_here() -> Result<()> {
    let keys = rows(AWS_LC_KEYS, "KEY ");
    assert_eq!(keys.len(), 4);
    for row in keys {
        let [document, public, message, fixed, der] = &row[..] else {
            panic!("malformed key row");
        };
        let public: [u8; 65] = public[..].try_into()?;
        let fixed: [u8; 64] = fixed[..].try_into()?;
        assert_eq!(document.len(), 138);
        assert!(fixed_verifies(&public, message, &fixed));
        assert!(oracle_verifies(&public, message, der));
        assert!(p256::verify(&public, &Sha256::digest(message), der).is_ok());
        let secret = scalar(document);
        for (parameters, included, length) in [
            (false, false, 67),
            (true, false, 79),
            (false, true, 138),
            (true, true, 150),
        ] {
            let bytes = shape(&secret, parameters, included.then_some(&public[..]));
            assert_eq!(bytes.len(), length);
            if length == 138 {
                assert_eq!(&bytes, document);
            }
            let key = Provider.load_p256(&bytes)?;
            let mut loaded = [0u8; 65];
            Provider.p256_public(&key, &mut loaded)?;
            assert_eq!(loaded, public, "{length}-byte shape");
            let mut signature = [0u8; 64];
            Provider.sign_es256(&key, message, &mut signature)?;
            assert!(fixed_verifies(&public, message, &signature));
            let mut changed = message.clone();
            changed.push(0);
            assert!(!fixed_verifies(&public, &changed, &signature));
        }
    }
    Ok(())
}

/// The other direction: documents in this backend's generated shape, which
/// AWS-LC loaded to the same points and whose td-primitives signatures it
/// verified, load here; and a document generated now has that same layout
/// around its scalar and point.
#[test]
fn keys_written_here_have_the_shape_aws_lc_loaded() -> Result<()> {
    let keys = rows(TD_KEYS, "KEY ");
    assert_eq!(keys.len(), 4);
    for row in keys {
        let [document, public, message, der] = &row[..] else {
            panic!("malformed key row");
        };
        let public: [u8; 65] = public[..].try_into()?;
        let key = Provider.load_p256(document)?;
        let mut loaded = [0u8; 65];
        Provider.p256_public(&key, &mut loaded)?;
        assert_eq!(loaded, public);
        assert!(oracle_verifies(&public, message, der));
        assert_eq!(
            &shape(&scalar(document), false, Some(&public[..])),
            document
        );
    }
    let mut generated = [0u8; P256_PKCS8_CAPACITY];
    let length = Provider.generate_p256(&mut generated)?;
    let generated = &generated[..length];
    let key = Provider.load_p256(generated)?;
    let mut public = [0u8; 65];
    Provider.p256_public(&key, &mut public)?;
    assert_eq!(
        shape(&scalar(generated), false, Some(&public[..])),
        generated
    );
    Ok(())
}

/// The scalar and embedded-point checks pkcs8::validate leaves to the loader:
/// a scalar outside 1..n-1 and another key's point are refused in every shape
/// that can hold them, as AWS-LC refused them.
#[test]
fn the_loader_checks_scalar_range_and_embedded_point() -> Result<()> {
    let n: [u8; 32] = unhex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551")
        .try_into()
        .unwrap();
    let mut n_minus_1 = n;
    n_minus_1[31] -= 1;
    let mut n_plus_1 = n;
    n_plus_1[31] += 1;
    let mut one = [0u8; 32];
    one[31] = 1;
    let shapes = [(false, false), (true, false), (false, true), (true, true)];
    let generator = p256::SecretKey::from_bytes(&one)?.public_key()?;
    for (secret, admitted) in [
        ([0u8; 32], false),
        (one, true),
        (n_minus_1, true),
        (n, false),
        (n_plus_1, false),
        ([0xff; 32], false),
    ] {
        let point = match p256::SecretKey::from_bytes(&secret) {
            Ok(key) => key.public_key()?,
            Err(_) => generator,
        };
        for (parameters, included) in shapes {
            let document = shape(&secret, parameters, included.then_some(point.as_slice()));
            crate::pkcs8::validate(&document)?;
            let context = format!("{} bytes, {secret:02x?}", document.len());
            match Provider.load_p256(&document) {
                Ok(key) => {
                    assert!(admitted, "{context}");
                    let mut public = [0u8; 65];
                    Provider.p256_public(&key, &mut public)?;
                    assert_eq!(public, point, "{context}");
                }
                Err(error) => {
                    assert!(!admitted, "{context}");
                    assert_eq!(error, crate::Error::Invalid, "{context}");
                }
            }
        }
    }
    let secret = scalar(&f::TestKey::generate_pkcs8()?);
    let other = *f::TestKey::generate().public_key();
    for parameters in [false, true] {
        let document = shape(&secret, parameters, Some(&other));
        crate::pkcs8::validate(&document)?;
        assert_eq!(
            Provider.load_p256(&document).err(),
            Some(crate::Error::Invalid)
        );
    }
    Ok(())
}
