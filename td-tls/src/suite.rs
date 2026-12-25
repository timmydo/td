//! The suites, each an AEAD and a hash.
use super::Error;

/// The versions td speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    Tls12,
    Tls13,
}

/// The kind of key that a TLS 1.2 suite has its server sign with. Ed25519
/// counts as ECDSA (RFC 8422 5.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signer {
    Ecdsa,
    Rsa,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hash {
    Sha256,
    Sha384,
}

impl Hash {
    pub(crate) const fn len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suite {
    Aes256GcmSha384,
    Aes128GcmSha256,
    ChaCha20Poly1305Sha256,
}

impl Suite {
    /// In the order a client offers them.
    pub(crate) const ALL: &[Self] = &[
        Self::Aes256GcmSha384,
        Self::Aes128GcmSha256,
        Self::ChaCha20Poly1305Sha256,
    ];

    pub(crate) const fn code(self) -> u16 {
        match self {
            Self::Aes128GcmSha256 => 0x1301,
            Self::Aes256GcmSha384 => 0x1302,
            Self::ChaCha20Poly1305Sha256 => 0x1303,
        }
    }

    pub(crate) fn from_code(code: u16) -> Result<Self, Error> {
        Self::ALL
            .iter()
            .copied()
            .find(|suite| suite.code() == code)
            .ok_or(Error::Illegal)
    }

    /// What TLS 1.2 calls the same with an ECDHE exchange, in the order a
    /// client offers them.
    pub(crate) const TLS12: &[(u16, Self, Signer)] = &[
        (0xc02c, Self::Aes256GcmSha384, Signer::Ecdsa),
        (0xc030, Self::Aes256GcmSha384, Signer::Rsa),
        (0xc02b, Self::Aes128GcmSha256, Signer::Ecdsa),
        (0xc02f, Self::Aes128GcmSha256, Signer::Rsa),
        (0xcca9, Self::ChaCha20Poly1305Sha256, Signer::Ecdsa),
        (0xcca8, Self::ChaCha20Poly1305Sha256, Signer::Rsa),
    ];

    pub(crate) fn from_tls12(code: u16) -> Result<(Self, Signer), Error> {
        Self::TLS12
            .iter()
            .find(|(known, ..)| *known == code)
            .map(|(_, suite, signer)| (*suite, *signer))
            .ok_or(Error::Illegal)
    }

    /// How long its key is, and the part of its nonce that TLS 1.2 does not
    /// carry in the record: all but 8 octets of AES-GCM's (RFC 5288 3), and
    /// all of the other's (RFC 7905 2).
    pub(crate) const fn lengths(self) -> (usize, usize) {
        match self {
            Self::Aes256GcmSha384 => (32, 4),
            Self::Aes128GcmSha256 => (16, 4),
            Self::ChaCha20Poly1305Sha256 => (32, 12),
        }
    }

    pub(crate) const fn hash(self) -> Hash {
        match self {
            Self::Aes256GcmSha384 => Hash::Sha384,
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => Hash::Sha256,
        }
    }
}
