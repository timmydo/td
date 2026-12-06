//! Pure Ed448 with an empty context (RFC 8032 §5.2).
use crate::bignum::{less_mask, select, Modulus};
use crate::{ct, keccak::Shake256, Refused};
use std::sync::LazyLock;

type Words = [u64; 7];
pub const KEY_LEN: usize = 57;
pub const SIGNATURE_LEN: usize = 114;
const DOM: &[u8] = b"SigEd448\x00\x00";
const P: Words = [
    0xffffffffffffffff,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0xfffffffeffffffff,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0xffffffffffffffff,
];
const L: Words = [
    0x2378c292ab5844f3,
    0x216cc2728dc58f55,
    0xc44edb49aed63690,
    0xffffffff7cca23e9,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x3fffffffffffffff,
];
const SQRT_EXP: Words = [
    0x0000000000000000,
    0x0000000000000000,
    0x0000000000000000,
    0xffffffffc0000000,
    0xffffffffffffffff,
    0xffffffffffffffff,
    0x3fffffffffffffff,
];
static FIELD: LazyLock<Modulus<7>> = LazyLock::new(|| Modulus::new(P));
static ORDER: LazyLock<Modulus<7>> = LazyLock::new(|| Modulus::new(L));
static D: LazyLock<Words> =
    LazyLock::new(|| FIELD.sub(&[0; 7], &FIELD.enter(&[39081, 0, 0, 0, 0, 0, 0])));
static BASE: LazyLock<Point> = LazyLock::new(|| Point {
    x: FIELD.enter(&[
        0x2626a82bc70cc05e,
        0x433b80e18b00938e,
        0x12ae1af72ab66511,
        0xea6de324a3d3a464,
        0x9e146570470f1767,
        0x221d15a622bf36da,
        0x4f1970c66bed0ded,
    ]),
    y: FIELD.enter(&[
        0x9808795bf230fa14,
        0xfdbd132c4ed7c8ad,
        0x3ad3ff1ce67c39c4,
        0x87789c1e05a0c2d7,
        0x4bea73736ca39840,
        0x8876203756c9c762,
        0x693f46716eb6bc24,
    ]),
    z: FIELD.one,
});

#[derive(Clone, Copy)]
struct Point {
    x: Words,
    y: Words,
    z: Words,
}

impl Point {
    fn identity() -> Self {
        Self {
            x: [0; 7],
            y: FIELD.one,
            z: FIELD.one,
        }
    }

    // Complete projective formulas for untwisted Edwards curves, RFC 8032 §5.2.4.
    fn add(&self, other: &Self) -> Self {
        let f = &*FIELD;
        let a = f.mul(&self.z, &other.z);
        let b = f.mul(&a, &a);
        let c = f.mul(&self.x, &other.x);
        let d = f.mul(&self.y, &other.y);
        let e = f.mul(&D, &f.mul(&c, &d));
        let minus = f.sub(&b, &e);
        let plus = f.add(&b, &e);
        let h = f.mul(&f.add(&self.x, &self.y), &f.add(&other.x, &other.y));
        Self {
            x: f.mul(&f.mul(&a, &minus), &f.sub(&f.sub(&h, &c), &d)),
            y: f.mul(&f.mul(&a, &plus), &f.sub(&d, &c)),
            z: f.mul(&minus, &plus),
        }
    }

    fn double(&self) -> Self {
        let f = &*FIELD;
        let sum = f.add(&self.x, &self.y);
        let b = f.mul(&sum, &sum);
        let c = f.mul(&self.x, &self.x);
        let d = f.mul(&self.y, &self.y);
        let e = f.add(&c, &d);
        let h = f.mul(&self.z, &self.z);
        let j = f.sub(&e, &f.add(&h, &h));
        Self {
            x: f.mul(&f.sub(&b, &e), &j),
            y: f.mul(&e, &f.sub(&c, &d)),
            z: f.mul(&e, &j),
        }
    }

    fn times(&self, scalar: &Words) -> Self {
        let mut result = Self::identity();
        for &word in scalar.iter().rev() {
            for bit in (0..64).rev() {
                result = result.double();
                let added = result.add(self);
                let mask = ((word >> bit) & 1).wrapping_neg();
                select(&mut result.x, &added.x, mask);
                select(&mut result.y, &added.y, mask);
                select(&mut result.z, &added.z, mask);
            }
        }
        result
    }

    fn equal(&self, other: &Self) -> bool {
        let f = &*FIELD;
        f.mul(&self.x, &other.z) == f.mul(&other.x, &self.z)
            && f.mul(&self.y, &other.z) == f.mul(&other.y, &self.z)
    }

    fn encode(&self) -> [u8; KEY_LEN] {
        let f = &*FIELD;
        let inv = f.invert(&self.z);
        let [x, ..] = f.leave(&f.mul(&self.x, &inv));
        encode(&f.leave(&f.mul(&self.y, &inv)), ((x & 1) as u8) << 7)
    }

    fn decode(bytes: &[u8; KEY_LEN]) -> Result<Self, Refused> {
        let (&sign, y) = bytes.split_last().ok_or(Refused)?;
        let words = read_words(y);
        if sign & 127 != 0 || less_mask(&words, &P) == 0 {
            return Err(Refused);
        }
        let f = &*FIELD;
        let y = f.enter(&words);
        let yy = f.mul(&y, &y);
        let u = f.sub(&yy, &f.one);
        let v = f.sub(&f.mul(&D, &yy), &f.one);
        let mut x = f.pow(&f.mul(&u, &f.invert(&v)), &SQRT_EXP);
        if f.mul(&v, &f.mul(&x, &x)) != u || (x == [0; 7] && sign != 0) {
            return Err(Refused);
        }
        let [low, ..] = f.leave(&x);
        if low & 1 != u64::from(sign >> 7) {
            x = f.sub(&[0; 7], &x);
        }
        Ok(Self { x, y, z: f.one })
    }
}

fn read_words(bytes: &[u8]) -> Words {
    let mut out = [0; 7];
    for (word, chunk) in out.iter_mut().zip(bytes.chunks(8)) {
        for (i, &byte) in chunk.iter().enumerate() {
            *word |= u64::from(byte) << (8 * i);
        }
    }
    out
}

fn encode(words: &Words, high: u8) -> [u8; KEY_LEN] {
    let mut out = [0; KEY_LEN];
    let (bytes, last) = out.split_at_mut(56);
    for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *chunk = word.to_le_bytes();
    }
    last.fill(high);
    out
}

fn hash(parts: &[&[u8]]) -> [u8; 114] {
    let mut shake = Shake256::new();
    for p in parts {
        shake.absorb(p);
    }
    let mut out = [0; 114];
    shake.squeeze(&mut out);
    out
}

// Horner reduction by 2^64, from the most significant limb.
fn reduce(bytes: &[u8]) -> Words {
    let order = &*ORDER;
    let radix = order.enter(&[0, 1, 0, 0, 0, 0, 0]);
    let mut value = [0; 7];
    for chunk in bytes.chunks(8).rev() {
        value = order.add(&order.mul(&value, &radix), &order.enter(&read_words(chunk)));
    }
    order.leave(&value)
}

struct Expanded {
    scalar: Words,
    prefix: [u8; 57],
}
impl Drop for Expanded {
    fn drop(&mut self) {
        ct::zero_words(&mut self.scalar);
        ct::zero(&mut self.prefix);
    }
}

impl Expanded {
    fn new(seed: &[u8; KEY_LEN]) -> Self {
        let mut h = hash(&[seed]);
        let (lower, upper) = h.split_at_mut(57);
        if let [first, .., penultimate, last] = lower {
            *first &= 252;
            *penultimate |= 128;
            *last = 0;
        }
        let scalar = read_words(lower);
        let mut prefix = [0; 57];
        prefix.copy_from_slice(upper);
        ct::zero(&mut h);
        Self { scalar, prefix }
    }
}

pub fn public_key(seed: &[u8; KEY_LEN]) -> [u8; KEY_LEN] {
    BASE.times(&Expanded::new(seed).scalar).encode()
}

pub fn sign(seed: &[u8; KEY_LEN], message: &[u8]) -> [u8; SIGNATURE_LEN] {
    let expanded = Expanded::new(seed);
    let public = BASE.times(&expanded.scalar).encode();
    let mut wide = hash(&[DOM, &expanded.prefix, message]);
    let mut nonce = reduce(&wide);
    ct::zero(&mut wide);
    let r = BASE.times(&nonce).encode();
    let k = reduce(&hash(&[DOM, &r, &public, message]));
    let o = &*ORDER;
    let mut secret = o.enter(&expanded.scalar);
    let mut product = o.mul(&o.enter(&k), &secret);
    let s = o.leave(&o.add(&o.enter(&nonce), &product));
    ct::zero_words(&mut nonce);
    ct::zero_words(&mut secret);
    ct::zero_words(&mut product);
    let mut signature = [0; SIGNATURE_LEN];
    let (first, second) = signature.split_at_mut(KEY_LEN);
    first.copy_from_slice(&r);
    second.copy_from_slice(&encode(&s, 0));
    signature
}

fn public_point(public: &[u8; KEY_LEN]) -> Result<Point, Refused> {
    let point = Point::decode(public)?;
    if point.equal(&Point::identity()) || !point.times(&L).equal(&Point::identity()) {
        return Err(Refused);
    }
    Ok(point)
}

pub fn validate_public(public: &[u8; KEY_LEN]) -> Result<(), Refused> {
    public_point(public).map(drop)
}

pub fn verify(
    public: &[u8; KEY_LEN],
    message: &[u8],
    sig: &[u8; SIGNATURE_LEN],
) -> Result<(), Refused> {
    let (r, s) = sig.split_at(KEY_LEN);
    let point = public_point(public)?;
    let r_point = Point::decode(r.try_into().map_err(|_| Refused)?)?;
    let (&high, low) = s.split_last().ok_or(Refused)?;
    let s = read_words(low);
    if high != 0 || less_mask(&s, &L) == 0 {
        return Err(Refused);
    }
    let k = reduce(&hash(&[DOM, r, public, message]));
    if !BASE.times(&s).equal(&r_point.add(&point.times(&k))) {
        return Err(Refused);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_rejects_non_square_and_reserved_bits() {
        let mut bytes = [0; KEY_LEN];
        bytes[0] = 2;
        assert!(Point::decode(&bytes).is_err());
        let mut bytes = BASE.encode();
        bytes[56] |= 1;
        assert!(Point::decode(&bytes).is_err());
    }
}
