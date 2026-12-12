//! Control frames and byte fields in caller-supplied storage.

use super::{unhex_into, unhex_len, Error, Result, MAX_FRAME};
use td_std::vec::Vec;

/// One length-prefixed frame. Any refusal poisons it and drops partial text.
#[derive(Default)]
pub struct Decoder(crate::frame::Decoder<Vec<u8>, MAX_FRAME>);

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.push_with(bytes, |size| td_alloc::filled_vec(&admission, size, 0).ok())
    }

    /// Supply an exact payload buffer only when a valid header completes.
    pub fn push_with(
        &mut self,
        bytes: &[u8],
        provide: impl FnOnce(usize) -> Option<Vec<u8>>,
    ) -> Result<()> {
        Ok(self.0.feed(bytes, provide)?)
    }

    pub fn payload(&self) -> Option<&[u8]> {
        self.0.payload()
    }

    pub fn finish(self) -> Result<Vec<u8>> {
        Ok(self.0.finish()?)
    }
}

pub fn frame_into<'a>(payload: &[u8], out: &'a mut [u8]) -> Result<&'a [u8]> {
    Ok(crate::frame::encode_into(payload, out, MAX_FRAME)?)
}

/// Append a whole frame, leaving earlier bytes untouched on refusal.
pub fn append_frame(
    admission: &dyn td_alloc::Reservations,
    out: &mut Vec<u8>,
    payload: &[u8],
) -> Result<()> {
    let header = crate::frame::header(payload.len(), MAX_FRAME)?;
    let len = header
        .len()
        .checked_add(payload.len())
        .ok_or(Error::Limit)?;
    append_bytes(admission, out, len, |bytes| {
        frame_into(payload, bytes).map(|_| ())
    })
}

/// Append one decoded field, preserving all prior bytes on refusal.
pub fn append_unhex(
    admission: &dyn td_alloc::Reservations,
    out: &mut Vec<u8>,
    value: &str,
) -> Result<()> {
    append_bytes(admission, out, unhex_len(value)?, |bytes| {
        unhex_into(value, bytes).map(|_| ())
    })
}

pub(super) fn append_bytes(
    admission: &dyn td_alloc::Reservations,
    out: &mut Vec<u8>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<()>,
) -> Result<()> {
    let start = out.len();
    let end = start.checked_add(len).ok_or(Error::Limit)?;
    td_alloc::resize_in(admission, out, end, 0).map_err(|_| Error::Limit)?;
    out.get_mut(start..)
        .ok_or(Error::Limit)
        .and_then(fill)
        .inspect_err(|_| out.truncate(start))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_completing_a_valid_header_needs_payload_storage() {
        let mut decoder = Decoder::default();
        decoder.push_with(b"\0\0\0", |_| None).unwrap();
        assert_eq!(decoder.push_with(b"\x03abc", |_| None), Err(Error::Limit));
        assert_eq!(decoder.push(b"abc"), Err(Error::Protocol));
        assert_eq!(decoder.finish(), Err(Error::Protocol));

        let mut storage = vec![0; 3];
        let ptr = storage.as_ptr();
        let mut decoder = Decoder::default();
        decoder
            .push_with(b"\0\0\0\x03a", |_| Some(std::mem::take(&mut storage)))
            .unwrap();
        decoder.push_with(b"bc", |_| None).unwrap();
        let payload = decoder.finish().unwrap();
        assert_eq!(payload.as_ptr(), ptr);
        assert_eq!(payload, b"abc");
    }

    #[test]
    fn framing_checks_the_length_before_admission() {
        let one = td_alloc::Alloc::new(1);
        let mut framed = Vec::new();
        assert_eq!(append_frame(&one, &mut framed, b""), Err(Error::Protocol));
        assert_eq!(
            append_frame(&one, &mut framed, &vec![0; MAX_FRAME + 1]),
            Err(Error::Limit)
        );
        let mut out = [0; 7];
        append_frame(&one, &mut framed, b"abc").unwrap();
        assert_eq!(framed, frame_into(b"abc", &mut out).unwrap());
        assert_eq!(
            append_frame(&one, &mut framed, &vec![0; MAX_FRAME]),
            Err(Error::Limit)
        );
        assert_eq!(framed, out);
        framed.clear();
        append_frame(&one, &mut framed, b"abc").unwrap();
        assert_eq!(framed, out);
        assert_eq!(frame_into(b"abcd", &mut out), Err(Error::Limit));
    }

    #[test]
    fn owned_hex_fields_validate_before_admission_and_reuse_storage() {
        let none = td_alloc::Alloc::new(0);
        let mut bytes = Vec::new();
        for invalid in ["", "00a", "002F", "cczz", "--"] {
            assert_eq!(
                append_unhex(&none, &mut bytes, invalid),
                Err(Error::Protocol)
            );
        }
        append_unhex(&none, &mut bytes, "-").unwrap();
        assert_eq!(append_unhex(&none, &mut bytes, "00"), Err(Error::Limit));
        assert!(bytes.is_empty());
        let once = td_alloc::Alloc::new(1);
        append_unhex(&once, &mut bytes, "61ff").unwrap();
        assert_eq!(bytes, [97, 255]);
        assert_eq!(
            append_unhex(&once, &mut bytes, "00xz"),
            Err(Error::Protocol)
        );
        assert_eq!(bytes, [97, 255]);
        bytes.reserve(2);
        append_unhex(&none, &mut bytes, "0001").unwrap();
        assert_eq!(bytes, [97, 255, 0, 1]);
    }

    #[test]
    fn partial_writes_cannot_change_the_previous_payload() -> Result<()> {
        let none = td_alloc::Alloc::new(0);
        let mut bytes = Vec::with_capacity(16);
        append_unhex(&none, &mut bytes, "ff")?;
        let result = append_bytes(&none, &mut bytes, 10, |tail| {
            tail.fill(42);
            Err(Error::Protocol)
        });
        assert_eq!(result, Err(Error::Protocol));
        assert_eq!(bytes, [255]);
        append_frame(&none, &mut bytes, b"ab")?;
        assert_eq!(bytes, [255, 0, 0, 0, 2, b'a', b'b']);
        Ok(())
    }
}
