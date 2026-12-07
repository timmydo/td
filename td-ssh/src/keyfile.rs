//! `openssh-key-v1` Ed25519 and composite private keys and one-line public keys: existing
//! files, host keys above all, stay valid across the move from OpenSSH.

use crate::error::{Error, Result};
use crate::kex::Secret32;
use crate::kex::{ed25519_signature_blob_in, HOST_KEY_ALGORITHM};
use crate::signature::{self, Material};
use crate::wire::{Reader, Wiped, Writer};
use std::io::{Read, Write};
use td_primitives::aes256_ctr::Aes256Ctr;
use td_primitives::bcrypt_pbkdf::bcrypt_pbkdf;
use td_primitives::curve25519::ed25519;
use td_primitives::sha::{Digest, Sha256};

const MAGIC: &[u8] = b"openssh-key-v1\0";
const BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
const END: &str = "-----END OPENSSH PRIVATE KEY-----";
const CIPHER_NONE: &str = "none";
const CIPHER_AES: &str = "aes256-ctr";
const KDF_NONE: &str = "none";
const KDF_BCRYPT: &str = "bcrypt";
const AES_KEY_LEN: usize = 32;
const AES_IV_LEN: usize = 16;
const AES_BLOCK: usize = 16;
const NONE_BLOCK: usize = 8;
/// A work factor beyond this is treated as hostile: it would pin a CPU for
/// hours decoding a file someone else handed over.
const MAX_ROUNDS: u32 = 1024;
/// Bounds armored Ed25519 and composite files before decoding.
pub const MAX_PRIVATE_KEY_FILE: usize = 16 * 1024;

/// The secret section without its comment and padding: two check words, then the
/// algorithm, public key and both halves of the private one, each length-prefixed.
const SECRET_SECTION_FIXED: usize = 8 + (4 + HOST_KEY_ALGORITHM.len()) + (4 + 32) + (4 + 64) + 4;
/// The rest of the file around that section: magic, cipher, KDF and its options, the
/// key count and the public blob, all a good deal smaller than this.
const OUTER_ROOM: usize = 256;

fn secret_section_size(comment: usize, block: usize) -> usize {
    SECRET_SECTION_FIXED
        .saturating_add(comment)
        .saturating_add(block)
}

/// Clear the owned armored key text.
pub fn wipe_text(text: String) {
    drop(Wiped(text.into_bytes()));
}

/// Fill the final allocation without growing after any secret has been written.
fn encoded_text(
    admission: &impl td_alloc::Reservations,
    size: usize,
    write: impl FnOnce(&mut &mut [u8]) -> std::io::Result<()>,
) -> Result<String> {
    let mut bytes = Wiped(td_alloc::filled_vec(admission, size, 0)?);
    let mut out = bytes.0.as_mut_slice();
    write(&mut out)?;
    if !out.is_empty() {
        return Err(Error::Io(std::io::ErrorKind::InvalidData.into()));
    }
    String::from_utf8(std::mem::take(&mut bytes.0)).map_err(|e| {
        drop(Wiped(e.into_bytes()));
        Error::Io(std::io::ErrorKind::InvalidData.into())
    })
}

/// The fingerprint's base64 drops padding, as OpenSSH prints it.
pub fn fingerprint_of_blob(blob: &[u8]) -> String {
    format!("{}", fingerprint(blob))
}

pub(crate) fn fingerprint(blob: &[u8]) -> impl std::fmt::Display {
    struct Fingerprint([u8; 32]);
    impl std::fmt::Display for Fingerprint {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let mut encoded = [0; 44];
            let used = td_encoding::base64_into(&self.0, &mut encoded).ok_or(std::fmt::Error)?;
            let encoded = std::str::from_utf8(encoded.get(..used).ok_or(std::fmt::Error)?)
                .map_err(|_| std::fmt::Error)?;
            f.write_str("SHA256:")?;
            f.write_str(encoded.trim_end_matches('='))
        }
    }
    Fingerprint(Sha256::digest(blob))
}

/// One plain `algorithm BASE64 [comment]` public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    pub key: Material,
    pub comment: String,
}

impl PublicKey {
    pub fn parse_line(admission: &impl td_alloc::Reservations, line: &str) -> Result<Self> {
        let (key, comment) = Self::line_key(admission, line)?;
        Ok(Self {
            key,
            comment: td_alloc::string_in(admission, comment)?,
        })
    }

    pub(crate) fn line_key<'a>(
        admission: &impl td_alloc::Reservations,
        line: &'a str,
    ) -> Result<(Material, &'a str)> {
        let mut parts = line.trim().splitn(3, [' ', '\t']);
        let algorithm = parts.next().unwrap_or_default();
        let encoded = parts
            .next()
            .ok_or_else(|| Error::refused("public key has no key data"))?;
        if !crate::signature::AVAILABLE.contains(&algorithm) {
            return Err(Error::refused("unsupported public key algorithm"));
        }
        let mut bytes = [0; crate::signature::MAX_PUBLIC_BLOB];
        let length = td_encoding::from_base64_into(encoded.as_bytes(), &mut bytes)
            .ok_or_else(|| Error::refused("public key is not base64"))?;
        let blob = bytes
            .get(..length)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData))?;
        let key = Material::parse_in(admission, blob)
            .map_err(|e| key_error(e, "public key data is malformed"))?;
        if key.algorithm() != algorithm {
            return Err(Error::refused("public key algorithm mismatch"));
        }
        Ok((key, parts.next().unwrap_or_default().trim()))
    }

    pub fn blob(&self) -> Result<Vec<u8>> {
        self.key.blob()
    }

    pub fn to_line(&self) -> Result<String> {
        let admission = td_alloc::ScopedReservations;
        self.line_for_blob(&admission, &self.key.blob_in(&admission)?)
    }

    pub(crate) fn line_for_blob(
        &self,
        admission: &impl td_alloc::Reservations,
        blob: &[u8],
    ) -> Result<String> {
        let encoded = blob
            .len()
            .div_ceil(3)
            .checked_mul(4)
            .ok_or(td_alloc::Error)?;
        let algorithm = self.key.algorithm();
        let capacity = encoded
            .saturating_add(algorithm.len())
            .saturating_add(self.comment.len())
            .saturating_add(2 + usize::from(!self.comment.is_empty()));
        encoded_text(admission, capacity, |out| {
            out.write_all(algorithm.as_bytes())?;
            out.write_all(b" ")?;
            let (field, tail) = std::mem::take(out)
                .split_at_mut_checked(encoded)
                .ok_or(std::io::ErrorKind::WriteZero)?;
            td_encoding::base64_into(blob, field).ok_or(std::io::ErrorKind::WriteZero)?;
            *out = tail;
            if !self.comment.is_empty() {
                out.write_all(b" ")?;
                out.write_all(self.comment.as_bytes())?;
            }
            out.write_all(b"\n")
        })
    }

    pub fn fingerprint(&self, admission: &impl td_alloc::Reservations) -> Result<String> {
        let blob = self.key.blob_in(admission)?;
        td_alloc::format_in(admission, format_args!("{}", fingerprint(&blob)))
            .map_err(|_| td_alloc::Error.into())
    }
}

/// An `openssh-key-v1` file as read, before any passphrase is known.
pub struct PrivateKeyFile {
    public: Material,
    encrypted: bool,
    salt: Vec<u8>,
    rounds: u32,
    secret_section: Wiped,
}

pub(crate) fn read_bounded_bytes(
    admission: &impl td_alloc::Reservations,
    file: &mut std::fs::File,
    limit: usize,
) -> std::io::Result<Wiped> {
    if file.metadata()?.len() > limit as u64 {
        return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    // A pipe has no size and a regular file may grow. Read to EOF
    // into one fixed allocation so relocating a key cannot leave a copy.
    let mut bytes = Wiped(
        td_alloc::filled_vec(admission, limit.saturating_add(1), 0)
            .map_err(|_| std::io::ErrorKind::OutOfMemory)?,
    );
    let mut used = 0;
    while let Some(room) = bytes.0.get_mut(used..) {
        match file.read(room) {
            Ok(0) => break,
            Ok(n) => used += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        if used > limit {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
    }
    bytes.0.truncate(used);
    Ok(bytes)
}

impl PrivateKeyFile {
    /// `parse` of a file's bytes, which are wiped however it goes.
    pub fn parse_owned(admission: &impl td_alloc::Reservations, bytes: Vec<u8>) -> Result<Self> {
        let bytes = Wiped(bytes);
        let text = std::str::from_utf8(&bytes.0)
            .map_err(|_| Error::refused("private key file is not text"))?;
        Self::parse(admission, text)
    }

    pub(crate) fn read_file(
        admission: &impl td_alloc::Reservations,
        file: &mut std::fs::File,
    ) -> Result<Self> {
        let mut bytes = read_bounded_bytes(admission, file, MAX_PRIVATE_KEY_FILE).map_err(|e| {
            if e.kind() == std::io::ErrorKind::FileTooLarge {
                Error::refused("private key file is too large")
            } else {
                e.into()
            }
        })?;
        Self::parse_owned(admission, std::mem::take(&mut bytes.0))
    }

    pub fn parse(admission: &impl td_alloc::Reservations, text: &str) -> Result<Self> {
        if text.len() > MAX_PRIVATE_KEY_FILE {
            return Err(Error::refused("private key file is too large"));
        }
        let body = {
            let mut lines = text.lines().map(str::trim);
            if lines.next() != Some(BEGIN) {
                return Err(Error::refused(
                    "not an OpenSSH private key (openssh-key-v1)",
                ));
            }
            let mut body = Wiped(td_alloc::with_capacity_in(admission, text.len())?);
            let mut closed = false;
            for line in lines {
                if line == END {
                    closed = true;
                    break;
                }
                td_alloc::extend_from_slice_in(admission, &mut body.0, line.as_bytes())?;
            }
            if !closed {
                return Err(Error::refused("private key file has no end marker"));
            }
            body
        };
        let not_base64 = || Error::refused("private key is not base64");
        let mut decoded = Wiped(td_alloc::filled_vec(admission, body.len() / 4 * 3, 0)?);
        let used = td_encoding::from_base64_into(&body, &mut decoded.0).ok_or_else(not_base64)?;
        drop(body);
        let structure = decoded
            .get(..used)
            .and_then(|data| data.strip_prefix(MAGIC))
            .ok_or_else(|| Error::refused("private key has the wrong magic"))?;
        let mut reader = Reader::new(structure);
        let bad = |_| Error::refused("private key structure is malformed");
        let cipher = reader.str().map_err(bad)?;
        let kdf = reader.str().map_err(bad)?;
        let kdf_options = reader.string().map_err(bad)?;
        let key_count = reader.u32().map_err(bad)?;
        if key_count != 1 {
            return Err(Error::refused("private key file holds more than one key"));
        }
        let public_blob = reader.string().map_err(bad)?;
        let secret_section = Wiped(td_alloc::copy_vec(
            admission,
            reader.string().map_err(bad)?,
        )?);
        let (salt, rounds) = match kdf {
            KDF_NONE => {
                if !kdf_options.is_empty() {
                    return Err(Error::refused("private key has stray KDF options"));
                }
                (Vec::new(), 0)
            }
            KDF_BCRYPT => {
                let mut options = Reader::new(kdf_options);
                let salt = options.string().map_err(bad)?;
                let rounds = options.u32().map_err(bad)?;
                options.finish().map_err(bad)?;
                if rounds == 0 || rounds > MAX_ROUNDS || salt.is_empty() {
                    return Err(Error::refused("private key has unusable KDF parameters"));
                }
                (td_alloc::copy_vec(admission, salt)?, rounds)
            }
            other => {
                return Err(Error::refused_in(
                    admission,
                    format_args!("unsupported private key KDF: {other}"),
                ))
            }
        };
        match (cipher, kdf) {
            (CIPHER_NONE, KDF_NONE) | (CIPHER_AES, KDF_BCRYPT) => {}
            (other, _) => {
                return Err(Error::refused_in(
                    admission,
                    format_args!("unsupported private key cipher: {other}"),
                ))
            }
        }
        let public = Material::parse_in(admission, public_blob)
            .map_err(|e| key_error(e, "private key public data is malformed"))?;
        Ok(Self {
            public,
            encrypted: cipher == CIPHER_AES,
            salt,
            rounds,
            secret_section,
        })
    }

    pub(crate) fn into_public(self) -> PublicKey {
        PublicKey {
            key: self.public,
            comment: String::new(),
        }
    }
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    pub fn public(&self) -> &Material {
        &self.public
    }

    /// The decrypted key. `None` passphrase on an encrypted file, or a wrong
    /// one, reports the same refusal.
    pub fn decrypt(
        &self,
        admission: &impl td_alloc::Reservations,
        passphrase: Option<&[u8]>,
    ) -> Result<PrivateKey> {
        let decrypted;
        let (section, block) = if self.is_encrypted() {
            let passphrase = passphrase
                .filter(|p| !p.is_empty())
                .ok_or_else(wrong_passphrase)?;
            let mut section = Wiped(td_alloc::copy_vec(admission, &self.secret_section)?);
            apply_key_cipher(passphrase, &self.salt, self.rounds, &mut section.0)?;
            decrypted = section;
            (decrypted.0.as_slice(), AES_BLOCK)
        } else {
            (self.secret_section.0.as_slice(), NONE_BLOCK)
        };
        parse_secret_section(admission, section, block, &self.public).map_err(|error| match error {
            Error::Refused(_) | Error::Protocol(_) if self.is_encrypted() => wrong_passphrase(),
            other => key_error(other, "private key contents are malformed"),
        })
    }
}

fn key_error(error: Error, message: &str) -> Error {
    match error {
        Error::Protocol(_) => Error::refused(message),
        other => other,
    }
}

fn wrong_passphrase() -> Error {
    Error::refused("incorrect passphrase supplied to decrypt private key")
}

fn apply_key_cipher(pass: &[u8], salt: &[u8], rounds: u32, data: &mut [u8]) -> Result<()> {
    let mut derived = [0u8; AES_KEY_LEN + AES_IV_LEN];
    let mut keystream = || -> Result<()> {
        bcrypt_pbkdf(pass, salt, rounds, &mut derived).map_err(|_| wrong_passphrase())?;
        let (key, iv) = derived.split_at(AES_KEY_LEN);
        let key: &[u8; AES_KEY_LEN] = key.try_into().map_err(|_| wrong_passphrase())?;
        let iv: &[u8; AES_IV_LEN] = iv.try_into().map_err(|_| wrong_passphrase())?;
        Aes256Ctr::new(key, iv).apply(data);
        Ok(())
    };
    let result = keystream();
    td_primitives::ct::zero(&mut derived);
    result
}

fn parse_secret_section(
    admission: &impl td_alloc::Reservations,
    section: &[u8],
    block: usize,
    public: &Material,
) -> Result<PrivateKey> {
    let invalid = || Error::refused("private key contents are malformed");
    if section.is_empty() || !section.len().is_multiple_of(block) {
        return Err(invalid());
    }
    let mut reader = Reader::new(section);
    let check_a = reader.u32().map_err(|_| invalid())?;
    let check_b = reader.u32().map_err(|_| invalid())?;
    // The check ints are how a wrong passphrase shows; nothing else is read.
    if check_a != check_b {
        return Err(invalid());
    }
    let bad = |_| Error::refused("private key contents are malformed");
    if reader.str().map_err(bad)? != public.algorithm()
        || reader.string().map_err(bad)? != public.raw()
    {
        return Err(Error::refused("private key does not match its public half"));
    }
    // Borrowed from the section, which the caller wipes: no copy of the seed.
    let combined = reader.string().map_err(bad)?;
    let comment = reader.string().map_err(bad)?;
    // Deterministic padding 1, 2, 3, ... is required: OpenSSH writes and checks it.
    for (index, byte) in reader.rest().iter().enumerate() {
        if usize::from(*byte) != index + 1 {
            return Err(Error::refused("private key padding is malformed"));
        }
    }
    let mut key = match public {
        Material::Ed25519(key) => {
            let (seed, copy) = combined.split_at_checked(32).ok_or_else(invalid)?;
            if copy != key {
                return Err(invalid());
            }
            PrivateKey::from_seed_in(admission, seed.try_into().map_err(bad_length)?, "")?
        }
        Material::CompositeEd448(_) => {
            let (seed, ed) = combined.split_at_checked(32).ok_or_else(invalid)?;
            PrivateKey::composite_ed448_in(
                admission,
                seed.try_into().map_err(bad_length)?,
                EdSeed(ed.try_into().map_err(bad_length)?),
                "",
            )?
        }
        Material::Composite(_) => {
            let mut parts = Reader::new(combined);
            let seed = parts.bytes(32)?.try_into().map_err(bad_length)?;
            let integer = signature::positive(parts.string()?)?;
            parts.finish()?;
            let mut scalar = Scalar([0; 48]);
            scalar
                .0
                .get_mut(48 - integer.len()..)
                .ok_or_else(invalid)?
                .copy_from_slice(integer);
            PrivateKey::composite_in(admission, seed, scalar, "")?
        }
    };
    if key.public.key != *public {
        return Err(Error::refused("private key does not match its public half"));
    }
    let length = comment
        .utf8_chunks()
        .map(|chunk| chunk.valid().len() + if chunk.invalid().is_empty() { 0 } else { 3 })
        .sum();
    td_alloc::reserve_string_in(admission, &mut key.public.comment, length)?;
    for chunk in comment.utf8_chunks() {
        td_alloc::push_str_in(admission, &mut key.public.comment, chunk.valid())?;
        if !chunk.invalid().is_empty() {
            td_alloc::push_str_in(admission, &mut key.public.comment, "\u{fffd}")?;
        }
    }
    Ok(key)
}

fn bad_length(_: std::array::TryFromSliceError) -> Error {
    Error::refused("private key contents are malformed")
}

struct Scalar([u8; 48]);
impl Drop for Scalar {
    fn drop(&mut self) {
        td_primitives::ct::zero(&mut self.0);
    }
}
struct EdSeed([u8; 57]);
impl Drop for EdSeed {
    fn drop(&mut self) {
        td_primitives::ct::zero(&mut self.0);
    }
}
enum Signing {
    Ed25519(ed25519::SigningKey),
    Composite(Scalar),
    CompositeEd448(EdSeed),
}

pub struct PrivateKey {
    signing: Signing,
    pub(crate) public: PublicKey,
    seed: Secret32,
}

impl PrivateKey {
    pub fn from_seed(seed: &[u8; 32], comment: &str) -> Result<Self> {
        let admission = td_alloc::ScopedReservations;
        Self::from_seed_in(&admission, seed, comment)
    }

    pub(crate) fn from_seed_in(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        comment: &str,
    ) -> Result<Self> {
        let ed = ed25519::SigningKey::from_seed(seed)
            .map_err(|_| Error::refused("invalid Ed25519 secret"))?;
        Ok(Self {
            public: PublicKey {
                key: Material::Ed25519(ed.public_key()),
                comment: td_alloc::string_in(admission, comment)?,
            },
            signing: Signing::Ed25519(ed),
            seed: Secret32(*seed),
        })
    }

    fn composite_in(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        scalar: Scalar,
        comment: &str,
    ) -> Result<Self> {
        let material = signature::composite_public(admission, seed, &scalar.0)?;
        Self::from_composite(
            admission,
            seed,
            material,
            Signing::Composite(scalar),
            comment,
        )
    }
    fn composite_ed448_in(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        ed: EdSeed,
        comment: &str,
    ) -> Result<Self> {
        let material = signature::ed448_public(admission, seed, &ed.0)?;
        Self::from_composite(
            admission,
            seed,
            material,
            Signing::CompositeEd448(ed),
            comment,
        )
    }
    fn from_composite(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        material: Material,
        signing: Signing,
        comment: &str,
    ) -> Result<Self> {
        Ok(Self {
            seed: Secret32(*seed),
            signing,
            public: PublicKey {
                key: material,
                comment: td_alloc::string_in(admission, comment)?,
            },
        })
    }
    pub(crate) fn generate_composite(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        comment: &str,
        mut random: impl FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<Self> {
        let mut scalar = Scalar([0; 48]);
        loop {
            random(&mut scalar.0)?;
            if td_primitives::ec::p384::SecretKey::from_bytes(&scalar.0).is_ok() {
                break;
            }
        }
        Self::composite_in(admission, seed, scalar, comment)
    }
    pub(crate) fn generate_ed448(
        admission: &impl td_alloc::Reservations,
        seed: &[u8; 32],
        comment: &str,
        mut random: impl FnMut(&mut [u8]) -> Result<()>,
    ) -> Result<Self> {
        let mut ed = EdSeed([0; 57]);
        random(&mut ed.0)?;
        Self::composite_ed448_in(admission, seed, ed, comment)
    }
    pub(crate) fn write_signer(&self, mut out: impl std::io::Write) -> Result<()> {
        let (tag, extra): (u8, &[u8]) = match &self.signing {
            Signing::Ed25519(_) => (0, &[]),
            Signing::Composite(scalar) => (1, &scalar.0),
            Signing::CompositeEd448(ed) => (2, &ed.0),
        };
        out.write_all(&[tag])?;
        out.write_all(&self.seed.0)?;
        out.write_all(extra)?;
        Ok(())
    }
    pub(crate) fn read_signer(
        admission: &impl td_alloc::Reservations,
        mut input: impl std::io::Read,
    ) -> Result<Self> {
        let mut tag = [0];
        input.read_exact(&mut tag)?;
        let mut seed = Secret32([0; 32]);
        input.read_exact(&mut seed.0)?;
        match tag {
            [0] => Self::from_seed_in(admission, &seed.0, ""),
            [1] => {
                let mut scalar = Scalar([0; 48]);
                input.read_exact(&mut scalar.0)?;
                Self::composite_in(admission, &seed.0, scalar, "")
            }
            [2] => {
                let mut ed = EdSeed([0; 57]);
                input.read_exact(&mut ed.0)?;
                Self::composite_ed448_in(admission, &seed.0, ed, "")
            }
            _ => Err(Error::protocol("unknown signer key type")),
        }
    }
    pub fn public(&self) -> &PublicKey {
        &self.public
    }
    pub fn sign_blob(&self, message: &[u8]) -> Result<Vec<u8>> {
        self.sign_blob_in(&td_alloc::ScopedReservations, message)
    }
    pub(crate) fn sign_blob_in(
        &self,
        admission: &impl td_alloc::Reservations,
        message: &[u8],
    ) -> Result<Vec<u8>> {
        match &self.signing {
            Signing::Ed25519(ed) => ed25519_signature_blob_in(
                admission,
                &ed.sign(message)
                    .map_err(|_| Error::refused("Ed25519 signing was refused"))?,
            ),
            Signing::CompositeEd448(ed) => {
                signature::ed448_sign(admission, &self.seed.0, &ed.0, message)
            }
            Signing::Composite(scalar) => {
                signature::composite_sign(admission, &self.seed.0, &scalar.0, message)
            }
        }
    }

    /// The part that holds the seed, written once into room for all of it, so that
    /// no earlier and shorter copy is left behind on the heap.
    fn write_secret_section(&self, secret: &mut Writer, check: u32) {
        let start = secret.as_slice().len();
        secret.u32(check).u32(check);
        secret
            .str(self.public.key.algorithm())
            .string(self.public.key.raw());
        match &self.signing {
            Signing::Ed25519(_) => {
                secret.u32(64).raw(&self.seed.0).raw(self.public.key.raw());
            }
            Signing::CompositeEd448(ed) => {
                secret.nested(|fields| {
                    fields.raw(&self.seed.0).raw(&ed.0);
                });
            }
            Signing::Composite(scalar) => {
                secret.nested(|fields| {
                    fields.raw(&self.seed.0).mpint(&scalar.0);
                });
            }
        }
        secret.str(&self.public.comment);
        let mut pad = 1u8;
        while !(secret.as_slice().len() - start).is_multiple_of(NONE_BLOCK) {
            secret.u8(pad);
            pad = pad.wrapping_add(1);
        }
    }

    fn extra_room(&self) -> usize {
        if !matches!(self.signing, Signing::Ed25519(_)) {
            self.public.key.raw().len() + 128
        } else {
            0
        }
    }

    /// Writes `openssh-key-v1` in the clear, as every form of this text is the key.
    /// `check` comes from the caller's entropy.
    pub fn to_file(&self, check: u32) -> Result<String> {
        let admission = td_alloc::ScopedReservations;
        self.to_file_in(&admission, check)
    }

    pub(crate) fn to_file_in(
        &self,
        admission: &impl td_alloc::Reservations,
        check: u32,
    ) -> Result<String> {
        let key = &self.public.key;
        let section = secret_section_size(self.public.comment.len(), NONE_BLOCK)
            .saturating_add(self.extra_room());
        let mut writer = Writer::reserved_in(
            admission,
            section
                .saturating_add(OUTER_ROOM)
                .saturating_add(key.raw().len()),
        )?;
        writer.raw(MAGIC);
        writer.str(CIPHER_NONE).str(KDF_NONE).string(&[]);
        writer.u32(1);
        writer.nested(|w| {
            w.str(key.algorithm()).string(key.raw());
        });
        writer.nested(|w| self.write_secret_section(w, check));
        let structure = writer.into_wiped();
        armor(admission, BEGIN, END, &structure)
    }
}

/// OpenSSH wraps base64 at 70 columns for keys and signatures.
pub(crate) fn armor(
    admission: &impl td_alloc::Reservations,
    begin: &str,
    end: &str,
    structure: &[u8],
) -> Result<String> {
    let encoded = structure
        .len()
        .div_ceil(3)
        .checked_mul(4)
        .ok_or(td_alloc::Error)?;
    let capacity = encoded
        .saturating_add(encoded.div_ceil(70))
        .saturating_add(begin.len() + end.len() + 2);
    encoded_text(admission, capacity, |out| {
        out.write_all(begin.as_bytes())?;
        out.write_all(b"\n")?;
        // 105 input bytes encode to two complete 70-column lines.
        struct Lines([u8; 140]);
        impl Drop for Lines {
            fn drop(&mut self) {
                td_primitives::ct::zero(&mut self.0);
            }
        }
        let mut block = Lines([0; 140]);
        for input in structure.chunks(105) {
            let n = td_encoding::base64_into(input, &mut block.0)
                .ok_or(std::io::ErrorKind::WriteZero)?;
            for line in block
                .0
                .get(..n)
                .ok_or(std::io::ErrorKind::InvalidData)?
                .chunks(70)
            {
                out.write_all(line)?;
                out.write_all(b"\n")?;
            }
        }
        out.write_all(end.as_bytes())?;
        out.write_all(b"\n")
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use td_encoding::{base64, from_base64};
    static UNLIMITED: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;

    /// A real OpenSSH_10.3p1 `ssh-keygen -a 2 -Z aes256-ctr` file, comment `td-ssh fixture`
    /// and passphrase `hunter2`: a test fixture, not a real identity.
    const ENCRYPTED_FIXTURE: &str = include_str!("../tests/fixtures/protected_ed25519");

    #[test]
    fn composite_signatures_use_the_callers_allowance() {
        for key in [
            PrivateKey::composite_in(&UNLIMITED, &[5; 32], Scalar([0x81; 48]), "").unwrap(),
            PrivateKey::composite_ed448_in(&UNLIMITED, &[5; 32], EdSeed([6; 57]), "").unwrap(),
        ] {
            let blob = key.public().blob().unwrap();
            td_alloc::with_reservation_limit(0, || {
                let zero = td_alloc::Alloc::new(0);
                assert!(
                    matches!(Material::parse_in(&zero,&blob),Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::OutOfMemory)
                );
                assert!(
                    matches!(key.sign_blob_in(&zero,b"data"),Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::OutOfMemory)
                );
                let policy = td_alloc::Alloc::new(2);
                let material = Material::parse_in(&policy, &blob).unwrap();
                let signature = key.sign_blob_in(&policy, b"data").unwrap();
                material.verify(b"data", &signature).unwrap();
            });
        }
    }

    #[test]
    fn ed448_composite_matches_rfc10073_appendix_e() {
        let mut vectors = include_str!("../tests/fixtures/mldsa87-ed448-rfc10073")
            .lines()
            .map(|l| from_base64(l).unwrap());
        let public = vectors.next().unwrap();
        let private = vectors.next().unwrap();
        let signature = vectors.next().unwrap();
        assert!(vectors.next().is_none());
        let (seed, ed) = private.split_at(32);
        let key = PrivateKey::composite_ed448_in(
            &UNLIMITED,
            seed.try_into().unwrap(),
            EdSeed(ed.try_into().unwrap()),
            "RFC 10073",
        )
        .unwrap();
        assert_eq!(key.public.key.raw(), public);
        let public = Material::parse(&key.public.blob().unwrap()).unwrap();
        let message = b"The quick brown fox jumps over the lazy dog.";
        let verify = |raw: &[u8]| {
            let mut w = Writer::new();
            w.str(signature::ED448).string(raw);
            public.verify(message, w.as_slice())
        };
        assert!(verify(&signature).is_ok());
        for index in [0, td_primitives::mldsa87::SIGNATURE_LEN] {
            let mut changed = signature.clone();
            changed[index] ^= 1;
            assert!(verify(&changed).is_err());
        }
        assert!(verify(&signature[..signature.len() - 1]).is_err());
        let text = key.to_file(9).unwrap();
        let parsed = PrivateKeyFile::parse(&UNLIMITED, &text)
            .unwrap()
            .decrypt(&UNLIMITED, None)
            .unwrap();
        assert_eq!(key.public(), parsed.public());
        assert!(public
            .verify(message, &parsed.sign_blob(message).unwrap())
            .is_ok());
        let armored = crate::keygen::sign_message(&UNLIMITED, &parsed, "file", message).unwrap();
        assert_eq!(
            crate::keygen::verify_signature(&UNLIMITED, &armored, "file", message).unwrap(),
            public
        );
    }

    #[test]
    fn ed448_composite_refuses_malformed_keys() {
        let key =
            PrivateKey::composite_ed448_in(&UNLIMITED, &[1; 32], EdSeed([2; 57]), "").unwrap();
        let raw = key.public.key.raw();
        let accepts = |raw: &[u8]| {
            let mut blob = Writer::new();
            blob.str(signature::ED448).string(raw);
            Material::parse(blob.as_slice()).is_ok()
        };
        assert!(!accepts(&raw[..raw.len() - 1]));
        let mut malformed = raw.to_vec();
        malformed.push(0);
        assert!(!accepts(&malformed));
        malformed.pop();
        malformed[td_primitives::mldsa87::PUBLIC_LEN..].fill(0);
        assert!(!accepts(&malformed));

        let mut secret = [2; 89];
        secret[..32].fill(1);
        let accepts_private = |seeds: &[u8]| {
            let mut section = Writer::new();
            section
                .u32(0)
                .u32(0)
                .str(signature::ED448)
                .string(raw)
                .string(seeds)
                .str("");
            let mut padding = 1;
            while !section.as_slice().len().is_multiple_of(NONE_BLOCK) {
                section.u8(padding);
                padding += 1;
            }
            parse_secret_section(&UNLIMITED, section.as_slice(), NONE_BLOCK, &key.public.key)
                .is_ok()
        };
        assert!(accepts_private(&secret));
        assert!(!accepts_private(&secret[..88]));
        assert!(!accepts_private(&[0; 90]));
        for index in [0, 32] {
            let mut other = secret;
            other[index] ^= 1;
            assert!(!accepts_private(&other));
        }
    }

    /// Growing would leave a shorter copy of the seed on the heap, unwiped.
    #[test]
    fn the_seed_bearing_section_is_written_into_room_made_up_front() {
        for comment in [
            "",
            "c",
            "a rather longer comment than most people would write",
        ] {
            for key in [
                PrivateKey::from_seed(&[5; 32], comment).unwrap(),
                PrivateKey::composite_in(&UNLIMITED, &[5; 32], Scalar([0x81; 48]), comment)
                    .unwrap(),
                PrivateKey::composite_ed448_in(&UNLIMITED, &[5; 32], EdSeed([6; 57]), comment)
                    .unwrap(),
            ] {
                let size = secret_section_size(comment.len(), NONE_BLOCK) + key.extra_room();
                let mut section = Writer::with_capacity(size);
                key.write_secret_section(&mut section, 7);
                assert_eq!(section.capacity(), size, "grew past its room");
                assert!(section.as_slice().len() <= size);
            }
        }
    }

    #[test]
    fn base64_matches_rfc4648_and_is_strict() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ];
        for (plain, encoded) in cases {
            assert_eq!(base64(plain), *encoded);
            assert_eq!(from_base64(encoded).unwrap(), *plain);
        }
        for bad in [
            "Z", "Zg=", "Z===", "Zh==", "Zm9=", "Zg==Zg==", "=g==", "Z!==", "Zm=v",
        ] {
            assert!(from_base64(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_parsed_key_file_wipes_its_secret_section() {
        let mut parsed = PrivateKeyFile::parse(
            &UNLIMITED,
            &PrivateKey::from_seed(&[4; 32], "")
                .unwrap()
                .to_file(1)
                .unwrap(),
        )
        .unwrap();
        assert!(parsed.secret_section.iter().any(|byte| *byte != 0));
        parsed.secret_section.wipe();
        assert!(parsed.secret_section.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn unencrypted_files_round_trip() {
        let key = PrivateKey::from_seed(&[5; 32], "alice@host").unwrap();
        let file = td_alloc::with_reservation_limit(0, || {
            key.to_file_in(&td_alloc::Alloc::new(2), 0x1234_5678)
        })
        .unwrap();
        let parsed = PrivateKeyFile::parse(&UNLIMITED, &file).unwrap();
        assert!(!parsed.is_encrypted());
        assert_eq!(parsed.public(), &key.public.key);
        let back = parsed.decrypt(&UNLIMITED, None).unwrap();
        assert_eq!(back.public.comment, "alice@host");
        assert_eq!(back.seed.0, [5; 32]);
    }

    #[test]
    fn admission_covers_armored_input_and_each_decryption_attempt() {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        for limit in 0..=7 {
            let admission = td_alloc::Alloc::new(limit);
            let (mut writer, reader) = UnixStream::pair().unwrap();
            writer.write_all(ENCRYPTED_FIXTURE.as_bytes()).unwrap();
            drop(writer);
            let mut file = std::fs::File::from(OwnedFd::from(reader));
            let result = td_alloc::with_reservation_limit(0, || {
                let key = PrivateKeyFile::read_file(&admission, &mut file)?;
                key.decrypt(&admission, Some(b"hunter2"))
            });
            if limit < 7 {
                assert!(
                    matches!(result, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::OutOfMemory),
                    "limit {limit}"
                );
            } else {
                assert_eq!(result.unwrap().public.comment, "td-ssh fixture");
            }
        }
    }

    #[test]
    fn imported_comments_replace_invalid_utf8_in_one_reservation() {
        let key = PrivateKey::from_seed(&[5; 32], "example").unwrap();
        let mut parsed = PrivateKeyFile::parse(&UNLIMITED, &key.to_file(1).unwrap()).unwrap();
        let offset = parsed
            .secret_section
            .windows(7)
            .position(|s| s == b"example")
            .unwrap();
        parsed.secret_section.0[offset..offset + 7].copy_from_slice(b"x\x80\x81z\xe2\x82\x81");
        td_alloc::with_reservation_limit(0, || {
            assert!(matches!(parsed.decrypt(&td_alloc::Alloc::new(0),None),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::OutOfMemory));
            let fresh = parsed.decrypt(&td_alloc::Alloc::new(1), None).unwrap();
            assert_eq!(fresh.public.comment, "x\u{fffd}\u{fffd}z\u{2081}");
        });
    }

    #[test]
    fn streamed_private_keys_enforce_the_file_limit() {
        use std::os::{fd::OwnedFd, unix::net::UnixStream};
        let (mut writer, reader) = UnixStream::pair().unwrap();
        writer
            .write_all(&vec![b'x'; MAX_PRIVATE_KEY_FILE + 1])
            .unwrap();
        drop(writer);
        let mut file = std::fs::File::from(OwnedFd::from(reader));
        let error = PrivateKeyFile::read_file(&td_alloc::Alloc::new(1), &mut file)
            .err()
            .unwrap();
        assert!(matches!(error,Error::Refused(s) if s.contains("too large")));
    }

    #[test]
    fn composite_import_shares_one_allowance() {
        for key in [
            PrivateKey::composite_in(&UNLIMITED, &[5; 32], Scalar([0x81; 48]), "host").unwrap(),
            PrivateKey::composite_ed448_in(&UNLIMITED, &[5; 32], EdSeed([6; 57]), "host").unwrap(),
        ] {
            let text = key.to_file(1).unwrap();
            let mut accepted = false;
            for limit in 0..=12 {
                let admission = td_alloc::Alloc::new(limit);
                let result = td_alloc::with_reservation_limit(0, || {
                    PrivateKeyFile::parse(&admission, &text)?.decrypt(&admission, None)
                });
                match result {
                    Err(error) => assert!(
                        matches!(error, Error::Io(e) if e.kind() == std::io::ErrorKind::OutOfMemory),
                        "limit {limit}"
                    ),
                    Ok(parsed) => {
                        assert_eq!(key.public(), parsed.public());
                        accepted = true;
                        break;
                    }
                }
            }
            assert!(accepted);
        }
    }

    #[test]
    fn a_stock_encrypted_file_decrypts_and_refuses_a_wrong_passphrase() {
        let parsed = PrivateKeyFile::parse(&UNLIMITED, ENCRYPTED_FIXTURE).unwrap();
        assert!(parsed.is_encrypted());
        let key = parsed.decrypt(&UNLIMITED, Some(b"hunter2")).unwrap();
        assert_eq!(parsed.public(), &key.public.key);
        assert_eq!(key.public.comment, "td-ssh fixture");
        for wrong in [Some(&b"wrong"[..]), Some(&b""[..]), None] {
            let error = parsed.decrypt(&UNLIMITED, wrong).err().unwrap().to_string();
            assert!(error.contains("incorrect passphrase"), "{error}");
        }
    }

    #[test]
    fn a_mismatched_public_half_is_refused() {
        let key = PrivateKey::from_seed(&[7; 32], "").unwrap();
        let mut section = Writer::new();
        section.u32(1).u32(1).str(HOST_KEY_ALGORITHM);
        section.string(&[0u8; 32]);
        section.string(&[0u8; 64]);
        section.str("");
        while !section.as_slice().len().is_multiple_of(8) {
            section.u8(u8::try_from(section.as_slice().len() % 8).unwrap());
        }
        let result = parse_secret_section(&UNLIMITED, section.as_slice(), 8, &key.public.key);
        assert!(result.is_err());
    }

    #[test]
    fn malformed_key_files_are_refused_without_panicking() {
        assert!(PrivateKeyFile::parse(&UNLIMITED, "").is_err());
        assert!(PrivateKeyFile::parse(&UNLIMITED, "hello\n").is_err());
        assert!(PrivateKeyFile::parse(&UNLIMITED, &format!("{BEGIN}\nZm9v\n")).is_err());
        assert!(PrivateKeyFile::parse(&UNLIMITED, &format!("{BEGIN}\nZm9v\n{END}\n")).is_err());
        let good = PrivateKey::from_seed(&[8; 32], "c")
            .unwrap()
            .to_file(1)
            .unwrap();
        let body: String = good
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let decoded = from_base64(&body).unwrap();
        for cut in 0..decoded.len() {
            let text = format!("{BEGIN}\n{}\n{END}\n", base64(&decoded[..cut]));
            if let Ok(parsed) = PrivateKeyFile::parse(&UNLIMITED, &text) {
                let _ = parsed.decrypt(&UNLIMITED, None);
            }
        }
    }

    #[test]
    fn hostile_kdf_rounds_are_refused() {
        let mut options = Writer::new();
        options.string(&[1; 16]).u32(MAX_ROUNDS + 1);
        let mut writer = Writer::new();
        writer.raw(MAGIC);
        writer
            .str(CIPHER_AES)
            .str(KDF_BCRYPT)
            .string(options.as_slice());
        writer
            .u32(1)
            .string(&crate::kex::ed25519_public_blob(&[1; 32]));
        writer.string(&[0; 16]);
        let text = format!("{BEGIN}\n{}\n{END}\n", base64(writer.as_slice()));
        let error = PrivateKeyFile::parse(&UNLIMITED, &text)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("KDF"), "{error}");
    }

    #[test]
    fn public_lines_round_trip_and_refuse_other_key_types() {
        let public = PublicKey {
            key: Material::Ed25519([3; 32]),
            comment: "a comment with spaces".into(),
        };
        let line = public.to_line().unwrap();
        assert_eq!(PublicKey::parse_line(&UNLIMITED, &line).unwrap(), public);
        assert!(public
            .fingerprint(&UNLIMITED)
            .unwrap()
            .starts_with("SHA256:"));
        assert!(!public.fingerprint(&UNLIMITED).unwrap().ends_with('='));
        assert!(PublicKey::parse_line(&UNLIMITED, "ssh-rsa AAAA x").is_err());
        assert!(PublicKey::parse_line(&UNLIMITED, "ssh-ed25519").is_err());
        assert!(PublicKey::parse_line(&UNLIMITED, "ssh-ed25519 !!!").is_err());
        assert!(PublicKey::parse_line(&UNLIMITED, "ssh-ed25519 Zm9v").is_err());
    }

    #[test]
    fn a_public_line_holding_a_key_of_small_order_is_refused() {
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let line = PublicKey {
            key: Material::Ed25519(identity),
            comment: String::new(),
        }
        .to_line()
        .unwrap();
        assert!(PublicKey::parse_line(&UNLIMITED, &line).is_err());
    }
}
