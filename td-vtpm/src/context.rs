//! ContextSave and ContextLoad, which the kernel's resource manager swaps
//! every object and session through (td-vtpm/DESIGN.md, "Contexts").

use crate::crypto::{kdfa, mac, Zeroing};
use crate::object::{Object, MARSHALED_MAX, TRANSIENT};
use crate::objects::free_slot;
use crate::session::{self, LOADED};
use crate::wire::Writer;
use crate::{rc, Call, Tpm, DIGEST, ENDORSEMENT, NULL, OWNER, PLATFORM};
use td_primitives::ct;

/// A saved transient object's handle in its context, as Part 2 gives it.
const SAVED_OBJECT: u32 = 0x8000_0000;

/// The cipher key, IV and integrity key of one context: this power
/// cycle's context key and the hierarchy's proof, over the sequence
/// number, the saved handle and the hierarchy. The proof makes Clear void
/// owner and endorsement contexts, as the reference's do. `None` for a
/// value that names no hierarchy.
#[allow(clippy::type_complexity)]
pub(crate) fn keys(
    tpm: &Tpm,
    sequence: u64,
    handle: u32,
    hierarchy: u32,
) -> Option<(Zeroing<16>, Zeroing<16>, Zeroing<DIGEST>)> {
    if !matches!(hierarchy, OWNER | ENDORSEMENT | PLATFORM | NULL) {
        return None;
    }
    let proof = Zeroing(tpm.hierarchy_proof(hierarchy));
    let base = Zeroing(kdfa(&tpm.context_key, b"td-vtpm context", &[&proof.0], &[]));
    let context: [&[u8]; 3] = [
        &sequence.to_be_bytes(),
        &handle.to_be_bytes(),
        &hierarchy.to_be_bytes(),
    ];
    let cipher = Zeroing(kdfa(&base.0, b"CONTEXT", &context, &[]));
    let integrity = Zeroing(kdfa(&base.0, b"INTEGRITY", &context, &[]));
    let (head, tail) = cipher.0.split_at(16);
    let key = Zeroing(head.try_into().ok()?);
    let iv = Zeroing(tail.try_into().ok()?);
    Some((key, iv, integrity))
}

/// An object's context blob: the integrity HMAC, then the marshaled object
/// encrypted, under the keys of `hierarchy`.
pub(crate) fn seal_object(
    tpm: &Tpm,
    sequence: u64,
    hierarchy: u32,
    object: &Object,
    out: &mut Writer<'_>,
) -> Option<()> {
    let mut plain = Zeroing([0u8; MARSHALED_MAX]);
    let mut writer = Writer::new(&mut plain.0);
    object.marshal(&mut writer)?;
    let len = writer.len();
    let (key, iv, integrity) = keys(tpm, sequence, SAVED_OBJECT, hierarchy)?;
    let body = plain.0.get_mut(..len)?;
    td_primitives::aes128_cfb::encrypt(&key.0, &iv.0, body);
    out.u16(u16::try_from(DIGEST + len).ok()?)?;
    out.bytes(&mac(&integrity.0, &[body]))?;
    out.bytes(body)
}

/// TPM2_ContextSave of a loaded object, which stays loaded, or of a loaded
/// session, which is then saved and not loaded. ContextSave takes no
/// TPM2B and so no encrypting session, and a session that encrypts
/// nothing is refused, so no session in its authorization area can be the
/// one saved.
pub(crate) fn save(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    let handle = call.first_handle()?;
    let sequence = tpm.context_sequence;
    tpm.context_sequence = sequence.checked_add(1).ok_or(rc::CONTEXT_GAP)?;
    let fail = rc::FAILURE;
    if let Ok(object) = tpm.object(handle) {
        call.out.bytes(&sequence.to_be_bytes()).ok_or(fail)?;
        call.out.u32(SAVED_OBJECT).ok_or(fail)?;
        call.out.u32(object.hierarchy).ok_or(fail)?;
        return seal_object(tpm, sequence, object.hierarchy, object, call.out).ok_or(fail);
    }
    let (_, _, integrity) = keys(tpm, sequence, handle, NULL).ok_or(fail)?;
    let tag = mac(&integrity.0, &[b"session"]);
    tpm.session_mut(handle)?.saved = Some(sequence);
    call.out.bytes(&sequence.to_be_bytes()).ok_or(fail)?;
    call.out.u32(handle).ok_or(fail)?;
    call.out.u32(NULL).ok_or(fail)?;
    call.out.sized(&tag).ok_or(fail)
}

/// TPM2_ContextLoad: an object's context loads into a free slot under a
/// new handle; a session's makes that saved session loaded again, once.
pub(crate) fn load(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = rc::parameter(rc::INSUFFICIENT, 1);
    let high = call.params.u32().ok_or(short)?;
    let low = call.params.u32().ok_or(short)?;
    let sequence = (u64::from(high) << 32) | u64::from(low);
    let handle = call.params.u32().ok_or(short)?;
    let hierarchy = call.params.u32().ok_or(short)?;
    let blob = call.params.sized().ok_or(short)?;
    call.done(1)?;
    let integrity = rc::parameter(rc::INTEGRITY, 1);
    let (tag, body) = blob.split_at_checked(DIGEST).ok_or(integrity)?;
    if handle == SAVED_OBJECT {
        let (key, iv, integrity_key) = keys(tpm, sequence, handle, hierarchy).ok_or(integrity)?;
        if !ct::eq(&mac(&integrity_key.0, &[body]), tag) {
            return Err(integrity);
        }
        // After the integrity check, as libtpms's ContextLoad orders it.
        if !tpm.hierarchy_enabled(hierarchy) {
            return Err(rc::parameter(rc::HIERARCHY, 1));
        }
        let mut plain = Zeroing([0u8; MARSHALED_MAX]);
        let plain = plain.0.get_mut(..body.len()).ok_or(integrity)?;
        plain.copy_from_slice(body);
        td_primitives::aes128_cfb::decrypt(&key.0, &iv.0, plain);
        let object = Object::unmarshal(plain).ok_or(integrity)?;
        if object.hierarchy != hierarchy {
            return Err(integrity);
        }
        let slot = free_slot(tpm)?;
        *tpm.objects.get_mut(slot).ok_or(rc::FAILURE)? = Some(object);
        call.handle = Some(TRANSIENT + slot as u32);
        return Ok(());
    }
    let slot = session::slot(handle).ok_or(rc::parameter(rc::HANDLE, 1))?;
    // A session's context is the null hierarchy's, as in the reference.
    if hierarchy != NULL {
        return Err(integrity);
    }
    let (_, _, integrity_key) = keys(tpm, sequence, handle, NULL).ok_or(integrity)?;
    if !body.is_empty() || !ct::eq(&mac(&integrity_key.0, &[b"session"]), tag) {
        return Err(integrity);
    }
    let loaded = tpm.loaded_sessions();
    let entry = tpm.sessions.get_mut(slot).and_then(Option::as_mut);
    let session = entry
        .filter(|session| session::handle(session.kind, slot) == handle)
        .filter(|session| session.saved == Some(sequence))
        .ok_or(integrity)?;
    if loaded >= LOADED {
        return Err(rc::SESSION_MEMORY);
    }
    session.saved = None;
    call.handle = Some(handle);
    Ok(())
}
