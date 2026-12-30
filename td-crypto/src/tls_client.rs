//! Immutable outbound configuration retained by socket-free sessions.
use crate::{trust::Roots, TrustStore};
use crate::{ClockHandle, TlsError, TlsProtocol};
use std::sync::Arc;

/// Opaque immutable outbound TLS policy. Construction performs no I/O and does
/// not authenticate a peer. Share the handle with Arc across sessions.
pub struct ClientConfig {
    pub(super) roots: Arc<Roots>,
    pub(super) clock: Arc<ClockHandle>,
    pub(super) protocol: TlsProtocol,
}

impl ClientConfig {
    /// Cold construction from exactly one admitted trust store. Explicit roots
    /// replace public roots. No client key, system clock or OS trust is used.
    pub fn new(
        trust: &TrustStore,
        clock: Arc<ClockHandle>,
        protocol: TlsProtocol,
    ) -> Result<Self, TlsError> {
        clock.now()?;
        Ok(Self {
            roots: trust.roots.clone(),
            clock,
            protocol,
        })
    }
}

impl std::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("protocol", &self.protocol)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}
