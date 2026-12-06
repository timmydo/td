//! ML-DSA-87 (FIPS 204). All polynomials have 256 coefficients modulo q.
use crate::keccak::{Shake128, Shake256};
use crate::Refused;

pub const PUBLIC_LEN: usize = 2592;
pub const SIGNATURE_LEN: usize = 4627;
const Q: i32 = 8_380_417;
const GAMMA1: i32 = 1 << 19;
const GAMMA2: i32 = (Q - 1) / 32;
const BETA: i32 = 120;
const OMEGA: usize = 75;
type Poly = [i32; 256];

fn residue(x: i64) -> i32 {
    x.rem_euclid(i64::from(Q)) as i32
}

fn centered(x: i32) -> i32 {
    let x = residue(i64::from(x));
    x - (Q & -i32::from(x > Q / 2))
}

fn mul(x: i32, y: i32) -> i32 {
    residue(i64::from(x) * i64::from(y))
}

fn roots() -> [i32; 256] {
    let mut roots = [0; 256];
    let mut i = 0u8;
    let mut power = 1i64;
    loop {
        if let Some(slot) = roots.get_mut(i.reverse_bits() as usize) {
            *slot = power as i32;
        }
        if i == 255 {
            return roots;
        }
        power = (power * 1753) % Q as i64;
        i += 1;
    }
}
static ROOTS: std::sync::LazyLock<Poly> = std::sync::LazyLock::new(roots);

fn ntt(a: &mut Poly) {
    let mut roots = ROOTS.iter().skip(1);
    for stage in (0..8).rev() {
        let half = 1 << stage;
        for (block, &root) in a.chunks_exact_mut(2 * half).zip(&mut roots) {
            let (low, high) = block.split_at_mut(half);
            for (x, y) in low.iter_mut().zip(high) {
                let t = mul(root, *y);
                *y = residue(i64::from(*x - t));
                *x = residue(i64::from(*x + t));
            }
        }
    }
}

fn inverse_ntt(a: &mut Poly) {
    let mut roots = ROOTS.iter().rev();
    for stage in 0..8 {
        let half = 1 << stage;
        for (block, &root) in a.chunks_exact_mut(2 * half).zip(&mut roots) {
            let (low, high) = block.split_at_mut(half);
            for (x, y) in low.iter_mut().zip(high) {
                let diff = *y - *x;
                *x = residue(i64::from(*x + *y));
                *y = mul(root, diff);
            }
        }
    }
    for x in a {
        *x = mul(*x, 8_347_681);
    }
}

fn hash<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    let mut shake = Shake256::new();
    for part in parts {
        shake.absorb(part);
    }
    let mut out = [0; N];
    shake.squeeze(&mut out);
    out
}

// ExpandA yields coefficients already in NTT representation.
fn matrix_row(rho: &[u8], row: u8, vector: &[Poly; 7]) -> Poly {
    let mut acc = [0; 256];
    for (col, v) in (0u8..).zip(vector) {
        let mut stream = Shake128::new();
        stream.absorb(rho);
        stream.absorb(&[col, row]);
        for (sum, &v) in acc.iter_mut().zip(v) {
            let value = loop {
                let mut bytes = [0; 3];
                stream.squeeze(&mut bytes);
                let [a, b, c] = bytes;
                let n = i32::from_le_bytes([a, b, c & 127, 0]);
                if n < Q {
                    break n;
                }
            };
            *sum = residue(i64::from(*sum + mul(value, v)));
        }
    }
    acc
}

fn challenge(seed: &[u8]) -> Result<Poly, Refused> {
    let mut stream = Shake256::new();
    stream.absorb(seed);
    let mut signs = [0; 8];
    stream.squeeze(&mut signs);
    let mut signs = u64::from_le_bytes(signs);
    let mut poly = [0; 256];
    for i in 196..256 {
        let index = loop {
            let mut byte = [0];
            stream.squeeze(&mut byte);
            let [b] = byte;
            if usize::from(b) <= i {
                break usize::from(b);
            }
        };
        *poly.get_mut(i).ok_or(Refused)? = *poly.get(index).ok_or(Refused)?;
        *poly.get_mut(index).ok_or(Refused)? = 1 - 2 * (signs as i32 & 1);
        signs >>= 1;
    }
    ntt(&mut poly);
    Ok(poly)
}

fn unpack(bytes: &[u8], width: u32) -> Result<Poly, Refused> {
    let mut input = bytes.iter();
    let mut bits = 0;
    let mut word = 0u32;
    let mut poly = [0; 256];
    for x in &mut poly {
        while bits < width {
            word |= u32::from(*input.next().ok_or(Refused)?) << bits;
            bits += 8;
        }
        *x = (word & ((1 << width) - 1)) as i32;
        word >>= width;
        bits -= width;
    }
    Ok(poly)
}

fn pack(poly: &Poly, width: u32, bytes: &mut [u8]) -> Result<(), Refused> {
    let mut out = bytes.iter_mut();
    let mut bits = 0;
    let mut word = 0u32;
    for &x in poly {
        word |= (x as u32) << bits;
        bits += width;
        while bits >= 8 {
            *out.next().ok_or(Refused)? = word as u8;
            bits -= 8;
            word >>= 8;
        }
    }
    Ok(())
}

fn decompose(x: i32) -> (i32, i32) {
    let x = residue(i64::from(x));
    let high = ((x + GAMMA2 - 1) / (2 * GAMMA2)) & 15;
    (high, centered(x - high * (2 * GAMMA2)))
}

fn message_hash(public: &[u8], context: &[u8], message: &[u8]) -> Result<[u8; 64], Refused> {
    let len = u8::try_from(context.len()).map_err(|_| Refused)?;
    Ok(hash(&[&hash::<64>(&[public]), &[0, len], context, message]))
}

/// Verify a pure ML-DSA signature with the caller's domain-separation context.
pub fn verify(
    public: &[u8; PUBLIC_LEN],
    context: &[u8],
    message: &[u8],
    signature: &[u8; SIGNATURE_LEN],
) -> Result<(), Refused> {
    let (rho, t1) = public.split_at(32);
    let (seed, body) = signature.split_at(64);
    let (encoded_z, hints) = body.split_at(7 * 640);
    let (indices, ends) = hints.split_at(OMEGA);
    let c = challenge(seed)?;
    let mut z = [[0; 256]; 7];
    for (poly, bytes) in z.iter_mut().zip(encoded_z.as_chunks::<640>().0) {
        *poly = unpack(bytes, 20)?.map(|v| GAMMA1 - v);
        if poly.iter().any(|v| v.abs() >= GAMMA1 - BETA) {
            return Err(Refused);
        }
        ntt(poly);
    }
    let mut w1 = [0; 8 * 128];
    let mut start = 0;
    for (row, ((bytes, &end), out)) in (0u8..).zip(
        t1.as_chunks::<320>()
            .0
            .iter()
            .zip(ends)
            .zip(w1.as_chunks_mut::<128>().0),
    ) {
        let mut t = unpack(bytes, 10)?.map(|x| x << 13);
        ntt(&mut t);
        let mut w = matrix_row(rho, row, &z);
        for ((w, t), c) in w.iter_mut().zip(t).zip(c) {
            *w -= mul(t, c);
        }
        inverse_ntt(&mut w);
        let end = usize::from(end);
        let row_indices = indices.get(start..end).ok_or(Refused)?;
        if !row_indices
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a < b))
        {
            return Err(Refused);
        }
        for (i, x) in (0u8..=255).zip(&mut w) {
            let (high, low) = decompose(*x);
            *x = if row_indices.binary_search(&i).is_ok() {
                (high + if low > 0 { 1 } else { -1 }) & 15
            } else {
                high
            };
        }
        pack(&w, 4, out)?;
        start = end;
    }
    if indices.get(start..).ok_or(Refused)?.iter().any(|&x| x != 0) {
        return Err(Refused);
    }
    let mu = message_hash(public, context, message)?;
    if hash::<64>(&[&mu, &w1]) != seed {
        return Err(Refused);
    }
    Ok(())
}

fn sample_secret(seed: &[u8], nonce: u16) -> Poly {
    let mut stream = Shake256::new();
    stream.absorb(seed);
    stream.absorb(&nonce.to_le_bytes());
    let mut poly = [0; 256];
    let mut filled = 0usize;
    // Compact accepted nibbles in stream order without addressing memory by
    // the secret rejection pattern. Process complete blocks even after filling.
    while filled < poly.len() {
        let mut bytes = [0; 192];
        stream.squeeze(&mut bytes);
        for byte in &bytes {
            for nibble in [byte & 15, byte >> 4] {
                let accepted = nibble < 15;
                let value = 2 - i32::from(nibble % 5);
                for (i, x) in poly.iter_mut().enumerate() {
                    let mask = -i32::from((i == filled) & accepted);
                    *x |= value & mask;
                }
                filled += usize::from(accepted);
            }
        }
        crate::ct::zero(&mut bytes);
    }
    poly
}

struct Expanded {
    rho: [u8; 32],
    key: [u8; 32],
    s1: [Poly; 7],
    s2: [Poly; 8],
    t0: [Poly; 8],
}

impl Drop for Expanded {
    fn drop(&mut self) {
        crate::ct::zero(&mut self.key);
        for poly in self.s1.iter_mut().chain(&mut self.s2).chain(&mut self.t0) {
            poly.fill(0);
            std::hint::black_box(poly);
        }
    }
}

impl Expanded {
    fn new(seed: &[u8; 32], public: &mut [u8; PUBLIC_LEN]) -> Result<Self, Refused> {
        let mut stream = Shake256::new();
        stream.absorb(seed);
        stream.absorb(&[8, 7]);
        let mut rho = [0; 32];
        let mut secret_seed = [0; 64];
        let mut key = [0; 32];
        stream.squeeze(&mut rho);
        stream.squeeze(&mut secret_seed);
        stream.squeeze(&mut key);
        let mut expanded = Self {
            rho,
            key,
            s1: std::array::from_fn(|i| sample_secret(&secret_seed, i as u16)),
            s2: std::array::from_fn(|i| sample_secret(&secret_seed, 7 + i as u16)),
            t0: [[0; 256]; 8],
        };
        crate::ct::zero(&mut secret_seed);
        expanded.s1.iter_mut().for_each(ntt);
        let (prefix, encoded) = public.split_at_mut(32);
        prefix.copy_from_slice(&rho);
        for (i, ((t0, s2), out)) in expanded
            .t0
            .iter_mut()
            .zip(&mut expanded.s2)
            .zip(encoded.as_chunks_mut::<320>().0)
            .enumerate()
        {
            let mut t = matrix_row(&rho, i as u8, &expanded.s1);
            inverse_ntt(&mut t);
            for ((value, low), &s) in t.iter_mut().zip(t0.iter_mut()).zip(s2.iter()) {
                let full = residue(i64::from(*value + s));
                *value = (full + 4095) >> 13;
                *low = full - (*value << 13);
            }
            pack(&t, 10, out)?;
            ntt(t0);
            ntt(s2);
        }
        Ok(expanded)
    }
}

/// Expand the FIPS 204 private seed into its public key.
pub fn public_key(seed: &[u8; 32], public: &mut [u8; PUBLIC_LEN]) -> Result<(), Refused> {
    Expanded::new(seed, public).map(drop)
}

fn product(c: &Poly, a: &Poly) -> Poly {
    let mut out = [0; 256];
    for ((x, c), a) in out.iter_mut().zip(c).zip(a) {
        *x = mul(*c, *a);
    }
    inverse_ntt(&mut out);
    out
}

/// FIPS 204 deterministic signing (rnd is 32 zero octets).
pub fn sign(
    seed: &[u8; 32],
    context: &[u8],
    message: &[u8],
    signature: &mut [u8; SIGNATURE_LEN],
) -> Result<(), Refused> {
    let mut public = [0; PUBLIC_LEN];
    let expanded = Expanded::new(seed, &mut public)?;
    let mu = message_hash(&public, context, message)?;
    let mut mask_seed = hash::<64>(&[&expanded.key, &[0; 32], &mu]);
    let result = sign_inner(&expanded, &mask_seed, &mu, signature);
    crate::ct::zero(&mut mask_seed);
    result
}

fn sign_inner(
    key: &Expanded,
    mask_seed: &[u8; 64],
    mu: &[u8; 64],
    signature: &mut [u8; SIGNATURE_LEN],
) -> Result<(), Refused> {
    // A fresh mask on every attempt. Refuse before a 16-bit nonce can repeat.
    for base in (0..=u16::MAX - 6).step_by(7) {
        let mut y = [[0; 256]; 7];
        for (i, poly) in y.iter_mut().enumerate() {
            let mut bytes = hash::<640>(&[mask_seed, &(base + i as u16).to_le_bytes()]);
            *poly = unpack(&bytes, 20)?.map(|x| GAMMA1 - x);
            crate::ct::zero(&mut bytes);
        }
        let mut y_hat = y;
        y_hat.iter_mut().for_each(ntt);
        let w: [Poly; 8] = std::array::from_fn(|i| {
            let mut row = matrix_row(&key.rho, i as u8, &y_hat);
            inverse_ntt(&mut row);
            row
        });
        let mut encoded = [0; 8 * 128];
        for (row, out) in w.iter().zip(encoded.as_chunks_mut::<128>().0) {
            pack(&row.map(|x| decompose(x).0), 4, out)?;
        }
        let seed = hash::<64>(&[mu, &encoded]);
        let c = challenge(&seed)?;
        let mut rejected = false;
        for (z, s) in y.iter_mut().zip(&key.s1) {
            for (z, cs) in z.iter_mut().zip(product(&c, s)) {
                *z += centered(cs);
                rejected |= z.abs() >= GAMMA1 - BETA;
            }
        }
        if rejected {
            continue;
        }
        // Gather and count all hints before disclosing the accepted indices.
        let mut hint_bits = [[0u8; 256]; 8];
        let mut count = 0usize;
        for (((row, s2), t0), bits) in w.iter().zip(&key.s2).zip(&key.t0).zip(&mut hint_bits) {
            let cs2 = product(&c, s2);
            let ct0 = product(&c, t0);
            for (((&w, s), t), bit) in row.iter().zip(cs2).zip(ct0).zip(bits) {
                let r = w - s;
                let (high, low) = decompose(r);
                rejected |= (low.abs() >= GAMMA2 - BETA) | (centered(t).abs() >= GAMMA2);
                *bit = u8::from(decompose(r + t).0 != high);
                count += usize::from(*bit);
            }
        }
        if rejected || count > OMEGA {
            continue;
        }
        let mut hints = [0; OMEGA + 8];
        let (indices, ends) = hints.split_at_mut(OMEGA);
        let mut used = 0;
        for (bits, end) in hint_bits.iter().zip(ends) {
            for (index, bit) in (0u8..=255).zip(bits) {
                if *bit != 0 {
                    *indices.get_mut(used).ok_or(Refused)? = index;
                    used += 1;
                }
            }
            *end = used as u8;
        }
        let (head, body) = signature.split_at_mut(64);
        let (z, h) = body.split_at_mut(7 * 640);
        head.copy_from_slice(&seed);
        for (poly, out) in y.iter().zip(z.as_chunks_mut::<640>().0) {
            pack(&poly.map(|x| GAMMA1 - x), 20, out)?;
        }
        h.copy_from_slice(&hints);
        return Ok(());
    }
    Err(Refused)
}
