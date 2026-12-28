//! Shared bounded gzip, zlib and raw DEFLATE decoding, and td's DEFLATE
//! encoder.
//!
//! `no_std` over td-std: it codes bytes and opens no file. The decoder is
//! `gzip.rs`, which the engine, td-util, td-png and td-compositor's tests
//! mount by `#[path]`; the encoder is `deflate.rs`, which td-util, td-png
//! and td-compositor mount. This root holds only what a mounted module
//! cannot carry.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub use td_alloc as allocation;
#[path = "../../engine/src/crc32.rs"]
mod crc32;
pub use crc32::adler32;
pub mod deflate;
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

    #[test]
    fn zlib_streams_through_the_callers_window_without_whole_output_storage() {
        let raw = wrapping();
        let (expected, _) =
            decompress_raw_prefix(&allocation::Alloc::UNLIMITED, &raw, 41000).unwrap();
        let mut framed = vec![0x78, 0x9c];
        framed.extend_from_slice(&raw);
        framed.extend_from_slice(&adler32(&expected).to_be_bytes());
        let decode = |mut input: &[u8], size: usize, window: usize| {
            let mut made = Vec::new();
            decompress_zlib_streaming(
                &allocation::Alloc::new(0),
                |dst| Ok(std::io::Read::read(&mut input, dst).unwrap()),
                &mut vec![0; size],
                &mut vec![0; window],
                |bytes| {
                    assert!(!bytes.is_empty() && bytes.len() <= WINDOW_BYTES);
                    made.extend_from_slice(bytes);
                    Ok(())
                },
            )?;
            Ok::<_, RawError>(made)
        };
        for size in [1, 7, 4096] {
            assert_eq!(decode(&framed, size, WINDOW_BYTES).unwrap(), expected);
        }
        assert!(decode(&framed, 0, WINDOW_BYTES).is_err());
        assert!(decode(&framed, 4096, WINDOW_BYTES - 1).is_err());
        let mut input = framed.as_slice();
        let err = decompress_zlib_streaming(
            &allocation::Alloc::new(0),
            |dst| Ok(std::io::Read::read(&mut input, dst).unwrap()),
            &mut [0; 64],
            &mut vec![0; WINDOW_BYTES],
            |_| Err(RawError::Message("stop")),
        )
        .unwrap_err();
        assert_eq!(err, RawError::Message("stop"));
        assert!(!input.is_empty());
        for end in [0, 1, 2, 10, WINDOW_BYTES, framed.len() - 1] {
            assert!(decode(&framed[..end], 7, WINDOW_BYTES).is_err());
        }
        framed.push(1);
        assert!(decode(&framed, 7, WINDOW_BYTES).is_err());
        framed.pop();
        for at in [0, 1, framed.len() - 1] {
            framed[at] ^= 1;
            assert!(decode(&framed, 7, WINDOW_BYTES).is_err());
            framed[at] ^= 1;
        }
    }

    #[test]
    fn raw_prefix_from_a_reader_discounts_lookahead() {
        let mut data = wrapping();
        let n = data.len();
        data.extend_from_slice(&[0; 64]);
        let a = allocation::Alloc::UNLIMITED;
        let expected = decompress_raw_prefix_bounded(&a, &data, 41000, 2).unwrap();
        assert_eq!(expected.1, n);
        for size in [1, 2, 7, 4096, data.len()] {
            let mut buf = vec![0; size];
            let decode = |buf: &mut [u8], blocks| {
                let mut input = data.as_slice();
                decompress_raw_prefix_from(
                    &a,
                    |dst| Ok(std::io::Read::read(&mut input, dst).unwrap()),
                    buf,
                    41000,
                    blocks,
                )
            };
            assert_eq!(decode(&mut buf, 2).unwrap(), expected);
            assert_eq!(decode(&mut buf, 1).unwrap_err(), RawError::BlockLimit(1));
        }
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

    #[test]
    fn stored_and_fixed_blocks_need_no_stream_reservations() {
        let wrapping = wrapping();
        let (whole, consumed) =
            decompress_raw_prefix(&allocation::Alloc::UNLIMITED, &wrapping, 1 << 20).unwrap();
        let mut window = vec![0u8; WINDOW_BYTES];
        let mut made = Vec::new();
        let result = decompress_raw_prefix_streaming(
            &allocation::Alloc::new(0),
            &wrapping,
            whole.len(),
            &mut window,
            |byte| {
                made.push(byte);
                Ok(())
            },
        );
        assert_eq!(result, Ok((consumed, whole.len())));
        assert_eq!(made, whole);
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
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod gzip_stream_tests {
    use crate::crc32::crc32;
    use crate::*;
    use td_std::string::ToString;
    use td_std::vec;
    use td_std::vec::Vec;
    /// `input` decoded by the streaming reader, given `most` bytes a read
    /// through a buffer of `buffer`.
    fn streamed(input: &[u8], most: usize, buffer: usize) -> Result<Vec<u8>, GzipError> {
        let mut rest = input;
        let mut out = Vec::new();
        decompress_gzip_streaming(
            &allocation::Alloc::UNLIMITED,
            |space: &mut [u8]| {
                let count = most.min(space.len()).min(rest.len());
                let (now, later) = rest.split_at(count);
                space[..count].copy_from_slice(now);
                rest = later;
                Ok(count)
            },
            &mut vec![0; buffer],
            &mut vec![0xaa; WINDOW_BYTES],
            |bytes| {
                assert!((1..=WINDOW_BYTES).contains(&bytes.len()));
                out.extend_from_slice(bytes);
                Ok(())
            },
        )?;
        Ok(out)
    }

    /// Members of each block form, with every header field, their bytes
    /// passing the window.
    fn members() -> (Vec<u8>, Vec<u8>) {
        let text: Vec<u8> = (0..90_000u32)
            .flat_map(|i| (i / 7).to_string().into_bytes())
            .collect();
        let noise: Vec<u8> = (0..70_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let mut packed = Vec::new();
        let mut plain = Vec::new();
        for data in [&text[..], &noise, b"", b"a", &text[..WINDOW_BYTES]] {
            packed.extend(crate::deflate::gzip(data, 6));
            plain.extend_from_slice(data);
        }
        // Extra field, name, comment and header checksum.
        let mut header = vec![0x1f, 0x8b, 8, 0x1e, 1, 2, 3, 4, 0, 3, 2, 0, 0, 9];
        header.extend_from_slice(b"name\0comment\0");
        let sum = (crc32(&header) & 0xffff) as u16;
        header.extend_from_slice(&sum.to_le_bytes());
        packed.extend(header);
        packed.extend_from_slice(&crate::deflate::gzip(b"last", 6)[10..]);
        plain.extend_from_slice(b"last");
        (packed, plain)
    }

    #[test]
    fn a_stream_read_in_parts_decodes_as_one_held_whole() {
        let (packed, plain) = members();
        assert_eq!(
            decompress_bytes(&allocation::Alloc::UNLIMITED, &packed).unwrap(),
            plain
        );
        for (most, buffer) in [(1, 1), (1, 9), (3, 64), (4096, 5), (1 << 20, 1 << 16)] {
            assert_eq!(
                streamed(&packed, most, buffer).unwrap(),
                plain,
                "{most} {buffer}"
            );
        }
    }

    #[test]
    fn a_stream_read_in_parts_refuses_what_one_held_whole_does() {
        let member = crate::deflate::gzip(b"some bytes, some bytes", 6);
        for end in 0..member.len() {
            assert!(streamed(&member[..end], 7, 16).is_err(), "{end}");
        }
        for at in 0..member.len() {
            let mut bad = member.clone();
            bad[at] ^= 0x40;
            let whole = decompress_bytes(&allocation::Alloc::UNLIMITED, &bad);
            assert_eq!(
                streamed(&bad, 5, 16).map_err(|e| e.to_string()),
                whole,
                "{at}"
            );
        }
        let mut trailing = member.clone();
        trailing.push(0);
        assert!(streamed(&trailing, 7, 16).is_err());
        // No room to read into is not a stream with nothing in it.
        let why = streamed(&member, 7, 0).map_err(|e| e.to_string());
        assert_eq!(why, Err("gzip input buffer is empty".into()));
        // Refusals of the reader and of the sink end it with theirs.
        let window = &mut vec![0; WINDOW_BYTES];
        for (read, taken) in [(false, true), (true, false)] {
            let mut rest = &member[..];
            let stopped = decompress_gzip_streaming(
                &allocation::Alloc::UNLIMITED,
                |space: &mut [u8]| {
                    if !read && rest.len() < 9 {
                        return Err(RawError::Message("mine"));
                    }
                    let count = space.len().min(rest.len());
                    space[..count].copy_from_slice(&rest[..count]);
                    rest = &rest[count..];
                    Ok(count)
                },
                &mut [0; 8],
                window,
                |_| {
                    if taken {
                        Ok(())
                    } else {
                        Err(RawError::Message("mine"))
                    }
                },
            );
            assert_eq!(stopped, Err(RawError::Message("mine").into()));
        }
    }

    #[test]
    fn a_stream_has_no_bound_of_members_or_blocks() {
        // What a stream held whole is refused past.
        const MEMBERS: usize = 4096;
        const BLOCKS: usize = 1 << 20;
        let member = crate::deflate::gzip(b"x", 6);
        let packed = member.repeat(MEMBERS + 1);
        assert_eq!(
            decompress_bytes(&allocation::Alloc::UNLIMITED, &packed).unwrap_err(),
            GzipError::MemberLimit.to_string()
        );
        assert_eq!(streamed(&packed, 4096, 4096).unwrap().len(), MEMBERS + 1);
        // One more than its blocks, each a stored one of no bytes.
        let mut blocks = member[..10].to_vec();
        for _ in 0..=BLOCKS {
            blocks.extend_from_slice(&[0, 0, 0, 0xff, 0xff]);
        }
        blocks.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
        blocks.extend_from_slice(&[0; 8]);
        assert!(decompress_bytes(&allocation::Alloc::UNLIMITED, &blocks).is_err());
        assert_eq!(streamed(&blocks, 65_536, 65_536).unwrap(), b"");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    /// The engine mounts `gzip.rs` beside std, naming alloc as `td_std`
    /// (engine/src/lib.rs): it has alloc's `format`, `string` and `vec`
    /// and nothing else of td-std. No mounted module may carry a
    /// crate-level attribute, and the recipes stage each file by name,
    /// so its production code reaches no other, and names no std. Read by
    /// word, so no rename (`extern crate std as ..`, `use td_std as ..`)
    /// escapes, over everything but the test module, which must be last.
    /// `deflate.rs`, mounted by td-util, td-png and td-compositor, is held
    /// to the same, with `vec` alone.
    #[test]
    fn the_mounted_bodies_need_only_what_every_mounter_has() {
        mounted_body(
            "gzip.rs",
            include_str!("gzip.rs"),
            &["format;", "string::", "vec::"],
        );
        mounted_body("deflate.rs", include_str!("deflate.rs"), &["vec;", "vec::"]);
    }

    /// `body` names td-std only by the `allowed` paths after `td_std::`,
    /// a trailing `::` admitting what follows it.
    fn mounted_body(name: &str, body: &str, allowed: &[&str]) {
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
        let (production, tests) = body
            .split_once("#[cfg(test)]\nmod tests {")
            .unwrap_or_else(|| panic!("{name} has its test module"));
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
            "an item follows {name}'s test module"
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
                assert!(!REFUSED.contains(&word), "{name} names `{word}`: {line}");
                if word == "td_std" {
                    let path = after.strip_prefix("::").unwrap_or("");
                    assert!(
                        allowed.iter().any(|a| match a.ends_with("::") {
                            true => path.starts_with(a),
                            false => path == *a,
                        }),
                        "{name}: {line}"
                    );
                    names_td_std = true;
                }
                rest = after;
            }
        }
        assert!(names_td_std);
    }
}
