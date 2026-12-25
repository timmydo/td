//! Handshake messages joined from records in the caller's storage.
use super::codec::Reader;
use super::message::{FINISHED, HEADER};
use super::message_tls12::{CLIENT_KEY_EXCHANGE, SERVER_HELLO_DONE};
use super::Error;

/// The message being joined lies behind one kept from before: the peer's
/// Certificate, which its CertificateVerify is judged with.
pub(crate) struct Joiner<S> {
    storage: S,
    kept: usize,
    have: usize,
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> Joiner<S> {
    pub(crate) fn new(storage: S) -> Self {
        Self {
            storage,
            kept: 0,
            have: 0,
        }
    }

    /// Whether no message is half read.
    pub(crate) fn is_idle(&self) -> bool {
        self.have == 0
    }

    /// Move what the message still lacks from `input`; whether it is whole.
    /// `limit` is asked for the longest body of the message's type, before
    /// any of that body is taken.
    pub(crate) fn take_from(
        &mut self,
        input: &mut &[u8],
        limit: impl Fn(u8) -> Result<usize, Error>,
    ) -> Result<bool, Error> {
        self.fill(input, HEADER)?;
        let Some(header) = self.message().first_chunk::<HEADER>() else {
            return Ok(false);
        };
        let [kind, high, middle, low] = *header;
        let length = Reader::new(&[high, middle, low]).u24()?;
        if length > limit(kind)? {
            return Err(match kind {
                // None is so long in any form, so this is no matter of size.
                FINISHED | SERVER_HELLO_DONE | CLIENT_KEY_EXCHANGE => Error::Decode,
                _ => Error::Limit,
            });
        }
        self.fill(input, HEADER + length)?;
        Ok(self.have == HEADER + length)
    }

    /// Take from `input` until the message has `whole` bytes, as far as it goes.
    fn fill(&mut self, input: &mut &[u8], whole: usize) -> Result<(), Error> {
        let missing = whole.saturating_sub(self.have);
        let (taken, rest) = input.split_at(missing.min(input.len()));
        let end = self.kept + whole.max(self.have);
        let place = self
            .storage
            .as_mut()
            .get_mut(..end)
            .and_then(|storage| storage.get_mut(self.kept + self.have..))
            .ok_or(Error::Limit)?;
        for (to, from) in place.iter_mut().zip(taken) {
            *to = *from;
        }
        self.have += taken.len();
        *input = rest;
        Ok(())
    }

    /// The message so far, header and all.
    pub(crate) fn message(&self) -> &[u8] {
        self.storage
            .as_ref()
            .get(self.kept..self.kept + self.have)
            .unwrap_or(&[])
    }

    pub(crate) fn body(&self) -> &[u8] {
        self.message().get(HEADER..).unwrap_or(&[])
    }

    pub(crate) fn clear(&mut self) {
        self.have = 0;
    }

    /// The storage behind what is kept, to make a message of this side's in;
    /// the one last joined is done with.
    pub(crate) fn room(&mut self) -> &mut [u8] {
        self.have = 0;
        self.storage
            .as_mut()
            .get_mut(self.kept..)
            .unwrap_or_default()
    }

    /// Keep this message and join the next behind it.
    pub(crate) fn keep(&mut self) {
        self.kept += self.have;
        self.have = 0;
    }

    pub(crate) fn kept_body(&self) -> &[u8] {
        self.storage.as_ref().get(HEADER..self.kept).unwrap_or(&[])
    }

    pub(crate) fn into_storage(self) -> (S, usize) {
        (self.storage, self.kept)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const ONE: &[u8] = b"\x0b\0\0\x03abc";
    const TWO: &[u8] = b"\x0f\0\0\x01d";

    fn limit(kind: u8) -> Result<usize, Error> {
        match kind {
            11 => Ok(3),
            15 => Ok(1),
            _ => Err(Error::Unexpected),
        }
    }

    #[test]
    fn messages_are_joined_however_they_are_cut() {
        let both = [ONE, TWO].concat();
        for first in 0..=both.len() {
            for second in first..=both.len() {
                let mut joiner = Joiner::new([0; 12]);
                let mut messages = vec![];
                for mut part in [&both[..first], &both[first..second], &both[second..]] {
                    while !part.is_empty() {
                        if joiner.take_from(&mut part, limit).unwrap() {
                            messages.push(joiner.message().to_vec());
                            joiner.keep();
                        }
                    }
                }
                assert_eq!(messages, [ONE, TWO]);
                assert!(joiner.is_idle());
                assert_eq!(joiner.kept_body(), &both[HEADER..]);
            }
        }
    }

    #[test]
    fn a_message_is_refused_at_its_header() {
        let take = |mut bytes: &[u8], storage: &mut [u8]| {
            Joiner::new(storage).take_from(&mut bytes, limit)
        };
        assert_eq!(take(b"\x0b\0\0\x04", &mut [0; 99]), Err(Error::Limit));
        assert_eq!(take(b"\x0b\xff\xff\xff", &mut [0; 99]), Err(Error::Limit));
        assert_eq!(take(b"\x0c\0\0\0", &mut [0; 99]), Err(Error::Unexpected));
        // Allowed, but more than the storage lent.
        assert_eq!(take(b"\x0b\0\0\x03", &mut [0; 6]), Err(Error::Limit));
        assert_eq!(take(b"\x0b\0\0\x03", &mut [0; 7]), Ok(false));
        assert_eq!(take(b"\x0b", &mut [0; 3]), Err(Error::Limit));
    }
}
