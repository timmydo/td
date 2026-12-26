//! Opaque cryptography APIs over td-primitives, with Rustls behind td-tls-provider.
//! TLS configurations and socket-free client/server sessions are implemented.
//!
//! These checks reject the named root exports; backend integration must
//! also check nested exports, aliases and public signatures.
//! ```compile_fail,E0432
//! use td_crypto::rustls;
//! ```
//! ```compile_fail,E0432
//! use td_crypto::td_tls_provider;
//! ```
//! ```compile_fail,E0432
//! use td_crypto::td_primitives;
//! ```
#![forbid(unsafe_code)]

#[cfg(panic = "abort")]
compile_error!("td-crypto requires panic=unwind for its provider error boundary");

mod sha256;
pub use sha256::Sha256;
mod bulk_sha256;
pub use bulk_sha256::BulkSha256;
mod entropy;
pub use entropy::SystemEntropy;
mod pem;
mod pkcs8;
pub use pem::{PemCertificates, CERTIFICATE_DER_CAPACITY};
mod provider;
pub use provider::{P256Key, Provider, P256_PKCS8_CAPACITY};
mod dkim;
pub use dkim::{verify_dkim_sha256, DkimAlgorithm, DkimVerification};
mod certificate;
mod certificate_algorithms;
mod der;
mod tls_error;
mod tls_policy;
mod tls_signer;
pub use tls_error::{TlsError, VerificationFailure};
mod identity;
pub use identity::ServerIdentity;
mod trust;
pub use trust::TrustStore;
mod tls_clock;
pub use tls_clock::{ClockHandle, UtcClock};
mod tls_client;
pub use tls_client::ClientConfig;
mod tls_server;
pub use tls_server::ServerConfig;
mod session_clock;
mod tls_record;
mod tls_session;
pub use tls_session::TlsSession;
mod tls_types;
pub use tls_types::{
    BlockedOn, HandshakeInfo, IdentitySelection, PeerEvidence, TlsPhase, TlsProgress, TlsProtocol,
    TlsStatus, TlsVersion,
};
#[cfg(test)]
mod over_td_tls;
#[cfg(test)]
extern crate self as td_x509;
#[cfg(test)]
pub use over_td_tls::x509::*;

/// Fixed failures carry neither backend diagnostics nor secret input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Capacity,
    Invalid,
    Entropy,
    Crypto,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Capacity => "cryptographic output capacity exceeded",
            Self::Invalid => "invalid cryptographic input",
            Self::Entropy => "secure randomness unavailable",
            Self::Crypto => "cryptographic operation failed",
        };
        f.write_str(message)
    }
}

impl std::error::Error for Error {}

pub trait Entropy {
    fn fill(&mut self, output: &mut [u8]) -> Result<(), Error>;
}
/// Streaming SHA-256. After an update error, discard the operation.
/// Implementations must refuse every later update and finish, including mocks.
pub trait Digest: Send {
    fn update(&mut self, bytes: &[u8]) -> Result<(), Error>;
    fn finish(self) -> Result<[u8; 32], Error>;
}
/// After a public-point or signing error, discard the key. Implementations
/// must refuse all later operations on that key, including test providers.
/// Output buffers remain unchanged on returned errors.
pub trait Crypto: Send + Sync {
    type Sha256: Digest;
    type SigningKey: Send + Sync;
    /// Fallible digest creation; the concrete Provider uses inline storage.
    fn sha256(&self) -> Result<Self::Sha256, Error>;
    /// Provider-backed constant-time equality for fixed-size digests.
    fn equal_digest(&self, left: &[u8; 32], right: &[u8; 32]) -> bool;
    /// Cold path only; output is a complete PKCS#8 P-256 private key.
    /// Requires at least P256_PKCS8_CAPACITY bytes before generation begins.
    fn generate_p256(&self, output: &mut [u8]) -> Result<usize, Error>;
    /// Cold path only; callers account for the key's retained provider storage.
    fn load_p256(&self, pkcs8: &[u8]) -> Result<Self::SigningKey, Error>;
    /// Uncompressed SEC1 point: 0x04 followed by fixed-width X and Y.
    fn p256_public(&self, key: &Self::SigningKey, output: &mut [u8; 65]) -> Result<(), Error>;
    /// SHA-256 ECDSA signature in fixed-width r||s form, without DER wrapping.
    fn sign_es256(
        &self,
        key: &Self::SigningKey,
        message: &[u8],
        output: &mut [u8; 64],
    ) -> Result<(), Error>;
}

#[cfg(test)]
mod backend_tests;
#[cfg(test)]
mod certificate_fixtures;
#[cfg(test)]
mod handshake_peer_tests;
#[cfg(test)]
#[path = "tests/independent_signers.rs"]
mod independent_signers;
#[cfg(test)]
#[path = "tests/scripted_peer.rs"]
mod scripted_peer;
#[cfg(test)]
#[path = "tests/tls_peer_tests.rs"]
mod tls_peer_tests;
#[cfg(test)]
mod tls_smoke;

#[cfg(test)]
mod tests {
    #[test]
    fn explicit_provider_and_roots_construct_without_global_default() -> Result<(), rustls::Error> {
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        let provider = std::sync::Arc::new(
            crate::tls_policy::provider().map_err(|_| rustls::Error::General("policy".into()))?,
        );
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        assert!(!roots.is_empty());
        let _config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .with_root_certificates(roots)
            .with_no_client_auth();
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    dead_code,
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing
)]
#[path = "../../td-fido/src/fido_p256.rs"]
mod p256_oracle;

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../engine/src/sha256.rs"]
mod sha256_oracle;

// The timing-leakage statistics td-primitives' own run uses, for the
// private-key PEM decoder this crate owns.
#[cfg(test)]
#[path = "../../td-primitives/src/leakage.rs"]
mod leakage;

mod tls_hello;
