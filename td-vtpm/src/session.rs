//! Authorization sessions: HMAC, policy and trial (td-vtpm/DESIGN.md,
//! "Sessions").

use crate::DIGEST;
use td_primitives::ct;
use td_primitives::sha::{Digest, Sha256};

/// Sessions the TPM tracks, loaded or context-saved; slot `n` answers to
/// its class's first handle plus `n`.
pub(crate) const SESSIONS: usize = 8;
/// Sessions loaded at once.
pub(crate) const LOADED: usize = 3;
pub(crate) const HMAC_HANDLE: u32 = 0x0200_0000;
pub(crate) const POLICY_HANDLE: u32 = 0x0300_0000;

pub(crate) const TYPE_HMAC: u8 = 0x00;
pub(crate) const TYPE_POLICY: u8 = 0x01;
pub(crate) const TYPE_TRIAL: u8 = 0x03;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Hmac,
    Policy,
    Trial,
}

pub(crate) struct Session {
    pub(crate) kind: Kind,
    /// sessionKey: empty for an unsalted, unbound session.
    pub(crate) key: [u8; DIGEST],
    pub(crate) key_len: usize,
    pub(crate) nonce_tpm: [u8; DIGEST],
    /// AES-128-CFB parameter encryption is available.
    pub(crate) symmetric: bool,
    pub(crate) policy: [u8; DIGEST],
    /// PolicyAuthValue was asserted: the entity's authValue keys the HMAC.
    pub(crate) auth_value: bool,
    pub(crate) command_code: Option<u32>,
    /// The PCR update counter PolicyPCR saw.
    pub(crate) pcr_counter: Option<u32>,
    /// Context-saved under this sequence number, and so not loaded.
    pub(crate) saved: Option<u64>,
}

impl Session {
    pub(crate) fn key(&self) -> &[u8] {
        self.key.get(..self.key_len).unwrap_or_default()
    }

    /// Extends the policy digest with `parts` (Part 1, "Policy
    /// assertions").
    pub(crate) fn assert_digest(&mut self, parts: &[&[u8]]) {
        let mut hash = Sha256::new();
        hash.update(&self.policy);
        for part in parts {
            hash.update(part);
        }
        self.policy = hash.finalize();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        ct::zero(&mut self.key);
    }
}

/// The handle of session slot `slot` of `kind`.
pub(crate) fn handle(kind: Kind, slot: usize) -> u32 {
    let base = match kind {
        Kind::Hmac => HMAC_HANDLE,
        Kind::Policy | Kind::Trial => POLICY_HANDLE,
    };
    base | slot as u32
}

/// The slot a session handle names, if it is a session handle.
pub(crate) fn slot(handle: u32) -> Option<usize> {
    if !matches!(handle >> 24, 2 | 3) {
        return None;
    }
    let slot = (handle & 0x00ff_ffff) as usize;
    (slot < SESSIONS).then_some(slot)
}
