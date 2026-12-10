#![forbid(unsafe_code)]

pub use crate::exp::{exp, ln, log10, pow};
pub use crate::trig::{acos, atan, atan2, sin_cos, tan};

/// Correctly rounded binary64 square root.
#[inline]
pub fn sqrt(value: f64) -> f64 {
    super::roots::sqrt64(value)
}

/// The integer part, rounding toward zero; the sign of a zero is kept.
#[inline]
pub fn trunc(value: f64) -> f64 {
    // At 2^52 and above every finite binary64 magnitude is integral.
    if value.abs() < (1u64 << 52) as f64 {
        (value as i64 as f64).copysign(value)
    } else {
        value
    }
}

/// Largest integer no greater than the input.
#[inline]
pub fn floor(value: f64) -> f64 {
    let whole = trunc(value);
    if value < whole {
        whole - 1.0
    } else {
        whole
    }
}

/// Smallest integer no less than the input.
#[inline]
pub fn ceil(value: f64) -> f64 {
    -floor(-value)
}

/// Nearest integer, rounding halves away from zero.
#[inline]
pub fn round(value: f64) -> f64 {
    let whole = trunc(value);
    if (value - whole).abs() >= 0.5 {
        whole + 1.0_f64.copysign(value)
    } else {
        whole
    }
}

/// The signed fractional part, computed by subtracting truncation.
#[inline]
pub fn fract(value: f64) -> f64 {
    value - trunc(value)
}

/// The Euclidean length, scaled by the larger magnitude before squaring.
/// Infinity takes precedence over NaN.
pub fn hypot(x: f64, y: f64) -> f64 {
    let (x, y) = (x.abs(), y.abs());
    if x.is_infinite() || y.is_infinite() {
        return f64::INFINITY;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let (big, small) = if x >= y { (x, y) } else { (y, x) };
    if big == 0.0 {
        return 0.0;
    }
    let ratio = small / big;
    let length = big * sqrt(1.0 + ratio * ratio);
    if big.to_bits() >> 52 != 2046 {
        return length;
    }
    // In units of 2^970 the overflow midpoint is the integer 2^54 - 1.
    // Compare squared lengths there before rounding a near-maximum result.
    const MID: u128 = (1 << 54) - 1;
    let square = |bits: u64| {
        let mantissa = (1 << 52) | (bits & ((1 << 52) - 1));
        let units = u128::from(mantissa) * 2;
        units * units
    };
    let bits = small.to_bits();
    let shift = 2 * (2046 - (bits >> 52) as u32);
    let small_square = square(bits).checked_shr(shift).unwrap_or(0);
    if small_square >= MID * MID - square(big.to_bits()) {
        f64::INFINITY
    } else {
        length.min(f64::MAX)
    }
}
