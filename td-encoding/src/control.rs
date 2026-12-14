//! Wire grammar of td's tab-separated driving protocol.

pub mod actions;
mod buffer;
pub mod driven;
mod refusal;
pub mod replay;
mod reply;
pub mod worker;
pub use buffer::{append_frame, append_unhex, frame_into, frame_parts, Decoder, OwnedFrame};
pub use refusal::{envelope_as, respond_into, Parse, Refusal};
pub use reply::{append_display_ok, append_ok, ok_into, Reply};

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

const CODE_BYTES: usize = 32;
/// Version, decimal u64, status, separators, code and its hex diagnostic.
pub const MAX_REFUSAL: usize = b"1\t\terror\t\t".len() + 20 + CODE_BYTES * 3;

/// One to 32 bytes of lowercase ASCII letters, digits and hyphens.
pub fn valid_code(code: &str) -> bool {
    (1..=CODE_BYTES).contains(&code.len())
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

/// Encoded length of a field required to fit the frame ceiling.
pub fn hex_len(bytes: usize) -> Result<usize> {
    let len = HexField::encoded_len(bytes)?;
    if len > MAX_FRAME {
        return Err(Error::Limit);
    }
    Ok(len)
}

/// Encode one field. Refusal leaves the caller's storage untouched.
pub fn hex_into<'a>(bytes: &[u8], out: &'a mut [u8]) -> Result<&'a str> {
    let field = out.get_mut(..hex_len(bytes.len())?).ok_or(Error::Limit)?;
    if bytes.is_empty() {
        field.fill(b'-');
    } else {
        crate::hex_into(bytes, field).ok_or(Error::Limit)?;
    }
    core::str::from_utf8(field).map_err(|_| Error::Protocol)
}

/// Validate before reserving storage for an owned byte field.
pub fn unhex_len(value: &str) -> Result<usize> {
    let mut bytes = crate::encoding::decoded_hex(hex_field(value)?).ok_or(Error::Protocol)?;
    let len = bytes.len();
    if !bytes.all(|byte| byte.is_some()) {
        return Err(Error::Protocol);
    }
    Ok(len)
}

/// Borrow the bytes of one hex field in caller storage. A field outside the
/// wire grammar or larger than the supplied buffer is a protocol error.
/// After an invalid digit, storage may contain a decoded prefix.
pub fn unhex_into<'a>(value: &str, out: &'a mut [u8]) -> Result<&'a [u8]> {
    let len = crate::from_hex_into(hex_field(value)?.as_bytes(), out).ok_or(Error::Protocol)?;
    out.get(..len).ok_or(Error::Protocol)
}

/// Normalize the empty marker and enforce the field bound. The byte
/// decoder still checks parity and every digit.
pub fn hex_field(value: &str) -> Result<&str> {
    match value {
        "-" => Ok(""),
        "" => Err(Error::Protocol),
        _ if value.len() > MAX_FRAME => Err(Error::Protocol),
        _ => Ok(value),
    }
}

/// Complete success line in bytes. Framing checks the transport ceiling.
pub fn success_len(id: u64, body_bytes: usize) -> Result<usize> {
    let digits = id.checked_ilog10().unwrap_or(0) as usize + 1;
    body_bytes
        .checked_add(b"1\t\tok\t".len() + digits)
        .ok_or(Error::Limit)
}

/// Render the body directly after the success prefix.
pub struct Success<B> {
    pub id: u64,
    pub body: B,
}

impl<B: core::fmt::Display> core::fmt::Display for Success<B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "1\t{}\tok\t{}", self.id, self.body)
    }
}

impl<B: core::fmt::Display> Success<B> {
    /// Count bytes while saving the line to scratch. If the returned size
    /// exceeds scratch, discard its contents and render the same body into
    /// larger storage. The body must be repeatable and own its own costs.
    pub fn measure(&self, scratch: &mut [u8]) -> Result<usize> {
        struct Measure<'a> {
            scratch: &'a mut [u8],
            bytes: Option<usize>,
        }
        impl core::fmt::Write for Measure<'_> {
            fn write_str(&mut self, value: &str) -> core::fmt::Result {
                let start = self.bytes.ok_or(core::fmt::Error)?;
                self.bytes = start.checked_add(value.len());
                let end = self.bytes.ok_or(core::fmt::Error)?;
                if let Some(slot) = self.scratch.get_mut(start..end) {
                    slot.copy_from_slice(value.as_bytes());
                }
                Ok(())
            }
        }
        let mut measure = Measure {
            scratch,
            bytes: Some(0),
        };
        core::fmt::write(&mut measure, format_args!("{self}")).map_err(|_| Error::Limit)?;
        measure.bytes.ok_or(Error::Limit)
    }
}

/// The version and status fields plus two decimal u64s.
pub const MAX_PENDING: usize = b"1\t\tpending\t".len() + 2 * 20;

/// Acknowledge admission of a job, before its result is known.
pub struct Pending {
    pub id: u64,
    pub job: u64,
}

impl core::fmt::Display for Pending {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "1\t{}\tpending\t{}", self.id, self.job)
    }
}

/// The line formatter also serves legacy callers whose codes are unchecked.
/// Enforce valid_code before relying on MAX_REFUSAL.
pub struct RefusalLine<'a> {
    pub id: u64,
    pub code: &'a str,
}

impl core::fmt::Display for RefusalLine<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "1\t{}\terror\t{}\t", self.id, self.code)?;
        HexField(self.code.as_bytes()).fmt(f)
    }
}

/// One formatted value in a tab-separated state report. Replace each
/// selected character with one space, including adjacent separators.
pub enum TextField<T> {
    Controls(T),
    TabsAndNewlines(T),
}

impl<T: core::fmt::Display> core::fmt::Display for TextField<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        use core::fmt;
        struct Filter<'a, 'b> {
            out: &'a mut fmt::Formatter<'b>,
            controls: bool,
        }
        impl fmt::Write for Filter<'_, '_> {
            fn write_str(&mut self, value: &str) -> fmt::Result {
                let controls = self.controls;
                let mut parts = value.split(|c: char| {
                    if controls {
                        c.is_control()
                    } else {
                        matches!(c, '\t' | '\n')
                    }
                });
                if let Some(first) = parts.next() {
                    self.out.write_str(first)?;
                }
                for part in parts {
                    self.out.write_str(" ")?;
                    self.out.write_str(part)?;
                }
                Ok(())
            }
        }
        let (value, controls) = match self {
            Self::Controls(value) => (value, true),
            Self::TabsAndNewlines(value) => (value, false),
        };
        fmt::write(&mut Filter { out: f, controls }, format_args!("{value}"))
    }
}

/// Format a byte field in fixed chunks, including the dash for empty input.
pub struct HexField<'a>(pub &'a [u8]);

impl HexField<'_> {
    const CHUNK: usize = 256;

    /// Bytes including the empty marker, before transport framing.
    pub fn encoded_len(bytes: usize) -> Result<usize> {
        bytes.checked_mul(2).map(|n| n.max(1)).ok_or(Error::Limit)
    }

    fn visit(&self, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
        if self.0.is_empty() {
            return emit("-");
        }
        let mut scratch = [0; Self::CHUNK * 2];
        for chunk in self.0.chunks(Self::CHUNK) {
            emit(hex_into(chunk, &mut scratch)?)?;
        }
        Ok(())
    }
}

impl core::fmt::Display for HexField<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.visit(&mut |s| f.write_str(s).map_err(|_| Error::Limit))
            .map_err(|_| core::fmt::Error)
    }
}

/// One borrowed value. The consumer owns the grammar of literal text.
#[derive(Debug)]
pub enum Field<'a> {
    Text(&'a str),
    Hex(&'a [u8]),
}

/// A fixed sequence of tab-separated fields. Framing checks the ceiling.
#[derive(Debug)]
pub struct Fields<'a, const N: usize>(pub [Field<'a>; N]);

impl<const N: usize> Fields<'_, N> {
    pub fn body_bytes(&self) -> Result<usize> {
        self.0.iter().try_fold(N.saturating_sub(1), |total, field| {
            let len = match field {
                Field::Text(text) => text.len(),
                Field::Hex(bytes) => HexField::encoded_len(bytes.len())?,
            };
            total.checked_add(len).ok_or(Error::Limit)
        })
    }

    /// Emit in order, stopping at the first refusal.
    pub fn visit(&self, mut emit: impl FnMut(&str) -> Result<()>) -> Result<()> {
        for (i, field) in self.0.iter().enumerate() {
            if i != 0 {
                emit("\t")?;
            }
            match field {
                Field::Text(text) => emit(text)?,
                Field::Hex(bytes) => HexField(bytes).visit(&mut emit)?,
            }
        }
        Ok(())
    }
}

impl<const N: usize> core::fmt::Display for Fields<'_, N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.visit(|s| f.write_str(s).map_err(|_| Error::Limit))
            .map_err(|_| core::fmt::Error)
    }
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

    #[test]
    fn byte_fields_spell_absence_and_a_literal_dash_differently() {
        let mut out = [b'!'; 3];
        assert_eq!(hex_into(b"", &mut out), Ok("-"));
        assert_eq!(out, *b"-!!");
        assert_eq!(hex_into(b"-", &mut out), Ok("2d"));
        assert_eq!(out, *b"2d!");
        assert_eq!(hex_into(b"ab", &mut out), Err(Error::Limit));
        assert_eq!(out, *b"2d!");
        assert_eq!(hex_into(b"", &mut []), Err(Error::Limit));
        assert_eq!(unhex_into("-", &mut out).unwrap(), b"");
        assert_eq!(unhex_into("2d", &mut out).unwrap(), b"-");
        for bad in ["", "2D", "--", "-0", "0"] {
            assert_eq!(unhex_into(bad, &mut out), Err(Error::Protocol));
        }
        assert_eq!(hex_len(usize::MAX), Err(Error::Limit));
        assert_eq!(hex_len(MAX_FRAME / 2), Ok(MAX_FRAME));
        assert_eq!(hex_len(MAX_FRAME / 2 + 1), Err(Error::Limit));
    }

    #[test]
    fn refusal_diagnostics_cover_empty_and_multichunk_legacy_codes() {
        for code in [
            "",
            "busy",
            &"x".repeat(33),
            &"猫".repeat(40),
            &"x".repeat(HexField::CHUNK + 1),
        ] {
            let diagnostic = if code.is_empty() {
                "-".into()
            } else {
                crate::hex(code.as_bytes())
            };
            assert_eq!(
                RefusalLine { id: 7, code }.to_string(),
                format!("1\t7\terror\t{code}\t{diagnostic}")
            );
        }
    }

    #[test]
    fn pending_line_covers_both_decimal_extremes() {
        let longest = Pending {
            id: u64::MAX,
            job: u64::MAX,
        }
        .to_string();
        assert_eq!(
            longest,
            "1\t18446744073709551615\tpending\t18446744073709551615"
        );
        assert_eq!(longest.len(), MAX_PENDING);
        assert_eq!(Pending { id: 0, job: 1 }.to_string(), "1\t0\tpending\t1");
    }

    #[test]
    fn validated_field_size_matches_fixed_decoding() {
        for value in ["-", "", "00", "ff", "0001", "01a", "0G", "22FF", "é", "2d"] {
            assert_eq!(
                unhex_len(value),
                unhex_into(value, &mut [0; 8]).map(<[u8]>::len)
            );
        }
        assert_eq!(unhex_len(&"a".repeat(MAX_FRAME)), Ok(MAX_FRAME / 2));
        assert_eq!(unhex_len(&"a".repeat(MAX_FRAME + 2)), Err(Error::Protocol));
    }

    #[test]
    fn success_size_matches_decimal_boundaries_and_counts_body_bytes() {
        let body = "ab\t猫";
        for id in [0, 1, 9, 10, 99, 100, u64::MAX] {
            let line = Success { id, body }.to_string();
            assert_eq!(success_len(id, body.len()), Ok(line.len()));
            let prefix = success_len(id, 0).unwrap();
            assert_eq!(success_len(id, usize::MAX - prefix), Ok(usize::MAX));
            assert_eq!(success_len(id, usize::MAX - prefix + 1), Err(Error::Limit));
        }
    }

    #[test]
    fn text_field_policies_preserve_nonseparators_across_writes() {
        use TextField::*;
        let parts = ("\t猫\n", "\r\u{85}🙂");
        let value = format_args!("{}\t{}\n", parts.0, parts.1);
        assert_eq!(Controls(value).to_string(), " 猫    🙂 ");
        assert_eq!(TabsAndNewlines(value).to_string(), " 猫  \r\u{85}🙂 ");
        assert_eq!(Controls("").to_string(), "");
        assert_eq!(Controls("\n\t").to_string(), "  ");
    }

    #[test]
    fn measuring_a_success_keeps_the_line_when_it_fits() {
        let line = Success {
            id: u64::MAX,
            body: "ab\t猫",
        };
        let expected = line.to_string();
        for room in 0..=expected.len() + 1 {
            let mut out = vec![b'!'; room];
            let count = line.measure(&mut out).unwrap();
            assert_eq!(count, expected.len());
            if let Some(bytes) = out.get(..count) {
                assert_eq!(bytes, expected.as_bytes());
            }
        }
        let bad = core::fmt::from_fn(|f| {
            f.write_str("partial")?;
            Err(core::fmt::Error)
        });
        assert_eq!(
            Success { id: 0, body: bad }.measure(&mut []),
            Err(Error::Limit)
        );
    }

    #[test]
    fn fields_count_every_separator_and_stop_on_refusal() {
        use Field::*;
        assert_eq!(Fields([]).body_bytes(), Ok(0));
        for size in [0, 1, 255, 256, 257, MAX_FRAME / 2 + 1] {
            let bytes = vec![0xab; size];
            let fields = Fields([Text(""), Hex(&bytes), Text("猫"), Hex(&[])]);
            let value = if size == 0 {
                "-".into()
            } else {
                "ab".repeat(size)
            };
            let expected = format!("\t{value}\t猫\t-");
            assert_eq!(fields.body_bytes(), Ok(expected.len()));
            assert_eq!(fields.to_string(), expected);
            let mut visits = 0;
            assert_eq!(
                fields.visit(|_| {
                    visits += 1;
                    if visits == 3 {
                        Err(Error::Limit)
                    } else {
                        Ok(())
                    }
                }),
                Err(Error::Limit)
            );
            assert_eq!(visits, 3);
        }
    }
}
