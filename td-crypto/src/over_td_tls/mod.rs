//! The TLS facade over td-tls, beside the one over Rustls until the cutover
//! puts it in that one's place (td-tls/DESIGN.md, "Adoption"). No program has
//! it: the sources are mounted, and only in tests, as this crate's manifest and
//! lock are pinned (builder/src/crypto_policy.rs).
//!
//! What is no backend's is shared: the PEM and PKCS#8 readers, the certificate
//! subset admitted, `ClockHandle`, `TlsError` and `tls_types`.
#[allow(dead_code, unused_imports, clippy::all)] // Of what is mounted.
#[path = "../../../td-tls/src/lib.rs"]
mod engine;
#[allow(dead_code, unused_imports, clippy::all)] // Of what is mounted.
#[path = "../../../td-x509/src/lib.rs"]
pub mod x509;

mod client;
mod identity;
mod server;
mod session;
mod trust;

pub use client::ClientConfig;
pub use identity::ServerIdentity;
pub use server::ServerConfig;
pub use session::TlsSession;
pub use trust::TrustStore;

#[allow(clippy::duplicate_mod)] // Of the facade over Rustls first.
#[cfg(test)]
#[path = "../handshake_peer_tests.rs"]
mod handshake_peer_tests;

use crate::{TlsError, VerificationFailure as V};
use x509::X509Error;

/// A certificate's refusal, a peer's or a program's own.
fn certificate_error(error: X509Error) -> TlsError {
    TlsError::Verification(match error {
        X509Error::Limit => return TlsError::Capacity,
        X509Error::Untrusted => V::Untrusted,
        X509Error::Expired => V::Expired,
        X509Error::NotYetValid => V::NotYetValid,
        X509Error::Name => V::Name,
        X509Error::Usage => V::Usage,
        X509Error::Signature => V::Signature,
        X509Error::Constraint | X509Error::Encoding | X509Error::Unsupported => V::Other,
    })
}
