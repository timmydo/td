//! Exponentials and logarithms in binary64. The logarithm and the
//! exponent product are carried as unevaluated sums of two binary64
//! values, so a power keeps its accuracy across the exponent range and a
//! result the format represents exactly comes out exactly.
#![forbid(unsafe_code)]

use core::f64::consts::{LOG10_E, LOG2_E, SQRT_2};

// ln 2 split so that k * LN2_HI is exact for |k| < 2^20.
const LN2_HI: f64 = f64::from_bits(0x3fe6_2e42_fee0_0000);
const LN2_LO: f64 = f64::from_bits(0x3dea_39ef_3579_3c76);
// Corrections to the rounded logarithms of e.
const LOG2_E_LO: f64 = 2.035_527_374_093_103e-17;
const LOG10_E_LO: f64 = 1.098_319_650_216_765e-17;

// Past these, exp is infinite or zero whatever the low part adds.
const OVERFLOW: f64 = 709.79;
const UNDERFLOW: f64 = -745.14;

/// The sum and its rounding error, exactly.
#[inline]
pub(crate) fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let sum = a + b;
    let v = sum - a;
    (sum, (a - (sum - v)) + (b - v))
}

/// Halves of 26 bits whose sum is the input, for |a| below 2^995.
#[inline]
fn split(a: f64) -> (f64, f64) {
    let c = 134_217_729.0 * a;
    let high = c - (c - a);
    (high, a - high)
}

/// The product and its rounding error, exactly, for factors whose
/// product neither overflows nor underflows.
#[inline]
pub(crate) fn two_product(a: f64, b: f64) -> (f64, f64) {
    let product = a * b;
    let (ah, al) = split(a);
    let (bh, bl) = split(b);
    (product, ((ah * bh - product) + ah * bl + al * bh) + al * bl)
}

#[inline]
fn polynomial(x: f64, coefficients: &[f64]) -> f64 {
    coefficients.iter().rev().fold(0.0, |p, &a| a + x * p)
}

/// 2^k for k in [-1022, 1023].
#[inline]
pub(crate) fn power_of_two(k: i32) -> f64 {
    f64::from_bits(((k + 1023) as u64) << 52)
}

/// The natural logarithm of a positive finite input as a high and a low
/// part. With x = 2^k m and m in [sqrt(1/2), sqrt(2)], ln m is
/// 2 atanh(s) for s = (m - 1)/(m + 1): 2s carries the most of it, so s is
/// found with its division error, and the terms past 2s, below 1% of
/// the whole, are summed as the comment within says.
fn ln_parts(x: f64) -> (f64, f64) {
    let (x, bias) = if x < f64::MIN_POSITIVE {
        (x * 18_014_398_509_481_984.0, -54)
    } else {
        (x, 0)
    };
    let bits = x.to_bits();
    let mut k = ((bits >> 52) & 0x7ff) as i32 - 1023 + bias;
    let mut m = f64::from_bits((bits & ((1 << 52) - 1)) | (1023 << 52));
    if m > SQRT_2 {
        m *= 0.5;
        k += 1;
    }
    let f = m - 1.0;
    let d = 2.0 + f;
    let d_low = f - (d - 2.0);
    let s = f / d;
    let (p, e) = two_product(s, d);
    let s_low = (((f - p) - e) - s * d_low) / d;
    // 2 atanh(s) = 2s + 2s^3/3 + 2s^5/5 + s^7 * ATANH(s^2). The cubic and
    // quintic terms reach a hundredth and a ten-thousandth of the whole,
    // so each is carried as two parts and folded in exactly; past them a
    // binary64 sum adds under 2^-69 of the whole. The division error's
    // share is its whole derivative, 2 s_low / (1 - s^2).
    let (z, z_low) = two_product(s, s);
    let (cube, cube_err) = two_product(s, z);
    let cube_low = cube_err + s * z_low;
    let (third, third_err) = two_product(cube, TWO_THIRDS);
    let third_low = third_err + (cube * TWO_THIRDS_LOW + cube_low * TWO_THIRDS);
    let (quint, quint_err) = two_product(cube, z);
    let quint_low = quint_err + (cube * z_low + cube_low * z);
    let (fifth, fifth_err) = two_product(quint, TWO_FIFTHS);
    let fifth_low = fifth_err + (quint * TWO_FIFTHS_LOW + quint_low * TWO_FIFTHS);
    let rest = quint * z * polynomial(z, ATANH);
    let correction = 2.0 * s_low / (1.0 - z);
    let k = f64::from(k);
    let (high, low) = two_sum(k * LN2_HI, 2.0 * s);
    let (high, third_sum_err) = two_sum(high, third);
    let (high, fifth_sum_err) = two_sum(high, fifth);
    let low = low
        + third_sum_err
        + fifth_sum_err
        + third_low
        + fifth_low
        + correction
        + rest
        + k * LN2_LO;
    two_sum(high, low)
}

/// e to the power of high + low, |low| at most half an ulp of high.
fn exp_parts(high: f64, low: f64) -> f64 {
    if high.is_nan() {
        return f64::NAN;
    }
    if high > OVERFLOW {
        return f64::INFINITY;
    }
    if high < UNDERFLOW {
        return 0.0;
    }
    let k = crate::f64::round(high * LOG2_E);
    // k * LN2_HI is exact and close to high, so the difference is exact.
    // The low part can be many ulps of r, so it is folded into r first.
    let (r, r_err) = two_sum(high - k * LN2_HI, -k * LN2_LO);
    let (r, r_low) = two_sum(r, r_err + low);
    // e^r = 1 + r + r^2 (1/2 + r/6 + ...); e^(r + r_low) adds r_low e^r,
    // of which r_low (1 + r) is short by under 2^-58 of the whole.
    let tail = r * r * polynomial(r, EXP);
    let (one, one_err) = two_sum(1.0, r);
    let value = one + (one_err + (tail + r_low * (1.0 + r)));
    // Two steps keep each factor a normal power of two; a subnormal
    // result is rounded once more there.
    let k = k as i32;
    let half = k / 2;
    value * power_of_two(half) * power_of_two(k - half)
}

/// e to the power of the input.
pub fn exp(x: f64) -> f64 {
    exp_parts(x, 0.0)
}

/// The natural logarithm: NaN below zero, negative infinity at zero.
pub fn ln(x: f64) -> f64 {
    match special_log(x) {
        Some(value) => value,
        None => {
            let (high, low) = ln_parts(x);
            high + low
        }
    }
}

/// The base-ten logarithm: NaN below zero, negative infinity at zero.
/// A power of ten the format holds gives its exponent exactly.
pub fn log10(x: f64) -> f64 {
    match special_log(x) {
        Some(value) => value,
        None => {
            let (high, low) = ln_parts(x);
            let (p, e) = two_product(high, LOG10_E);
            p + (e + (high * LOG10_E_LO + low * LOG10_E))
        }
    }
}

fn special_log(x: f64) -> Option<f64> {
    if x.is_nan() || x < 0.0 {
        Some(f64::NAN)
    } else if x == 0.0 {
        Some(f64::NEG_INFINITY)
    } else if x == f64::INFINITY {
        Some(x)
    } else {
        None
    }
}

/// Whether an integral input is odd: none at 2^53 and above.
fn odd(y: f64) -> bool {
    y.abs() < 9_007_199_254_740_992.0 && (y as i64) & 1 == 1
}

/// x to the power of y, with the special values of IEEE 754's `pow`
/// (C99 Annex F.9.4.4): a zero power or a base of one is one even beside
/// a NaN; a negative base takes only integral powers, its sign kept for
/// an odd one; zero and infinite bases and powers give the zero or
/// infinity their signs make.
pub fn pow(x: f64, y: f64) -> f64 {
    if y == 0.0 || x == 1.0 {
        return 1.0;
    }
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let integral = crate::f64::trunc(y) == y;
    let odd = integral && odd(y);
    if y.is_infinite() {
        let magnitude = x.abs();
        return if magnitude == 1.0 {
            1.0
        } else if (magnitude > 1.0) == (y > 0.0) {
            f64::INFINITY
        } else {
            0.0
        };
    }
    if x == 0.0 || x.is_infinite() {
        // 0^y and inf^y are reciprocals of each other.
        let large = (x == 0.0) == (y < 0.0);
        let magnitude = if large { f64::INFINITY } else { 0.0 };
        return if odd && x.is_sign_negative() {
            -magnitude
        } else {
            magnitude
        };
    }
    if x < 0.0 && !integral {
        return f64::NAN;
    }
    let (high, low) = ln_parts(x.abs());
    // At |y| >= 2^64 every base but one over- or underflows, and the
    // product's halves would not split; the plain product decides it.
    let magnitude = if y.abs() >= 18_446_744_073_709_551_616.0 {
        exp(y * high)
    } else {
        let (p, e) = two_product(y, high);
        let (z, z_err) = two_sum(p, e + y * low);
        exp_parts(z, z_err)
    };
    if x < 0.0 && odd {
        -magnitude
    } else {
        magnitude
    }
}

// 2/3 as a high and a low part: the low part is 2^-53 / 3.
const TWO_THIRDS: f64 = 2.0 / 3.0;
const TWO_THIRDS_LOW: f64 = 1.0 / 27_021_597_764_222_976.0;
// 2/5 as a high and a low part: the low part is -2^-53 / 5.
const TWO_FIFTHS: f64 = 2.0 / 5.0;
const TWO_FIFTHS_LOW: f64 = -1.0 / 45_035_996_273_704_960.0;
// 2/7, 2/9, ...: the series past 2s^5/5, |s| < 0.1716.
const ATANH: &[f64] = &[
    2.0 / 7.0,
    2.0 / 9.0,
    2.0 / 11.0,
    2.0 / 13.0,
    2.0 / 15.0,
    2.0 / 17.0,
    2.0 / 19.0,
    2.0 / 21.0,
    2.0 / 23.0,
    2.0 / 25.0,
];
// 1/2!, 1/3!, ...: e^r = 1 + r + r^2 * EXP(r), |r| <= ln(2)/2.
const EXP: &[f64] = &[
    1.0 / 2.0,
    1.0 / 6.0,
    1.0 / 24.0,
    1.0 / 120.0,
    1.0 / 720.0,
    1.0 / 5040.0,
    1.0 / 40320.0,
    1.0 / 362_880.0,
    1.0 / 3_628_800.0,
    1.0 / 39_916_800.0,
    1.0 / 479_001_600.0,
    1.0 / 6_227_020_800.0,
    1.0 / 87_178_291_200.0,
    1.0 / 1_307_674_368_000.0,
    1.0 / 20_922_789_888_000.0,
    1.0 / 355_687_428_096_000.0,
];

/// Base-two logarithm with an exact integer at every power of two.
pub fn log2(x: f64) -> f64 {
    if let Some(v) = special_log(x) {
        return v;
    }
    let (hi, lo) = ln_parts(x);
    let (p, e) = two_product(hi, LOG2_E);
    p + (e + (lo * LOG2_E + hi * LOG2_E_LO))
}

/// Correct for rounding in 1 + x before taking the logarithm.
pub fn log1p(x: f64) -> f64 {
    if x == 0.0 || x == f64::INFINITY {
        return x;
    }
    let (a, b) = two_sum(1.0, x);
    if let Some(v) = special_log(a) {
        return v;
    }
    let (hi, lo) = ln_parts(a);
    hi + (lo + b / a)
}

/// Avoid subtracting nearly equal numbers in the central interval.
pub fn expm1(x: f64) -> f64 {
    if x == 0.0 {
        return x;
    }
    if x.abs() <= 0.5 {
        x + x * x * polynomial(x, EXP)
    } else {
        exp(x) - 1.0
    }
}

/// Split the logarithm before division by three, including its residual.
pub fn cbrt(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let (hi, lo) = ln_parts(x.abs());
    let q = hi / 3.0;
    let (p, e) = two_product(q, 3.0);
    let (q, err) = two_sum(q, ((hi - p) + (lo - e)) / 3.0);
    exp_parts(q, err).copysign(x)
}
