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

/// Consecutive frames distinguish clean EOF between requests from
/// truncation and stop at the first transport or handler failure.
#[derive(Debug, Eq, PartialEq)]
pub enum RunError<E> {
    Length,
    Storage,
    Truncated,
    InvalidCount,
    Input(E),
    Response(E),
}

fn fill<E>(
    mut bytes: &mut [u8],
    read: &mut impl FnMut(&mut [u8]) -> Result<usize, E>,
) -> Result<bool, RunError<E>> {
    let mut started = false;
    while !bytes.is_empty() {
        match read(bytes).map_err(RunError::Input)? {
            0 if !started => return Ok(false),
            0 => return Err(RunError::Truncated),
            n => {
                started = true;
                bytes = bytes.get_mut(n..).ok_or(RunError::InvalidCount)?;
            }
        }
    }
    Ok(true)
}

/// Ask only for bytes of the current header or admitted body. The
/// reader handles interruptions and returns zero for EOF. Finish the
/// response before attempting to read the next header.
pub fn run_in<E>(
    scratch: &mut Vec<u8>,
    admission: &dyn td_alloc::Reservations,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, E>,
    mut respond: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), RunError<E>> {
    let mut header = [0; 4];
    while fill(&mut header, &mut read)? {
        let payload = read_in(header, scratch, admission, |bytes| {
            if !fill(bytes, &mut read)? {
                return Err(RunError::Truncated);
            }
            Ok(())
        })
        .map_err(|err| match err {
            ReadError::Length => RunError::Length,
            ReadError::Storage => RunError::Storage,
            ReadError::Input(error) => error,
        })?;
        respond(payload).map_err(RunError::Response)?;
    }
    Ok(())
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

#[derive(Debug, Eq, PartialEq)]
pub enum WriteError<E> {
    Length,
    Stalled,
    InvalidCount,
    Output(E),
}

/// Write exactly one framed response. The transport retries interruptions.
/// A malformed pair or a failed prefix never reaches the flush callback.
pub fn write_reply<W, E>(
    output: &mut W,
    header: [u8; 4],
    body: &[u8],
    mut write: impl FnMut(&mut W, &[u8]) -> Result<usize, E>,
    flush: impl FnOnce(&mut W) -> Result<(), E>,
) -> Result<(), WriteError<E>> {
    if crate::frame::length(header, MAX_FRAME).ok() != Some(body.len()) {
        return Err(WriteError::Length);
    }
    for mut part in [header.as_slice(), body] {
        while !part.is_empty() {
            let count = write(output, part).map_err(WriteError::Output)?;
            if count == 0 {
                return Err(WriteError::Stalled);
            }
            part = part.get(count..).ok_or(WriteError::InvalidCount)?;
        }
    }
    flush(output).map_err(WriteError::Output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_failure_at_every_prefix_skips_flush() {
        let expected = b"\0\0\0\x02ab";
        for stop in 0..=expected.len() {
            let mut emitted = Vec::new();
            let mut flushed = false;
            let result = write_reply(
                &mut emitted,
                2u32.to_be_bytes(),
                b"ab",
                |out, part| {
                    if out.len() == stop {
                        return Err("broken");
                    }
                    out.extend(part.first().copied());
                    Ok(1)
                },
                |_| {
                    flushed = true;
                    Ok(())
                },
            );
            assert_eq!(flushed, stop == expected.len());
            assert_eq!(
                result,
                if flushed {
                    Ok(())
                } else {
                    Err(WriteError::Output("broken"))
                }
            );
            assert_eq!(Some(emitted.as_slice()), expected.get(..stop));
        }
    }
    #[test]
    fn output_rejects_invalid_frames_and_progress() {
        for (len, n, err) in [
            (0u32, 1, WriteError::Length),
            (2, 1, WriteError::Length),
            (1, 0, WriteError::Stalled),
            (1, usize::MAX, WriteError::InvalidCount),
            (1, 1, WriteError::Output("flush")),
        ] {
            let mut attempts = 0;
            assert_eq!(
                write_reply(
                    &mut attempts,
                    len.to_be_bytes(),
                    b"a",
                    |count, _| {
                        *count += 1;
                        Ok(n)
                    },
                    |_| Err("flush")
                ),
                Err(err)
            );
            assert_eq!(attempts == 0, len != 1);
        }
    }

    #[test]
    fn every_truncation_stops_before_publishing_a_partial_request() {
        let wire = b"\0\0\0\x02ab\0\0\0\x01c";
        for end in 0..=wire.len() {
            let mut input = wire.iter().take(end);
            let mut seen = Vec::new();
            let mut scratch = Vec::with_capacity(2);
            let result = run_in(
                &mut scratch,
                &td_alloc::Alloc::new(0),
                |buf| {
                    let Some(&next) = input.next() else {
                        return Ok::<_, ()>(0);
                    };
                    if let Some(byte) = buf.first_mut() {
                        *byte = next;
                    }
                    Ok(1)
                },
                |body| {
                    seen.push(body.to_vec());
                    Ok(())
                },
            );
            assert_eq!(
                seen.len(),
                usize::from(end >= 6) + usize::from(end == wire.len())
            );
            if matches!(end, 0 | 6) || end == wire.len() {
                assert_eq!(result, Ok(()));
            } else {
                assert_eq!(result, Err(RunError::Truncated));
            }
        }
    }

    #[test]
    fn no_read_crosses_a_frame_or_follows_a_refused_response() {
        let mut sizes = Vec::new();
        let mut scratch = Vec::with_capacity(1);
        let no = td_alloc::Alloc::new(0);
        let result = run_in(
            &mut scratch,
            &no,
            |buf| {
                sizes.push(buf.len());
                match buf.len() {
                    4 => buf.copy_from_slice(&1u32.to_be_bytes()),
                    1 => buf.copy_from_slice(b"z"),
                    _ => return Err("bad request"),
                }
                Ok(buf.len())
            },
            |body| {
                assert_eq!(body, b"z");
                Err("write failed")
            },
        );
        assert_eq!(result, Err(RunError::Response("write failed")));
        assert_eq!(sizes, [4, 1]);
        assert_eq!(
            run_in(
                &mut scratch,
                &no,
                |buf| Ok::<_, ()>(buf.len() + 1),
                |_| Ok(())
            ),
            Err(RunError::InvalidCount)
        );
    }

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
