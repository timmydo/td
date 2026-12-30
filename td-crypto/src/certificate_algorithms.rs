//! The kinds of key a certificate may hold here, and the one form of each.
use crate::TlsError;
pub(super) const P256_KEY: &[u8] = &[
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d,
    0x03, 0x01, 0x07,
];
pub(super) const P384_KEY: &[u8] = &[
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x22,
];
pub(super) const P521_KEY: &[u8] = &[
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x23,
];
pub(super) const ED25519_KEY: &[u8] = &[0x06, 0x03, 0x2b, 0x65, 0x70];
pub(super) const RSA_KEY: &[u8] = &[
    0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
];
/// A DER element: tag, minimal definite length, then `parts` in order.
fn element(tag: u8, parts: &[&[u8]], out: &mut Vec<u8>) -> Result<(), TlsError> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let width = match length {
        0..=0x7f => 0,
        0x80..=0xff => 1,
        0x100..=0xffff => 2,
        _ => return Err(TlsError::Crypto),
    };
    out.try_reserve(2 + width + length)
        .map_err(|_| TlsError::Capacity)?;
    out.push(tag);
    if width == 0 {
        out.extend_from_slice(&[length as u8]);
    } else {
        out.push(0x80 | width as u8);
        out.extend_from_slice(
            length
                .to_be_bytes()
                .get(8 - width..)
                .ok_or(TlsError::Crypto)?,
        );
    }
    for part in parts {
        out.extend_from_slice(part);
    }
    Ok(())
}

/// SubjectPublicKeyInfo with the key's identifier and its canonical raw form:
/// an EC point validated on its curve and uncompressed, an Ed25519 key's 32
/// bytes, or an RSA key's minimal PKCS#1 encoding, validated by td-primitives
/// (2048 to 8192 bits, odd exponent of 3 to 33 bits). Compressed and
/// uncompressed aliases of one EC point therefore compare equal.
pub(super) fn canonical_key(
    certificate: &crate::certificate::Certificate<'_>,
) -> Result<Vec<u8>, TlsError> {
    use td_primitives::ec::{p256, p384, p521};
    let bytes = certificate.public_key;
    let ec_shape = |plain, compressed| match bytes.first() {
        Some(4) => bytes.len() == plain,
        Some(2 | 3) => bytes.len() == compressed,
        _ => false,
    };
    let invalid = |_| TlsError::Invalid;
    let mut point = [0u8; 133];
    let raw: &[u8] = match certificate.key_algorithm {
        P256_KEY if ec_shape(65, 33) => {
            let out = point.get_mut(..65).ok_or(TlsError::Crypto)?;
            out.copy_from_slice(&p256::uncompressed(bytes).map_err(invalid)?);
            out
        }
        P384_KEY if ec_shape(97, 49) => {
            let out = point.get_mut(..97).ok_or(TlsError::Crypto)?;
            out.copy_from_slice(&p384::uncompressed(bytes).map_err(invalid)?);
            out
        }
        P521_KEY if ec_shape(133, 67) => {
            point = p521::uncompressed(bytes).map_err(invalid)?;
            &point
        }
        // Compared here, not decoded. Verification is cofactorless and takes a
        // small-order key, which would verify a forgery of anyone's making, so
        // every spelling of one is refused. A mixed-order key is not small.
        ED25519_KEY => match <&[u8; 32]>::try_from(bytes) {
            Ok(key) if !td_primitives::curve25519::ed25519::is_small_order(key) => bytes,
            _ => return Err(TlsError::Invalid),
        },
        RSA_KEY => {
            certificate.rsa_size()?;
            td_primitives::rsa::PublicKey::from_der(bytes).map_err(invalid)?;
            bytes
        }
        _ => return Err(TlsError::Invalid),
    };
    let mut algorithm = Vec::new();
    element(0x30, &[certificate.key_algorithm], &mut algorithm)?;
    let mut key = Vec::new();
    element(0x03, &[&[0], raw], &mut key)?;
    let mut owned = Vec::new();
    element(0x30, &[&algorithm, &key], &mut owned)?;
    if owned.len() > crate::CERTIFICATE_DER_CAPACITY {
        return Err(TlsError::Crypto);
    }
    Ok(owned)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;

    /// Keys built with Python's big integers (fixtures/canonical_keys.py),
    /// independent of td-primitives: EC points valid, off the curve, with a
    /// coordinate of p, without a square root, hybrid, at infinity and
    /// truncated, in both forms; RSA keys at and past each modulus and
    /// exponent bound; Ed25519's fourteen small-order spellings, refused, and
    /// a prime-order, a mixed-order and an undecodable key, taken.
    #[test]
    fn certificate_key_admission_known_answers() {
        let mut canonical = std::collections::BTreeMap::new();
        let mut rows = 0;
        for line in include_str!("fixtures/canonical_keys.txt").lines() {
            let fields: Vec<&str> = line.split(' ').collect();
            let [name, form, verdict, group, key] = fields[..] else {
                panic!("malformed row: {line}");
            };
            let key = crate::certificate_fixtures::unhex(key);
            let algorithm = match name {
                "P256" => P256_KEY,
                "P384" => P384_KEY,
                "P521" => P521_KEY,
                "RSA" => RSA_KEY,
                "Ed25519" => ED25519_KEY,
                _ => panic!("unknown algorithm {name}"),
            };
            let certificate = crate::certificate::Certificate::for_key(algorithm, &key);
            let result = canonical_key(&certificate);
            let context = format!("{name} {form}");
            match verdict {
                "accept" => {
                    let owned = result.unwrap_or_else(|e| panic!("{context}: {e:?}"));
                    if name == "RSA" || name == "Ed25519" {
                        assert!(owned.ends_with(&key), "{context}");
                    } else {
                        let width = match name {
                            "P256" => 65,
                            "P384" => 97,
                            _ => 133,
                        };
                        let raw = &owned[owned.len() - width..];
                        if form == "uncompressed" {
                            assert_eq!(raw, key.as_slice(), "{context}");
                        }
                        let previous = canonical.insert(group.to_string(), owned.clone());
                        if let Some(previous) = previous {
                            assert_eq!(previous, owned, "{context}: aliases differ");
                        }
                    }
                }
                "refuse" => assert_eq!(result.err(), Some(TlsError::Invalid), "{context}"),
                _ => panic!("unknown verdict {verdict}"),
            }
            rows += 1;
        }
        assert_eq!(rows, 67);
        // A point's other y is another key.
        for (group, owned) in &canonical {
            if let Some(base) = group.strip_suffix("-neg") {
                assert_ne!(canonical.get(base), Some(owned), "{group}");
            }
        }
        assert_eq!(canonical.len(), 12);
    }
}
