//! Wire grammar of td's tab-separated driving protocol.

pub const MAX_FRAME: usize = 1024 * 1024;

/// What the transport itself can refuse; a consumer's parser adds its own
/// codes behind `ErrorCode`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// A malformed frame, envelope or field.
    Protocol,
    /// A well-formed request or reply past a ceiling.
    Limit,
}

impl From<crate::frame::Error> for Error {
    fn from(error: crate::frame::Error) -> Self {
        match error {
            crate::frame::Error::Invalid => Self::Protocol,
            crate::frame::Error::Limit => Self::Limit,
        }
    }
}

impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::Protocol => "protocol",
            Self::Limit => "limit",
        }
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}

impl core::error::Error for Error {}

pub type Result<T> = core::result::Result<T, Error>;

/// An error a refusal line can carry: one stable code per variant, in the
/// grammar `valid_code` states, since the code stands unquoted in the
/// tab-separated line. A consumer pins its codes against it in its tests.
pub trait ErrorCode {
    fn code(&self) -> &'static str;
}

/// One to 32 bytes of lowercase ASCII letters, digits and hyphens.
pub fn valid_code(code: &str) -> bool {
    (1..=32).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl ErrorCode for Error {
    fn code(&self) -> &'static str {
        Error::code(*self)
    }
}

/// Digits only: no sign, space, exponent or overflow. Leading zeros pass.
pub fn decimal(text: &str) -> Result<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Protocol);
    }
    text.parse().map_err(|_| Error::Protocol)
}

pub fn size(text: &str) -> Result<usize> {
    usize::try_from(decimal(text)?).map_err(|_| Error::Protocol)
}

pub fn boolean(value: &str) -> Result<bool> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(Error::Protocol),
    }
}

/// Signed decimal with a symmetric magnitude bound. Leading zeros pass.
pub fn signed(value: &str, limit: i32) -> Result<i32> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let magnitude = i32::try_from(decimal(digits)?).map_err(|_| Error::Protocol)?;
    if magnitude > limit {
        return Err(Error::Protocol);
    }
    Ok(if digits.len() != value.len() {
        -magnitude
    } else {
        magnitude
    })
}

/// A validated request line: version one, the caller's ID, the verb and its
/// remaining fields, still unsplit past what the consumer takes.
pub struct Envelope<'a> {
    pub id: u64,
    pub name: &'a str,
    pub args: core::str::Split<'a, char>,
}

impl<'a> Envelope<'a> {
    /// Borrow the remaining fields in caller slots. An extra field is a
    /// protocol error and can leave an already parsed prefix in the slots.
    pub fn arguments_into<'s>(self, slots: &'s mut [&'a str]) -> Result<&'s [&'a str]> {
        let mut used = 0;
        for field in self.args {
            *slots.get_mut(used).ok_or(Error::Protocol)? = field;
            used += 1;
        }
        slots.get(..used).ok_or(Error::Protocol)
    }
}

/// Check the whole line before recovering the ID. A refusal before that
/// point carries ID zero. The verb and remaining fields belong to the caller.
pub fn envelope(input: &[u8]) -> core::result::Result<Envelope<'_>, (u64, Error)> {
    let mut id = 0;
    let result = (|| {
        if input.len() > MAX_FRAME {
            return Err(Error::Limit);
        }
        let input = core::str::from_utf8(input).map_err(|_| Error::Protocol)?;
        if !input.is_ascii() || input.bytes().any(|b| b < b' ' && b != b'\t' || b == 127) {
            return Err(Error::Protocol);
        }
        let mut args = input.split('\t');
        if args.next() != Some("1") {
            return Err(Error::Protocol);
        }
        id = decimal(args.next().ok_or(Error::Protocol)?)?;
        let name = args.next().ok_or(Error::Protocol)?;
        Ok((name, args))
    })();
    result
        .map(|(name, args)| Envelope { id, name, args })
        .map_err(|error| (id, error))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn scalar_grammar_checks_syntax_before_conversion() {
        assert_eq!(decimal("00018446744073709551615"), Ok(u64::MAX));
        for bad in [
            "",
            "+1",
            "-0",
            "1 ",
            " 1",
            "1e1",
            "18446744073709551616",
            "３",
        ] {
            assert_eq!(decimal(bad), Err(Error::Protocol));
        }
        assert_eq!(size(&usize::MAX.to_string()), Ok(usize::MAX));
        assert_eq!(boolean("0"), Ok(false));
        assert_eq!(boolean("1"), Ok(true));
        assert_eq!(boolean("01"), Err(Error::Protocol));
        assert!(valid_code(&"x".repeat(32)));
        assert!(!valid_code(&"x".repeat(33)));
    }

    #[test]
    fn signed_magnitudes_have_one_optional_minus_and_a_symmetric_bound() {
        for (text, value) in [("-0", 0), ("-002", -2), ("02", 2)] {
            assert_eq!(signed(text, 2), Ok(value));
        }
        for bad in ["-", "--1", "+1", "3", "-3", "-2147483648"] {
            assert_eq!(signed(bad, 2), Err(Error::Protocol));
        }
    }

    #[test]
    fn validate_the_whole_line_before_recovering_an_id() {
        for b in 0..=255 {
            let line = [b'1', b'\t', b'9', b'\t', b];
            if b == b'\t' || (32..127).contains(&b) {
                assert_eq!(envelope(&line).unwrap().id, 9);
            } else {
                assert_eq!(envelope(&line).err(), Some((0, Error::Protocol)));
            }
        }
        assert_eq!(envelope(b"1\t09").err(), Some((9, Error::Protocol)));
        assert_eq!(envelope(b"2\t09\tstate").err(), Some((0, Error::Protocol)));
        let mut bytes = vec![b'\t'; MAX_FRAME];
        bytes.get_mut(..4).unwrap().copy_from_slice(b"1\t9\t");
        let mut line = envelope(&bytes).unwrap();
        assert_eq!(line.name, "");
        assert_eq!(line.args.next(), Some(""));
        bytes.push(0xff);
        assert_eq!(envelope(&bytes).err(), Some((0, Error::Limit)));
    }

    #[test]
    fn arguments_borrow_only_the_used_slots_and_count_empty_fields() {
        let mut slots = ["unused"; 3];
        let line = envelope(b"1\t12\tv\tfirst\t").unwrap();
        assert_eq!(line.arguments_into(&mut slots).unwrap(), ["first", ""]);
        assert_eq!(slots.last(), Some(&"unused"));
        let line = envelope(b"1\t12\tv").unwrap();
        assert!(line.arguments_into(&mut []).unwrap().is_empty());
        let line = envelope(b"1\t12\tv\t").unwrap();
        assert_eq!(line.arguments_into(&mut []), Err(Error::Protocol));
        let line = envelope(b"1\t12\tv\t1\t2\t3\t4").unwrap();
        assert_eq!(line.arguments_into(&mut slots), Err(Error::Protocol));
    }
}
