#![forbid(unsafe_code)]

pub use crate::exp::{cbrt, exp, expm1, ln, log10, log1p, log2, pow};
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

/// Inverse sine with the small factor near either endpoint exact.
pub fn asin(x: f64) -> f64 {
    let a = x.abs();
    atan2(x, sqrt((1.0 - a) * (1.0 + a)))
}

fn half_exp(a: f64) -> f64 {
    // exp(a) can overflow while exp(a)/2 is finite.
    if a < 709.0 {
        return 0.5 * exp(a);
    }
    let x = exp(a * 0.5);
    (0.5 * x) * x
}

/// Hyperbolic sine.
pub fn sinh(x: f64) -> f64 {
    let a = x.abs();
    if a > 22.0 {
        return half_exp(a).copysign(x);
    }
    let t = expm1(a);
    ((t + t / (1.0 + t)) * 0.5).copysign(x)
}

/// Hyperbolic cosine.
pub fn cosh(x: f64) -> f64 {
    let a = x.abs();
    if a > 22.0 {
        return half_exp(a);
    }
    let t = expm1(a);
    1.0 + 0.5 * t * t / (1.0 + t)
}

/// Hyperbolic tangent.
pub fn tanh(x: f64) -> f64 {
    let a = x.abs();
    if a < 1e-16 {
        return x;
    }
    let t = expm1(-2.0 * a);
    (t / (2.0 + t)).copysign(x)
}

/// Inverse hyperbolic sine.
pub fn asinh(x: f64) -> f64 {
    let a = x.abs();
    let v = if a > 1e16 {
        ln(a) + core::f64::consts::LN_2
    } else {
        log1p(a + a * a / (1.0 + sqrt(1.0 + a * a)))
    };
    v.copysign(x)
}

/// Inverse hyperbolic cosine on [1, infinity).
pub fn acosh(x: f64) -> f64 {
    if x < 1.0 {
        return f64::NAN;
    }
    if x > 1e16 {
        return ln(x) + core::f64::consts::LN_2;
    }
    let t = x - 1.0;
    log1p(t + sqrt(t * (x + 1.0)))
}

/// Inverse hyperbolic tangent on [-1, 1].
pub fn atanh(x: f64) -> f64 {
    let a = x.abs();
    if a > 1.0 {
        return f64::NAN;
    }
    (0.5 * log1p(2.0 * a / (1.0 - a))).copysign(x)
}
