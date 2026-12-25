//! The TLS 1.3 suites, each an AEAD and a hash.
use super::Error;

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

    pub(crate) const fn hash(self) -> Hash {
        match self {
            Self::Aes256GcmSha384 => Hash::Sha384,
            Self::Aes128GcmSha256 | Self::ChaCha20Poly1305Sha256 => Hash::Sha256,
        }
    }
}
