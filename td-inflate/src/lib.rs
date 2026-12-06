//! Shared bounded gzip, zlib and raw DEFLATE decoding.
//!
//! `no_std` over td-std: it decodes bytes and opens no file. The code is
//! `gzip.rs`, which the engine, td-util, td-png and td-compositor's tests
//! mount by `#[path]`; this root holds only what a mounted module cannot
//! carry.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub use td_alloc as allocation;
#[path = "../../engine/src/crc32.rs"]
mod crc32;
mod gzip;
pub use gzip::*;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::borrow_interior_mutable_const
)]
mod streaming {
    use super::*;

    /// `value`'s low `count` bits, least first, as DEFLATE packs fields.
    fn bits(out: &mut Vec<u8>, at: &mut usize, value: u32, count: u8) {
        for shift in 0..count {
            if at.is_multiple_of(8) {
                out.push(0);
            }
            if value & (1 << shift) != 0 {
                *out.last_mut().unwrap() |= 1 << (*at % 8);
            }
            *at += 1;
        }
    }

    /// A Huffman `code` of `len` bits, most significant first.
    fn code(out: &mut Vec<u8>, at: &mut usize, code: u32, len: u8) {
        for shift in (0..len).rev() {
            bits(out, at, (code >> shift) & 1, 1);
        }
    }

    /// A stream whose history wraps the window: 40 000 stored bytes, then
    /// a fixed block copying 258 bytes from 32 768 back, DEFLATE's
    /// furthest, and 3 from 1 back.
    fn wrapping() -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        bits(&mut out, &mut at, 0, 1);
        bits(&mut out, &mut at, 0, 2);
        at = out.len() * 8;
        let stored: Vec<u8> = (0..40_000u32).map(|n| (n * 7 + n / 251) as u8).collect();
        let len = stored.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(&stored);
        at += 32 + stored.len() * 8;
        bits(&mut out, &mut at, 1, 1);
        bits(&mut out, &mut at, 1, 2);
        // Length 258 (symbol 285), distance 32 768 (symbol 29, extra 8191).
        code(&mut out, &mut at, 0b1100_0000 + 5, 8);
        code(&mut out, &mut at, 29, 5);
        bits(&mut out, &mut at, 8191, 13);
        // Length 3 (symbol 257), distance 1 (symbol 0).
        code(&mut out, &mut at, 1, 7);
        code(&mut out, &mut at, 0, 5);
        // End of block.
        code(&mut out, &mut at, 0, 7);
        out
    }

    fn streamed(input: &[u8], most: usize) -> Result<(Vec<u8>, usize, usize), RawError> {
        let mut window = vec![0u8; WINDOW_BYTES];
        let mut made = Vec::new();
        let (consumed, produced) = decompress_raw_prefix_streaming(
            &allocation::Alloc::UNLIMITED,
            input,
            most,
            &mut window,
            |byte| {
                made.push(byte);
                Ok(())
            },
        )?;
        Ok((made, consumed, produced))
    }

    /// Streamed, a stream makes the bytes a whole buffer holds, consumes
    /// as much input, and refuses past the same output bound by the same
    /// error, its history wrapping the window at DEFLATE's furthest
    /// distance.
    #[test]
    fn a_stream_makes_what_a_buffer_holds() {
        let wrapping = wrapping();
        let mut trailed = wrapping.clone();
        trailed.extend_from_slice(b"trailer");
        let dynamic = {
            // The dynamic-Huffman member of gzip.rs's own test, its raw
            // stream after the ten-byte header.
            let hex = "edcac90182401000b0bf554c6b22878a32b0ec7a55af7d987752cf436ced729aa32bf95c62cc575cdb7ddd231f4389fae3dbf1f38e3ea743755dd7755dd7755dd7755dd7755dd7755dd7755dd7755dd775ffee7e01de757bf560220000";
            (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect::<Vec<_>>()
        };
        for input in [&wrapping[..], &trailed[..], &dynamic[..]] {
            let (whole, consumed) =
                decompress_raw_prefix(&allocation::Alloc::UNLIMITED, input, 1 << 20).unwrap();
            let (made, used, produced) = streamed(input, 1 << 20).unwrap();
            assert_eq!(made, whole);
            assert_eq!((used, produced), (consumed, whole.len()));
        }
        let (made, ..) = streamed(&wrapping, 1 << 20).unwrap();
        assert_eq!(made.len(), 40_000 + 258 + 3);
        assert_eq!(
            made[40_000..40_258],
            made[40_000 - 32_768..40_000 - 32_768 + 258]
        );
        assert_eq!(made[40_258..], [made[40_257]; 3]);
        let most = 40_100;
        let whole = decompress_raw_prefix_checked(&allocation::Alloc::UNLIMITED, &wrapping, most);
        assert_eq!(streamed(&wrapping, most).unwrap_err(), whole.unwrap_err());
    }

    /// Stepped from no allowance, a stream is refused for its Huffman
    /// tables alone (`RawError::Allocation`) until it is admitted, and
    /// then makes every byte: its output takes no reservation, the
    /// window being the caller's.
    #[test]
    fn a_stream_reserves_only_its_tables() {
        let wrapping = wrapping();
        let (whole, _) =
            decompress_raw_prefix(&allocation::Alloc::UNLIMITED, &wrapping, 1 << 20).unwrap();
        allocation::with_reservation_limit(0, || {
            let mut refused = 0;
            for attempts in 0..64 {
                let mut window = vec![0u8; WINDOW_BYTES];
                let mut made = Vec::new();
                let streamed = decompress_raw_prefix_streaming(
                    &allocation::Alloc::new(attempts),
                    &wrapping,
                    1 << 20,
                    &mut window,
                    |byte| {
                        made.push(byte);
                        Ok(())
                    },
                );
                match streamed {
                    Err(RawError::Allocation) => refused += 1,
                    Ok(_) => {
                        assert!(refused > 0);
                        assert_eq!(made, whole);
                        return;
                    }
                    Err(other) => panic!("unexpected refusal: {other:?}"),
                }
            }
            panic!("the stream was never admitted");
        });
    }

    /// A sink's refusal in the middle of a copy stops the stream with it,
    /// and a copy reaching before the first byte is refused as the whole
    /// buffer refuses it.
    #[test]
    fn a_copy_is_stopped_and_checked_as_a_buffers() {
        let wrapping = wrapping();
        let mut window = vec![0u8; WINDOW_BYTES];
        let mut seen = 0usize;
        let stopped = decompress_raw_prefix_streaming(
            &allocation::Alloc::UNLIMITED,
            &wrapping,
            1 << 20,
            &mut window,
            |_| {
                seen += 1;
                // Inside the 258-byte copy, past the stored bytes.
                if seen == 40_100 {
                    Err(RawError::Message("enough"))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(stopped, Err(RawError::Message("enough")));
        // A fixed block whose first symbol copies from one byte back.
        let mut early = Vec::new();
        let mut at = 0;
        bits(&mut early, &mut at, 1, 1);
        bits(&mut early, &mut at, 1, 2);
        code(&mut early, &mut at, 1, 7);
        code(&mut early, &mut at, 0, 5);
        code(&mut early, &mut at, 0, 7);
        let whole = decompress_raw_prefix_checked(&allocation::Alloc::UNLIMITED, &early, 64);
        assert_eq!(whole, Err(RawError::Value("invalid DEFLATE distance", 1)));
        assert_eq!(streamed(&early, 64).unwrap_err(), whole.unwrap_err());
    }

    /// A window shorter than DEFLATE's history is refused before any
    /// input is read, and a sink's refusal stops the stream with it.
    #[test]
    fn a_short_window_and_a_sinks_refusal_stop_it() {
        let wrapping = wrapping();
        let mut short = vec![0u8; WINDOW_BYTES - 1];
        let refused = decompress_raw_prefix_streaming(
            &allocation::Alloc::UNLIMITED,
            &wrapping,
            1 << 20,
            &mut short,
            |_| Ok(()),
        );
        assert_eq!(refused, Err(RawError::Message("DEFLATE window too short")));
        // Before the input: an empty one too.
        let empty = decompress_raw_prefix_streaming(
            &allocation::Alloc::UNLIMITED,
            &[],
            1 << 20,
            &mut short,
            |_| Ok(()),
        );
        assert_eq!(empty, Err(RawError::Message("DEFLATE window too short")));
        let mut window = vec![0u8; WINDOW_BYTES];
        let mut seen = 0usize;
        let stopped = decompress_raw_prefix_streaming(
            &allocation::Alloc::UNLIMITED,
            &wrapping,
            1 << 20,
            &mut window,
            |_| {
                seen += 1;
                if seen == 100 {
                    Err(RawError::Message("enough"))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(stopped, Err(RawError::Message("enough")));
        assert_eq!(seen, 100);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    /// The engine mounts `gzip.rs` beside std, naming alloc as `td_std`
    /// (engine/src/lib.rs): it has alloc's `format`, `string` and `vec`
    /// and nothing else of td-std. No mounted module may carry a
    /// crate-level attribute, and the recipes stage that one file by name,
    /// so its production code reaches no other, and names no std. Read by
    /// word, so no rename (`extern crate std as ..`, `use td_std as ..`)
    /// escapes, over everything but the test module, which must be last.
    #[test]
    fn the_mounted_body_needs_only_what_every_mounter_has() {
        const REFUSED: &[&str] = &[
            "std",
            "alloc",
            "extern",
            "mod",
            "path",
            "include",
            "include_str",
            "include_bytes",
        ];
        let body = include_str!("gzip.rs");
        let (production, tests) = body
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("gzip.rs has its test module");
        let mut depth = 1usize;
        let close = tests
            .char_indices()
            .find_map(|(at, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                (depth == 0).then_some(at)
            })
            .expect("the test module closes");
        assert!(
            tests[close + 1..].trim().is_empty(),
            "an item follows gzip.rs's test module"
        );
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let mut names_td_std = false;
        for line in production.lines().map(str::trim_start) {
            if line.starts_with("//") {
                continue;
            }
            assert!(!line.starts_with("#!["), "{line}");
            let mut rest = line;
            while let Some(at) = rest.find(is_word) {
                let from = &rest[at..];
                let (word, after) = from.split_at(from.find(|c| !is_word(c)).unwrap_or(from.len()));
                assert!(!REFUSED.contains(&word), "gzip.rs names `{word}`: {line}");
                if word == "td_std" {
                    let path = after.strip_prefix("::").unwrap_or("");
                    assert!(
                        path == "format;"
                            || path.starts_with("string::")
                            || path.starts_with("vec::"),
                        "{line}"
                    );
                    names_td_std = true;
                }
                rest = after;
            }
        }
        assert!(names_td_std);
    }
}
