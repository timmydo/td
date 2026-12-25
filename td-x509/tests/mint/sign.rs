//! Signatures of every kind a peer may make, right or wrong, by arithmetic
//! that is not td-primitives'. The keys are RFC 9500's, which are public.
#![allow(clippy::panic)]
use super::mint::{key, p256, tlv};
use td_primitives::curve25519::ed25519;
use td_primitives::sha::{Digest, Sha256, Sha384, Sha512};

#[derive(Clone, Copy, Debug)]
pub enum Key {
    /// The mint's own of this number.
    Mint(u8),
    P256,
    P384,
    P521,
    Ed25519,
    Rsa,
}

#[derive(Clone, Copy, Debug)]
pub enum Hash {
    Sha256,
    Sha384,
    Sha512,
}

#[derive(Clone, Copy, Debug)]
pub enum How {
    Ecdsa(Hash),
    Ed25519,
    /// With a salt this long.
    Pss(Hash, usize),
    Pkcs1(Hash),
}

const RSA_N: &str = "\
    b0f9e81943a7ae9892aade17ca7c40f8744fed2f8148e6c8eaa27b7d001548fb\
    5192ab28b56c5060b118ccd131e594874c6ca989b56c27296f09fb93a034df32\
    e97c6ff0998cfd8e6f42dda58acd1fa97986f144f3d154d67650175e6854b3a9\
    52003bc06887b8455ac2b19f7b2f76504ebc98ec945571b07892150ddc6a74ca\
    0fbcd35497ce81534daf9418844b13aea31f9d5a6b9557bbdf619efd4e887f2d\
    42b8dd8bc987eae1bf89cab85ee21e356305df6c07a8838e3ef41c595dcce43d\
    afc49123ef4d8abba93d3905e4028d7ba91484a27596e07b4b6ed992f077b524\
    d3dcfe7ddd5549be7cce8da035cfa0b3fb8f9e46f732b2a86b460165c08f5313\
";
const RSA_D: &str = "\
    41188b20cfdbdbc2cf1ffe752dcbaa723906352e2615d49dce80597fcf0a0540\
    3bef00fa065182f72decfb596f4b0ce8ff5970baf07a89a519ecc816b2f4ffac\
    5069af1b06bfef7bf6bcd79e4e81c8c5a3a7d9130dc3cfbadae5f6d288f9aee3\
    f6ff92fae0f81af597bec96ae9fab9402cd5fe41f705bebdb47bb736d3fe6c5a\
    51e0e20732a97b5e46c1cbdb26d74854c6b6604aed463735ff9076046557caf9\
    49bf448895c20432c1e09c014ea75660434f1a0f3be294babc5d530e6a10213f\
    53b60375fc84a7573f2af1215584f5b4bda6d4e8f9e17a78d97e77b86da4a184\
    6475318a7a10a561014effa23a81ec56e9e4109def8cb3f797223f7d8d0d4351\
";
const P256_X: &str = "\
    422548f88fb782ffb5eca3744452c72a1e558fbd6f73be5e48e93232cc45c5b1\
";
const P256_Y: &str = "\
    6c4cd10c4cb8d5b8a17139e94882c8992572993425f41419ab7e90a42a494272\
";
const P256_D: &str = "\
    e6cb5bdd80aa45ae9c95e8c15476679ffec953c16851e711e743939589c64fc1\
";
const P384_X: &str = "\
    5b0901b88523296eb919d50ffa1a9cb374bc4d409586282bfeca11b1d95adbb5\
    4734af570bf82b7228cf226bcf4c25dd\
";
const P384_Y: &str = "\
    bcfe3b1a3ad39430eff763e1d68d2e151d91720b7795b58da6b34639613a8fb9\
    b5a8da48c6747117f9919e8424f37ec8\
";
const P384_D: &str = "\
    e2563328dfabf68188606b91324281c1d58a4456431b09d510b35fecc9f307ca\
    1822846fa2671371a9a81bac0e35749d\
";
const P521_X: &str = "\
    01d0fd7257a84c747f562575c07385dbebf2f52bea58083db82fdd1531d8aae3\
    cc875ff02ff7fa2da260d8eb62d6d2f5d649278e321736a0628cbbb30308b6e6\
    18db\
";
const P521_Y: &str = "\
    00f62ad204c6460359bc818ab8961bf0f0fc0ec5aae8a428173ce56f00de9b15\
    7c1e5c82c64f562fcadefc4a4c28f6d342cf3ef616fc82d33b7285c921f2bf36\
    fdd8\
";
const P521_D: &str = "\
    01d924dcca0a887f8d99767a37d874e637a12ccb477d6e08665356694d68b765\
    5e5069638fde7b45c854013dc77a35b18655b84c966a60220d40f91ed9f51458\
    02ea\
";
const P256_N: &str = "\
    ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551\
";
const P256_GX: &str = "\
    6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296\
";
const P384_N: &str = "\
    ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf\
    581a0db248b0a77aecec196accc52973\
";
const P384_GX: &str = "\
    aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a38\
    5502f25dbf55296c3a545e3872760ab7\
";
const P521_N: &str = "\
    01ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\
    fffa51868783bf2f966b7fcc0148f709a5d03bb5c9b8899c47aebb6fb71e9138\
    6409\
";
const P521_GX: &str = "\
    00c6858e06b70404e9cd9e3ecb662395b4429c648139053fb521f828af606b4d\
    3dbaa14b5e77efe75928fe1dc127a2ffa8de3348b3c1856a429bf97e7e31c2e5\
    bd66\
";

fn unhex(text: &str) -> Vec<u8> {
    let digit = |at| u8::from_str_radix(&text[at..at + 2], 16).unwrap();
    (0..text.len()).step_by(2).map(digit).collect()
}

impl Hash {
    fn digest(self, message: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(message).to_vec(),
            Self::Sha384 => Sha384::digest(message).to_vec(),
            Self::Sha512 => Sha512::digest(message).to_vec(),
        }
    }
}

/// Arithmetic modulo an odd number, in little-endian limbs.
struct Modulus {
    limbs: Vec<u64>,
    /// -1/n modulo 2^64.
    inverse: u64,
    /// R^2 modulo n, where R is 2^64 to the number of limbs.
    square: Vec<u64>,
}

fn limbs(bytes: &[u8]) -> Vec<u64> {
    let limb = |chunk: &[u8]| chunk.iter().fold(0, |sum, b| sum << 8 | u64::from(*b));
    bytes.rchunks(8).map(limb).collect()
}

fn less(a: &[u64], b: &[u64]) -> bool {
    a.iter().rev().lt(b.iter().rev())
}

/// a - b, and what was borrowed is forgotten.
fn subtract(a: &[u64], b: &[u64]) -> Vec<u64> {
    let mut borrow = false;
    let limb = |(a, b): (&u64, &u64)| {
        let (first, one) = a.overflowing_sub(*b);
        let (second, two) = first.overflowing_sub(u64::from(borrow));
        borrow = one || two;
        second
    };
    a.iter().zip(b).map(limb).collect()
}

/// a + b, with its carry.
fn sum(a: &[u64], b: &[u64]) -> (Vec<u64>, bool) {
    let mut carry = false;
    let limb = |(a, b): (&u64, &u64)| {
        let (first, one) = a.overflowing_add(*b);
        let (second, two) = first.overflowing_add(u64::from(carry));
        carry = one || two;
        second
    };
    (a.iter().zip(b).map(limb).collect(), carry)
}

impl Modulus {
    fn new(n: &[u8]) -> Self {
        let limbs = limbs(n);
        // Each step doubles the bits that are right.
        let inverse = (0..6).fold(1u64, |x, _| {
            x.wrapping_mul(2u64.wrapping_sub(limbs[0].wrapping_mul(x)))
        });
        let mut one = vec![0; limbs.len()];
        one[0] = 1;
        let mut modulus = Self {
            limbs,
            inverse: inverse.wrapping_neg(),
            square: vec![],
        };
        let bits = 128 * modulus.limbs.len();
        modulus.square = (0..bits).fold(one, |x, _| modulus.add(&x, &x));
        modulus
    }

    fn reduce(&self, value: Vec<u64>, carry: bool) -> Vec<u64> {
        if carry || !less(&value, &self.limbs) {
            subtract(&value, &self.limbs)
        } else {
            value
        }
    }

    fn add(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let (value, carry) = sum(a, b);
        self.reduce(value, carry)
    }

    /// Montgomery's product, ab/R.
    fn product(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        let size = self.limbs.len();
        let mut t = vec![0u64; size + 2];
        let add = |t: &mut [u64], by: u64, row: &[u64]| {
            let mut carry = 0u128;
            for (at, limb) in t.iter_mut().enumerate() {
                let term = row.get(at).map_or(0, |x| u128::from(*x) * u128::from(by));
                let all = term + u128::from(*limb) + carry;
                *limb = all as u64;
                carry = all >> 64;
            }
        };
        for limb in b {
            add(&mut t, *limb, a);
            let by = t[0].wrapping_mul(self.inverse);
            add(&mut t, by, &self.limbs);
            t.rotate_left(1);
        }
        let carry = t[size] != 0;
        t.truncate(size);
        self.reduce(t, carry)
    }

    fn times(&self, a: &[u64], b: &[u64]) -> Vec<u64> {
        self.product(&self.product(a, b), &self.square)
    }

    fn power(&self, base: &[u64], exponent: &[u8]) -> Vec<u64> {
        let entered = self.product(base, &self.square);
        let mut result: Option<Vec<u64>> = None;
        for at in 0..exponent.len() * 8 {
            let bit = exponent[at / 8] >> (7 - at % 8) & 1 == 1;
            result = match (result.map(|r| self.product(&r, &r)), bit) {
                (Some(r), true) => Some(self.product(&r, &entered)),
                (None, true) => Some(entered.clone()),
                (r, false) => r,
            };
        }
        let mut one = vec![0; self.limbs.len()];
        one[0] = 1;
        self.product(&result.unwrap(), &one)
    }

    fn bytes(&self, value: &[u64], length: usize) -> Vec<u8> {
        let all: Vec<u8> = value.iter().rev().flat_map(|x| x.to_be_bytes()).collect();
        all[all.len() - length..].to_vec()
    }
}

/// With the nonce 1: a signature like any other, from a key with no secret
/// to lose. s = e + rd, where r is the generator's own x.
fn ecdsa(n: &str, x: &str, d: &str, digest: &[u8]) -> Vec<u8> {
    let (n, r) = (unhex(n), unhex(x));
    let modulus = Modulus::new(&n);
    let taken = &digest[..digest.len().min(n.len())];
    let e = [&vec![0; n.len() - taken.len()], taken].concat();
    let e = modulus.reduce(limbs(&e), false);
    let s = modulus.add(&e, &modulus.times(&limbs(&r), &limbs(&unhex(d))));
    let integer = |bytes: &[u8]| {
        let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
        let sign: &[u8] = if bytes[zeros] >= 0x80 { &[0] } else { &[] };
        tlv(2, &[sign, &bytes[zeros..]])
    };
    let s = modulus.bytes(&s, n.len());
    tlv(0x30, &[&integer(&r), &integer(&s)])
}

/// EMSA-PSS (RFC 8017 9.1.1), with a salt of sevens.
fn pss(hash: Hash, salt: usize, size: usize, message: &[u8]) -> Vec<u8> {
    let salt = vec![7; salt];
    let h = hash.digest(&[&[0; 8][..], &hash.digest(message), &salt].concat());
    let length = size - h.len() - 1;
    let mut db = [&vec![0; length - salt.len() - 1][..], &[1], &salt].concat();
    for (counter, block) in db.chunks_mut(h.len()).enumerate() {
        let mask = hash.digest(&[&h[..], &(counter as u32).to_be_bytes()].concat());
        block.iter_mut().zip(mask).for_each(|(byte, m)| *byte ^= m);
    }
    db[0] &= 0x7f;
    [&db[..], &h, &[0xbc]].concat()
}

/// EMSA-PKCS1-v1_5 (RFC 8017 9.2).
fn pkcs1(hash: Hash, size: usize, message: &[u8]) -> Vec<u8> {
    let arc = match hash {
        Hash::Sha256 => 1,
        Hash::Sha384 => 2,
        Hash::Sha512 => 3,
    };
    let identifier = [
        b"\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02",
        &[arc, 5, 0][..],
    ]
    .concat();
    let digest = hash.digest(message);
    let info = tlv(0x30, &[&tlv(0x30, &[&identifier]), &tlv(4, &[&digest])]);
    let padding = vec![0xff; size - info.len() - 3];
    [&[0, 1][..], &padding, &[0], &info].concat()
}

impl Key {
    /// Its SubjectPublicKeyInfo's contents.
    pub fn public(self) -> Vec<u8> {
        let on = |curve: &[u8], x, y| {
            let id = [b"\x06\x07\x2a\x86\x48\xce\x3d\x02\x01", curve].concat();
            let point = [vec![4], unhex(x), unhex(y)].concat();
            [tlv(0x30, &[&id]), tlv(3, &[&[0], &point])].concat()
        };
        match self {
            Self::Mint(n) => p256(&key(n).public_key().unwrap()),
            Self::P256 => p256(&[vec![4], unhex(P256_X), unhex(P256_Y)].concat()),
            Self::P384 => on(b"\x06\x05\x2b\x81\x04\0\x22", P384_X, P384_Y),
            Self::P521 => on(b"\x06\x05\x2b\x81\x04\0\x23", P521_X, P521_Y),
            Self::Ed25519 => {
                let public = ed25519().public_key();
                [
                    tlv(0x30, &[b"\x06\x03\x2b\x65\x70"]),
                    tlv(3, &[&[0], &public]),
                ]
                .concat()
            }
            Self::Rsa => {
                let modulus = tlv(2, &[&[0], &unhex(RSA_N)]);
                let key = tlv(0x30, &[&modulus, b"\x02\x03\x01\0\x01"]);
                let algorithm = b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x01\x01\x05\0";
                [tlv(0x30, &[algorithm]), tlv(3, &[&[0], &key])].concat()
            }
        }
    }

    /// Its signature over the message, if it is a key for that.
    pub fn sign(self, how: How, message: &[u8]) -> Vec<u8> {
        let rsa = |encoded: Vec<u8>| {
            let modulus = Modulus::new(&unhex(RSA_N));
            let signature = modulus.power(&limbs(&encoded), &unhex(RSA_D));
            modulus.bytes(&signature, encoded.len())
        };
        match (self, how) {
            (Self::Mint(n), How::Ecdsa(Hash::Sha256)) => key(n).sign_sha256(message).unwrap(),
            (Self::P256, How::Ecdsa(hash)) => ecdsa(P256_N, P256_GX, P256_D, &hash.digest(message)),
            (Self::P384, How::Ecdsa(hash)) => ecdsa(P384_N, P384_GX, P384_D, &hash.digest(message)),
            (Self::P521, How::Ecdsa(hash)) => ecdsa(P521_N, P521_GX, P521_D, &hash.digest(message)),
            (Self::Ed25519, How::Ed25519) => ed25519().sign(message).unwrap().to_vec(),
            (Self::Rsa, How::Pss(hash, salt)) => rsa(pss(hash, salt, 256, message)),
            (Self::Rsa, How::Pkcs1(hash)) => rsa(pkcs1(hash, 256, message)),
            other => panic!("{other:?} is no signature"),
        }
    }
}

fn ed25519() -> ed25519::SigningKey {
    ed25519::SigningKey::from_seed(&[5; 32]).unwrap()
}
