//! The driving protocol's pure half, shared by every driven consumer: one
//! length-prefixed frame, the tab-separated ASCII envelope, the scalar and
//! byte codecs and the response lines. No listener, thread, clock or
//! filesystem; the socket and worker adapters and a consumer's replay feed
//! it explicit bytes. A consumer parses its own verbs behind `Parse` and
//! maps `Error` into its own error type, whose codes travel in a `Refusal`.

pub use td_encoding::control::{
    boolean, decimal, size, valid_code, Error, ErrorCode, Field, Fields, HexField, Pending, Reply,
    Result, TextField, MAX_FRAME, MAX_PENDING, MAX_REFUSAL,
};

/// A request refused before or after parsing: the recovered ID (zero when
/// the failure came before one was read) and the error whose code the
/// response line carries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refusal<E = Error> {
    pub id: u64,
    pub error: E,
}

impl<E: ErrorCode> Refusal<E> {
    /// `1 ID error CODE HEX`, the diagnostic being the code's own bytes.
    /// If even the error line cannot grow, the empty result fails framing.
    pub fn response(&self) -> String {
        self.response_in(String::new())
    }

    /// Replace the contents of a caller buffer with a refusal or an empty line.
    pub fn response_in(&self, mut out: String) -> String {
        let admission = td_alloc::Alloc::UNLIMITED;
        out.clear();
        if self.append_response(&admission, &mut out).is_err() {
            out.clear();
        }
        out
    }

    /// Append the owned API's line, preserving existing text on refusal.
    pub fn append_response(
        &self,
        admission: &dyn td_alloc::Reservations,
        out: &mut String,
    ) -> Result<()> {
        let code = self.error.code();
        let line = td_encoding::control::RefusalLine { id: self.id, code };
        if valid_code(code) {
            let mut scratch = [0; MAX_REFUSAL];
            let text = td_alloc::format_into(&mut scratch, format_args!("{line}"))
                .map_err(|_| Error::Limit)?;
            td_alloc::push_str_in(admission, out, text).map_err(|_| Error::Limit)
        } else {
            td_alloc::write_fmt_in(admission, out, format_args!("{line}")).map_err(|_| Error::Limit)
        }
    }

    /// Validate the code before writing. Short storage can contain a prefix.
    pub fn response_into<'a>(&self, out: &'a mut [u8]) -> Result<&'a str> {
        let code = self.error.code();
        if !valid_code(code) {
            return Err(Error::Protocol);
        }
        let line = td_encoding::control::RefusalLine { id: self.id, code };
        td_alloc::format_into(out, format_args!("{line}")).map_err(|_| Error::Limit)
    }
}

/// `1 ID ok BODY`, the success line every consumer answers with.
pub fn ok(id: u64, body: &str) -> String {
    let mut out = String::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    if append_ok(&admission, &mut out, id, body).is_err() {
        out.clear();
    }
    out
}

/// Append one complete success line. The frame encoder checks its size.
pub fn append_ok(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    id: u64,
    body: &str,
) -> Result<()> {
    let bytes = td_encoding::control::success_len(id, body.len())?;
    td_alloc::reserve_string_in(admission, out, bytes).map_err(|_| Error::Limit)?;
    let line = td_encoding::control::Success { id, body };
    td_alloc::write_fmt_in(admission, out, format_args!("{line}")).map_err(|_| Error::Limit)
}

/// Append a repeatable formatted success with at most one growth.
/// Small lines fit in stack scratch on the sizing pass.
pub fn append_display_ok(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    id: u64,
    body: impl core::fmt::Display,
) -> Result<()> {
    let line = td_encoding::control::Success { id, body };
    let mut scratch = [0; 512];
    let bytes = line.measure(&mut scratch)?;
    if let Some(saved) = scratch.get(..bytes) {
        let text = core::str::from_utf8(saved).map_err(|_| Error::Protocol)?;
        return td_alloc::push_str_in(admission, out, text).map_err(|_| Error::Limit);
    }
    td_alloc::reserve_string_in(admission, out, bytes).map_err(|_| Error::Limit)?;
    let fixed = td_alloc::Alloc::new(0);
    td_alloc::write_fmt_in(&fixed, out, format_args!("{line}")).map_err(|_| Error::Limit)
}

/// Write a success line to caller storage. The body owns its formatting
/// costs. A formatting or space failure can leave a prefix in the output.
pub fn ok_into(id: u64, body: impl core::fmt::Display, out: &mut [u8]) -> Result<&str> {
    let line = td_encoding::control::Success { id, body };
    td_alloc::format_into(out, format_args!("{line}")).map_err(|_| Error::Limit)
}

/// A request type the worker parses on its own thread, before any consumer
/// state is touched. The refusal is complete: its response line is written
/// back without consulting the consumer.
pub trait Parse: Sized + Send + 'static {
    type Error: ErrorCode;
    fn parse(payload: &[u8]) -> std::result::Result<Self, Refusal<Self::Error>>;

    /// Apply the same checks as `parse`, optionally retaining the wire buffer.
    fn parse_owned(payload: Vec<u8>) -> std::result::Result<Self, Refusal<Self::Error>> {
        Self::parse(&payload)
    }
}

/// One length-prefixed frame. Any refusal poisons it and drops partial text.
#[derive(Default)]
pub struct Decoder(td_encoding::frame::Decoder<Vec<u8>, MAX_FRAME>);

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
    Ok(td_encoding::frame::encode_into(payload, out, MAX_FRAME)?)
}

/// Append a whole frame, leaving earlier bytes untouched on refusal.
pub fn append_frame(
    admission: &dyn td_alloc::Reservations,
    out: &mut Vec<u8>,
    payload: &[u8],
) -> Result<()> {
    let header = td_encoding::frame::header(payload.len(), MAX_FRAME)?;
    let start = out.len();
    let end = start
        .checked_add(header.len())
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(Error::Limit)?;
    td_alloc::resize_in(admission, out, end, 0).map_err(|_| Error::Limit)?;
    frame_into(payload, out.get_mut(start..).ok_or(Error::Limit)?)?;
    Ok(())
}

pub fn frame(payload: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    append_frame(&admission, &mut out, payload)?;
    Ok(out)
}

pub use td_encoding::control::Envelope;

/// Lift the shared grammar's refusal into the consumer's error type.
pub fn envelope<E: From<Error>>(input: &[u8]) -> std::result::Result<Envelope<'_>, Refusal<E>> {
    td_encoding::control::envelope(input).map_err(|(id, error)| Refusal {
        id,
        error: error.into(),
    })
}

/// Lowercase hex, two digits per byte; the empty string is `-`.
pub fn hex(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "-".into();
    }
    td_encoding::hex(bytes)
}

pub fn unhex(value: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    append_unhex(&admission, &mut out, value)?;
    Ok(out)
}

/// Append one decoded field, preserving all prior bytes on refusal.
pub fn append_unhex(
    admission: &dyn td_alloc::Reservations,
    out: &mut Vec<u8>,
    value: &str,
) -> Result<()> {
    let len = td_encoding::control::unhex_len(value)?;
    let start = out.len();
    let end = start.checked_add(len).ok_or(Error::Limit)?;
    td_alloc::resize_in(admission, out, end, 0).map_err(|_| Error::Limit)?;
    let result = out
        .get_mut(start..)
        .ok_or(Error::Limit)
        .and_then(|bytes| unhex_into(value, bytes).map(|_| ()));
    result.inspect_err(|_| out.truncate(start))
}

pub use td_encoding::control::{hex_into, unhex_into};

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn line(input: &[u8]) -> std::result::Result<(u64, String, Vec<String>), Refusal> {
        let Envelope { id, name, args } = envelope::<Error>(input)?;
        Ok((id, name.into(), args.map(String::from).collect()))
    }

    #[test]
    fn every_frame_split_and_single_byte_delivery_wait_for_complete_payload() {
        let payload = b"1\t17\ttext\t1\t0\t0\t4";
        let bytes = frame(payload).unwrap();
        for split in 0..=bytes.len() {
            let mut decoder = Decoder::default();
            decoder.push(bytes.get(..split).unwrap()).unwrap();
            assert_eq!(
                decoder.payload(),
                (split == bytes.len()).then_some(payload.as_slice())
            );
            decoder.push(bytes.get(split..).unwrap()).unwrap();
            assert_eq!(decoder.payload(), Some(payload.as_slice()));
            assert_eq!(decoder.finish().unwrap(), payload);
        }
        let mut decoder = Decoder::default();
        for (index, byte) in bytes.iter().enumerate() {
            decoder.push(std::slice::from_ref(byte)).unwrap();
            assert_eq!(decoder.payload().is_some(), index + 1 == bytes.len());
        }
        assert_eq!(
            line(&decoder.finish().unwrap()).unwrap(),
            (
                17,
                "text".into(),
                vec!["1".into(), "0".into(), "0".into(), "4".into()]
            )
        );
    }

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
    fn frame_limits_truncation_and_trailing_bytes_never_publish_partial_requests() {
        let bytes = frame(b"1\t0\tstate").unwrap();
        for end in 0..bytes.len() {
            let mut decoder = Decoder::default();
            decoder.push(bytes.get(..end).unwrap()).unwrap();
            assert_eq!(decoder.finish(), Err(Error::Protocol));
        }
        for length in [0u32, MAX_FRAME as u32 + 1, u32::MAX] {
            let mut decoder = Decoder::default();
            assert!(decoder.push(&length.to_be_bytes()).is_err());
            assert_eq!(decoder.push(&bytes), Err(Error::Protocol));
            assert!(decoder.payload().is_none());
        }
        assert_eq!(
            Decoder::default().push(&(MAX_FRAME as u32 + 1).to_be_bytes()),
            Err(Error::Limit)
        );
        let mut decoder = Decoder::default();
        decoder.push(&bytes).unwrap();
        assert_eq!(decoder.push(b"x"), Err(Error::Protocol));
        assert!(decoder.payload().is_none());
        let mut joined = bytes.clone();
        joined.extend_from_slice(&bytes);
        let mut decoder = Decoder::default();
        assert_eq!(decoder.push(&joined), Err(Error::Protocol));
        assert!(decoder.payload().is_none());
        // Empty chunks make no progress and poison nothing.
        let mut decoder = Decoder::default();
        decoder.push(b"").unwrap();
        decoder.push(&bytes).unwrap();
        decoder.push(b"").unwrap();
        assert_eq!(decoder.finish().unwrap(), b"1\t0\tstate");
        assert_eq!(frame(b""), Err(Error::Protocol));
        assert_eq!(frame(&vec![b'x'; MAX_FRAME + 1]), Err(Error::Limit));
        let limit = frame(&vec![b'x'; MAX_FRAME]).unwrap();
        let mut decoder = Decoder::default();
        decoder.push(&limit).unwrap();
        assert_eq!(decoder.finish().unwrap().len(), MAX_FRAME);
    }

    #[test]
    fn envelope_grammar_is_ascii_versioned_and_recovers_ids_before_the_verb() {
        for (input, error) in [
            ("", Error::Protocol),
            ("2\t12\tstate", Error::Protocol),
            ("1\t+1\tstate", Error::Protocol),
            ("1\t-1\tstate", Error::Protocol),
            ("1\t 1\tstate", Error::Protocol),
            ("1\t18446744073709551616\tstate", Error::Protocol),
            ("1\t12\tstate\n", Error::Protocol),
            ("1\t12\tst\u{7f}ate", Error::Protocol),
            ("1\t12\tstáte", Error::Protocol),
            ("\t12\tstate", Error::Protocol),
            ("1\t\tstate", Error::Protocol),
        ] {
            assert_eq!(
                line(input.as_bytes()),
                Err(Refusal { id: 0, error }),
                "{input:?}"
            );
        }
        assert_eq!(
            line(&[0xff]),
            Err(Refusal {
                id: 0,
                error: Error::Protocol
            })
        );
        assert_eq!(
            line(&vec![b'\t'; MAX_FRAME + 1]),
            Err(Refusal {
                id: 0,
                error: Error::Limit
            })
        );
        assert!(line(&vec![b'\t'; MAX_FRAME]).is_err());
        // A missing verb is refused under the ID already read.
        assert_eq!(
            line(b"1\t12"),
            Err(Refusal {
                id: 12,
                error: Error::Protocol
            })
        );
        // The verb and everything after it are the consumer's to judge.
        assert_eq!(line(b"1\t000\tstate").unwrap(), (0, "state".into(), vec![]));
        assert_eq!(
            line(b"1\t18446744073709551615\tnew\t").unwrap(),
            (u64::MAX, "new".into(), vec!["".into()])
        );
        assert_eq!(
            line(b"1\t12\t\ta\t\tb").unwrap(),
            (12, "".into(), vec!["a".into(), "".into(), "b".into()])
        );
        // A consumer's own error type receives the lifted refusal.
        #[derive(Debug, PartialEq, Eq)]
        enum Own {
            Wire(Error),
        }
        impl From<Error> for Own {
            fn from(error: Error) -> Self {
                Self::Wire(error)
            }
        }
        assert_eq!(
            envelope::<Own>(b"1\t9\t\x01").map(|_| ()),
            Err(Refusal {
                id: 0,
                error: Own::Wire(Error::Protocol)
            })
        );
        assert_eq!(envelope::<Own>(b"1\t9\tx").map(|e| e.id), Ok(9));
    }

    #[test]
    fn bounded_hex_fields_keep_the_wire_grammar() {
        let mut out = [0x55; 3];
        assert_eq!(unhex_into("-", &mut out).unwrap(), b"");
        assert_eq!(out, [0x55; 3]);
        assert_eq!(unhex_into("00ff", &mut out).unwrap(), &[0, 255]);
        assert_eq!(out[2], 0x55);
        assert_eq!(unhex_into("00ff", &mut out[..1]), Err(Error::Protocol));
        for bad in ["", "--", "0", "AB", " 0", "00zz"] {
            assert_eq!(unhex_into(bad, &mut out), Err(Error::Protocol));
        }
        let max = "ab".repeat(MAX_FRAME / 2);
        let mut bytes = vec![0; MAX_FRAME / 2 + 1];
        assert_eq!(unhex_into(&max, &mut bytes).unwrap().len(), MAX_FRAME / 2);
        assert_eq!(unhex_into(&(max + "ab"), &mut bytes), Err(Error::Protocol));
    }

    #[test]
    fn scalar_codecs_and_response_lines_are_exact() {
        assert_eq!(decimal("0"), Ok(0));
        assert_eq!(decimal("007"), Ok(7));
        assert_eq!(decimal("18446744073709551615"), Ok(u64::MAX));
        for invalid in [
            "",
            "+1",
            "-1",
            "1 ",
            " 1",
            "1e3",
            "18446744073709551616",
            "١",
        ] {
            assert_eq!(decimal(invalid), Err(Error::Protocol), "{invalid:?}");
        }
        assert_eq!(size("42"), Ok(42));
        assert_eq!(boolean("0"), Ok(false));
        assert_eq!(boolean("1"), Ok(true));
        for invalid in ["", "2", "true", "01"] {
            assert_eq!(boolean(invalid), Err(Error::Protocol), "{invalid:?}");
        }
        let bytes: Vec<_> = (0..=255).collect();
        assert_eq!(unhex(&hex(&bytes)).unwrap(), bytes);
        assert_eq!(hex(b""), "-");
        assert_eq!(hex(b"\x00\x0f\xf0\xff"), "000ff0ff");
        assert_eq!(unhex("-").unwrap(), b"");
        for invalid in ["", "A0", "g0", "0", "--", "0-", " 00"] {
            assert_eq!(unhex(invalid), Err(Error::Protocol), "{invalid:?}");
        }
        assert_eq!(unhex(&"0".repeat(MAX_FRAME + 2)), Err(Error::Protocol));
        assert_eq!(unhex(&"0".repeat(MAX_FRAME)).unwrap().len(), MAX_FRAME / 2);
        assert_eq!(ok(7, "a\tb"), "1\t7\tok\ta\tb");
        assert_eq!(ok(0, ""), "1\t0\tok\t");
        assert_eq!(
            Refusal {
                id: 9,
                error: Error::Limit
            }
            .response(),
            "1\t9\terror\tlimit\t6c696d6974"
        );
        assert_eq!(
            Refusal {
                id: 0,
                error: Error::Protocol
            }
            .response(),
            "1\t0\terror\tprotocol\t70726f746f636f6c"
        );
        assert_eq!(Error::Limit.to_string(), "limit");
        for error in [Error::Protocol, Error::Limit] {
            assert!(valid_code(error.code()));
        }
        for valid in ["a", "no-match", "stale-revision", "e2", &"x".repeat(32)] {
            assert!(valid_code(valid), "{valid:?}");
        }
        for invalid in [
            "",
            "Limit",
            "no match",
            "no\tmatch",
            "é",
            "-\n",
            &"x".repeat(33),
        ] {
            assert!(!valid_code(invalid), "{invalid:?}");
        }
        struct Stale;
        impl ErrorCode for Stale {
            fn code(&self) -> &'static str {
                "stale-revision"
            }
        }
        assert_eq!(
            Refusal {
                id: 9,
                error: Stale
            }
            .response(),
            "1\t9\terror\tstale-revision\t7374616c652d7265766973696f6e"
        );
    }

    #[test]
    fn refusal_storage_covers_the_longest_line_and_checks_the_code() {
        struct Code(&'static str);
        impl ErrorCode for Code {
            fn code(&self) -> &'static str {
                self.0
            }
        }
        let mut out = [0; MAX_REFUSAL];
        let refusal = Refusal {
            id: u64::MAX,
            error: Code("0123456789abcdef0123456789abcdef"),
        };
        assert_eq!(refusal.response_into(&mut out).unwrap(), refusal.response());
        assert_eq!(refusal.response().len(), MAX_REFUSAL);
        assert_eq!(
            refusal.response_into(out.get_mut(..MAX_REFUSAL - 1).unwrap()),
            Err(Error::Limit)
        );
        let invalid = Refusal {
            id: 1,
            error: Code("not valid"),
        };
        assert_eq!(invalid.response_into(&mut out), Err(Error::Protocol));
        assert_eq!(
            invalid.response(),
            "1\t1\terror\tnot valid\t6e6f742076616c6964"
        );
    }

    #[test]
    fn arbitrary_bytes_have_closed_error_paths_as_headers_and_as_payloads() {
        let mut completed = 0;
        for seed in 0u64..1000 {
            let mut value = seed;
            let bytes: Vec<_> = (0..64)
                .map(|_| {
                    value = value.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (value >> 32) as u8
                })
                .collect();
            let mut decoder = Decoder::default();
            let _ = decoder.push(&bytes);
            if let Some(payload) = decoder.payload() {
                let _ = line(payload);
            }
            let _ = decoder.finish();
            let _ = line(&bytes);
            if seed % 3 == 0 {
                let framed = frame(&bytes).unwrap();
                let mut decoder = Decoder::default();
                for part in framed.chunks((seed % 7 + 1) as usize) {
                    decoder.push(part).unwrap();
                }
                assert_eq!(decoder.payload(), Some(bytes.as_slice()));
                let _ = line(decoder.payload().unwrap());
                assert_eq!(decoder.finish().unwrap(), bytes);
                completed += 1;
            }
        }
        assert_eq!(completed, 334);
    }

    #[test]
    fn success_uses_only_the_written_prefix_and_counts_utf8_bytes() {
        let body = "one\t猫";
        let mut out = [b'!'; 64];
        let expected = ok(u64::MAX, body);
        assert_eq!(ok_into(u64::MAX, body, &mut out).unwrap(), expected);
        assert_eq!(out.get(expected.len()), Some(&b'!'));
        assert_eq!(
            ok_into(u64::MAX, body, out.get_mut(..expected.len()).unwrap()).unwrap(),
            expected
        );
        assert_eq!(
            ok_into(u64::MAX, body, out.get_mut(..expected.len() - 1).unwrap()),
            Err(Error::Limit)
        );
        assert_eq!(ok_into(0, "", &mut out), Ok("1\t0\tok\t"));
    }

    #[test]
    fn refusal_growth_preserves_prefix_and_fails_closed_without_storage() {
        let refusal = Refusal {
            id: 1234,
            error: Error::Limit,
        };
        let none = td_alloc::Alloc::new(0);
        let mut out = String::new();
        assert_eq!(refusal.append_response(&none, &mut out), Err(Error::Limit));
        assert!(out.is_empty());
        let mut out = String::from("prefix");
        assert_eq!(refusal.append_response(&none, &mut out), Err(Error::Limit));
        assert_eq!(out, "prefix");
        out.reserve(MAX_REFUSAL);
        refusal.append_response(&none, &mut out).unwrap();
        assert_eq!(out, format!("prefix{}", refusal.response()));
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
    fn success_append_admits_a_whole_line_and_reuses_capacity() {
        let none = td_alloc::Alloc::new(0);
        let mut out = String::from("猫");
        let body = "x".repeat(MAX_FRAME);
        assert_eq!(append_ok(&none, &mut out, 1, &body), Err(Error::Limit));
        assert_eq!(out, "猫");
        append_ok(&td_alloc::Alloc::new(1), &mut out, u64::MAX, &body).unwrap();
        assert_eq!(out, format!("猫1\t{}\tok\t{body}", u64::MAX));
        out.clear();
        append_ok(&none, &mut out, 0, "").unwrap();
        assert_eq!(out, "1\t0\tok\t");
        assert_eq!(ok(u64::MAX, &body), format!("1\t{}\tok\t{body}", u64::MAX));
    }

    #[test]
    fn formatted_success_admits_one_line_or_keeps_the_prefix() {
        let none = td_alloc::Alloc::new(0);
        for len in [30, 512, 4096, MAX_FRAME] {
            let body = "x".repeat(len);
            let mut out = String::from("猫");
            assert_eq!(
                append_display_ok(&none, &mut out, u64::MAX, &body),
                Err(Error::Limit)
            );
            assert_eq!(out, "猫");
            let expected = format!("猫1\t{}\tok\t{body}", u64::MAX);
            append_display_ok(&td_alloc::Alloc::new(1), &mut out, u64::MAX, &body).unwrap();
            assert_eq!(out, expected);
            out.truncate("猫".len());
            append_display_ok(&none, &mut out, u64::MAX, &body).unwrap();
            assert_eq!(out, expected);
        }
        let mut out = String::from("prefix");
        let calls = core::cell::Cell::new(0);
        let large = "x".repeat(4096);
        let bad = core::fmt::from_fn(|f| {
            f.write_str(&large)?;
            if calls.replace(1) == 0 {
                Ok(())
            } else {
                Err(core::fmt::Error)
            }
        });
        assert_eq!(
            append_display_ok(&td_alloc::Alloc::new(1), &mut out, 4, bad),
            Err(Error::Limit)
        );
        assert_eq!(out, "prefix");
    }
}
