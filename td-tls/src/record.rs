//! Records (RFC 8446 5, RFC 5246 6): their framing, and sealing and opening
//! them.
use super::prf::Traffic;
use super::schedule::{Digest, Secret};
use super::suite::Suite;
use super::Error;
use td_primitives::aes_gcm::AesGcm;
use td_primitives::{chacha20_poly1305, ct};

pub(crate) const HEADER: usize = 5;
pub(crate) const TAG: usize = 16;
/// The most content one record carries.
pub const MAX_CONTENT: usize = 1 << 14;
/// What a TLS 1.3 record is longer than its content.
pub(crate) const OVERHEAD: usize = HEADER + 1 + TAG;
/// What a TLS 1.2 record is at most.
#[cfg(test)]
pub(crate) const OVERHEAD_TLS12: usize = HEADER + 8 + TAG;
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
/// not all there. It may be longer than `bytes`: the caller reads that many
/// before lending them. On an error it lends what it has, once, for the alert
/// to send.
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
    // TLS 1.2 seals its handshake and its alerts too and does not hide them.
    let most = match kind {
        Kind::ChangeCipherSpec => MAX_CONTENT,
        _ => MAX_CONTENT + 256,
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

impl Cipher {
    /// From the octets of `key` the suite has a use for.
    fn new(suite: Suite, key: &[u8; 32]) -> Result<Self, Error> {
        Ok(match suite {
            Suite::Aes256GcmSha384 => Self::Aes(AesGcm::new_256(key)),
            Suite::Aes128GcmSha256 => {
                Self::Aes(AesGcm::new_128(key.first_chunk().ok_or(Error::Limit)?))
            }
            Suite::ChaCha20Poly1305Sha256 => Self::ChaCha(*key),
        })
    }

    fn seal(&self, nonce: &[u8; 12], with: &[u8], data: &mut [u8]) -> Result<[u8; TAG], Error> {
        match self {
            Self::Aes(aes) => aes.seal(nonce, with, data),
            Self::ChaCha(key) => chacha20_poly1305::seal(key, nonce, with, data),
        }
        .map_err(|_| Error::Record)
    }

    fn open(
        &self,
        nonce: &[u8; 12],
        with: &[u8],
        data: &mut [u8],
        tag: &[u8; TAG],
    ) -> Result<(), Error> {
        match self {
            Self::Aes(aes) => aes.open(nonce, with, data, tag),
            Self::ChaCha(key) => chacha20_poly1305::open(key, nonce, with, data, tag),
        }
        .map_err(|_| Error::Record)
    }
}

/// Where a key came from, and so how its records look.
enum Epoch {
    /// The secret it was made from, and the key after it will be.
    Tls13(Secret),
    /// From the master secret, for good. A record carries this much of its
    /// nonce, at the nonce's end.
    Tls12 { carried: usize },
}

/// One direction's key, and the count its nonces come from.
struct Keys {
    suite: Suite,
    epoch: Epoch,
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
    fn new(suite: Suite, epoch: Epoch, traffic: &Traffic) -> Result<Self, Error> {
        Ok(Self {
            suite,
            epoch,
            cipher: Cipher::new(suite, &traffic.key)?,
            iv: traffic.iv,
            sequence: 0,
        })
    }

    fn tls13(suite: Suite, secret: Secret) -> Result<Self, Error> {
        let mut traffic = Traffic::blank();
        let (length, _) = suite.lengths();
        let key = traffic.key.get_mut(..length).ok_or(Error::Limit)?;
        secret.fill(b"key", key)?;
        secret.fill(b"iv", &mut traffic.iv)?;
        Self::new(suite, Epoch::Tls13(secret), &traffic)
    }

    fn tls12(suite: Suite, traffic: &Traffic) -> Result<Self, Error> {
        let (_, implicit) = suite.lengths();
        let carried = traffic.iv.len() - implicit;
        Self::new(suite, Epoch::Tls12 { carried }, traffic)
    }

    /// The secret of a TLS 1.3 key. No other has a use for one.
    fn secret(&self) -> Result<&Secret, Error> {
        match &self.epoch {
            Epoch::Tls13(secret) => Ok(secret),
            Epoch::Tls12 { .. } => Err(Error::Unexpected),
        }
    }

    fn update(&mut self) -> Result<(), Error> {
        *self = Self::tls13(self.suite, self.secret()?.update()?)?;
        Ok(())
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

    /// What a TLS 1.2 record is sealed with beside its content: the count and
    /// the header it would have in the clear (RFC 5246 6.2.3.3).
    fn beside(&self, kind: Kind, length: usize) -> Result<[u8; 8 + HEADER], Error> {
        let mut with = [0; 8 + HEADER];
        let count = self.sequence.to_be_bytes();
        let from = count.into_iter().chain(head(kind, 3, length)?);
        with.iter_mut().zip(from).for_each(|(to, from)| *to = from);
        Ok(with)
    }
}

/// The dummy message middleboxes want before a protected flight (RFC 8446
/// D.4), and in TLS 1.2 what says that this side's key is in use.
pub(crate) const COMPATIBILITY: &[u8] = &[1];

pub(crate) fn compatibility(out: &mut [u8]) -> Result<usize, Error> {
    plain(Kind::ChangeCipherSpec, 3, COMPATIBILITY, out)
}

/// Protects what this side sends.
pub(crate) struct Sealer(Keys);

impl Sealer {
    pub(crate) fn new(suite: Suite, secret: Secret) -> Result<Self, Error> {
        Keys::tls13(suite, secret).map(Self)
    }

    pub(crate) fn tls12(suite: Suite, traffic: &Traffic) -> Result<Self, Error> {
        Keys::tls12(suite, traffic).map(Self)
    }

    /// This side's Finished in TLS 1.3, whose key comes from its handshake
    /// secret.
    pub(crate) fn finished(&self, transcript: &Digest) -> Result<Digest, Error> {
        self.0.secret()?.finished(transcript)
    }

    /// Whether the key has sealed all it may but one record: the KeyUpdate
    /// that replaces it, or in TLS 1.2 the close_notify.
    pub(crate) fn is_spent(&self) -> bool {
        self.0.sequence >= MAX_SEALED - 1
    }

    /// Whether another key can take over from this one.
    pub(crate) fn has_next(&self) -> bool {
        matches!(self.0.epoch, Epoch::Tls13(_))
    }

    pub(crate) fn update(&mut self) -> Result<(), Error> {
        self.0.update()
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
        if self.0.sequence >= MAX_SEALED {
            return Err(Error::Limit);
        }
        // Before the content, or behind it as TLS 1.3's hidden kind.
        let (before, behind) = match self.0.epoch {
            Epoch::Tls13(_) => (0, 1),
            Epoch::Tls12 { carried } => (carried, 0),
        };
        let whole = HEADER + before + content.len() + behind + TAG;
        let (header, rest) = out
            .get_mut(..whole)
            .and_then(|out| out.split_first_chunk_mut::<HEADER>())
            .ok_or(Error::Buffer)?;
        let (rest, tag) = rest.split_last_chunk_mut::<TAG>().ok_or(Error::Buffer)?;
        let (explicit, inner) = rest.split_at_mut_checked(before).ok_or(Error::Buffer)?;
        let last = [kind.code()];
        for (to, from) in inner.iter_mut().zip(content.iter().chain(&last)) {
            *to = *from;
        }
        let length = whole - HEADER;
        *tag = match self.0.epoch {
            Epoch::Tls13(_) => {
                *header = head(Kind::Application, 3, length)?;
                let nonce = self.0.nonce()?;
                self.0.cipher.seal(&nonce, header, inner)?
            }
            Epoch::Tls12 { .. } => {
                *header = head(kind, 3, length)?;
                let with = self.0.beside(kind, content.len())?;
                let nonce = self.0.nonce()?;
                for (to, from) in explicit.iter_mut().rev().zip(nonce.iter().rev()) {
                    *to = *from;
                }
                self.0.cipher.seal(&nonce, &with, inner)?
            }
        };
        Ok(whole)
    }
}

/// Opens what the peer sends.
pub(crate) struct Opener(Keys);

impl Opener {
    pub(crate) fn new(suite: Suite, secret: Secret) -> Result<Self, Error> {
        Keys::tls13(suite, secret).map(Self)
    }

    pub(crate) fn tls12(suite: Suite, traffic: &Traffic) -> Result<Self, Error> {
        Keys::tls12(suite, traffic).map(Self)
    }

    pub(crate) fn update(&mut self) -> Result<(), Error> {
        self.0.update()
    }

    /// The Finished the peer must send in TLS 1.3.
    pub(crate) fn finished(&self, transcript: &Digest) -> Result<Digest, Error> {
        self.0.secret()?.finished(transcript)
    }

    /// Open one protected record's body where it lies: its content, and its
    /// kind, which TLS 1.3 seals with it and TLS 1.2 says outside.
    pub(crate) fn open<'r>(
        &mut self,
        outer: Kind,
        header: &[u8; HEADER],
        body: &'r mut [u8],
    ) -> Result<(Kind, &'r mut [u8]), Error> {
        match (&self.0.epoch, outer) {
            (Epoch::Tls13(_), Kind::Application) => self.open_tls13(header, body),
            (Epoch::Tls12 { carried }, Kind::Application | Kind::Handshake | Kind::Alert) => {
                let carried = *carried;
                self.open_tls12(outer, carried, body)
            }
            _ => Err(Error::Unexpected),
        }
    }

    fn open_tls13<'r>(
        &mut self,
        header: &[u8; HEADER],
        body: &'r mut [u8],
    ) -> Result<(Kind, &'r mut [u8]), Error> {
        let (inner, tag) = body.split_last_chunk_mut::<TAG>().ok_or(Error::Record)?;
        let nonce = self.0.nonce()?;
        self.0.cipher.open(&nonce, header, inner, tag)?;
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

    fn open_tls12<'r>(
        &mut self,
        kind: Kind,
        carried: usize,
        body: &'r mut [u8],
    ) -> Result<(Kind, &'r mut [u8]), Error> {
        let (explicit, rest) = body.split_at_mut_checked(carried).ok_or(Error::Record)?;
        let (content, tag) = rest.split_last_chunk_mut::<TAG>().ok_or(Error::Record)?;
        if content.len() > MAX_CONTENT {
            return Err(Error::Overflow);
        }
        let with = self.0.beside(kind, content.len())?;
        // What the peer carries is its to choose; the count is sealed anyway.
        let mut nonce = self.0.nonce()?;
        for (to, from) in nonce.iter_mut().rev().zip(explicit.iter().rev()) {
            *to = *from;
        }
        self.0.cipher.open(&nonce, &with, content, tag)?;
        Ok((kind, content))
    }
}

#[cfg(test)]
impl Sealer {
    /// As if there were so many records left to seal.
    pub(crate) fn wear(&mut self, left: u64) {
        self.0.sequence = MAX_SEALED - left;
    }
}

#[cfg(test)]
impl Opener {
    pub(crate) fn wear(&mut self, left: u64) {
        self.0.sequence = MAX_SEALED - left;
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
        let (outer, header, body) = split(&mut record)?;
        let (kind, content) = opener.open(outer, &header, body)?;
        Ok((kind, content.to_vec()))
    }

    /// A record of this inner plaintext, padding and all.
    fn inner(suite: Suite, inner: &[u8]) -> Vec<u8> {
        let mut keys = Keys::tls13(suite, secret(suite)).unwrap();
        let header = head(Kind::Application, 3, inner.len() + TAG).unwrap();
        let mut body = inner.to_vec();
        let nonce = keys.nonce().unwrap();
        let tag = keys.cipher.seal(&nonce, &header, &mut body);
        [&header[..], &body, &tag.unwrap()].concat()
    }

    #[test]
    fn frames() {
        assert_eq!(frame(&[]), Ok(None));
        for short in 1..HEADER {
            assert_eq!(frame(&[22, 3, 1, 0, 9][..short]), Ok(None));
        }
        assert_eq!(frame(&[22, 3, 1, 0, 9]), Ok(Some(14)));
        assert_eq!(frame(&[20, 3, 3, 0x40, 0]), Ok(Some(HEADER + MAX_CONTENT)));
        assert_eq!(frame(&[20, 3, 3, 0x40, 1]), Err(Error::Overflow));
        for kind in 21..24 {
            assert_eq!(frame(&[kind, 3, 3, 0x41, 0]), Ok(Some(MAX_RECORD)));
            assert_eq!(frame(&[kind, 3, 3, 0x41, 1]), Err(Error::Overflow));
        }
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

    fn older(suite: Suite) -> (Sealer, Opener) {
        let traffic = || Traffic {
            key: [0x11; 32],
            iv: [0x22; 12],
        };
        (
            Sealer::tls12(suite, &traffic()).unwrap(),
            Opener::tls12(suite, &traffic()).unwrap(),
        )
    }

    /// The layout and nonce of RFC 5288 3 and of RFC 7905 2, and the rest of
    /// RFC 5246 6.2.3.3, made from the ciphers alone.
    #[test]
    fn a_tls12_record_is_as_the_rfcs_have_it() {
        for suite in Suite::ALL {
            let (mut sealer, mut opener) = older(*suite);
            for (sequence, kind) in [(0, Kind::Handshake), (1, Kind::Application)] {
                let count = u64::to_be_bytes(sequence);
                let mut nonce = [0x22; 12];
                for (to, count) in nonce[4..].iter_mut().zip(count) {
                    *to ^= count;
                }
                let with = [&count[..], &[kind.code(), 3, 3, 0, 5]].concat();
                let mut data = *b"hello";
                let short = [0x11; 16];
                let (explicit, tag) = match suite {
                    Suite::ChaCha20Poly1305Sha256 => {
                        let tag = chacha20_poly1305::seal(&[0x11; 32], &nonce, &with, &mut data);
                        (&[][..], tag.unwrap())
                    }
                    Suite::Aes256GcmSha384 => {
                        let aes = AesGcm::new_256(&[0x11; 32]);
                        (&nonce[4..], aes.seal(&nonce, &with, &mut data).unwrap())
                    }
                    Suite::Aes128GcmSha256 => {
                        let aes = AesGcm::new_128(&short);
                        (&nonce[4..], aes.seal(&nonce, &with, &mut data).unwrap())
                    }
                };
                let body = [explicit, &data, &tag].concat();
                let head = [kind.code(), 3, 3, 0, body.len() as u8];
                let expected = [&head[..], &body].concat();
                let mut out = [0; 64];
                let length = sealer.seal(kind, b"hello", &mut out).unwrap();
                assert_eq!(out[..length], expected);
                assert_eq!(opened(&mut opener, &expected), Ok((kind, b"hello".into())));
            }
            assert!(!sealer.has_next());
            assert_eq!(sealer.update(), Err(Error::Unexpected));
        }
    }

    /// A peer may carry any nonce: what orders its records is sealed anyway.
    #[test]
    fn a_tls12_nonce_is_the_peers_to_choose() {
        let (_, mut opener) = older(Suite::Aes128GcmSha256);
        let aes = AesGcm::new_128(&[0x11; 16]);
        let nonce = [0x22, 0x22, 0x22, 0x22, 9, 8, 7, 6, 5, 4, 3, 2];
        let seal = |sequence: u8| {
            let mut data = *b"hello";
            let with = [0, 0, 0, 0, 0, 0, 0, sequence, 23, 3, 3, 0, 5];
            let tag = aes.seal(&nonce, &with, &mut data).unwrap();
            [&[23, 3, 3, 0, 29], &nonce[4..], &data, &tag].concat()
        };
        let (first, second, again) = (seal(0), seal(1), seal(1));
        let hello = Ok((Kind::Application, b"hello".to_vec()));
        assert_eq!(opened(&mut opener, &first), hello);
        assert_eq!(opened(&mut opener, &second), hello);
        assert_eq!(opened(&mut opener, &again), Err(Error::Record));
    }

    #[test]
    fn a_changed_tls12_record_does_not_open() {
        for suite in Suite::ALL {
            let longest = vec![7; MAX_CONTENT];
            let mut out = vec![0; MAX_CONTENT + 1 + OVERHEAD_TLS12];
            let length = older(*suite).0.seal(Kind::Alert, b"content", &mut out);
            let record = out[..length.unwrap()].to_vec();
            assert!(opened(&mut older(*suite).1, &record).is_ok());
            for at in 0..record.len() {
                for bit in 0..8 {
                    let mut changed = record.clone();
                    changed[at] ^= 1 << bit;
                    let result = opened(&mut older(*suite).1, &changed);
                    // The version is sealed as it must be, whatever is said.
                    assert!(result.is_err() || at == 2, "{at}");
                }
            }
            for length in HEADER..record.len() {
                let mut cut = record[..length].to_vec();
                cut[4] = (length - HEADER) as u8;
                assert!(opened(&mut older(*suite).1, &cut).is_err(), "{length}");
            }
            let mut sealer = older(*suite).0;
            assert!(sealer.seal(Kind::Application, &longest, &mut out).is_ok());
            let more = sealer.seal(Kind::Application, &[0; MAX_CONTENT + 1], &mut out);
            assert_eq!(more, Err(Error::Overflow));
            let small = sealer.seal(Kind::Application, b"abc", &mut [0; 3 + 20]);
            assert_eq!(small, Err(Error::Buffer));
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
        sealer.0.sequence = MAX_SEALED - 1;
        assert!(sealer.is_spent());
        sealed(&mut sealer, Kind::Handshake, b"update");
        let mut out = [0; 64];
        assert_eq!(
            sealer.seal(Kind::Application, b"", &mut out),
            Err(Error::Limit)
        );
        sealer.update().unwrap();
        sealed(&mut sealer, Kind::Application, b"");
        sealer.0.sequence = u64::MAX;
        assert_eq!(sealer.0.nonce(), Err(Error::Limit));
    }
}
