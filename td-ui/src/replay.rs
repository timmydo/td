//! The consecutive-frame runner behind a consumer's `--replay`: frames on a
//! reader until EOF, each answered on a writer by one framed reply from the
//! consumer's handler. The runner owns no state and never reads past the
//! frame it was told about; EOF between frames ends the session normally.

use crate::control::{self, Error};
use std::io::{self, Read, Write};
use td_encoding::control::frame_parts;
use td_encoding::control::replay::{self, reply_in, RunError};

pub fn run(
    input: &mut impl Read,
    output: &mut impl Write,
    handle: impl FnMut(&[u8]) -> String,
) -> io::Result<()> {
    let admission = td_alloc::Alloc::UNLIMITED;
    run_in(input, output, &mut Vec::new(), &admission, handle)
}

/// Scratch may contain partial input on error. Its capacity is reused
/// across requests. Supply spare capacity and zero attempts for a hard cap.
pub fn run_in(
    input: &mut impl Read,
    output: &mut impl Write,
    scratch: &mut Vec<u8>,
    admission: &dyn td_alloc::Reservations,
    mut handle: impl FnMut(&[u8]) -> String,
) -> io::Result<()> {
    read_frames(input, scratch, admission, |bytes| {
        send(output, frame_parts(handle(bytes).as_bytes()))
    })
}

/// Reuse caller input and response capacity across complete frames. The
/// handler receives an empty response and owns its growth policy.
pub fn run_reusing(
    input: &mut impl Read,
    output: &mut impl Write,
    scratch: &mut Vec<u8>,
    reply: &mut String,
    handle: impl FnMut(&[u8], &mut String),
) -> io::Result<()> {
    let admission = td_alloc::Alloc::UNLIMITED;
    run_reusing_in(input, output, scratch, &admission, reply, handle)
}

/// Reuse both buffers under a caller-supplied input growth allowance.
/// A refused read leaves the body unread and the previous reply untouched.
pub fn run_reusing_in(
    input: &mut impl Read,
    output: &mut impl Write,
    scratch: &mut Vec<u8>,
    admission: &dyn td_alloc::Reservations,
    reply: &mut String,
    mut handle: impl FnMut(&[u8], &mut String),
) -> io::Result<()> {
    read_frames(input, scratch, admission, |bytes| {
        send(output, reply_in(bytes, reply, &mut handle))
    })
}

fn read_frames(
    input: &mut impl Read,
    scratch: &mut Vec<u8>,
    admission: &dyn td_alloc::Reservations,
    respond: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    replay::run_in(
        scratch,
        admission,
        |bytes| loop {
            match input.read(bytes) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => break result,
            }
        },
        respond,
    )
    .map_err(|error| match error {
        RunError::Length => io::Error::other("replay frame length outside 1..=1048576"),
        RunError::Storage => io::ErrorKind::OutOfMemory.into(),
        RunError::Truncated => io::ErrorKind::UnexpectedEof.into(),
        RunError::InvalidCount => io::ErrorKind::InvalidData.into(),
        RunError::Input(error) | RunError::Response(error) => error,
    })
}

fn send(output: &mut impl Write, frame: control::Result<([u8; 4], &[u8])>) -> io::Result<()> {
    let (header, body) = frame.map_err(|error| match error {
        // An empty reply may mean even diagnostic storage was exhausted.
        Error::Protocol => io::Error::from(io::ErrorKind::Other),
        Error::Limit => io::Error::other(error),
    })?;
    use replay::WriteError;
    replay::write_reply(
        output,
        header,
        body,
        |output, part| loop {
            match output.write(part) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                result => break result,
            }
        },
        Write::flush,
    )
    .map_err(|error| match error {
        WriteError::Output(e) => e,
        WriteError::Stalled => io::ErrorKind::WriteZero.into(),
        WriteError::Length | WriteError::InvalidCount => io::ErrorKind::InvalidData.into(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::control::{envelope, frame, ok, Decoder, Refusal, MAX_FRAME};

    fn echo(payload: &[u8]) -> String {
        match envelope::<Error>(payload) {
            Ok(envelope) => ok(envelope.id, envelope.name),
            Err(refusal) => refusal.response(),
        }
    }

    /// One byte per read, so every frame boundary is crossed mid-header.
    struct Bytewise<'a>(&'a [u8]);

    impl Read for Bytewise<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else {
                return Ok(0);
            };
            let Some(slot) = out.first_mut() else {
                return Ok(0);
            };
            *slot = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    fn replies(output: &[u8]) -> Vec<String> {
        let mut decoder = Decoder::default();
        let mut replies = Vec::new();
        // Bytes since the last complete frame: a trailing partial header or
        // body is a runner fault the reply list alone would not show.
        let mut pending = 0;
        for byte in output {
            decoder.push(std::slice::from_ref(byte)).unwrap();
            pending += 1;
            if decoder.payload().is_some() {
                let payload = std::mem::take(&mut decoder).finish().unwrap();
                replies.push(String::from_utf8(payload).unwrap());
                pending = 0;
            }
        }
        assert_eq!(pending, 0, "partial trailing reply");
        replies
    }

    #[test]
    fn consecutive_frames_are_each_answered_once_and_eof_between_frames_is_normal() {
        let mut stream = Vec::new();
        for request in [&b"1\t1\tnew"[..], b"2\t2\tnew", b"1\t3\tstate\tx"] {
            stream.extend_from_slice(&frame(request).unwrap());
        }
        let mut output = Vec::new();
        run(&mut Bytewise(&stream), &mut output, echo).unwrap();
        assert_eq!(
            replies(&output),
            [
                "1\t1\tok\tnew".to_string(),
                Refusal {
                    id: 0,
                    error: Error::Protocol
                }
                .response(),
                "1\t3\tok\tstate".to_string(),
            ]
        );
        let mut output = Vec::new();
        run(&mut &b""[..], &mut output, echo).unwrap();
        assert!(output.is_empty());
        // The handler sees exactly the payload, in order, once each.
        let mut seen = Vec::new();
        run(&mut &stream[..], &mut Vec::new(), |payload| {
            seen.push(payload.to_vec());
            "1\t0\tok\t".into()
        })
        .unwrap();
        assert_eq!(seen, [&b"1\t1\tnew"[..], b"2\t2\tnew", b"1\t3\tstate\tx"]);
    }

    #[test]
    fn scratch_reuses_capacity_and_refuses_before_reading_an_unadmitted_body() {
        let mut stream = frame(b"abc").unwrap();
        stream.extend(frame(b"x").unwrap());
        stream.extend(frame(b"longer").unwrap());
        let mut input = stream.as_slice();
        let mut output = Vec::new();
        let mut scratch = Vec::with_capacity(3);
        let ptr = scratch.as_ptr();
        let err = run_in(
            &mut input,
            &mut output,
            &mut scratch,
            &td_alloc::Alloc::new(0),
            |bytes| {
                assert_eq!(bytes.as_ptr(), ptr);
                String::from_utf8(bytes.to_vec()).unwrap()
            },
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(input, b"longer");
        assert_eq!(replies(&output), ["abc", "x"]);
    }

    #[test]
    fn reply_checks_length_before_writing_and_handles_short_writes() {
        #[derive(Default)]
        struct Sink(Vec<u8>, usize);
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(&byte) = bytes.first() {
                    self.0.push(byte);
                    Ok(1)
                } else {
                    Ok(0)
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                self.1 += 1;
                Ok(())
            }
        }
        let mut sink = Sink::default();
        let request = frame(b"x").unwrap();
        run(&mut request.as_slice(), &mut sink, |_| "abc".into()).unwrap();
        let error = run(&mut request.as_slice(), &mut sink, |_| String::new()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.get_ref().is_none());
        assert_eq!(sink.0, frame(b"abc").unwrap());
        assert_eq!(sink.1, 1);
    }

    #[test]
    fn buffered_flush_failure_stops_before_dispatching_again() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(28))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut output = io::BufWriter::with_capacity(16, Full);
        let mut input = &b"\0\0\0\x01a\0\0\0\x01b"[..];
        let mut dispatched = 0;
        let error = run(&mut input, &mut output, |bytes| {
            dispatched += 1;
            assert_eq!(bytes, b"a");
            "ok".into()
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(28));
        assert_eq!(output.buffer(), b"\0\0\0\x02ok");
        assert_eq!(dispatched, 1);
        assert_eq!(input, b"\0\0\0\x01b");
    }
    #[test]
    fn interrupted_and_impossible_writes_do_not_advance_the_next_request() {
        struct Sink(bool);
        impl Write for Sink {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                if std::mem::take(&mut self.0) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(usize::MAX)
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let mut input = &b"\0\0\0\x01a\0\0\0\x01b"[..];
        let error = run(&mut input, &mut Sink(true), |_| "a".into()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(input, b"\0\0\0\x01b");
    }

    #[test]
    fn interrupted_reads_resume_without_consuming_the_next_header() {
        struct Interrupted<'a>(&'a [u8], bool);
        impl Read for Interrupted<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.1 = !self.1;
                if self.1 {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.0.read(buf.get_mut(..1).unwrap())
            }
        }
        let stream = frame(b"1\t5\tstate").unwrap();
        let mut input = Interrupted(&stream, false);
        let mut output = Vec::new();
        run(&mut input, &mut output, echo).unwrap();
        assert_eq!(replies(&output), ["1\t5\tok\tstate"]);
    }

    #[test]
    fn partial_headers_zero_and_oversized_lengths_and_short_bodies_are_errors() {
        for bad in [
            vec![0, 0, 0],
            vec![0, 0, 0, 0],
            ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec(),
            vec![0, 0, 0, 5, b'1'],
        ] {
            assert!(
                run(&mut bad.as_slice(), &mut Vec::new(), echo).is_err(),
                "{bad:?}"
            );
        }
        // Frames before the bad one were still answered.
        let mut stream = frame(b"1\t4\tnew").unwrap();
        stream.extend_from_slice(&[0, 0, 0, 0]);
        let mut output = Vec::new();
        assert!(run(&mut stream.as_slice(), &mut output, echo).is_err());
        assert_eq!(replies(&output), ["1\t4\tok\tnew".to_string()]);
        // A handler reply the frame encoder refuses is an error, not a
        // silent drop; the ceiling is the frame's.
        let request = frame(b"1\t5\tnew").unwrap();
        assert!(run(&mut request.as_slice(), &mut Vec::new(), |_| String::new()).is_err());
        assert!(run(&mut request.as_slice(), &mut Vec::new(), |_| "x"
            .repeat(MAX_FRAME + 1))
        .is_err());
        assert!(run(&mut request.as_slice(), &mut Vec::new(), |_| "x"
            .repeat(MAX_FRAME))
        .is_ok());
    }

    #[test]
    fn denied_input_growth_preserves_the_last_reused_reply() {
        let mut stream = frame(b"one").unwrap();
        stream.extend(frame(b"longer").unwrap());
        let mut input = stream.as_slice();
        let mut output = Vec::new();
        let mut scratch = Vec::with_capacity(3);
        let mut reply = String::from("stale");
        let mut calls = 0;
        let error = run_reusing_in(
            &mut input,
            &mut output,
            &mut scratch,
            &td_alloc::Alloc::new(0),
            &mut reply,
            |bytes, out| {
                calls += 1;
                assert_eq!(bytes, b"one");
                assert!(out.is_empty());
                out.push_str("first");
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(input, b"longer");
        assert_eq!(calls, 1);
        assert_eq!(reply, "first");
        assert_eq!(replies(&output), ["first"]);
    }

    #[test]
    fn reusable_output_starts_empty_even_after_an_earlier_success() {
        let mut stream = frame(b"one").unwrap();
        stream.extend(frame(b"two").unwrap());
        let mut output = Vec::new();
        let mut scratch = Vec::with_capacity(3);
        let mut reply = String::with_capacity(16);
        reply.push_str("stale");
        let ptr = reply.as_ptr();
        let error = run_reusing(
            &mut Bytewise(&stream),
            &mut output,
            &mut scratch,
            &mut reply,
            |bytes, out| {
                assert!(out.is_empty());
                assert_eq!(out.as_ptr(), ptr);
                if bytes == b"one" {
                    out.push_str("first");
                }
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(replies(&output), ["first"]);
        assert!(reply.is_empty());
    }
}
