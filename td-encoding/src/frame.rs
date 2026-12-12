//! Nonempty messages with a four-byte big-endian payload length.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Limit,
}

fn validate(size: usize, limit: usize) -> Result<usize, Error> {
    if size == 0 {
        Err(Error::Invalid)
    } else if size > limit {
        Err(Error::Limit)
    } else {
        Ok(size)
    }
}

pub fn length(header: [u8; 4], limit: usize) -> Result<usize, Error> {
    let size = usize::try_from(u32::from_be_bytes(header)).map_err(|_| Error::Limit)?;
    validate(size, limit)
}

pub fn header(size: usize, limit: usize) -> Result<[u8; 4], Error> {
    let length = u32::try_from(validate(size, limit)?).map_err(|_| Error::Limit)?;
    Ok(length.to_be_bytes())
}

/// Leave the output unchanged on refusal and return only the written prefix.
pub fn encode_into<'a>(payload: &[u8], out: &'a mut [u8], limit: usize) -> Result<&'a [u8], Error> {
    let prefix = header(payload.len(), limit)?;
    let size = prefix
        .len()
        .checked_add(payload.len())
        .ok_or(Error::Limit)?;
    let frame = out.get_mut(..size).ok_or(Error::Limit)?;
    let (head, body) = frame
        .split_at_mut_checked(prefix.len())
        .ok_or(Error::Limit)?;
    head.copy_from_slice(&prefix);
    body.copy_from_slice(payload);
    Ok(frame)
}

/// Incremental reader for exactly one frame. Storage can be a borrowed
/// slice or an owned buffer. A refusal discards it and poisons the reader.
pub struct Decoder<B, const LIMIT: usize> {
    header: [u8; 4],
    header_used: usize,
    storage: Option<B>,
    used: usize,
    failed: bool,
}

impl<B, const LIMIT: usize> Default for Decoder<B, LIMIT> {
    fn default() -> Self {
        Self {
            header: [0; 4],
            header_used: 0,
            storage: None,
            used: 0,
            failed: false,
        }
    }
}

impl<B: core::ops::DerefMut<Target = [u8]>, const LIMIT: usize> Decoder<B, LIMIT> {
    /// Call `provide` once, on completing a valid header. It must return
    /// exactly the requested length, e.g. `scratch.take()?.get_mut(..n)`.
    pub fn feed(
        &mut self,
        bytes: &[u8],
        provide: impl FnOnce(usize) -> Option<B>,
    ) -> Result<(), Error> {
        let result = self.consume(bytes, provide);
        if result.is_err() {
            self.failed = true;
            self.storage = None;
        }
        result
    }

    fn consume(
        &mut self,
        mut bytes: &[u8],
        provide: impl FnOnce(usize) -> Option<B>,
    ) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Invalid);
        }
        if self.header_used < self.header.len() {
            let remaining = self
                .header
                .get_mut(self.header_used..)
                .ok_or(Error::Invalid)?;
            let take = remaining.len().min(bytes.len());
            let (part, rest) = bytes.split_at_checked(take).ok_or(Error::Invalid)?;
            remaining
                .get_mut(..take)
                .ok_or(Error::Invalid)?
                .copy_from_slice(part);
            self.header_used += take;
            bytes = rest;
            if self.header_used < self.header.len() {
                return Ok(());
            }
            let size = length(self.header, LIMIT)?;
            self.storage = Some(
                provide(size)
                    .filter(|buf| buf.len() == size)
                    .ok_or(Error::Limit)?,
            );
        }
        let end = self.used.checked_add(bytes.len()).ok_or(Error::Limit)?;
        self.storage
            .as_deref_mut()
            .and_then(|buf| buf.get_mut(self.used..end))
            .ok_or(Error::Invalid)?
            .copy_from_slice(bytes);
        self.used = end;
        Ok(())
    }

    pub fn payload(&self) -> Option<&[u8]> {
        self.storage.as_deref().filter(|buf| self.used == buf.len())
    }

    /// Transfer the complete payload, rejecting an incomplete header or body.
    pub fn finish(self) -> Result<B, Error> {
        self.storage
            .filter(|buf| self.used == buf.len())
            .ok_or(Error::Invalid)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn length_is_nonzero_bounded_and_representable_on_the_wire() {
        assert_eq!(header(0, 3), Err(Error::Invalid));
        assert_eq!(length([0; 4], 3), Err(Error::Invalid));
        assert_eq!(header(4, 3), Err(Error::Limit));
        assert_eq!(length([0, 0, 0, 4], 3), Err(Error::Limit));
        assert_eq!(length([0, 0, 1, 2], 258), Ok(258));
        if let Ok(too_large) = usize::try_from(u64::from(u32::MAX) + 1) {
            assert_eq!(header(too_large, usize::MAX), Err(Error::Limit));
        }
    }

    #[test]
    fn output_is_atomic_and_does_not_touch_spare_space() {
        let mut out = [0xff; 8];
        assert_eq!(encode_into(b"abc", &mut out, 2), Err(Error::Limit));
        assert_eq!(
            encode_into(b"abc", out.get_mut(..6).unwrap(), 3),
            Err(Error::Limit)
        );
        assert_eq!(out, [0xff; 8]);
        assert_eq!(encode_into(b"abc", &mut out, 3).unwrap(), b"\0\0\0\x03abc");
        assert_eq!(out.last(), Some(&0xff));
    }

    #[test]
    fn borrowed_payload_at_every_split_uses_one_exact_slice() {
        let bytes = b"\0\0\0\x03abc";
        for cut in 0..=bytes.len() {
            let mut storage = [b'!'; 4];
            let mut free = Some(storage.as_mut_slice());
            let mut provide = |n| free.take()?.get_mut(..n);
            let mut decoder = Decoder::<_, 3>::default();
            let (first, rest) = bytes.split_at(cut);
            decoder.feed(first, &mut provide).unwrap();
            assert_eq!(decoder.payload().is_some(), rest.is_empty());
            decoder.feed(rest, &mut provide).unwrap();
            decoder.feed(b"", &mut provide).unwrap();
            assert_eq!(decoder.finish().unwrap(), b"abc");
            assert_eq!(storage, *b"abc!");
        }
    }

    #[test]
    fn invalid_headers_skip_storage_and_failures_drop_it_for_good() {
        for bytes in [[0; 4], [0, 0, 0, 4]] {
            let mut decoder = Decoder::<Vec<u8>, 3>::default();
            let mut called = false;
            assert!(decoder
                .feed(&bytes, |_| {
                    called = true;
                    None
                })
                .is_err());
            assert!(!called);
            assert_eq!(decoder.feed(b"", |_| None), Err(Error::Invalid));
        }
        for size in [2, 4] {
            let mut decoder = Decoder::<Vec<u8>, 3>::default();
            assert_eq!(
                decoder.feed(b"\0\0\0\x03", |_| Some(vec![0; size])),
                Err(Error::Limit)
            );
            assert_eq!(decoder.finish(), Err(Error::Invalid));
        }
        let mut decoder = Decoder::<Vec<u8>, 3>::default();
        decoder
            .feed(b"\0\0\0\x03abc", |_| Some(vec![0; 3]))
            .unwrap();
        assert_eq!(decoder.feed(b"x", |_| None), Err(Error::Invalid));
        assert!(decoder.storage.is_none());
        assert_eq!(decoder.finish(), Err(Error::Invalid));
    }
}
