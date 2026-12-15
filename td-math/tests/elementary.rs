use td_math::f64 as m;

#[test]
fn elementary_edges_and_exponents() {
    type Unary = fn(f64) -> f64;
    let functions: &[(Unary, Unary, &str)] = &[
        (m::asin, f64::asin, "asin"),
        (m::log1p, f64::ln_1p, "log1p"),
        (m::log2, f64::log2, "log2"),
        (m::expm1, f64::exp_m1, "expm1"),
        (m::cbrt, f64::cbrt, "cbrt"),
        (m::sinh, f64::sinh, "sinh"),
        (m::cosh, f64::cosh, "cosh"),
        (m::tanh, f64::tanh, "tanh"),
        (m::asinh, f64::asinh, "asinh"),
        (m::acosh, f64::acosh, "acosh"),
        (m::atanh, |x| x.abs().atanh().copysign(x), "atanh"),
    ];
    for &(ours, reference, name) in functions {
        let mut seed = 23u64;
        let random = (0..10000).map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            f64::from_bits(seed)
        });
        let edges = [
            0.5_f64,
            22.0,
            709.0,
            f64::from_bits(0x4086_33ce_8fb9_f87d),
            1e-16,
            0.25,
            19.06,
            1e16,
            f64::EPSILON * 0.5,
            f64::EPSILON * 0.25,
        ]
        .into_iter()
        .flat_map(|x| [x.next_down(), x, x.next_up()]);
        let finite = (1..10000).flat_map(|i| {
            let t = f64::from(i) / 10000.0;
            [t, t * 22.0, t * 711.0]
        });
        for x in [
            0.0,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            0.5,
            1.0f64.next_down(),
            1.0,
            1.0f64.next_up(),
            2.0,
            8.0,
            22.0,
            710.0,
            711.0,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
        ]
        .into_iter()
        .chain(random)
        .chain(edges)
        .chain(finite)
        {
            for v in [x, -x] {
                let got = ours(v);
                let want = reference(v);
                if want.is_nan() {
                    assert!(got.is_nan(), "{name}({v})");
                    continue;
                }
                let bound = if want == 0.0 || !want.is_finite() {
                    0
                } else {
                    4
                };
                assert!(
                    got.is_finite() == want.is_finite()
                        && got.to_bits().abs_diff(want.to_bits()) <= bound,
                    "{name}({v:e})={got:e}, expected {want:e}"
                );
            }
        }
    }
    for i in -1074..=1023 {
        let x = if i < -1022 {
            f64::from_bits(1 << (i + 1074))
        } else {
            f64::from_bits(((i + 1023) as u64) << 52)
        };
        assert_eq!(m::log2(x), f64::from(i));
    }
    assert_eq!(m::cbrt(-27.0), -3.0);
}
