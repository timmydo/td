//! Whole pixels and 1/64-pixel layout units.

fn trunc(value: f64) -> f64 {
    // At 2^52 and above every finite binary64 magnitude is integral.
    if value.abs() < (1u64 << 52) as f64 {
        (value as i64 as f64).copysign(value)
    } else {
        value
    }
}

pub(super) fn floor(value: f64) -> f64 {
    let whole = trunc(value);
    if value < whole {
        whole - 1.0
    } else {
        whole
    }
}

pub(super) fn ceil(value: f64) -> f64 {
    -floor(-value)
}

pub(super) fn nearest(value: f64) -> f64 {
    let whole = trunc(value);
    if (value - whole).abs() >= 0.5 {
        whole + 1.0_f64.copysign(value)
    } else {
        whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(value: f64) {
        for (actual, expected) in [
            (floor(value), value.floor()),
            (ceil(value), value.ceil()),
            (nearest(value), value.round()),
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
            super::super::MAX_COORDINATE * 64.0 + 0.5,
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
}
