//! The lockout hierarchy's commands: SetPrimaryPolicy,
//! DictionaryAttackParameters, DictionaryAttackLockReset, Clear and
//! ClearControl (td-vtpm/DESIGN.md, "Lockout hierarchy").

use crate::object::{ALG_NULL, SHA256};
use crate::state::{Auth, Dictionary};
use crate::{rc, Call, Tpm, DIGEST, EH_ENABLE, ENDORSEMENT, LOCKOUT, NO, OWNER, SH_ENABLE, YES};

/// TPM2_SetPrimaryPolicy for the lockout hierarchy: a SHA-256 digest, or
/// an empty policy with `TPM_ALG_NULL`.
pub(crate) fn set_primary_policy(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let policy = call.params.sized().ok_or(short(1))?;
    let hash = call.params.u16().ok_or(short(2))?;
    call.done(2)?;
    let policy = match (hash, policy.len()) {
        (ALG_NULL, 0) => None,
        (SHA256, DIGEST) => Some(policy.try_into().map_err(|_| rc::parameter(rc::SIZE, 1))?),
        (ALG_NULL | SHA256, _) => return Err(rc::parameter(rc::SIZE, 1)),
        _ => return Err(rc::parameter(rc::HASH, 2)),
    };
    tpm.persistent.lockout_policy = policy;
    tpm.nv_changed = true;
    Ok(())
}

/// TPM2_DictionaryAttackParameters. As the reference implementation
/// after its errata, the failure count is kept.
pub(crate) fn parameters(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let max = call.params.u32().ok_or(short(1))?;
    let recovery = call.params.u32().ok_or(short(2))?;
    let lockout_recovery = call.params.u32().ok_or(short(3))?;
    call.done(3)?;
    let dictionary = &mut tpm.persistent.dictionary;
    dictionary.max = max;
    dictionary.recovery = recovery;
    dictionary.lockout_recovery = lockout_recovery;
    tpm.nv_changed = true;
    Ok(())
}

/// TPM2_DictionaryAttackLockReset: the failure count goes to zero.
pub(crate) fn lock_reset(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    tpm.persistent.dictionary.failed = 0;
    tpm.nv_changed = true;
    Ok(())
}

/// TPM2_Clear: a new storage seed, so every storage key and object it
/// sealed is gone; the owner, endorsement and lockout values and the
/// lockout policy emptied; dictionary-attack protection back at its
/// defaults; the storage and endorsement hierarchies enabled; their
/// loaded objects flushed; new owner and endorsement proofs, so their
/// tickets no longer verify. The endorsement seed is kept.
pub(crate) fn clear(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    if tpm.persistent.disable_clear {
        return Err(rc::DISABLED);
    }
    let state = &mut tpm.persistent;
    call.env.random(&mut state.storage_seed);
    call.env.random(&mut state.owner_proof);
    call.env.random(&mut state.endorsement_proof);
    state.owner_auth = Auth::EMPTY;
    state.endorsement_auth = Auth::EMPTY;
    state.lockout_auth = Auth::EMPTY;
    state.lockout_policy = None;
    state.lockout_disabled = false;
    state.dictionary = Dictionary::DEFAULT;
    tpm.enables |= SH_ENABLE | EH_ENABLE;
    for entry in &mut tpm.objects {
        if entry
            .as_ref()
            .is_some_and(|object| matches!(object.hierarchy, OWNER | ENDORSEMENT))
        {
            *entry = None;
        }
    }
    tpm.nv_changed = true;
    Ok(())
}

/// TPM2_ClearControl: the lockout authorization may only disable Clear;
/// the platform's may also enable it again.
pub(crate) fn clear_control(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let disable = call.params.u8().ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let disable = match disable {
        YES => true,
        NO => false,
        _ => return Err(rc::parameter(rc::VALUE, 1)),
    };
    if !disable && call.first_handle()? == LOCKOUT {
        return Err(rc::AUTH_FAIL);
    }
    tpm.persistent.disable_clear = disable;
    tpm.nv_changed = true;
    Ok(())
}
