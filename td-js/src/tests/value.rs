//! Values (td-js/DESIGN.md, "Values and the heap"): the NaN-boxed
//! encoding, its canonical NaN, -0 and the integer immediate.

use crate::value::Ref;
use crate::{ObjRef, StrRef, SymRef, Value, ValueKind};

const CANONICAL_NAN: u64 = 0x7FF8_0000_0000_0000;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

#[test]
fn immediates_are_distinct_and_typed() {
    let all = [Value::UNDEFINED, Value::NULL, Value::FALSE, Value::TRUE];
    let kinds = [
        ValueKind::Undefined,
        ValueKind::Null,
        ValueKind::Boolean,
        ValueKind::Boolean,
    ];
    for (i, (v, k)) in all.iter().zip(kinds).enumerate() {
        assert_eq!(v.kind(), k, "{v:?}");
        assert!(v.as_number().is_none());
        for (j, w) in all.iter().enumerate() {
            assert_eq!(i == j, v == w);
        }
    }
    assert_eq!(Value::bool(true).as_bool(), Some(true));
    assert_eq!(Value::bool(false).as_bool(), Some(false));
    assert_eq!(Value::UNDEFINED.as_bool(), None);
    assert!(Value::UNDEFINED.is_undefined() && Value::NULL.is_null());
    assert!(!Value::NULL.is_undefined() && !Value::UNDEFINED.is_null());
}

/// Every NaN, quiet or signalling, of either sign and any payload, is
/// stored as the one canonical NaN, so no payload crosses.
#[test]
fn every_nan_is_canonical() {
    let mut nans = vec![
        0x7FF8_0000_0000_0000u64,
        0x7FF8_0000_0000_0001,
        0x7FFF_FFFF_FFFF_FFFF,
        0x7FF0_0000_0000_0001, // signalling
        0x7FF4_0000_0000_0000, // signalling
        0xFFF0_0000_0000_0001, // negative signalling
        0xFFF8_0000_0000_0000, // negative quiet: the boxed range's first
        0xFFF8_0000_0000_0003, // would be `true` if it crossed
        0xFFFC_0000_0000_0007, // would be an object if it crossed
        0xFFFF_FFFF_FFFF_FFFF,
    ];
    let mut rng = Rng(0x5EED_4E41_4E00_0001);
    for _ in 0..10_000 {
        let payload = rng.next() & 0x000F_FFFF_FFFF_FFFF;
        let sign = rng.next() & (1 << 63);
        if payload != 0 {
            nans.push(sign | 0x7FF0_0000_0000_0000 | payload);
        }
    }
    for bits in nans {
        let f = f64::from_bits(bits);
        assert!(f.is_nan(), "{bits:#x}");
        let v = Value::number(f);
        assert_eq!(v.bits(), CANONICAL_NAN, "{bits:#x}");
        assert_eq!(v, Value::NAN);
        assert_eq!(v.kind(), ValueKind::Number);
        assert!(v.as_number().unwrap().is_nan());
        assert!(v.object().is_none() && v.string().is_none() && v.symbol().is_none());
    }
    // Arithmetic's NaNs too.
    assert_eq!(Value::number(f64::INFINITY - f64::INFINITY), Value::NAN);
    let zero = std::hint::black_box(0.0f64);
    assert_eq!(Value::number(zero / zero), Value::NAN);
}

/// -0 is a double with its sign; +0 the integer 0; they are not the same
/// value.
#[test]
fn negative_zero_keeps_its_sign() {
    let neg = Value::number(-0.0);
    let pos = Value::number(0.0);
    assert_eq!(neg.bits(), (-0.0f64).to_bits());
    assert_eq!(neg.as_int(), None);
    assert!(neg.as_number().unwrap().is_sign_negative());
    assert_eq!(pos, Value::int(0));
    assert_ne!(neg, pos);
}

/// An integral double in `i32` range is the integer immediate, so each
/// number has one encoding and bit equality is SameValue.
#[test]
fn integers_take_the_immediate() {
    for i in [0, 1, -1, 42, i32::MAX, i32::MIN, 1 << 30, -(1 << 30)] {
        let v = Value::number(f64::from(i));
        assert_eq!(v, Value::int(i), "{i}");
        assert_eq!(v.as_int(), Some(i));
        assert_eq!(v.as_number(), Some(f64::from(i)));
        assert!(v.is_number());
    }
    for f in [
        2_147_483_648.0,
        -2_147_483_649.0,
        0.5,
        -0.5,
        1e300,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        4_294_967_296.0,
    ] {
        let v = Value::number(f);
        assert_eq!(v.as_int(), None, "{f}");
        assert_eq!(v.bits(), f.to_bits(), "{f}");
        assert_eq!(v.as_number().unwrap().to_bits(), f.to_bits());
        assert_eq!(v.kind(), ValueKind::Number);
    }
}

/// No double but a NaN lies in the boxed range, so every other double
/// round-trips bit for bit (or as the integer it equals).
#[test]
fn doubles_round_trip() {
    let mut rng = Rng(0x5EED_D0B1_E000_0002);
    for _ in 0..200_000 {
        let f = f64::from_bits(rng.next());
        if f.is_nan() {
            continue;
        }
        let v = Value::number(f);
        assert_eq!(v.kind(), ValueKind::Number, "{f:e}");
        let back = v.as_number().unwrap();
        assert_eq!(back.to_bits(), f.to_bits(), "{f:e}");
        assert!(v.object().is_none() && v.string().is_none() && v.symbol().is_none());
    }
}

/// A reference keeps its index and generation, and names its kind.
#[test]
fn references_round_trip_and_keep_their_kind() {
    for (index, gen) in [(0, 0), (1, 1), (u32::MAX, u16::MAX), (0x1234_5678, 0xABCD)] {
        let r = Ref { index, gen };
        let o = Value::from(ObjRef(r));
        let s = Value::from(StrRef(r));
        let b = Value::from_bigint(StrRef(r));
        assert_eq!(b.kind(), ValueKind::BigInt);
        assert_eq!(b.bigint(), Some(StrRef(r)));
        assert!(s.bigint().is_none() && b.string().is_none() && s != b);
        let y = Value::from(SymRef(r));
        assert_eq!(o.object(), Some(ObjRef(r)));
        assert_eq!(s.string(), Some(StrRef(r)));
        assert_eq!(y.symbol(), Some(SymRef(r)));
        assert_eq!(o.kind(), ValueKind::Object);
        assert_eq!(s.kind(), ValueKind::String);
        assert_eq!(y.kind(), ValueKind::Symbol);
        assert!(o.string().is_none() && o.symbol().is_none() && o.as_number().is_none());
        assert!(s.object().is_none() && y.object().is_none());
        assert!(o != s && s != y && o != y);
        assert!(o.as_bool().is_none() && o.as_int().is_none() && !o.is_number());
    }
}

/// Decoding never panics, whatever the bits; the unconstructible ones
/// still decode to some kind.
#[test]
fn decoding_is_total() {
    let mut rng = Rng(0x5EED_B175_0000_0003);
    for i in 0..100_000u64 {
        let bits = if i % 2 == 0 {
            rng.next()
        } else {
            0xFFF8_0000_0000_0000 | (rng.next() & 0x0007_FFFF_FFFF_FFFF)
        };
        let v = Value::from_bits(bits);
        let _ = (v.kind(), v.as_number(), v.object(), v.string(), v.symbol());
        let _ = format!("{v:?}");
    }
}
