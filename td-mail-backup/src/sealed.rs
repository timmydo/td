//! The encrypted copy: written with the public key, opened with the secret.
//! DESIGN.md, "The encrypted copy", describes every byte of it.

use std::fmt;
use std::io::{self, Read, Write};
use td_primitives::sha::{Digest, Sha256};
use td_primitives::{chacha20_poly1305 as aead, ct, curve25519::x25519, hmac, mlkem768, random};

pub const MAGIC: &[u8; 8] = b"TDSEALED";
const VERSION: u32 = 1;
/// Plaintext bytes in every piece but the last.
pub const PIECE: usize = 64 * 1024;
const STORED: usize = PIECE + aead::TAG_LEN;
const ID: usize = 8;
const EPHEMERAL: usize = 16 + ID;
const CIPHERTEXT: usize = EPHEMERAL + x25519::KEY_LEN;
pub const HEADER: usize = CIPHERTEXT + mlkem768::CT_LEN;
pub const DIGEST: usize = 32;
pub const SEED: usize = 32;

const SECRET_DOMAIN: &[u8] = b"td-mail-backup secret 1";
const PUBLIC_DOMAIN: &[u8] = b"td-mail-backup public 1";
const FILE_DOMAIN: &[u8] = b"td-mail-backup sealed 1";

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Reason(&'static str),
    /// This piece does not open.
    Piece(u64),
    /// The file is for the first key, the secret is the second's.
    OtherKey(Id, Id),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Reason(reason) => f.write_str(reason),
            Self::Piece(number) => write!(
                f,
                "piece {number} of the encrypted copy is not what was written: \
                 it was changed, cut or moved"
            ),
            Self::OtherKey(file, secret) => write!(
                f,
                "the copy needs the secret of key {file}, and this is the secret of key {secret}"
            ),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Names a key for a person, and finds a damaged public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Id([u8; ID]);

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Bytes cleared on drop, best effort (td-primitives/DESIGN.md).
pub struct Wiped<const N: usize>(pub [u8; N]);

impl<const N: usize> Drop for Wiped<N> {
    fn drop(&mut self) {
        ct::zero(&mut self.0);
    }
}

fn copy<const N: usize>(bytes: &[u8]) -> Result<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| Error::Reason("a field of the wrong length"))
}

/// HKDF-SHA256 (RFC 5869) for 32 bytes of output, one block of Expand.
fn hkdf(salt: &[u8], secret: &[&[u8]], info: &[&[u8]]) -> Wiped<32> {
    let key = Wiped(hmac::mac::<Sha256>(salt, secret));
    let mut expand = hmac::Hmac::<Sha256>::new(&key.0);
    info.iter().for_each(|part| expand.update(part));
    expand.update(&[1]);
    Wiped(expand.finalize())
}

pub struct Public {
    x25519: [u8; x25519::KEY_LEN],
    mlkem: [u8; mlkem768::EK_LEN],
    id: Id,
}

impl Public {
    pub const LEN: usize = x25519::KEY_LEN + mlkem768::EK_LEN;

    fn new(x25519: [u8; x25519::KEY_LEN], mlkem: [u8; mlkem768::EK_LEN]) -> Self {
        let mut hash = Sha256::new();
        for part in [PUBLIC_DOMAIN, &x25519, &mlkem] {
            hash.update(part);
        }
        let mut id = [0; ID];
        for (out, byte) in id.iter_mut().zip(hash.finalize()) {
            *out = byte;
        }
        Self {
            x25519,
            mlkem,
            id: Id(id),
        }
    }

    pub fn decode(bytes: &[u8; Self::LEN]) -> Result<Self> {
        let (x25519, mlkem) = bytes.split_at(x25519::KEY_LEN);
        Ok(Self::new(copy(x25519)?, copy(mlkem)?))
    }

    pub fn parts(&self) -> [&[u8]; 2] {
        [&self.x25519, &self.mlkem]
    }

    pub fn id(&self) -> Id {
        self.id
    }

    fn file_key(&self, header: &[u8; HEADER], mlkem: &[u8; 32], x25519: &[u8; 32]) -> Wiped<32> {
        hkdf(
            FILE_DOMAIN,
            &[mlkem, x25519],
            &[header, &self.x25519, &self.mlkem],
        )
    }
}

/// What the person keeps. Both private keys follow from it.
pub struct Secret(pub Wiped<SEED>);

impl Secret {
    pub fn generate() -> Result<Self> {
        let mut seed = Wiped([0; SEED]);
        random::fill(&mut seed.0).map_err(|_| Error::Reason("no random bytes"))?;
        Ok(Self(seed))
    }

    pub fn keys(&self) -> Result<Keys> {
        let part = |name: &[u8]| hkdf(SECRET_DOMAIN, &[&self.0 .0], &[name]);
        let x25519 = part(b"x25519");
        let (ek, mut dk) = mlkem768::keygen(&part(b"ml-kem-768 d").0, &part(b"ml-kem-768 z").0);
        let mut mlkem = Wiped([0; mlkem768::DK_LEN]);
        let fits = dk.len() == mlkem.0.len();
        if fits {
            mlkem.0.copy_from_slice(&dk);
        }
        ct::zero(&mut dk);
        if !fits {
            return Err(Error::Reason("a field of the wrong length"));
        }
        Ok(Keys {
            public: Public::new(x25519::public_key(&x25519.0), copy(&ek)?),
            x25519,
            mlkem,
        })
    }
}

pub struct Keys {
    pub public: Public,
    x25519: Wiped<{ x25519::KEY_LEN }>,
    mlkem: Wiped<{ mlkem768::DK_LEN }>,
}

/// The random bytes of one file.
pub struct Fresh {
    pub x25519: Wiped<32>,
    pub mlkem: Wiped<32>,
}

impl Fresh {
    pub fn generate() -> Result<Self> {
        let (mut x25519, mut mlkem) = (Wiped([0; 32]), Wiped([0; 32]));
        random::fill(&mut x25519.0)
            .and_then(|()| random::fill(&mut mlkem.0))
            .map_err(|_| Error::Reason("no random bytes"))?;
        Ok(Self { x25519, mlkem })
    }
}

fn nonce(number: u64, last: bool) -> [u8; aead::NONCE_LEN] {
    let mut nonce = [0; aead::NONCE_LEN];
    let fields = number.to_le_bytes().into_iter().chain([u8::from(last)]);
    for (out, byte) in nonce.iter_mut().zip(fields) {
        *out = byte;
    }
    nonce
}

/// The length and digest of a whole file, its own last 32 bytes included in
/// the length only.
#[derive(Debug, PartialEq, Eq)]
pub struct Written {
    pub id: Id,
    pub length: u64,
    pub digest: [u8; DIGEST],
}

pub struct Sealer<W> {
    out: W,
    id: Id,
    key: Wiped<32>,
    number: u64,
    /// A full piece waits here until it is known whether it is the last.
    piece: Wiped<PIECE>,
    used: usize,
    hash: Sha256,
    length: u64,
}

impl<W: Write> Sealer<W> {
    pub fn new(out: W, public: &Public, fresh: &Fresh) -> Result<Self> {
        let bad = Error::Reason("the public key cannot be used: it is damaged");
        let Some((ciphertext, shared)) = mlkem768::encaps(&public.mlkem, &fresh.mlkem.0) else {
            return Err(bad);
        };
        let mlkem = Wiped(shared);
        let x25519 = Wiped(x25519::agree(&fresh.x25519.0, &public.x25519).map_err(|_| bad)?);
        let mut header = [0; HEADER];
        let fields: [&[u8]; 6] = [
            MAGIC,
            &VERSION.to_le_bytes(),
            &(PIECE as u32).to_le_bytes(),
            &public.id.0,
            &x25519::public_key(&fresh.x25519.0),
            &ciphertext,
        ];
        for (out, byte) in header.iter_mut().zip(fields.into_iter().flatten()) {
            *out = *byte;
        }
        let mut sealer = Self {
            out,
            id: public.id,
            key: public.file_key(&header, &mlkem.0, &x25519.0),
            number: 0,
            piece: Wiped([0; PIECE]),
            used: 0,
            hash: Sha256::new(),
            length: 0,
        };
        sealer.put(&header)?;
        Ok(sealer)
    }

    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes)?;
        self.hash.update(bytes);
        self.length += bytes.len() as u64;
        Ok(())
    }

    pub fn write(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.used == PIECE {
                self.seal(false)?;
            }
            let room = self.piece.0.get_mut(self.used..).unwrap_or_default();
            let (now, later) = bytes.split_at(room.len().min(bytes.len()));
            for (out, byte) in room.iter_mut().zip(now) {
                *out = *byte;
            }
            self.used += now.len();
            bytes = later;
        }
        Ok(())
    }

    fn seal(&mut self, last: bool) -> Result<()> {
        let piece = self.piece.0.get_mut(..self.used).unwrap_or_default();
        let tag = aead::seal(&self.key.0, &nonce(self.number, last), &[], piece)
            .map_err(|_| Error::Reason("a piece could not be encrypted"))?;
        self.out.write_all(piece)?;
        self.hash.update(piece);
        self.length += piece.len() as u64;
        self.used = 0;
        self.number += 1;
        self.put(&tag)
    }

    pub fn finish(mut self) -> Result<Written> {
        if self.used == 0 {
            return Err(Error::Reason("there is nothing to encrypt"));
        }
        self.seal(true)?;
        let digest = std::mem::replace(&mut self.hash, Sha256::new()).finalize();
        self.put(&digest)?;
        self.out.flush()?;
        Ok(Written {
            id: self.id,
            length: self.length,
            digest,
        })
    }
}

/// The length of the pieces in a file of `length` bytes.
fn pieces(length: u64) -> Result<u64> {
    let short = Error::Reason("the encrypted copy is cut: it is shorter than any");
    let Some(pieces) = length.checked_sub((HEADER + DIGEST) as u64) else {
        return Err(short);
    };
    match pieces % STORED as u64 {
        0 if pieces == 0 => Err(short),
        rest if rest != 0 && rest <= aead::TAG_LEN as u64 => Err(Error::Reason(
            "the encrypted copy is cut, or something was added to it",
        )),
        _ => Ok(pieces),
    }
}

fn exact(input: &mut impl Read, bytes: &mut [u8]) -> Result<()> {
    input.read_exact(bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Error::Reason("the encrypted copy became shorter while it was read")
        } else {
            Error::Io(error)
        }
    })
}

fn header(input: &mut impl Read) -> Result<([u8; HEADER], Id)> {
    let mut header = [0; HEADER];
    exact(input, &mut header)?;
    let field = |from: usize, to: usize| header.get(from..to).unwrap_or_default();
    if field(0, 8) != MAGIC {
        return Err(Error::Reason("this is no encrypted copy"));
    }
    if field(8, 12) != VERSION.to_le_bytes() || field(12, 16) != (PIECE as u32).to_le_bytes() {
        return Err(Error::Reason(
            "the encrypted copy is damaged, or in a format this version does not know",
        ));
    }
    let id = Id(copy(field(16, EPHEMERAL))?);
    Ok((header, id))
}

/// Check the digest at the end, and that the file ends there.
fn ends(input: &mut impl Read, hash: Sha256) -> Result<[u8; DIGEST]> {
    let mut stored = [0; DIGEST];
    exact(input, &mut stored)?;
    if stored != hash.finalize() {
        return Err(Error::Reason(
            "the encrypted copy is damaged: it is not what was written",
        ));
    }
    loop {
        return match input.read(&mut [0]) {
            Ok(0) => Ok(stored),
            Ok(_) => Err(Error::Reason("something was added to the encrypted copy")),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => Err(Error::Io(error)),
        };
    }
}

/// The key a file of `length` bytes needs, as far as its head and length tell.
pub fn needs(mut input: impl Read, length: u64) -> Result<Id> {
    pieces(length)?;
    Ok(header(&mut input)?.1)
}

/// Check a file of `length` bytes without the secret.
pub fn whole(mut input: impl Read, length: u64) -> Result<Written> {
    let mut left = pieces(length)?;
    let (header, id) = header(&mut input)?;
    let mut hash = Sha256::new();
    hash.update(&header);
    let mut block = [0; 16 * 1024];
    while left > 0 {
        let size = usize::try_from(left).map_or(block.len(), |left| left.min(block.len()));
        let part = block.get_mut(..size).unwrap_or_default();
        exact(&mut input, part)?;
        hash.update(part);
        left -= size as u64;
    }
    Ok(Written {
        id,
        length,
        digest: ends(&mut input, hash)?,
    })
}

/// Reads the plaintext, each piece only after its tag held, and its end only
/// after the digest did.
pub struct Opener<R> {
    input: R,
    key: Wiped<32>,
    number: u64,
    /// Stored bytes of pieces not yet read.
    left: u64,
    piece: Wiped<STORED>,
    at: usize,
    end: usize,
    hash: Option<Sha256>,
    failure: Option<Error>,
}

impl<R: Read> Opener<R> {
    pub fn new(mut input: R, length: u64, keys: &Keys) -> Result<Self> {
        let left = pieces(length)?;
        let (header, id) = header(&mut input)?;
        if id != keys.public.id {
            return Err(Error::OtherKey(id, keys.public.id));
        }
        let bad = || Error::Reason("the head of the encrypted copy is damaged");
        let (fields, ciphertext) = header.split_at(CIPHERTEXT);
        let ephemeral = copy(fields.get(EPHEMERAL..).unwrap_or_default())?;
        let mlkem = Wiped(mlkem768::decaps(&keys.mlkem.0, ciphertext).ok_or_else(bad)?);
        let x25519 = Wiped(x25519::agree(&keys.x25519.0, &ephemeral).map_err(|_| bad())?);
        let mut hash = Sha256::new();
        hash.update(&header);
        Ok(Self {
            input,
            key: keys.public.file_key(&header, &mlkem.0, &x25519.0),
            number: 0,
            left,
            piece: Wiped([0; STORED]),
            at: 0,
            end: 0,
            hash: Some(hash),
            failure: None,
        })
    }

    /// The next piece, or nothing after the last.
    pub fn advance(&mut self) -> Result<&[u8]> {
        (self.at, self.end) = (0, 0);
        if self.left == 0 {
            if let Some(hash) = self.hash.take() {
                ends(&mut self.input, hash)?;
            }
            return Ok(&[]);
        }
        let size = usize::try_from(self.left).map_or(STORED, |left| left.min(STORED));
        let stored = self.piece.0.get_mut(..size).unwrap_or_default();
        exact(&mut self.input, stored)?;
        if let Some(hash) = &mut self.hash {
            hash.update(stored);
        }
        let last = self.left == size as u64;
        let (piece, tag) = stored.split_at_mut(size.saturating_sub(aead::TAG_LEN));
        aead::open(
            &self.key.0,
            &nonce(self.number, last),
            &[],
            piece,
            &copy(tag)?,
        )
        .map_err(|_| Error::Piece(self.number))?;
        self.left -= size as u64;
        self.number += 1;
        self.end = piece.len();
        Ok(piece)
    }

    /// Why a read failed, which `io::Error` does not carry.
    pub fn failure(&mut self) -> Option<Error> {
        self.failure.take()
    }
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.end {
            if let Err(error) = self.advance() {
                self.failure = Some(error);
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
        }
        let ready = self.piece.0.get(self.at..self.end).unwrap_or_default();
        let size = ready.len().min(out.len());
        for (out, byte) in out.iter_mut().zip(ready) {
            *out = *byte;
        }
        self.at += size;
        Ok(size)
    }
}

#[cfg(test)]
pub mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    pub fn secret() -> Secret {
        Secret(Wiped(std::array::from_fn(|at| at as u8)))
    }

    fn fresh(first: u8) -> Fresh {
        Fresh {
            x25519: Wiped([first; 32]),
            mlkem: Wiped([first + 1; 32]),
        }
    }

    fn plain(length: usize) -> Vec<u8> {
        (0..length).map(|at| (at % 251) as u8).collect()
    }

    fn sealed(plain: &[u8], first: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let public = secret().keys().unwrap().public;
        let mut sealer = Sealer::new(&mut out, &public, &fresh(first)).unwrap();
        // Uneven writes, none of which meets a piece's end but by chance.
        plain
            .chunks(10_007)
            .for_each(|part| sealer.write(part).unwrap());
        let written = sealer.finish().unwrap();
        assert_eq!(whole(&out[..], out.len() as u64).unwrap(), written);
        out
    }

    fn opened(file: &[u8], keys: &Keys) -> Result<Vec<u8>> {
        let mut opener = Opener::new(file, file.len() as u64, keys)?;
        let mut out = Vec::new();
        match opener.read_to_end(&mut out) {
            Ok(_) => Ok(out),
            Err(error) => Err(opener.failure().unwrap_or(Error::Io(error))),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// A forger can always make the digest at the end right.
    fn with_digest(mut file: Vec<u8>) -> Vec<u8> {
        let end = file.len() - DIGEST;
        let digest = Sha256::digest(&file[..end]);
        file[end..].copy_from_slice(&digest);
        file
    }

    #[test]
    fn hkdf_gives_the_start_of_rfc_5869_cases_one_and_three() {
        let salt: Vec<u8> = (0..13).collect();
        let info: Vec<u8> = (0xf0..0xfa).collect();
        assert_eq!(
            hex(&hkdf(
                &salt,
                &[&[0x0b; 11], &[0x0b; 11]],
                &[&info[..3], &info[3..]]
            )
            .0),
            "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
        );
        assert_eq!(
            hex(&hkdf(&[], &[&[0x0b; 22]], &[]).0),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d"
        );
    }

    #[test]
    fn the_same_input_gives_the_same_file_in_every_version() {
        let keys = secret().keys().unwrap();
        assert_eq!(keys.public.id().to_string(), "ec15faa1bcefd175");
        for (length, digest) in [
            (
                1,
                "8fbd0167e5f72cfa91147031d20b0ebbbcb128e9f004f9ebd3d12bd8a14e324a",
            ),
            (
                PIECE - 1,
                "a02d4ab7510f3c50d41bd601f36743950c30535d7e4d79b516ec0e1831a45089",
            ),
            (
                PIECE,
                "33cb8ed46d008235c593a7eb810cc78462a5828a76cca2c837190fb80ad6007a",
            ),
            (
                PIECE + 1,
                "639189cc61b740e3ee580eabe7b39323b593e5c3c0692fd0a615900e568f6428",
            ),
            (
                2 * PIECE,
                "44d05e2971d016bf684f8706bc36d539f61b17485ea4ff8e887f974c65996ef5",
            ),
            (
                2 * PIECE + 100,
                "b42ee70e62c8a2743825bb4009ac4cff2933160ebb2719290f606dde520d261f",
            ),
        ] {
            let plain = plain(length);
            let file = sealed(&plain, 0x40);
            let count = length.div_ceil(PIECE);
            assert_eq!(file.len(), HEADER + length + count * 16 + DIGEST);
            assert_eq!(hex(&Sha256::digest(&file)), digest, "{length}");
            assert_eq!(opened(&file, &keys).unwrap(), plain);
        }
    }

    #[test]
    fn every_damage_is_refused_even_with_its_digest_made_right() {
        let keys = secret().keys().unwrap();
        let file = sealed(&plain(2 * PIECE + 100), 0x40);
        let size = file.len() as u64;
        let refused = |file: &[u8], what: &str| {
            assert!(opened(file, &keys).is_err(), "{what}");
        };
        let starts = [HEADER, HEADER + STORED, HEADER + 2 * STORED];
        let end = file.len() - DIGEST;

        // One byte, at both sides of every boundary in the file.
        let fields = [0, 8, 12, 16, EPHEMERAL, CIPHERTEXT, end, file.len()];
        let tags = [starts[1] - 16, starts[2] - 16, end - 16];
        for edge in fields.into_iter().chain(starts).chain(tags) {
            for at in [edge.wrapping_sub(1), edge, edge + 1] {
                if at >= file.len() {
                    continue;
                }
                for bit in [1, 0x80] {
                    let mut bad = file.clone();
                    bad[at] ^= bit;
                    assert!(whole(&bad[..], size).is_err(), "byte {at}");
                    refused(&bad, &format!("byte {at}"));
                    if at < end {
                        refused(&with_digest(bad), &format!("byte {at}, digest right"));
                    }
                }
            }
        }

        // A cut, at and around every boundary, with and without a digest.
        for edge in fields.into_iter().chain(starts).chain(tags) {
            for at in [edge.saturating_sub(1), edge, edge + 1] {
                if at >= file.len() {
                    continue;
                }
                assert!(whole(&file[..at], at as u64).is_err(), "cut at {at}");
                refused(&file[..at], &format!("cut at {at}"));
                if at < end {
                    let bad = with_digest([&file[..at], &[0; DIGEST]].concat());
                    refused(&bad, &format!("cut at {at}, digest right"));
                }
                // The file shrinks between its stat and the read.
                assert!(whole(&file[..at], size).is_err());
                assert!(Opener::new(&file[..at], size, &keys)
                    .map(|mut opener| opener.read_to_end(&mut Vec::new()).is_err())
                    .unwrap_or(true));
            }
        }

        // Pieces in another order, twice, left out, and of another file.
        let other = sealed(&plain(2 * PIECE + 100), 0x50);
        let head = &file[..HEADER];
        let piece =
            |file: &[u8], at: usize| file[starts[at]..end.min(starts[at] + STORED)].to_vec();
        let (one, two, last) = (piece(&file, 0), piece(&file, 1), piece(&file, 2));
        let tail = [0; DIGEST];
        for (what, parts) in [
            ("exchanged", vec![head, &two, &one, &last]),
            ("repeated", vec![head, &one, &one, &two, &last]),
            ("repeated in place", vec![head, &one, &one, &last]),
            ("without the first", vec![head, &two, &last]),
            ("without the middle", vec![head, &one, &last]),
            ("without the last", vec![head, &one, &two]),
            ("the last one twice", vec![head, &one, &two, &last, &last]),
            (
                "another file's piece",
                vec![head, &one, &piece(&other, 1), &last],
            ),
            (
                "another file's head",
                vec![&other[..HEADER], &one, &two, &last],
            ),
            ("no piece", vec![head]),
        ] {
            let bad = with_digest([parts.concat(), tail.to_vec()].concat());
            refused(&bad, what);
        }
        for (what, bad) in [
            ("two files", [&file[..], &file].concat()),
            ("two different files", [&file[..], &other].concat()),
            (
                "two joined without the second head",
                [&file[..end], &other[HEADER..]].concat(),
            ),
            ("a byte more", [&file[..], b"x"].concat()),
        ] {
            assert!(whole(&bad[..], bad.len() as u64).is_err(), "{what}");
            refused(&bad, what);
            refused(&with_digest(bad), what);
        }
        // The file grows between its stat and the read.
        let grown = [&file[..], b"x"].concat();
        assert!(whole(&grown[..], size).is_err());
        let mut opener = Opener::new(&grown[..], size, &keys).unwrap();
        assert!(opener.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn nothing_of_a_bad_piece_comes_out_and_the_end_is_missing() {
        let keys = secret().keys().unwrap();
        let plain = plain(2 * PIECE + 100);
        let file = sealed(&plain, 0x40);
        for (piece, at) in [(0, HEADER), (1, HEADER + STORED), (2, HEADER + 2 * STORED)] {
            let mut bad = file.clone();
            bad[at] ^= 1;
            let mut opener = Opener::new(&bad[..], bad.len() as u64, &keys).unwrap();
            let mut out = Vec::new();
            assert!(opener.read_to_end(&mut out).is_err());
            assert!(matches!(opener.failure(), Some(Error::Piece(number)) if number == piece));
            assert_eq!(out, plain[..piece as usize * PIECE]);
        }
    }

    #[test]
    fn another_secret_opens_nothing() {
        let other = Secret(Wiped([9; SEED])).keys().unwrap();
        let mut file = sealed(b"backup", 0x40);
        assert!(matches!(opened(&file, &other), Err(Error::OtherKey(..))));
        // Nor does it when the name is made to fit.
        file[16..EPHEMERAL].copy_from_slice(&other.public.id.0);
        assert!(matches!(
            opened(&with_digest(file), &other),
            Err(Error::Piece(0))
        ));
    }

    #[test]
    fn a_public_key_that_cannot_work_is_refused() {
        for (x25519, mlkem) in [([0; 32], [0; 1184]), ([9; 32], [0xff; 1184])] {
            let public = Public::new(x25519, mlkem);
            assert!(Sealer::new(Vec::new(), &public, &fresh(0x40)).is_err());
        }
    }

    #[test]
    fn a_disk_that_fills_up_at_any_boundary_stops_the_copy() {
        struct Disk(usize);
        impl Write for Disk {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let size = bytes.len().min(self.0);
                self.0 -= size;
                if size == 0 && !bytes.is_empty() {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                Ok(size)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let public = secret().keys().unwrap().public;
        let plain = plain(PIECE + 100);
        let size = HEADER + STORED + 100 + 16 + DIGEST;
        let write = |room| -> Result<Written> {
            let mut sealer = Sealer::new(Disk(room), &public, &fresh(0x40))?;
            sealer.write(&plain)?;
            sealer.finish()
        };
        assert_eq!(write(size).unwrap().length, size as u64);
        let (piece, end) = (HEADER + STORED, size - DIGEST);
        for room in [
            0,
            1,
            HEADER - 1,
            HEADER,
            piece - 16,
            piece - 1,
            piece,
            end - 16,
            end,
            size - 1,
        ] {
            assert!(
                matches!(write(room), Err(Error::Io(error)) if error.kind() == io::ErrorKind::StorageFull),
                "{room}"
            );
        }
    }
}
