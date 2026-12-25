//! The public keys and signature algorithms td takes, and nothing else: no
//! SHA-1, no RSA below 2048 bits, no small-order Ed25519 key.
use super::Error;
use td_primitives::curve25519::ed25519;
use td_primitives::ec::{p256, p384, p521};
use td_primitives::rsa;
use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};
use td_primitives::Refused;

/// A key from a SubjectPublicKeyInfo. `check` and `verify` say if it is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicKey<'a> {
    P256(&'a [u8]),
    P384(&'a [u8]),
    P521(&'a [u8]),
    Ed25519(&'a [u8; 32]),
    Rsa(&'a [u8]),
}

/// What a signature was made with, apart from the key. ECDSA's curve is the
/// key's: an X.509 signature identifier does not name one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    EcdsaSha256,
    EcdsaSha384,
    EcdsaSha512,
    Ed25519,
    RsaPssSha256,
    RsaPssSha384,
    RsaPssSha512,
    RsaPkcs1Sha256,
    RsaPkcs1Sha384,
    RsaPkcs1Sha512,
}

// AlgorithmIdentifier contents: the OID, then the parameters.
const EC_KEY: &[u8] = b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01";
const P256: &[u8] = b"\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
const P384: &[u8] = b"\x06\x05\x2b\x81\x04\x00\x22";
const P521: &[u8] = b"\x06\x05\x2b\x81\x04\x00\x23";
const RSA_KEY: &[u8] = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\x00";
const ED25519: &[u8] = b"\x06\x03\x2b\x65\x70";

/// Whole identifiers: RSASSA-PSS only with MGF1 over the same hash and a salt
/// of its length, PKCS#1 with NULL parameters or none.
const ALGORITHMS: &[(&[u8], Algorithm)] = &[
    (
        b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x02",
        Algorithm::EcdsaSha256,
    ),
    (
        b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x03",
        Algorithm::EcdsaSha384,
    ),
    (
        b"\x06\x08\x2a\x86\x48\xce\x3d\x04\x03\x04",
        Algorithm::EcdsaSha512,
    ),
    (ED25519, Algorithm::Ed25519),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0a\x30\x34\xa0\x0f\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x01\x05\x00\xa1\x1c\x30\x1a\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x08\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x01\x05\x00\xa2\x03\x02\x01\x20",
        Algorithm::RsaPssSha256,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0a\x30\x34\xa0\x0f\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x02\x05\x00\xa1\x1c\x30\x1a\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x08\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x02\x05\x00\xa2\x03\x02\x01\x30",
        Algorithm::RsaPssSha384,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0a\x30\x34\xa0\x0f\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x03\x05\x00\xa1\x1c\x30\x1a\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x08\x30\x0d\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x03\x05\x00\xa2\x03\x02\x01\x40",
        Algorithm::RsaPssSha512,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0b\x05\x00",
        Algorithm::RsaPkcs1Sha256,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0c\x05\x00",
        Algorithm::RsaPkcs1Sha384,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0d\x05\x00",
        Algorithm::RsaPkcs1Sha512,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0b",
        Algorithm::RsaPkcs1Sha256,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0c",
        Algorithm::RsaPkcs1Sha384,
    ),
    (
        b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0d",
        Algorithm::RsaPkcs1Sha512,
    ),
];

impl Algorithm {
    /// From an AlgorithmIdentifier's contents.
    pub fn from_identifier(identifier: &[u8]) -> Result<Self, Error> {
        ALGORITHMS
            .iter()
            .find(|(bytes, _)| *bytes == identifier)
            .map(|(_, algorithm)| *algorithm)
            .ok_or(Error::Unsupported)
    }
}

impl<'a> PublicKey<'a> {
    /// From a key's AlgorithmIdentifier contents and its key bits.
    pub fn from_parts(identifier: &[u8], bits: &'a [u8]) -> Result<Self, Error> {
        if let Some(curve) = identifier.strip_prefix(EC_KEY) {
            return match curve {
                P256 => Ok(Self::P256(bits)),
                P384 => Ok(Self::P384(bits)),
                P521 => Ok(Self::P521(bits)),
                _ => Err(Error::Unsupported),
            };
        }
        match identifier {
            RSA_KEY => Ok(Self::Rsa(bits)),
            ED25519 => bits
                .try_into()
                .map(Self::Ed25519)
                .map_err(|_| Error::Encoding),
            _ => Err(Error::Unsupported),
        }
    }

    /// Whether td takes signatures from this key at all: a point on its
    /// curve, for Ed25519 not one of small order, or an RSA modulus and
    /// exponent of a size it takes.
    pub fn check(&self) -> Result<(), Error> {
        match self {
            Self::P256(point) => p256::uncompressed(point).map(|_| ()),
            Self::P384(point) => p384::uncompressed(point).map(|_| ()),
            Self::P521(point) => p521::uncompressed(point).map(|_| ()),
            Self::Rsa(key) => rsa::PublicKey::from_der(key).map(|_| ()),
            // No signature is this short, so only the key can be refused.
            Self::Ed25519(key) => ed25519::verify_untrusted(key, &[], &[]).map(|_| ()),
        }
        .map_err(|Refused| Error::Unsupported)
    }

    /// Whether this key signed `message`. A key and an algorithm of different
    /// families are `Unsupported`; every other refusal is `Signature`.
    pub fn verify(
        &self,
        algorithm: Algorithm,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), Error> {
        use Algorithm as A;
        let checked = match (self, algorithm) {
            (Self::P256(_) | Self::P384(_) | Self::P521(_), A::EcdsaSha256) => {
                self.ecdsa(&Sha256::digest(message), signature)
            }
            (Self::P256(_) | Self::P384(_) | Self::P521(_), A::EcdsaSha384) => {
                self.ecdsa(&Sha384::digest(message), signature)
            }
            (Self::P256(_) | Self::P384(_) | Self::P521(_), A::EcdsaSha512) => {
                self.ecdsa(&Sha512::digest(message), signature)
            }
            // Refuses a small-order key, under which anyone can sign.
            (Self::Ed25519(key), A::Ed25519) => {
                match ed25519::verify_untrusted(key, message, signature) {
                    Ok(true) => Ok(()),
                    Ok(false) | Err(Refused) => Err(Refused),
                }
            }
            (Self::Rsa(key), A::RsaPssSha256) => pss::<Sha256>(key, message, signature),
            (Self::Rsa(key), A::RsaPssSha384) => pss::<Sha384>(key, message, signature),
            (Self::Rsa(key), A::RsaPssSha512) => pss::<Sha512>(key, message, signature),
            (Self::Rsa(key), A::RsaPkcs1Sha256) => pkcs1::<Sha256>(key, message, signature),
            (Self::Rsa(key), A::RsaPkcs1Sha384) => pkcs1::<Sha384>(key, message, signature),
            (Self::Rsa(key), A::RsaPkcs1Sha512) => pkcs1::<Sha512>(key, message, signature),
            _ => return Err(Error::Unsupported),
        };
        checked.map_err(|Refused| Error::Signature)
    }

    /// The point may be compressed, as SEC 1 lets a certificate hold it.
    fn ecdsa(&self, digest: &[u8], signature: &[u8]) -> Result<(), Refused> {
        match self {
            Self::P256(point) => p256::verify(&p256::uncompressed(point)?, digest, signature),
            Self::P384(point) => p384::verify(&p384::uncompressed(point)?, digest, signature),
            Self::P521(point) => p521::verify(&p521::uncompressed(point)?, digest, signature),
            Self::Ed25519(_) | Self::Rsa(_) => Err(Refused),
        }
    }
}

fn pss<D: Digest>(key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), Refused> {
    rsa::PublicKey::from_der(key)?.verify_pss::<D>(message, signature)
}

fn pkcs1<D: rsa::RsaHash>(key: &[u8], message: &[u8], signature: &[u8]) -> Result<(), Refused> {
    rsa::PublicKey::from_der(key)?.verify_pkcs1::<D>(message, signature)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A key is used only with its own family's algorithms.
    #[test]
    fn families_do_not_mix() {
        use Algorithm as A;
        let ecdsa = [A::EcdsaSha256, A::EcdsaSha384, A::EcdsaSha512];
        let rsa = [
            A::RsaPssSha256,
            A::RsaPssSha384,
            A::RsaPssSha512,
            A::RsaPkcs1Sha256,
            A::RsaPkcs1Sha384,
            A::RsaPkcs1Sha512,
        ];
        let small = [0; 32];
        for (key, own) in [
            (PublicKey::P256(&[]), &ecdsa[..]),
            (PublicKey::P384(&[]), &ecdsa),
            (PublicKey::P521(&[]), &ecdsa),
            (PublicKey::Ed25519(&small), &[A::Ed25519]),
            (PublicKey::Rsa(&[]), &rsa),
        ] {
            for algorithm in ecdsa.iter().chain(&rsa).chain(&[A::Ed25519]) {
                let refused = if own.contains(algorithm) {
                    Error::Signature
                } else {
                    Error::Unsupported
                };
                assert_eq!(key.verify(*algorithm, b"", &[0; 64]), Err(refused));
            }
        }
    }

    /// Under a small-order key this signature verifies any message.
    #[test]
    fn a_small_order_key_signs_nothing() {
        let mut identity = [0; 32];
        *identity.first_mut().unwrap() = 1;
        let mut signature = [0; 64];
        *signature.first_mut().unwrap() = 1;
        assert!(ed25519::verify(&identity, b"any", &signature).is_ok());
        let check = |key: &[u8; 32]| PublicKey::Ed25519(key).check();
        assert_eq!(check(&identity), Err(Error::Unsupported));
        // Nor does one that is no point: no x goes with this y.
        let mut nowhere = [0; 32];
        *nowhere.first_mut().unwrap() = 2;
        assert_eq!(check(&nowhere), Err(Error::Unsupported));
        let mut base = [0x66; 32];
        *base.first_mut().unwrap() = 0x58;
        assert_eq!(check(&base), Ok(()));
        assert_eq!(
            PublicKey::Ed25519(&identity).verify(Algorithm::Ed25519, b"any", &signature),
            Err(Error::Signature)
        );
    }

    #[test]
    fn identifiers_are_exact() {
        for (identifier, algorithm) in ALGORITHMS {
            assert_eq!(Algorithm::from_identifier(identifier), Ok(*algorithm));
            for refused in [
                &[*identifier, &[5, 0]].concat()[..],
                identifier.split_last().unwrap().1,
                &[],
            ] {
                // PKCS#1's two forms are each other with NULL and without.
                if ALGORITHMS.iter().all(|(other, _)| *other != refused) {
                    assert_eq!(Algorithm::from_identifier(refused), Err(Error::Unsupported));
                }
            }
        }
        // sha1WithRSAEncryption and id-RSASSA-PSS with SHA-1 defaults.
        for refused in [
            &b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x05\x05\x00"[..],
            b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x0a\x30\x00",
        ] {
            assert_eq!(Algorithm::from_identifier(refused), Err(Error::Unsupported));
        }
        // secp256k1, an Ed25519 key cut short, and an RSA key without NULL.
        let k1 = [EC_KEY, b"\x06\x05\x2b\x81\x04\x00\x0a"].concat();
        assert_eq!(PublicKey::from_parts(&k1, &[]), Err(Error::Unsupported));
        assert_eq!(
            PublicKey::from_parts(ED25519, &[0; 31]),
            Err(Error::Encoding)
        );
        let bare = RSA_KEY.strip_suffix(&[5, 0]).unwrap();
        assert_eq!(PublicKey::from_parts(bare, &[]), Err(Error::Unsupported));
    }
}
