//! Why a certificate or a path was refused.

/// Why a certificate or a path was refused. The order is how much each says:
/// a search that meets several reports the last of them here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Error {
    /// No path from the leaf reaches a trust anchor.
    Untrusted,
    /// Not the DER this crate takes.
    Encoding,
    /// A critical extension, a key or a signature algorithm it does not know.
    Unsupported,
    /// A CA flag, key usage or path length that does not allow the use.
    Usage,
    /// A name a CA above it was not allowed to vouch for.
    Constraint,
    /// A signature that does not verify.
    Signature,
    NotYetValid,
    Expired,
    /// The leaf does not name the server asked for.
    Name,
    /// More certificates, bytes or work than the caller's peer is allowed.
    Limit,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Untrusted => "no path to a trusted authority",
            Self::Encoding => "malformed certificate",
            Self::Unsupported => "unsupported certificate feature",
            Self::Usage => "certificate not allowed for this use",
            Self::Constraint => "name outside an authority's constraints",
            Self::Signature => "bad certificate signature",
            Self::NotYetValid => "certificate not yet valid",
            Self::Expired => "certificate expired",
            Self::Name => "certificate is not for this server name",
            Self::Limit => "certificate chain over its limits",
        })
    }
}

impl core::error::Error for Error {}
