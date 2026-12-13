//! Per-frame replay over caller storage. The transport owns stream I/O.

use super::MAX_FRAME;
use td_std::{string::String, vec::Vec};

/// Distinguish a malformed header from refused growth and transport failure.
#[derive(Debug, Eq, PartialEq)]
pub enum ReadError<E> {
    Length,
    Storage,
    Input(E),
}

/// Validate the complete header before requesting storage or reading a body.
/// On success `read_exact` must have filled the entire slice. On failure
/// scratch may hold partial input and may be reused for another frame.
pub fn read_in<'a, E>(
    header: [u8; 4],
    scratch: &'a mut Vec<u8>,
    admission: &dyn td_alloc::Reservations,
    read_exact: impl FnOnce(&mut [u8]) -> Result<(), E>,
) -> Result<&'a [u8], ReadError<E>> {
    let length = crate::frame::length(header, MAX_FRAME).map_err(|_| ReadError::Length)?;
    td_alloc::resize_in(admission, scratch, length, 0).map_err(|_| ReadError::Storage)?;
    read_exact(scratch).map_err(ReadError::Input)?;
    Ok(scratch)
}

/// Give the handler an empty reply, then frame the written bytes in place.
/// The handler controls growth. The body borrows only the reply storage.
pub fn reply_in<'a>(
    payload: &[u8],
    reply: &'a mut String,
    handle: impl FnOnce(&[u8], &mut String),
) -> super::Result<([u8; 4], &'a [u8])> {
    reply.clear();
    handle(payload, reply);
    super::frame_parts(reply.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_reply_frames_only_the_current_handlers_bytes() {
        let mut reply = String::from("previous");
        let ptr = reply.as_ptr();
        let result = reply_in(b"abc", &mut reply, |input, out| {
            assert_eq!(input, b"abc");
            assert!(out.is_empty());
            assert_eq!(out.as_ptr(), ptr);
            out.push('猫');
        });
        assert_eq!(result, Ok(([0, 0, 0, 3], "猫".as_bytes())));
        assert_eq!(
            reply_in(b"x", &mut reply, |_, _| {}),
            Err(super::super::Error::Protocol)
        );
        assert!(reply.is_empty());
        assert_eq!(reply.as_ptr(), ptr);
    }

    #[test]
    fn validate_and_admit_before_reading_exactly_one_body() {
        let one = td_alloc::Alloc::new(1);
        let none = td_alloc::Alloc::new(0);
        let mut scratch = Vec::new();
        let mut calls = 0;
        let mut fill = |body: &mut [u8]| {
            calls += 1;
            body.copy_from_slice(b"abc");
            Ok::<_, ()>(())
        };
        for invalid in [0, MAX_FRAME as u32 + 1] {
            assert_eq!(
                read_in(invalid.to_be_bytes(), &mut scratch, &one, &mut fill),
                Err(ReadError::Length)
            );
        }
        let header = 3u32.to_be_bytes();
        assert_eq!(
            read_in(header, &mut scratch, &none, &mut fill),
            Err(ReadError::Storage)
        );
        assert_eq!(
            read_in(header, &mut scratch, &one, fill),
            Ok(b"abc".as_slice())
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn partial_input_stays_unpublished_and_a_shorter_retry_reuses_capacity() {
        let mut scratch = Vec::with_capacity(5);
        let ptr = scratch.as_ptr();
        let none = td_alloc::Alloc::new(0);
        assert_eq!(
            read_in(5u32.to_be_bytes(), &mut scratch, &none, |body| {
                body.fill(b'x');
                Err("short")
            }),
            Err(ReadError::Input("short"))
        );
        let read = read_in(2u32.to_be_bytes(), &mut scratch, &none, |body| {
            body.copy_from_slice(b"ok");
            Ok::<_, ()>(())
        });
        assert_eq!(read, Ok(b"ok".as_slice()));
        assert_eq!(scratch.as_ptr(), ptr);
    }
}
