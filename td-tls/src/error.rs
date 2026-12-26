//! Why a connection ended, and what the peer is told of it.

/// Every one ends the connection. The peer learns only the alert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer ended it, with this alert.
    Alert(u8),
    /// The peer closed the connection before the handshake was done.
    Closed,
    /// A record or message that is not in the protocol's form.
    Decode,
    /// A record longer than the protocol allows.
    Overflow,
    /// A record or message out of its order.
    Unexpected,
    /// A well-formed value the peer had no right to choose.
    Illegal,
    /// An extension that was not offered.
    Extension,
    /// An extension the protocol requires is not there.
    Missing,
    /// This server is not the one the client asks for.
    Host,
    /// No application protocol both sides take.
    Protocol,
    /// A client that was asked for a certificate has none.
    Uncertified,
    /// No version both sides take.
    Version,
    /// No suite, group or signature both sides take.
    Negotiation,
    /// TLS 1.2 without the extended master secret (RFC 7627).
    Unbound,
    /// TLS 1.2 without the word that this is a connection's first handshake
    /// (RFC 5746), or with another.
    Renegotiation,
    /// A record that does not open.
    Record,
    /// A handshake signature that does not verify.
    Signature,
    /// A Finished that is not the handshake's.
    Finished,
    /// The peer's certificates.
    Certificate(td_x509::X509Error),
    /// More than the caller's storage or this crate's limits take.
    Limit,
    /// This side's own certificates cannot be sent, or its key does not sign.
    Identity,
    /// The kernel gave no randomness.
    Random,
    /// The caller's output buffer is too small.
    Buffer,
    /// This side's key has sealed all it may, and TLS 1.2 has no next.
    Worn,
}

pub(crate) const CLOSE_NOTIFY: u8 = 0;

impl Error {
    /// The alert to send for it; none answers the peer's own end.
    pub(crate) fn alert(self) -> Option<u8> {
        use td_x509::X509Error as X;
        Some(match self {
            Self::Alert(_) | Self::Closed => return None,
            Self::Unexpected => 10,
            Self::Record => 20,
            Self::Overflow => 22,
            Self::Negotiation | Self::Unbound | Self::Renegotiation => 40,
            Self::Certificate(X::Unsupported) => 43,
            Self::Certificate(X::Expired | X::NotYetValid) => 45,
            Self::Certificate(X::Untrusted) => 48,
            Self::Certificate(_) => 42,
            Self::Illegal => 47,
            Self::Decode => 50,
            Self::Signature | Self::Finished => 51,
            Self::Version => 70,
            Self::Limit | Self::Identity | Self::Random | Self::Buffer | Self::Worn => 80,
            Self::Missing => 109,
            Self::Extension => 110,
            Self::Host => 112,
            Self::Uncertified => 116,
            Self::Protocol => 120,
        })
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Alert(alert) => return write!(f, "the peer ended TLS with alert {alert}"),
            Self::Certificate(error) => return write!(f, "the peer's certificate: {error}"),
            Self::Closed => "the peer closed during the TLS handshake",
            Self::Decode => "malformed TLS message",
            Self::Overflow => "TLS record too long",
            Self::Unexpected => "TLS message out of order",
            Self::Illegal => "TLS value the peer may not choose",
            Self::Extension => "TLS extension that was not offered",
            Self::Missing => "a required TLS extension is missing",
            Self::Host => "no TLS identity for the name asked for",
            Self::Protocol => "no application protocol in common",
            Self::Uncertified => "no TLS certificate",
            Self::Version => "no TLS version in common",
            Self::Negotiation => "no TLS algorithms in common",
            Self::Unbound => "TLS 1.2 without the extended master secret",
            Self::Renegotiation => "TLS 1.2 without secure renegotiation",
            Self::Record => "TLS record does not authenticate",
            Self::Signature => "bad TLS handshake signature",
            Self::Finished => "bad TLS Finished",
            Self::Limit => "TLS peer over a limit",
            Self::Identity => "this side's TLS identity is of no use",
            Self::Random => "no randomness for TLS",
            Self::Buffer => "TLS buffer too small",
            Self::Worn => "TLS connection has sent all it may",
        })
    }
}

impl core::error::Error for Error {}

impl From<td_x509::X509Error> for Error {
    fn from(error: td_x509::X509Error) -> Self {
        Self::Certificate(error)
    }
}
