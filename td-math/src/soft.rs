#![forbid(unsafe_code)]

/// The correctly rounded binary64 square root.
pub fn sqrt64(value: f64) -> f64 {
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

pub fn sqrt32(value: f32) -> f32 {
    // Squaring a binary32 rounding midpoint takes at most 50 bits.
    // Binary64 distinguishes its two sides before narrowing the root.
    sqrt64(f64::from(value)) as f32
}
