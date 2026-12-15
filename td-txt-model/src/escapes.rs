//! Decode sed escapes in the caller's script buffers.
use td_std::prelude::*;

// No escape emits more bytes than it consumed.
fn store(raw: &mut [u8], written: &mut usize, byte: u8) -> Result<(), &'static str> {
    *raw.get_mut(*written).ok_or("escape exceeds input")? = byte;
    *written += 1;
    Ok(())
}

/// What GNU's escape decoder makes of one backslash pair.
pub enum Esc {
    /// A byte from GNU's vocabulary, whose operand is consumed.
    Byte(u8),
    /// Not GNU's (`\\`, `\w`, `\1`, `\U`, `\<newline>`): the escape stands, and
    /// what it means is the next parser's business.
    Other,
    /// Nothing left to escape -- the text ends in a backslash, or in a `\c` with
    /// no character to control. GNU leaves a bare backslash, which each caller
    /// resolves its own way: the regex compiler rejects it, a replacement keeps
    /// it, a text buffer drops it.
    Bare,
}

/// One backslash escape from GNU's vocabulary: `\n`, `\t`, `\r`, `\f`, `\v`, `\a`,
/// `\cX`, `\dNNN`, `\oNNN`, `\xHH` -- and NOT `\e`, which GNU has never taken.
/// `i` indexes the byte AFTER the backslash, and ends past the whole escape for
/// every answer but `Esc::Other`: there the caller decides what the escape means,
/// so it is left ON the character and the caller steps over it.
pub fn escape_byte(raw: &[u8], i: &mut usize) -> Result<Esc, &'static str> {
    let Some(b) = raw.get(*i).copied() else {
        return Ok(Esc::Bare);
    };
    let byte = match b {
        b'n' => b'\n',
        b't' => b'\t',
        b'r' => b'\r',
        b'f' => 0x0c,
        b'v' => 0x0b,
        b'a' => 0x07,
        b'c' => {
            return match raw.get(*i + 1).copied() {
                None => {
                    *i += 1;
                    Ok(Esc::Bare)
                }
                // A backslash is the one character `\c` cannot take plainly:
                // `\c\\` is 0x1c and any other escape after it is refused.
                Some(b'\\') => match raw.get(*i + 2) {
                    Some(b'\\') => {
                        *i += 3;
                        Ok(Esc::Byte(0x1c))
                    }
                    _ => Err("recursive escaping after \\c not allowed"),
                },
                Some(c) => {
                    *i += 2;
                    Ok(Esc::Byte(c.to_ascii_uppercase() ^ 0x40))
                }
            };
        }
        b'd' | b'o' | b'x' => {
            let (radix, digits) = match b {
                b'd' => (10, 3),
                b'o' => (8, 3),
                _ => (16, 2),
            };
            let mut j = *i + 1;
            return match radix_escape(raw, &mut j, radix, digits) {
                Some(byte) => {
                    *i = j;
                    Ok(Esc::Byte(byte))
                }
                // With no digit the escape is still GNU's, and it sheds the
                // backslash rather than keeping it: `[\x]` is the set `x`, where
                // the unknown `[\w]` is a backslash AND a `w`.
                None => {
                    *i += 1;
                    Ok(Esc::Byte(b))
                }
            };
        }
        _ => return Ok(Esc::Other),
    };
    *i += 1;
    Ok(Esc::Byte(byte))
}

/// GNU decodes its escape vocabulary BEFORE compiling a pattern, and inserts the
/// decoded byte RAW -- so it arrives as regex SYNTAX, not as a literal. `\x2e` is
/// the metacharacter dot, `[a\x2dz]` is a range, `\x5b` is an unmatched bracket
/// and `\x5cw` is the word class. That is also why an escape works inside a
/// bracket expression, where the regex parser itself would take `\` literally.
pub fn normalize_regex(mut raw: Vec<u8>, at_posix_level: bool) -> Result<Vec<u8>, &'static str> {
    let mut written = 0;
    let mut i = 0usize;
    let mut bracket = Bracket::Out;
    while let Some(b) = raw.get(i).copied() {
        let at = i;
        i += 1;
        // EITHER posix level drops the decoding INSIDE a bracket expression, so
        // `[\x41]` holds four ordinary members there rather than an `A`
        // (compile.c:1473 asks `posixicity != POSIXLY_EXTENDED`, which is why
        // this takes the level and not `--posix`). GNU judges "inside" on the
        // pattern TEXT, not on what decoding produces: a `[` that is itself an
        // escape opens nothing, and `\x5b\x41]` decodes under either level
        // exactly as it does without one -- which follows from the walk below
        // never seeing a byte an escape consumed.
        if b == b'\\' && bracket == Bracket::Out {
            match escape_byte(&raw, &mut i)? {
                Esc::Byte(c) => store(&mut raw, &mut written, c)?,
                Esc::Other => {
                    store(&mut raw, &mut written, b'\\')?;
                    if let Some(c) = raw.get(i).copied() {
                        store(&mut raw, &mut written, c)?;
                        i += 1;
                    }
                }
                Esc::Bare => store(&mut raw, &mut written, b'\\')?,
            }
            continue;
        }
        if at_posix_level {
            bracket = bracket.step(&raw, at, b);
        }
        store(&mut raw, &mut written, b)?;
    }
    raw.truncate(written);
    Ok(raw)
}

/// Where `snarf_char_class` stands inside a bracket expression.
#[derive(Clone, Copy)]
pub enum BracketScan {
    /// Among ordinary members.
    Plain,
    /// Just past a `[`, which a `.`, `:` or `=` would make a sub-expression.
    Open,
    /// Inside a sub-expression, which this byte followed by `]` closes.
    Sub(u8),
    /// Just past the sub-expression's own character, so a `]` closes it.
    Closing(u8),
}

impl BracketScan {
    /// The state after `ch`, or None when `ch` is the `]` ending the bracket.
    pub fn after(self, ch: u8) -> Option<BracketScan> {
        Some(match (self, ch) {
            (BracketScan::Plain | BracketScan::Open, b']') => return None,
            (BracketScan::Open, b'.' | b':' | b'=') => BracketScan::Sub(ch),
            (BracketScan::Plain | BracketScan::Open, b'[') => BracketScan::Open,
            (BracketScan::Plain | BracketScan::Open, _) => BracketScan::Plain,
            (BracketScan::Sub(end), _) if ch == end => BracketScan::Closing(end),
            (BracketScan::Sub(end), _) => BracketScan::Sub(end),
            (BracketScan::Closing(_), b']') => BracketScan::Plain,
            (BracketScan::Closing(end), b'[') => BracketScan::Closing(end),
            (BracketScan::Closing(end), _) => BracketScan::Sub(end),
        })
    }
}

/// Where the escape decoder stands relative to a bracket expression, which
/// it tracks separately from `snarf_char_class`. Escapes are decoded only
/// `Out` of one.
#[derive(Clone, Copy, PartialEq)]
enum Bracket {
    Out,
    /// Inside a bracket, but not in a `[:`/`[.`/`[=` sub-expression.
    In,
    /// Inside a sub-expression opened with this byte.
    Sub(u8),
}

impl Bracket {
    /// The state after byte `b` of the pattern text, at index `at`. A `[`
    /// opens a bracket; inside one, `.`, `:` or `=` right after a `[` opens a
    /// sub-expression, and a `]` closes the bracket. A sub-expression closes
    /// at a `]` whose previous byte is its own character and whose byte
    /// before that is not -- so `[:a:]` closes at its `]`, but `[::]` does
    /// not, and stays open until a later `x:]` closes it, as in GNU sed.
    ///
    /// "Previous" is as GNU sees it, which is not always the text: GNU looks
    /// back in the buffer it is decoding into, where an index already written
    /// holds decoded output and a later one still holds the text
    /// (`raw`). That only shows once an escape has shortened the output, and
    /// it is observable -- with one byte of difference both looks land on
    /// the same byte, and no sub-expression can close.
    fn step(self, raw: &[u8], at: usize, b: u8) -> Self {
        let seen = |back: usize| {
            let j = at.checked_sub(back)?;
            raw.get(j).copied()
        };
        match self {
            Self::Out if b == b'[' => Self::In,
            Self::In if b == b']' => Self::Out,
            Self::In if matches!(b, b':' | b'.' | b'=') && seen(1) == Some(b'[') => Self::Sub(b),
            Self::Sub(own) if b == b']' && seen(1) == Some(own) && seen(2) != Some(own) => Self::In,
            state => state,
        }
    }
}

/// The same vocabulary for text that no other parser reads: `a`/`i`/`c` text and
/// the two halves of `y///`. Here an escape GNU does not know just loses its
/// backslash, as POSIX asks, and `y`'s operands are measured AFTER this runs.
pub fn normalize_buffer(mut raw: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    let mut written = 0;
    let mut i = 0usize;
    while let Some(b) = raw.get(i).copied() {
        i += 1;
        if b != b'\\' {
            store(&mut raw, &mut written, b)?;
            continue;
        }
        match escape_byte(&raw, &mut i)? {
            Esc::Byte(c) => store(&mut raw, &mut written, c)?,
            Esc::Other => {
                if let Some(c) = raw.get(i).copied() {
                    store(&mut raw, &mut written, c)?;
                    i += 1;
                }
            }
            Esc::Bare => {}
        }
    }
    raw.truncate(written);
    Ok(raw)
}

/// Read up to `max_digits` of a `\d`/`\o`/`\x` escape's operand, advancing `i`.
fn radix_escape(raw: &[u8], i: &mut usize, radix: u32, max_digits: usize) -> Option<u8> {
    let mut value: u32 = 0;
    let mut digits = 0usize;
    while digits < max_digits {
        let Some(d) = raw.get(*i).and_then(|c| char::from(*c).to_digit(radix)) else {
            break;
        };
        value = value * radix + d;
        *i += 1;
        digits += 1;
    }
    if digits == 0 {
        return None;
    }
    u8::try_from(value & 0xff).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn posix_uses_the_partially_rewritten_bracket_text() {
        let input = br"\n[[:x:]]\x41".to_vec();
        let start = input.as_ptr();
        let output = normalize_regex(input, true).unwrap();
        assert_eq!(output.as_ptr(), start);
        assert_eq!(output, b"\n[[:x:]]\\x41");
        assert_eq!(
            normalize_regex(br"[[:x:]]\x41".to_vec(), true).unwrap(),
            b"[[:x:]]A"
        );
    }
    /// The vocabulary is decoded before any parser reads the text, and the byte it
    /// leaves means different things to different readers — syntax to the regex
    /// compiler, a plain byte to a text buffer. One rule the two REALLY share is
    /// the bare backslash `\c` leaves behind, whose three outcomes (a rejected
    /// pattern, a kept backslash, a dropped one) no single value can show.
    #[test]
    fn the_escape_vocabulary_is_decoded_before_anything_else_reads_the_text() {
        let rx = |p: &[u8]| normalize_regex(p.to_vec(), false).unwrap();
        assert_eq!(rx(b"\\x41\\d066\\o103\\t"), b"ABC\t");
        assert_eq!(rx(b"[a\\x2dz]"), b"[a-z]"); // a decoded dash RANGES
        assert_eq!(rx(b"\\x5cw"), b"\\w"); // ... and a decoded backslash escapes
        assert_eq!(rx(b"\\\\n"), b"\\\\n"); // while an ESCAPED one just stands
        assert_eq!(rx(b"\\w\\1\\e"), b"\\w\\1\\e"); // none of these are GNU's
        assert_eq!(rx(b"[\\x]"), b"[x]"); // ... but a digitless `\x` IS, and sheds it
        assert_eq!(rx(b"\\c\\\\"), b"\x1c");
        assert_eq!(rx(b"\\c"), b"\\"); // bare: `Trailing backslash` from the compiler
        assert!(normalize_regex(b"\\c\\q".to_vec(), false).is_err());

        let buf = |p: &[u8]| normalize_buffer(p.to_vec()).unwrap();
        assert_eq!(buf(b"\\c"), b""); // ... which a text drops instead
        assert_eq!(buf(b"A\\"), b"A");
        assert_eq!(buf(b"\\x5cx41"), b"\\x41"); // a decoded byte is not read again
        assert_eq!(buf(b"\\\\x41"), b"\\x41");
        assert_eq!(buf(b"A\\qB\\e"), b"AqBe"); // an unknown escape sheds its backslash
                                               // A text ending in an unpaired backslash never reaches the decoder at all
                                               // (`parse_text` returns it raw), which is why this shape is an error here.
        assert!(normalize_buffer(b"X\\c\\".to_vec()).is_err());
    }
}
