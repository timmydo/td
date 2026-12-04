use td_math::f64::{ceil, floor, fract, round};
fn check(value: f64) {
    for (actual, expected) in [
        (floor(value), value.floor()),
        (ceil(value), value.ceil()),
        (round(value), value.round()),
        (fract(value), value.fract()),
    ] {
        if expected.is_nan() {
            assert!(actual.is_nan());
        } else {
            assert_eq!(actual.to_bits(), expected.to_bits(), "{value}");
        }
    }
}

#[test]
fn layout_units_and_adjacent_values_match_float_rounding() {
    for magnitude in [
        0.0_f64,
        0.5,
        1.0,
        1.5,
        63.5,
        64.0,
        64.5,
        1_000_000_000.0 * 64.0 + 0.5,
        (1_u64 << 52) as f64 - 0.5,
        (1_u64 << 52) as f64,
        f64::MAX,
        f64::INFINITY,
        f64::NAN,
    ] {
        for value in [magnitude.next_down(), magnitude, magnitude.next_up()] {
            check(value);
            check(-value);
        }
    }
}
