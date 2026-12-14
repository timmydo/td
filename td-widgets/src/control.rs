//! The driving protocol's pure half, shared by every driven consumer: one
//! length-prefixed frame, the tab-separated ASCII envelope, the scalar and
//! byte codecs and the response lines. No listener, thread, clock or
//! filesystem; the socket and worker adapters and a consumer's replay feed
//! it explicit bytes. A consumer parses its own verbs behind `Parse` and
//! maps `Error` into its own error type, whose codes travel in a `Refusal`.

pub use td_encoding::control::{
    append_display_ok, append_frame, append_ok, append_unhex, boolean, decimal,
    envelope_as as envelope, frame_into, hex_into, ok_into, respond_into, size, unhex_into,
    valid_code, Decoder, Envelope, Error, ErrorCode, Field, Fields, HexField, Parse, Pending,
    Refusal, Reply, Result, TextField, MAX_FRAME, MAX_PENDING, MAX_REFUSAL,
};
use td_std::{string::String, vec::Vec};

/// `1 ID ok BODY`, the success line every consumer answers with.
pub fn ok(id: u64, body: &str) -> String {
    let mut out = String::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    if append_ok(&admission, &mut out, id, body).is_err() {
        out.clear();
    }
    out
}

pub fn frame(payload: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let admission = td_alloc::Alloc::UNLIMITED;
    append_frame(&admission, &mut out, payload)?;
    Ok(out)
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
        assert_eq!(expected, format!("1\t{}\tok\t{body}", u64::MAX));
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
        let body = "x".repeat(MAX_FRAME);
        assert_eq!(ok(u64::MAX, &body), format!("1\t{}\tok\t{body}", u64::MAX));
    }
}
