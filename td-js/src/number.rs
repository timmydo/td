//! Numeric literal values (§12.9.3.2, "Static Semantics: MV"), correctly
//! rounded to the nearest double, ties to even.
//!
//! A decimal literal is handed to `core`'s correctly rounded parser
//! through a fixed buffer: past `KEPT` significant digits the rest are
//! replaced by one sticky `1` when any of them is nonzero. No halfway
//! point between two doubles has more than 768 significant digits, so the
//! shortened text rounds as the whole literal does. A literal in a radix
//! that is a power of two is rounded here from its leading bits.

/// Significant decimal digits kept before the sticky digit.
const KEPT: usize = 800;

/// The decimal exponent's bound in the buffer; past it every literal is
/// zero or infinity anyway.
const EXPONENT_CAP: i64 = 9_999_999;

/// Room for the kept digits, the sticky digit, `e`, a sign and the
/// exponent.
const TEXT: usize = KEPT + 16;

/// The value of a DecimalLiteral, given its text with separators: an
/// optional integer part, an optional `.` and fraction, and an optional
/// exponent. The lexer has already checked the grammar.
pub fn decimal(text: &[u8]) -> Option<f64> {
    decimal_bytes(text.iter().copied())
}

/// `decimal` over bytes as an iterator, for text not held as one slice.
pub fn decimal_bytes(text: impl Iterator<Item = u8>) -> Option<f64> {
    let mut digits = [0u8; TEXT];
    let mut kept = 0usize;
    let mut sticky = false;
    // value = digits × 10^exponent
    let mut exponent: i64 = 0;
    let mut fraction = false;
    let mut rest = text;
    for b in rest.by_ref() {
        match b {
            b'0'..=b'9' => {
                if kept == 0 && b == b'0' {
                    // A leading zero: in the fraction it still moves the
                    // point.
                    if fraction {
                        exponent -= 1;
                    }
                } else if kept < KEPT {
                    *digits.get_mut(kept)? = b;
                    kept += 1;
                    if fraction {
                        exponent -= 1;
                    }
                } else {
                    sticky |= b != b'0';
                    if !fraction {
                        exponent += 1;
                    }
                }
            }
            b'.' => fraction = true,
            b'e' | b'E' => break,
            _ => {} // `_`
        }
    }
    let mut negative = false;
    let mut written: i64 = 0;
    for b in rest {
        match b {
            b'-' => negative = true,
            b'0'..=b'9' => {
                written = written
                    .saturating_mul(10)
                    .saturating_add(i64::from(b - b'0'));
            }
            _ => {} // `+`, `_`
        }
    }
    if kept == 0 {
        return Some(0.0);
    }
    if sticky {
        *digits.get_mut(kept)? = b'1';
        kept += 1;
        exponent -= 1;
    }
    let written = if negative { -written } else { written };
    let exponent = exponent
        .saturating_add(written)
        .clamp(-EXPONENT_CAP, EXPONENT_CAP);
    let mut len = kept;
    *digits.get_mut(len)? = b'e';
    len += 1;
    if exponent < 0 {
        *digits.get_mut(len)? = b'-';
        len += 1;
    }
    let mut magnitude = exponent.unsigned_abs();
    let mut reversed = [0u8; 8];
    let mut count = 0usize;
    loop {
        *reversed.get_mut(count)? = b'0' + u8::try_from(magnitude % 10).ok()?;
        count += 1;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    for i in (0..count).rev() {
        *digits.get_mut(len)? = *reversed.get(i)?;
        len += 1;
    }
    let text = core::str::from_utf8(digits.get(..len)?).ok()?;
    text.parse::<f64>().ok()
}

/// The value of digits in radix 2, 8 or 16, each digit `bits` wide,
/// given their digit values most significant first.
pub fn power_of_two(digits: impl Iterator<Item = u32>, bits: u32) -> f64 {
    // value = mantissa × 2^shift, with `sticky` for nonzero bits dropped.
    let mut mantissa: u64 = 0;
    let mut shift: i64 = 0;
    let mut sticky = false;
    for digit in digits {
        if mantissa >> 56 == 0 {
            mantissa = (mantissa << bits) | u64::from(digit);
        } else {
            shift += i64::from(bits);
            sticky |= digit != 0;
        }
    }
    if mantissa == 0 {
        return 0.0;
    }
    let lead = i64::from(mantissa.leading_zeros());
    let normal = mantissa << lead;
    let mut top = normal >> 11;
    let rest = normal & 0x7FF;
    let half = 0x400;
    if rest > half || (rest == half && (sticky || top & 1 == 1)) {
        top += 1;
    }
    // `top` is at most 2^53 (a carry out of the 53 bits), so the
    // conversion is exact.
    times_power_of_two(top as f64, shift - lead + 11)
}

/// `value × 2^scale`, each step exact until it overflows to infinity.
fn times_power_of_two(mut value: f64, mut scale: i64) -> f64 {
    while scale != 0 {
        let step = scale.clamp(-1000, 1000);
        // 2^step for step in -1000..=1000 is a normal double.
        let bits = u64::try_from(step + 1023).unwrap_or(0) << 52;
        value *= f64::from_bits(bits);
        scale -= step;
        if value.is_infinite() || value == 0.0 {
            break;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
    use super::*;

    fn dec(s: &str) -> f64 {
        decimal(s.as_bytes()).unwrap_or(f64::NAN)
    }

    fn radix(s: &str, r: u32) -> f64 {
        let bits = r.trailing_zeros();
        power_of_two(s.chars().filter_map(|c| c.to_digit(r)), bits)
    }

    // §12.9.3.2: MV of DecimalLiteral, rounded per §6.1.6.1.
    #[test]
    fn decimal_values() {
        assert_eq!(dec("0"), 0.0);
        assert_eq!(dec("1"), 1.0);
        assert_eq!(dec("1_000"), 1000.0);
        assert_eq!(dec(".5"), 0.5);
        assert_eq!(dec("5."), 5.0);
        assert_eq!(dec("0.000_1"), 0.0001);
        assert_eq!(dec("1e3"), 1000.0);
        assert_eq!(dec("1E-3"), 0.001);
        assert_eq!(dec("1.5e+2"), 150.0);
        assert_eq!(dec("1e1_0"), 1e10);
        assert_eq!(dec("0.1"), 0.1);
        assert_eq!(dec("1.7976931348623157e308"), f64::MAX);
        assert_eq!(dec("1.7976931348623159e308"), f64::INFINITY);
        assert_eq!(dec("5e-324"), 5e-324);
        assert_eq!(dec("2e-324"), 0.0);
        assert_eq!(dec("1e99999999999999999999"), f64::INFINITY);
        assert_eq!(dec("1e-99999999999999999999"), 0.0);
        assert_eq!(dec("0e99999"), 0.0);
        assert_eq!(dec("9007199254740993"), 9007199254740992.0);
        assert_eq!(dec("9007199254740995"), 9007199254740996.0);
    }

    // Past KEPT digits, the sticky digit decides a near-halfway literal.
    #[test]
    fn long_decimals_round_by_every_digit() {
        // 2^53 + 1 is halfway between 2^53 and 2^53 + 2: ties to even
        // gives 2^53, and any nonzero digit far after it gives 2^53 + 2.
        let halfway = "9007199254740993";
        let mut text = std::string::String::from(halfway);
        text.push('.');
        for _ in 0..2000 {
            text.push('0');
        }
        assert_eq!(dec(&text), 9007199254740992.0);
        text.push('1');
        assert_eq!(dec(&text), 9007199254740994.0);
        // The same with the digits in the integer part and an exponent.
        let mut big = std::string::String::from(halfway);
        for _ in 0..2000 {
            big.push('0');
        }
        big.push_str("e-2000");
        assert_eq!(dec(&big), 9007199254740992.0);
        big.insert(1500, '1');
        let shifted = big.replace("e-2000", "e-2001");
        assert_eq!(dec(&shifted), 9007199254740994.0);
        // Many leading zeros in the fraction.
        let mut small = std::string::String::from("0.");
        for _ in 0..3000 {
            small.push('0');
        }
        small.push('1');
        assert_eq!(dec(&small), 0.0);
        let tiny = format!("0.{}5", "0".repeat(323));
        assert_eq!(dec(&tiny), 5e-324);
    }

    // §12.9.3.2: MV of Hex, Octal, Binary and LegacyOctal digits.
    #[test]
    fn power_of_two_values() {
        assert_eq!(radix("0", 16), 0.0);
        assert_eq!(radix("000", 8), 0.0);
        assert_eq!(radix("ff", 16), 255.0);
        assert_eq!(radix("777", 8), 511.0);
        assert_eq!(radix("101", 2), 5.0);
        assert_eq!(radix("1fffffffffffff", 16), 9007199254740991.0);
        // 2^53 + 1 ties to even (down), 2^53 + 3 ties to even (up).
        assert_eq!(radix("20000000000001", 16), 9007199254740992.0);
        assert_eq!(radix("20000000000003", 16), 9007199254740996.0);
        // A nonzero digit past the kept ones breaks a tie upward.
        let mut long = std::string::String::from("20000000000001");
        long.push_str(&"0".repeat(40));
        assert_eq!(radix(&long, 16), 9007199254740992.0 * 16f64.powi(40));
        long.push('1');
        assert_eq!(radix(&long, 16), 9007199254740994.0 * 16f64.powi(41));
        // All ones round up to the next power of two.
        assert_eq!(radix(&"f".repeat(15), 16), 2f64.powi(60));
        assert_eq!(radix(&"1".repeat(255), 2), 2f64.powi(255));
        assert_eq!(radix(&"f".repeat(255), 16), 2f64.powi(1020));
        assert_eq!(radix(&"f".repeat(256), 16), f64::INFINITY);
        // The largest double, (2^53 - 1) × 2^971, and the halfway point
        // past it, which rounds to even: infinity.
        let max = format!("{}8{}", "f".repeat(13), "0".repeat(242));
        assert_eq!(radix(&max, 16), f64::MAX);
        let halfway = format!("{}c{}", "f".repeat(13), "0".repeat(242));
        assert_eq!(radix(&halfway, 16), f64::INFINITY);
        let below = format!("{}b{}", "f".repeat(13), "f".repeat(242));
        assert_eq!(radix(&below, 16), f64::MAX);
    }
}
