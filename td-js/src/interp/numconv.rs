//! Numbers to strings and back: Number::toString in radix 10 (§6.1.6.1.20)
//! from `core`'s shortest round-trip digits, StringToNumber (§7.1.4.1.1)
//! through the lexer's correctly rounded decimal reader, and ToInt32 and
//! ToUint32 (§7.1.6, §7.1.7) exactly, with no platform library.

use crate::chars::{is_line_terminator, is_whitespace};
use crate::number::{decimal_bytes, power_of_two};
use crate::StrView;
use core::fmt::Write;

/// Room for the longest Number::toString: a sign, 17 digits, a point,
/// `e`, a sign and three exponent digits, or 21 integer digits, or `0.`
/// with five zeros and 17 digits.
pub(crate) const NUMBER_TEXT: usize = 32;

struct Buf {
    bytes: [u8; NUMBER_TEXT],
    len: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            *self.bytes.get_mut(self.len).ok_or(core::fmt::Error)? = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Writes Number::toString(x) into `out`, giving its length.
pub(crate) fn number_to_text(x: f64, out: &mut [u8; NUMBER_TEXT]) -> usize {
    let mut w = Writer { out, len: 0 };
    if x.is_nan() {
        w.str(b"NaN");
        return w.len;
    }
    if x == 0.0 {
        w.str(b"0");
        return w.len;
    }
    if x.is_infinite() {
        w.str(if x < 0.0 { b"-Infinity" } else { b"Infinity" });
        return w.len;
    }
    if x < 0.0 {
        w.str(b"-");
    }
    // The shortest digits that round-trip, and the exponent: d.ddde±n.
    let mut buf = Buf {
        bytes: [0; NUMBER_TEXT],
        len: 0,
    };
    if write!(buf, "{:e}", x.abs()).is_err() {
        w.str(b"NaN");
        return w.len;
    }
    let text = buf.bytes.get(..buf.len).unwrap_or(&[]);
    let e_at = text.iter().position(|&b| b == b'e').unwrap_or(text.len());
    let mantissa = text.get(..e_at).unwrap_or(&[]);
    let mut digits = [0u8; 20];
    let mut k = 0usize;
    for &b in mantissa {
        if b.is_ascii_digit() {
            if let Some(slot) = digits.get_mut(k) {
                *slot = b;
                k += 1;
            }
        }
    }
    let mut exp: i32 = 0;
    let mut negative = false;
    for &b in text.get(e_at + 1..).unwrap_or(&[]) {
        match b {
            b'-' => negative = true,
            b'0'..=b'9' => exp = exp * 10 + i32::from(b - b'0'),
            _ => {}
        }
    }
    if negative {
        exp = -exp;
    }
    let digits = digits.get(..k).unwrap_or(&[]);
    let k = k as i32;
    // n: the decimal point's place, value = 0.digits × 10^n.
    let n = exp + 1;
    if k <= n && n <= 21 {
        w.str(digits);
        for _ in 0..(n - k) {
            w.str(b"0");
        }
    } else if 0 < n && n <= 21 {
        let (int, frac) = digits.split_at_checked(n as usize).unwrap_or((digits, &[]));
        w.str(int);
        w.str(b".");
        w.str(frac);
    } else if -6 < n && n <= 0 {
        w.str(b"0.");
        for _ in 0..(-n) {
            w.str(b"0");
        }
        w.str(digits);
    } else {
        let (first, rest) = digits.split_at_checked(1).unwrap_or((digits, &[]));
        w.str(first);
        if !rest.is_empty() {
            w.str(b".");
            w.str(rest);
        }
        w.str(if n - 1 < 0 { b"e-" } else { b"e+" });
        let mut e = (n - 1).unsigned_abs();
        let mut rev = [0u8; 4];
        let mut c = 0usize;
        loop {
            if let Some(slot) = rev.get_mut(c) {
                *slot = b'0' + (e % 10) as u8;
            }
            c += 1;
            e /= 10;
            if e == 0 || c >= rev.len() {
                break;
            }
        }
        for i in (0..c).rev() {
            if let Some(&d) = rev.get(i) {
                w.str(&[d]);
            }
        }
    }
    w.len
}

struct Writer<'a> {
    out: &'a mut [u8; NUMBER_TEXT],
    len: usize,
}

impl Writer<'_> {
    fn str(&mut self, s: &[u8]) {
        for &b in s {
            if let Some(slot) = self.out.get_mut(self.len) {
                *slot = b;
                self.len += 1;
            }
        }
    }
}

pub(crate) fn is_str_whitespace(unit: u16) -> bool {
    char::from_u32(u32::from(unit)).is_some_and(|c| is_whitespace(c) || is_line_terminator(c))
}

/// StringToNumber (§7.1.4.1.1): NaN where the text is no
/// StringNumericLiteral.
pub(crate) fn string_to_number(view: StrView<'_>) -> f64 {
    let len = view.len();
    let units = view.units();
    let lead = units.clone().take_while(|&u| is_str_whitespace(u)).count();
    if lead == len {
        return 0.0;
    }
    let trail = {
        let mut n = 0usize;
        let mut i = len;
        while i > lead {
            let Some(u) = unit_at(view, i - 1) else { break };
            if !is_str_whitespace(u) {
                break;
            }
            n += 1;
            i -= 1;
        }
        n
    };
    let body = units.skip(lead).take(len - lead - trail);
    let n = len - lead - trail;
    // A non-decimal integer: 0x, 0o, 0b and digits, no sign.
    let first = body.clone().next();
    let second = body.clone().nth(1).map(|u| u | 0x20);
    if first == Some(u16::from(b'0')) && n > 2 {
        let radix = match second {
            Some(0x78) => Some((16, 4)),
            Some(0x6F) => Some((8, 3)),
            Some(0x62) => Some((2, 1)),
            _ => None,
        };
        if let Some((radix, bits)) = radix {
            let digits = body.clone().skip(2);
            if !digits.clone().all(|u| digit(u, radix).is_some()) {
                return f64::NAN;
            }
            return power_of_two(digits.filter_map(|u| digit(u, radix)), bits);
        }
    }
    let signed = matches!(first, Some(0x2D | 0x2B));
    let negative = first == Some(0x2D);
    let unsigned = body.clone().skip(usize::from(signed));
    let magnitude = if unsigned.clone().eq("Infinity".encode_utf16()) {
        f64::INFINITY
    } else if decimal_literal(unsigned.clone()) {
        decimal_bytes(unsigned.map(|u| u as u8)).unwrap_or(f64::NAN)
    } else {
        return f64::NAN;
    };
    if negative {
        -magnitude
    } else {
        magnitude
    }
}

pub(super) fn unit_at(view: StrView<'_>, i: usize) -> Option<u16> {
    match view {
        StrView::Latin1(b) => b.get(i).map(|&b| u16::from(b)),
        StrView::Utf16(u) => u.get(i).copied(),
    }
}

fn digit(unit: u16, radix: u32) -> Option<u32> {
    char::from_u32(u32::from(unit))?.to_digit(radix)
}

/// StrUnsignedDecimalLiteral: digits with an optional point and fraction,
/// or a point and digits, then an optional exponent; no separators.
fn decimal_literal(units: impl Iterator<Item = u16>) -> bool {
    let mut int = 0usize;
    let mut frac = 0usize;
    let mut seen_point = false;
    let mut exp_digits = None::<usize>;
    let mut exp_sign_ok = false;
    for u in units {
        let is_digit = (0x30..=0x39).contains(&u);
        match exp_digits {
            Some(ref mut n) => {
                if is_digit {
                    *n += 1;
                    exp_sign_ok = false;
                } else if (u == 0x2B || u == 0x2D) && exp_sign_ok {
                    exp_sign_ok = false;
                } else {
                    return false;
                }
            }
            None => {
                if is_digit {
                    if seen_point {
                        frac += 1;
                    } else {
                        int += 1;
                    }
                } else if u == 0x2E && !seen_point {
                    seen_point = true;
                } else if (u == 0x65 || u == 0x45) && int + frac > 0 {
                    exp_digits = Some(0);
                    exp_sign_ok = true;
                } else {
                    return false;
                }
            }
        }
    }
    int + frac > 0 && exp_digits != Some(0)
}

/// ToInt32's modulo 2³², exactly, for any finite or infinite number.
pub(crate) fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() || x == 0.0 {
        return 0;
    }
    let bits = x.to_bits();
    let exponent = ((bits >> 52) & 0x7FF) as i32 - 1075;
    let mantissa = (bits & ((1u64 << 52) - 1)) | (1u64 << 52);
    // |x| = mantissa × 2^exponent; truncate toward zero, then mod 2^32.
    let magnitude: u32 = if exponent >= 0 {
        if exponent >= 32 {
            0
        } else {
            (mantissa << exponent) as u32
        }
    } else if exponent <= -53 {
        0
    } else {
        (mantissa >> (-exponent)) as u32
    };
    if x < 0.0 {
        magnitude.wrapping_neg()
    } else {
        magnitude
    }
}

pub(crate) fn to_int32(x: f64) -> i32 {
    to_uint32(x) as i32
}

/// Room for any number in any radix: 1,024 integer digits and 1,074
/// fraction digits at most, a sign and a point.
pub(crate) const RADIX_TEXT: usize = 2200;

/// Number::toString(x, radix) (§6.1.6.1.20) for a radix other than 10:
/// the integer digits by repeated division (exact below 2^53 and in a
/// power-of-two radix, past that zeros where the double holds no more),
/// the fraction's only as far as the double's precision reaches, rounded
/// half to even: the spec's implementation-approximated form, as the major
/// engines lay it out. `x` is finite. Gives where the text begins and ends.
pub(crate) fn number_to_radix(x: f64, radix: u32, out: &mut [u8; RADIX_TEXT]) -> (usize, usize) {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let digit_char = |d: u32| DIGITS.get(d as usize).copied().unwrap_or(b'0');
    let digit_of = |c: u8| -> u32 {
        if c > b'9' {
            u32::from(c.wrapping_sub(b'a')) + 10
        } else {
            u32::from(c.wrapping_sub(b'0'))
        }
    };
    let put = |at: usize, b: u8, out: &mut [u8; RADIX_TEXT]| {
        if let Some(slot) = out.get_mut(at) {
            *slot = b;
        }
    };
    let r = f64::from(radix);
    let mid = RADIX_TEXT / 2;
    let mut start = mid;
    let mut end = mid;
    let negative = x < 0.0;
    let value = x.abs();
    let mut integer = td_math::f64::floor(value);
    let mut fraction = value - integer;
    let next = f64::from_bits(value.to_bits().saturating_add(1));
    let mut delta = (0.5 * (next - value)).max(f64::from_bits(1));
    if fraction >= delta {
        put(end, b'.', out);
        end += 1;
        loop {
            fraction *= r;
            delta *= r;
            let digit = fraction as u32;
            put(end, digit_char(digit), out);
            end += 1;
            fraction -= f64::from(digit);
            if (fraction > 0.5 || (fraction == 0.5 && digit & 1 == 1)) && fraction + delta > 1.0 {
                // Round up, carrying back through the digits written.
                loop {
                    end -= 1;
                    if end == mid {
                        integer += 1.0;
                        break;
                    }
                    let d = out.get(end).map_or(0, |&c| digit_of(c));
                    if d + 1 < radix {
                        put(end, digit_char(d + 1), out);
                        end += 1;
                        break;
                    }
                }
                break;
            }
            if fraction < delta || end >= RADIX_TEXT - 1 {
                break;
            }
        }
    }
    // Digits below the double's precision are zeros.
    let exponent = |v: f64| ((v.to_bits() >> 52) & 0x7FF) as i32 - 0x3FF - 52;
    while exponent(integer / r) > 0 && start > 2 {
        integer /= r;
        start -= 1;
        put(start, b'0', out);
    }
    loop {
        let remainder = integer % r;
        start -= 1;
        put(start, digit_char(remainder as u32), out);
        integer = (integer - remainder) / r;
        if integer <= 0.0 || start <= 2 {
            break;
        }
    }
    if negative {
        start -= 1;
        put(start, b'-', out);
    }
    (start, end)
}
