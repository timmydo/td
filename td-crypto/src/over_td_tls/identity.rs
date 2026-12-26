//! Cold local identity admission, separate from remote trust and authorization.
use super::certificate_error;
use super::engine::Identity;
use super::x509::{self, Algorithm, Anchor, Anchors, Chain, DnsName, ServerName};
use crate::{
    certificate::Certificate,
    certificate_algorithms::{canonical_key, P256_KEY},
    tls_error::material_error,
    Error, PemCertificates, TlsError, VerificationFailure, CERTIFICATE_DER_CAPACITY,
};
use std::{panic::catch_unwind, sync::Arc};
use td_primitives::ec::p256::SecretKey;

/// An owned local key, certificate chain and exact DNS bindings.
/// Admission checks local consistency; it establishes no remote trust or mail
/// authorization. Native allocations and failure limits still apply.
pub struct ServerIdentity {
    material: Arc<Material>,
    names: Vec<String>,
}

/// Never changed once made, so an operation that fails with it, or unwinds,
/// leaves it whole for every other session.
struct Material {
    /// In DER end to end, leaf first, and where each ends.
    chain: Vec<u8>,
    ends: Vec<usize>,
    key: SecretKey,
    not_before: u64,
    not_after: u64,
}

impl ServerIdentity {
    /// Cold admission of a bounded PEM chain and P-256 key, with 1..=32 names.
    /// Time is UTC seconds since Unix epoch; None refuses admission. Returned
    /// errors publish no identity, and no caller input slice is retained.
    pub fn from_pem(
        chain: &[u8],
        key: &[u8],
        names: &[&str],
        now: Option<u64>,
    ) -> Result<Self, TlsError> {
        admission_boundary(|| admit(chain, key, names, now))
    }

    /// Require the leaf SAN to contain exactly the admitted DNS bindings.
    /// Refuse wildcards, duplicate names, extra names and other GeneralNames.
    /// This is certificate metadata validation, not a public-root trust proof.
    pub fn check_exact_dns_names(&self) -> Result<(), TlsError> {
        let leaf = self.certificate_der(0).ok_or(TlsError::Invalid)?;
        Certificate::parse(leaf)?.exact_dns_names(&self.names)
    }

    /// Number of certificates retained in their supplied leaf-first order.
    pub fn certificate_count(&self) -> usize {
        self.material.ends.len()
    }

    /// Public certificate bytes for inspection; out-of-range indices yield None.
    pub fn certificate_der(&self, index: usize) -> Option<&[u8]> {
        self.material.certificate(index)
    }

    /// Number of checked exact DNS bindings.
    pub fn name_count(&self) -> usize {
        self.names.len()
    }

    /// A folded ASCII binding; out-of-range indices yield None.
    pub fn name(&self, index: usize) -> Option<&str> {
        self.names.get(index).map(String::as_str)
    }

    /// Cold narrowing of admitted DNS bindings. Share the existing key and
    /// chain; never add authority or extend validity.
    pub fn restrict_names(&self, bindings: &[&str]) -> Result<Self, TlsError> {
        admission_boundary(|| {
            let names = names(bindings)?;
            if names.iter().any(|name| !self.names.contains(name)) {
                return Err(TlsError::Invalid);
            }
            Ok(Self {
                material: self.material.clone(),
                names,
            })
        })
    }

    /// Inclusive UTC validity intersection of every supplied certificate.
    pub fn validity(&self) -> (u64, u64) {
        (self.material.not_before, self.material.not_after)
    }

    /// Recheck time. Admission does not grant permanent validity.
    pub fn check_validity(&self, now: Option<u64>) -> Result<(), TlsError> {
        let now = now.ok_or(TlsError::Clock)?;
        let (start, end) = self.validity();
        if now < start {
            return Err(TlsError::Verification(VerificationFailure::NotYetValid));
        }
        if now > end {
            return Err(TlsError::Verification(VerificationFailure::Expired));
        }
        Ok(())
    }

    /// Whether `name`, in any case, is one of its bindings.
    pub(super) fn is_named(&self, name: &str) -> bool {
        self.names.iter().any(|own| own.eq_ignore_ascii_case(name))
    }

    /// What a handshake is lent.
    pub(super) fn lend(&self) -> Identity<'_> {
        Identity {
            chain: &self.material.chain,
            key: &self.material.key,
        }
    }

    pub(super) fn chain_length(&self) -> usize {
        self.material.chain.len()
    }

    #[cfg(test)]
    fn shares_material(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.material, &other.material)
    }
}

impl Material {
    fn certificate(&self, index: usize) -> Option<&[u8]> {
        certificate(&self.chain, &self.ends, index)
    }
}

fn certificate<'a>(chain: &'a [u8], ends: &[usize], index: usize) -> Option<&'a [u8]> {
    let start = match index.checked_sub(1) {
        Some(previous) => *ends.get(previous)?,
        None => 0,
    };
    chain.get(start..*ends.get(index)?)
}

fn admission_boundary(
    operation: impl FnOnce() -> Result<ServerIdentity, TlsError> + std::panic::UnwindSafe,
) -> Result<ServerIdentity, TlsError> {
    catch_unwind(operation).map_err(|_| TlsError::Crypto)?
}

impl std::fmt::Debug for ServerIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerIdentity")
            .field("certificates", &self.certificate_count())
            .field("names", &self.names.len())
            .finish_non_exhaustive()
    }
}

pub(super) fn validate_name(name: &str) -> Result<(), TlsError> {
    let label = |label: &str| {
        !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    if name.ends_with('.') || !name.split('.').all(label) || DnsName::parse(name).is_err() {
        return Err(TlsError::Invalid);
    }
    Ok(())
}

fn names(input: &[&str]) -> Result<Vec<String>, TlsError> {
    if input.is_empty() || input.len() > 32 {
        return Err(TlsError::Invalid);
    }
    let mut names = Vec::new();
    names
        .try_reserve_exact(input.len())
        .map_err(|_| TlsError::Capacity)?;
    for &name in input {
        validate_name(name)?;
        let mut folded = String::new();
        folded
            .try_reserve_exact(name.len())
            .map_err(|_| TlsError::Capacity)?;
        folded.push_str(name);
        folded.make_ascii_lowercase();
        if names.contains(&folded) {
            return Err(TlsError::Invalid);
        }
        names.push(folded);
    }
    Ok(names)
}

/// A PEM chain as DER end to end, and where each certificate ends.
fn decoded_chain(input: &[u8]) -> Result<(Vec<u8>, Vec<usize>), TlsError> {
    let mut pem = PemCertificates::chain(input).map_err(material_error)?;
    let mut ends = Vec::new();
    ends.try_reserve_exact(pem.remaining())
        .map_err(|_| TlsError::Capacity)?;
    let mut chain = Vec::new();
    // DER is shorter than its PEM.
    chain
        .try_reserve_exact(input.len())
        .map_err(|_| TlsError::Capacity)?;
    let mut scratch = Vec::new();
    scratch
        .try_reserve_exact(CERTIFICATE_DER_CAPACITY)
        .map_err(|_| TlsError::Capacity)?;
    scratch.resize(CERTIFICATE_DER_CAPACITY, 0);
    while let Some(length) = pem.decode_next(&mut scratch).map_err(material_error)? {
        let der = scratch.get(..length).ok_or(TlsError::Crypto)?;
        if (0..ends.len()).any(|index| certificate(&chain, &ends, index) == Some(der)) {
            return Err(TlsError::Invalid);
        }
        chain.extend_from_slice(der);
        ends.push(chain.len());
    }
    chain.shrink_to_fit();
    Ok((chain, ends))
}

/// One certificate as each reader has it. This crate's holds the subset
/// admitted here, td-x509's what a peer will read.
struct Both<'a> {
    own: Certificate<'a>,
    key: Vec<u8>,
    peer: x509::Certificate<'a>,
}

fn signed(child: &Both<'_>, issuer: &Both<'_>) -> Result<(), TlsError> {
    if child.own.issuer != issuer.own.subject {
        return Err(TlsError::Invalid);
    }
    let key = issuer.peer.public_key().map_err(|_| TlsError::Invalid)?;
    let checked = child.peer.check_signature(&key);
    checked.map_err(|error| match error {
        x509::X509Error::Signature => TlsError::Verification(VerificationFailure::Signature),
        // An algorithm of another family than the issuer's key.
        _ => TlsError::Invalid,
    })
}

fn admission(
    chain: &[u8],
    ends: &[usize],
    names: &[String],
    public: &[u8; 65],
    now: u64,
) -> Result<(u64, u64), TlsError> {
    let mut parsed: Vec<Both<'_>> = Vec::new();
    parsed
        .try_reserve_exact(ends.len())
        .map_err(|_| TlsError::Capacity)?;
    for index in 0..ends.len() {
        let der = certificate(chain, ends, index).ok_or(TlsError::Crypto)?;
        let own = Certificate::parse(der)?;
        let key = canonical_key(&own)?;
        let peer = x509::Certificate::parse(der).map_err(|_| TlsError::Invalid)?;
        own.valid_at(now)?;
        own.server_usage(index != 0)?;
        Algorithm::from_identifier(own.signature_algorithm).map_err(|_| TlsError::Invalid)?;
        // Two of one name and key could hide one's limits behind the other.
        let issuers = parsed.get(1..).unwrap_or_default();
        if index != 0
            && issuers
                .iter()
                .any(|other| other.own.subject == own.subject && other.key == key)
        {
            return Err(TlsError::Invalid);
        }
        parsed.push(Both { own, key, peer });
    }
    let leaf = parsed.first().ok_or(TlsError::Invalid)?;
    if leaf.own.key_algorithm != P256_KEY
        || leaf.own.public_key.len() != 65
        || leaf.own.public_key.first() != Some(&4)
    {
        return Err(TlsError::Invalid);
    }
    if leaf.own.public_key != public {
        return Err(TlsError::KeyMismatch);
    }
    for adjacent in parsed.windows(2) {
        let [child, issuer] = adjacent else {
            return Err(TlsError::Crypto);
        };
        signed(child, issuer)?;
    }
    let last = parsed.last().ok_or(TlsError::Invalid)?;
    if last.own.issuer == last.own.subject {
        signed(last, last)?;
    }
    for name in names {
        let name = ServerName::parse(name).map_err(|_| TlsError::Invalid)?;
        leaf.peer.check_name(&name).map_err(certificate_error)?;
    }
    if let Some(above) = ends.len().checked_sub(1).filter(|above| *above > 0) {
        // As a peer that trusts the last one would judge the rest.
        let root = certificate(chain, ends, above).ok_or(TlsError::Crypto)?;
        let rest = (0..above).filter_map(|index| certificate(chain, ends, index));
        let name = names.first().ok_or(TlsError::Invalid)?;
        let name = ServerName::parse(name).map_err(|_| TlsError::Invalid)?;
        let root = Anchor::from_certificate(root).map_err(certificate_error)?;
        Chain::parse(rest)
            .and_then(|chain| chain.verify_server(Anchors::Listed(&[root]), &name, now))
            .map_err(certificate_error)?;
    }
    let start = parsed.iter().map(|each| each.own.not_before).max();
    let end = parsed.iter().map(|each| each.own.not_after).min();
    Ok((start.ok_or(TlsError::Crypto)?, end.ok_or(TlsError::Crypto)?))
}

fn load_key(input: &[u8]) -> Result<SecretKey, Error> {
    crate::pem::private_key(input, |der| {
        let parts = crate::pkcs8::parse(der)?;
        let key = SecretKey::from_bytes(parts.scalar).map_err(|_| Error::Invalid)?;
        let public = key.public_key().map_err(|_| Error::Crypto)?;
        // The embedded point is public: an ordinary comparison suffices.
        if parts.public.is_some_and(|embedded| *embedded != public) {
            return Err(Error::Invalid);
        }
        Ok(key)
    })
}

fn admit(
    chain: &[u8],
    key: &[u8],
    bindings: &[&str],
    now: Option<u64>,
) -> Result<ServerIdentity, TlsError> {
    let now = now.ok_or(TlsError::Clock)?;
    let names = names(bindings)?;
    let (chain, ends) = decoded_chain(chain)?;
    let key = load_key(key).map_err(material_error)?;
    let public = key.public_key().map_err(|_| TlsError::Crypto)?;
    let (not_before, not_after) = admission(&chain, &ends, &names, &public, now)?;
    Ok(ServerIdentity {
        material: Arc::new(Material {
            chain,
            ends,
            key,
            not_before,
            not_after,
        }),
        names,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use crate::certificate_algorithms;
    include!("../identity_tests.rs");
}
