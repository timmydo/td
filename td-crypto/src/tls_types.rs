//! What the TLS facade says of a session, and its fixed choices. No backend's.
use crate::TlsError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsVersion {
    V12,
    V13,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsPhase {
    Handshaking,
    Open,
    Closing,
    Closed,
    Failed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerEvidence {
    VerifiedServerName,
    Unauthenticated,
    VerifiedClientLeaf([u8; 32]),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandshakeInfo {
    pub version: TlsVersion,
    pub peer: PeerEvidence,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TlsStatus {
    pub phase: TlsPhase,
    pub plaintext_pending: usize,
    pub ciphertext_pending: usize,
    pub wants_input: bool,
    pub write_ready: bool,
    pub read_closed: bool,
    pub write_closed: bool,
    pub handshake: Option<HandshakeInfo>,
    pub error: Option<TlsError>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockedOn {
    PeerInput,
    DrainPlaintext,
    DrainCiphertext,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsProgress {
    Bytes(usize),
    Blocked(BlockedOn),
    Eof,
}

/// Fixed application-protocol choice; no arbitrary ALPN list is accepted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsProtocol {
    Http1,
    Smtp,
}

/// Exact-name selection policy. HTTP/1.1 requires RequiredName; SMTP uses one
/// identity with DefaultIdentity or MatchPresentName. SNI is not authentication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentitySelection {
    RequiredName,
    DefaultIdentity,
    MatchPresentName,
}
