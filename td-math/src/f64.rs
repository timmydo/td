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
