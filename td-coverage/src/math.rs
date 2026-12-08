//! The float arithmetic `coverage` and `stroke` take through
//! `crate::math`, over td-math: core has no rounding or roots. The
//! compositor and the recipe evaluator, which mount `coverage.rs` and
//! link std, mount `std_math.rs` at the same name instead; a test holds
//! the two to the same functions.

pub fn floor32(value: f32) -> f32 {
    // Exact both ways: every binary32 is a binary64.
    td_math::f64::floor(f64::from(value)) as f32
}

pub fn ceil32(value: f32) -> f32 {
    td_math::f64::ceil(f64::from(value)) as f32
}

pub fn round32(value: f32) -> f32 {
    td_math::f64::round(f64::from(value)) as f32
}

pub fn sqrt32(value: f32) -> f32 {
    td_math::f32::sqrt(value)
}

pub fn floor(value: f64) -> f64 {
    td_math::f64::floor(value)
}

pub fn ceil(value: f64) -> f64 {
    td_math::f64::ceil(value)
}

pub fn sqrt(value: f64) -> f64 {
    td_math::f64::sqrt(value)
}

/// `√(x² + y²)` as std's `hypot` gives it: scaled by the larger magnitude
/// so neither square overflows nor underflows for any finite operands
/// (a stroke's map may hold entries near binary64's ends); infinite if
/// either is, whatever the other; NaN if one is and neither is infinite.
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
    big * td_math::f64::sqrt(1.0 + ratio * ratio)
}

/// The remainder of `value` by `by`, as std's `rem_euclid` has it: `%`,
/// exact, then moved up by `|by|` where negative.
pub fn rem_euclid(value: f64, by: f64) -> f64 {
    let r = value % by;
    if r < 0.0 {
        r + by.abs()
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values at binary64's ends and between: zeros, subnormals, the
    /// largest and smallest normals, ordinary magnitudes, infinities and
    /// NaN.
    const EDGES: &[f64] = &[
        0.0,
        -0.0,
        5e-324,
        1e-310,
        f64::MIN_POSITIVE,
        1e-200,
        1e-162,
        0.5,
        1.0,
        3.0,
        4.0,
        1e9,
        1.34e154,
        1e200,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];

    /// Within two units in the last place of std's, or the same class.
    fn near(ours: f64, std: f64) -> bool {
        if std.is_nan() || std.is_infinite() || std == 0.0 {
            return ours.to_bits() == std.to_bits() || (ours.is_nan() && std.is_nan());
        }
        (ours - std).abs() <= 2.0 * f64::EPSILON * std.abs()
    }

    #[test]
    fn hypot_is_stds_at_every_magnitude() {
        for &x in EDGES {
            for &y in EDGES {
                for (x, y) in [(x, y), (-x, y), (x, -y)] {
                    let (ours, std) = (hypot(x, y), x.hypot(y));
                    assert!(
                        near(ours, std),
                        "hypot({x:e}, {y:e}): {ours:e} against {std:e}"
                    );
                }
            }
        }
        // A map scaled to binary64's ends neither overflows nor vanishes.
        assert_eq!(hypot(1e200, 1e200), 1e200f64.hypot(1e200));
        assert!(hypot(1e-200, 1e-200) > 0.0);
    }

    #[test]
    fn the_rest_are_stds() {
        for &v in EDGES {
            for v in [v, -v] {
                assert_eq!(floor(v).to_bits(), v.floor().to_bits(), "floor {v:e}");
                assert_eq!(ceil(v).to_bits(), v.ceil().to_bits(), "ceil {v:e}");
                assert!(
                    sqrt(v).to_bits() == v.sqrt().to_bits() || v.sqrt().is_nan(),
                    "sqrt {v:e}"
                );
                let w = v as f32;
                assert_eq!(floor32(w).to_bits(), w.floor().to_bits(), "floor32 {w:e}");
                assert_eq!(ceil32(w).to_bits(), w.ceil().to_bits(), "ceil32 {w:e}");
                assert_eq!(round32(w).to_bits(), w.round().to_bits(), "round32 {w:e}");
                assert!(
                    sqrt32(w).to_bits() == w.sqrt().to_bits() || w.sqrt().is_nan(),
                    "sqrt32 {w:e}"
                );
                for by in [1.0, 3.5, 1e-3, 1e30] {
                    let (ours, std) = (rem_euclid(v, by), v.rem_euclid(by));
                    assert!(
                        ours.to_bits() == std.to_bits() || std.is_nan(),
                        "rem {v:e} {by:e}"
                    );
                }
            }
        }
        // Halves round away from zero, as std's.
        for w in [0.5f32, 1.5, 2.5, -0.5, -2.5, 8_388_607.5] {
            assert_eq!(round32(w), w.round(), "{w}");
        }
    }
}
