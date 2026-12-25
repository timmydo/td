//! Cold server policy and immutable name routing retained by server sessions.
use super::engine::{room_for, MAX_CHAIN, MAX_HELLO};
use super::{trust::Roots, ServerIdentity, TrustStore};
use crate::{ClockHandle, IdentitySelection, TlsError, TlsProtocol};
use std::sync::Arc;

/// Opaque immutable inbound policy; construction supplies no peer evidence.
pub struct ServerConfig {
    pub(super) identities: Vec<Arc<ServerIdentity>>,
    selection: IdentitySelection,
    bindings: usize,
    pub(super) clients: Option<Arc<Roots>>,
    pub(super) clock: Arc<ClockHandle>,
    pub(super) protocol: TlsProtocol,
}

impl ServerConfig {
    /// Cold construction. None disables client authentication; Some requires a
    /// certificate under exactly that private CA store. Public roots are refused.
    /// One that asks for a certificate speaks TLS 1.3 alone, where it is
    /// encrypted.
    pub fn new(
        identities: &[Arc<ServerIdentity>],
        protocol: TlsProtocol,
        selection: IdentitySelection,
        client_trust: Option<&TrustStore>,
        clock: Arc<ClockHandle>,
    ) -> Result<Self, TlsError> {
        if identities.is_empty() || identities.len() > 16 {
            return Err(TlsError::Invalid);
        }
        match (protocol, selection) {
            (TlsProtocol::Http1, IdentitySelection::RequiredName) => {}
            (
                TlsProtocol::Smtp,
                IdentitySelection::DefaultIdentity | IdentitySelection::MatchPresentName,
            ) if identities.len() == 1 => {}
            _ => return Err(TlsError::Invalid),
        }
        if client_trust.is_some_and(TrustStore::uses_public_roots) {
            return Err(TlsError::Invalid);
        }
        let now = clock.now()?;
        let mut held: Vec<Arc<ServerIdentity>> = Vec::new();
        held.try_reserve_exact(identities.len())
            .map_err(|_| TlsError::Capacity)?;
        let mut bindings = 0;
        for identity in identities {
            identity.check_validity(Some(now))?;
            bindings += identity.name_count();
            if bindings > 512 {
                return Err(TlsError::Invalid);
            }
            for name in (0..identity.name_count()).filter_map(|index| identity.name(index)) {
                if held.iter().any(|other| other.is_named(name)) {
                    return Err(TlsError::Invalid);
                }
            }
            held.push(identity.clone());
        }
        Ok(Self {
            identities: held,
            selection,
            bindings,
            clients: client_trust.map(|trust| trust.roots.clone()),
            clock,
            protocol,
        })
    }

    pub fn identity_count(&self) -> usize {
        self.identities.len()
    }

    pub fn binding_count(&self) -> usize {
        self.bindings
    }

    /// The identity for the name a client asks for, as it was sent.
    pub(super) fn select(&self, name: Option<&str>) -> Result<usize, TlsError> {
        if let Some(name) = name {
            super::identity::validate_name(name).map_err(|_| TlsError::Protocol)?;
            let found = |identity: &Arc<ServerIdentity>| identity.is_named(name);
            if let Some(index) = self.identities.iter().position(found) {
                return Ok(index);
            }
        }
        match (self.selection, name) {
            (IdentitySelection::DefaultIdentity, _)
            | (IdentitySelection::MatchPresentName, None) => Ok(0),
            _ => Err(TlsError::Protocol),
        }
    }

    /// What td-tls's output must hold.
    pub(super) fn flight(&self) -> usize {
        let chains = self.identities.iter();
        room_for(chains.map(|each| each.chain_length()).max().unwrap_or(0))
    }

    /// What td-tls's storage must hold.
    pub(super) fn storage(&self) -> usize {
        let peer = match self.clients {
            Some(_) => room_for(MAX_CHAIN),
            None => 0,
        };
        self.flight().max(MAX_HELLO).max(peer)
    }
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("identities", &self.identity_count())
            .field("bindings", &self.bindings)
            .field("protocol", &self.protocol)
            .field("selection", &self.selection)
            .field("mandatory_client_auth", &self.clients.is_some())
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}
