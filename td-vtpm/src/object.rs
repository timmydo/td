//! Objects: public areas, the transient slots, the private areas a parent
//! wraps, and creation tickets (td-vtpm/DESIGN.md, "Objects").

use crate::crypto::{coordinate, digest, kdfa, mac, Zeroing};
use crate::state::Auth;
use crate::wire::{Reader, Writer};
use crate::{rc, DIGEST};
use td_primitives::ct;

pub(crate) const OBJECTS: usize = 3;
pub(crate) const PUBLIC_MAX: usize = 256;
pub(crate) const SEALED_MAX: usize = 128;
pub(crate) const NAME_LEN: usize = 2 + DIGEST;
/// The first transient handle; slot `n` answers to `TRANSIENT + n`.
pub(crate) const TRANSIENT: u32 = 0x8000_0000;

pub(crate) const SHA256: u16 = 0x000b;
pub(crate) const ALG_NULL: u16 = 0x0010;
const ALG_AES: u16 = 0x0006;
const ALG_CFB: u16 = 0x0043;
pub(crate) const ALG_ECDSA: u16 = 0x0018;
const CURVE_P256: u16 = 0x0003;
const TYPE_KEYEDHASH: u16 = 0x0008;
const TYPE_ECC: u16 = 0x0023;
const ST_CREATION: u16 = 0x8021;

// TPMA_OBJECT.
pub(crate) const SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
pub(crate) const USER_WITH_AUTH: u32 = 1 << 6;
pub(crate) const NO_DA: u32 = 1 << 10;
pub(crate) const RESTRICTED: u32 = 1 << 16;
pub(crate) const DECRYPT: u32 = 1 << 17;
pub(crate) const SIGN: u32 = 1 << 18;
/// Bits a TPMA_OBJECT may not set (Part 2's reserved bits).
const RESERVED: u32 = 1 | (1 << 3) | (0x3 << 8) | (0xf << 12) | (0x1fff << 19);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A P-256 key: a restricted decryption parent with AES-128-CFB, or an
    /// ECDSA signer.
    Ecc,
    /// Sealed data.
    KeyedHash,
}

/// What a public area says, and where its `unique` field starts.
pub(crate) struct Public {
    pub(crate) kind: Kind,
    pub(crate) attributes: u32,
    pub(crate) policy: [u8; DIGEST],
    pub(crate) policy_len: usize,
    pub(crate) unique_at: usize,
    /// An ECC key's point, when its `unique` holds one.
    pub(crate) point: Option<([u8; DIGEST], [u8; DIGEST])>,
    pub(crate) ecdsa: bool,
}

/// Parses a TPMT_PUBLIC this TPM supports. An error is a format-one code
/// without its position, which the caller adds.
pub(crate) fn parse_public(bytes: &[u8]) -> Result<Public, u32> {
    let mut input = Reader::new(bytes);
    let short = rc::INSUFFICIENT;
    let kind = match input.u16().ok_or(short)? {
        TYPE_ECC => Kind::Ecc,
        TYPE_KEYEDHASH => Kind::KeyedHash,
        _ => return Err(rc::TYPE),
    };
    if input.u16().ok_or(short)? != SHA256 {
        return Err(rc::HASH);
    }
    let attributes = input.u32().ok_or(short)?;
    if attributes & RESERVED != 0 {
        return Err(rc::ATTRIBUTES);
    }
    let policy_bytes = input.sized().ok_or(short)?;
    if !policy_bytes.is_empty() && policy_bytes.len() != DIGEST {
        return Err(rc::SIZE);
    }
    let mut policy = [0; DIGEST];
    policy
        .get_mut(..policy_bytes.len())
        .ok_or(rc::SIZE)?
        .copy_from_slice(policy_bytes);
    let restricted = attributes & RESTRICTED != 0;
    let decrypt = attributes & DECRYPT != 0;
    let sign = attributes & SIGN != 0;
    let mut ecdsa = false;
    match kind {
        Kind::Ecc => {
            let symmetric = match input.u16().ok_or(short)? {
                ALG_NULL => false,
                ALG_AES => {
                    if input.u16().ok_or(short)? != 128 || input.u16().ok_or(short)? != ALG_CFB {
                        return Err(rc::SYMMETRIC);
                    }
                    true
                }
                _ => return Err(rc::SYMMETRIC),
            };
            ecdsa = match input.u16().ok_or(short)? {
                ALG_NULL => false,
                ALG_ECDSA => {
                    if input.u16().ok_or(short)? != SHA256 {
                        return Err(rc::HASH);
                    }
                    true
                }
                _ => return Err(rc::SCHEME),
            };
            if input.u16().ok_or(short)? != CURVE_P256 {
                return Err(rc::CURVE);
            }
            if input.u16().ok_or(short)? != ALG_NULL {
                return Err(rc::KDF);
            }
            // A storage parent decrypts, is restricted and has a cipher; a
            // signer signs, unrestricted, with or without ECDSA named.
            let parent = restricted && decrypt && !sign && symmetric && !ecdsa;
            let signer = sign && !decrypt && !restricted && !symmetric;
            if !parent && !signer {
                return Err(rc::ATTRIBUTES);
            }
        }
        Kind::KeyedHash => {
            if input.u16().ok_or(short)? != ALG_NULL {
                return Err(rc::SCHEME);
            }
            // Sealed data: no key usage at all.
            if restricted || decrypt || sign {
                return Err(rc::ATTRIBUTES);
            }
        }
    }
    let unique_at = bytes.len() - input.remaining();
    let point = match kind {
        Kind::Ecc => {
            let x = input.sized().ok_or(short)?;
            let y = input.sized().ok_or(short)?;
            match (coordinate(x), coordinate(y)) {
                (Some(x), Some(y)) => Some((x, y)),
                _ => None,
            }
        }
        Kind::KeyedHash => {
            let unique = input.sized().ok_or(short)?;
            if !unique.is_empty() && unique.len() != DIGEST {
                return Err(rc::SIZE);
            }
            None
        }
    };
    if !input.is_empty() {
        return Err(rc::SIZE);
    }
    Ok(Public {
        kind,
        attributes,
        policy,
        policy_len: policy_bytes.len(),
        unique_at,
        point,
        ecdsa,
    })
}

/// What an object holds besides its public area.
pub(crate) enum Secret {
    /// A public key loaded alone, to verify signatures.
    None,
    Ecc([u8; DIGEST]),
    Sealed {
        data: [u8; SEALED_MAX],
        len: usize,
    },
}

/// A loaded object.
pub(crate) struct Object {
    pub(crate) hierarchy: u32,
    public: [u8; PUBLIC_MAX],
    public_len: usize,
    pub(crate) name: [u8; NAME_LEN],
    pub(crate) qualified: [u8; NAME_LEN],
    pub(crate) kind: Kind,
    pub(crate) attributes: u32,
    pub(crate) policy: [u8; DIGEST],
    pub(crate) policy_len: usize,
    pub(crate) point: Option<([u8; DIGEST], [u8; DIGEST])>,
    /// A signing key names ECDSA with SHA-256 as its scheme.
    pub(crate) ecdsa: bool,
    pub(crate) auth: Auth,
    pub(crate) secret: Secret,
    /// A parent's protection seed, or a sealed object's seedValue.
    pub(crate) seed: [u8; DIGEST],
}

impl Object {
    /// An object from a complete public area, its Name computed, and its
    /// qualified Name from its parent's (a hierarchy's handle for a primary).
    pub(crate) fn new(
        hierarchy: u32,
        public: &[u8],
        parent_qualified: &[u8],
        auth: Auth,
        secret: Secret,
        seed: [u8; DIGEST],
    ) -> Result<Self, u32> {
        let parsed = parse_public(public)?;
        let mut object = Self {
            hierarchy,
            public: [0; PUBLIC_MAX],
            public_len: public.len(),
            name: name(public),
            qualified: [0; NAME_LEN],
            kind: parsed.kind,
            attributes: parsed.attributes,
            policy: parsed.policy,
            policy_len: parsed.policy_len,
            point: parsed.point,
            ecdsa: parsed.ecdsa,
            auth,
            secret,
            seed,
        };
        object
            .public
            .get_mut(..public.len())
            .ok_or(rc::SIZE)?
            .copy_from_slice(public);
        object.qualified = qualified(parent_qualified, &object.name);
        Ok(object)
    }

    pub(crate) fn public(&self) -> &[u8] {
        self.public.get(..self.public_len).unwrap_or_default()
    }

    pub(crate) fn policy(&self) -> &[u8] {
        self.policy.get(..self.policy_len).unwrap_or_default()
    }

    /// Whether it is a storage parent: a restricted decryption key.
    pub(crate) fn is_parent(&self) -> bool {
        self.kind == Kind::Ecc
            && self.attributes & (RESTRICTED | DECRYPT) == RESTRICTED | DECRYPT
            && matches!(self.secret, Secret::Ecc(_))
    }

    pub(crate) fn da_protected(&self) -> bool {
        self.attributes & NO_DA == 0
    }

    /// Marshals what a context save keeps, to be rebuilt by `unmarshal`.
    pub(crate) fn marshal(&self, out: &mut Writer<'_>) -> Option<()> {
        out.u32(self.hierarchy)?;
        out.sized(self.public())?;
        out.sized(&self.qualified)?;
        out.sized(self.auth.value())?;
        match &self.secret {
            Secret::None => out.u8(0)?,
            Secret::Ecc(scalar) => {
                out.u8(1)?;
                out.bytes(scalar)?;
            }
            Secret::Sealed { data, len } => {
                out.u8(2)?;
                out.sized(data.get(..*len)?)?;
            }
        }
        out.bytes(&self.seed)
    }

    /// Rebuilds an object `marshal` wrote; `None` unless every byte parses.
    pub(crate) fn unmarshal(bytes: &[u8]) -> Option<Self> {
        let mut input = Reader::new(bytes);
        let hierarchy = input.u32()?;
        let public = input.sized()?;
        let qualified: [u8; NAME_LEN] = input.sized()?.try_into().ok()?;
        let auth = Auth::new(input.sized()?)?;
        let secret = match input.u8()? {
            0 => Secret::None,
            1 => Secret::Ecc(input.take(DIGEST)?.try_into().ok()?),
            2 => sealed(input.sized()?)?,
            _ => return None,
        };
        let seed = input.take(DIGEST)?.try_into().ok()?;
        if !input.is_empty() {
            return None;
        }
        let mut object = Self::new(hierarchy, public, &[], auth, secret, seed).ok()?;
        object.qualified = qualified;
        Some(object)
    }
}

/// The longest object `marshal` writes.
pub(crate) const MARSHALED_MAX: usize =
    4 + (2 + PUBLIC_MAX) + (2 + NAME_LEN) + (2 + DIGEST) + 1 + (2 + SEALED_MAX) + DIGEST;

impl Drop for Object {
    fn drop(&mut self) {
        ct::zero(&mut self.seed);
        match &mut self.secret {
            Secret::None => {}
            Secret::Ecc(scalar) => ct::zero(scalar),
            Secret::Sealed { data, .. } => ct::zero(data),
        }
    }
}

/// Sealed data, refused when longer than an object holds.
pub(crate) fn sealed(bytes: &[u8]) -> Option<Secret> {
    let mut data = [0; SEALED_MAX];
    data.get_mut(..bytes.len())?.copy_from_slice(bytes);
    Some(Secret::Sealed {
        data,
        len: bytes.len(),
    })
}

/// A SHA-256 Name: the algorithm and the digest of the public area.
pub(crate) fn name(public: &[u8]) -> [u8; NAME_LEN] {
    name_of(&digest(&[public]))
}

fn name_of(hash: &[u8; DIGEST]) -> [u8; NAME_LEN] {
    let mut name = [0; NAME_LEN];
    let (alg, rest) = name.split_at_mut(2);
    alg.copy_from_slice(&SHA256.to_be_bytes());
    rest.copy_from_slice(hash);
    name
}

/// A qualified Name: the parent's qualified Name (or a hierarchy's handle)
/// hashed with the object's Name.
pub(crate) fn qualified(parent: &[u8], name: &[u8; NAME_LEN]) -> [u8; NAME_LEN] {
    name_of(&digest(&[parent, name]))
}

/// A hierarchy's proof value, which keys its tickets.
pub(crate) fn proof(seed: &[u8]) -> [u8; DIGEST] {
    kdfa(seed, b"td-vtpm proof", &[], &[])
}

/// The keys a parent's protection seed gives a child's private area.
fn storage_keys(seed: &[u8], name: &[u8]) -> (Zeroing<16>, Zeroing<16>, Zeroing<DIGEST>) {
    let cipher = Zeroing(kdfa(seed, b"STORAGE", &[name], &[]));
    let integrity = Zeroing(kdfa(seed, b"INTEGRITY", &[], &[]));
    let mut key = Zeroing([0; 16]);
    let mut iv = Zeroing([0; 16]);
    for (at, byte) in cipher.0.iter().enumerate() {
        if let Some(to) = key.0.get_mut(at).or_else(|| iv.0.get_mut(at - 16)) {
            *to = *byte;
        }
    }
    (key, iv, integrity)
}

/// The largest TPM2B_PRIVATE body this TPM writes: an integrity digest
/// and the encrypted TPM2B of a sealed object's sensitive area.
pub(crate) const PRIVATE_MAX: usize =
    2 + DIGEST + 2 + 2 + (2 + DIGEST) + (2 + DIGEST) + (2 + SEALED_MAX);

/// Wraps a sealed child's sensitive area under its parent's seed: an
/// outer HMAC over the encrypted area and the child's Name.
pub(crate) fn wrap(
    parent_seed: &[u8],
    name: &[u8],
    child: &Object,
    out: &mut Writer<'_>,
) -> Option<()> {
    let Secret::Sealed { data, len } = &child.secret else {
        return None;
    };
    let mut sensitive = Zeroing([0u8; PRIVATE_MAX]);
    let mut body = Writer::new(&mut sensitive.0);
    body.u16(0)?;
    body.u16(TYPE_KEYEDHASH)?;
    body.sized(child.auth.value())?;
    body.sized(&child.seed)?;
    body.sized(data.get(..*len)?)?;
    let length = body.len();
    let inner = u16::try_from(length - 2).ok()?;
    sensitive
        .0
        .get_mut(..2)?
        .copy_from_slice(&inner.to_be_bytes());
    let (key, iv, integrity) = storage_keys(parent_seed, name);
    let encrypted = sensitive.0.get_mut(..length)?;
    td_primitives::aes128_cfb::encrypt(&key.0, &iv.0, encrypted);
    let outer = mac(&integrity.0, &[encrypted, name]);
    out.sized(&outer)?;
    out.bytes(encrypted)?;
    Some(())
}

/// Unwraps a private area under its parent's seed: the authorization,
/// seedValue and sealed data, after the outer HMAC verifies.
pub(crate) fn unwrap(
    parent_seed: &[u8],
    name: &[u8],
    private: &[u8],
) -> Option<(Auth, [u8; DIGEST], Secret)> {
    let mut input = Reader::new(private);
    let outer = input.sized()?;
    let encrypted = input.take(input.remaining())?;
    let (key, iv, integrity) = storage_keys(parent_seed, name);
    if !ct::eq(&mac(&integrity.0, &[encrypted, name]), outer) {
        return None;
    }
    let mut sensitive = Zeroing([0u8; PRIVATE_MAX]);
    let plain = sensitive.0.get_mut(..encrypted.len())?;
    plain.copy_from_slice(encrypted);
    td_primitives::aes128_cfb::decrypt(&key.0, &iv.0, plain);
    let parsed = (|| {
        let mut input = Reader::new(plain);
        let inner = input.sized()?;
        if !input.is_empty() {
            return None;
        }
        let mut input = Reader::new(inner);
        if input.u16()? != TYPE_KEYEDHASH {
            return None;
        }
        let auth = Auth::new(input.sized()?)?;
        let seed: [u8; DIGEST] = input.sized()?.try_into().ok()?;
        let secret = sealed(input.sized()?)?;
        input.is_empty().then_some((auth, seed, secret))
    })();
    parsed
}

/// The longest outsideInfo creation data records.
pub(crate) const OUTSIDE_MAX: usize = 64;

/// What creates an object: a parent's Name and qualified Name (a
/// hierarchy's handle for both, for a primary), its hierarchy and that
/// hierarchy's proof.
pub(crate) struct Creator<'a> {
    pub(crate) name: &'a [u8],
    pub(crate) qualified: &'a [u8],
    pub(crate) hierarchy: u32,
    pub(crate) proof: [u8; DIGEST],
}

/// TPM2B_CREATION_DATA, its digest and a creation ticket, for the object
/// `name` that `creator` made.
pub(crate) fn creation(
    out: &mut Writer<'_>,
    locality: u8,
    creator: &Creator<'_>,
    name: &[u8; NAME_LEN],
    outside: &[u8],
) -> Option<()> {
    let mut data = [0u8; 4 + 2 + 1 + 2 + 2 * (2 + NAME_LEN) + 2 + OUTSIDE_MAX];
    let mut body = Writer::new(&mut data);
    body.u32(0)?; // no PCRs selected
    body.sized(&[])?; // so no PCR digest
    body.u8(1u8.checked_shl(u32::from(locality))?)?;
    body.u16(if creator.name.len() == 4 {
        ALG_NULL
    } else {
        SHA256
    })?;
    body.sized(creator.name)?;
    body.sized(creator.qualified)?;
    body.sized(outside)?;
    let used = body.len();
    let data = data.get(..used)?;
    let hash = digest(&[data]);
    out.sized(data)?;
    out.sized(&hash)?;
    out.u16(ST_CREATION)?;
    out.u32(creator.hierarchy)?;
    out.sized(&mac(
        &creator.proof,
        &[&ST_CREATION.to_be_bytes(), name, &hash],
    ))
}

/// Copies `public` into `out` with its `unique` replaced by `unique`, a
/// list of TPM2Bs.
pub(crate) fn with_unique(
    public: &[u8],
    unique_at: usize,
    unique: &[&[u8]],
    out: &mut [u8; PUBLIC_MAX],
) -> Option<usize> {
    let mut writer = Writer::new(out);
    writer.bytes(public.get(..unique_at)?)?;
    for part in unique {
        writer.sized(part)?;
    }
    Some(writer.len())
}
