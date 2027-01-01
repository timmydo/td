//! A bounded OSC 2 formatter shared by path with td-sh and td-ssh.
use std::fmt;
use std::io::Write;

const TITLE_CHARS: usize = 256;
const START: &[u8] = b"\x1b]2;";
const TITLE_BYTES: usize = START.len() + 4 * TITLE_CHARS + 1;

/// One complete OSC 2, bounded by the title td-vt and the compositor keep.
/// Never send a partial sequence or let content terminate it early.
pub struct Title {
    bytes: [u8; TITLE_BYTES],
    len: usize,
}

impl Title {
    pub fn new(text: fmt::Arguments<'_>) -> Self {
        struct Body<'a> {
            rest: &'a mut [u8],
            left: usize,
        }

        impl fmt::Write for Body<'_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                for ch in text.chars().take(self.left) {
                    let ch = if ch.is_control() { ' ' } else { ch };
                    let mut buf = [0; 4];
                    let encoded = ch.encode_utf8(&mut buf);
                    self.rest
                        .write_all(encoded.as_bytes())
                        .map_err(|_| fmt::Error)?;
                    self.left -= 1;
                }
                Ok(())
            }
        }

        let mut bytes = [0; TITLE_BYTES];
        let mut body = Body {
            rest: &mut bytes,
            left: TITLE_CHARS,
        };
        // Space for the terminator is reserved even if every scalar takes four bytes.
        let _ = body.rest.write_all(START);
        let _ = fmt::write(&mut body, text);
        let _ = body.rest.write_all(b"\x07");
        let len = TITLE_BYTES - body.rest.len();
        Self { bytes, len }
    }

    pub fn sequence(&self) -> &str {
        std::str::from_utf8(self.bytes.get(..self.len).unwrap_or_default()).unwrap_or_default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn title_is_one_complete_string_even_at_the_character_bound() {
        let hostile = "x\x1b]52;\x07\n\u{9c}";
        let title = Title::new(format_args!("{hostile}{}", "😀".repeat(512)));
        let body = title
            .sequence()
            .strip_prefix("\x1b]2;")
            .unwrap()
            .strip_suffix('\x07')
            .unwrap();
        assert!(body.starts_with("x ]52;   "));
        assert!(!body.contains(char::is_control));
        assert_eq!(body.chars().count(), 256);
    }
}
