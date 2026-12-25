//! Handshake signatures (RFC 8446 4.2.3, 4.4.3).
use super::Error;
use td_x509::{Algorithm, PublicKey};

pub(crate) struct Scheme {
    pub(crate) code: u16,
    algorithm: Algorithm,
}

const fn scheme(code: u16, algorithm: Algorithm) -> Scheme {
    Scheme { code, algorithm }
}

/// What a client offers, for the handshake and for certificates alike.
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

const SPACES: [u8; 64] = [b' '; 64];
const SERVER: &[u8] = b"TLS 1.3, server CertificateVerify\0";
const MAX_SIGNED: usize = SPACES.len() + SERVER.len() + 48;

/// Whether `key` made a server's CertificateVerify over this transcript.
pub(crate) fn verify_server(
    key: &PublicKey<'_>,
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
    let mut signed = [0; MAX_SIGNED];
    let mut length = 0;
    let parts = SPACES.iter().chain(SERVER).chain(transcript);
    for (to, from) in signed.iter_mut().zip(parts) {
        *to = *from;
        length += 1;
    }
    key.verify(
        scheme.algorithm,
        signed.get(..length).unwrap_or(&[]),
        signature,
    )
    .map_err(|_| Error::Signature)
}
