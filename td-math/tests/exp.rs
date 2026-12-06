#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use td_math::f64::{atan, atan2, exp, ln, log10, pow, trunc};

const INF: f64 = f64::INFINITY;
const PI: f64 = std::f64::consts::PI;

/// Binary64 values in order as integers, so ulps are their difference.
fn ordered(x: f64) -> i64 {
    let bits = x.to_bits() as i64;
    if bits < 0 {
        i64::MIN - bits
    } else {
        bits
    }
}

fn ulps(a: f64, b: f64) -> u64 {
    if a.is_nan() && b.is_nan() {
        return 0;
    }
    // An infinity for a finite value, or a zero of the other sign, is
    // not a rounding: no distance admits it.
    if (a.is_infinite() || b.is_infinite() || a.is_sign_negative() != b.is_sign_negative())
        && a.to_bits() != b.to_bits()
    {
        return u64::MAX;
    }
    ordered(a).abs_diff(ordered(b))
}

/// The same value, a zero's sign and a NaN included.
fn same(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual.is_nan() && expected.is_nan()) || actual.to_bits() == expected.to_bits(),
        "{what}: {actual:e} vs {expected:e}"
    );
}

struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    /// Uniform in [low, high).
    fn uniform(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * ((self.next() >> 11) as f64 / (1u64 << 53) as f64)
    }
    /// A positive finite value of any exponent, subnormals included.
    fn positive(&mut self) -> f64 {
        loop {
            let x = f64::from_bits(self.next() >> 1);
            if x.is_finite() && x > 0.0 {
                return x;
            }
        }
    }
}

/// The largest distance from the host's glibc over `samples`, which
/// must stay within `limit` ulps.
fn sweep(name: &str, limit: u64, samples: impl Iterator<Item = (f64, f64, f64)>) {
    let mut worst = (0, 0.0, 0.0);
    for (input, ours, reference) in samples {
        let distance = ulps(ours, reference);
        if distance > worst.0 {
            worst = (distance, input, ours);
        }
    }
    assert!(
        worst.0 <= limit,
        "{name}: {} ulps at {:e} ({:e})",
        worst.0,
        worst.1,
        worst.2
    );
}

#[test]
fn special_values() {
    for (x, value) in [
        (0.0, 1.0),
        (-0.0, 1.0),
        (INF, INF),
        (-INF, 0.0),
        (709.79, INF),
        (-745.14, 0.0),
        (f64::NAN, f64::NAN),
    ] {
        same(exp(x), value, &format!("exp {x}"));
    }
    for (x, value) in [
        (1.0, 0.0),
        (0.0, -INF),
        (-0.0, -INF),
        (INF, INF),
        (-1.0, f64::NAN),
        (-INF, f64::NAN),
        (f64::NAN, f64::NAN),
    ] {
        same(ln(x), value, &format!("ln {x}"));
        same(log10(x), value, &format!("log10 {x}"));
    }
    for (x, value) in [
        (0.0, 0.0),
        (-0.0, -0.0),
        (2.5, 2.0),
        (-2.5, -2.0),
        (-0.5, -0.0),
        (INF, INF),
        (-INF, -INF),
        (4503599627370497.0, 4503599627370497.0),
    ] {
        same(trunc(x), value, &format!("trunc {x}"));
    }
    assert!(trunc(f64::NAN).is_nan());
}

#[test]
fn pow_special_values() {
    let nan = f64::NAN;
    for (x, y, value) in [
        // A zero power or a base of one is one beside a NaN.
        (nan, 0.0, 1.0),
        (nan, -0.0, 1.0),
        (1.0, nan, 1.0),
        (1.0, INF, 1.0),
        (nan, 1.0, nan),
        (2.0, nan, nan),
        // Zero bases: odd powers keep the zero's sign.
        (0.0, 3.0, 0.0),
        (-0.0, 3.0, -0.0),
        (-0.0, 2.0, 0.0),
        (-0.0, 0.5, 0.0),
        (0.0, -3.0, INF),
        (-0.0, -3.0, -INF),
        (-0.0, -2.0, INF),
        (-0.0, -INF, INF),
        (0.0, INF, 0.0),
        // Infinite powers.
        (-1.0, INF, 1.0),
        (-1.0, -INF, 1.0),
        (0.5, INF, 0.0),
        (0.5, -INF, INF),
        (-2.0, INF, INF),
        (-2.0, -INF, 0.0),
        // Infinite bases.
        (INF, 0.5, INF),
        (INF, -0.5, 0.0),
        (-INF, 3.0, -INF),
        (-INF, 2.0, INF),
        (-INF, -3.0, -0.0),
        (-INF, -2.0, 0.0),
        // Negative bases take integral powers alone.
        (-8.0, 1.0 / 3.0, nan),
        (-2.0, 3.0, -8.0),
        (-2.0, 2.0, 4.0),
        (-2.0, -1.0, -0.5),
        (-1.0, 9007199254740992.0, 1.0),
        (-1.0, 9007199254740991.0, -1.0),
        (-0.0, -9007199254740991.0, -INF),
        (-0.0, 9007199254740991.0, -0.0),
        (-2.0, 1025.0, -INF),
        (-2.0, -1075.0, -0.0),
        (-2.0, -1074.0, 5e-324),
        (-2.0, -1073.0, -1e-323),
        (-2.0, 1e300, INF),
        (-2.0, -1e300, 0.0),
        // Over- and underflow, at the plain product too.
        (10.0, 400.0, INF),
        (10.0, -400.0, 0.0),
        (1.0000001, 1e30, INF),
        (0.9999999, 1e30, 0.0),
    ] {
        same(pow(x, y), value, &format!("pow({x:e}, {y:e})"));
    }
}

#[test]
fn exact_results_come_out_exactly() {
    for k in -1074..=1023 {
        let two = f64::from_bits(if k < -1022 {
            1 << (k + 1074)
        } else {
            ((k + 1023) as u64) << 52
        });
        same(pow(2.0, f64::from(k)), two, &format!("2^{k}"));
        same(pow(0.5, f64::from(-k)), two, &format!("0.5^{}", -k));
    }
    for k in 0..=22 {
        let ten = format!("1e{k}").parse::<f64>().unwrap();
        same(pow(10.0, f64::from(k)), ten, &format!("10^{k}"));
    }
    for k in -300..=300 {
        let ten = format!("1e{k}").parse::<f64>().unwrap();
        same(log10(ten), f64::from(k), &format!("log10 1e{k}"));
    }
    for n in 1..2000 {
        let n = f64::from(n);
        same(pow(n * n, 0.5), n, &format!("({n}^2)^0.5"));
        same(pow(n, 2.0), n * n, &format!("{n}^2"));
        same(pow(n, 1.0), n, &format!("{n}^1"));
        same(pow(n, 3.0), n * n * n, &format!("{n}^3"));
    }
    same(ln(1.0), 0.0, "ln 1");
    same(exp(1.0), std::f64::consts::E, "e");
    same(ln(std::f64::consts::E), 1.0, "ln e");
}

#[test]
fn within_an_ulp_of_glibc() {
    let mut random = Xorshift(0x9e37_79b9_7f4a_7c15);
    let exp_inputs: Vec<f64> = (0..200_000)
        .map(|_| random.uniform(-745.2, 709.8))
        .collect::<Vec<_>>()
        .into_iter()
        .chain(
            (0..20_000)
                .map(|_| random.uniform(-1e-3, 1e-3))
                .collect::<Vec<_>>(),
        )
        .collect();
    sweep("exp", 1, exp_inputs.iter().map(|&x| (x, exp(x), x.exp())));
    let positives: Vec<f64> = (0..200_000)
        .map(|_| random.positive())
        .collect::<Vec<_>>()
        .into_iter()
        .chain(
            (0..20_000)
                .map(|_| random.uniform(0.5, 2.0))
                .collect::<Vec<_>>(),
        )
        .collect();
    sweep("ln", 1, positives.iter().map(|&x| (x, ln(x), x.ln())));
    sweep(
        "log10",
        // glibc's log10 is within 2 ulps (its libm-test-ulps), not 1: at
        // 1.7263312524778782 it is 2 from the correctly rounded value below.
        2,
        positives.iter().map(|&x| (x, log10(x), x.log10())),
    );
    // Bases log-uniform over the range, and near one; powers that keep
    // most results finite, and large ones near one.
    let mut pairs = Vec::new();
    for _ in 0..200_000 {
        let x = random.uniform(-700.0, 700.0).exp();
        let y = random.uniform(-700.0, 700.0) / x.ln().abs().max(1.0);
        pairs.push((x, y));
    }
    for _ in 0..50_000 {
        let x = random.uniform(0.999, 1.001);
        pairs.push((x, random.uniform(-5e5, 5e5)));
        pairs.push((random.uniform(0.0, 1.0), random.uniform(0.0, 3.0)));
    }
    for &(x, y) in &pairs {
        let (ours, reference) = (pow(x, y), x.powf(y));
        assert!(
            ulps(ours, reference) <= 1,
            "pow({x:e}, {y:e}) = {ours:e}, glibc {reference:e}"
        );
    }
}

#[test]
fn arctangents() {
    for (x, value) in [
        (0.0, 0.0),
        (-0.0, -0.0),
        (INF, PI / 2.0),
        (-INF, -PI / 2.0),
        (1.0, PI / 4.0),
        (-1.0, -PI / 4.0),
    ] {
        same(atan(x), value, &format!("atan {x}"));
    }
    assert!(atan(f64::NAN).is_nan());
    let nan = f64::NAN;
    for (y, x, value) in [
        (0.0, 0.0, 0.0),
        (-0.0, 0.0, -0.0),
        (0.0, -0.0, PI),
        (-0.0, -0.0, -PI),
        (0.0, -1.0, PI),
        (-0.0, -1.0, -PI),
        (0.0, 1.0, 0.0),
        (-0.0, 1.0, -0.0),
        (1.0, 0.0, PI / 2.0),
        (-1.0, -0.0, -PI / 2.0),
        (INF, INF, PI / 4.0),
        (-INF, INF, -PI / 4.0),
        (INF, -INF, 3.0 * PI / 4.0),
        (-INF, -INF, -3.0 * PI / 4.0),
        (INF, 1.0, PI / 2.0),
        (-INF, -1.0, -PI / 2.0),
        (1.0, INF, 0.0),
        (-1.0, INF, -0.0),
        (1.0, -INF, PI),
        (-1.0, -INF, -PI),
        (1.0, 1.0, PI / 4.0),
        (1e300, 1e-300, PI / 2.0),
        (1e-300, -1e300, PI),
        (1e300, -1e-300, PI / 2.0),
        (-1e300, -1e-300, -PI / 2.0),
        (f64::MAX, -1.0, PI / 2.0),
        (-1e-300, 1e300, -0.0),
        (5e-324, 1.0, 5e-324),
        (nan, 1.0, nan),
        (1.0, nan, nan),
    ] {
        same(atan2(y, x), value, &format!("atan2({y:e}, {x:e})"));
    }
    let mut random = Xorshift(0x2545_f491_4f6c_dd1d);
    let inputs: Vec<f64> = (0..200_000)
        .map(|_| {
            let x = random.positive();
            if random.next() & 1 == 1 {
                -x
            } else {
                x
            }
        })
        .collect::<Vec<_>>()
        .into_iter()
        .chain(
            (0..100_000)
                .map(|_| random.uniform(-3.0, 3.0))
                .collect::<Vec<_>>(),
        )
        .collect();
    sweep("atan", 1, inputs.iter().map(|&x| (x, atan(x), x.atan())));
    let pairs = inputs.chunks(2).map(|p| (p[0], p[1]));
    sweep("atan2", 1, pairs.map(|(y, x)| (y, atan2(y, x), y.atan2(x))));
}

/// Correctly rounded ln and log10, each found from a 256-bit fixed-point
/// evaluation (2 atanh((x-1)/(x+1)) summed to its last bit, ln 10 as
/// 3 ln 2 + ln 1.25) and the binary64 values either side of it. The
/// first is where glibc's log10 is two ulps off.
#[test]
fn logarithms_match_correctly_rounded_values() {
    for (x, natural, decimal) in [
        (0x3ffb9f0d84f74886, 0x3fe178d1d51bc6c1, 0x3fce5a1565c4d291), // 1.7263312524778782e0
        (0x3ff0000000000001, 0x3cafffffffffffff, 0x3c9bcb7b1526e50d), // 1.0000000000000002e0
        (0x3ff000001ad7f29b, 0x3e7ad7f2847b6492, 0x3e6750e5ca0b1098), // 1.0000001e0
        (0x3ff004189374bc6a, 0x3f5060354f8c3cc4, 0x3f3c729c93ddd23a), // 1.001e0
        (0x3ff199999999999a, 0x3fb8663f793c46cc, 0x3fa5316c0a18add7), // 1.1e0
        (0x3ff6a09e667f3bcd, 0x3fd62e42fefa39f0, 0x3fc34413509f7a00), // 1.4142135623730951e0
        (0x3ff8000000000000, 0x3fd9f323ecbf984c, 0x3fc68a288b60b7fc), // 1.5e0
        (0x4005bf0a8b145769, 0x3ff0000000000000, 0x3fdbcb7b1526e50e), // 2.718281828459045e0
        (0x4008000000000000, 0x3ff193ea7aad030b, 0x3fde8927964fd5fd), // 3e0
        (0x400921fb54442d18, 0x3ff250d048e7a1bd, 0x3fdfd14db31ba3bb), // 3.141592653589793e0
        (0x401c000000000000, 0x3fff2272ae325a57, 0x3feb0b0b0b78cc3f), // 7e0
        (0x4023ffffffffffff, 0x40026bb1bbb55515, 0x3fefffffffffffff), // 9.999999999999998e0
        (0x40c81cd6e631f8a1, 0x4022d7955beb52fe, 0x40105db61a282512), // 1.23456789e4
        (0x40efffe000000000, 0x40262e40fef939ef, 0x4013441193e6ea50), // 6.5535e4
        (0x4480f0cf064dd592, 0x40495414621954fe, 0x4036000000000000), // 1e22
        (0x54b693878aae8f8a, 0x406ccf037bfae12f, 0x405905dafd767064), // 1.2345e100
        (0x7fefffffffffffff, 0x40862e42fefa39ef, 0x40734413509f79ff), // 1.7976931348623157e308
        (0x7e5d4463c033c345, 0x4085a2eb08eafcba, 0x4072cb0b0b0b78cc), // 4.9e300
        (0x44dfe185ca57c517, 0x404b60a08fb35901, 0x4037c79dc150c543), // 6.02214076e23
        (0x3ff0000000001198, 0x3d7197fffffff654, 0x3d5e903fd7c23411), // 1.000000000001e0
    ] {
        let x = f64::from_bits(x);
        same(ln(x), f64::from_bits(natural), &format!("ln {x:e}"));
        same(log10(x), f64::from_bits(decimal), &format!("log10 {x:e}"));
    }
}

/// Where errors grow largest: bases by sqrt(2) and sqrt(1/2), where ln m
/// is reduced least, raised so that y ln x nears overflow and the
/// subnormals; subnormal bases; and each function's edges, all against
/// glibc, an infinity or a zero's sign admitting no distance.
#[test]
fn extremes_against_glibc() {
    let mut random = Xorshift(0x6a09_e667_f3bc_c909);
    for _ in 0..100_000 {
        let base = if random.next() & 1 == 1 {
            std::f64::consts::SQRT_2
        } else {
            std::f64::consts::FRAC_1_SQRT_2
        };
        let x = base * (1.0 + random.uniform(-1e-6, 1e-6));
        let target = if random.next() & 1 == 1 {
            random.uniform(650.0, 709.783)
        } else {
            random.uniform(-745.134, -650.0)
        };
        let y = target / x.ln();
        let (ours, reference) = (pow(x, y), x.powf(y));
        assert!(
            ulps(ours, reference) <= 1,
            "pow({x:e}, {y:e}) = {ours:e}, glibc {reference:e}"
        );
    }
    for _ in 0..50_000 {
        let x = f64::from_bits(random.next() >> 12);
        let y = random.uniform(-1.0, 1.0);
        let (ours, reference) = (pow(x, y), x.powf(y));
        assert!(
            ulps(ours, reference) <= 1,
            "pow({x:e}, {y:e}) = {ours:e}, glibc {reference:e}"
        );
    }
    // Those the review found 2 ulps off, or on the wrong side of
    // overflow, before ln carried its quintic term.
    for (x, y) in [
        (1.414_213_562_373_110_2, 2_045.741_567_980_487_6),
        (0.707_106_781_186_493_2, -2_047.992_172_243_882_6),
        (
            f64::from_bits(0x3fe6_a09e_667f_3617),
            f64::from_bits(0xc09f_ffff_ffff_e8b4),
        ),
        (
            f64::from_bits(0x3fe6_a09e_667f_2931),
            f64::from_bits(0xc09f_ffff_ffff_b412),
        ),
    ] {
        same(pow(x, y), x.powf(y), &format!("pow({x:e}, {y:e})"));
    }
    let edges = [
        0x4086_2e42_fefa_39ef,
        0x4086_2e42_fefa_39f0,
        0xc087_4910_d52d_3051,
        0xc087_4910_d52d_3052,
        0xc086_232b_dd7a_bcd2,
        0x0000_0000_0000_0001,
        0x000f_ffff_ffff_ffff,
        0x0010_0000_0000_0000,
        0x7fef_ffff_ffff_ffff,
    ];
    for x in edges.map(f64::from_bits) {
        for x in [x, -x] {
            for (name, ours, reference) in [
                ("exp", exp(x), x.exp()),
                ("ln", ln(x), x.ln()),
                ("log10", log10(x), x.log10()),
                ("atan", atan(x), x.atan()),
            ] {
                assert!(
                    ulps(ours, reference) <= 1,
                    "{name} {x:e}: {ours:e} vs {reference:e}"
                );
            }
        }
    }
    for bound in [7.0 / 16.0, 11.0 / 16.0, 19.0 / 16.0, 39.0 / 16.0] {
        for x in [
            f64::from_bits(f64::to_bits(bound) - 1),
            bound,
            f64::from_bits(f64::to_bits(bound) + 1),
        ] {
            assert!(ulps(atan(x), x.atan()) <= 1, "atan {x:e}");
            assert!(ulps(atan2(x, -1.0), x.atan2(-1.0)) <= 1, "atan2 {x:e}, -1");
        }
    }
}

/// Quotients just above a power of two, where atan(y/x) falls below it:
/// the quotient's own rounding error, half an ulp of a value twice the
/// angle's ulp, must be carried or the angle drifts past one ulp.
#[test]
fn atan2_carries_the_quotient_error() {
    // Found by filtering quotients within 0.03 ulp of a rounding
    // midpoint: two ulps from glibc before the remainder was carried. The
    // same pair scaled by powers of two gives the same angle.
    let (y, x) = (5.041406835763999e-1, 1.9996907990659563e0);
    for scale in [1.0, 2f64.powi(1000), 2f64.powi(-1000), 2f64.powi(-1020)] {
        let (ours, reference) = (atan2(y * scale, x * scale), y.atan2(x));
        assert!(
            ulps(ours, reference) <= 1,
            "scaled by {scale:e}: {ours:e} vs {reference:e}"
        );
    }
    // The scaling's own edges: a subnormal x (rescaled by 2^64 first),
    // x at the largest exponent (split over two powers of two), and
    // quotients at the correction's bounds 2^-60 and 2^60, each against
    // glibc on the same operands.
    let tiny = f64::from_bits(1);
    let quotients = [2f64.powi(-60), 0.2512, 1.0, 1.75, 2f64.powi(60)];
    for x in [
        tiny,
        f64::from_bits(3),
        f64::from_bits(0x000f_ffff_ffff_ffff),
        x * 2f64.powi(-1025),
        f64::MAX,
        x * 2f64.powi(1022),
    ] {
        for q in quotients {
            let y = x * q;
            if y.is_finite() && y > 0.0 {
                for (y, x) in [(y, x), (y, -x)] {
                    let (ours, reference) = (atan2(y, x), y.atan2(x));
                    assert!(
                        ulps(ours, reference) <= 1,
                        "atan2({y:e}, {x:e}) = {ours:e}, glibc {reference:e}"
                    );
                }
            }
        }
    }
    let mut random = Xorshift(0x3c6e_f372_fe94_f82b);
    for band in [-2, -3, -4] {
        let low = 2f64.powi(band);
        let high = low.tan();
        for _ in 0..300_000 {
            let x = random.uniform(1.0, 2.0);
            let y = x * random.uniform(low, high);
            for (y, x) in [(y, x), (-y, x), (y, -x)] {
                let (ours, reference) = (atan2(y, x), y.atan2(x));
                assert!(
                    ulps(ours, reference) <= 1,
                    "atan2({y:e}, {x:e}) = {ours:e}, glibc {reference:e}"
                );
            }
        }
    }
}
