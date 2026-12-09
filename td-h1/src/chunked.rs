//! Chunked transfer coding (RFC 9112, "Chunked Transfer Coding"), decoded
//! as bytes arrive into the caller's buffer.

use crate::{is_forbidden_control, is_tchar, Error};

/// Bounds on one chunked body's framing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// A chunk-size line, extensions included.
    pub max_line: usize,
    /// The trailer section, all its lines together; trailers are dropped.
    pub max_trailers: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    /// Hex digits of a chunk size.
    Size,
    /// Whitespace after the size or an extension: `;` or the line's end
    /// must follow.
    SizeSpace,
    /// After `;`: whitespace, then an extension's name.
    ExtStart,
    ExtName,
    /// Whitespace after a name: `=`, `;` or the line's end.
    ExtAfterName,
    /// After `=`: whitespace, then a token or a quoted string.
    ExtValueStart,
    ExtToken,
    ExtQuoted,
    /// After a backslash in a quoted string.
    ExtEscape,
    /// After a quoted string's closing quote: whitespace, `;` or the end.
    ExtQuotedEnd,
    /// A CR ended the size line; LF must follow.
    SizeLf,
    Data,
    /// After a chunk's data: CRLF (or LF) must follow.
    DataCr,
    DataLf,
    /// At the start of a trailer line, or the blank line that ends them.
    TrailerStart,
    /// A trailer field's name, up to its colon.
    TrailerName,
    /// A trailer field's value, up to the line's end.
    TrailerValue,
    /// A CR ended a trailer line; LF must follow.
    TrailerLf,
    /// A CR ended the last line; LF must follow, and then the body is done.
    EndLf,
    Done,
}

/// One chunked body's decoding state.
#[derive(Clone, Copy, Debug)]
pub struct Decoder {
    limits: Limits,
    state: State,
    size: u64,
    digits: u8,
    line: usize,
    trailers: usize,
}

impl Decoder {
    #[must_use]
    pub fn new(limits: Limits) -> Decoder {
        Decoder {
            limits,
            state: State::Size,
            size: 0,
            digits: 0,
            line: 0,
            trailers: 0,
        }
    }

    /// Whether the last chunk and the trailer section have been read: the
    /// octets after them belong to the connection's next response.
    #[must_use]
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    /// Decode from `input` into `out`, returning the octets consumed and
    /// produced. It stops at the body's end, when `out` is full, or when
    /// `input` runs out.
    pub fn decode(&mut self, input: &[u8], out: &mut [u8]) -> Result<(usize, usize), Error> {
        let mut used = 0usize;
        let mut made = 0usize;
        while self.state != State::Done {
            if self.state == State::Data {
                let room = out.len() - made;
                let available = input.len() - used;
                let take = usize::try_from(self.size)
                    .unwrap_or(usize::MAX)
                    .min(room)
                    .min(available);
                if take == 0 {
                    break;
                }
                let (Some(src), Some(dest)) =
                    (input.get(used..used + take), out.get_mut(made..made + take))
                else {
                    break;
                };
                dest.copy_from_slice(src);
                used += take;
                made += take;
                self.size -= take as u64;
                if self.size == 0 {
                    self.state = State::DataCr;
                }
                continue;
            }
            let Some(&byte) = input.get(used) else {
                break;
            };
            used += 1;
            self.step(byte)?;
        }
        Ok((used, made))
    }

    fn line_byte(&mut self) -> Result<(), Error> {
        self.line += 1;
        if self.line > self.limits.max_line {
            return Err(Error::TooLarge("chunk-size line"));
        }
        Ok(())
    }

    /// CR ending a chunk-size line (a bare LF is refused); anything else is
    /// `what` malformed.
    fn line_end(&mut self, byte: u8, what: &'static str) -> Result<(), Error> {
        match byte {
            b'\r' => self.state = State::SizeLf,
            b'\n' => return Err(Error::Malformed("a bare LF ending a chunk line")),
            _ => return Err(Error::Malformed(what)),
        }
        Ok(())
    }

    fn end_size_line(&mut self) -> Result<(), Error> {
        if self.digits == 0 {
            return Err(Error::Malformed("chunk without a size"));
        }
        self.line = 0;
        self.digits = 0;
        self.state = if self.size == 0 {
            State::TrailerStart
        } else {
            State::Data
        };
        Ok(())
    }

    fn step(&mut self, byte: u8) -> Result<(), Error> {
        match self.state {
            State::Size => {
                self.line_byte()?;
                if let Some(digit) = (byte as char).to_digit(16) {
                    if self.digits >= 16 {
                        return Err(Error::TooLarge("chunk size"));
                    }
                    self.size = (self.size << 4) | u64::from(digit);
                    self.digits += 1;
                    return Ok(());
                }
                match byte {
                    b';' if self.digits > 0 => self.state = State::ExtStart,
                    b' ' | b'\t' if self.digits > 0 => self.state = State::SizeSpace,
                    _ => self.line_end(byte, "chunk size")?,
                }
            }
            State::SizeSpace | State::ExtAfterName => {
                self.line_byte()?;
                match byte {
                    b' ' | b'\t' => {}
                    b';' => self.state = State::ExtStart,
                    b'=' if self.state == State::ExtAfterName => {
                        self.state = State::ExtValueStart;
                    }
                    _ => return Err(Error::Malformed("chunk extension")),
                }
            }
            State::ExtStart => {
                self.line_byte()?;
                match byte {
                    b' ' | b'\t' => {}
                    _ if is_tchar(byte) => self.state = State::ExtName,
                    _ => return Err(Error::Malformed("chunk extension")),
                }
            }
            State::ExtName => {
                self.line_byte()?;
                match byte {
                    _ if is_tchar(byte) => {}
                    b' ' | b'\t' => self.state = State::ExtAfterName,
                    b'=' => self.state = State::ExtValueStart,
                    b';' => self.state = State::ExtStart,
                    _ => self.line_end(byte, "chunk extension")?,
                }
            }
            State::ExtValueStart => {
                self.line_byte()?;
                match byte {
                    b' ' | b'\t' => {}
                    b'"' => self.state = State::ExtQuoted,
                    _ if is_tchar(byte) => self.state = State::ExtToken,
                    _ => return Err(Error::Malformed("chunk extension")),
                }
            }
            State::ExtToken | State::ExtQuotedEnd => {
                self.line_byte()?;
                match byte {
                    _ if self.state == State::ExtToken && is_tchar(byte) => {}
                    b' ' | b'\t' => self.state = State::SizeSpace,
                    b';' => self.state = State::ExtStart,
                    _ => self.line_end(byte, "chunk extension")?,
                }
            }
            State::ExtQuoted => {
                self.line_byte()?;
                match byte {
                    b'"' => self.state = State::ExtQuotedEnd,
                    b'\\' => self.state = State::ExtEscape,
                    _ if is_forbidden_control(byte) => {
                        return Err(Error::Malformed("control octet in a chunk extension"))
                    }
                    _ => {}
                }
            }
            State::ExtEscape => {
                self.line_byte()?;
                if is_forbidden_control(byte) {
                    return Err(Error::Malformed("control octet in a chunk extension"));
                }
                self.state = State::ExtQuoted;
            }
            State::SizeLf => {
                if byte != b'\n' {
                    return Err(Error::Malformed("CR without LF after a chunk size"));
                }
                self.end_size_line()?;
            }
            State::DataCr => match byte {
                b'\r' => self.state = State::DataLf,
                b'\n' => return Err(Error::Malformed("a bare LF after chunk data")),
                _ => return Err(Error::Malformed("chunk data longer than its size")),
            },
            State::DataLf => {
                if byte != b'\n' {
                    return Err(Error::Malformed("CR without LF after chunk data"));
                }
                self.state = State::Size;
            }
            State::TrailerStart => match byte {
                b'\r' => self.state = State::EndLf,
                b'\n' => return Err(Error::Malformed("a bare LF ending the body")),
                _ if is_tchar(byte) => {
                    self.trailer_byte()?;
                    self.state = State::TrailerName;
                }
                _ => return Err(Error::Malformed("trailer is not a field line")),
            },
            State::TrailerName => {
                self.trailer_byte()?;
                match byte {
                    _ if is_tchar(byte) => {}
                    b':' => self.state = State::TrailerValue,
                    _ => return Err(Error::Malformed("trailer is not a field line")),
                }
            }
            State::TrailerValue => {
                self.trailer_byte()?;
                match byte {
                    b'\n' => return Err(Error::Malformed("a bare LF ending a trailer")),
                    b'\r' => self.state = State::TrailerLf,
                    _ if is_forbidden_control(byte) => {
                        return Err(Error::Malformed("control octet in a trailer"))
                    }
                    _ => {}
                }
            }
            State::TrailerLf => {
                if byte != b'\n' {
                    return Err(Error::Malformed("CR without LF in a trailer"));
                }
                self.state = State::TrailerStart;
            }
            State::EndLf => {
                if byte != b'\n' {
                    return Err(Error::Malformed("CR without LF ending the body"));
                }
                self.state = State::Done;
            }
            State::Data | State::Done => {}
        }
        Ok(())
    }

    fn trailer_byte(&mut self) -> Result<(), Error> {
        self.trailers += 1;
        if self.trailers > self.limits.max_trailers {
            return Err(Error::TooLarge("trailer section"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    const LIMITS: Limits = Limits {
        max_line: 64,
        max_trailers: 64,
    };

    /// Decode `input` fed in pieces of `step` octets into an output buffer
    /// of `room` octets at a time.
    fn decode(input: &[u8], step: usize, room: usize) -> Result<(Vec<u8>, usize), Error> {
        let mut decoder = Decoder::new(LIMITS);
        let mut body = Vec::new();
        let mut used = 0;
        let mut fed = 0;
        while !decoder.is_done() {
            fed = (fed + step).min(input.len()).max(used);
            let mut out = vec![0u8; room];
            let (n, m) = decoder.decode(&input[used..fed], &mut out)?;
            used += n;
            body.extend_from_slice(&out[..m]);
            if n == 0 && m == 0 && fed == input.len() {
                break;
            }
        }
        assert!(decoder.is_done(), "unfinished");
        Ok((body, used))
    }

    #[test]
    fn chunked_bodies_decode_however_they_arrive() {
        // A body in three chunks, with an extension and a trailer, framed
        // as RFC 9112, "Chunked Transfer Coding", gives it.
        let input = b"4\r\nWiki\r\n6;name=value\r\npedia \r\nE\r\nin \r\n\r\nchunks.\r\n0\r\nExpires: never\r\n\r\nNEXT";
        for step in [1, 2, 3, 7, input.len()] {
            for room in [1, 5, 64] {
                let (body, used) = decode(input, step, room).unwrap();
                assert_eq!(body, b"Wikipedia in \r\n\r\nchunks.");
                assert_eq!(&input[used..], b"NEXT");
            }
        }
        // Upper-case hex.
        let (body, _) = decode(b"A\r\nabcdefghij\r\n0\r\n\r\n", 3, 4).unwrap();
        assert_eq!(body, b"abcdefghij");
        // An empty body.
        let (body, used) = decode(b"0\r\n\r\n", 1, 1).unwrap();
        assert!(body.is_empty());
        assert_eq!(used, 5);
        // Extensions as RFC 9112, "Chunk Extensions", writes them: optional
        // whitespace around `;` and `=`, token and quoted-string values,
        // escapes, and several on one line.
        for line in [
            &b"3 ;a\r\n"[..],
            b"3;a=b\r\n",
            b"3;a=\"b\"\r\n",
            b"3 ; a = b ;c\r\n",
            b"3;a=\"x y;\\\"z\"\r\n",
            b"3;a=\"\"\t;b\r\n",
        ] {
            let mut input = line.to_vec();
            input.extend_from_slice(b"abc\r\n0\r\n\r\n");
            let (body, _) = decode(&input, 1, 2).unwrap();
            assert_eq!(body, b"abc", "{line:?}");
        }
    }

    /// RFC 9112's chunk-ext grammar is held to: what an intermediary could
    /// read another way is refused, not skipped.
    #[test]
    fn extensions_outside_the_grammar_are_refused() {
        let ext = Error::Malformed("chunk extension");
        let control = Error::Malformed("control octet in a chunk extension");
        let cases: &[(&[u8], Error)] = &[
            (b"5 junk\r\n", ext),
            (b"5 \r\n", Error::Malformed("chunk extension")),
            (b"5;\x01\x7f\r\n", ext),
            (b"5;\r\n", ext),
            (b"5;a=\r\n", ext),
            (b"5;a b\r\n", ext),
            (b"5;a=b c\r\n", ext),
            (b"5;a=\"b\"c\r\n", ext),
            (b"5;a=\"b\nc\"\r\n", control),
            (b"5;a=\"b\x7f\"\r\n", control),
            (b"5;a=\"\\\x01\"\r\n", control),
            (b"5;a\x0b\r\n", ext),
        ];
        for &(input, error) in cases {
            let mut decoder = Decoder::new(LIMITS);
            let mut out = [0u8; 16];
            assert_eq!(
                decoder.decode(input, &mut out).map(|_| ()),
                Err(error),
                "{input:?}"
            );
        }
    }

    /// Each trailer line is a field line, so a last chunk without its
    /// blank line cannot take the next response's head as trailers.
    #[test]
    fn trailers_are_field_lines() {
        let (body, used) = decode(b"1\r\nx\r\n0\r\nA: b\tc\r\nB:\r\nC: d\r\n\r\nN", 2, 4).unwrap();
        assert_eq!(body, b"x");
        assert_eq!(
            used, 29,
            "the octet after the blank line is the next response's"
        );
        let cases: &[(&[u8], Error)] = &[
            (
                b"0\r\nHTTP/1.1 200 OK\r\n",
                Error::Malformed("trailer is not a field line"),
            ),
            (
                b"0\r\n A: b\r\n",
                Error::Malformed("trailer is not a field line"),
            ),
            (
                b"0\r\nA : b\r\n",
                Error::Malformed("trailer is not a field line"),
            ),
            (
                b"0\r\nA b\r\n",
                Error::Malformed("trailer is not a field line"),
            ),
            (
                b"0\r\nA: b\rc\r\n",
                Error::Malformed("CR without LF in a trailer"),
            ),
            (
                b"0\r\nA: \0\r\n\r\n",
                Error::Malformed("control octet in a trailer"),
            ),
            (
                b"0\r\nA: \x0b\r\n\r\n",
                Error::Malformed("control octet in a trailer"),
            ),
        ];
        for &(input, error) in cases {
            let mut decoder = Decoder::new(LIMITS);
            let mut out = [0u8; 16];
            assert_eq!(
                decoder.decode(input, &mut out).map(|_| ()),
                Err(error),
                "{input:?}"
            );
        }
    }

    #[test]
    fn malformed_and_oversized_framing_is_refused() {
        let cases: &[(&[u8], Error)] = &[
            // RFC 9112 takes a lone LF only in start and field lines; the
            // chunked framing's lines end in CRLF.
            (b"3\nabc", Error::Malformed("a bare LF ending a chunk line")),
            (b"3;a\n", Error::Malformed("a bare LF ending a chunk line")),
            (
                b"3\r\nabc\n",
                Error::Malformed("a bare LF after chunk data"),
            ),
            (b"0\r\n\n", Error::Malformed("a bare LF ending the body")),
            (
                b"0\r\nA: b\n",
                Error::Malformed("a bare LF ending a trailer"),
            ),
            (b"\r\n", Error::Malformed("chunk without a size")),
            (b"x\r\n", Error::Malformed("chunk size")),
            (b";ext\r\n", Error::Malformed("chunk size")),
            (b"-1\r\n", Error::Malformed("chunk size")),
            (
                b"3\rx",
                Error::Malformed("CR without LF after a chunk size"),
            ),
            (
                b"3\r\nabcd\r\n",
                Error::Malformed("chunk data longer than its size"),
            ),
            (
                b"3\r\nabc\rx",
                Error::Malformed("CR without LF after chunk data"),
            ),
            (b"3;a\0\r\n", Error::Malformed("chunk extension")),
            (
                b"0\r\n\rx",
                Error::Malformed("CR without LF ending the body"),
            ),
            (b"11111111111111111\r\n", Error::TooLarge("chunk size")),
        ];
        for &(input, error) in cases {
            let mut decoder = Decoder::new(LIMITS);
            let mut out = [0u8; 16];
            assert_eq!(
                decoder.decode(input, &mut out).map(|_| ()),
                Err(error),
                "{input:?}"
            );
        }
        // Sixteen digits are the most a size takes.
        let mut decoder = Decoder::new(LIMITS);
        let mut out = [0u8; 1];
        assert!(decoder.decode(b"000000000000000F\r\nx", &mut out).is_ok());
        let long_extension = format!("1;{}\r\n", "e".repeat(62));
        let mut decoder = Decoder::new(LIMITS);
        assert_eq!(
            decoder
                .decode(long_extension.as_bytes(), &mut out)
                .map(|_| ()),
            Err(Error::TooLarge("chunk-size line"))
        );
        let fits = format!("1;{}\r\n", "e".repeat(61));
        let mut decoder = Decoder::new(LIMITS);
        assert!(decoder.decode(fits.as_bytes(), &mut out).is_ok());
        let trailers = format!("0\r\nx: {}\r\n\r\n", "t".repeat(64));
        let mut decoder = Decoder::new(LIMITS);
        assert_eq!(
            decoder.decode(trailers.as_bytes(), &mut out).map(|_| ()),
            Err(Error::TooLarge("trailer section"))
        );
    }
}
