//! SSH signing keys from draft-ietf-sshm-composite-sigs-01 and draft-sun-ssh-composite-sigs-03.
use crate::error::{Error, Result};
use crate::kex::{parse_ed25519_public, parse_ed25519_signature, HOST_KEY_ALGORITHM};
use crate::wire::{Reader, Writer};
use td_primitives::{
    curve25519::ed25519,
    ec::p384,
    ed448,
    keccak::Shake256,
    mldsa87,
    sha::{Digest, Sha512},
};

pub const HYBRID: &str = "ssh-mldsa87-p384";
pub const ALGORITHMS: &[&str] = &[HOST_KEY_ALGORITHM, HYBRID];
const PREFIX: &[u8; 32] = b"CompositeAlgorithmSignatures2025";
const LABEL: &[u8; 33] = b"COMPSIG-MLDSA87-ECDSA-P384-SHA512";

pub const ED448: &str = "ssh-mldsa87-ed448";
// Two SSH string headers, algorithm name, and the largest public key:
// the ML-DSA public key and a length-prefixed uncompressed P-384 point.
pub(crate) const MAX_PUBLIC_BLOB: usize = 8 + HYBRID.len() + mldsa87::PUBLIC_LEN + 4 + 97;
const _: () = assert!(8 + ED448.len() + mldsa87::PUBLIC_LEN + ed448::KEY_LEN <= MAX_PUBLIC_BLOB);

pub const AVAILABLE: &[&str] = &[HOST_KEY_ALGORITHM, HYBRID, ED448];
const ED448_LABEL: &[u8; 30] = b"COMPSIG-MLDSA87-Ed448-SHAKE256";

pub fn name(algorithm: &str) -> &'static str {
    match algorithm {
        HYBRID => "MLDSA87-P384",
        ED448 => "MLDSA87-ED448",
        _ => "ED25519",
    }
}

pub(crate) struct NameList<'a>(pub &'a [&'static str]);

impl std::fmt::Display for NameList<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((first, rest)) = self.0.split_first() {
            f.write_str(first)?;
            for name in rest {
                f.write_str(",")?;
                f.write_str(name)?;
            }
        }
        Ok(())
    }
}

pub fn single(name: &str) -> &'static [&'static str] {
    match name {
        HOST_KEY_ALGORITHM => &[HOST_KEY_ALGORITHM],
        HYBRID => &[HYBRID],
        ED448 => &[ED448],
        _ => &[],
    }
}

fn malformed() -> Error {
    Error::protocol("invalid composite key or signature")
}

pub(crate) fn positive(bytes: &[u8]) -> Result<&[u8]> {
    match bytes {
        [0, hi, rest @ ..] if *hi >= 128 && rest.len() < 48 => bytes.get(1..).ok_or_else(malformed),
        [hi, ..] if (1..128).contains(hi) && bytes.len() <= 48 => Ok(bytes),
        _ => Err(malformed()),
    }
}

fn representative(message: &[u8]) -> [u8; 130] {
    let mut out = [0; 130];
    let (prefix, rest) = out.split_at_mut(32);
    let (label, tail) = rest.split_at_mut(33);
    prefix.copy_from_slice(PREFIX);
    label.copy_from_slice(LABEL);
    let (_, digest) = tail.split_at_mut(1);
    digest.copy_from_slice(&Sha512::digest(message));
    out
}

pub type Material = KeyMaterial<Vec<u8>>;
pub(crate) type BorrowedMaterial<'a> = KeyMaterial<&'a [u8]>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyMaterial<T> {
    Ed25519([u8; 32]),
    Composite(T),
    CompositeEd448(T),
}

fn components(raw: &[u8]) -> Result<(&[u8; mldsa87::PUBLIC_LEN], &[u8; 97])> {
    let mut r = Reader::new(raw);
    let ml = r
        .bytes(mldsa87::PUBLIC_LEN)?
        .try_into()
        .map_err(|_| malformed())?;
    let point = r.string()?.try_into().map_err(|_| malformed())?;
    r.finish()?;
    Ok((ml, point))
}

fn ed448_components(raw: &[u8]) -> Result<(&[u8; mldsa87::PUBLIC_LEN], &[u8; ed448::KEY_LEN])> {
    let (ml, ed) = raw
        .split_at_checked(mldsa87::PUBLIC_LEN)
        .ok_or_else(malformed)?;
    Ok((
        ml.try_into().map_err(|_| malformed())?,
        ed.try_into().map_err(|_| malformed())?,
    ))
}

fn ed448_representative(message: &[u8]) -> [u8; 127] {
    let mut out = [0; 127];
    let (prefix, rest) = out.split_at_mut(PREFIX.len());
    let (label, rest) = rest.split_at_mut(ED448_LABEL.len());
    prefix.copy_from_slice(PREFIX);
    label.copy_from_slice(ED448_LABEL);
    let (_, digest) = rest.split_at_mut(1);
    let mut shake = Shake256::new();
    shake.absorb(message);
    shake.squeeze(digest);
    out
}

impl Material {
    pub fn parse_in(admission: &impl td_alloc::Reservations, blob: &[u8]) -> Result<Self> {
        let copy = |bytes: &[u8]| {
            td_alloc::copy_vec(admission, bytes)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::OutOfMemory))
        };
        Ok(match BorrowedMaterial::parse(blob)? {
            BorrowedMaterial::Ed25519(key) => Self::Ed25519(key),
            BorrowedMaterial::Composite(raw) => Self::Composite(copy(raw)?),
            BorrowedMaterial::CompositeEd448(raw) => Self::CompositeEd448(copy(raw)?),
        })
    }
}

impl<'a> BorrowedMaterial<'a> {
    pub(crate) fn parse(blob: &'a [u8]) -> Result<Self> {
        let mut r = Reader::new(blob);
        match r.str()? {
            HOST_KEY_ALGORITHM => Ok(Self::Ed25519(parse_ed25519_public(blob)?)),
            HYBRID => {
                let raw = r.string()?;
                r.finish()?;
                let (_, point) = components(raw)?;
                if point.first() != Some(&4) || p384::uncompressed(point).is_err() {
                    return Err(malformed());
                }
                Ok(Self::Composite(raw))
            }
            ED448 => {
                let raw = r.string()?;
                r.finish()?;
                let (_, ed) = ed448_components(raw)?;
                ed448::validate_public(ed).map_err(|_| malformed())?;
                Ok(Self::CompositeEd448(raw))
            }
            _ => Err(Error::protocol("unsupported public key algorithm")),
        }
    }
}

impl<T: AsRef<[u8]>> KeyMaterial<T> {
    pub fn algorithm(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => HOST_KEY_ALGORITHM,
            Self::Composite(_) => HYBRID,
            Self::CompositeEd448(_) => ED448,
        }
    }
    pub fn raw(&self) -> &[u8] {
        match self {
            Self::Ed25519(k) => k,
            Self::Composite(k) | Self::CompositeEd448(k) => k.as_ref(),
        }
    }
    pub fn blob_in(&self, admission: &impl td_alloc::Reservations) -> Result<Vec<u8>> {
        let mut w = Writer::reserved_in(admission, 8 + self.algorithm().len() + self.raw().len())?;
        w.str(self.algorithm()).string(self.raw());
        Ok(w.into_vec())
    }
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<()> {
        match self {
            Self::Ed25519(k) => {
                match ed25519::verify_untrusted(k, message, &parse_ed25519_signature(signature)?) {
                    Ok(true) => Ok(()),
                    _ => Err(Error::protocol("bad Ed25519 signature")),
                }
            }
            Self::CompositeEd448(raw) => {
                let (ml, ed) = ed448_components(raw.as_ref())?;
                let mut outer = Reader::new(signature);
                if outer.str()? != ED448 {
                    return Err(malformed());
                }
                let (ml_sig, ed_sig) = outer
                    .string()?
                    .split_at_checked(mldsa87::SIGNATURE_LEN)
                    .ok_or_else(malformed)?;
                outer.finish()?;
                let m = ed448_representative(message);
                ed448::verify(ed, &m, ed_sig.try_into().map_err(|_| malformed())?)
                    .map_err(|_| malformed())?;
                mldsa87::verify(
                    ml,
                    ED448_LABEL,
                    &m,
                    ml_sig.try_into().map_err(|_| malformed())?,
                )
                .map_err(|_| malformed())
            }
            Self::Composite(raw) => {
                let (ml, point) = components(raw.as_ref())?;
                let mut outer = Reader::new(signature);
                if outer.str()? != HYBRID {
                    return Err(malformed());
                }
                let mut sig = Reader::new(outer.string()?);
                outer.finish()?;
                let ml_sig = sig
                    .bytes(mldsa87::SIGNATURE_LEN)?
                    .try_into()
                    .map_err(|_| malformed())?;
                let r = positive(sig.string()?)?;
                let s = positive(sig.string()?)?;
                sig.finish()?;
                let m = representative(message);
                p384::verify_sha384(point, &m, r, s).map_err(|_| malformed())?;
                mldsa87::verify(ml, LABEL, &m, ml_sig).map_err(|_| malformed())
            }
        }
    }
}

pub(crate) fn composite_public(
    admission: &impl td_alloc::Reservations,
    seed: &[u8; 32],
    scalar: &[u8; 48],
) -> Result<Material> {
    let ec = p384::SecretKey::from_bytes(scalar).map_err(|_| malformed())?;
    let point = ec.public_key().map_err(|_| malformed())?;
    let mut ml = [0; mldsa87::PUBLIC_LEN];
    mldsa87::public_key(seed, &mut ml).map_err(|_| malformed())?;
    let mut w = Writer::reserved_in(admission, ml.len() + 4 + point.len())?;
    w.raw(&ml).string(&point);
    Ok(Material::Composite(w.into_vec()))
}

pub(crate) fn composite_sign(
    admission: &impl td_alloc::Reservations,
    seed: &[u8; 32],
    scalar: &[u8; 48],
    message: &[u8],
) -> Result<Vec<u8>> {
    let ec = p384::SecretKey::from_bytes(scalar).map_err(|_| malformed())?;
    let m = representative(message);
    let (r, s) = ec.sign_sha384(&m).map_err(|_| malformed())?;
    let mut ml_sig = [0; mldsa87::SIGNATURE_LEN];
    mldsa87::sign(seed, LABEL, &m, &mut ml_sig).map_err(|_| malformed())?;
    let mut outer = Writer::reserved_in(admission, 8 + HYBRID.len() + ml_sig.len() + 2 * (4 + 49))?;
    outer.str(HYBRID).nested(|sig| {
        sig.raw(&ml_sig).mpint(&r).mpint(&s);
    });
    Ok(outer.into_vec())
}

pub(crate) fn ed448_public(
    admission: &impl td_alloc::Reservations,
    seed: &[u8; 32],
    ed_seed: &[u8; 57],
) -> Result<Material> {
    let mut ml = [0; mldsa87::PUBLIC_LEN];
    mldsa87::public_key(seed, &mut ml).map_err(|_| malformed())?;
    let ed = ed448::public_key(ed_seed);
    let mut w = Writer::reserved_in(admission, ml.len() + ed.len())?;
    w.raw(&ml).raw(&ed);
    Ok(Material::CompositeEd448(w.into_vec()))
}

pub(crate) fn ed448_sign(
    admission: &impl td_alloc::Reservations,
    seed: &[u8; 32],
    ed_seed: &[u8; 57],
    message: &[u8],
) -> Result<Vec<u8>> {
    let m = ed448_representative(message);
    let mut ml = [0; mldsa87::SIGNATURE_LEN];
    mldsa87::sign(seed, ED448_LABEL, &m, &mut ml).map_err(|_| malformed())?;
    let ed = ed448::sign(ed_seed, &m);
    let mut w = Writer::reserved_in(admission, 8 + ED448.len() + ml.len() + ed.len())?;
    w.str(ED448).nested(|sig| {
        sig.raw(&ml).raw(&ed);
    });
    Ok(w.into_vec())
}
