pub use crate::trig::{acos, sin_cos, tan};

/// The correctly rounded binary64 square root.
pub fn sqrt(value: f64) -> f64 {
    if value == 0.0 || value == f64::INFINITY {
        return value;
    }
    if value.is_nan() || value < 0.0 {
        return f64::NAN;
    }

    const UNIT: u64 = 1 << 52;
    let (bits, bias) = if value < f64::MIN_POSITIVE {
        // Normalize subnormals exactly and undo that scaling in the exponent.
        ((value * (1_u64 << 54) as f64).to_bits(), 1023 + 54)
    } else {
        (value.to_bits(), 1023)
    };
    let exponent = (bits >> 52) as i32 - bias;
    let significand = UNIT | (bits & (UNIT - 1));
    // In units of the result's last bit, its square is this integer.
    let square = u128::from(significand) << (52 + (exponent & 1));
    let root = square.isqrt();
    // (root + 1/2)^2 = root^2 + root + 1/4, so an integer never ties.
    let rounded = root + u128::from(square - root * root > root);
    let biased = ((exponent >> 1) + 1023) as u64;
    f64::from_bits((biased << 52) + (rounded as u64 - UNIT))
}

fn trunc(value: f64) -> f64 {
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
