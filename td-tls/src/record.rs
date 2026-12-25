//! Records (RFC 8446 5): their framing, and sealing and opening them.
use super::schedule::{Digest, Secret};
use super::suite::Suite;
use super::Error;
use td_primitives::aes_gcm::AesGcm;
use td_primitives::{chacha20_poly1305, ct};

pub(crate) const HEADER: usize = 5;
pub(crate) const TAG: usize = 16;
/// The most content one record carries.
pub const MAX_CONTENT: usize = 1 << 14;
/// What a protected record is longer than its content.
pub(crate) const OVERHEAD: usize = HEADER + 1 + TAG;
/// The longest record, header included: storage for one must hold this.
pub const MAX_RECORD: usize = HEADER + MAX_CONTENT + 256;
/// How many records one key seals; RFC 8446 5.5 allows AES-GCM 2^24.5.
const MAX_SEALED: u64 = 1 << 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    ChangeCipherSpec,
    Alert,
    Handshake,
    Application,
}

impl Kind {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::ChangeCipherSpec => 20,
            Self::Alert => 21,
            Self::Handshake => 22,
            Self::Application => 23,
        }
    }

    fn from_code(code: u8) -> Result<Self, Error> {
        match code {
            20 => Ok(Self::ChangeCipherSpec),
            21 => Ok(Self::Alert),
            22 => Ok(Self::Handshake),
            23 => Ok(Self::Application),
            _ => Err(Error::Unexpected),
        }
    }
}

/// How long the record `bytes` begins with is, or `None` while its header is
/// not all there. The caller reads that many bytes before lending them. On an
/// error it lends what it has, once, for the alert to send.
pub fn frame(bytes: &[u8]) -> Result<Option<usize>, Error> {
    let Some(header) = bytes.first_chunk::<HEADER>() else {
        // A peer that does not speak TLS is told apart at its first byte.
        return match bytes.first() {
            Some(kind) => Kind::from_code(*kind).map(|_| None),
            None => Ok(None),
        };
    };
    let [kind, major, _, high, low] = *header;
    let kind = Kind::from_code(kind)?;
    if major != 3 {
        return Err(Error::Version);
    }
    let length = usize::from(u16::from_be_bytes([high, low]));
    let most = match kind {
        Kind::Application => MAX_CONTENT + 256,
        _ => MAX_CONTENT,
    };
    if length > most {
        return Err(Error::Overflow);
    }
    Ok(Some(HEADER + length))
}

/// One whole record's kind and body.
pub(crate) fn split(record: &mut [u8]) -> Result<(Kind, [u8; HEADER], &mut [u8]), Error> {
    if frame(record)? != Some(record.len()) {
        return Err(Error::Decode);
    }
    let (header, body) = record
        .split_first_chunk_mut::<HEADER>()
        .ok_or(Error::Decode)?;
    let [kind, ..] = *header;
    Ok((Kind::from_code(kind)?, *header, body))
}

/// An unprotected record in `out`, and its length.
pub(crate) fn plain(kind: Kind, minor: u8, content: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if content.is_empty() || content.len() > MAX_CONTENT {
        return Err(Error::Overflow);
    }
    let whole = HEADER + content.len();
    let (header, body) = out
        .get_mut(..whole)
        .and_then(|out| out.split_first_chunk_mut::<HEADER>())
        .ok_or(Error::Buffer)?;
    *header = head(kind, minor, content.len())?;
    for (to, from) in body.iter_mut().zip(content) {
        *to = *from;
    }
    Ok(whole)
}

pub(crate) fn head(kind: Kind, minor: u8, length: usize) -> Result<[u8; HEADER], Error> {
    let length = u16::try_from(length).map_err(|_| Error::Overflow)?;
    let [high, low] = length.to_be_bytes();
    Ok([kind.code(), 3, minor, high, low])
}

enum Cipher {
    Aes(AesGcm),
    ChaCha([u8; 32]),
}

impl Drop for Cipher {
    fn drop(&mut self) {
        if let Self::ChaCha(key) = self {
            ct::zero(key);
        }
    }
}

/// One direction's key, and the count its nonces come from.
struct Keys {
    cipher: Cipher,
    iv: [u8; 12],
    sequence: u64,
}

impl Drop for Keys {
    fn drop(&mut self) {
        ct::zero(&mut self.iv);
    }
}

impl Keys {
    fn new(suite: Suite, secret: &Secret) -> Result<Self, Error> {
        let mut keys = Self {
            cipher: match suite {
                Suite::Aes128GcmSha256 => {
                    let mut key = [0; 16];
                    secret.fill(b"key", &mut key)?;
                    let cipher = AesGcm::new_128(&key);
                    ct::zero(&mut key);
                    Cipher::Aes(cipher)
                }
                Suite::Aes256GcmSha384 => {
                    let mut key = [0; 32];
                    secret.fill(b"key", &mut key)?;
                    let cipher = AesGcm::new_256(&key);
                    ct::zero(&mut key);
                    Cipher::Aes(cipher)
                }
                Suite::ChaCha20Poly1305Sha256 => {
                    let mut key = Cipher::ChaCha([0; 32]);
                    if let Cipher::ChaCha(key) = &mut key {
                        secret.fill(b"key", key)?;
                    }
                    key
                }
            },
            iv: [0; 12],
            sequence: 0,
        };
        secret.fill(b"iv", &mut keys.iv)?;
        Ok(keys)
    }

    /// The next record's nonce. A count is used once: it moves on whether the
    /// record then seals or not.
    fn nonce(&mut self) -> Result<[u8; 12], Error> {
        let sequence = self.sequence;
        self.sequence = sequence.checked_add(1).ok_or(Error::Limit)?;
        let mut nonce = self.iv;
        for (byte, count) in nonce.iter_mut().rev().zip(sequence.to_le_bytes()) {
            *byte ^= count;
        }
        Ok(nonce)
    }
}

/// The dummy message middleboxes want before a protected flight (RFC 8446
/// D.4).
pub(crate) const COMPATIBILITY: &[u8] = &[1];

pub(crate) fn compatibility(out: &mut [u8]) -> Result<usize, Error> {
    plain(Kind::ChangeCipherSpec, 3, COMPATIBILITY, out)
}

/// Protects what this side sends.
pub(crate) struct Sealer {
    suite: Suite,
    secret: Secret,
    keys: Keys,
}

impl Sealer {
    pub(crate) fn new(suite: Suite, secret: Secret) -> Result<Self, Error> {
        Ok(Self {
            suite,
            keys: Keys::new(suite, &secret)?,
            secret,
        })
    }

    /// This side's Finished, whose key comes from its handshake secret.
    pub(crate) fn finished(&self, transcript: &Digest) -> Result<Digest, Error> {
        self.secret.finished(transcript)
    }

    /// Whether the key has sealed all it may but the KeyUpdate that replaces it.
    pub(crate) fn is_spent(&self) -> bool {
        self.keys.sequence >= MAX_SEALED - 1
    }

    pub(crate) fn update(&mut self) -> Result<(), Error> {
        *self = Self::new(self.suite, self.secret.update()?)?;
        Ok(())
    }

    /// One record of `content` in `out`, unpadded, and its length.
    pub(crate) fn seal(
        &mut self,
        kind: Kind,
        content: &[u8],
        out: &mut [u8],
    ) -> Result<usize, Error> {
        if content.len() > MAX_CONTENT {
            return Err(Error::Overflow);
        }
        if self.keys.sequence >= MAX_SEALED {
            return Err(Error::Limit);
        }
        let whole = content.len() + OVERHEAD;
        let (header, rest) = out
            .get_mut(..whole)
            .and_then(|out| out.split_first_chunk_mut::<HEADER>())
            .ok_or(Error::Buffer)?;
        let (inner, tag) = rest.split_last_chunk_mut::<TAG>().ok_or(Error::Buffer)?;
        *header = head(Kind::Application, 3, inner.len() + TAG)?;
        let (last, body) = inner.split_last_mut().ok_or(Error::Buffer)?;
        *last = kind.code();
        for (to, from) in body.iter_mut().zip(content) {
            *to = *from;
        }
        let nonce = self.keys.nonce()?;
        *tag = match &self.keys.cipher {
            Cipher::Aes(aes) => aes.seal(&nonce, header, inner),
            Cipher::ChaCha(key) => chacha20_poly1305::seal(key, &nonce, header, inner),
        }
        .map_err(|_| Error::Record)?;
        Ok(whole)
    }
}

/// Opens what the peer sends.
pub(crate) struct Opener {
    suite: Suite,
    secret: Secret,
    keys: Keys,
}

impl Opener {
    pub(crate) fn new(suite: Suite, secret: Secret) -> Result<Self, Error> {
        Ok(Self {
            suite,
            keys: Keys::new(suite, &secret)?,
            secret,
        })
    }

    pub(crate) fn update(&mut self) -> Result<(), Error> {
        *self = Self::new(self.suite, self.secret.update()?)?;
        Ok(())
    }

    /// The Finished the peer must send.
    pub(crate) fn finished(&self, transcript: &Digest) -> Result<Digest, Error> {
        self.secret.finished(transcript)
    }

    /// Open one protected record's body where it lies: its content, and the
    /// kind that was sealed with it.
    pub(crate) fn open<'r>(
        &mut self,
        header: &[u8; HEADER],
        body: &'r mut [u8],
    ) -> Result<(Kind, &'r mut [u8]), Error> {
        let (inner, tag) = body.split_last_chunk_mut::<TAG>().ok_or(Error::Record)?;
        let nonce = self.keys.nonce()?;
        match &self.keys.cipher {
            Cipher::Aes(aes) => aes.open(&nonce, header, inner, tag),
            Cipher::ChaCha(key) => chacha20_poly1305::open(key, &nonce, header, inner, tag),
        }
        .map_err(|_| Error::Record)?;
        if inner.len() > MAX_CONTENT + 1 {
            return Err(Error::Overflow);
        }
        // The kind is the last byte that is not padding.
        let at = inner
            .iter()
            .rposition(|byte| *byte != 0)
            .ok_or(Error::Unexpected)?;
        let (content, rest) = inner.split_at_mut_checked(at).ok_or(Error::Decode)?;
        match rest.first().map(|code| Kind::from_code(*code)) {
            Some(Ok(Kind::ChangeCipherSpec)) | None => Err(Error::Unexpected),
            Some(kind) => Ok((kind?, content)),
        }
    }
}

#[cfg(test)]
impl Sealer {
    /// As if there were so many records left to seal.
    pub(crate) fn wear(&mut self, left: u64) {
        self.keys.sequence = MAX_SEALED - left;
    }
}

#[cfg(test)]
impl Opener {
    pub(crate) fn wear(&mut self) {
        self.keys.sequence = MAX_SEALED - 1;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::super::schedule::{HandshakeSecrets, Transcript};
    use super::super::suite::Hash;
    use super::*;

    fn secret(suite: Suite) -> Secret {
        let hash = suite.hash();
        let transcript = Transcript::new().choose(hash).unwrap().digest().unwrap();
        assert_eq!(hash == Hash::Sha384, transcript.as_bytes().len() == 48);
        HandshakeSecrets::new(suite, b"shared", &transcript)
            .unwrap()
            .client
            .copy()
    }

    fn pair(suite: Suite) -> (Sealer, Opener) {
        let secret = secret(suite);
        (
            Sealer::new(suite, secret.copy()).unwrap(),
            Opener::new(suite, secret).unwrap(),
        )
    }

    fn sealed(sealer: &mut Sealer, kind: Kind, content: &[u8]) -> Vec<u8> {
        let mut out = vec![0; content.len() + OVERHEAD];
        assert_eq!(sealer.seal(kind, content, &mut out), Ok(out.len()));
        out
    }

    fn opened(opener: &mut Opener, record: &[u8]) -> Result<(Kind, Vec<u8>), Error> {
        let mut record = record.to_vec();
        let (_, header, body) = split(&mut record)?;
        let (kind, content) = opener.open(&header, body)?;
        Ok((kind, content.to_vec()))
    }

    /// A record of this inner plaintext, padding and all.
    fn inner(suite: Suite, inner: &[u8]) -> Vec<u8> {
        let mut keys = Keys::new(suite, &secret(suite)).unwrap();
        let header = head(Kind::Application, 3, inner.len() + TAG).unwrap();
        let mut body = inner.to_vec();
        let nonce = keys.nonce().unwrap();
        let tag = match &keys.cipher {
            Cipher::Aes(aes) => aes.seal(&nonce, &header, &mut body),
            Cipher::ChaCha(key) => chacha20_poly1305::seal(key, &nonce, &header, &mut body),
        };
        [&header[..], &body, &tag.unwrap()].concat()
    }

    #[test]
    fn frames() {
        assert_eq!(frame(&[]), Ok(None));
        for short in 1..HEADER {
            assert_eq!(frame(&[22, 3, 1, 0, 9][..short]), Ok(None));
        }
        assert_eq!(frame(&[22, 3, 1, 0, 9]), Ok(Some(14)));
        assert_eq!(frame(&[22, 3, 1, 0x40, 0]), Ok(Some(HEADER + MAX_CONTENT)));
        assert_eq!(frame(&[22, 3, 1, 0x40, 1]), Err(Error::Overflow));
        assert_eq!(frame(&[23, 3, 3, 0x41, 0]), Ok(Some(MAX_RECORD)));
        assert_eq!(frame(&[23, 3, 3, 0x41, 1]), Err(Error::Overflow));
        assert_eq!(frame(&[22, 2, 0, 0, 9]), Err(Error::Version));
        // "HTTP/", and heartbeat.
        assert_eq!(frame(b"H"), Err(Error::Unexpected));
        assert_eq!(frame(&[24]), Err(Error::Unexpected));
        assert_eq!(split(&mut [22, 3, 1, 0, 1]).map(|_| ()), Err(Error::Decode));
        assert_eq!(
            split(&mut [22, 3, 1, 0, 1, 0, 0]).map(|_| ()),
            Err(Error::Decode)
        );
    }

    #[test]
    fn every_suite_carries_records_in_order() {
        for suite in Suite::ALL {
            let (mut sealer, mut opener) = pair(*suite);
            let long = vec![7; MAX_CONTENT];
            for content in [&b""[..], b"one", &long] {
                let record = sealed(&mut sealer, Kind::Application, content);
                let whole = Ok((Kind::Application, content.to_vec()));
                assert_eq!(opened(&mut opener, &record), whole);
            }
            sealer.update().unwrap();
            opener.update().unwrap();
            let record = sealed(&mut sealer, Kind::Alert, &[1, 0]);
            assert_eq!(opened(&mut opener, &record), Ok((Kind::Alert, vec![1, 0])));
            // Neither again, nor after one is lost.
            assert_eq!(opened(&mut opener, &record), Err(Error::Record));
            let mut out = vec![0; MAX_CONTENT + 1 + OVERHEAD];
            assert_eq!(
                sealer.seal(Kind::Application, &[0; MAX_CONTENT + 1], &mut out),
                Err(Error::Overflow)
            );
            assert_eq!(
                sealer.seal(Kind::Application, &[0; 3], &mut [0; 2 + OVERHEAD]),
                Err(Error::Buffer)
            );
        }
    }

    #[test]
    fn a_changed_record_does_not_open() {
        for suite in Suite::ALL {
            let record = sealed(&mut pair(*suite).0, Kind::Application, b"content");
            assert!(opened(&mut pair(*suite).1, &record).is_ok());
            for at in 0..record.len() {
                for bit in 0..8 {
                    let mut changed = record.clone();
                    changed[at] ^= 1 << bit;
                    assert!(opened(&mut pair(*suite).1, &changed).is_err(), "{at}");
                }
            }
            for length in 0..record.len() {
                let mut cut = record[..length].to_vec();
                if let [_, _, _, high, low, body @ ..] = &mut cut[..] {
                    [*high, *low] = (body.len() as u16).to_be_bytes();
                }
                assert!(opened(&mut pair(*suite).1, &cut).is_err(), "{length}");
            }
        }
    }

    #[test]
    fn padding_is_stripped_and_a_kind_is_needed() {
        let suite = Suite::ChaCha20Poly1305Sha256;
        let judge = |bytes: &[u8]| opened(&mut pair(suite).1, &inner(suite, bytes));
        assert_eq!(judge(b"ab\x17"), Ok((Kind::Application, b"ab".to_vec())));
        assert_eq!(
            judge(b"ab\0\x16\0\0\0"),
            Ok((Kind::Handshake, b"ab\0".to_vec()))
        );
        for refused in [
            &b""[..],
            b"\0",
            &[0; 100],
            b"\x01\x14",
            b"a\x18",
            b"a\x00\x01",
        ] {
            assert_eq!(judge(refused), Err(Error::Unexpected), "{refused:?}");
        }
        let mut most = vec![1; MAX_CONTENT];
        most.push(23);
        assert!(judge(&most).is_ok());
        most.push(0);
        assert_eq!(judge(&most), Err(Error::Overflow));
    }

    #[test]
    fn a_key_wears_out() {
        let (mut sealer, _) = pair(Suite::Aes128GcmSha256);
        assert!(!sealer.is_spent());
        sealer.keys.sequence = MAX_SEALED - 1;
        assert!(sealer.is_spent());
        sealed(&mut sealer, Kind::Handshake, b"update");
        let mut out = [0; 64];
        assert_eq!(
            sealer.seal(Kind::Application, b"", &mut out),
            Err(Error::Limit)
        );
        sealer.update().unwrap();
        sealed(&mut sealer, Kind::Application, b"");
        sealer.keys.sequence = u64::MAX;
        assert_eq!(sealer.keys.nonce(), Err(Error::Limit));
    }
}
