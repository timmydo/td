//! Trigonometry in radians with quarter-turn range reduction.
#![forbid(unsafe_code)]

use core::f64::consts::{FRAC_2_PI, FRAC_PI_2, FRAC_PI_4, PI};

// floor(2/pi * 2^1280), least significant word first. At the binary64
// exponent limit this leaves more than 250 guard bits in the fraction.
const TWO_OVER_PI: [u64; 20] = [
    0xf0cfbc209af4361d,
    0x56033046fc7b6bab,
    0x6bfb5fb11f8d5d08,
    0x3d0739f78a5292ea,
    0x7527bac7ebe5f17b,
    0x4f463f669e5fea2d,
    0x6d367ecf27cb09b7,
    0xef2f118b5a0a6d1f,
    0x1ff897ffde05980f,
    0x9c845f8bbdf9283b,
    0x3991d639835339f4,
    0xe99c7026b45f7e41,
    0xe88235f52ebb4484,
    0xfe1deb1cb129a73e,
    0x06492eea09d1921c,
    0xb7246e3a424dd2e0,
    0xfe5163abdebbc561,
    0xdb6295993c439041,
    0xfc2757d1f534ddc0,
    0xa2f9836e4e441529,
];

fn window(words: &[u64], bit: usize) -> u64 {
    let at = bit / 64;
    let offset = (bit % 64) as u32;
    let low = words.get(at).copied().unwrap_or(0) >> offset;
    let high = words.get(at + 1).copied().unwrap_or(0);
    low | high.checked_shl(64 - offset).unwrap_or(0)
}

fn reduce_large(x: f64) -> (u64, f64) {
    let bits = x.to_bits();
    let significand = (bits & ((1 << 52) - 1)) | (1 << 52);
    let mut product = [0u64; TWO_OVER_PI.len() + 1];
    let mut carry = 0;
    for (dst, &word) in product.iter_mut().zip(TWO_OVER_PI.iter()) {
        let part = u128::from(word) * u128::from(significand) + carry;
        *dst = part as u64;
        carry = part >> 64;
    }
    if let Some(last) = product.last_mut() {
        *last = carry as u64;
    }
    let shift = 1280 + 52 + 1023 - (bits >> 52) as usize;
    let above_half = window(&product, shift - 1) & 1 != 0;
    let quadrant = ((window(&product, shift) & 3) + u64::from(above_half)) & 3;
    if above_half {
        // Two's complement gives the distance up to the next integer
        // without subtracting two nearly equal floating-point values.
        let mut increment = true;
        for word in &mut product {
            let (value, overflow) = (!*word).overflowing_add(u64::from(increment));
            *word = value;
            increment = overflow;
        }
    }
    let scale = 1.0 / (1u128 << 64) as f64;
    let fraction = (window(&product, shift - 64) as f64
        + window(&product, shift - 128) as f64 * scale)
        * scale;
    let angle = fraction * FRAC_PI_2;
    (quadrant, if above_half { -angle } else { angle })
}

fn reduce(x: f64) -> (u64, f64) {
    if x <= FRAC_PI_4 {
        return (0, x);
    }
    if x < 16384.0 {
        let n = (x * FRAC_2_PI + 0.5) as u64;
        let k = n as f64;
        // Split pi/2 so that both leading products are exact at this k.
        let angle =
            ((x - k * 1.5707963267341256) - k * 6.077100506303966e-11) - k * 2.0222662487959506e-21;
        (n & 3, angle)
    } else {
        reduce_large(x)
    }
}

// Taylor coefficients in increasing order, evaluated only on the
// reduced interval. sin and cos use |x| <= pi/4; asin uses |x| <= 1/2.
#[inline]
fn polynomial(x: f64, coefficients: &[f64]) -> f64 {
    coefficients.iter().rev().fold(0.0, |p, &a| a + x * p)
}

pub fn sin_cos(x: f64) -> (f64, f64) {
    if !x.is_finite() {
        return (f64::NAN, f64::NAN);
    }
    let (quadrant, r) = reduce(x.abs());
    let z = r * r;
    let s = r + r * z * polynomial(z, SIN);
    let c = 1.0 + z * polynomial(z, COS);
    let (s, c) = match quadrant {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    };
    (if x.is_sign_negative() { -s } else { s }, c)
}

pub fn tan(x: f64) -> f64 {
    let (s, c) = sin_cos(x);
    s / c
}

fn asin_small(x: f64) -> f64 {
    let z = x * x;
    x + x * z * polynomial(z, ASIN)
}

pub fn acos(x: f64) -> f64 {
    if x.abs() <= 0.5 {
        return FRAC_PI_2 - asin_small(x);
    }
    if x.abs() > 1.0 || x.is_nan() {
        return f64::NAN;
    }
    let angle = 2.0 * asin_small(crate::f64::sqrt((1.0 - x.abs()) * 0.5));
    if x < 0.0 {
        PI - angle
    } else {
        angle
    }
}
// atan at 1/2, 1, 3/2 and infinity, each as a high and a low part
// (fdlibm's s_atan.c).
const ATAN_HIGH: [f64; 4] = [
    f64::from_bits(0x3fdd_ac67_0561_bb4f),
    f64::from_bits(0x3fe9_21fb_5444_2d18),
    f64::from_bits(0x3fef_730b_d281_f69b),
    f64::from_bits(0x3ff9_21fb_5444_2d18),
];
const ATAN_LOW: [f64; 4] = [
    f64::from_bits(0x3c7a_2b7f_222f_65e2),
    f64::from_bits(0x3c81_a626_3314_5c07),
    f64::from_bits(0x3c70_0788_7af0_cbbd),
    f64::from_bits(0x3c91_a626_3314_5c07),
];

/// The tail of atan for |t| <= 7/16: atan t = t + t^3 * ATAN(t^2).
fn atan_small(t: f64) -> f64 {
    let z = t * t;
    t * z * polynomial(z, ATAN)
}

/// atan of a non-negative magnitude as a high and a low part, the low
/// part no more than the reduced input's size: the input is reduced
/// about 1/2, 1, 3/2 or infinity to at most 7/16, as fdlibm reduces it,
/// and the series summed there.
fn atan_parts(magnitude: f64) -> (f64, f64) {
    if magnitude < 7.0 / 16.0 {
        return (magnitude, atan_small(magnitude));
    }
    let (index, t) = if magnitude < 11.0 / 16.0 {
        (0, (2.0 * magnitude - 1.0) / (2.0 + magnitude))
    } else if magnitude < 19.0 / 16.0 {
        (1, (magnitude - 1.0) / (magnitude + 1.0))
    } else if magnitude < 39.0 / 16.0 {
        (2, (magnitude - 1.5) / (1.0 + 1.5 * magnitude))
    } else {
        (3, -1.0 / magnitude)
    };
    let high = ATAN_HIGH.get(index).copied().unwrap_or(FRAC_PI_2);
    let low = ATAN_LOW.get(index).copied().unwrap_or(0.0);
    (high, t + (low + atan_small(t)))
}

/// The arctangent in radians, in [-pi/2, pi/2].
pub fn atan(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let (high, low) = atan_parts(x.abs());
    (high + low).copysign(x)
}

/// The angle of the point (x, y) from the positive x axis, in radians in
/// [-pi, pi], with the special values of IEEE 754's `atan2` (C99 Annex
/// F.9.1.4): a zero y keeps its sign, and is pi in magnitude when x is
/// negative or a negative zero; infinities give the multiples of pi/4
/// they point along.
pub fn atan2(y: f64, x: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    let left = x.is_sign_negative();
    let angle = if y == 0.0 {
        if left {
            PI
        } else {
            0.0
        }
    } else if x == 0.0 {
        FRAC_PI_2
    } else if y.is_infinite() {
        match (x.is_infinite(), left) {
            (true, false) => FRAC_PI_4,
            (true, true) => 3.0 * FRAC_PI_4,
            (false, _) => FRAC_PI_2,
        }
    } else if x.is_infinite() {
        if left {
            PI
        } else {
            0.0
        }
    } else {
        // A quotient that overflows is infinite, whose arctangent is
        // pi/2; one that underflows is zero, or pi beside a negative x.
        let (across, up) = (x.abs(), y.abs());
        let quotient = up / across;
        let (high, low) = atan_parts(quotient);
        // The quotient's rounding error q_low moves the angle by
        // q_low / (1 + q^2): beside a quotient just above a power of two,
        // where the angle is just below one, that is near a whole ulp of
        // the angle. Past 2^60 the shift is below 2^-110 of the angle,
        // and below 2^-60 the angle is the quotient to 2^-120. Within,
        // both operands are scaled by one power of two, which is exact
        // and leaves the quotient, so x is in [1, 2) and the remainder
        // is found exactly.
        let low = if (QUOTIENT_LOW..=QUOTIENT_HIGH).contains(&quotient) {
            let (across, up) = normalized(across, up);
            let (product, error) = crate::exp::two_product(quotient, across);
            low + ((up - product) - error) / across / (1.0 + quotient * quotient)
        } else {
            low
        };
        if left {
            // pi less the angle, both parts of each kept.
            let (difference, error) = crate::exp::two_sum(PI_HIGH, -high);
            difference + (error + (PI_LOW - low))
        } else {
            high + low
        }
    };
    angle.copysign(y)
}

/// Both divided by the power of two that puts `across` in [1, 2), for
/// a quotient up / across within [2^-60, 2^60]: each step's result is
/// normal, so every step is exact.
fn normalized(across: f64, up: f64) -> (f64, f64) {
    let (across, up) = if across < f64::MIN_POSITIVE {
        (across * TWO_TO_64, up * TWO_TO_64)
    } else {
        (across, up)
    };
    let k = ((across.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    let half = k / 2;
    let first = crate::exp::power_of_two(-half);
    let second = crate::exp::power_of_two(half - k);
    (across * first * second, up * first * second)
}

// Where atan2 carries the quotient's error: 2^-60 to 2^60.
const QUOTIENT_LOW: f64 = f64::from_bits(0x3c30_0000_0000_0000);
const QUOTIENT_HIGH: f64 = f64::from_bits(0x43b0_0000_0000_0000);
const TWO_TO_64: f64 = f64::from_bits(0x43f0_0000_0000_0000);

// pi as a high and a low part.
const PI_HIGH: f64 = PI;
const PI_LOW: f64 = 1.224_646_799_147_353_2e-16;

const ATAN: &[f64] = &[
    -1.0 / 3.0,
    1.0 / 5.0,
    -1.0 / 7.0,
    1.0 / 9.0,
    -1.0 / 11.0,
    1.0 / 13.0,
    -1.0 / 15.0,
    1.0 / 17.0,
    -1.0 / 19.0,
    1.0 / 21.0,
    -1.0 / 23.0,
    1.0 / 25.0,
    -1.0 / 27.0,
    1.0 / 29.0,
    -1.0 / 31.0,
    1.0 / 33.0,
    -1.0 / 35.0,
    1.0 / 37.0,
    -1.0 / 39.0,
    1.0 / 41.0,
    -1.0 / 43.0,
    1.0 / 45.0,
    -1.0 / 47.0,
    1.0 / 49.0,
];
const SIN: &[f64] = &[
    -0.16666666666666666,
    0.008333333333333333,
    -0.0001984126984126984,
    0.0000027557319223985893,
    -2.505210838544172e-8,
    1.6059043836821613e-10,
    -7.647163731819816e-13,
    2.8114572543455206e-15,
    -8.22063524662433e-18,
];
const COS: &[f64] = &[
    -0.5,
    0.041666666666666664,
    -0.001388888888888889,
    0.0000248015873015873,
    -2.755731922398589e-7,
    2.08767569878681e-9,
    -1.1470745597729725e-11,
    4.779477332387385e-14,
    -1.5619206968586225e-16,
];
const ASIN: &[f64] = &[
    0.16666666666666666,
    0.075,
    0.044642857142857144,
    0.030381944444444444,
    0.022372159090909092,
    0.017352764423076924,
    0.01396484375,
    0.011551800896139705,
    0.009761609529194078,
    0.008390335809616815,
    0.0073125258735988454,
    0.006447210311889649,
    0.005740037670841924,
    0.005153309682319905,
    0.004660143486915096,
    0.004240907093679363,
    0.003880964558837669,
    0.0035692053938259347,
    0.003297059503473485,
    0.0030578216492580306,
    0.002846178401108942,
    0.00265787063820729,
    0.0024894486782468836,
    0.002338091892111975,
    0.0022014739737101384,
    0.0020776610325181676,
    0.0019650336162772837,
];
