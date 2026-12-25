//! Cold trust-anchor construction; no peer identity or authorization evidence.
use super::x509::{self, Anchor, Anchors};
use crate::{
    certificate::Certificate, certificate_algorithms::canonical_key, tls_error::material_error,
    PemCertificates, TlsError, CERTIFICATE_DER_CAPACITY,
};
use std::{panic::catch_unwind, sync::Arc};

/// Owned immutable anchors from one explicit source. Construction does not
/// authenticate a peer; configurations apply role, name, time and usage policy.
pub struct TrustStore {
    pub(super) roots: Arc<Roots>,
    count: usize,
}

pub(super) enum Roots {
    Public(Vec<Anchor<'static>>),
    /// Their certificates, in DER end to end.
    Private(Vec<u8>),
}

impl Roots {
    pub(super) fn anchors(&self) -> Anchors<'_> {
        match self {
            Self::Public(listed) => Anchors::Listed(listed),
            Self::Private(der) => Anchors::Certificates(der),
        }
    }
}

impl TrustStore {
    /// Load a complete bounded private CA bundle, without public-root fallback.
    /// EKU, path-length and name constraints are refused in this initial
    /// private-CA subset; they must not be silently discarded at an anchor.
    pub fn from_pem(input: &[u8]) -> Result<Self, TlsError> {
        boundary(|| explicit(input))
    }

    /// Load the compiled public server root set (td-x509's table).
    pub fn public_roots() -> Result<Self, TlsError> {
        boundary(|| {
            let mut roots = Vec::new();
            for root in x509::public_roots() {
                roots.try_reserve(1).map_err(|_| TlsError::Capacity)?;
                roots.push(root.map_err(|_| TlsError::Crypto)?);
            }
            Ok(Self {
                count: roots.len(),
                roots: Arc::new(Roots::Public(roots)),
            })
        })
    }

    pub fn anchor_count(&self) -> usize {
        self.count
    }

    /// Public roots are for outbound server verification, never mandatory
    /// client-certificate authentication in a server configuration.
    pub fn uses_public_roots(&self) -> bool {
        matches!(*self.roots, Roots::Public(_))
    }
}

impl std::fmt::Debug for TrustStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrustStore")
            .field("anchors", &self.count)
            .field("public", &self.uses_public_roots())
            .finish_non_exhaustive()
    }
}

fn boundary(
    operation: impl FnOnce() -> Result<TrustStore, TlsError> + std::panic::UnwindSafe,
) -> Result<TrustStore, TlsError> {
    catch_unwind(operation).map_err(|_| TlsError::Crypto)?
}

fn explicit(input: &[u8]) -> Result<TrustStore, TlsError> {
    let mut pem = PemCertificates::trust_bundle(input).map_err(material_error)?;
    let count = pem.remaining();
    let mut held = Vec::new();
    held.try_reserve_exact(count)
        .map_err(|_| TlsError::Capacity)?;
    // DER is shorter than its PEM.
    let mut roots = Vec::new();
    roots
        .try_reserve_exact(input.len())
        .map_err(|_| TlsError::Capacity)?;
    let mut scratch = Vec::new();
    scratch
        .try_reserve_exact(CERTIFICATE_DER_CAPACITY)
        .map_err(|_| TlsError::Capacity)?;
    scratch.resize(CERTIFICATE_DER_CAPACITY, 0);
    while let Some(length) = pem.decode_next(&mut scratch).map_err(material_error)? {
        let bytes = scratch.get(..length).ok_or(TlsError::Crypto)?;
        let certificate = Certificate::parse(bytes)?;
        if !certificate.ca
            || certificate.key_usage.is_some_and(|bits| bits & 0x0400 == 0)
            || certificate.path_length.is_some()
            || certificate.extended_usage.is_some()
            || certificate.has_name_constraints
        {
            return Err(TlsError::Invalid);
        }
        Anchor::from_certificate(bytes).map_err(|_| TlsError::Invalid)?;
        let key = canonical_key(&certificate)?;
        let mut subject = Vec::new();
        subject
            .try_reserve_exact(certificate.subject.len())
            .map_err(|_| TlsError::Capacity)?;
        subject.extend_from_slice(certificate.subject);
        let authority = (subject, key);
        if held.contains(&authority) {
            return Err(TlsError::Invalid);
        }
        held.push(authority);
        roots.extend_from_slice(bytes);
    }
    roots.shrink_to_fit();
    Ok(TrustStore {
        roots: Arc::new(Roots::Private(roots)),
        count,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use crate::certificate_algorithms;
    include!("../trust_tests.rs");

    #[test]
    fn an_ed25519_anchor_is_a_point() {
        for (key, admitted) in [
            (
                "93c9449be4e3975f799a691f11d3bdab8ac6348ba2afbdfb9310fdb6b32ebdd7",
                true,
            ),
            (
                "0200000000000000000000000000000000000000000000000000000000000000",
                false,
            ),
        ] {
            let algorithm = seq(&[oid(&[0x2b, 0x65, 0x70])]);
            let bits = der(3, &[vec![0], fixture::unhex(key)].concat());
            let spki = seq(&[algorithm.clone(), bits]);
            // Nobody asks after its own signature.
            let root = fixture::build(spki, algorithm, &Parameters::new(true), |_| Ok(vec![0; 64]));
            let store = TrustStore::from_pem(&pem("CERTIFICATE", &root.unwrap()));
            let expected = if admitted {
                Ok(1)
            } else {
                Err(TlsError::Invalid)
            };
            assert_eq!(store.map(|store| store.count), expected, "{key}");
        }
    }

    impl TrustStore {
        /// Whether a peer that presents this one certificate would be believed: a
        /// server under `name`, or a client.
        fn judge(&self, leaf: &[u8], name: Option<&str>, now: u64) -> Result<(), TlsError> {
            use super::super::{
                certificate_error,
                x509::{Chain, ServerName},
            };
            let chain = Chain::parse([leaf]).map_err(certificate_error)?;
            match name {
                Some(name) => {
                    let name = ServerName::parse(name).map_err(certificate_error)?;
                    chain.verify_server(self.roots.anchors(), &name, now)
                }
                None => chain.verify_client(self.roots.anchors(), now),
            }
            .map(|_| ())
            .map_err(certificate_error)
        }
    }
}
