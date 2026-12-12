//! Big-endian TPM marshaling over borrowed bytes. A short read is `None`;
//! callers turn it into the response code its position calls for.

#[derive(Clone)]
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len()
    }

    /// What is left to read, without reading it.
    pub(crate) fn rest(&self) -> &'a [u8] {
        self.bytes
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.bytes.len() {
            return None;
        }
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Some(head)
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        let [value] = *self.take(1)? else {
            return None;
        };
        Some(value)
    }

    pub(crate) fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    /// A TPM2B: a 16-bit length and that many bytes.
    pub(crate) fn sized(&mut self) -> Option<&'a [u8]> {
        let len = self.u16()?;
        self.take(usize::from(len))
    }
}

/// Writes into a caller's fixed buffer; an overflow is `None`.
pub(crate) struct Writer<'a> {
    bytes: &'a mut [u8],
    len: usize,
}

impl<'a> Writer<'a> {
    pub(crate) fn new(bytes: &'a mut [u8]) -> Self {
        Self { bytes, len: 0 }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.len.checked_add(bytes.len())?;
        self.bytes.get_mut(self.len..end)?.copy_from_slice(bytes);
        self.len = end;
        Some(())
    }

    pub(crate) fn u8(&mut self, value: u8) -> Option<()> {
        self.bytes(&[value])
    }

    pub(crate) fn u16(&mut self, value: u16) -> Option<()> {
        self.bytes(&value.to_be_bytes())
    }

    pub(crate) fn u32(&mut self, value: u32) -> Option<()> {
        self.bytes(&value.to_be_bytes())
    }

    pub(crate) fn sized(&mut self, bytes: &[u8]) -> Option<()> {
        self.u16(u16::try_from(bytes.len()).ok()?)?;
        self.bytes(bytes)
    }

    /// Bytes already written, from `start` to `end`.
    pub(crate) fn slice(&self, start: usize, end: usize) -> Option<&[u8]> {
        self.bytes.get(start..end).filter(|_| end <= self.len)
    }

    pub(crate) fn slice_mut(&mut self, start: usize, end: usize) -> Option<&mut [u8]> {
        let len = self.len;
        self.bytes.get_mut(start..end).filter(|_| end <= len)
    }

    /// Overwrites two bytes already written at `at`.
    pub(crate) fn put_u16(&mut self, at: usize, value: u16) -> Option<()> {
        let end = at.checked_add(2).filter(|end| *end <= self.len)?;
        self.bytes
            .get_mut(at..end)?
            .copy_from_slice(&value.to_be_bytes());
        Some(())
    }

    /// Overwrites one byte already written at `at`.
    pub(crate) fn put_u8(&mut self, at: usize, value: u8) -> Option<()> {
        let byte = self.bytes.get_mut(at).filter(|_| at < self.len)?;
        *byte = value;
        Some(())
    }

    /// Overwrites four bytes already written at `at`.
    pub(crate) fn put_u32(&mut self, at: usize, value: u32) -> Option<()> {
        let end = at.checked_add(4).filter(|end| *end <= self.len)?;
        self.bytes
            .get_mut(at..end)?
            .copy_from_slice(&value.to_be_bytes());
        Some(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn reads_refuse_past_the_end_and_sized_fields_bound_their_length() {
        let mut reader = Reader::new(&[0x01, 0x02, 0x00, 0x02, 0xaa, 0xbb, 0x00, 0x05, 0xcc]);
        assert_eq!(reader.u16(), Some(0x0102));
        assert_eq!(reader.sized(), Some(&[0xaa, 0xbb][..]));
        assert_eq!(reader.sized(), None);
        let mut short = Reader::new(&[1, 2, 3]);
        assert_eq!(short.u32(), None);
        assert_eq!(short.u8(), Some(1));
    }

    #[test]
    fn writes_stop_at_the_buffer_and_patch_only_written_bytes() {
        let mut storage = [0u8; 6];
        let mut writer = Writer::new(&mut storage);
        writer.u16(0x8001).unwrap();
        writer.u32(0).unwrap();
        assert_eq!(writer.u8(1), None);
        writer.put_u32(2, 0x0a0b_0c0d).unwrap();
        assert_eq!(writer.put_u32(3, 0), None);
        assert_eq!(writer.len(), 6);
        assert_eq!(storage, [0x80, 0x01, 0x0a, 0x0b, 0x0c, 0x0d]);
    }
}
