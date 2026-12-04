#[path = "../src/soft.rs"]
mod soft;

use td_math::f64::sqrt;
#[test]
fn roots_match_binary64_across_exponents_and_rounding_boundaries() {
    for exponent in 0..=2046_u64 {
        let base = exponent << 52;
        for fraction in [0, 1, 2, 1 << 51, (1 << 52) - 2, (1 << 52) - 1] {
            let value = f64::from_bits(base | fraction);
            assert_eq!(sqrt(value).to_bits(), value.sqrt().to_bits(), "{value:e}");
            assert_eq!(sqrt(value).to_bits(), soft::sqrt64(value).to_bits());
        }
    }
    for value in [0.0, -0.0, 2.0, 4.0, 9.0, f64::INFINITY] {
        for x in [value.next_down(), value, value.next_up()] {
            if x >= 0.0 {
                assert_eq!(sqrt(x).to_bits(), x.sqrt().to_bits());
                assert_eq!(sqrt(x).to_bits(), soft::sqrt64(x).to_bits());
            }
        }
    }
    for value in [
        -1.0,
        -f64::from_bits(1),
        f64::NEG_INFINITY,
        f64::NAN,
        f64::from_bits(0x7ff0_0000_0000_0001),
    ] {
        assert!(sqrt(value).is_nan() && soft::sqrt64(value).is_nan());
    }
}

#[test]
fn binary32_exponent_edges() {
    for exponent in 0..=254_u32 {
        for fraction in [0, 1, 2, 1 << 22, (1 << 23) - 2, (1 << 23) - 1] {
            let value = f32::from_bits((exponent << 23) | fraction);
            assert_eq!(td_math::f32::sqrt(value).to_bits(), value.sqrt().to_bits());
            assert_eq!(
                td_math::f32::sqrt(value).to_bits(),
                soft::sqrt32(value).to_bits()
            );
        }
    }
    for value in [-0.0_f32, f32::INFINITY] {
        assert_eq!(td_math::f32::sqrt(value).to_bits(), value.to_bits());
        assert_eq!(soft::sqrt32(value).to_bits(), value.to_bits());
    }
    for value in [
        -1.0_f32,
        -f32::from_bits(1),
        f32::NEG_INFINITY,
        f32::NAN,
        f32::from_bits(0x7f80_0001),
    ] {
        assert!(td_math::f32::sqrt(value).is_nan() && soft::sqrt32(value).is_nan());
    }
}
