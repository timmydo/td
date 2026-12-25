//! TLS's presentation language: big-endian integers and length-prefixed runs.
use super::Error;

#[derive(Clone, Copy)]
pub(crate) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn rest(self) -> &'a [u8] {
        self.0
    }

    pub(crate) fn end(self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Decode)
        }
    }

    pub(crate) fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(Error::Decode)?;
        self.0 = rest;
        Ok(taken)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<&'a [u8; N], Error> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(Error::Decode)?;
        self.0 = rest;
        Ok(taken)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, Error> {
        self.array().map(|[byte]| *byte)
    }

    pub(crate) fn u16(&mut self) -> Result<u16, Error> {
        self.array().map(|bytes| u16::from_be_bytes(*bytes))
    }

    pub(crate) fn u24(&mut self) -> Result<usize, Error> {
        let [high, middle, low] = *self.array()?;
        Ok(usize::from(high) << 16 | usize::from(middle) << 8 | usize::from(low))
    }

    pub(crate) fn run8(&mut self) -> Result<&'a [u8], Error> {
        let length = self.u8()?;
        self.take(length.into())
    }

    pub(crate) fn run16(&mut self) -> Result<&'a [u8], Error> {
        let length = self.u16()?;
        self.take(length.into())
    }

    pub(crate) fn run24(&mut self) -> Result<&'a [u8], Error> {
        let length = self.u24()?;
        self.take(length)
    }
}

/// A run of at most `N` bytes, kept past what it was read from.
#[derive(Clone, Copy)]
pub(crate) struct Short<const N: usize> {
    bytes: [u8; N],
    length: usize,
}

impl<const N: usize> Short<N> {
    pub(crate) fn new(from: &[u8]) -> Result<Self, Error> {
        let mut bytes = [0; N];
        let place = bytes.get_mut(..from.len()).ok_or(Error::Limit)?;
        for (to, from) in place.iter_mut().zip(from) {
            *to = *from;
        }
        Ok(Self {
            bytes,
            length: from.len(),
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
}

/// Fills a caller's buffer from its start.
pub(crate) struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(out: &'a mut [u8]) -> Self {
        Self { out, at: 0 }
    }

    pub(crate) fn len(&self) -> usize {
        self.at
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self.at + bytes.len();
        let to = self.out.get_mut(self.at..end).ok_or(Error::Buffer)?;
        for (to, from) in to.iter_mut().zip(bytes) {
            *to = *from;
        }
        self.at = end;
        Ok(())
    }

    pub(crate) fn u16(&mut self, value: u16) -> Result<(), Error> {
        self.bytes(&value.to_be_bytes())
    }

    /// What `fill` writes, behind its length in `N` bytes.
    fn run<const N: usize>(
        &mut self,
        fill: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let start = self.at;
        self.bytes(&[0; N])?;
        fill(self)?;
        let mut length = self.at - start - N;
        let prefix = self.out.get_mut(start..start + N).ok_or(Error::Buffer)?;
        for byte in prefix.iter_mut().rev() {
            *byte = (length & 0xff) as u8;
            length >>= 8;
        }
        if length != 0 {
            return Err(Error::Limit);
        }
        Ok(())
    }

    pub(crate) fn run8(
        &mut self,
        fill: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.run::<1>(fill)
    }

    pub(crate) fn run16(
        &mut self,
        fill: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.run::<2>(fill)
    }

    pub(crate) fn run24(
        &mut self,
        fill: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.run::<3>(fill)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_written_and_read_back() {
        let mut out = [0xff; 12];
        let mut writer = Writer::new(&mut out);
        writer
            .run24(|w| w.run16(|w| w.run8(|w| w.bytes(b"abc"))))
            .unwrap();
        assert_eq!(writer.len(), 9);
        assert_eq!(&out, b"\0\0\x06\0\x04\x03abc\xff\xff\xff");
        let mut outer = Reader::new(&out);
        let mut inner = Reader::new(outer.run24().unwrap());
        let mut last = Reader::new(inner.run16().unwrap());
        assert_eq!(last.run8(), Ok(&b"abc"[..]));
        assert_eq!((inner.end(), last.end()), (Ok(()), Ok(())));
        assert_eq!(outer.end(), Err(Error::Decode));
    }

    #[test]
    fn nothing_is_read_or_written_past_the_end() {
        for (bytes, read) in [
            (&b"\x02a"[..], Reader::run8 as fn(&mut Reader<'static>) -> _),
            (b"\0\x02a", Reader::run16),
            (b"\0", Reader::run16),
            (b"\0\0\x02a", Reader::run24),
            (b"\0\0", Reader::run24),
        ] {
            assert_eq!(read(&mut Reader::new(bytes)), Err(Error::Decode));
        }
        let mut out = [0; 3];
        let mut writer = Writer::new(&mut out);
        assert_eq!(writer.run16(|w| w.bytes(b"ab")), Err(Error::Buffer));
        let mut out = [0; 300];
        let mut writer = Writer::new(&mut out);
        assert_eq!(writer.run8(|w| w.bytes(&[0; 256])), Err(Error::Limit));
    }
}
