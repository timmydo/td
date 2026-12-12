//! The session commands: StartAuthSession and the policy assertions td
//! uses (td-vtpm/DESIGN.md, "Sessions").

use crate::crypto::{agree, coordinate, kdfa, kdfe, Zeroing};
use crate::object::{Kind as ObjectKind, Secret, DECRYPT, SHA256};
use crate::pcr::SELECT;
use crate::session::{self, Kind, Session, LOADED, TYPE_HMAC, TYPE_POLICY, TYPE_TRIAL};
use crate::wire::Reader;
use crate::{rc, Call, Tpm, DIGEST, NULL, PCRS};
use td_primitives::ct;
use td_primitives::sha::Digest;

const ALG_NULL: u16 = 0x0010;
const ALG_AES: u16 = 0x0006;
const ALG_CFB: u16 = 0x0043;
const CC_POLICY_PCR: u32 = 0x17f;
const CC_POLICY_AUTH_VALUE: u32 = 0x16b;
const CC_POLICY_COMMAND_CODE: u32 = 0x16c;

/// TPM2_StartAuthSession, unbound, unsalted or salted by ECDH to a loaded
/// decryption key: sessionKey = KDFa(salt, "ATH", nonceTPM, nonceCaller).
pub(crate) fn start_auth_session(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let nonce_caller = call.params.sized().ok_or(short(1))?;
    let encrypted_salt = call.params.sized().ok_or(short(2))?;
    let kind = match call.params.u8().ok_or(short(3))? {
        TYPE_HMAC => Kind::Hmac,
        TYPE_POLICY => Kind::Policy,
        TYPE_TRIAL => Kind::Trial,
        _ => return Err(rc::parameter(rc::VALUE, 3)),
    };
    let symmetric = match call.params.u16().ok_or(short(4))? {
        ALG_NULL => false,
        ALG_AES => {
            let bits = call.params.u16().ok_or(short(4))?;
            let mode = call.params.u16().ok_or(short(4))?;
            if bits != 128 || mode != ALG_CFB {
                return Err(rc::parameter(rc::SYMMETRIC, 4));
            }
            true
        }
        _ => return Err(rc::parameter(rc::SYMMETRIC, 4)),
    };
    if call.params.u16().ok_or(short(5))? != SHA256 {
        return Err(rc::parameter(rc::HASH, 5));
    }
    call.done(5)?;
    if !(16..=DIGEST).contains(&nonce_caller.len()) {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let slot = tpm
        .sessions
        .iter()
        .position(Option::is_none)
        .filter(|_| tpm.loaded_sessions() < LOADED)
        .ok_or(rc::SESSION_MEMORY)?;
    let mut nonce_tpm = [0u8; DIGEST];
    call.env.random(&mut nonce_tpm);
    let key_handle = call.first_handle()?;
    let mut key = Zeroing([0u8; DIGEST]);
    let key_len = if key_handle == NULL {
        if !encrypted_salt.is_empty() {
            return Err(rc::parameter(rc::VALUE, 2));
        }
        0
    } else {
        let salt = Zeroing(salt(tpm, key_handle, encrypted_salt)?);
        key.0 = kdfa(&salt.0, b"ATH", &[&nonce_tpm], &[nonce_caller]);
        DIGEST
    };
    call.out.sized(&nonce_tpm).ok_or(rc::FAILURE)?;
    let entry = tpm.sessions.get_mut(slot).ok_or(rc::FAILURE)?;
    *entry = Some(Session {
        kind,
        key: key.0,
        key_len,
        nonce_tpm,
        symmetric,
        policy: [0; DIGEST],
        auth_value: false,
        command_code: None,
        pcr_counter: None,
        saved: None,
    });
    call.handle = Some(session::handle(kind, slot));
    Ok(())
}

/// The salt an ECC key recovers from the caller's ephemeral point:
/// KDFe(Z, "SECRET", ephemeral x, key x).
fn salt(tpm: &Tpm, key_handle: u32, encrypted: &[u8]) -> Result<[u8; DIGEST], u32> {
    let key = tpm.object(key_handle)?;
    let (Secret::Ecc(scalar), Some((key_x, _))) = (&key.secret, key.point) else {
        return Err(rc::handle(rc::KEY, 1));
    };
    if key.kind != ObjectKind::Ecc || key.attributes & DECRYPT == 0 {
        return Err(rc::handle(rc::KEY, 1));
    }
    let point = rc::parameter(rc::ECC_POINT, 2);
    let mut input = Reader::new(encrypted);
    let x_raw = input.sized().ok_or(point)?;
    let y_raw = input.sized().ok_or(point)?;
    if !input.is_empty() {
        return Err(point);
    }
    let x = coordinate(x_raw).ok_or(point)?;
    let y = coordinate(y_raw).ok_or(point)?;
    let z = Zeroing(agree(scalar, &x, &y).ok_or(point)?);
    let salt = kdfe(&z.0, b"SECRET", x_raw, &key_x);
    Ok(salt)
}

/// TPM2_PolicyPCR: in a policy session the PCRs must read as `pcrDigest`
/// says, if it says anything, and the update counter is recorded; a trial
/// session takes the digest as given.
pub(crate) fn policy_pcr(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let handle = call.first_handle()?;
    let short = |n| rc::parameter(rc::INSUFFICIENT, n);
    let wanted = call.params.sized().ok_or(short(1))?;
    let selection = call.params.rest();
    let mut values = [0usize; PCRS];
    let mut count = 0;
    let found = call.params.u32().ok_or(short(2))?;
    if found > 1 {
        return Err(rc::parameter(rc::SIZE, 2));
    }
    for _ in 0..found {
        if call.params.u16().ok_or(short(2))? != SHA256 {
            return Err(rc::parameter(rc::HASH, 2));
        }
        let size = call.params.u8().ok_or(short(2))?;
        if !(SELECT..=SELECT + 1).contains(&size) {
            return Err(rc::parameter(rc::VALUE, 2));
        }
        let bits = call.params.take(usize::from(size)).ok_or(short(2))?;
        for (at, byte) in bits.iter().enumerate() {
            for bit in 0..8 {
                let index = at * 8 + bit;
                if byte & (1 << bit) != 0 {
                    let slot = values.get_mut(count).ok_or(rc::parameter(rc::VALUE, 2))?;
                    if index >= PCRS {
                        return Err(rc::parameter(rc::VALUE, 2));
                    }
                    *slot = index;
                    count += 1;
                }
            }
        }
    }
    call.done(2)?;
    let selection = selection
        .get(..selection.len() - call.params.rest().len())
        .ok_or(rc::FAILURE)?;
    let mut hash = td_primitives::sha::Sha256::new();
    for index in values.iter().take(count) {
        hash.update(tpm.bank.values.get(*index).ok_or(rc::FAILURE)?);
    }
    let current: [u8; DIGEST] = hash.finalize();
    if !matches!(wanted.len(), 0 | DIGEST) {
        return Err(rc::parameter(rc::SIZE, 1));
    }
    let counter = tpm.bank.update_counter;
    let session = tpm.session_mut(handle)?;
    let pcr_digest = if session.kind == Kind::Policy {
        // An earlier PolicyPCR's values must still hold.
        if session.pcr_counter.is_some_and(|seen| seen != counter) {
            return Err(rc::PCR_CHANGED);
        }
        if !wanted.is_empty() && !ct::eq(wanted, &current) {
            return Err(rc::parameter(rc::VALUE, 1));
        }
        session.pcr_counter = Some(counter);
        current
    } else if wanted.is_empty() {
        current
    } else {
        wanted.try_into().map_err(|_| rc::parameter(rc::SIZE, 1))?
    };
    session.assert_digest(&[&CC_POLICY_PCR.to_be_bytes(), selection, &pcr_digest]);
    Ok(())
}

/// TPM2_PolicyAuthValue: the entity's authValue then keys the session.
pub(crate) fn policy_auth_value(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    let session = tpm.session_mut(call.first_handle()?)?;
    session.assert_digest(&[&CC_POLICY_AUTH_VALUE.to_be_bytes()]);
    session.auth_value = true;
    Ok(())
}

/// TPM2_PolicyCommandCode: the session authorizes only that command.
pub(crate) fn policy_command_code(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let code = call
        .params
        .u32()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let session = tpm.session_mut(call.first_handle()?)?;
    if session.command_code.is_some_and(|set| set != code) {
        return Err(rc::parameter(rc::VALUE, 1));
    }
    session.command_code = Some(code);
    session.assert_digest(&[&CC_POLICY_COMMAND_CODE.to_be_bytes(), &code.to_be_bytes()]);
    Ok(())
}

/// TPM2_PolicyGetDigest.
pub(crate) fn policy_get_digest(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    let policy = tpm.session(call.first_handle()?)?.policy;
    call.out.sized(&policy).ok_or(rc::FAILURE)
}
