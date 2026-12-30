//! Fixed TLS categories. No backend diagnostic or input escapes this boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerificationFailure {
    Missing,
    Untrusted,
    Expired,
    NotYetValid,
    Name,
    Usage,
    Signature,
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsError {
    Capacity,
    Invalid,
    KeyMismatch,
    Verification(VerificationFailure),
    /// A peer of TLS 1.2 without the extended master secret.
    Unbound,
    /// A peer of TLS 1.2 without secure renegotiation.
    Renegotiation,
    /// A peer that has no version in common.
    Version,
    /// A peer that has no suite, group or signature in common.
    Negotiation,
    Protocol,
    Clock,
    Crypto,
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Capacity => "TLS capacity exceeded",
            Self::Invalid => "invalid TLS material or operation",
            Self::KeyMismatch => "TLS key does not match certificate",
            Self::Verification(failure) => match failure {
                VerificationFailure::Missing => "no TLS certificate",
                VerificationFailure::Untrusted => "TLS certificate not trusted",
                VerificationFailure::Expired => "TLS certificate expired",
                VerificationFailure::NotYetValid => "TLS certificate not yet valid",
                VerificationFailure::Name => "TLS certificate for another name",
                VerificationFailure::Usage => "TLS certificate for another use",
                VerificationFailure::Signature => "TLS certificate signature wrong",
                VerificationFailure::Other => "TLS certificate verification failed",
            },
            Self::Unbound => "TLS 1.2 without the extended master secret",
            Self::Renegotiation => "TLS 1.2 without secure renegotiation",
            Self::Version => "no TLS version in common",
            Self::Negotiation => "no TLS algorithms in common",
            Self::Protocol => "TLS protocol failed",
            Self::Clock => "TLS time unavailable",
            Self::Crypto => "TLS cryptographic operation failed",
        };
        f.write_str(text)
    }
}

impl std::error::Error for TlsError {}

/// What a reader of PEM or of a key says, as the facade says it.
pub(super) fn material_error(error: crate::Error) -> TlsError {
    match error {
        crate::Error::Capacity => TlsError::Capacity,
        crate::Error::Invalid => TlsError::Invalid,
        crate::Error::Entropy | crate::Error::Crypto => TlsError::Crypto,
    }
}

/// A certificate's refusal, a peer's or a program's own.
pub(super) fn certificate_error(error: td_x509::X509Error) -> TlsError {
    use td_x509::X509Error;
    use VerificationFailure as V;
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
