//! The TLS 1.3 key schedule (RFC 8446 7.1) and the transcript it hashes.
use super::suite::{Hash, Suite};
use super::Error;
use td_primitives::ct;
use td_primitives::hmac;
use td_primitives::sha::{self, Digest as _, Sha256, Sha384};

const MAX_HASH: usize = 48;
const ZEROS: [u8; MAX_HASH] = [0; MAX_HASH];

/// A hash's output that is public: a transcript's.
#[derive(Clone, Copy)]
pub(crate) struct Digest {
    bytes: [u8; MAX_HASH],
    len: usize,
}

impl Digest {
    pub(crate) fn new(output: &[u8]) -> Self {
        let mut bytes = [0; MAX_HASH];
        let mut len = 0;
        for (to, from) in bytes.iter_mut().zip(output) {
            *to = *from;
            len += 1;
        }
        Self { bytes, len }
    }

    fn empty(hash: Hash) -> Self {
        match hash {
            Hash::Sha256 => Self::new(&Sha256::digest(&[])),
            Hash::Sha384 => Self::new(&Sha384::digest(&[])),
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }
}

/// One secret of the schedule, a hash long. Wiped when dropped.
pub(crate) struct Secret {
    bytes: [u8; MAX_HASH],
    hash: Hash,
}

impl Drop for Secret {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

impl Secret {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.hash.len()).unwrap_or(&[])
    }

    pub(crate) fn mac(hash: Hash, key: &[u8], parts: &[&[u8]]) -> Self {
        let mut secret = Self { bytes: ZEROS, hash };
        match hash {
            Hash::Sha256 => {
                let mut output = hmac::mac::<Sha256>(key, parts);
                for (to, from) in secret.bytes.iter_mut().zip(&output) {
                    *to = *from;
                }
                ct::zero(&mut output);
            }
            Hash::Sha384 => {
                let mut output = hmac::mac::<Sha384>(key, parts);
                secret.bytes = output;
                ct::zero(&mut output);
            }
        }
        secret
    }

    /// HKDF-Extract (RFC 5869 2.2).
    fn extract(hash: Hash, salt: &[u8], input: &[u8]) -> Self {
        Self::mac(hash, salt, &[input])
    }

    /// HKDF-Expand-Label for an output of `length`, no more than one hash: the
    /// whole block is returned, so its first `length` octets are the output.
    fn expand(&self, label: &[u8], context: &[u8], length: usize) -> Result<Self, Error> {
        const PREFIX: &[u8] = b"tls13 ";
        let octet = |length: usize| u8::try_from(length).map_err(|_| Error::Limit);
        if length > self.hash.len() {
            return Err(Error::Limit);
        }
        Ok(Self::mac(
            self.hash,
            self.as_bytes(),
            &[
                &[0, octet(length)?, octet(PREFIX.len() + label.len())?],
                PREFIX,
                label,
                &[octet(context.len())?],
                context,
                // The counter of HKDF-Expand's first block.
                &[1],
            ],
        ))
    }

    fn derive(&self, label: &[u8], transcript: &Digest) -> Result<Self, Error> {
        self.expand(label, transcript.as_bytes(), self.hash.len())
    }

    pub(crate) fn fill(&self, label: &[u8], out: &mut [u8]) -> Result<(), Error> {
        let block = self.expand(label, &[], out.len())?;
        for (to, from) in out.iter_mut().zip(&block.bytes) {
            *to = *from;
        }
        Ok(())
    }

    /// The traffic secret after a KeyUpdate (7.2).
    pub(crate) fn update(&self) -> Result<Self, Error> {
        self.expand(b"traffic upd", &[], self.hash.len())
    }

    /// A Finished's contents under this traffic secret (4.4.4).
    pub(crate) fn finished(&self, transcript: &Digest) -> Result<Digest, Error> {
        let key = self.expand(b"finished", &[], self.hash.len())?;
        let verify = Self::mac(self.hash, key.as_bytes(), &[transcript.as_bytes()]);
        Ok(Digest::new(verify.as_bytes()))
    }
}

/// The handshake's traffic secrets, and what the application's come from.
pub(crate) struct HandshakeSecrets {
    pub(crate) client: Secret,
    pub(crate) server: Secret,
    pub(crate) master: Master,
}

pub(crate) struct Master(Secret);

pub(crate) struct ApplicationSecrets {
    pub(crate) client: Secret,
    pub(crate) server: Secret,
}

impl HandshakeSecrets {
    /// From the key exchange and the transcript through ServerHello. There is
    /// no pre-shared key, so the early secret is that of zeros.
    pub(crate) fn new(suite: Suite, shared: &[u8], transcript: &Digest) -> Result<Self, Error> {
        let hash = suite.hash();
        let zeros = ZEROS.get(..hash.len()).unwrap_or(&[]);
        let nothing = Digest::empty(hash);
        let early = Secret::extract(hash, &[], zeros);
        let salt = early.derive(b"derived", &nothing)?;
        let handshake = Secret::extract(hash, salt.as_bytes(), shared);
        let salt = handshake.derive(b"derived", &nothing)?;
        Ok(Self {
            client: handshake.derive(b"c hs traffic", transcript)?,
            server: handshake.derive(b"s hs traffic", transcript)?,
            master: Master(Secret::extract(hash, salt.as_bytes(), zeros)),
        })
    }
}

impl Master {
    /// From the transcript through the server's Finished.
    pub(crate) fn application(&self, transcript: &Digest) -> Result<ApplicationSecrets, Error> {
        Ok(ApplicationSecrets {
            client: self.0.derive(b"c ap traffic", transcript)?,
            server: self.0.derive(b"s ap traffic", transcript)?,
        })
    }
}

/// The hash of the handshake's messages. Both hashes run until ServerHello
/// says which counts, so no message need be kept.
pub(crate) enum Transcript {
    Both(Sha256, Sha384),
    Sha256(Sha256),
    Sha384(Sha384),
}

impl Transcript {
    pub(crate) fn new() -> Self {
        Self::Both(Sha256::new(), Sha384::new())
    }

    pub(crate) fn update(&mut self, message: &[u8]) {
        match self {
            Self::Both(one, other) => {
                one.update(message);
                other.update(message);
            }
            Self::Sha256(hash) => hash.update(message),
            Self::Sha384(hash) => hash.update(message),
        }
    }

    pub(crate) fn choose(self, hash: Hash) -> Result<Self, Error> {
        match (self, hash) {
            (Self::Both(one, _) | Self::Sha256(one), Hash::Sha256) => Ok(Self::Sha256(one)),
            (Self::Both(_, other) | Self::Sha384(other), Hash::Sha384) => Ok(Self::Sha384(other)),
            _ => Err(Error::Illegal),
        }
    }

    /// Replace what came before a HelloRetryRequest by its hash (4.4.1).
    pub(crate) fn retry(self, hash: Hash) -> Result<Self, Error> {
        let mut chosen = self.choose(hash)?;
        let first = chosen.digest()?;
        chosen = match hash {
            Hash::Sha256 => Self::Sha256(Sha256::new()),
            Hash::Sha384 => Self::Sha384(Sha384::new()),
        };
        let length = u8::try_from(hash.len()).map_err(|_| Error::Limit)?;
        chosen.update(&[254, 0, 0, length]);
        chosen.update(first.as_bytes());
        Ok(chosen)
    }

    pub(crate) fn digest(&self) -> Result<Digest, Error> {
        match self {
            // No secret or signature covers a transcript of no known hash.
            Self::Both(..) => Err(Error::Unexpected),
            Self::Sha256(hash) => Ok(so_far(hash)),
            Self::Sha384(hash) => Ok(so_far(hash)),
        }
    }
}

/// The transcript goes on, so a copy of the hash's fixed state is finished.
fn so_far(hash: &impl sha::Digest) -> Digest {
    Digest::new(hash.clone().finalize().as_ref())
}

#[cfg(test)]
impl Secret {
    pub(crate) fn copy(&self) -> Self {
        Self {
            bytes: self.bytes,
            hash: self.hash,
        }
    }

    pub(crate) fn shown(&self) -> &[u8] {
        self.as_bytes()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_needs_its_hash() {
        let transcript = Transcript::new();
        assert!(matches!(transcript.digest(), Err(Error::Unexpected)));
        let chosen = transcript.choose(Hash::Sha384).unwrap();
        assert_eq!(chosen.digest().unwrap().as_bytes().len(), 48);
        // After a HelloRetryRequest the server may not change its mind.
        assert!(matches!(chosen.choose(Hash::Sha256), Err(Error::Illegal)));
    }

    #[test]
    fn an_output_is_one_block_at_most() {
        let secret = Secret::extract(Hash::Sha256, &[], &[]);
        assert_eq!(secret.fill(b"key", &mut [0; 32]), Ok(()));
        assert_eq!(secret.fill(b"key", &mut [0; 33]), Err(Error::Limit));
        assert!(matches!(
            secret.expand(&[0; 250], &[], 32),
            Err(Error::Limit)
        ));
    }
}
