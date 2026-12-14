use crate::allocation::{self, Alloc, Reservations};
use td_std::prelude::*;

static ADMISSION: Alloc = Alloc::UNLIMITED;

pub const HEADER_SIZE: usize = 8;
pub const MAX_MESSAGE: usize = u16::MAX as usize;

#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    pub object: u32,
    pub opcode: u16,
    pub payload: Vec<u8>,
}

pub fn header(bytes: &[u8]) -> Result<Option<(u32, u16, usize)>, String> {
    header_in(&ADMISSION, bytes)
}

fn header_in(
    admission: &dyn Reservations,
    bytes: &[u8],
) -> Result<Option<(u32, u16, usize)>, String> {
    let Some(header) = bytes.first_chunk::<HEADER_SIZE>() else {
        return Ok(None);
    };
    let [a, b, c, d, e, f, g, h] = *header;
    let object = u32::from_ne_bytes([a, b, c, d]);
    let word = u32::from_ne_bytes([e, f, g, h]);
    let opcode = (word & 0xffff) as u16;
    let size = (word >> 16) as usize;
    if object == 0 {
        return Err(
            allocation::string_in(admission, "Wayland object id 0 is invalid").unwrap_or_default(),
        );
    }
    if !(HEADER_SIZE..=MAX_MESSAGE).contains(&size) || !size.is_multiple_of(4) {
        return Err(allocation::format_in(
            admission,
            format_args!("invalid Wayland message size {size}"),
        )
        .unwrap_or_default());
    }
    Ok(Some((object, opcode, size)))
}

pub fn take(bytes: &mut Vec<u8>) -> Result<Option<Message>, String> {
    take_in(&ADMISSION, bytes)
}

/// Take one complete message. On refusal leave the stream unchanged.
/// A refused allocation is reported with an empty error string.
pub fn take_in(
    admission: &dyn Reservations,
    bytes: &mut Vec<u8>,
) -> Result<Option<Message>, String> {
    let Some((object, opcode, size)) = header_in(admission, bytes)? else {
        return Ok(None);
    };
    if bytes.len() < size {
        return Ok(None);
    }
    let payload = bytes.get(HEADER_SIZE..size).ok_or_else(String::new)?;
    let payload = allocation::copy_vec(admission, payload).map_err(|_| String::new())?;
    bytes.drain(..size);
    Ok(Some(Message {
        object,
        opcode,
        payload,
    }))
}

pub struct Cursor<'a> {
    admission: &'a (dyn Reservations + Sync),
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(bytes: &'a [u8]) -> Cursor<'a> {
        Self::new_in(&ADMISSION, bytes)
    }

    /// Charge owned strings and diagnostics to the supplied policy.
    /// On refusal the error string is empty.
    pub fn new_in(admission: &'a (dyn Reservations + Sync), bytes: &'a [u8]) -> Self {
        Cursor {
            admission,
            bytes,
            offset: 0,
        }
    }

    fn error(&self, message: &str) -> String {
        allocation::string_in(self.admission, message).unwrap_or_default()
    }

    pub fn u32(&mut self) -> Result<u32, String> {
        let end = self
            .offset
            .checked_add(4)
            .ok_or_else(|| self.error("Wayland cursor overflow"))?;
        let raw = self
            .bytes
            .get(self.offset..end)
            .and_then(|field| field.first_chunk::<4>())
            .ok_or_else(|| self.error("truncated Wayland u32"))?;
        let value = u32::from_ne_bytes(*raw);
        self.offset = end;
        Ok(value)
    }

    pub fn i32(&mut self) -> Result<i32, String> {
        let value = self.u32()?;
        Ok(i32::from_ne_bytes(value.to_ne_bytes()))
    }

    pub fn string(&mut self) -> Result<String, String> {
        allocation::string_in(self.admission, self.string_ref()?).map_err(|_| String::new())
    }

    /// Borrow a validated, non-null string from the message body.
    pub fn string_ref(&mut self) -> Result<&'a str, String> {
        let length = self.u32()? as usize;
        if length == 0 {
            return Err(self.error("Wayland string has zero length"));
        }
        self.string_of_length(length)
    }

    pub fn optional_string(&mut self) -> Result<Option<String>, String> {
        self.optional_string_ref()?
            .map(|text| allocation::string_in(self.admission, text).map_err(|_| String::new()))
            .transpose()
    }

    /// A null string is distinct from a present, empty field.
    pub fn optional_string_ref(&mut self) -> Result<Option<&'a str>, String> {
        let length = self.u32()? as usize;
        if length == 0 {
            return Ok(None);
        }
        self.string_of_length(length).map(Some)
    }

    fn string_of_length(&mut self, length: usize) -> Result<&'a str, String> {
        let end = self
            .offset
            .checked_add(length)
            .ok_or_else(|| self.error("Wayland string length overflow"))?;
        let raw = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| self.error("truncated Wayland string"))?;
        if raw.last().copied() != Some(0) {
            return Err(self.error("Wayland string lacks its NUL terminator"));
        }
        let text = raw
            .get(..raw.len().saturating_sub(1))
            .ok_or_else(|| self.error("Wayland string underflow"))?;
        let value = core::str::from_utf8(text).map_err(|e| {
            allocation::format_in(
                self.admission,
                format_args!("Wayland string is not UTF-8: {e}"),
            )
            .unwrap_or_default()
        })?;
        let padded = length
            .checked_add(3)
            .map(|sum| sum & !3)
            .ok_or_else(|| self.error("Wayland string padding overflow"))?;
        self.offset = self
            .offset
            .checked_add(padded)
            .ok_or_else(|| self.error("Wayland cursor overflow"))?;
        if self.offset > self.bytes.len() {
            return Err(self.error("truncated Wayland string padding"));
        }
        Ok(value)
    }

    pub fn finish(self) -> Result<(), String> {
        if self.offset != self.bytes.len() {
            return Err(allocation::format_in(
                self.admission,
                format_args!(
                    "Wayland request has {} trailing bytes",
                    self.bytes.len().saturating_sub(self.offset)
                ),
            )
            .unwrap_or_default());
        }
        Ok(())
    }
}

pub struct Builder {
    bytes: Vec<u8>,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    pub fn new() -> Builder {
        Builder { bytes: Vec::new() }
    }

    pub fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn i32(&mut self, value: i32) {
        self.bytes.extend_from_slice(&value.to_ne_bytes());
    }

    pub fn string(&mut self, value: &str) -> Result<(), String> {
        let length = value
            .len()
            .checked_add(1)
            .ok_or_else(|| "Wayland string length overflow".to_string())?;
        self.u32(u32::try_from(length).map_err(|_| "Wayland string is too long".to_string())?);
        self.bytes.extend_from_slice(value.as_bytes());
        self.bytes.push(0);
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
        Ok(())
    }

    pub fn array(&mut self, value: &[u8]) -> Result<(), String> {
        self.u32(u32::try_from(value.len()).map_err(|_| "Wayland array is too long".to_string())?);
        self.bytes.extend_from_slice(value);
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
        Ok(())
    }

    pub fn message(self, object: u32, opcode: u16) -> Result<Vec<u8>, String> {
        if object == 0 {
            return Err("Wayland event object id 0 is invalid".into());
        }
        let size = self
            .bytes
            .len()
            .checked_add(HEADER_SIZE)
            .ok_or_else(|| "Wayland event size overflow".to_string())?;
        if size > MAX_MESSAGE || size % 4 != 0 {
            return Err(format!("Wayland event size {size} is invalid"));
        }
        let mut message = Vec::with_capacity(size);
        message.extend_from_slice(&object.to_ne_bytes());
        let header = (u32::try_from(size).map_err(|_| "Wayland event is too large".to_string())?
            << 16)
            | u32::from(opcode);
        message.extend_from_slice(&header.to_ne_bytes());
        message.extend_from_slice(&self.bytes);
        Ok(message)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn message_round_trip_preserves_header_and_payload() {
        let mut builder = Builder::new();
        builder.u32(17);
        builder.string("wl_compositor").unwrap();
        let encoded = builder.message(2, 0).unwrap();
        let mut input = encoded.clone();
        let message = take(&mut input).unwrap().unwrap();
        assert_eq!(message.object, 2);
        assert_eq!(message.opcode, 0);
        let mut cursor = Cursor::new(&message.payload);
        assert_eq!(cursor.u32().unwrap(), 17);
        assert_eq!(cursor.string().unwrap(), "wl_compositor");
        cursor.finish().unwrap();
        assert!(input.is_empty());
    }

    #[test]
    fn refused_payload_keeps_both_messages_available() {
        let mut builder = Builder::new();
        builder.string("sample").unwrap();
        let mut bytes = builder.message(4, 5).unwrap();
        bytes.extend(Builder::new().message(4, 6).unwrap());
        let saved = bytes.clone();
        let none = Alloc::new(0);
        assert_eq!(take_in(&none, &mut bytes), Err(String::new()));
        assert_eq!(bytes, saved);
        let first = take_in(&Alloc::new(1), &mut bytes).unwrap().unwrap();
        assert_eq!(first.opcode, 5);
        let mut cursor = Cursor::new(&first.payload);
        let s = cursor.string_ref().unwrap();
        cursor.finish().unwrap();
        assert_eq!(s, "sample");
        assert_eq!(s.as_ptr(), first.payload.get(4..).unwrap().as_ptr());
        assert_eq!(take_in(&none, &mut bytes).unwrap().unwrap().opcode, 6);
        assert!(bytes.is_empty());
    }

    #[test]
    fn refused_diagnostics_still_reject_malformed_fields() {
        let none = Alloc::new(0);
        for body in [
            &[][..],
            &[0; 4],
            &[2, 0, 0, 0, 1, 1, 0, 0],
            &[2, 0, 0, 0, 255, 0, 0, 0],
            &[2, 0, 0, 0, 1, 0],
        ] {
            assert_eq!(Cursor::new_in(&none, body).string_ref(), Err(String::new()));
            assert!(!Cursor::new(body).string_ref().unwrap_err().is_empty());
        }
        let body = &[2, 0, 0, 0, b'x', 0, 0, 0];
        assert_eq!(Cursor::new_in(&none, body).string_ref(), Ok("x"));
        assert_eq!(Cursor::new_in(&none, body).string(), Err(String::new()));
        assert_eq!(Cursor::new_in(&none, body).finish(), Err(String::new()));
        let mut bad = vec![0; HEADER_SIZE];
        assert_eq!(take_in(&none, &mut bad), Err(String::new()));
        assert_eq!(bad.len(), HEADER_SIZE);
    }

    #[test]
    fn optional_fields_borrow_their_bytes_and_validate_padding() {
        let mut builder = Builder::new();
        builder.u32(0);
        builder.string("").unwrap();
        builder.string("猫").unwrap();
        let mut cursor = Cursor::new(&builder.bytes);
        assert_eq!(cursor.optional_string_ref().unwrap(), None);
        assert_eq!(cursor.optional_string_ref().unwrap(), Some(""));
        assert_eq!(cursor.string_ref().unwrap(), "猫");
        cursor.finish().unwrap();
        let mut builder = Builder::new();
        builder.string("x").unwrap();
        builder.bytes.pop();
        assert!(Cursor::new(&builder.bytes).string_ref().is_err());
    }

    #[test]
    fn parser_waits_for_a_complete_message() {
        let mut builder = Builder::new();
        builder.u32(1);
        let encoded = builder.message(1, 0).unwrap();
        let mut partial = encoded.get(..6).unwrap().to_vec();
        assert!(take(&mut partial).unwrap().is_none());
    }

    #[test]
    fn parser_rejects_invalid_sizes_and_strings() {
        let mut bad = Vec::new();
        bad.extend_from_slice(&1u32.to_ne_bytes());
        bad.extend_from_slice(&((7u32 << 16) | 1).to_ne_bytes());
        assert!(header(&bad).is_err());

        let mut cursor = Cursor::new(&[2, 0, 0, 0, b'x', b'y', 0, 0]);
        assert!(cursor.string().is_err());
    }

    #[test]
    fn nullable_strings_distinguish_null_from_empty_payloads() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(&2u32.to_ne_bytes());
        bytes.extend_from_slice(b"x\0\0\0");
        let mut cursor = Cursor::new(&bytes);
        assert_eq!(cursor.optional_string().unwrap(), None);
        assert_eq!(cursor.optional_string().unwrap(), Some("x".to_string()));
        cursor.finish().unwrap();
    }
}
