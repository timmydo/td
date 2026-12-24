//! Streamlined NTRU Prime, round 3, sections 2.3, 2.4 and 3.
//! All polynomial addresses and loop bounds are public. Only key generation
//! retries, discarding a non-invertible draw before sampling the private f.

use crate::ct;
use crate::keccak::Shake256;
use crate::sha::{Digest, Sha512};

const P: usize = 761;
const Q: i32 = 4591;
const HALF: i32 = (Q - 1) / 2;
const W: usize = 286;
const SMALL: usize = P.div_ceil(4);
const ROUNDED: usize = 1007;
pub const PUBLIC_LEN: usize = 1158;
pub const CIPHER_LEN: usize = ROUNDED + 32;
/// Packed f, inverse g, and implicit-rejection randomness. The caller keeps
/// the corresponding public key beside this ephemeral private key.
pub const SECRET_LEN: usize = 3 * SMALL;
type Poly = [i32; P];

fn clear<T: Default>(values: &mut [T]) {
    values.fill_with(T::default);
    std::hint::black_box(values);
}

fn center<const M: i32>(x: i32) -> i32 {
    let r = x % M;
    let positive = r + ((r >> 31) & M);
    positive - (M & -i32::from(positive > M / 2))
}

// One operand is always ternary. Even after folding x^P = x + 1
// every accumulator fits i32.
fn multiply<const M: i32>(a: &Poly, small: &Poly) -> Poly {
    let mut coefficients = [0; 2 * P - 1];
    for (i, x) in a.iter().enumerate() {
        for (sum, y) in coefficients.iter_mut().skip(i).zip(small) {
            *sum += x * y;
        }
    }
    let (low, high) = coefficients.split_at_mut(P);
    for (sum, high) in low.iter_mut().zip(high.iter()) {
        *sum += high;
    }
    for (sum, high) in low.iter_mut().skip(1).zip(high.iter()) {
        *sum += high;
    }
    let mut out = [0; P];
    for (out, x) in out.iter_mut().zip(low) {
        *out = center::<M>(*x);
    }
    clear(&mut coefficients);
    out
}

fn masked_swap(a: &mut [i32], b: &mut [i32], mask: i32) {
    for (a, b) in a.iter_mut().zip(b) {
        let change = (*a ^ *b) & mask;
        *a ^= change;
        *b ^= change;
    }
}

// Fixed-count polynomial divsteps on reversed coefficients. v and r
// track the input's multipliers as f and g lose one degree per step.
fn inverse<const M: i32>(input: &Poly) -> (Poly, bool) {
    let mut f = [0; P + 1];
    f[0] = 1;
    f[P - 1] = -1;
    f[P] = -1;
    let mut g = [0; P + 1];
    for (dst, src) in g.iter_mut().zip(input.iter().rev()) {
        *dst = *src;
    }
    let mut v = [0; P + 1];
    let mut r = [0; P + 1];
    r[0] = 1;
    let mut delta: i32 = 1;
    for _ in 0..2 * P - 1 {
        v.rotate_right(1);
        v[0] = 0;
        let swap = std::hint::black_box(-i32::from((delta > 0) & (g[0] != 0)));
        delta = 1 + (delta ^ ((delta ^ -delta) & swap));
        masked_swap(&mut f, &mut g, swap);
        masked_swap(&mut v, &mut r, swap);
        let (lead, other) = (f[0], g[0]);
        for (g, f) in g.iter_mut().zip(&f) {
            *g = center::<M>(lead * *g - other * *f);
        }
        for (r, v) in r.iter_mut().zip(&v) {
            *r = center::<M>(lead * *r - other * *v);
        }
        g.rotate_left(1);
        g[P] = 0;
    }
    // Fermat inversion; exponent and branches are public.
    let mut factor = f[0];
    let mut scale = 1;
    let mut exponent = M - 2;
    while exponent != 0 {
        if exponent & 1 != 0 {
            scale = center::<M>(scale * factor);
        }
        factor = center::<M>(factor * factor);
        exponent >>= 1;
    }
    let mut out = [0; P];
    for (out, v) in out.iter_mut().rev().zip(&v) {
        *out = center::<M>(scale * v);
    }
    for work in [&mut f, &mut g, &mut v, &mut r] {
        clear(work);
    }
    (out, delta == 0)
}

fn generator(seed: &[u8; 32], domain: &[u8]) -> Shake256 {
    let mut stream = Shake256::new();
    stream.absorb(domain);
    stream.absorb(seed);
    stream
}

fn word(stream: &mut Shake256) -> u32 {
    let mut bytes = [0; 4];
    stream.squeeze(&mut bytes);
    u32::from_le_bytes(bytes)
}

fn short(stream: &mut Shake256) -> Poly {
    // Sort tagged random words with a bitonic sorting network. Padding
    // sorts after every real tag (the low two bits of a tag are 0,1,2).
    let mut tags = [u32::MAX; 1024];
    for (i, tag) in tags.iter_mut().take(P).enumerate() {
        let random = word(stream);
        *tag = if i < W {
            random & !1
        } else {
            (random & !3) | 1
        };
    }
    let mut width = 2;
    while width <= tags.len() {
        let mut distance = width / 2;
        while distance > 0 {
            for (block, group) in tags.chunks_exact_mut(2 * distance).enumerate() {
                let ascending = (block * 2 * distance) & width == 0;
                let (left, right) = group.split_at_mut(distance);
                for (a, b) in left.iter_mut().zip(right) {
                    // Keep the compiler from branching around an unselected swap.
                    let mask =
                        std::hint::black_box(0u32.wrapping_sub(u32::from((*a > *b) == ascending)));
                    let change = (*a ^ *b) & mask;
                    *a ^= change;
                    *b ^= change;
                }
            }
            distance /= 2;
        }
        width *= 2;
    }
    let mut out = [0; P];
    for (out, tag) in out.iter_mut().zip(&tags) {
        *out = (tag & 3) as i32 - 1;
    }
    clear(&mut tags);
    out
}

fn pack_small(poly: &Poly, bytes: &mut [u8]) {
    for (byte, part) in bytes.iter_mut().zip(poly.chunks(4)) {
        *byte = 0;
        for (i, x) in part.iter().enumerate() {
            *byte |= ((x + 1) as u8) << (2 * i);
        }
    }
}

fn unpack_small(bytes: &[u8]) -> Poly {
    let mut out = [0; P];
    for (part, byte) in out.chunks_mut(4).zip(bytes) {
        for (i, x) in part.iter_mut().enumerate() {
            *x = i32::from((byte >> (2 * i)) & 3) - 1;
        }
    }
    out
}

// A fixed mixed-radix encoding schedule (specification figures 1 and 2).
// Combining two digits emits their low bytes and keeps one smaller digit.
// Decoding walks precisely the same schedule in reverse.
#[derive(Clone, Copy)]
struct Join {
    left: usize,
    right: usize,
    left_mod: u32,
    right_mod: u32,
    offset: usize,
    bytes: usize,
}

struct Layout {
    joins: [Join; P - 1],
    tail_offset: usize,
    tail_mod: u32,
}

const fn layout(modulus: u32) -> Layout {
    let empty = Join {
        left: 0,
        right: 0,
        left_mod: 0,
        right_mod: 0,
        offset: 0,
        bytes: 0,
    };
    let mut joins = [empty; P - 1];
    let mut moduli = [modulus; P];
    let mut offset = 0;
    let mut index = 0;
    let mut stride = 1;
    while stride < P {
        let mut left = 0;
        while left + stride < P {
            let right = left + stride;
            let (_, rest) = moduli.split_at_mut(left);
            let (first, second) = rest.split_at_mut(stride);
            let ([left_mod, ..], [right_mod, ..]) = (first, second) else {
                break;
            };
            let mut product = *left_mod * *right_mod;
            let mut bytes = 0;
            while product >= 16384 {
                product = product.div_ceil(256);
                bytes += 1;
            }
            let (_, remaining) = joins.split_at_mut(index);
            let [join, ..] = remaining else { break };
            *join = Join {
                left,
                right,
                left_mod: *left_mod,
                right_mod: *right_mod,
                offset,
                bytes,
            };
            index += 1;
            offset += bytes;
            *left_mod = product;
            left += 2 * stride;
        }
        stride *= 2;
    }
    Layout {
        joins,
        tail_offset: offset,
        tail_mod: moduli[0],
    }
}

static PUBLIC_LAYOUT: Layout = layout(Q as u32);
static ROUNDED_LAYOUT: Layout = layout((Q as u32).div_ceil(3));

impl Layout {
    fn encode(&self, digits: &mut Poly, output: &mut [u8]) {
        for join in &self.joins {
            let right = digits.get(join.right).copied().unwrap_or_default() as u32;
            if let Some(left) = digits.get_mut(join.left) {
                let value = *left as u32 + right * join.left_mod;
                for (out, byte) in output
                    .iter_mut()
                    .skip(join.offset)
                    .take(join.bytes)
                    .zip(value.to_le_bytes())
                {
                    *out = byte;
                }
                *left = (value >> (8 * join.bytes)) as i32;
            }
        }
        for (out, byte) in output
            .iter_mut()
            .skip(self.tail_offset)
            .zip(digits[0].to_le_bytes())
        {
            *out = byte;
        }
    }

    // The bytes being decoded (peer public key or ciphertext) are public.
    fn decode(&self, input: &[u8]) -> Poly {
        let read = |offset: usize, count| {
            input
                .iter()
                .skip(offset)
                .take(count)
                .enumerate()
                .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (8 * i)))
        };
        let mut digits = [0; P];
        digits[0] = (read(self.tail_offset, 2) % self.tail_mod) as i32;
        for join in self.joins.iter().rev() {
            let upper = digits.get(join.left).copied().unwrap_or_default() as u32;
            let value = (upper << (8 * join.bytes)) | read(join.offset, join.bytes);
            if let Some(left) = digits.get_mut(join.left) {
                *left = (value % join.left_mod) as i32;
            }
            if let Some(right) = digits.get_mut(join.right) {
                *right = (value / join.left_mod % join.right_mod) as i32;
            }
        }
        digits
    }
}

fn hash(domain: u8, parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha512::new();
    h.update(&[domain]);
    for part in parts {
        h.update(part);
    }
    let mut digest = h.finalize();
    let mut out = [0; 32];
    for (a, b) in out.iter_mut().zip(&digest) {
        *a = *b;
    }
    ct::zero(&mut digest);
    out
}

/// Both APIs that sample polynomials require an independent random seed on
/// each call. SHAKE expands it locally, including any rejected g draws.
pub fn keygen(seed: &[u8; 32], public: &mut [u8; PUBLIC_LEN], secret: &mut [u8; SECRET_LEN]) {
    let mut stream = generator(seed, b"sntrup761 keygen");
    let (mut g, mut inverse_g) = loop {
        let mut g =
            std::array::from_fn(|_| (((word(&mut stream) & 0x3fffffff) * 3) >> 30) as i32 - 1);
        let (mut v, invertible) = inverse::<3>(&g);
        if invertible {
            break (g, v);
        }
        clear(&mut g);
        clear(&mut v);
    };
    let mut f = short(&mut stream);
    let (packed_f, rest) = secret.split_at_mut(SMALL);
    let (packed_v, rho) = rest.split_at_mut(SMALL);
    pack_small(&f, packed_f);
    pack_small(&inverse_g, packed_v);
    clear(&mut inverse_g);
    for c in &mut f {
        *c *= 3;
    }
    let (mut inverse_3f, _) = inverse::<Q>(&f);
    clear(&mut f);
    let mut h = multiply::<Q>(&inverse_3f, &g).map(|c| c + HALF);
    clear(&mut inverse_3f);
    clear(&mut g);
    PUBLIC_LAYOUT.encode(&mut h, public);
    stream.squeeze(rho);
}

fn encrypt(public: &[u8; PUBLIC_LEN], r: &Poly, ciphertext: &mut [u8; CIPHER_LEN]) -> [u8; 32] {
    let h = PUBLIC_LAYOUT.decode(public).map(|c| c - HALF);
    let mut rounded = multiply::<Q>(&h, r).map(|c| (c - center::<3>(c) + HALF) / 3);
    let (body, confirm) = ciphertext.split_at_mut(ROUNDED);
    ROUNDED_LAYOUT.encode(&mut rounded, body);
    let mut packed = [0; SMALL];
    pack_small(r, &mut packed);
    let r_hash = hash(3, &[&packed]);
    ct::zero(&mut packed);
    confirm.copy_from_slice(&hash(2, &[&r_hash, &hash(4, &[public])]));
    r_hash
}

pub fn encaps(
    public: &[u8; PUBLIC_LEN],
    seed: &[u8; 32],
    ciphertext: &mut [u8; CIPHER_LEN],
) -> [u8; 32] {
    let mut r = short(&mut generator(seed, b"sntrup761 encaps"));
    let mut r_hash = encrypt(public, &r, ciphertext);
    clear(&mut r);
    let shared = hash(1, &[&r_hash, ciphertext]);
    ct::zero(&mut r_hash);
    shared
}

/// Full-length invalid ciphertexts produce a deterministic secret bound to
/// rho and the entire ciphertext. The rejection bit never leaves this function.
pub fn decaps(
    public: &[u8; PUBLIC_LEN],
    secret: &[u8; SECRET_LEN],
    ciphertext: &[u8; CIPHER_LEN],
) -> [u8; 32] {
    let (f, rest) = secret.split_at(SMALL);
    let (v, rho) = rest.split_at(SMALL);
    let (body, _) = ciphertext.split_at(ROUNDED);
    let c = ROUNDED_LAYOUT.decode(body).map(|c| c * 3 - HALF);
    let mut f = unpack_small(f);
    let mut v = unpack_small(v);
    let mut e = multiply::<Q>(&c, &f);
    for x in &mut e {
        *x = center::<3>(center::<Q>(3 * *x));
    }
    let mut r = multiply::<3>(&e, &v);
    for work in [&mut f, &mut v, &mut e] {
        clear(work);
    }
    let weight = r.iter().fold(0, |sum, c| sum + (c & 1));
    let keep = std::hint::black_box(-i32::from(weight == W as i32));
    for (i, c) in r.iter_mut().enumerate() {
        *c = (*c & keep) | (i32::from(i < W) & !keep);
    }
    let mut check = [0; CIPHER_LEN];
    let mut selected = encrypt(public, &r, &mut check);
    let valid = u8::from(ct::eq(&check, ciphertext));
    clear(&mut r);
    ct::zero(&mut check);
    let mask = std::hint::black_box(0u8.wrapping_sub(valid));
    let mut rejection = hash(3, &[rho]);
    for (x, reject) in selected.iter_mut().zip(&rejection) {
        *x = (*x & mask) | (reject & !mask);
    }
    let shared = hash(valid, &[&selected, ciphertext]);
    ct::zero(&mut selected);
    ct::zero(&mut rejection);
    shared
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic, clippy::unwrap_used)]
    use super::*;
    use crate::sha::Sha256;
    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn openssh_known_answers() {
        let rows = include_str!("../tests/sntrup761.txt")
            .lines()
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 3);
        for (i, row) in rows.iter().enumerate() {
            let mut public = [0; PUBLIC_LEN];
            let mut secret = [0; SECRET_LEN];
            keygen(&[i as u8; 32], &mut public, &mut secret);
            let mut ct = [0; CIPHER_LEN];
            let shared = encaps(&public, &[i as u8 + 3; 32], &mut ct);
            assert_eq!(shared, decaps(&public, &secret, &ct));
            let ct_hash = Sha256::digest(&ct);
            ct[0] ^= 1;
            let reject = decaps(&public, &secret, &ct);
            assert_eq!(
                [
                    hex(&Sha256::digest(&public)),
                    hex(&Sha256::digest(&secret)),
                    hex(&ct_hash),
                    hex(&shared),
                    hex(&reject)
                ]
                .join(" "),
                *row
            );
        }
    }

    /// Counts 0 to 4 of the round 3 submission's `kat_kem.rsp`. Its keys and
    /// ciphertexts come from another random stream than SHAKE256, so key
    /// generation and encapsulation are held to the file from f, 1/g and r on.
    #[test]
    fn round_3_submission_known_answers() {
        fn bytes<const N: usize>(text: &str) -> [u8; N] {
            crate::test_corpus::hex(text).try_into().unwrap()
        }
        let mut count = 0;
        for row in include_str!("../tests/sntrup761_kat.txt")
            .lines()
            .filter(|line| !line.starts_with('#'))
        {
            let fields: Vec<&str> = row.split(' ').collect();
            let [id, public, secret, ct, shared] = fields[..] else {
                panic!("row")
            };
            let public: [u8; PUBLIC_LEN] = bytes(public);
            let secret: [u8; SECRET_LEN] = bytes(secret);
            let ct: [u8; CIPHER_LEN] = bytes(ct);
            let shared: [u8; 32] = bytes(shared);
            assert_eq!(decaps(&public, &secret, &ct), shared, "{id}");
            let mut changed = ct;
            changed[CIPHER_LEN - 1] ^= 1;
            assert_ne!(decaps(&public, &secret, &changed), shared, "{id}");

            // keygen's last steps: h = g / 3f, encoded.
            let f = unpack_small(&secret[..SMALL]);
            let (g, invertible) = inverse::<3>(&unpack_small(&secret[SMALL..2 * SMALL]));
            assert!(invertible);
            assert_eq!(f.iter().filter(|c| **c != 0).count(), W);
            let (inverse_3f, invertible) = inverse::<Q>(&f.map(|c| 3 * c));
            assert!(invertible);
            let mut h = multiply::<Q>(&inverse_3f, &g).map(|c| c + HALF);
            let mut encoded = [0; PUBLIC_LEN];
            PUBLIC_LAYOUT.encode(&mut h, &mut encoded);
            assert_eq!(encoded, public, "{id}");
            count += 1;
        }
        assert_eq!(count, 5);
    }
}
