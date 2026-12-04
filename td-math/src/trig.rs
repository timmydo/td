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
