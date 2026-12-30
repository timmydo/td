// PEM (RFC 7468) as td-net reads it: blocks of base64 between their lines,
// whatever text is around them.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
use td_alloc::{push_in, Alloc};

const MALFORMED: &str = "malformed PEM";

static HEAP: Alloc = Alloc::UNLIMITED;

/// Each block labelled `label` to `each`, decoded.
pub(crate) fn blocks(
    text: &[u8],
    label: &str,
    mut each: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut lines = text.split(|&byte| byte == b'\n').map(<[u8]>::trim_ascii);
    let mut der = Vec::new();
    while let Some(line) = lines.next() {
        let Some(found) = boundary(line, b"-----BEGIN ") else {
            continue;
        };
        let mut digits = Digits::default();
        der.clear();
        loop {
            let line = lines.next().ok_or(MALFORMED)?;
            if let Some(end) = boundary(line, b"-----END ") {
                if end != found {
                    return Err(MALFORMED.into());
                }
                break;
            }
            // Another label's may have headers (RFC 1421) that are no base64.
            if found == label.as_bytes() {
                for &byte in line {
                    digits.take(byte, &mut der)?;
                }
            }
        }
        if found == label.as_bytes() {
            digits.end()?;
            each(&der)?;
        }
    }
    Ok(())
}

/// The label of a line that begins or ends a block.
fn boundary<'a>(line: &'a [u8], start: &[u8]) -> Option<&'a [u8]> {
    line.strip_prefix(start)?.strip_suffix(b"-----")
}

/// The base64 digits of a block, four of which are three bytes.
#[derive(Default)]
struct Digits {
    word: u32,
    held: u32,
    padding: u32,
}

impl Digits {
    fn take(&mut self, byte: u8, out: &mut Vec<u8>) -> Result<(), String> {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' if self.held >= 2 => {
                self.padding += 1;
                0
            }
            _ => return Err(MALFORMED.into()),
        };
        // Nothing follows padding, but more of it.
        if self.padding != 0 && byte != b'=' || self.padding > 2 {
            return Err(MALFORMED.into());
        }
        (self.word, self.held) = (self.word << 6 | u32::from(value), self.held + 1);
        if self.held == 4 {
            let [_, bytes @ ..] = self.word.to_be_bytes();
            let kept = 3_usize.saturating_sub(self.padding as usize);
            let (kept, dropped) = bytes.split_at_checked(kept).ok_or(MALFORMED)?;
            if dropped.iter().any(|&bits| bits != 0) {
                return Err(MALFORMED.into());
            }
            for &byte in kept {
                push_in(&HEAP, out, byte).map_err(|_| "out of memory")?;
            }
            (self.word, self.held) = (0, 0);
            // A block that was padded is over.
            self.padding = if self.padding == 0 { 0 } else { 3 };
        }
        Ok(())
    }

    fn end(self) -> Result<(), String> {
        (self.held == 0).then_some(()).ok_or(MALFORMED.into())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::blocks;

    fn read(text: &str) -> Result<Vec<Vec<u8>>, String> {
        let mut found = Vec::new();
        blocks(text.as_bytes(), "X", |der| {
            found.push(der.to_vec());
            Ok(())
        })?;
        Ok(found)
    }

    #[test]
    fn a_block_of_any_length_decodes() {
        for length in 0..200_u8 {
            let bytes: Vec<u8> = (0..length).map(|at| at.wrapping_mul(37)).collect();
            let text = crate::base64::encode(&bytes);
            let lines: Vec<&str> = text
                .as_bytes()
                .chunks(64)
                .map(|line| std::str::from_utf8(line).unwrap())
                .collect();
            for ending in ["\n", "\r\n"] {
                let text = format!(
                    "a = b{ending}-----BEGIN X-----{ending}{}{ending}-----END X-----{ending}",
                    lines.join(ending)
                );
                assert_eq!(read(&text).unwrap(), [&bytes[..]]);
            }
        }
    }

    #[test]
    fn other_blocks_and_text_are_passed_over() {
        let text = "# one\n-----BEGIN Y-----\nProc-Type: 4\n\n!!\n-----END Y-----\n\
                    -----BEGIN X-----\nTWFu\n-----END X-----\nTWFu\n\
                    -----BEGIN X-----\nTQ==\n-----END X-----";
        assert_eq!(read(text).unwrap(), [&b"Man"[..], b"M"]);
        assert!(read("nothing").unwrap().is_empty());
    }

    #[test]
    fn a_malformed_block_is_refused() {
        for body in [
            "TWF",
            "TQ=",
            "T===",
            "=",
            "TQ==TQ==",
            "TQ==\nTQ==",
            "TQ=u",
            "TR==",
            "TWF=",
            "TW-u",
            "TWFu TWFu",
        ] {
            let text = format!("-----BEGIN X-----\n{body}\n-----END X-----\n");
            assert!(read(&text).is_err(), "{body:?}");
        }
        for text in [
            "-----BEGIN X-----\nTWFu\n",
            "-----BEGIN X-----\nTWFu\n-----END Y-----\n",
            "-----BEGIN X-----\nTWFu\n-----BEGIN X-----\nTWFu\n-----END X-----\n",
        ] {
            assert!(read(text).is_err(), "{text:?}");
        }
    }
}
