//! Ephemeral key exchange on the groups td takes.
use super::Error;
use td_primitives::ct;
use td_primitives::curve25519::x25519;
use td_primitives::ec::{p256, p384};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Group {
    X25519,
    P256,
    P384,
}

impl Group {
    /// In the order a client offers them; it sends a share for the first.
    pub(crate) const ALL: &[Self] = &[Self::X25519, Self::P256, Self::P384];

    pub(crate) const fn code(self) -> u16 {
        match self {
            Self::X25519 => 0x001d,
            Self::P256 => 0x0017,
            Self::P384 => 0x0018,
        }
    }

    pub(crate) fn from_code(code: u16) -> Result<Self, Error> {
        Self::ALL
            .iter()
            .copied()
            .find(|group| group.code() == code)
            .ok_or(Error::Illegal)
    }
}

/// The longest public share: an uncompressed P-384 point.
const MAX_SHARE: usize = 97;
const MAX_SHARED: usize = 48;

enum Private {
    X25519([u8; 32]),
    P256(p256::SecretKey),
    P384(p384::SecretKey),
}

impl Drop for Private {
    fn drop(&mut self) {
        if let Self::X25519(secret) = self {
            ct::zero(secret);
        }
    }
}

/// One side's ephemeral key.
pub(crate) struct KeyShare {
    private: Private,
    public: [u8; MAX_SHARE],
    length: usize,
}

/// What both sides computed. Wiped when dropped.
pub(crate) struct Shared {
    bytes: [u8; MAX_SHARED],
    length: usize,
}

impl Drop for Shared {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

impl Shared {
    fn new(from: &mut [u8]) -> Self {
        let mut bytes = [0; MAX_SHARED];
        for (to, from) in bytes.iter_mut().zip(from.iter()) {
            *to = *from;
        }
        let length = from.len();
        ct::zero(from);
        Self { bytes, length }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
}

impl KeyShare {
    /// From fresh random bytes. A NIST scalar out of range is refused, not
    /// drawn again: that is one P-256 key in 2^32.
    pub(crate) fn new(group: Group, seed: &[u8; 48]) -> Result<Self, Error> {
        let short = seed.first_chunk::<32>().ok_or(Error::Random)?;
        let mut public = [0; MAX_SHARE];
        let mut place = |bytes: &[u8]| {
            for (to, from) in public.iter_mut().zip(bytes) {
                *to = *from;
            }
            bytes.len()
        };
        let (private, length) = match group {
            Group::X25519 => {
                let private = Private::X25519(*short);
                (private, place(&x25519::public_key(short)))
            }
            Group::P256 => {
                let key = p256::SecretKey::from_bytes(short).map_err(|_| Error::Random)?;
                let length = place(&key.public_key().map_err(|_| Error::Random)?);
                (Private::P256(key), length)
            }
            Group::P384 => {
                let key = p384::SecretKey::from_bytes(seed).map_err(|_| Error::Random)?;
                let length = place(&key.public_key().map_err(|_| Error::Random)?);
                (Private::P384(key), length)
            }
        };
        Ok(Self {
            private,
            public,
            length,
        })
    }

    pub(crate) fn group(&self) -> Group {
        match self.private {
            Private::X25519(_) => Group::X25519,
            Private::P256(_) => Group::P256,
            Private::P384(_) => Group::P384,
        }
    }

    pub(crate) fn public(&self) -> &[u8] {
        self.public.get(..self.length).unwrap_or(&[])
    }

    /// With the peer's share of the same group. A point of low order, off its
    /// curve or not uncompressed is refused (RFC 8446 4.2.8.2, 7.4.2).
    pub(crate) fn agree(self, peer: &[u8]) -> Result<Shared, Error> {
        let illegal = |_| Error::Illegal;
        match &self.private {
            Private::X25519(secret) => {
                let peer = peer.try_into().map_err(|_| Error::Illegal)?;
                x25519::agree(secret, peer)
                    .map(|mut shared| Shared::new(&mut shared))
                    .map_err(illegal)
            }
            Private::P256(key) => key
                .agree(peer)
                .map(|mut shared| Shared::new(&mut shared))
                .map_err(illegal),
            Private::P384(key) => key
                .agree(peer)
                .map(|mut shared| Shared::new(&mut shared))
                .map_err(illegal),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_agree_and_a_bad_share_is_refused() {
        for group in Group::ALL {
            let pair = || {
                (
                    KeyShare::new(*group, &[1; 48]).unwrap(),
                    KeyShare::new(*group, &[2; 48]).unwrap(),
                )
            };
            let ((one, other), (again, _)) = (pair(), pair());
            let (public, others) = (one.public().to_vec(), other.public().to_vec());
            let shared = one.agree(&others).unwrap();
            assert_eq!(shared.as_bytes(), other.agree(&public).unwrap().as_bytes());
            assert!(!shared.as_bytes().is_empty());
            assert!(again.agree(&others[1..]).is_err());

            let mut bad = vec![vec![], vec![0; others.len()]];
            if *group != Group::X25519 {
                let mut off = others.clone();
                *off.last_mut().unwrap() ^= 1;
                let half = (others.len() - 1) / 2;
                let sign = 2 + (others.last().unwrap() & 1);
                let compressed = [&[sign], &others[1..=half]].concat();
                bad.extend([off, compressed]);
            }
            for share in bad {
                let refused = pair().0.agree(&share).map(|_| ());
                assert_eq!(refused, Err(Error::Illegal), "{group:?} {share:x?}");
            }
        }
        assert!(KeyShare::new(Group::P256, &[0xff; 48]).is_err());
        assert!(KeyShare::new(Group::P384, &[0; 48]).is_err());
    }
}
