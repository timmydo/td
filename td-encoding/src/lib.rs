//! Byte encodings td's crates each kept a copy of: lowercase hexadecimal
//! both ways, and base64 (RFC 4648 §4, the standard alphabet with `=`
//! padding) both ways. The `_into` forms write to a caller's buffer
//! and allocate nothing, for callers whose growth goes through td-alloc.
//!
//! `no_std` over td-std and td-alloc. Crates built without a Cargo
//! dependency on this crate mount just the byte codecs in `encoding.rs`
//! by `#[path]`. Cargo consumers also get bounded messages, field grammar,
//! driven request routing and reply storage in `frame` and `control`.
//!
//! It also says which characters of a text a reader cannot see:
//! `is_invisible` names them, in `invisible.rs`, mounted alone the same
//! way, and `visible::parts` splits a text at those that need a mark.
//! Decoders that must tolerate whitespace, either case, or a streaming
//! MIME body keep their own rules where those rules are the protocol's.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod control;
mod encoding;
pub mod frame;
mod invisible;
pub mod visible;

pub use encoding::{
    base64, base64_into, from_base64, from_base64_into, from_hex, from_hex_into, hex, hex_into,
};
pub use invisible::is_invisible;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_every_byte_in_one_spelling() {
        let all: Vec<u8> = (0..=255).collect();
        let text = hex(&all);
        assert_eq!(text.len(), 512);
        assert!(text.starts_with("000102") && text.ends_with("fdfeff"));
        assert_eq!(from_hex(&text).unwrap(), all);
        assert_eq!(hex(b""), "");
        assert_eq!(from_hex(""), Some(Vec::new()));
    }

    #[test]
    fn bounded_hex_uses_only_the_complete_prefix() {
        let bytes: Vec<u8> = (0..=255).collect();
        let expected = hex(&bytes);
        let mut output = [b'!'; 513];
        assert_eq!(hex_into(&bytes, &mut output[..511]), None);
        assert_eq!(output, [b'!'; 513]);
        assert_eq!(hex_into(&bytes, &mut output[..512]), Some(512));
        assert_eq!(&output[..512], expected.as_bytes());
        assert_eq!(hex_into(&bytes, &mut output), Some(512));
        assert_eq!(output[512], b'!');
        assert_eq!(hex_into(&[], &mut output), Some(0));
        assert_eq!(&output[..512], expected.as_bytes());
    }

    #[test]
    fn bounded_hex_decoding_writes_only_the_decoded_length() {
        let expected: Vec<u8> = (0..=255).collect();
        let text = hex(&expected);
        let mut out = [0xa5; 257];
        assert_eq!(from_hex_into(text.as_bytes(), &mut out[..255]), None);
        assert_eq!(out, [0xa5; 257]);
        assert_eq!(from_hex_into(text.as_bytes(), &mut out[..256]), Some(256));
        assert_eq!(&out[..256], &expected);
        out.fill(0xa5);
        assert_eq!(from_hex_into(text.as_bytes(), &mut out), Some(256));
        assert_eq!(&out[..256], &expected);
        assert_eq!(out[256], 0xa5);
        assert_eq!(from_hex_into(b"", &mut []), Some(0));
        assert_eq!(from_hex_into(b"00\xff\xff", &mut out), None);
    }

    #[test]
    fn hex_decoding_refuses_every_other_spelling() {
        for bad in [
            "0", "abc", "AB", "aB", " ab", "ab ", "+f", "-f", "0x", "gg", "é1",
        ] {
            assert_eq!(from_hex(bad), None, "{bad:?}");
            assert_eq!(from_hex_into(bad.as_bytes(), &mut [0; 8]), None);
        }
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected);
        }
    }

    #[test]
    fn base64_covers_every_byte_and_a_basic_credential() {
        assert_eq!(
            base64(b"you@example.com:hunter2"),
            "eW91QGV4YW1wbGUuY29tOmh1bnRlcjI="
        );
        let all: Vec<u8> = (0..=255).collect();
        let encoded = base64(&all);
        assert_eq!(encoded.len(), 344);
        assert!(encoded.starts_with("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8g"));
        assert!(encoded.ends_with("+fr7/P3+/w=="));
    }

    #[test]
    fn base64_decodes_rfc_4648_vectors_and_every_byte() {
        for (expected, input) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(from_base64(input).unwrap(), expected.as_bytes(), "{input}");
        }
        for length in 0..=256 {
            let bytes: Vec<u8> = (0..length).map(|i| (i * 7 + 3) as u8).collect();
            assert_eq!(from_base64(&base64(&bytes)).unwrap(), bytes);
        }
    }

    #[test]
    fn base64_decoding_refuses_every_other_spelling() {
        for bad in [
            "Zg",
            "Zg=",
            "Zm9",
            "Z===",
            "====",
            "=Zg=",
            "Zg==Zg==",
            "Zm9v=",
            "Zh==",
            "Zm9=",
            "Zm 9v",
            " Zm9v",
            "Zm9v\n",
            "-_-_",
            "Zm9v\0\0\0\0",
            "Zé=",
            "Zg=a",
        ] {
            assert_eq!(from_base64(bad), None, "{bad:?}");
            assert_eq!(from_base64_into(bad.as_bytes(), &mut [0; 16]), None);
        }
    }

    #[test]
    fn slice_forms_agree_with_the_allocating_ones() {
        for length in 0..=64 {
            let bytes: Vec<u8> = (0..length).map(|i| (i * 13 + 5) as u8).collect();
            let text = base64(&bytes);
            let mut encoded = [0u8; 96];
            assert_eq!(base64_into(&bytes, &mut encoded), Some(text.len()));
            assert_eq!(&encoded[..text.len()], text.as_bytes());
            let mut decoded = [0u8; 64];
            assert_eq!(
                from_base64_into(text.as_bytes(), &mut decoded),
                Some(length)
            );
            assert_eq!(&decoded[..length], &bytes[..]);
        }
    }

    #[test]
    fn slice_forms_refuse_a_short_output() {
        let mut short = [7u8; 7];
        assert_eq!(base64_into(b"foobar", &mut short), None);
        assert_eq!(short, [7; 7], "a refused encoding writes nothing");
        let mut exact = [0u8; 8];
        assert_eq!(base64_into(b"foobar", &mut exact), Some(8));
        assert_eq!(&exact, b"Zm9vYmFy");
        assert_eq!(from_base64_into(b"Zm9vYmFy", &mut [0; 5]), None);
        assert_eq!(from_base64_into(b"Zm9vYg==", &mut [0; 3]), None);
        assert_eq!(from_base64_into(b"Zm9vYg==", &mut [0; 4]), Some(4));
        assert_eq!(from_base64_into(b"", &mut []), Some(0));
        assert_eq!(base64_into(b"", &mut []), Some(0));
    }

    /// The evaluator mounts `encoding.rs` beside std, naming alloc as
    /// `td_std` (recipes/src/bin/td-recipe-eval.rs): it has alloc's
    /// `string` and `vec` modules and nothing else of td-std, and no
    /// mounted module may carry a crate-level attribute. The recipes
    /// stage that one file by name, so it reaches no other.
    #[test]
    fn the_mounted_body_needs_only_what_every_mounter_has() {
        let body = include_str!("encoding.rs");
        let code = body.lines().map(str::trim_start);
        for line in code.filter(|line| !line.starts_with("//")) {
            if line.starts_with("#![") {
                assert_eq!(line, "#![forbid(unsafe_code)]");
            }
            let words = line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            for word in words {
                assert!(
                    !["mod", "path", "include", "include_str", "include_bytes"].contains(&word),
                    "{line}"
                );
            }
            for (at, _) in line.match_indices("td_std::") {
                let rest = &line[at + "td_std::".len()..];
                assert!(
                    rest.starts_with("string::") || rest.starts_with("vec::"),
                    "{line}"
                );
            }
        }
    }
}
