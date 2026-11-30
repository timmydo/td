//! The one checksum: SHA-256 truncated to 128 bits (DESIGN.md §4).

use std::fmt;
use td_primitives::sha::{Digest, Sha256};

/// The first 16 bytes of SHA-256 over some bytes.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct H128(pub [u8; 16]);

impl H128 {
    pub const ZERO: H128 = H128([0; 16]);

    pub fn of(data: &[u8]) -> Self {
        Self::of_parts(&[data])
    }

    /// The checksum of the concatenation of `parts`, without copying them.
    pub fn of_parts(parts: &[&[u8]]) -> Self {
        let mut out = [0; 16];
        for (o, b) in out.iter_mut().zip(sha256_parts(parts)) {
            *o = b;
        }
        Self(out)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for H128 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// Full SHA-256, the identity of a blob.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    sha256_parts(&[data])
}

pub fn sha256_parts(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for part in parts {
        h.update(part);
    }
    h.finalize()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn truncates_sha256() {
        // FIPS 180-2 "abc".
        let h = H128::of(b"abc");
        assert_eq!(
            h.0,
            [
                0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
                0x22, 0x23
            ]
        );
        assert_eq!(H128::of_parts(&[b"a", b"", b"bc"]), h);
        assert_eq!(format!("{h:?}"), "ba7816bf8f01cfea414140de5dae2223");
    }
}
