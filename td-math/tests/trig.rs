use td_math::f64::{acos, sin_cos, tan};

fn close(actual: f64, expected: u64, ulps: u64) {
    assert_eq!(actual.to_bits() >> 63, expected >> 63);
    assert!(
        actual.to_bits().abs_diff(expected) <= ulps,
        "{actual:e} vs {:e}",
        f64::from_bits(expected)
    );
}

// Golden results rounded once from 1792-bit fixed-point arithmetic using
// Machin's formula for pi and sine and cosine series after range reduction.
#[test]
fn quadrants_poles_and_exponent_extremes() {
    for (input, sine, cosine, tangent) in [
        (
            0x0000000000000001,
            0x0000000000000001,
            0x3ff0000000000000,
            0x0000000000000001,
        ),
        (
            0x0010000000000000,
            0x0010000000000000,
            0x3ff0000000000000,
            0x0010000000000000,
        ),
        (
            0x3fe921fb54442d17,
            0x3fe6a09e667f3bcc,
            0x3fe6a09e667f3bcd,
            0x3feffffffffffffd,
        ),
        (
            0x3fe921fb54442d18,
            0x3fe6a09e667f3bcc,
            0x3fe6a09e667f3bcd,
            0x3fefffffffffffff,
        ),
        (
            0x3fe921fb54442d19,
            0x3fe6a09e667f3bcd,
            0x3fe6a09e667f3bcc,
            0x3ff0000000000001,
        ),
        (
            0x3ff921fb54442d17,
            0x3ff0000000000000,
            0x3cb469898cc51702,
            0x4329153d9443ed0b,
        ),
        (
            0x3ff921fb54442d18,
            0x3ff0000000000000,
            0x3c91a62633145c07,
            0x434d02967c31cdb5,
        ),
        (
            0x3ff921fb54442d19,
            0x3ff0000000000000,
            0xbca72cece675d1fd,
            0xc33617a15494767a,
        ),
        (
            0x40cfffffffffffff,
            0xbfe1eb0412ba1af6,
            0xbfea835a25aa11ae,
            0x3fe5a04d6e15682a,
        ),
        (
            0x40d0000000000000,
            0xbfe1eb0412ba4ffd,
            0xbfea835a25a9edd8,
            0x3fe5a04d6e15c565,
        ),
        (
            0x40d0000000000001,
            0xbfe1eb0412baba0b,
            0xbfea835a25a9a62c,
            0x3fe5a04d6e167fdb,
        ),
        (
            0x40991bb2d56f1c0c,
            0xbff0000000000000,
            0xbd50086f2a61e5bc,
            0x428fef2a8aec31fc,
        ),
        (
            0x40991bb2d56f1c0d,
            0xbff0000000000000,
            0xbcc0de54c3cb77f0,
            0x431e5a3b3cedeca0,
        ),
        (
            0x40991bb2d56f1c0e,
            0xbff0000000000000,
            0x3d4fef21ab3c3488,
            0xc29008739ee9dc58,
        ),
        (
            0xd0dd33b567bedb43,
            0x3f4aa19cef9d5938,
            0x3fefffff4eb18438,
            0x3f4aa19d832c9968,
        ),
        (
            0xe5a4d9c11191b718,
            0x3fefffff46f8eaa7,
            0x3f4b34791a9f3ac8,
            0x4092d1f0e68caa1d,
        ),
        (
            0x537dee8f009b85cf,
            0x3fe6650c7bf9c09b,
            0x3fe6db9513fdce3b,
            0x3fef5a0eaf5bd2c0,
        ),
        (
            0x7e70000000000000,
            0xbfc460b8ae1c886e,
            0x3fef9785160c8815,
            0xbfc4a41d560c08cc,
        ),
        (
            0x7fefffffffffffff,
            0x3f7452fc98b34e97,
            0xbfefffe62ecfab75,
            0xbf74530cfe729484,
        ),
    ] {
        let x = f64::from_bits(input);
        let (s, c) = sin_cos(x);
        close(s, sine, 3);
        close(c, cosine, 3);
        close(tan(x), tangent, 4);
    }
}

// Independent acos reference: 2 atan(sqrt((1-x)/(1+x))) for x >= 0.
#[test]
fn inverse_cosine_near_endpoints_and_kernel_boundary() {
    for (input, angle) in [
        (0xbff0000000000000, 0x400921fb54442d18),
        (0xbfefffffffffffff, 0x400921fb52442d18),
        (0xbfe0000000000000, 0x4000c152382d7366),
        (0xbfdfa7399858ed69, 0x4000b487d3d88a73),
        (0x0000000000000000, 0x3ff921fb54442d18),
        (0x3fe0000000000000, 0x3ff0c152382d7366),
        (0x3fe0000000000001, 0x3ff0c152382d7365),
        (0x3fefffffffffffff, 0x3e50000000000000),
        (0x3ff0000000000000, 0x0000000000000000),
    ] {
        close(acos(f64::from_bits(input)), angle, 2);
    }
}

#[test]
fn special_values_and_binary32_widening() {
    for x in [-0.0_f64, 0.0] {
        assert_eq!(sin_cos(x).0.to_bits(), x.to_bits());
        assert_eq!(sin_cos(x).1, 1.0);
        assert_eq!(tan(x).to_bits(), x.to_bits());
    }
    for x in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        let (s, c) = sin_cos(x);
        assert!(s.is_nan() && c.is_nan() && tan(x).is_nan());
    }
    for x in [1.0_f64.next_up(), (-1.0_f64).next_down(), f64::NAN] {
        assert!(acos(x).is_nan());
    }
    for x in [f32::MAX, -0.0, 1.0, f32::from_bits(1)] {
        let (s, c) = f64::from(x).sin_cos();
        assert_eq!(td_math::f32::sin_cos(x), (s as f32, c as f32));
        assert_eq!(
            td_math::f32::tan(x).to_bits(),
            (f64::from(x).tan() as f32).to_bits()
        );
    }
}
