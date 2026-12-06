//! Plain SSH signing keys, including draft-ietf-sshm-composite-sigs-01.
use crate::error::{Error, Result};
use crate::kex::{parse_ed25519_public, parse_ed25519_signature, HOST_KEY_ALGORITHM};
use crate::wire::{Reader, Writer};
use td_primitives::{
    curve25519::ed25519,
    ec::p384,
    mldsa87,
    sha::{Digest, Sha512},
};

pub const HYBRID: &str = "ssh-mldsa87-p384";
pub const ALGORITHMS: &[&str] = &[HOST_KEY_ALGORITHM, HYBRID];
const PREFIX: &[u8; 32] = b"CompositeAlgorithmSignatures2025";
const LABEL: &[u8; 33] = b"COMPSIG-MLDSA87-ECDSA-P384-SHA512";

pub const HYBRID_FIRST: &[&str] = &[HYBRID, HOST_KEY_ALGORITHM];

pub fn name(algorithm: &str) -> &'static str {
    if algorithm == HYBRID {
        "MLDSA87-P384"
    } else {
        "ED25519"
    }
}

pub fn list_name(names: &[&'static str]) -> &'static str {
    match names {
        [name] => name,
        [] => "",
        [HYBRID, ..] => "ssh-mldsa87-p384,ssh-ed25519",
        _ => "ssh-ed25519,ssh-mldsa87-p384",
    }
}

pub fn supported(names: &[&str]) -> &'static [&'static str] {
    match (names.contains(&HOST_KEY_ALGORITHM), names.contains(&HYBRID)) {
        (true, true) if names.first() == Some(&HYBRID) => HYBRID_FIRST,
        (true, true) => ALGORITHMS,
        (true, false) => &[HOST_KEY_ALGORITHM],
        (false, true) => &[HYBRID],
        (false, false) => &[],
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Material {
    Ed25519([u8; 32]),
    Composite(Vec<u8>),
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

impl Material {
    pub fn parse(blob: &[u8]) -> Result<Self> {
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
                Ok(Self::Composite(td_alloc::copy(raw).map_err(|_| {
                    std::io::Error::from(std::io::ErrorKind::OutOfMemory)
                })?))
            }
            _ => Err(Error::protocol("unsupported public key algorithm")),
        }
    }
    pub fn algorithm(&self) -> &'static str {
        match self {
            Self::Ed25519(_) => HOST_KEY_ALGORITHM,
            Self::Composite(_) => HYBRID,
        }
    }
    pub fn raw(&self) -> &[u8] {
        match self {
            Self::Ed25519(k) => k,
            Self::Composite(k) => k,
        }
    }
    pub fn blob(&self) -> Result<Vec<u8>> {
        let mut w = Writer::reserved(8 + self.algorithm().len() + self.raw().len())?;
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
            Self::Composite(raw) => {
                let (ml, point) = components(raw)?;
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

pub(crate) fn composite_public(seed: &[u8; 32], scalar: &[u8; 48]) -> Result<Material> {
    let ec = p384::SecretKey::from_bytes(scalar).map_err(|_| malformed())?;
    let point = ec.public_key().map_err(|_| malformed())?;
    let mut ml = [0; mldsa87::PUBLIC_LEN];
    mldsa87::public_key(seed, &mut ml).map_err(|_| malformed())?;
    let mut w = Writer::reserved(ml.len() + 4 + point.len())?;
    w.raw(&ml).string(&point);
    Ok(Material::Composite(w.into_vec()))
}

pub(crate) fn composite_sign(
    seed: &[u8; 32],
    scalar: &[u8; 48],
    message: &[u8],
) -> Result<Vec<u8>> {
    let ec = p384::SecretKey::from_bytes(scalar).map_err(|_| malformed())?;
    let m = representative(message);
    let (r, s) = ec.sign_sha384(&m).map_err(|_| malformed())?;
    let mut ml_sig = [0; mldsa87::SIGNATURE_LEN];
    mldsa87::sign(seed, LABEL, &m, &mut ml_sig).map_err(|_| malformed())?;
    let mut outer = Writer::reserved(8 + HYBRID.len() + ml_sig.len() + 2 * (4 + 49))?;
    outer.str(HYBRID).nested(|sig| {
        sig.raw(&ml_sig).mpint(&r).mpint(&s);
    });
    Ok(outer.into_vec())
}
