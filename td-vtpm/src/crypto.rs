//! TPM 2.0's key derivation, session HMACs and parameter encryption
//! (Part 1, "Key Derivation Function", "Session-based authorization",
//! "Session-based encryption"), over td-primitives.

use crate::DIGEST;
use td_primitives::ct;
use td_primitives::ec::p256::SecretKey;
use td_primitives::hmac;
use td_primitives::sha::{Digest, Sha256};

/// Secret bytes overwritten when they leave scope, on every path out,
/// early returns and refusals included.
pub(crate) struct Zeroing<const N: usize>(pub(crate) [u8; N]);

impl<const N: usize> Drop for Zeroing<N> {
    fn drop(&mut self) {
        ct::zero(&mut self.0);
    }
}

/// SHA-256 over the concatenation of `parts`.
pub(crate) fn digest(parts: &[&[u8]]) -> [u8; DIGEST] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part);
    }
    hash.finalize()
}

/// HMAC-SHA256 over the concatenation of `parts`.
pub(crate) fn mac(key: &[u8], parts: &[&[u8]]) -> [u8; DIGEST] {
    hmac::mac::<Sha256>(key, parts)
}

/// KDFa with SHA-256 and one 256-bit block: the label carries its
/// terminating zero, then the two contexts.
pub(crate) fn kdfa(
    key: &[u8],
    label: &[u8],
    context_u: &[&[u8]],
    context_v: &[&[u8]],
) -> [u8; DIGEST] {
    kdfa_block(key, label, context_u, context_v, 256)
}

/// KDFa's first block. `bits` is the length asked for, which the block covers.
pub(crate) fn kdfa_block(
    key: &[u8],
    label: &[u8],
    context_u: &[&[u8]],
    context_v: &[&[u8]],
    bits: u32,
) -> [u8; DIGEST] {
    let mut mac = hmac::Hmac::<Sha256>::new(key);
    mac.update(&1u32.to_be_bytes());
    mac.update(label);
    mac.update(&[0]);
    for part in context_u.iter().chain(context_v) {
        mac.update(part);
    }
    mac.update(&bits.to_be_bytes());
    mac.finalize()
}

/// KDFe with SHA-256, one block: the ECDH x, the label with its zero, and
/// the two parties' x coordinates as the caller sent them.
pub(crate) fn kdfe(z: &[u8], label: &[u8], party_u: &[u8], party_v: &[u8]) -> [u8; DIGEST] {
    digest(&[&1u32.to_be_bytes(), z, label, &[0], party_u, party_v])
}

/// A session's HMAC key and the authorization value it is extended with.
pub(crate) struct SessionValue {
    bytes: [u8; 2 * DIGEST],
    len: usize,
}

impl SessionValue {
    pub(crate) fn new(key: &[u8], auth: &[u8]) -> Option<Self> {
        let mut value = Self {
            bytes: [0; 2 * DIGEST],
            len: key.len().checked_add(auth.len())?,
        };
        let (head, tail) = value.bytes.get_mut(..value.len)?.split_at_mut(key.len());
        head.copy_from_slice(key);
        tail.copy_from_slice(auth);
        Some(value)
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }

    /// The authorization HMAC over a parameter hash, the two nonces and,
    /// in a command's first session, the nonceTPM of separate decrypt and
    /// encrypt sessions (`extra`, empty where absent). `None` is the empty
    /// HMAC, which answers only when there is no sessionKey and no
    /// authValue and the command's HMAC (`command`) was empty too; an
    /// empty key with a command HMAC is an ordinary HMAC under the empty
    /// key, as libtpms's ComputeCommandHMAC and ComputeResponseHMAC have it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn hmac(
        &self,
        parameters: &[u8; DIGEST],
        newer: &[u8],
        older: &[u8],
        extra: [&[u8]; 2],
        attributes: u8,
        command: &[u8],
    ) -> Option<[u8; DIGEST]> {
        if self.len == 0 && command.is_empty() {
            return None;
        }
        let [decrypt, encrypt] = extra;
        Some(mac(
            self.bytes(),
            &[parameters, newer, older, decrypt, encrypt, &[attributes]],
        ))
    }

    /// Whether `presented` is the HMAC `hmac` computes, compared in
    /// constant time: with no key, an empty HMAC or the one the empty key
    /// gives.
    pub(crate) fn verify(
        &self,
        parameters: &[u8; DIGEST],
        newer: &[u8],
        older: &[u8],
        extra: [&[u8]; 2],
        attributes: u8,
        presented: &[u8],
    ) -> bool {
        match self.hmac(parameters, newer, older, extra, attributes, presented) {
            Some(expected) => ct::eq(&expected, presented),
            None => presented.is_empty(),
        }
    }

    /// Encrypts or decrypts, in place, the body of the TPM2B at the start
    /// of `parameters`. `None` when there is no complete TPM2B there.
    pub(crate) fn crypt_first(
        &self,
        parameters: &mut [u8],
        newer: &[u8],
        older: &[u8],
        encrypt: bool,
    ) -> Option<()> {
        let size = usize::from(u16::from_be_bytes([
            *parameters.first()?,
            *parameters.get(1)?,
        ]));
        let body = parameters.get_mut(2..2usize.checked_add(size)?)?;
        let derived = Zeroing(kdfa(self.bytes(), b"CFB", &[newer], &[older]));
        let (key, iv) = derived.0.split_at(16);
        let key = Zeroing::<16>(key.try_into().ok()?);
        let iv = Zeroing::<16>(iv.try_into().ok()?);
        if encrypt {
            td_primitives::aes128_cfb::encrypt(&key.0, &iv.0, body);
        } else {
            td_primitives::aes128_cfb::decrypt(&key.0, &iv.0, body);
        }
        Some(())
    }
}

impl Drop for SessionValue {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

/// A P-256 private scalar drawn deterministically from `seed` and the
/// contexts: the first candidate KDFa gives that lies in [1, n - 1].
pub(crate) fn derive_scalar(
    seed: &[u8],
    label: &[u8],
    context: &[u8; DIGEST],
) -> Option<Zeroing<DIGEST>> {
    for counter in 1u32..=16 {
        let candidate = Zeroing(kdfa(seed, label, &[context], &[&counter.to_be_bytes()]));
        if SecretKey::from_bytes(&candidate.0).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// The uncompressed public point of a private scalar.
pub(crate) fn public_point(scalar: &[u8; DIGEST]) -> Option<([u8; DIGEST], [u8; DIGEST])> {
    let point = SecretKey::from_bytes(scalar).ok()?.public_key().ok()?;
    let x = point.get(1..33)?.try_into().ok()?;
    let y = point.get(33..65)?.try_into().ok()?;
    Some((x, y))
}

/// `value` left-padded to 32 bytes; `None` for an empty or longer value.
pub(crate) fn coordinate(value: &[u8]) -> Option<[u8; DIGEST]> {
    let start = DIGEST
        .checked_sub(value.len())
        .filter(|_| !value.is_empty())?;
    let mut out = [0; DIGEST];
    out.get_mut(start..)?.copy_from_slice(value);
    Some(out)
}

/// SEC 1's uncompressed encoding of a point.
pub(crate) fn uncompressed(x: &[u8; DIGEST], y: &[u8; DIGEST]) -> [u8; 65] {
    let mut point = [0; 65];
    point[0] = 4;
    for (to, from) in point.iter_mut().skip(1).zip(x.iter().chain(y)) {
        *to = *from;
    }
    point
}

/// ECDH: the x coordinate of `scalar` times the peer's point.
pub(crate) fn agree(
    scalar: &[u8; DIGEST],
    x: &[u8; DIGEST],
    y: &[u8; DIGEST],
) -> Option<[u8; DIGEST]> {
    SecretKey::from_bytes(scalar)
        .ok()?
        .agree(&uncompressed(x, y))
        .ok()
}

/// An ECDSA signature by `scalar` over a SHA-256 digest: (r, s).
pub(crate) fn sign(
    scalar: &[u8; DIGEST],
    digest: &[u8; DIGEST],
) -> Option<([u8; DIGEST], [u8; DIGEST])> {
    SecretKey::from_bytes(scalar).ok()?.sign_digest(digest).ok()
}

/// The DER ECDSA signature of two integers of at most 32 bytes, into
/// `out`; `None` for a zero or longer integer.
fn der_signature<'a>(r: &[u8], s: &[u8], out: &'a mut [u8; 72]) -> Option<&'a [u8]> {
    let mut len = 2;
    for value in [r, s] {
        let first = value.iter().position(|byte| *byte != 0)?;
        let value = value.get(first..)?;
        if value.len() > DIGEST {
            return None;
        }
        let pad = usize::from(*value.first()? & 0x80 != 0);
        *out.get_mut(len)? = 2;
        *out.get_mut(len + 1)? = u8::try_from(value.len() + pad).ok()?;
        len += 2;
        if pad != 0 {
            *out.get_mut(len)? = 0;
            len += 1;
        }
        out.get_mut(len..len + value.len())?.copy_from_slice(value);
        len += value.len();
    }
    *out.get_mut(0)? = 0x30;
    *out.get_mut(1)? = u8::try_from(len - 2).ok()?;
    out.get(..len)
}

/// Whether (r, s) is a P-256 ECDSA signature by (x, y) over `digest`.
pub(crate) fn verify(
    x: &[u8; DIGEST],
    y: &[u8; DIGEST],
    digest: &[u8],
    r: &[u8],
    s: &[u8],
) -> bool {
    let mut der = [0; 72];
    match der_signature(r, s, &mut der) {
        Some(der) => td_primitives::ec::p256::verify(&uncompressed(x, y), digest, der).is_ok(),
        None => false,
    }
}
