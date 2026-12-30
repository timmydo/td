//! The shell and the static printf command share conversions and byte escapes.
use crate::allocation::{self, Reservations};
use td_std::prelude::*;

/// One escape after a backslash, as `echo -e`, `printf %b` and printf's
/// format string all decode it; `i` is just past the backslash. `\x` takes
/// one or two hex digits; otherwise up to three octal digits are taken,
/// with no leading `0` needed, while the value still fits a byte, so the
/// digit that would overflow stays text (`\400` is a space, then `0`).
/// With no digit, one of the letters below names a byte, `\e` included.
/// Anything else, and `\x` with no hex digit after it, is a literal
/// backslash, and the next character is read again as text. Returns the
/// byte and the index to resume at.
fn echo_escape(chars: &[char], i: usize) -> (u8, usize) {
    let (radix, most, first) = if chars.get(i) == Some(&'x') {
        (16, 2, i + 1)
    } else {
        (8, 3, i)
    };
    let mut value = 0u32;
    let mut taken = 0usize;
    while taken < most {
        let Some(digit) = chars.get(first + taken).and_then(|c| c.to_digit(radix)) else {
            break;
        };
        let next = value * radix + digit;
        if next > u32::from(u8::MAX) {
            break;
        }
        value = next;
        taken += 1;
    }
    if taken > 0 {
        return (u8::try_from(value).unwrap_or(u8::MAX), first + taken);
    }
    if radix == 16 {
        return (b'\\', i);
    }
    let byte = match chars.get(i) {
        Some('a') => 0x07,
        Some('b') => 0x08,
        Some('e') => 0x1b,
        Some('f') => 0x0c,
        Some('n') => b'\n',
        Some('r') => b'\r',
        Some('t') => b'\t',
        Some('v') => 0x0b,
        Some('\\') => b'\\',
        _ => return (b'\\', i),
    };
    (byte, i + 1)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unsupported(u8),
    Invalid,
}

/// Decode the bytes following one backslash in an operand. Standalone
/// commands require a zero marker for octal. The shell also accepts \ddd.
pub fn escape(input: &mut &[u8], standalone: bool) -> Result<Option<u8>, Error> {
    let Some((&first, rest)) = input.split_first() else {
        return Ok(Some(b'\\'));
    };
    *input = rest;
    match first {
        b'c' => return Ok(None),
        b'E' if standalone => return Ok(Some(27)),
        b'1'..=b'7' if standalone => return Err(Error::Unsupported(first)),
        _ => {}
    }
    let mut digits = ['\0'; 3];
    let marker = first == b'0' && matches!(rest.first(), Some(b'0'..=b'7'));
    let mut slots = digits.iter_mut();
    if !marker {
        if let Some(slot) = slots.next() {
            *slot = char::from(first);
        }
    }
    for (slot, &byte) in slots.zip(rest) {
        *slot = char::from(byte);
    }
    let (byte, used) = echo_escape(&digits, 0);
    if used == 0 {
        return Err(if first == b'x' {
            Error::Invalid
        } else {
            Error::Unsupported(first)
        });
    }
    *input = rest
        .get(used - usize::from(!marker)..)
        .ok_or(Error::Invalid)?;
    Ok(Some(byte))
}

/// Return true when \c stops the remaining output.
pub fn process_escapes(
    admission: &dyn Reservations,
    mut raw: &[u8],
    out: &mut Vec<u8>,
    standalone: bool,
) -> Result<bool, allocation::Error> {
    allocation::reserve_vec(admission, out, raw.len())?;
    while let Some((&byte, rest)) = raw.split_first() {
        raw = rest;
        if byte != b'\\' {
            allocation::push_in(admission, out, byte)?;
            continue;
        }
        match escape(&mut raw, standalone) {
            Ok(None) => return Ok(true),
            Ok(Some(byte)) => allocation::push_in(admission, out, byte)?,
            Err(Error::Unsupported(byte)) => {
                allocation::extend_from_slice_in(admission, out, &[b'\\', byte])?
            }
            Err(Error::Invalid) => allocation::extend_from_slice_in(admission, out, br"\x")?,
        }
    }
    Ok(false)
}

const MAX_FIELD: usize = 65535;

/// Append the unsigned magnitude. The exponent and fixed forms share
/// the same rounded decimal digits for %g.
fn float_in(
    a: &dyn Reservations,
    out: &mut String,
    scratch: &mut String,
    value: f64,
    conv: char,
    precision: usize,
    hash: bool,
) -> Result<(), allocation::Error> {
    let start = out.len();
    let prec = precision.min(MAX_FIELD);
    let upper = conv.is_ascii_uppercase();
    let mag = value.abs();
    let result = (|| {
        if mag.is_nan() {
            return allocation::push_str_in(a, out, if upper { "NAN" } else { "nan" });
        }
        if mag.is_infinite() {
            return allocation::push_str_in(a, out, if upper { "INF" } else { "inf" });
        }
        let general = matches!(conv, 'g' | 'G');
        if !general && !matches!(conv, 'e' | 'E') {
            allocation::write_fmt_in(a, out, format_args!("{:.*}", prec, mag))
                .map_err(|_| allocation::Error)?;
            if hash && prec == 0 {
                allocation::push_str_in(a, out, ".")?;
            }
            return Ok(());
        }
        let p = prec.max(1);
        let frac = if general { p - 1 } else { prec };
        scratch.clear();
        allocation::write_fmt_in(a, scratch, format_args!("{:.*e}", frac, mag))
            .map_err(|_| allocation::Error)?;
        let (mantissa, exponent) = scratch.split_once('e').ok_or(allocation::Error)?;
        let exp = exponent.parse::<i32>().map_err(|_| allocation::Error)?;
        let (first, rest) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        if !general || exp < -4 || exp >= p as i32 {
            allocation::push_str_in(a, out, first)?;
            let digits = if !general {
                rest
            } else if !hash {
                rest.trim_end_matches('0')
            } else {
                // glibc keeps zero fraction digits on a carry from fixed to exponential.
                let mut buf = [0; 32];
                let before = allocation::format_into(&mut buf, format_args!("{mag:e}"))
                    .map_err(|_| allocation::Error)?;
                let original = before
                    .split_once('e')
                    .and_then(|(_, n)| n.parse::<i32>().ok())
                    .ok_or(allocation::Error)?;
                if (-4..p as i32).contains(&original) {
                    ""
                } else {
                    rest
                }
            };
            if hash || !digits.is_empty() {
                allocation::push_str_in(a, out, ".")?;
            }
            let letter = if upper { 'E' } else { 'e' };
            allocation::write_fmt_in(a, out, format_args!("{digits}{letter}{exp:+03}"))
                .map_err(|_| allocation::Error)?;
        } else {
            if exp < 0 {
                allocation::push_str_in(a, out, "0.")?;
                for _ in 0..(-exp - 1) {
                    allocation::push_str_in(a, out, "0")?;
                }
                allocation::push_str_in(a, out, first)?;
                allocation::push_str_in(a, out, rest)?;
            } else {
                let (whole, fraction) = rest
                    .split_at_checked(exp as usize)
                    .ok_or(allocation::Error)?;
                allocation::push_str_in(a, out, first)?;
                allocation::push_str_in(a, out, whole)?;
                if hash || !fraction.is_empty() {
                    allocation::push_str_in(a, out, ".")?;
                }
                allocation::push_str_in(a, out, fraction)?;
            }
            if !hash {
                let field = out.get(start..).ok_or(allocation::Error)?;
                if field.contains('.') {
                    out.truncate(start + field.trim_end_matches('0').trim_end_matches('.').len());
                }
            }
        }
        Ok(())
    })();
    if result.is_err() {
        out.truncate(start);
    }
    result
}

#[cfg(test)]
mod output_tests {
    use super::*;
    #[test]
    fn rounded_magnitudes_restore_output_after_every_refusal() {
        for (v, c, p, hash, want) in [
            (999999.5, 'g', 6, true, "1.e+06"),
            (0.0001, 'g', 1, false, "0.0001"),
            (0.00001, 'G', 2, true, "1.0E-05"),
            (12.5, 'f', 0, true, "12."),
            (1.0, 'e', 3, false, "1.000e+00"),
            (100.0, 'g', 4, false, "100"),
        ] {
            let run = |a: &allocation::Alloc| {
                let mut out = String::from("!.");
                let r = float_in(a, &mut out, &mut String::new(), v, c, p, hash);
                if r.is_err() {
                    assert_eq!(out, "!.");
                } else {
                    assert_eq!(out, format!("!.{want}"));
                }
                r
            };
            assert!(matches!(
                (0..32).position(|n| run(&allocation::Alloc::new(n)).is_ok()),
                Some(1..)
            ));
            let a = allocation::Alloc::UNLIMITED;
            assert_eq!(run(&a), Ok(()));
        }
    }
}

type Render<T> = Result<T, allocation::Error>;
struct Pf<'a> {
    strict: bool,
    admission: &'a dyn Reservations,
    ai: usize,
    stop: bool,
    errors: &'a mut Vec<String>,
    body: Vec<u8>,
    float: String,
    digits: String,
}
impl Pf<'_> {
    fn note(&mut self, msg: core::fmt::Arguments<'_>) -> Render<()> {
        if self.strict {
            self.stop = true;
        }
        let text = allocation::format_in(self.admission, msg).map_err(|_| allocation::Error)?;
        allocation::push_in(self.admission, self.errors, text)
    }
}

/// Append output and diagnostics together. A bad directive keeps its
/// output prefix, while storage refusal restores both destinations.
type Arguments<'a, 'b> = &'a dyn Fn(usize) -> Option<&'b [u8]>;

pub fn render(
    a: &dyn Reservations,
    format: &[u8],
    args: Arguments<'_, '_>,
    out: &mut Vec<u8>,
    errors: &mut Vec<String>,
    strict: bool,
) -> Render<()> {
    let mut chars = Vec::new();
    for c in format.iter().copied().map(char::from) {
        allocation::push_in(a, &mut chars, c)?;
    }
    let before = (out.len(), errors.len());
    let mut st = Pf {
        strict,
        admission: a,
        ai: 0,
        stop: false,
        errors,
        body: Vec::new(),
        float: String::new(),
        digits: String::new(),
    };
    loop {
        let ai = st.ai;
        if let Err(e) = format_once(&chars, args, out, &mut st) {
            out.truncate(before.0);
            st.errors.truncate(before.1);
            return Err(e);
        }
        if st.stop || args(st.ai).is_none() || st.ai == ai {
            return Ok(());
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Flags {
    minus: bool,
    plus: bool,
    space: bool,
    hash: bool,
    zero: bool,
}

// Parsed field spec of one directive; `left` folds in a negative `*` width.
struct Spec {
    flags: Flags,
    width: usize,
    left: bool,
    prec: Option<i64>,
}

fn format_once(
    chars: &[char],
    args: Arguments<'_, '_>,
    out: &mut Vec<u8>,
    st: &mut Pf,
) -> Render<()> {
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        match c {
            '\\' => {
                // The format string handles `\c` itself, BEFORE the converter,
                // and abandons the whole run rather than just this cycle
                // (printf.c:391). It also has no `\0` marker, unlike `%b`.
                if !st.strict && chars.get(i + 1) == Some(&'c') {
                    st.stop = true;
                    return Ok(());
                }
                let (byte, next) = if st.strict && chars.get(i + 1) == Some(&'"') {
                    (b'"', i + 2)
                } else if st.strict && chars.get(i + 1) == Some(&'E') {
                    (27, i + 2)
                } else {
                    echo_escape(chars, i + 1)
                };
                if st.strict && chars.get(i + 1) == Some(&'x') && next == i + 1 {
                    st.note(format_args!("missing hexadecimal digit"))?;
                    st.stop = true;
                    return Ok(());
                }
                allocation::push_in(st.admission, out, byte)?;
                i = next;
            }
            '%' => {
                i = conversion(chars, i + 1, args, out, st)?;
                if st.stop {
                    return Ok(());
                }
            }
            other => {
                push_char(st.admission, out, other)?;
                i += 1;
            }
        }
    }
    Ok(())
}

fn conversion(
    chars: &[char],
    start: usize,
    args: Arguments<'_, '_>,
    out: &mut Vec<u8>,
    st: &mut Pf,
) -> Render<usize> {
    let mut i = start;
    if chars.get(i) == Some(&'%') {
        allocation::push_in(st.admission, out, b'%')?;
        return Ok(i + 1);
    }
    let mut flags = Flags::default();
    loop {
        match chars.get(i) {
            Some('-') => flags.minus = true,
            Some('+') => flags.plus = true,
            Some(' ') => flags.space = true,
            Some('#') => flags.hash = true,
            Some('0') => flags.zero = true,
            _ => break,
        }
        i += 1;
    }
    let mut left = flags.minus;
    // Width: a decimal literal, or `*` taken from an argument (a negative `*`
    // width means left-justify with its magnitude).
    let width: usize;
    if chars.get(i) == Some(&'*') {
        let w = take_int(args, st)?;
        if st.stop {
            return Ok(i);
        }
        if w < 0 {
            left = true;
            width = w.unsigned_abs() as usize;
        } else {
            width = w as usize;
        }
        i += 1;
    } else {
        let (w, ni) = read_dec(chars, i);
        width = w as usize;
        i = ni;
    }
    // Precision: `.` then a decimal (bare `.` is 0) or `*` (a negative `.*` is
    // taken as omitted).
    let mut prec: Option<i64> = None;
    if chars.get(i) == Some(&'.') {
        i += 1;
        if chars.get(i) == Some(&'*') {
            let p = take_int(args, st)?;
            if st.stop {
                return Ok(i);
            }
            prec = if p < 0 { None } else { Some(p) };
            i += 1;
        } else {
            let (p, ni) = read_dec(chars, i);
            prec = Some(p);
            i = ni;
        }
    }
    let conv = match chars.get(i) {
        Some(&c) => c,
        None => {
            if st.strict {
                st.note(format_args!("incomplete conversion"))?;
                st.stop = true;
                return Ok(i);
            }
            // Format ended mid-directive: emit the literal `%` and the modifiers
            // already consumed rather than swallowing them.
            allocation::push_in(st.admission, out, b'%')?;
            for &c in chars.get(start..i).unwrap_or(&[]) {
                push_char(st.admission, out, c)?;
            }
            return Ok(i);
        }
    };
    i += 1;
    if st.strict
        && (width > 1_048_576
            || (!matches!(conv, 's' | 'c' | 'b') && prec.is_some_and(|p| p > MAX_FIELD as i64)))
    {
        st.note(format_args!("field too large"))?;
        st.stop = true;
        return Ok(i);
    }
    let width = if st.strict {
        width
    } else {
        width.min(MAX_FIELD)
    };
    let prec = if st.strict {
        prec
    } else {
        prec.map(|p| p.min(MAX_FIELD as i64))
    };
    let spec = Spec {
        flags,
        width,
        left,
        prec,
    };

    let operand = take_arg(args, &mut st.ai);
    let bytes = operand.unwrap_or_default();
    let raw = core::str::from_utf8(bytes).unwrap_or("\u{fffd}");
    let a = st.admission;
    let precision = spec.prec.and_then(|n| usize::try_from(n).ok());
    let limited = |bytes: &[u8]| precision.unwrap_or(bytes.len()).min(bytes.len());
    match conv {
        's' | 'c' | 'b' => {
            let bytes: &[u8] = match conv {
                'c' => bytes.get(..1).unwrap_or(b"\0"),
                'b' => {
                    st.body.clear();
                    st.stop = process_escapes(a, bytes, &mut st.body, st.strict)?;
                    &st.body
                }
                _ => bytes,
            };
            let body = if conv == 'c' {
                bytes
            } else {
                bytes.get(..limited(bytes)).unwrap_or(bytes)
            };
            spec.write(a, out, b"", body, 0, false)?;
        }
        'd' | 'i' | 'u' | 'x' | 'X' | 'o' => {
            let value = match operand {
                None => 0,
                Some(_) => match parse_int_arg(bytes).filter(|v| range_ok(*v, conv)) {
                    Some(n) => n,
                    None => {
                        st.note(format_args!("{raw}: expected a numeric value"))?;
                        0
                    }
                },
            };
            if st.stop {
                return Ok(i);
            }
            let mut buf = [0; 48];
            let unsigned = as_u64(value);
            let mut digits = match conv {
                'd' | 'i' => {
                    allocation::format_into(&mut buf, format_args!("{}", value.unsigned_abs()))
                }
                'o' => allocation::format_into(&mut buf, format_args!("{unsigned:o}")),
                'x' => allocation::format_into(&mut buf, format_args!("{unsigned:x}")),
                'X' => allocation::format_into(&mut buf, format_args!("{unsigned:X}")),
                _ => allocation::format_into(&mut buf, format_args!("{unsigned}")),
            }
            .map_err(|_| allocation::Error)?;
            if value == 0 && precision == Some(0) {
                digits = "";
            }
            let mut zeroes = precision.unwrap_or(0).saturating_sub(digits.len());
            let prefix: &[u8] = match conv {
                'd' | 'i' => spec.sign(value < 0),
                'x' if flags.hash && value != 0 => b"0x",
                'X' if flags.hash && value != 0 => b"0X",
                'o' if flags.hash && !digits.starts_with('0') => {
                    zeroes = zeroes.max(1);
                    b""
                }
                _ => b"",
            };
            spec.write(
                a,
                out,
                prefix,
                digits.as_bytes(),
                zeroes,
                precision.is_none(),
            )?;
        }
        'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
            let num = match quote_char_code(bytes) {
                Some(value) if st.strict => Num {
                    value: value as f64,
                    consumed: raw.len(),
                    erange: false,
                },
                _ => strtod(raw),
            };
            if num.consumed < raw.len() {
                let why = if num.consumed == 0 {
                    "expected a numeric value"
                } else {
                    "not completely converted"
                };
                st.note(format_args!("{raw}: {why}"))?;
            } else if num.erange {
                st.note(format_args!("{raw}: Numerical result out of range"))?;
            }
            if st.stop {
                return Ok(i);
            }
            st.float.clear();
            float_in(
                a,
                &mut st.float,
                &mut st.digits,
                num.value,
                conv,
                precision.unwrap_or(6),
                flags.hash,
            )?;
            spec.write(
                a,
                out,
                spec.sign(num.value.is_sign_negative()),
                st.float.as_bytes(),
                0,
                num.value.is_finite(),
            )?;
        }
        _ => {
            st.note(format_args!("%{conv}: invalid directive"))?;
            st.stop = true;
        }
    }
    Ok(i)
}
impl Spec {
    fn sign(&self, negative: bool) -> &'static [u8] {
        if negative {
            b"-"
        } else if self.flags.plus {
            b"+"
        } else if self.flags.space {
            b" "
        } else {
            b""
        }
    }

    fn write(
        &self,
        a: &dyn Reservations,
        out: &mut Vec<u8>,
        prefix: &[u8],
        body: &[u8],
        zeroes: usize,
        numeric: bool,
    ) -> Render<()> {
        let padding = self
            .width
            .saturating_sub(prefix.len())
            .saturating_sub(body.len())
            .saturating_sub(zeroes);
        let zero = numeric && self.flags.zero && !self.left;
        if !self.left && !zero {
            repeat(a, out, b' ', padding)?;
        }
        allocation::extend_from_slice_in(a, out, prefix)?;
        repeat(a, out, b'0', if zero { padding + zeroes } else { zeroes })?;
        allocation::extend_from_slice_in(a, out, body)?;
        if self.left {
            repeat(a, out, b' ', padding)?;
        }
        Ok(())
    }
}
fn repeat(a: &dyn Reservations, out: &mut Vec<u8>, byte: u8, n: usize) -> Render<()> {
    let len = out.len().checked_add(n).ok_or(allocation::Error)?;
    allocation::resize_in(a, out, len, byte)
}
fn push_char(a: &dyn Reservations, out: &mut Vec<u8>, c: char) -> Render<()> {
    allocation::push_in(a, out, c as u8)
}

fn take_arg<'a>(args: Arguments<'_, 'a>, ai: &mut usize) -> Option<&'a [u8]> {
    let a = args(*ai);
    if a.is_some() {
        *ai += 1;
    }
    a
}

fn take_int(args: Arguments<'_, '_>, st: &mut Pf) -> Render<i64> {
    Ok(match take_arg(args, &mut st.ai) {
        None => 0,
        Some(bytes) => {
            let raw = core::str::from_utf8(bytes).unwrap_or("\u{fffd}");
            match parse_int_arg(bytes) {
                Some(v) if v >= i64::MIN as i128 && v <= i64::MAX as i128 => v as i64,
                _ => {
                    st.note(format_args!("{raw}: expected a numeric value"))?;

                    0
                }
            }
        }
    })
}

fn read_dec(chars: &[char], start: usize) -> (i64, usize) {
    let mut v: i64 = 0;
    let mut j = start;
    while let Some(&c) = chars.get(j) {
        if c.is_ascii_digit() {
            v = v
                .saturating_mul(10)
                .saturating_add((c as i64) - ('0' as i64));
            j += 1;
        } else {
            break;
        }
    }
    (v, j)
}

#[cfg(test)]
mod format_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    fn render(
        a: &dyn Reservations,
        format: &str,
        args: &[String],
        out: &mut Vec<u8>,
        errors: &mut Vec<String>,
    ) -> Render<()> {
        super::render(
            a,
            format.as_bytes(),
            &|i| args.get(i).map(String::as_bytes),
            out,
            errors,
            false,
        )
    }
    #[test]
    fn octal_prefix_counts_toward_zero_padding() {
        let a = allocation::Alloc::UNLIMITED;
        let mut out = Vec::new();
        render(
            &a,
            "%#05o|%#05.3o|%#.0o",
            &["8", "8", "0"].map(String::from),
            &mut out,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(out, b"00010|  010|0");
    }

    #[test]
    fn render_preserves_both_prefixes_on_every_refusal() {
        let args = ["7", "15", "bad", "x\\n", "0.00001"].map(String::from);
        let run = |a: &allocation::Alloc| {
            let mut out = vec![b'!'];
            let mut errors = vec![String::from("prior")];
            let r = render(a, "%#*x:%d:%b:%.2g:%q", &args, &mut out, &mut errors);
            if r.is_err() {
                assert_eq!(out, b"!");
                assert_eq!(errors, ["prior"]);
            } else {
                assert_eq!(out, b"!    0xf:0:x\n:1e-05:");
                assert_eq!(
                    errors,
                    [
                        "prior",
                        "bad: expected a numeric value",
                        "%q: invalid directive"
                    ]
                );
            }
            r
        };
        assert!(matches!(
            (0..128).position(|n| run(&allocation::Alloc::new(n)).is_ok()),
            Some(1..)
        ));
        let a = allocation::Alloc::UNLIMITED;
        assert_eq!(run(&a), Ok(()));
    }
}
// The result of C's `strtod` — the conversion dash's `getdouble` and busybox-ash's
// float path both delegate to: the value, how many bytes it consumed (0 == no
// conversion at all), and whether it over/underflowed (C's ERANGE).
pub struct Num {
    pub value: f64,
    pub consumed: usize,
    pub erange: bool,
}

// C `strtod`: optional whitespace and sign, then an `inf`/`nan` spelling, a C99
// hex float, or a decimal float. Stops at the first byte that cannot extend the
// number, so `"1 "` converts 1.0 AND reports a tail (dash's status 1).
pub fn strtod(s: &str) -> Num {
    let none = Num {
        value: 0.0,
        consumed: 0,
        erange: false,
    };
    let b = s.as_bytes();
    let mut i = 0usize;
    while matches!(b.get(i), Some(&c) if c == b' ' || (0x09..=0x0d).contains(&c)) {
        i += 1;
    }
    let neg = match b.get(i) {
        Some(&b'-') => {
            i += 1;
            true
        }
        Some(&b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let Some((mag, end, erange)) = parse_inf_nan(b, i)
        .or_else(|| parse_hex_float(b, i))
        .or_else(|| parse_dec_float(b, i))
    else {
        return none;
    };
    Num {
        value: if neg { -mag } else { mag },
        consumed: end,
        erange,
    }
}

// `inf`/`infinity`/`nan`/`nan(chars)`, case-insensitive. A longer word that only
// starts with one of them keeps just the prefix ("infinit" converts "inf").
fn parse_inf_nan(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
    if word_at(b, i, b"infinity") {
        return Some((f64::INFINITY, i + 8, false));
    }
    if word_at(b, i, b"inf") {
        return Some((f64::INFINITY, i + 3, false));
    }
    if !word_at(b, i, b"nan") {
        return None;
    }
    let mut j = i + 3;
    if b.get(j) == Some(&b'(') {
        let mut k = j + 1;
        while matches!(b.get(k), Some(&c) if c.is_ascii_alphanumeric() || c == b'_') {
            k += 1;
        }
        if b.get(k) == Some(&b')') {
            j = k + 1;
        }
    }
    Some((f64::NAN, j, false))
}

fn word_at(b: &[u8], i: usize, word: &[u8]) -> bool {
    word.iter()
        .enumerate()
        .all(|(k, w)| b.get(i + k).is_some_and(|c| c.eq_ignore_ascii_case(w)))
}

// C99 hex float `0x<hex digits>[.<hex digits>][p[±]<decimal digits>]`. Without a
// hex digit the `0x` is not a prefix at all, so `"0x"` falls through to the
// decimal parse and converts just the `0` (as glibc does).
fn parse_hex_float(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
    if b.get(i) != Some(&b'0') || !matches!(b.get(i + 1), Some(&c) if c == b'x' || c == b'X') {
        return None;
    }
    let mut j = i + 2;
    let mut mant: u128 = 0;
    let mut dropped: i64 = 0; // significand digits past what `mant` can hold
    let mut nfrac: i64 = 0;
    let mut sticky = false;
    let mut any = false;
    let mut after_point = false;
    while let Some(&c) = b.get(j) {
        let d = match c {
            b'.' if !after_point => {
                after_point = true;
                j += 1;
                continue;
            }
            _ => match digit_val(c as char) {
                Some(d) if d < 16 => d,
                _ => break,
            },
        };
        any = true;
        if after_point {
            nfrac += 1;
        }
        // Absorb while there is room; beyond it only the fact that a dropped
        // digit was non-zero matters (the sticky bit for rounding).
        if mant < (1u128 << 124) {
            mant = (mant << 4) | d as u128;
        } else {
            if d != 0 {
                sticky = true;
            }
            dropped += 1;
        }
        j += 1;
    }
    if !any {
        return None;
    }
    let mut pexp: i64 = 0;
    if matches!(b.get(j), Some(&c) if c == b'p' || c == b'P') {
        let mut k = j + 1;
        let eneg = match b.get(k) {
            Some(&b'-') => {
                k += 1;
                true
            }
            Some(&b'+') => {
                k += 1;
                false
            }
            _ => false,
        };
        let mut digits = 0usize;
        let mut v: i64 = 0;
        while let Some(&c) = b.get(k) {
            if !c.is_ascii_digit() {
                break;
            }
            v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
            digits += 1;
            k += 1;
        }
        // A `p` with no digits is not part of the number (glibc leaves it).
        if digits > 0 {
            pexp = if eneg { -v } else { v };
            j = k;
        }
    }
    let e = dropped
        .saturating_sub(nfrac)
        .saturating_mul(4)
        .saturating_add(pexp);
    let (mag, erange) = scale_pow2(mant, e, sticky);
    Some((mag, j, erange))
}

// Round `mant * 2^e` (with `sticky` recording significand bits already dropped)
// to the nearest f64, ties to even, and report C's ERANGE.
fn scale_pow2(mant: u128, e: i64, sticky: bool) -> (f64, bool) {
    if mant == 0 {
        return (0.0, false);
    }
    let mut m = mant;
    let mut lost = sticky;
    // Beyond this the result can only overflow or underflow, and the clamp keeps
    // every shift below in range.
    let mut exp = e.clamp(-(1 << 20), 1 << 20);
    let mut bits = 128 - i64::from(m.leading_zeros());
    // Reduce to 64 significant bits first so the rounding shift stays small.
    if bits > 64 {
        let sh = bits - 64;
        if m & ((1u128 << sh) - 1) != 0 {
            lost = true;
        }
        m >>= sh;
        exp += sh;
        bits = 64;
    }
    // Underflow is judged on the value rounded to a 53-bit significand with an
    // UNBOUNDED exponent, not on the exact value: IEEE leaves the choice open and
    // glibc detects tininess after rounding. So `0x0.fffffffffffffcp-1022` is in
    // range (it rounds up to 2^-1022) while `0x1.fffffffffffffp-1023` is not,
    // even though both land on the smallest normal.
    let (tm, texp, _) = round_shift(m, exp, lost, bits - 53);
    let tiny = texp + (128 - i64::from(tm.leading_zeros())) - 1 < -1022;
    // Discard down to a 53-bit significand, or further once the subnormal floor
    // (a quantum of 2^-1074) is the binding constraint.
    let drop = (bits - 53).max(-1074 - exp);
    let (m, exp, lost) = round_shift(m, exp, lost, drop);
    if m == 0 {
        return (0.0, true); // rounded away below the quantum
    }
    let bits = 128 - i64::from(m.leading_zeros());
    let msb = exp + bits - 1; // value == 1.f * 2^msb
    if msb > 1023 {
        return (f64::INFINITY, true);
    }
    let raw = if msb < -1022 {
        // Subnormal: `drop` left the quantum at 2^-1074, so rescaling `m` to it
        // gives the IEEE encoding directly (`msb < -1022` keeps it under 2^52).
        ((m << (exp + 1074).clamp(0, 52)) & ((1u128 << 52) - 1)) as u64
    } else {
        let shift = 53 - bits;
        let m53 = if shift >= 0 {
            m << shift
        } else {
            m >> shift.unsigned_abs()
        };
        (((msb + 1023) as u64) << 52) | ((m53 as u64) & ((1u64 << 52) - 1))
    };
    (f64::from_bits(raw), tiny && lost)
}

// Shift `m` right by `d` bits, rounding to nearest with ties to even. `lost`
// carries the sticky bit of everything already dropped in, and back out.
fn round_shift(m: u128, exp: i64, lost: bool, d: i64) -> (u128, i64, bool) {
    if d <= 0 {
        return (m, exp, lost);
    }
    if d >= 128 {
        // Even the rounding bit sits below the target quantum.
        return (0, exp + d, true);
    }
    let rem = m & ((1u128 << d) - 1);
    let half = 1u128 << (d - 1);
    let mut q = m >> d;
    if rem > half || (rem == half && (lost || q & 1 == 1)) {
        q += 1;
    }
    (q, exp + d, lost || rem != 0)
}

// A decimal float: digits with an optional point and an optional `e` exponent.
// The scanned prefix is handed to Rust's parser, which is correctly rounded and
// accepts exactly these forms.
fn parse_dec_float(b: &[u8], i: usize) -> Option<(f64, usize, bool)> {
    let mut j = i;
    let mut digits = 0usize;
    let mut nonzero = false;
    let mut after_point = false;
    while let Some(&c) = b.get(j) {
        if c == b'.' && !after_point {
            after_point = true;
        } else if c.is_ascii_digit() {
            digits += 1;
            nonzero |= c != b'0';
        } else {
            break;
        }
        j += 1;
    }
    if digits == 0 {
        return None;
    }
    if matches!(b.get(j), Some(&c) if c == b'e' || c == b'E') {
        let mut k = j + 1;
        if matches!(b.get(k), Some(&c) if c == b'-' || c == b'+') {
            k += 1;
        }
        let mut n = 0usize;
        while matches!(b.get(k), Some(&c) if c.is_ascii_digit()) {
            k += 1;
            n += 1;
        }
        // An `e` with no digits is not part of the number.
        if n > 0 {
            j = k;
        }
    }
    let text = core::str::from_utf8(b.get(i..j)?).ok()?;
    let mag = text.parse::<f64>().ok()?;
    // C's ERANGE. Rust's parser reports neither inexactness nor tininess, so a
    // subnormal result stands in for both. That differs from glibc only for
    // operands no one can write by hand: an EXACT subnormal (needs >=751
    // significant digits, e.g. 5^1074 e-1074, which glibc leaves in range), and
    // the one-2^-1075-wide window below 2^-1022 that rounds up to it (glibc
    // reports those out of range). The hex path decides both exactly.
    let erange = mag.is_infinite() || (nonzero && (mag == 0.0 || mag < f64::MIN_POSITIVE));
    Some((mag, j, erange))
}

// The `'c`/`"c` printf char-code form: a leading `'` or `"` makes the value the
// first BYTE after the quote (0 if nothing follows).
fn quote_char_code(bytes: &[u8]) -> Option<i128> {
    match bytes.first() {
        Some(&f) if f == b'\'' || f == b'"' => Some(bytes.get(1).map(|&b| b as i128).unwrap_or(0)),
        _ => None,
    }
}

// Parse a printf integer argument the way ash does: the `'c`/`"c` char-code
// form (first BYTE after the quote); otherwise leading whitespace is skipped,
// a C base-0 integer is read (0x hex, 0 octal, else decimal), and ANY trailing
// character (a stray digit-looking char OR trailing space) makes it invalid.
// `None` signals an error (the caller uses 0 and sets exit status 1).
pub fn parse_int_arg(s: impl AsRef<[u8]>) -> Option<i128> {
    let bytes = s.as_ref();
    if let Some(cc) = quote_char_code(bytes) {
        return Some(cc);
    }
    let mut tb = bytes;
    while let Some((b' ' | b'\t', rest)) = tb.split_first() {
        tb = rest;
    }
    let mut idx = 0usize;
    let mut neg = false;
    match tb.get(idx) {
        Some(b'+') => idx += 1,
        Some(b'-') => {
            neg = true;
            idx += 1;
        }
        _ => {}
    }
    let (base, start) = detect_base(tb, idx);
    let mut val: i128 = 0;
    let mut any = false;
    let mut j = start;
    while let Some(&c) = tb.get(j) {
        match digit_val(c as char) {
            Some(d) if (d as u32) < base => {
                val = val.checked_mul(base as i128)?.checked_add(d as i128)?;
                any = true;
                j += 1;
            }
            _ => break,
        }
    }
    if !any || j != tb.len() {
        return None;
    }
    Some(if neg { -val } else { val })
}

fn detect_base(tb: &[u8], idx: usize) -> (u32, usize) {
    if tb.get(idx) == Some(&b'0') {
        match tb.get(idx + 1) {
            Some(b'x') | Some(b'X') => (16, idx + 2),
            _ => (8, idx), // the leading 0 is itself an octal digit ("0" == 0)
        }
    } else {
        (10, idx)
    }
}

fn digit_val(c: char) -> Option<u8> {
    match c {
        '0'..='9' => Some(c as u8 - b'0'),
        'a'..='f' => Some(c as u8 - b'a' + 10),
        'A'..='F' => Some(c as u8 - b'A' + 10),
        _ => None,
    }
}

// Reinterpret a value known to be in [i64::MIN, u64::MAX] as u64: negatives wrap
// via two's complement (ash prints `%u` of -42 as 18446744073709551574).
pub fn as_u64(v: i128) -> u64 {
    if v < 0 {
        (v as i64) as u64
    } else {
        v as u64
    }
}

pub fn range_ok(v: i128, conv: char) -> bool {
    match conv {
        'd' | 'i' => v >= i64::MIN as i128 && v <= i64::MAX as i128,
        _ => v >= i64::MIN as i128 && v <= u64::MAX as i128,
    }
}

#[cfg(test)]
mod number_tests {
    use super::*;
    #[test]
    fn integer_grammar_requires_every_byte() {
        for (raw, want) in [
            ("0", 0),
            (" -010", -8),
            ("+0Xff", 255),
            ("'é", 195),
            ("18446744073709551615", u64::MAX as i128),
        ] {
            assert_eq!(parse_int_arg(raw), Some(want));
        }
        for raw in ["", "-", "0x", "0Xg", "09", "42 ", "0xé", "٣"] {
            assert_eq!(parse_int_arg(raw), None);
        }
        assert!(!range_ok(u64::MAX as i128, 'd'));
        assert!(range_ok(u64::MAX as i128, 'u'));
        assert_eq!(as_u64(-1), u64::MAX);
    }

    #[test]
    fn floats_keep_the_converted_prefix_and_range_flag() {
        let value = strtod(" -0x1.8p1tail");
        assert_eq!(
            (value.value, value.consumed, value.erange),
            (-3.0, 9, false)
        );
        assert_eq!(strtod("0x1p-1074").value.to_bits(), 1);
        assert!(strtod("0x1p-1075").erange);
        assert!(strtod("1e999").erange);
        assert_eq!(strtod("12e+").consumed, 2);
        assert_eq!(strtod("  +").consumed, 0);
    }
}
