//! The object commands: CreatePrimary, Create, Load, Unseal,
//! LoadExternal, VerifySignature, Sign and FlushContext
//! (td-vtpm/DESIGN.md, "Objects" and "Signatures").

use crate::crypto::{self, derive_scalar, digest, kdfa, public_point, Zeroing};
use crate::object::{
    self, creation, parse_public, sealed, with_unique, Creator, Kind, Object, Secret, ALG_ECDSA,
    ALG_NULL, OUTSIDE_MAX, PUBLIC_MAX, SEALED_MAX, SENSITIVE_DATA_ORIGIN, SHA256, SIGN, TRANSIENT,
};
use crate::state::Auth;
use crate::wire::Reader;
use crate::{rc, session, Call, Tpm, DIGEST, ENDORSEMENT, NULL, OWNER, PLATFORM};
use td_primitives::ct;

/// TPM_ST_VERIFIED, a verification ticket's tag.
const ST_VERIFIED: u16 = 0x8022;
/// TPMT_TK_HASHCHECK's tag.
const ST_HASHCHECK: u16 = 0x8024;

/// TPM2B_SENSITIVE_CREATE: the authorization and the data.
fn sensitive_create(bytes: &[u8]) -> Result<(Auth, &[u8]), u32> {
    let size = rc::parameter(rc::SIZE, 1);
    let mut input = Reader::new(bytes);
    let auth = input.sized().ok_or(size)?;
    let data = input.sized().ok_or(size)?;
    if !input.is_empty() {
        return Err(size);
    }
    Ok((Auth::new(auth).ok_or(size)?, data))
}

/// The empty TPML_PCR_SELECTION of creationPCR: creation data records no
/// PCRs here.
fn no_creation_pcrs(call: &mut Call<'_, '_>, n: usize) -> Result<(), u32> {
    let count = call
        .params
        .u32()
        .ok_or(rc::parameter(rc::INSUFFICIENT, n))?;
    if count != 0 {
        return Err(rc::parameter(rc::VALUE, n));
    }
    call.done(n)
}

pub(crate) fn free_slot(tpm: &Tpm) -> Result<usize, u32> {
    tpm.objects
        .iter()
        .position(Option::is_none)
        .ok_or(rc::OBJECT_MEMORY)
}

/// TPM2_CreatePrimary: a P-256 key derived from the hierarchy's seed and
/// the template, so the same template gives the same key and Name until
/// the seed changes.
pub(crate) fn create_primary(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let hierarchy = call.first_handle()?;
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let sensitive = call.params.sized().ok_or(short(1))?;
    let public = call.params.sized().ok_or(short(2))?;
    let outside = call.params.sized().ok_or(short(3))?;
    if outside.len() > OUTSIDE_MAX {
        return Err(rc::parameter(rc::SIZE, 3));
    }
    no_creation_pcrs(call, 4)?;
    let (auth, data) = sensitive_create(sensitive)?;
    let parsed = parse_public(public).map_err(|code| rc::parameter(code, 2))?;
    if parsed.kind != Kind::Ecc {
        return Err(rc::parameter(rc::TYPE, 2));
    }
    if !data.is_empty() || parsed.attributes & SENSITIVE_DATA_ORIGIN == 0 {
        return Err(rc::parameter(rc::ATTRIBUTES, 2));
    }
    let slot = free_slot(tpm)?;
    let seed = tpm.hierarchy_seed(hierarchy);
    // The sensitive area as the object keeps it, its authValue trimmed:
    // trailing zeros name the same authorization, so the same key.
    let value = auth.value();
    let length = u16::try_from(value.len()).map_err(|_| rc::parameter(rc::SIZE, 1))?;
    let context = digest(&[public, &length.to_be_bytes(), value, &[0, 0]]);
    let scalar = derive_scalar(seed, b"td-vtpm primary", &context).ok_or(rc::FAILURE)?;
    let (x, y) = public_point(&scalar.0).ok_or(rc::FAILURE)?;
    let protection = Zeroing(kdfa(seed, b"td-vtpm storage", &[&context], &[]));
    let hierarchy_proof = tpm.hierarchy_proof(hierarchy);
    let mut full = [0u8; PUBLIC_MAX];
    let len = with_unique(public, parsed.unique_at, &[&x, &y], &mut full).ok_or(rc::FAILURE)?;
    let parent = hierarchy.to_be_bytes();
    let made = Object::new(
        hierarchy,
        full.get(..len).ok_or(rc::FAILURE)?,
        &parent,
        auth,
        Secret::Ecc(scalar.0),
        protection.0,
    );
    let object = made.map_err(|code| rc::parameter(code, 2))?;
    let fail = rc::FAILURE;
    call.out.sized(object.public()).ok_or(fail)?;
    let creator = Creator {
        name: &parent,
        qualified: &parent,
        hierarchy,
        proof: hierarchy_proof,
    };
    creation(call.out, call.locality, &creator, &object.name, outside).ok_or(fail)?;
    call.out.sized(&object.name).ok_or(fail)?;
    *tpm.objects.get_mut(slot).ok_or(fail)? = Some(object);
    call.handle = Some(TRANSIENT + slot as u32);
    Ok(())
}

/// TPM2_Create of sealed data under a storage parent. The private area is
/// returned wrapped under the parent's seed; nothing is loaded.
pub(crate) fn create(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let sensitive = call.params.sized().ok_or(short(1))?;
    let public = call.params.sized().ok_or(short(2))?;
    let outside = call.params.sized().ok_or(short(3))?;
    if outside.len() > OUTSIDE_MAX {
        return Err(rc::parameter(rc::SIZE, 3));
    }
    no_creation_pcrs(call, 4)?;
    let parent = tpm.object(call.first_handle()?)?;
    if !parent.is_parent() {
        return Err(rc::handle(rc::TYPE, 1));
    }
    let (auth, data) = sensitive_create(sensitive)?;
    let parsed = parse_public(public).map_err(|code| rc::parameter(code, 2))?;
    if parsed.kind != Kind::KeyedHash {
        return Err(rc::parameter(rc::TYPE, 2));
    }
    if parsed.attributes & SENSITIVE_DATA_ORIGIN != 0 {
        return Err(rc::parameter(rc::ATTRIBUTES, 2));
    }
    if data.is_empty() || data.len() > SEALED_MAX {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let mut seed = Zeroing([0u8; DIGEST]);
    call.env.random(&mut seed.0);
    let unique = digest(&[&seed.0, data]);
    let mut full = [0u8; PUBLIC_MAX];
    let len = with_unique(public, parsed.unique_at, &[&unique], &mut full).ok_or(rc::FAILURE)?;
    let secret = sealed(data).ok_or(rc::parameter(rc::SIZE, 1))?;
    let child = Object::new(
        parent.hierarchy,
        full.get(..len).ok_or(rc::FAILURE)?,
        &parent.qualified,
        auth,
        secret,
        seed.0,
    )
    .map_err(|code| rc::parameter(code, 2))?;
    let fail = rc::FAILURE;
    let size_at = call.out.len();
    call.out.u16(0).ok_or(fail)?;
    object::wrap(&parent.seed, &child.name, &child, call.out).ok_or(fail)?;
    let size = u16::try_from(call.out.len() - size_at - 2).map_err(|_| fail)?;
    call.out.put_u16(size_at, size).ok_or(fail)?;
    call.out.sized(child.public()).ok_or(fail)?;
    let creator = Creator {
        name: &parent.name,
        qualified: &parent.qualified,
        hierarchy: parent.hierarchy,
        proof: tpm.hierarchy_proof(parent.hierarchy),
    };
    creation(call.out, call.locality, &creator, &child.name, outside).ok_or(fail)
}

/// TPM2_Load of a sealed object's private and public areas under its
/// parent. A private area another parent wrapped, or one changed, fails
/// its integrity check.
pub(crate) fn load(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let private = call.params.sized().ok_or(short(1))?;
    let public = call.params.sized().ok_or(short(2))?;
    call.done(2)?;
    let parent = tpm.object(call.first_handle()?)?;
    if !parent.is_parent() {
        return Err(rc::handle(rc::TYPE, 1));
    }
    let parsed = parse_public(public).map_err(|code| rc::parameter(code, 2))?;
    if parsed.kind != Kind::KeyedHash {
        return Err(rc::parameter(rc::TYPE, 2));
    }
    let integrity = rc::parameter(rc::INTEGRITY, 1);
    let name = object::name(public);
    let (auth, seed, secret) = object::unwrap(&parent.seed, &name, private).ok_or(integrity)?;
    let seed = Zeroing(seed);
    let Secret::Sealed { data, len } = &secret else {
        return Err(integrity);
    };
    let unique = digest(&[&seed.0, data.get(..*len).ok_or(integrity)?]);
    // The public area's unique binds the sensitive data it was made with.
    let mut input = Reader::new(public.get(parsed.unique_at..).ok_or(integrity)?);
    if input.sized().is_none_or(|bound| !ct::eq(bound, &unique)) {
        return Err(integrity);
    }
    let slot = free_slot(tpm)?;
    let object = Object::new(
        parent.hierarchy,
        public,
        &parent.qualified,
        auth,
        secret,
        seed.0,
    )
    .map_err(|code| rc::parameter(code, 2));
    let object = object?;
    call.out.sized(&object.name).ok_or(rc::FAILURE)?;
    *tpm.objects.get_mut(slot).ok_or(rc::FAILURE)? = Some(object);
    call.handle = Some(TRANSIENT + slot as u32);
    Ok(())
}

/// TPM2_Unseal: a sealed object's data, once its authorization passed.
pub(crate) fn unseal(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    let object = tpm.object(call.first_handle()?)?;
    let Secret::Sealed { data, len } = &object.secret else {
        return Err(rc::handle(rc::TYPE, 1));
    };
    call.out
        .sized(data.get(..*len).ok_or(rc::FAILURE)?)
        .ok_or(rc::FAILURE)
}

/// TPM2_LoadExternal of a P-256 signing key's public area alone, into the
/// null hierarchy, to verify signatures.
pub(crate) fn load_external(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let private = call.params.sized().ok_or(short(1))?;
    let public = call.params.sized().ok_or(short(2))?;
    let hierarchy = call.params.u32().ok_or(short(3))?;
    call.done(3)?;
    if !private.is_empty() {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    if hierarchy != NULL {
        return Err(rc::parameter(rc::HIERARCHY, 3));
    }
    let parsed = parse_public(public).map_err(|code| rc::parameter(code, 2))?;
    let Some((x, y)) = parsed.point.filter(|_| parsed.kind == Kind::Ecc) else {
        return Err(rc::parameter(rc::KEY, 2));
    };
    if parsed.attributes & SIGN == 0 {
        return Err(rc::parameter(rc::KEY, 2));
    }
    // A point off the curve is refused here, as libtpms's
    // CryptValidateKeys does, not at its first use.
    if td_primitives::ec::p256::uncompressed(&crypto::uncompressed(&x, &y)).is_err() {
        return Err(rc::parameter(rc::ECC_POINT, 2));
    }
    let slot = free_slot(tpm)?;
    let object = Object::new(
        NULL,
        public,
        &NULL.to_be_bytes(),
        Auth::EMPTY,
        Secret::None,
        [0; DIGEST],
    )
    .map_err(|code| rc::parameter(code, 2))?;
    call.out.sized(&object.name).ok_or(rc::FAILURE)?;
    *tpm.objects.get_mut(slot).ok_or(rc::FAILURE)? = Some(object);
    call.handle = Some(TRANSIENT + slot as u32);
    Ok(())
}

/// The signing key a handle names, and its point.
fn signer(tpm: &Tpm, handle: u32) -> Result<(&Object, [u8; DIGEST], [u8; DIGEST]), u32> {
    let key = tpm.object(handle)?;
    match key.point {
        Some((x, y)) if key.kind == Kind::Ecc && key.attributes & SIGN != 0 => Ok((key, x, y)),
        _ => Err(rc::handle(rc::KEY, 1)),
    }
}

/// TPMT_SIGNATURE's ECDSA with SHA-256, its algorithm checked; the two
/// integers.
fn ecdsa_signature<'a>(call: &mut Call<'a, '_>, n: usize) -> Result<(&'a [u8], &'a [u8]), u32> {
    let short = rc::parameter(rc::INSUFFICIENT, n);
    if call.params.u16().ok_or(short)? != ALG_ECDSA {
        return Err(rc::parameter(rc::SCHEME, n));
    }
    if call.params.u16().ok_or(short)? != SHA256 {
        return Err(rc::parameter(rc::HASH, n));
    }
    let r = call.params.sized().ok_or(short)?;
    let s = call.params.sized().ok_or(short)?;
    Ok((r, s))
}

/// TPM2_VerifySignature: ECDSA with SHA-256 by a loaded signing key. The
/// ticket of a null-hierarchy key carries no digest, as Part 3 says.
pub(crate) fn verify_signature(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let digest = call
        .params
        .sized()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    let (r, s) = ecdsa_signature(call, 2)?;
    call.done(2)?;
    let handle = call.first_handle()?;
    // A key that does not sign is refused for its attributes, as
    // libtpms's VerifySignature does.
    if tpm.object(handle)?.attributes & SIGN == 0 {
        return Err(rc::handle(rc::ATTRIBUTES, 1));
    }
    let (key, x, y) = signer(tpm, handle)?;
    if digest.len() != DIGEST {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    if !crypto::verify(&x, &y, digest, r, s) {
        return Err(rc::parameter(rc::SIGNATURE, 2));
    }
    let fail = rc::FAILURE;
    call.out.u16(ST_VERIFIED).ok_or(fail)?;
    call.out.u32(key.hierarchy).ok_or(fail)?;
    if key.hierarchy == NULL {
        return call.out.sized(&[]).ok_or(fail);
    }
    let ticket = crypto::mac(
        &tpm.hierarchy_proof(key.hierarchy),
        &[&ST_VERIFIED.to_be_bytes(), digest, &key.name],
    );
    call.out.sized(&ticket).ok_or(fail)
}

/// TPM2_Sign: ECDSA with SHA-256 by an unrestricted signing key, over the
/// digest the caller sends. An unrestricted key needs no hash-check
/// ticket, but one that carries a digest must verify, as in libtpms; no
/// command here issues one, so only a ticket the proof keyed passes.
pub(crate) fn sign(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let digest = call.params.sized().ok_or(short(1))?;
    let scheme = call.params.u16().ok_or(short(2))?;
    let named = match scheme {
        ALG_NULL => false,
        ALG_ECDSA => {
            if call.params.u16().ok_or(short(2))? != SHA256 {
                return Err(rc::parameter(rc::HASH, 2));
            }
            true
        }
        _ => return Err(rc::parameter(rc::SCHEME, 2)),
    };
    if call.params.u16().ok_or(short(3))? != ST_HASHCHECK {
        return Err(rc::parameter(rc::TAG, 3));
    }
    let ticket_hierarchy = call.params.u32().ok_or(short(3))?;
    let ticket = call.params.sized().ok_or(short(3))?;
    call.done(3)?;
    if !matches!(ticket_hierarchy, OWNER | ENDORSEMENT | PLATFORM | NULL) {
        return Err(rc::parameter(rc::VALUE, 3));
    }
    let (key, _, _) = signer(tpm, call.first_handle()?)?;
    let Secret::Ecc(scalar) = &key.secret else {
        return Err(rc::handle(rc::KEY, 1));
    };
    if !named && !key.ecdsa {
        return Err(rc::parameter(rc::SCHEME, 2));
    }
    if !ticket.is_empty() {
        let expected = crypto::mac(
            &tpm.hierarchy_proof(ticket_hierarchy),
            &[&ST_HASHCHECK.to_be_bytes(), digest],
        );
        if !ct::eq(&expected, ticket) {
            return Err(rc::parameter(rc::TICKET, 3));
        }
    }
    let digest: [u8; DIGEST] = digest.try_into().map_err(|_| rc::parameter(rc::SIZE, 1))?;
    let (r, s) = crypto::sign(scalar, &digest).ok_or(rc::FAILURE)?;
    let fail = rc::FAILURE;
    call.out.u16(ALG_ECDSA).ok_or(fail)?;
    call.out.u16(SHA256).ok_or(fail)?;
    call.out.sized(&r).ok_or(fail)?;
    call.out.sized(&s).ok_or(fail)
}

/// TPM2_FlushContext: a loaded object, or a session loaded or saved.
pub(crate) fn flush_context(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let handle = call
        .params
        .u32()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let gone = rc::parameter(rc::HANDLE, 1);
    if let Some(slot) = handle.checked_sub(TRANSIENT) {
        let entry = tpm.objects.get_mut(slot as usize).ok_or(gone)?;
        return entry.take().map(|_| ()).ok_or(gone);
    }
    let slot = session::slot(handle).ok_or(gone)?;
    let entry = tpm.sessions.get_mut(slot).ok_or(gone)?;
    match entry {
        Some(session) if session::handle(session.kind, slot) == handle => {
            *entry = None;
            Ok(())
        }
        _ => Err(gone),
    }
}
