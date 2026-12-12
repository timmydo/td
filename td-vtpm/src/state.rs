//! What survives a power cycle, and its file format (td-vtpm/DESIGN.md,
//! "Persistent state").

use crate::wire::{Reader, Writer};
use crate::{ALL_ENABLED, DIGEST, PCRS_KEPT};
use td_primitives::ct;
use td_primitives::sha::{Digest, Sha256};

pub(crate) const SEED: usize = 32;
const MAGIC: &[u8; 6] = b"TDVTPM";
const VERSION: u16 = 2;
const AUTH_LEN: usize = 1 + DIGEST;
const SAVED_LEN: usize = PCRS_KEPT * DIGEST + 4 + AUTH_LEN + 1 + SEED;
const BODY_MAX: usize = 5 * SEED + 3 * AUTH_LEN + 16 + 4 + (1 + DIGEST) + 1 + SAVED_LEN;
const HEADER_LEN: usize = MAGIC.len() + 2 + 2;

/// The longest state `save` writes.
pub const STATE_MAX: usize = HEADER_LEN + BODY_MAX + DIGEST;

/// An authorization value, held with its trailing zeros removed, as TPM
/// 2.0 compares them. Neither `Copy` nor `Clone`, so a value is not
/// duplicated unnoticed, and cleared when dropped. It, the saved state
/// and the persistent state have no `Debug` outside tests, so no secret
/// is formatted.
#[derive(PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Auth {
    len: u8,
    bytes: [u8; DIGEST],
}

/// The empty value, for an entity without one to borrow.
pub(crate) static NO_AUTH: Auth = Auth::EMPTY;

impl Auth {
    pub(crate) const EMPTY: Self = Self {
        len: 0,
        bytes: [0; DIGEST],
    };

    /// `None` for a value longer than a SHA-256 digest.
    pub(crate) fn new(value: &[u8]) -> Option<Self> {
        let value = trim(value);
        let mut auth = Self::EMPTY;
        auth.bytes.get_mut(..value.len())?.copy_from_slice(value);
        auth.len = u8::try_from(value.len()).ok()?;
        Some(auth)
    }

    pub(crate) fn value(&self) -> &[u8] {
        self.bytes.get(..usize::from(self.len)).unwrap_or_default()
    }

    /// The comparison reads every byte; only the two lengths may differ in time.
    pub(crate) fn matches(&self, presented: &[u8]) -> bool {
        let presented = trim(presented);
        presented.len() == self.value().len() && ct::eq(presented, self.value())
    }

    fn write(&self, out: &mut Writer<'_>) -> Option<()> {
        out.u8(self.len)?;
        out.bytes(&self.bytes)
    }

    fn read(input: &mut Reader<'_>) -> Option<Self> {
        let mut auth = Self::EMPTY;
        auth.len = input.u8()?;
        auth.bytes.copy_from_slice(input.take(DIGEST)?);
        // A stored value is already trimmed and zero beyond its length.
        let tail = auth.bytes.get(usize::from(auth.len)..)?;
        let canonical = tail.iter().all(|b| *b == 0) && auth.value() == trim(auth.value());
        canonical.then_some(auth)
    }
}

impl Drop for Auth {
    fn drop(&mut self) {
        ct::zero(&mut self.bytes);
    }
}

fn trim(value: &[u8]) -> &[u8] {
    let end = value
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |at| at + 1);
    value.get(..end).unwrap_or_default()
}

/// Dictionary-attack protection (TPM 2.0 Part 1, "Dictionary Attack
/// Protection"), with the reference implementation's defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Dictionary {
    pub(crate) failed: u32,
    pub(crate) max: u32,
    /// Seconds for one failure to heal.
    pub(crate) recovery: u32,
    /// Seconds a failed lockout authorization disables the next.
    pub(crate) lockout_recovery: u32,
}

impl Dictionary {
    pub(crate) const DEFAULT: Self = Self {
        failed: 0,
        max: 3,
        recovery: 1000,
        lockout_recovery: 1000,
    };

    pub(crate) fn in_lockout(&self) -> bool {
        self.max == 0 || self.failed >= self.max
    }
}

/// What `Shutdown(STATE)` keeps: a Resume restores all of it, and a
/// Restart keeps the null seed.
#[derive(PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Saved {
    pub(crate) pcrs: [[u8; DIGEST]; PCRS_KEPT],
    pub(crate) update_counter: u32,
    pub(crate) platform_auth: Auth,
    /// `shEnable`, `ehEnable` and `phEnableNV`; a Resume sets `phEnable`.
    pub(crate) enables: u8,
    pub(crate) null_seed: [u8; SEED],
}

impl Drop for Saved {
    fn drop(&mut self) {
        ct::zero(&mut self.null_seed);
    }
}

/// The non-volatile part of a TPM.
#[derive(PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct Persistent {
    pub(crate) endorsement_seed: [u8; SEED],
    pub(crate) storage_seed: [u8; SEED],
    pub(crate) platform_seed: [u8; SEED],
    /// The owner and endorsement hierarchies' proofs, which key their
    /// tickets and object contexts; Clear draws both anew.
    pub(crate) owner_proof: [u8; SEED],
    pub(crate) endorsement_proof: [u8; SEED],
    pub(crate) owner_auth: Auth,
    pub(crate) endorsement_auth: Auth,
    pub(crate) lockout_auth: Auth,
    pub(crate) dictionary: Dictionary,
    /// Whether a failed lockout authorization has disabled the next.
    pub(crate) lockout_disabled: bool,
    /// Whether the last power cycle ended in `Shutdown`.
    pub(crate) orderly: bool,
    /// Whether a DA-protected entity was authorized since `Startup`, which
    /// alone clears it; an unclean stop then counts one failure (the
    /// reference's USE_DA_USED).
    pub(crate) da_used: bool,
    /// The lockout hierarchy's authPolicy, from SetPrimaryPolicy.
    pub(crate) lockout_policy: Option<[u8; DIGEST]>,
    /// TPMA_PERMANENT's disableClear: ClearControl(YES) refuses Clear.
    pub(crate) disable_clear: bool,
    pub(crate) saved: Option<Saved>,
}

impl Persistent {
    pub(crate) fn lockout_policy(&self) -> &[u8] {
        self.lockout_policy
            .as_ref()
            .map_or(&[], |policy| policy.as_slice())
    }

    pub(crate) fn save(&self, out: &mut [u8; STATE_MAX]) -> Option<usize> {
        let mut writer = Writer::new(out);
        writer.bytes(MAGIC)?;
        writer.u16(VERSION)?;
        let length_at = writer.len();
        writer.u16(0)?;
        let body = writer.len();
        for seed in [
            &self.endorsement_seed,
            &self.storage_seed,
            &self.platform_seed,
            &self.owner_proof,
            &self.endorsement_proof,
        ] {
            writer.bytes(seed)?;
        }
        for auth in [&self.owner_auth, &self.endorsement_auth, &self.lockout_auth] {
            auth.write(&mut writer)?;
        }
        let Dictionary {
            failed,
            max,
            recovery,
            lockout_recovery,
        } = self.dictionary;
        for value in [failed, max, recovery, lockout_recovery] {
            writer.u32(value)?;
        }
        for flag in [
            self.lockout_disabled,
            self.orderly,
            self.da_used,
            self.disable_clear,
        ] {
            writer.u8(u8::from(flag))?;
        }
        match &self.lockout_policy {
            None => writer.u8(0)?,
            Some(policy) => {
                writer.u8(1)?;
                writer.bytes(policy)?;
            }
        }
        match &self.saved {
            None => writer.u8(0)?,
            Some(saved) => {
                writer.u8(1)?;
                for pcr in &saved.pcrs {
                    writer.bytes(pcr)?;
                }
                writer.u32(saved.update_counter)?;
                saved.platform_auth.write(&mut writer)?;
                writer.u8(saved.enables)?;
                writer.bytes(&saved.null_seed)?;
            }
        }
        let body_len = u16::try_from(writer.len() - body).ok()?;
        let end = writer.len();
        let length = out.get_mut(length_at..length_at + 2)?;
        length.copy_from_slice(&body_len.to_be_bytes());
        let digest = Sha256::digest(out.get(..end)?);
        out.get_mut(end..end + DIGEST)?.copy_from_slice(&digest);
        Some(end + DIGEST)
    }

    pub(crate) fn restore(bytes: &[u8]) -> Option<Self> {
        let content_len = bytes.len().checked_sub(DIGEST)?;
        let (content, digest) = bytes.split_at(content_len);
        if !ct::eq(&Sha256::digest(content), digest) {
            return None;
        }
        let mut input = Reader::new(content);
        if input.take(MAGIC.len())? != MAGIC || input.u16()? != VERSION {
            return None;
        }
        let body_len = usize::from(input.u16()?);
        let body = input.take(body_len)?;
        if !input.is_empty() {
            return None;
        }
        let mut input = Reader::new(body);
        let mut state = Self {
            endorsement_seed: seed(&mut input)?,
            storage_seed: seed(&mut input)?,
            platform_seed: seed(&mut input)?,
            owner_proof: seed(&mut input)?,
            endorsement_proof: seed(&mut input)?,
            owner_auth: Auth::read(&mut input)?,
            endorsement_auth: Auth::read(&mut input)?,
            lockout_auth: Auth::read(&mut input)?,
            dictionary: Dictionary {
                failed: input.u32()?,
                max: input.u32()?,
                recovery: input.u32()?,
                lockout_recovery: input.u32()?,
            },
            lockout_disabled: flag(&mut input)?,
            orderly: flag(&mut input)?,
            da_used: flag(&mut input)?,
            disable_clear: flag(&mut input)?,
            lockout_policy: None,
            saved: None,
        };
        if flag(&mut input)? {
            state.lockout_policy = Some(input.take(DIGEST)?.try_into().ok()?);
        }
        if flag(&mut input)? {
            let mut pcrs = [[0; DIGEST]; PCRS_KEPT];
            for pcr in &mut pcrs {
                *pcr = input.take(DIGEST)?.try_into().ok()?;
            }
            let saved = Saved {
                pcrs,
                update_counter: input.u32()?,
                platform_auth: Auth::read(&mut input)?,
                enables: input.u8()?,
                null_seed: seed(&mut input)?,
            };
            if saved.enables & !ALL_ENABLED != 0 {
                return None;
            }
            state.saved = Some(saved);
        }
        input.is_empty().then_some(state)
    }
}

fn seed(input: &mut Reader<'_>) -> Option<[u8; SEED]> {
    input.take(SEED)?.try_into().ok()
}

fn flag(input: &mut Reader<'_>) -> Option<bool> {
    match input.u8()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl Drop for Persistent {
    fn drop(&mut self) {
        for seed in [
            &mut self.endorsement_seed,
            &mut self.storage_seed,
            &mut self.platform_seed,
            &mut self.owner_proof,
            &mut self.endorsement_proof,
        ] {
            ct::zero(seed);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]
    use super::*;

    fn sample(saved: bool) -> Persistent {
        Persistent {
            endorsement_seed: [1; SEED],
            storage_seed: [2; SEED],
            platform_seed: [3; SEED],
            owner_proof: [5; SEED],
            endorsement_proof: [6; SEED],
            owner_auth: Auth::new(b"owner").unwrap(),
            endorsement_auth: Auth::EMPTY,
            lockout_auth: Auth::new(&[7; 32]).unwrap(),
            dictionary: Dictionary {
                failed: 2,
                max: 32,
                recovery: 600,
                lockout_recovery: 86400,
            },
            lockout_disabled: true,
            orderly: false,
            da_used: true,
            disable_clear: true,
            lockout_policy: Some([5; DIGEST]),
            saved: saved.then(|| Saved {
                pcrs: [[9; DIGEST]; PCRS_KEPT],
                update_counter: 41,
                platform_auth: Auth::new(b"pp").unwrap(),
                enables: 0b1010,
                null_seed: [4; SEED],
            }),
        }
    }

    #[test]
    fn state_round_trips_with_and_without_a_saved_resume() {
        for saved in [false, true] {
            let state = sample(saved);
            let mut out = [0u8; STATE_MAX];
            let len = state.save(&mut out).unwrap();
            assert_eq!(Persistent::restore(&out[..len]).unwrap(), state);
            if saved {
                assert_eq!(len, STATE_MAX);
            }
        }
    }

    fn resealed(content: &[u8]) -> Vec<u8> {
        let mut file = content.to_vec();
        let digest = Sha256::digest(content);
        file.extend_from_slice(&digest);
        file
    }

    #[test]
    fn a_damaged_short_foreign_or_newer_state_is_refused() {
        let mut out = [0u8; STATE_MAX];
        let len = sample(true).save(&mut out).unwrap();
        let good = out[..len].to_vec();
        for at in 0..len {
            let mut flipped = good.clone();
            flipped[at] ^= 1;
            assert!(Persistent::restore(&flipped).is_none(), "bit at {at}");
        }
        for cut in 0..len {
            assert!(Persistent::restore(&good[..cut]).is_none(), "cut at {cut}");
        }
        // A newer or older version (1, before the proofs, the lockout policy
        // and disableClear), another magic or an unknown enable bit is
        // refused even with a valid digest.
        let enables_at = len - DIGEST - SEED - 1;
        let versions = [(6, 1u8), (7, 3), (7, 1)];
        for (at, value) in versions.into_iter().chain([(0, b'X'), (enables_at, 0x1a)]) {
            let mut other = good[..len - DIGEST].to_vec();
            other[at] = value;
            assert!(Persistent::restore(&resealed(&other)).is_none(), "{at}");
        }
        let mut valid = good[..len - DIGEST].to_vec();
        valid[enables_at] = ALL_ENABLED;
        assert!(Persistent::restore(&resealed(&valid)).is_some());
        // A stored authorization with trailing zeros does not parse.
        let mut state = sample(false);
        state.owner_auth = Auth::EMPTY;
        state.owner_auth.len = 2;
        let len = state.save(&mut out).unwrap();
        assert!(Persistent::restore(&out[..len]).is_none());
    }

    #[test]
    fn authorization_values_compare_without_trailing_zeros() {
        let auth = Auth::new(b"pin\0\0").unwrap();
        assert_eq!(auth.value(), b"pin");
        assert!(auth.matches(b"pin"));
        assert!(auth.matches(b"pin\0"));
        assert!(!auth.matches(b"pi"));
        assert!(!auth.matches(b"pin1"));
        assert!(Auth::EMPTY.matches(&[0; 8]));
        assert!(Auth::new(&[1; 33]).is_none());
        assert!(Auth::new(&[1; 32]).is_some());
    }
}
