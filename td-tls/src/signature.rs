//! Handshake signatures (RFC 8446 4.2.3, 4.4.3, RFC 8422 5.4).
use super::codec::{Short, Writer};
use super::message_tls12::{ServerKeyExchange, MAX_PARAMS};
use super::suite::Signer;
use super::Error;
use td_primitives::ec::p256::SecretKey;
use td_x509::{Algorithm, PublicKey};

pub(crate) struct Scheme {
    pub(crate) code: u16,
    algorithm: Algorithm,
}

const fn scheme(code: u16, algorithm: Algorithm) -> Scheme {
    Scheme { code, algorithm }
}

/// What either side takes, for the handshake and for certificates alike.
pub(crate) const SCHEMES: &[Scheme] = &[
    scheme(0x0403, Algorithm::EcdsaSha256),
    scheme(0x0503, Algorithm::EcdsaSha384),
    scheme(0x0603, Algorithm::EcdsaSha512),
    scheme(0x0807, Algorithm::Ed25519),
    scheme(0x0804, Algorithm::RsaPssSha256),
    scheme(0x0805, Algorithm::RsaPssSha384),
    scheme(0x0806, Algorithm::RsaPssSha512),
    scheme(0x0401, Algorithm::RsaPkcs1Sha256),
    scheme(0x0501, Algorithm::RsaPkcs1Sha384),
    scheme(0x0601, Algorithm::RsaPkcs1Sha512),
];

/// What a server signs with: td issues itself P-256 certificates.
pub(crate) const SERVER_SCHEME: u16 = 0x0403;

/// Whose turn it is, or signature: that is part of what is signed.
#[derive(Clone, Copy)]
pub(crate) enum Side {
    Client,
    Server,
}

const SPACES: [u8; 64] = [b' '; 64];
const MAX_SIGNED: usize = SPACES.len() + 34 + 48;

/// What the CertificateVerify over this transcript signs.
fn signed(side: Side, transcript: &[u8]) -> Result<Short<MAX_SIGNED>, Error> {
    let context: &[u8] = match side {
        Side::Client => b"TLS 1.3, client CertificateVerify\0",
        Side::Server => b"TLS 1.3, server CertificateVerify\0",
    };
    let mut bytes = [0; MAX_SIGNED];
    let mut w = Writer::new(&mut bytes);
    w.bytes(&SPACES)?;
    w.bytes(context)?;
    w.bytes(transcript)?;
    let length = w.len();
    Short::new(bytes.get(..length).unwrap_or(&[]))
}

/// Whether `key` made this side's CertificateVerify over this transcript.
pub(crate) fn verify(
    key: &PublicKey<'_>,
    side: Side,
    code: u16,
    transcript: &[u8],
    signature: &[u8],
) -> Result<(), Error> {
    use Algorithm as A;
    let scheme = SCHEMES
        .iter()
        .find(|scheme| scheme.code == code)
        .ok_or(Error::Illegal)?;
    // TLS 1.3 ties each curve to one hash, and leaves PKCS#1 to certificates.
    let allowed = matches!(
        (key, scheme.algorithm),
        (PublicKey::P256(_), A::EcdsaSha256)
            | (PublicKey::P384(_), A::EcdsaSha384)
            | (PublicKey::P521(_), A::EcdsaSha512)
            | (PublicKey::Ed25519(_), A::Ed25519)
            | (
                PublicKey::Rsa(_),
                A::RsaPssSha256 | A::RsaPssSha384 | A::RsaPssSha512
            )
    );
    if !allowed {
        return Err(Error::Illegal);
    }
    let signed = signed(side, transcript)?;
    key.verify(scheme.algorithm, signed.as_bytes(), signature)
        .map_err(|_| Error::Signature)
}

/// What a TLS 1.2 server signs: both randoms and its share (RFC 8422 5.4).
const MAX_EXCHANGE: usize = 2 * 32 + MAX_PARAMS;

pub(crate) fn exchanged(
    [client, server]: [&[u8; 32]; 2],
    params: &[u8],
) -> Result<Short<MAX_EXCHANGE>, Error> {
    let mut bytes = [0; MAX_EXCHANGE];
    let mut w = Writer::new(&mut bytes);
    w.bytes(client)?;
    w.bytes(server)?;
    w.bytes(params)?;
    let length = w.len();
    Short::new(bytes.get(..length).unwrap_or(&[]))
}

/// Whether `key` signed this exchange, and is of the suite's kind. TLS 1.2
/// ties no curve to a hash, and has RSA's older padding too.
pub(crate) fn verify_exchange(
    key: &PublicKey<'_>,
    signer: Signer,
    randoms: [&[u8; 32]; 2],
    exchange: &ServerKeyExchange<'_>,
) -> Result<(), Error> {
    let own = match key {
        PublicKey::P256(_) | PublicKey::P384(_) | PublicKey::P521(_) | PublicKey::Ed25519(_) => {
            Signer::Ecdsa
        }
        PublicKey::Rsa(_) => Signer::Rsa,
    };
    let scheme = SCHEMES
        .iter()
        .find(|scheme| scheme.code == exchange.scheme)
        .ok_or(Error::Illegal)?;
    if own != signer {
        return Err(Error::Illegal);
    }
    let signed = exchanged(randoms, exchange.params)?;
    key.verify(scheme.algorithm, signed.as_bytes(), exchange.signature)
        .map_err(|error| match error {
            // Not a scheme for this key.
            td_x509::X509Error::Unsupported => Error::Illegal,
            _ => Error::Signature,
        })
}

/// A server's signature over this transcript, by `SERVER_SCHEME`. Its nonce is
/// derived, so bad randomness cannot give the key away.
pub(crate) fn sign_server(key: &SecretKey, transcript: &[u8]) -> Result<impl AsRef<[u8]>, Error> {
    key.sign_sha256(signed(Side::Server, transcript)?.as_bytes())
        .map_err(|_| Error::Identity)
}

/// The same for a TLS 1.2 server's share.
pub(crate) fn sign_exchange(
    key: &SecretKey,
    randoms: [&[u8; 32]; 2],
    params: &[u8],
) -> Result<impl AsRef<[u8]>, Error> {
    key.sign_sha256(exchanged(randoms, params)?.as_bytes())
        .map_err(|_| Error::Identity)
}
