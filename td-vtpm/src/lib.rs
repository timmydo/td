//! td's own TPM 2.0 (td-vtpm/DESIGN.md).

mod capability;
#[cfg(test)]
#[path = "tests/client.rs"]
mod client;
mod context;
#[cfg(test)]
#[path = "tests/contexts.rs"]
mod contexts;
mod crypto;
#[cfg(test)]
#[path = "tests/execute.rs"]
mod execute;
mod hierarchy;
pub mod host;
#[cfg(test)]
#[path = "tests/lockout.rs"]
mod lockout;
mod object;
mod objects;
mod pcr;
mod rc;
mod session;
mod sessions;
#[cfg(test)]
#[path = "tests/signatures.rs"]
mod signatures;
mod state;
#[cfg(test)]
#[path = "tests/vectors.rs"]
mod vectors;
mod wire;

use crypto::SessionValue;
use object::{Object, NAME_LEN, OBJECTS, TRANSIENT, USER_WITH_AUTH};
use session::{Kind as SessionKind, Session, SESSIONS};
pub use state::STATE_MAX;
use state::{Auth, Dictionary, Persistent, Saved, SEED};
use td_primitives::ct;
use wire::{Reader, Writer};

/// The longest command and response.
pub const COMMAND_MAX: usize = 4096;
pub const RESPONSE_MAX: usize = 4096;

pub(crate) const DIGEST: usize = 32;
pub(crate) const PCRS: usize = 24;
/// PCRs 0 to 15 survive a TPM Resume.
pub(crate) const PCRS_KEPT: usize = 16;

const NO_SESSIONS: u16 = 0x8001;
const SESSIONS_TAG: u16 = 0x8002;
/// Sessions one command may carry.
const AUTHS_MAX: usize = 3;
/// Handles one command may carry.
const HANDLES_MAX: usize = 2;

pub(crate) const OWNER: u32 = 0x4000_0001;
pub(crate) const NULL: u32 = 0x4000_0007;
pub(crate) const PASSWORD: u32 = 0x4000_0009;
pub(crate) const LOCKOUT: u32 = 0x4000_000a;
pub(crate) const ENDORSEMENT: u32 = 0x4000_000b;
pub(crate) const PLATFORM: u32 = 0x4000_000c;
pub(crate) const PLATFORM_NV: u32 = 0x4000_000d;

// TPMA_STARTUP_CLEAR's enables.
const PH_ENABLE: u8 = 1 << 0;
const SH_ENABLE: u8 = 1 << 1;
const EH_ENABLE: u8 = 1 << 2;
const PH_ENABLE_NV: u8 = 1 << 3;
pub(crate) const ALL_ENABLED: u8 = PH_ENABLE | SH_ENABLE | EH_ENABLE | PH_ENABLE_NV;

const SU_CLEAR: u16 = 0;
const SU_STATE: u16 = 1;
const YES: u8 = 1;
const NO: u8 = 0;

// TPMA_SESSION.
const CONTINUE_SESSION: u8 = 0x01;
const DECRYPT: u8 = 0x20;
const ENCRYPT: u8 = 0x40;
/// The reserved bits and audit, auditExclusive and auditReset: td-vtpm
/// keeps no audit digest, so it refuses a session that asks for one.
const SESSION_UNSUPPORTED: u8 = 0x18 | 0x80 | 0x02 | 0x04;

/// What the TPM takes from its host.
pub trait Environment {
    /// Fill `out` with random bytes.
    fn random(&mut self, out: &mut [u8]);
    /// A monotonic clock in milliseconds.
    fn milliseconds(&mut self) -> u64;
}

/// A refused state file. It says nothing of why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

impl core::fmt::Display for Refused {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("refused TPM state")
    }
}

impl std::error::Error for Refused {}

pub struct Tpm {
    pub(crate) persistent: Persistent,
    running: bool,
    /// A command ran after `Shutdown`, so the shutdown no longer holds.
    shut_down: bool,
    pub(crate) bank: pcr::Bank,
    platform_auth: Auth,
    pub(crate) enables: u8,
    pub(crate) null_seed: [u8; SEED],
    /// When the lockout authorization's recovery timer started.
    lockout_since: u64,
    /// When the dictionary-attack counter last healed by one.
    heal_since: u64,
    /// Whether the power cycle before this one ended in `Shutdown`, as
    /// TPMA_STARTUP_CLEAR's `orderly` reports it.
    pub(crate) previous_orderly: bool,
    nv_changed: bool,
    pub(crate) objects: [Option<Object>; OBJECTS],
    pub(crate) sessions: [Option<Session>; SESSIONS],
    /// Keys this power cycle's saved contexts; `Startup` draws it anew.
    pub(crate) context_key: [u8; DIGEST],
    pub(crate) context_sequence: u64,
}

impl Tpm {
    /// A new TPM: fresh seeds, empty authorizations, default parameters.
    pub fn manufacture(env: &mut dyn Environment) -> Self {
        let mut seeds = [[0; SEED]; 5];
        for seed in &mut seeds {
            env.random(seed);
        }
        let [endorsement_seed, storage_seed, platform_seed, owner_proof, endorsement_proof] = seeds;
        Self::from_persistent(Persistent {
            endorsement_seed,
            storage_seed,
            platform_seed,
            owner_proof,
            endorsement_proof,
            owner_auth: Auth::EMPTY,
            endorsement_auth: Auth::EMPTY,
            lockout_auth: Auth::EMPTY,
            dictionary: Dictionary::DEFAULT,
            lockout_disabled: false,
            orderly: true,
            da_used: false,
            lockout_policy: None,
            disable_clear: false,
            saved: None,
        })
    }

    /// Rebuilds a powered-off TPM from what `save` wrote.
    pub fn restore(state: &[u8]) -> Result<Self, Refused> {
        Persistent::restore(state)
            .map(Self::from_persistent)
            .ok_or(Refused)
    }

    fn from_persistent(persistent: Persistent) -> Self {
        Self {
            previous_orderly: persistent.orderly,
            persistent,
            running: false,
            shut_down: false,
            bank: pcr::Bank::reset(),
            platform_auth: Auth::EMPTY,
            enables: ALL_ENABLED,
            null_seed: [0; SEED],
            lockout_since: 0,
            heal_since: 0,
            nv_changed: true,
            objects: [None, None, None],
            sessions: Default::default(),
            context_key: [0; DIGEST],
            context_sequence: 0,
        }
    }

    /// The platform's `_TPM_Init`: a power cycle in place, for a caller
    /// that keeps one `Tpm` across reboots. The volatile state goes, the
    /// non-volatile state stays, and the next command must be `Startup`.
    pub fn reset(&mut self) {
        self.running = false;
        self.shut_down = false;
        self.bank = pcr::Bank::reset();
        self.platform_auth = Auth::EMPTY;
        self.enables = ALL_ENABLED;
        ct::zero(&mut self.null_seed);
        self.lockout_since = 0;
        self.heal_since = 0;
        self.previous_orderly = self.persistent.orderly;
        self.objects = [None, None, None];
        self.sessions = Default::default();
        ct::zero(&mut self.context_key);
    }

    /// Writes the non-volatile state and returns its length.
    pub fn save(&mut self, out: &mut [u8; STATE_MAX]) -> Result<usize, Refused> {
        let len = self.persistent.save(out).ok_or(Refused)?;
        self.nv_changed = false;
        Ok(len)
    }

    /// Whether the non-volatile state changed since the last `save`.
    pub fn nv_changed(&self) -> bool {
        self.nv_changed
    }

    /// Runs one command. A malformed or unsupported command gets a TPM
    /// error response; the length written is returned either way.
    pub fn execute(
        &mut self,
        env: &mut dyn Environment,
        locality: u8,
        command: &[u8],
        response: &mut [u8; RESPONSE_MAX],
    ) -> usize {
        match self.run(env, locality, command, response) {
            Ok(len) => len,
            Err(code) => {
                let mut out = Writer::new(response);
                let written = out.u16(NO_SESSIONS).and_then(|()| out.u32(10));
                let written = written.and_then(|()| out.u32(code));
                written.map_or(0, |()| out.len())
            }
        }
    }

    fn run(
        &mut self,
        env: &mut dyn Environment,
        locality: u8,
        command: &[u8],
        response: &mut [u8; RESPONSE_MAX],
    ) -> Result<usize, u32> {
        let mut input = Reader::new(command);
        let header = (input.u16(), input.u32(), input.u32());
        let (Some(tag), Some(size), Some(code)) = header else {
            return Err(rc::COMMAND_SIZE);
        };
        if tag != NO_SESSIONS && tag != SESSIONS_TAG {
            return Err(rc::BAD_TAG);
        }
        if size as usize != command.len() || command.len() > COMMAND_MAX {
            return Err(rc::COMMAND_SIZE);
        }
        let spec = COMMANDS
            .iter()
            .find(|spec| spec.code == code)
            .ok_or(rc::COMMAND_CODE)?;
        if locality > 4 {
            return Err(rc::LOCALITY);
        }
        if self.running == (code == STARTUP) {
            return Err(rc::INITIALIZE);
        }
        let mut handles = [0u32; HANDLES_MAX];
        for (n, kind) in spec.handles.iter().enumerate() {
            let handle = input.u32().ok_or(rc::handle(rc::INSUFFICIENT, n + 1))?;
            self.check_handle(*kind, handle, n + 1)?;
            *handles.get_mut(n).ok_or(rc::FAILURE)? = handle;
        }
        let handles = handles.get(..spec.handles.len()).ok_or(rc::FAILURE)?;
        let mut auths = [Auth0::default(); AUTHS_MAX];
        let mut auth_count = 0;
        if tag == SESSIONS_TAG {
            let area_len = input.u32().ok_or(rc::AUTHSIZE)? as usize;
            let mut area = Reader::new(input.take(area_len).ok_or(rc::AUTHSIZE)?);
            while !area.is_empty() {
                let auth = auths.get_mut(auth_count).ok_or(rc::AUTHSIZE)?;
                *auth = Auth0::read(&mut area).ok_or(rc::AUTHSIZE)?;
                auth_count += 1;
            }
            if auth_count == 0 {
                return Err(rc::AUTHSIZE);
            }
        }
        let auths = auths.get(..auth_count).ok_or(rc::FAILURE)?;
        if auths.len() < spec.authorized {
            return Err(rc::AUTH_MISSING);
        }
        let parameters = input.take(input.remaining()).ok_or(rc::FAILURE)?;
        self.check_sessions(spec, auths)?;
        if self.running {
            self.heal(env.milliseconds());
        }

        let cp_hash = self.cp_hash(code, handles, parameters);
        // The first session's HMAC also covers the nonceTPM of a decrypt
        // session and of an encrypt session other than itself (Part 1,
        // "HMAC Computation").
        let crypting = |bit| auths.iter().position(|auth| auth.attributes & bit != 0);
        let (decrypt_at, encrypt_at) = (crypting(DECRYPT), crypting(ENCRYPT));
        let mut extra = [[0u8; DIGEST]; 2];
        let mut extra_len = [0; 2];
        let others = [decrypt_at, encrypt_at.filter(|at| Some(*at) != decrypt_at)];
        for ((at, nonce), len) in others.iter().zip(&mut extra).zip(&mut extra_len) {
            if let Some(auth) = at.filter(|at| *at != 0).and_then(|at| auths.get(at)) {
                *nonce = self.session(auth.handle)?.nonce_tpm;
                *len = DIGEST;
            }
        }
        let [decrypt_nonce, encrypt_nonce] = &extra;
        let [decrypt_len, encrypt_len] = extra_len;
        let first_extra: [&[u8]; 2] = [
            decrypt_nonce.get(..decrypt_len).unwrap_or_default(),
            encrypt_nonce.get(..encrypt_len).unwrap_or_default(),
        ];
        for (n, auth) in auths.iter().enumerate() {
            let extra = if n == 0 { first_extra } else { [&[][..], &[]] };
            match handles.get(n).filter(|_| n < spec.authorized) {
                Some(handle) => self.authorize(env, code, *handle, auth, &cp_hash, extra, n + 1)?,
                None => self.check_unbound(auth, &cp_hash, n + 1)?,
            }
        }
        if self.shut_down && code != SHUTDOWN {
            // Anything run after Shutdown means the TPM did not stop there.
            self.persistent.orderly = false;
            self.persistent.saved = None;
            self.shut_down = false;
            self.nv_changed = true;
        }

        // A decrypt session decrypts the first parameter in a copy.
        let mut plain = [0u8; COMMAND_MAX];
        let plain = plain.get_mut(..parameters.len()).ok_or(rc::FAILURE)?;
        plain.copy_from_slice(parameters);
        for (n, auth) in auths.iter().enumerate() {
            if auth.attributes & DECRYPT != 0 {
                let value = self
                    .session_value(auth.handle, handles.get(n).filter(|_| n < spec.authorized))?;
                let nonce_tpm = self.session(auth.handle)?.nonce_tpm;
                value
                    .crypt_first(plain, auth.nonce, &nonce_tpm, false)
                    .ok_or(rc::parameter(rc::SIZE, 1))?;
            }
        }

        let mut out = Writer::new(response);
        let fail = rc::FAILURE;
        out.u16(tag).ok_or(fail)?;
        out.u32(0).ok_or(fail)?;
        out.u32(rc::SUCCESS).ok_or(fail)?;
        let handle_at = out.len();
        if spec.io & RHANDLE != 0 {
            out.u32(0).ok_or(fail)?;
        }
        let parameter_size_at = out.len();
        if tag == SESSIONS_TAG {
            out.u32(0).ok_or(fail)?;
        }
        let parameters_at = out.len();
        let mut call = Call {
            env: &mut *env,
            locality,
            handles,
            params: Reader::new(plain),
            out: &mut out,
            handle: None,
        };
        (spec.run)(self, &mut call)?;
        let returned = call.handle;
        if let Some(handle) = returned {
            out.put_u32(handle_at, handle).ok_or(fail)?;
        }
        if tag == SESSIONS_TAG {
            let params_len = out.len() - parameters_at;
            self.respond(env, spec, code, handles, auths, &mut out, parameters_at)?;
            let size = u32::try_from(params_len).map_err(|_| fail)?;
            out.put_u32(parameter_size_at, size).ok_or(fail)?;
        }
        let len = out.len();
        out.put_u32(2, u32::try_from(len).map_err(|_| fail)?)
            .ok_or(fail)?;
        Ok(len)
    }

    /// The authorization area of a successful response: each session's
    /// new nonce, attributes and HMAC over the response parameters, which
    /// an encrypt session first encrypts.
    #[allow(clippy::too_many_arguments)]
    fn respond(
        &mut self,
        env: &mut dyn Environment,
        spec: &Command,
        code: u32,
        handles: &[u32],
        auths: &[Auth0<'_>],
        out: &mut Writer<'_>,
        parameters_at: usize,
    ) -> Result<(), u32> {
        let fail = rc::FAILURE;
        let end = out.len();
        let mut nonces = [[0u8; DIGEST]; AUTHS_MAX];
        for (auth, nonce) in auths.iter().zip(&mut nonces) {
            if auth.handle != PASSWORD {
                env.random(nonce);
            }
        }
        for (n, auth) in auths.iter().enumerate() {
            if auth.attributes & ENCRYPT != 0 {
                let entity = handles.get(n).filter(|_| n < spec.authorized);
                let value = self.session_value(auth.handle, entity)?;
                let nonce = nonces.get(n).ok_or(fail)?;
                let written = out.slice_mut(parameters_at, end).ok_or(fail)?;
                value
                    .crypt_first(written, nonce, auth.nonce, true)
                    .ok_or(rc::FAILURE)?;
            }
        }
        let rp_hash = crypto::digest(&[
            &rc::SUCCESS.to_be_bytes(),
            &code.to_be_bytes(),
            out.slice(parameters_at, end).ok_or(fail)?,
        ]);
        for (n, (auth, nonce)) in auths.iter().zip(&nonces).enumerate() {
            if auth.handle == PASSWORD {
                // An empty nonce, continueSession, an empty HMAC.
                out.bytes(&[0, 0, CONTINUE_SESSION, 0, 0]).ok_or(fail)?;
                continue;
            }
            let entity = handles.get(n).filter(|_| n < spec.authorized);
            out.sized(nonce).ok_or(fail)?;
            out.u8(auth.attributes).ok_or(fail)?;
            // A policy session without PolicyAuthValue keys by its
            // sessionKey alone, and an empty key gives an empty HMAC when the
            // command's was empty.
            let value = self.session_value(auth.handle, entity)?;
            let hmac = value.hmac(
                &rp_hash,
                nonce,
                auth.nonce,
                [&[], &[]],
                auth.attributes,
                auth.hmac,
            );
            out.sized(hmac.as_ref().map_or(&[][..], |hmac| &hmac[..]))
                .ok_or(fail)?;
        }
        // A session ends unless continueSession asks to keep it; a kept
        // policy session starts its policy again.
        for (auth, nonce) in auths.iter().zip(&nonces) {
            let Some(slot) = session::slot(auth.handle) else {
                continue;
            };
            let entry = self.sessions.get_mut(slot).ok_or(fail)?;
            if auth.attributes & CONTINUE_SESSION == 0 {
                *entry = None;
            } else if let Some(session) = entry {
                session.nonce_tpm = *nonce;
                session.policy = [0; DIGEST];
                session.auth_value = false;
                session.command_code = None;
                session.pcr_counter = None;
            }
        }
        Ok(())
    }

    /// Checks a handle's type for the command and its hierarchy's enable.
    fn check_handle(&self, kind: Handle, handle: u32, n: usize) -> Result<(), u32> {
        let allowed = match kind {
            Handle::Pcr => handle < PCRS as u32 || handle == NULL,
            Handle::Hierarchy => matches!(handle, OWNER | ENDORSEMENT | PLATFORM),
            Handle::HierarchyAuth => matches!(handle, LOCKOUT | OWNER | ENDORSEMENT | PLATFORM),
            Handle::Primary => matches!(handle, OWNER | ENDORSEMENT | PLATFORM | NULL),
            Handle::Lockout => handle == LOCKOUT,
            Handle::LockoutOrPlatform => matches!(handle, LOCKOUT | PLATFORM),
            Handle::Object => return self.object(handle).map(|_| ()).map_err(|_| reference(n)),
            Handle::KeyOrNull => {
                if handle == NULL {
                    return Ok(());
                }
                return self.object(handle).map(|_| ()).map_err(|_| reference(n));
            }
            Handle::BindNull => handle == NULL,
            Handle::Saveable => {
                return match self.object(handle) {
                    Ok(_) => Ok(()),
                    Err(_) => self.session(handle).map(|_| ()).map_err(|_| reference(n)),
                };
            }
            Handle::PolicySession => {
                let session = self.session(handle).map_err(|_| reference(n))?;
                if session.kind == SessionKind::Hmac {
                    return Err(rc::handle(rc::VALUE, n));
                }
                return Ok(());
            }
        };
        if !allowed {
            return Err(rc::handle(rc::VALUE, n));
        }
        let enable = match handle {
            OWNER => SH_ENABLE,
            ENDORSEMENT => EH_ENABLE,
            PLATFORM => PH_ENABLE,
            _ => return Ok(()),
        };
        if self.enables & enable == 0 {
            return Err(rc::handle(rc::HIERARCHY, n));
        }
        Ok(())
    }

    /// Each session's handle, nonce and attributes, before any is used.
    fn check_sessions(&self, spec: &Command, auths: &[Auth0<'_>]) -> Result<(), u32> {
        let (mut decrypts, mut encrypts) = (0, 0);
        for (n, auth) in auths.iter().enumerate() {
            let n = n + 1;
            if auths
                .iter()
                .take(n - 1)
                .any(|other| other.handle == auth.handle && auth.handle != PASSWORD)
            {
                return Err(rc::session(rc::HANDLE, n));
            }
            if auth.attributes & SESSION_UNSUPPORTED != 0 {
                return Err(rc::session(rc::ATTRIBUTES, n));
            }
            let crypts = auth.attributes & (DECRYPT | ENCRYPT);
            if auth.handle == PASSWORD {
                if n > spec.authorized {
                    return Err(rc::AUTH_CONTEXT);
                }
                if !auth.nonce.is_empty() {
                    return Err(rc::session(rc::NONCE, n));
                }
                if crypts != 0 {
                    return Err(rc::session(rc::ATTRIBUTES, n));
                }
                continue;
            }
            // A session that authorizes nothing must encrypt something.
            if n > spec.authorized && crypts == 0 {
                return Err(rc::session(rc::ATTRIBUTES, n));
            }
            let session = self
                .session(auth.handle)
                .map_err(|_| rc::REFERENCE_S0 + (n as u32 - 1))?;
            if session.kind == SessionKind::Trial {
                return Err(rc::AUTH_TYPE);
            }
            if !(16..=DIGEST).contains(&auth.nonce.len()) {
                return Err(rc::session(rc::SIZE, n));
            }
            if crypts != 0 && !session.symmetric {
                return Err(rc::session(rc::SYMMETRIC, n));
            }
            if auth.attributes & DECRYPT != 0 {
                decrypts += 1;
                if spec.io & DECRYPTS == 0 {
                    return Err(rc::session(rc::ATTRIBUTES, n));
                }
            }
            if auth.attributes & ENCRYPT != 0 {
                encrypts += 1;
                if spec.io & ENCRYPTS == 0 {
                    return Err(rc::session(rc::ATTRIBUTES, n));
                }
            }
        }
        if decrypts > 1 || encrypts > 1 {
            return Err(rc::session(rc::ATTRIBUTES, auths.len()));
        }
        Ok(())
    }

    /// cpHash: the command code, each handle's Name and the parameters as
    /// they arrived.
    fn cp_hash(&self, code: u32, handles: &[u32], parameters: &[u8]) -> [u8; DIGEST] {
        let mut names = [[0u8; NAME_LEN]; HANDLES_MAX];
        let mut lens = [0usize; HANDLES_MAX];
        for ((handle, name), len) in handles.iter().zip(&mut names).zip(&mut lens) {
            *len = self.entity_name(*handle, name);
        }
        let [first, second] = names;
        let [first_len, second_len] = lens;
        crypto::digest(&[
            &code.to_be_bytes(),
            first.get(..first_len).unwrap_or_default(),
            second.get(..second_len).unwrap_or_default(),
            parameters,
        ])
    }

    /// An entity's Name: an object's computed Name, any other handle's
    /// own four bytes.
    pub(crate) fn entity_name(&self, handle: u32, out: &mut [u8; NAME_LEN]) -> usize {
        match self.object(handle) {
            Ok(object) => {
                *out = object.name;
                NAME_LEN
            }
            Err(_) => {
                let (head, _) = out.split_at_mut(4);
                head.copy_from_slice(&handle.to_be_bytes());
                4
            }
        }
    }

    /// An entity's authorization value.
    fn entity_auth(&self, handle: u32) -> &Auth {
        match handle {
            OWNER => &self.persistent.owner_auth,
            ENDORSEMENT => &self.persistent.endorsement_auth,
            LOCKOUT => &self.persistent.lockout_auth,
            PLATFORM => &self.platform_auth,
            _ => match self.object(handle) {
                Ok(object) => &object.auth,
                Err(_) => &state::NO_AUTH,
            },
        }
    }

    /// An entity's authorization policy; empty where none is set.
    fn entity_policy(&self, handle: u32) -> &[u8] {
        if handle == LOCKOUT {
            return self.persistent.lockout_policy();
        }
        match self.object(handle) {
            Ok(object) => object.policy(),
            Err(_) => &[],
        }
    }

    /// The session's HMAC key and, for the entity it authorizes, that
    /// entity's authorization value.
    fn session_value(&self, handle: u32, entity: Option<&u32>) -> Result<SessionValue, u32> {
        let session = self.session(handle)?;
        let auth = match entity {
            Some(entity) if session.kind == SessionKind::Hmac || session.auth_value => {
                self.entity_auth(*entity).value()
            }
            _ => &[],
        };
        SessionValue::new(session.key(), auth).ok_or(rc::FAILURE)
    }

    /// One session's authorization of one handle (Part 1, "Authorization
    /// Checks"): a password, an HMAC, or a policy and perhaps an HMAC.
    #[allow(clippy::too_many_arguments)]
    fn authorize(
        &mut self,
        env: &mut dyn Environment,
        code: u32,
        handle: u32,
        auth: &Auth0<'_>,
        cp_hash: &[u8; DIGEST],
        extra: [&[u8]; 2],
        n: usize,
    ) -> Result<(), u32> {
        // An object without userWithAuth takes only a policy for its user role.
        let user_with_auth = self
            .object(handle)
            .map_or(true, |object| object.attributes & USER_WITH_AUTH != 0);
        if auth.handle == PASSWORD {
            if !user_with_auth {
                return Err(rc::AUTH_UNAVAILABLE);
            }
            return self.check_value(env, handle, n, |value| value.matches(auth.hmac));
        }
        let session = self.session(auth.handle)?;
        let (kind, key_bytes, key_len, nonce_tpm) = (
            session.kind,
            session.key,
            session.key_len,
            session.nonce_tpm,
        );
        let (policy, auth_value) = (session.policy, session.auth_value);
        let (command_code, pcr_counter) = (session.command_code, session.pcr_counter);
        let key = key_bytes.get(..key_len).ok_or(rc::FAILURE)?;
        let check = |value: &Auth| match SessionValue::new(key, value.value()) {
            Some(value) => value.verify(
                cp_hash,
                auth.nonce,
                &nonce_tpm,
                extra,
                auth.attributes,
                auth.hmac,
            ),
            None => false,
        };
        match kind {
            SessionKind::Trial => Err(rc::AUTH_TYPE),
            SessionKind::Hmac => {
                if !user_with_auth {
                    return Err(rc::AUTH_UNAVAILABLE);
                }
                self.check_value(env, handle, n, check)
            }
            SessionKind::Policy => {
                let wanted = self.entity_policy(handle);
                if wanted.is_empty() {
                    return Err(rc::AUTH_UNAVAILABLE);
                }
                if !ct::eq(&policy, wanted) {
                    return Err(rc::session(rc::POLICY_FAIL, n));
                }
                if command_code.is_some_and(|wanted| wanted != code) {
                    return Err(rc::session(rc::POLICY_CC, n));
                }
                if pcr_counter.is_some_and(|counter| counter != self.bank.update_counter) {
                    return Err(rc::PCR_CHANGED);
                }
                if auth_value {
                    return self.check_value(env, handle, n, check);
                }
                // Without the authValue the failure says nothing of it, so
                // it is not counted (the reference's IncrementLockout).
                if !check(&Auth::EMPTY) {
                    return Err(rc::session(rc::BAD_AUTH, n));
                }
                Ok(())
            }
        }
    }

    /// A session that authorizes no handle, used only to encrypt: its HMAC
    /// is keyed by its sessionKey alone.
    fn check_unbound(&self, auth: &Auth0<'_>, cp_hash: &[u8; DIGEST], n: usize) -> Result<(), u32> {
        let session = self.session(auth.handle)?;
        let value = SessionValue::new(session.key(), &[]).ok_or(rc::FAILURE)?;
        let none: [&[u8]; 2] = [&[], &[]];
        let nonce = &session.nonce_tpm;
        if value.verify(cp_hash, auth.nonce, nonce, none, auth.attributes, auth.hmac) {
            Ok(())
        } else {
            Err(rc::session(rc::BAD_AUTH, n))
        }
    }

    /// Compares a presented authorization with an entity's value, with
    /// dictionary-attack protection: the lockout hierarchy allows one
    /// failure per lockoutRecovery, and an object without noDA counts a
    /// failure toward lockout and is refused in it.
    fn check_value(
        &mut self,
        env: &mut dyn Environment,
        handle: u32,
        n: usize,
        matches: impl Fn(&Auth) -> bool,
    ) -> Result<(), u32> {
        if handle == LOCKOUT {
            let now = env.milliseconds();
            if self.persistent.lockout_disabled {
                let recovery = u64::from(self.persistent.dictionary.lockout_recovery) * 1000;
                if recovery == 0 || now.saturating_sub(self.lockout_since) < recovery {
                    return Err(rc::LOCKOUT);
                }
                self.persistent.lockout_disabled = false;
                self.nv_changed = true;
            }
            if matches(&self.persistent.lockout_auth) {
                return Ok(());
            }
            self.persistent.lockout_disabled = true;
            self.lockout_since = now;
            self.nv_changed = true;
            return Err(rc::session(rc::AUTH_FAIL, n));
        }
        let protected = self.object(handle).is_ok_and(Object::da_protected);
        if !protected {
            return if matches(self.entity_auth(handle)) {
                Ok(())
            } else {
                Err(rc::session(rc::BAD_AUTH, n))
            };
        }
        if !self.persistent.da_used {
            self.persistent.da_used = true;
            self.nv_changed = true;
        }
        if self.persistent.dictionary.in_lockout() {
            return Err(rc::LOCKOUT);
        }
        if matches(self.entity_auth(handle)) {
            return Ok(());
        }
        // A zero recoveryTime turns the counter off: the failure is still
        // an AUTH_FAIL, but nothing is counted.
        let dictionary = &mut self.persistent.dictionary;
        if dictionary.recovery != 0 {
            if dictionary.failed == 0 {
                self.heal_since = env.milliseconds();
            }
            dictionary.failed = dictionary.failed.saturating_add(1);
            self.nv_changed = true;
        }
        Err(rc::session(rc::AUTH_FAIL, n))
    }

    /// One failure heals per recoveryTime; a zero recoveryTime disables
    /// dictionary-attack protection and clears the count at once (the
    /// reference's DASelfHeal).
    fn heal(&mut self, now: u64) {
        let dictionary = &mut self.persistent.dictionary;
        let interval = u64::from(dictionary.recovery) * 1000;
        if interval == 0 && dictionary.failed != 0 {
            dictionary.failed = 0;
            self.nv_changed = true;
        }
        if dictionary.failed == 0 || interval == 0 {
            self.heal_since = now;
            return;
        }
        let healed = now.saturating_sub(self.heal_since) / interval;
        if healed > 0 {
            let healed = u32::try_from(healed).unwrap_or(u32::MAX);
            dictionary.failed = dictionary.failed.saturating_sub(healed);
            self.heal_since = self.heal_since.saturating_add(u64::from(healed) * interval);
            self.nv_changed = true;
        }
    }

    pub(crate) fn object(&self, handle: u32) -> Result<&Object, u32> {
        handle
            .checked_sub(TRANSIENT)
            .and_then(|slot| self.objects.get(slot as usize))
            .and_then(Option::as_ref)
            .ok_or(rc::handle(rc::HANDLE, 1))
    }

    /// A loaded session.
    pub(crate) fn session(&self, handle: u32) -> Result<&Session, u32> {
        session::slot(handle)
            .and_then(|slot| self.sessions.get(slot))
            .and_then(Option::as_ref)
            .filter(|session| {
                session.saved.is_none() && session::handle(session.kind, 0) == handle & 0xff00_0000
            })
            .ok_or(rc::handle(rc::HANDLE, 1))
    }

    pub(crate) fn session_mut(&mut self, handle: u32) -> Result<&mut Session, u32> {
        session::slot(handle)
            .and_then(|slot| self.sessions.get_mut(slot))
            .and_then(Option::as_mut)
            .filter(|session| {
                session.saved.is_none() && session::handle(session.kind, 0) == handle & 0xff00_0000
            })
            .ok_or(rc::handle(rc::HANDLE, 1))
    }

    /// The seed of a hierarchy: its primaries' source.
    pub(crate) fn hierarchy_seed(&self, hierarchy: u32) -> &[u8; SEED] {
        match hierarchy {
            OWNER => &self.persistent.storage_seed,
            ENDORSEMENT => &self.persistent.endorsement_seed,
            PLATFORM => &self.persistent.platform_seed,
            _ => &self.null_seed,
        }
    }

    /// Whether a hierarchy is enabled; the null hierarchy always is, and
    /// anything that is no hierarchy never.
    pub(crate) fn hierarchy_enabled(&self, hierarchy: u32) -> bool {
        let bit = match hierarchy {
            NULL => return true,
            OWNER => SH_ENABLE,
            ENDORSEMENT => EH_ENABLE,
            PLATFORM => PH_ENABLE,
            _ => return false,
        };
        self.enables & bit != 0
    }

    /// A hierarchy's proof, which keys its tickets and contexts. The
    /// owner's and the endorsement's are drawn at manufacture and again by
    /// Clear, so Clear voids their tickets and contexts as it does in the
    /// reference; the platform's and the null hierarchy's derive from
    /// their seeds, so the null proof changes at each TPM Reset.
    pub(crate) fn hierarchy_proof(&self, hierarchy: u32) -> [u8; DIGEST] {
        match hierarchy {
            OWNER => self.persistent.owner_proof,
            ENDORSEMENT => self.persistent.endorsement_proof,
            _ => object::proof(self.hierarchy_seed(hierarchy)),
        }
    }

    pub(crate) fn loaded_sessions(&self) -> usize {
        self.sessions
            .iter()
            .flatten()
            .filter(|session| session.saved.is_none())
            .count()
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        ct::zero(&mut self.null_seed);
        ct::zero(&mut self.context_key);
    }
}

/// A handle not loaded: TPM_RC_REFERENCE_H0 and the handle's position.
fn reference(n: usize) -> u32 {
    rc::REFERENCE_H0 + (n.saturating_sub(1).min(6) as u32)
}

/// One session in a command's authorization area.
#[derive(Clone, Copy, Default)]
struct Auth0<'a> {
    handle: u32,
    nonce: &'a [u8],
    attributes: u8,
    /// The HMAC field, which a password session fills with the value itself.
    hmac: &'a [u8],
}

impl<'a> Auth0<'a> {
    fn read(area: &mut Reader<'a>) -> Option<Self> {
        let handle = area.u32()?;
        let nonce = area.sized()?;
        let attributes = area.u8()?;
        let hmac = area.sized()?;
        Some(Self {
            handle,
            nonce,
            attributes,
            hmac,
        })
    }
}

/// What a command body reads and writes.
pub(crate) struct Call<'a, 'b> {
    pub(crate) env: &'a mut dyn Environment,
    pub(crate) locality: u8,
    pub(crate) handles: &'a [u32],
    pub(crate) params: Reader<'a>,
    pub(crate) out: &'a mut Writer<'b>,
    /// The handle a command creates, written before its parameters.
    pub(crate) handle: Option<u32>,
}

impl Call<'_, '_> {
    /// The command's parameters are exhausted.
    pub(crate) fn done(&self, n: usize) -> Result<(), u32> {
        if self.params.is_empty() {
            Ok(())
        } else {
            Err(rc::parameter(rc::SIZE, n))
        }
    }

    pub(crate) fn first_handle(&self) -> Result<u32, u32> {
        self.handles.first().copied().ok_or(rc::FAILURE)
    }
}

/// What kind of handle a command takes in each position.
#[derive(Clone, Copy)]
pub(crate) enum Handle {
    Pcr,
    Hierarchy,
    HierarchyAuth,
    Primary,
    Lockout,
    LockoutOrPlatform,
    Object,
    KeyOrNull,
    BindNull,
    PolicySession,
    Saveable,
}

pub(crate) struct Command {
    pub(crate) code: u32,
    handles: &'static [Handle],
    /// Leading handles that need an authorization session.
    authorized: usize,
    /// TPMA_CC's `nv` and `extensive` bits, as the reference
    /// implementation's command attribute table gives them.
    flags: u32,
    /// The response carries a handle; a session may decrypt the first
    /// parameter; a session may encrypt the first response parameter.
    io: u8,
    run: fn(&mut Tpm, &mut Call<'_, '_>) -> Result<(), u32>,
}

/// TPMA_CC (Part 2, "TPMA_CC"): the command may write NV, or may flush
/// many objects.
const NV: u32 = 1 << 22;
const EXTENSIVE: u32 = 1 << 23;

const RHANDLE: u8 = 1 << 0;
const DECRYPTS: u8 = 1 << 1;
const ENCRYPTS: u8 = 1 << 2;

impl Command {
    /// TPMA_CC: the index, the flags, `cHandles` and `rHandle`.
    pub(crate) fn attributes(&self) -> u32 {
        (self.code & 0xffff)
            | self.flags
            | ((self.handles.len() as u32) << 25)
            | (u32::from(self.io & RHANDLE) << 28)
    }
}

const STARTUP: u32 = 0x144;
const SHUTDOWN: u32 = 0x145;

const NONE: &[Handle] = &[];
const PCR: &[Handle] = &[Handle::Pcr];
const HIERARCHY: &[Handle] = &[Handle::Hierarchy];
const HIERARCHY_AUTH: &[Handle] = &[Handle::HierarchyAuth];
const PRIMARY: &[Handle] = &[Handle::Primary];
const LOCKOUT_ONLY: &[Handle] = &[Handle::Lockout];
const CLEARING: &[Handle] = &[Handle::LockoutOrPlatform];
const OBJECT: &[Handle] = &[Handle::Object];
const SESSION_START: &[Handle] = &[Handle::KeyOrNull, Handle::BindNull];
const POLICY: &[Handle] = &[Handle::PolicySession];
const SAVEABLE: &[Handle] = &[Handle::Saveable];

/// Every command, in increasing order of its code.
pub(crate) const COMMANDS: &[Command] = &[
    authorized(0x121, HIERARCHY, NV | EXTENSIVE, 0, hierarchy_control),
    authorized(0x126, CLEARING, NV | EXTENSIVE, 0, hierarchy::clear),
    authorized(0x127, CLEARING, NV, 0, hierarchy::clear_control),
    authorized(0x129, HIERARCHY_AUTH, NV, DECRYPTS, hierarchy_change_auth),
    authorized(
        0x12e,
        LOCKOUT_ONLY,
        NV,
        DECRYPTS,
        hierarchy::set_primary_policy,
    ),
    authorized(
        0x131,
        PRIMARY,
        0,
        RHANDLE | DECRYPTS | ENCRYPTS,
        objects::create_primary,
    ),
    authorized(0x139, LOCKOUT_ONLY, NV, 0, hierarchy::lock_reset),
    authorized(0x13a, LOCKOUT_ONLY, NV, 0, hierarchy::parameters),
    open(0x142, NONE, NV, 0, incremental_self_test),
    open(0x143, NONE, NV, 0, self_test),
    open(STARTUP, NONE, NV, 0, startup),
    open(SHUTDOWN, NONE, NV, 0, shutdown),
    authorized(0x153, OBJECT, 0, DECRYPTS | ENCRYPTS, objects::create),
    authorized(
        0x157,
        OBJECT,
        0,
        RHANDLE | DECRYPTS | ENCRYPTS,
        objects::load,
    ),
    authorized(0x15d, OBJECT, 0, DECRYPTS, objects::sign),
    authorized(0x15e, OBJECT, 0, ENCRYPTS, objects::unseal),
    open(0x161, NONE, 0, RHANDLE, context::load),
    open(0x162, SAVEABLE, 0, 0, context::save),
    open(0x165, NONE, 0, 0, objects::flush_context),
    open(
        0x167,
        NONE,
        0,
        RHANDLE | DECRYPTS | ENCRYPTS,
        objects::load_external,
    ),
    open(0x16b, POLICY, 0, 0, sessions::policy_auth_value),
    open(0x16c, POLICY, 0, 0, sessions::policy_command_code),
    open(
        0x176,
        SESSION_START,
        0,
        RHANDLE | DECRYPTS | ENCRYPTS,
        sessions::start_auth_session,
    ),
    open(0x177, OBJECT, 0, DECRYPTS, objects::verify_signature),
    open(0x17a, NONE, 0, 0, get_capability),
    open(0x17b, NONE, 0, ENCRYPTS, get_random),
    open(0x17c, NONE, 0, 0, get_test_result),
    open(0x17e, NONE, 0, 0, pcr_read),
    open(0x17f, POLICY, 0, DECRYPTS, sessions::policy_pcr),
    authorized(0x182, PCR, NV, 0, pcr_extend),
    open(0x189, POLICY, 0, ENCRYPTS, sessions::policy_get_digest),
];

/// A command whose handles need no authorization.
const fn open(
    code: u32,
    handles: &'static [Handle],
    flags: u32,
    io: u8,
    run: fn(&mut Tpm, &mut Call<'_, '_>) -> Result<(), u32>,
) -> Command {
    Command {
        code,
        handles,
        authorized: 0,
        flags,
        io,
        run,
    }
}

/// A command whose first handle needs an authorization session.
const fn authorized(
    code: u32,
    handles: &'static [Handle],
    flags: u32,
    io: u8,
    run: fn(&mut Tpm, &mut Call<'_, '_>) -> Result<(), u32>,
) -> Command {
    Command {
        code,
        handles,
        authorized: 1,
        flags,
        io,
        run,
    }
}
fn startup(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let kind = call
        .params
        .u16()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let resume = match kind {
        SU_CLEAR => false,
        SU_STATE => true,
        _ => return Err(rc::parameter(rc::VALUE, 1)),
    };
    if resume && tpm.persistent.saved.is_none() {
        return Err(rc::parameter(rc::VALUE, 1));
    }
    let state = &mut tpm.persistent;
    let dictionary = &mut state.dictionary;
    if !state.orderly
        && state.da_used
        && dictionary.recovery != 0
        && dictionary.failed < dictionary.max
    {
        // An unclean stop may have hidden a failed DA-protected
        // authorization that never reached the state (the reference's
        // DAStartup, with its guards).
        dictionary.failed += 1;
    }
    state.da_used = false;
    match state.saved.take() {
        // A Resume restores what Shutdown(STATE) saved and enables the
        // platform hierarchy.
        Some(mut saved) if resume => {
            tpm.bank = pcr::Bank::resume(&saved.pcrs, saved.update_counter);
            tpm.platform_auth = core::mem::replace(&mut saved.platform_auth, Auth::EMPTY);
            tpm.enables = saved.enables | PH_ENABLE;
            tpm.null_seed = saved.null_seed;
        }
        // A Restart, Startup(CLEAR) after Shutdown(STATE), keeps only the
        // null seed; a Reset draws a new one.
        saved => {
            tpm.bank = pcr::Bank::reset();
            tpm.platform_auth = Auth::EMPTY;
            tpm.enables = ALL_ENABLED;
            match saved {
                Some(saved) => tpm.null_seed = saved.null_seed,
                None => call.env.random(&mut tpm.null_seed),
            }
        }
    }
    if state.dictionary.lockout_recovery == 0 {
        state.lockout_disabled = false;
    }
    // Both DA timers restart: time counts only while the TPM runs, and a
    // restored state's clock need not be the one it was saved under
    // (the reference's DAStartup).
    let now = call.env.milliseconds();
    tpm.lockout_since = now;
    tpm.heal_since = now;
    state.orderly = false;
    state.saved = None;
    call.env.random(&mut tpm.context_key);
    tpm.context_sequence = 0;
    tpm.running = true;
    tpm.shut_down = false;
    tpm.nv_changed = true;
    Ok(())
}

fn shutdown(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let kind = call
        .params
        .u16()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let saved = match kind {
        SU_CLEAR => None,
        SU_STATE => Some(Saved {
            pcrs: tpm.bank.kept(),
            update_counter: tpm.bank.update_counter,
            platform_auth: Auth::new(tpm.platform_auth.value()).ok_or(rc::FAILURE)?,
            enables: tpm.enables & !PH_ENABLE,
            null_seed: tpm.null_seed,
        }),
        _ => return Err(rc::parameter(rc::VALUE, 1)),
    };
    tpm.persistent.orderly = true;
    tpm.persistent.saved = saved;
    tpm.shut_down = true;
    tpm.nv_changed = true;
    Ok(())
}

fn self_test(_: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    match call.params.u8().ok_or(rc::parameter(rc::INSUFFICIENT, 1))? {
        YES | NO => call.done(1),
        _ => Err(rc::parameter(rc::VALUE, 1)),
    }
}

fn incremental_self_test(_: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let short = rc::parameter(rc::INSUFFICIENT, 1);
    let count = call.params.u32().ok_or(short)?;
    for _ in 0..count {
        call.params.u16().ok_or(short)?;
    }
    call.done(1)?;
    call.out.u32(0).ok_or(rc::FAILURE)
}

fn get_test_result(_: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    call.done(1)?;
    call.out.sized(&[]).ok_or(rc::FAILURE)?;
    call.out.u32(rc::SUCCESS).ok_or(rc::FAILURE)
}

fn get_random(_: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let requested = call
        .params
        .u16()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let mut bytes = [0u8; DIGEST];
    let bytes = bytes
        .get_mut(..usize::from(requested).min(DIGEST))
        .ok_or(rc::FAILURE)?;
    call.env.random(bytes);
    call.out.sized(bytes).ok_or(rc::FAILURE)
}

fn get_capability(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    capability::run(tpm, &mut call.params, call.out)
}

fn pcr_read(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    pcr::read(&tpm.bank, &mut call.params, call.out)
}

fn pcr_extend(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let handle = *call.handles.first().ok_or(rc::FAILURE)?;
    let digest = pcr::digest(&mut call.params)?;
    if handle == NULL {
        return Ok(());
    }
    let index = handle as usize;
    if !pcr::may_extend(index, call.locality) {
        return Err(rc::LOCALITY);
    }
    if let Some(digest) = digest {
        tpm.bank.extend_digest(index, &digest);
    }
    Ok(())
}

fn hierarchy_control(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let authority = *call.handles.first().ok_or(rc::FAILURE)?;
    let enable = call
        .params
        .u32()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    let state = call.params.u8().ok_or(rc::parameter(rc::INSUFFICIENT, 2))?;
    call.done(2)?;
    let bit = match enable {
        PLATFORM => PH_ENABLE,
        OWNER => SH_ENABLE,
        ENDORSEMENT => EH_ENABLE,
        PLATFORM_NV => PH_ENABLE_NV,
        _ => return Err(rc::parameter(rc::VALUE, 1)),
    };
    let set = match state {
        YES => true,
        NO => false,
        _ => return Err(rc::parameter(rc::VALUE, 2)),
    };
    // The platform sets or clears any enable. A hierarchy's own
    // authorization only clears its own: the owner shEnable, the
    // endorsement ehEnable.
    let permitted = authority == PLATFORM
        || (!set
            && matches!(
                (authority, bit),
                (OWNER, SH_ENABLE) | (ENDORSEMENT, EH_ENABLE)
            ));
    if !permitted {
        return Err(rc::AUTH_TYPE);
    }
    if set {
        tpm.enables |= bit;
    } else {
        tpm.enables &= !bit;
        // A disabled hierarchy's loaded objects go with it (the
        // reference's ObjectFlushHierarchy), so a handle to one is stale.
        if enable != PLATFORM_NV {
            for slot in &mut tpm.objects {
                if slot
                    .as_ref()
                    .is_some_and(|object| object.hierarchy == enable)
                {
                    *slot = None;
                }
            }
        }
    }
    Ok(())
}

fn hierarchy_change_auth(tpm: &mut Tpm, call: &mut Call<'_, '_>) -> Result<(), u32> {
    let handle = *call.handles.first().ok_or(rc::FAILURE)?;
    let value = call
        .params
        .sized()
        .ok_or(rc::parameter(rc::INSUFFICIENT, 1))?;
    call.done(1)?;
    let auth = Auth::new(value).ok_or(rc::parameter(rc::SIZE, 1))?;
    let state = &mut tpm.persistent;
    match handle {
        OWNER => state.owner_auth = auth,
        ENDORSEMENT => state.endorsement_auth = auth,
        LOCKOUT => state.lockout_auth = auth,
        PLATFORM => {
            tpm.platform_auth = auth;
            return Ok(());
        }
        _ => return Err(rc::FAILURE),
    }
    tpm.nv_changed = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::indexing_slicing, clippy::unwrap_used)]
    //! Command tests over exact bytes.

    use super::*;
    use td_primitives::sha::{Digest, Sha256};

    /// Deterministic entropy and a clock the test moves.
    pub(crate) struct Fixed {
        next: u8,
        pub(crate) now: u64,
    }

    impl Environment for Fixed {
        fn random(&mut self, out: &mut [u8]) {
            for byte in out {
                *byte = self.next;
                self.next = self.next.wrapping_add(1);
            }
        }

        fn milliseconds(&mut self) -> u64 {
            self.now
        }
    }

    pub(crate) fn env() -> Fixed {
        Fixed { next: 1, now: 0 }
    }

    /// A command with no sessions.
    fn plain(code: u32, params: &[u8]) -> Vec<u8> {
        let mut command = vec![0x80, 0x01];
        command.extend_from_slice(&(10 + params.len() as u32).to_be_bytes());
        command.extend_from_slice(&code.to_be_bytes());
        command.extend_from_slice(params);
        command
    }

    /// A command authorizing `handle` with one password session.
    fn authorized(code: u32, handle: u32, password: &[u8], params: &[u8]) -> Vec<u8> {
        with_session(code, handle, &[], password, params)
    }

    fn with_session(
        code: u32,
        handle: u32,
        nonce: &[u8],
        password: &[u8],
        params: &[u8],
    ) -> Vec<u8> {
        let mut session = PASSWORD.to_be_bytes().to_vec();
        session.extend_from_slice(&(nonce.len() as u16).to_be_bytes());
        session.extend_from_slice(nonce);
        session.push(0);
        session.extend_from_slice(&(password.len() as u16).to_be_bytes());
        session.extend_from_slice(password);
        let mut command = vec![0x80, 0x02, 0, 0, 0, 0];
        command.extend_from_slice(&code.to_be_bytes());
        command.extend_from_slice(&handle.to_be_bytes());
        command.extend_from_slice(&(session.len() as u32).to_be_bytes());
        command.extend_from_slice(&session);
        command.extend_from_slice(params);
        let len = command.len() as u32;
        command[2..6].copy_from_slice(&len.to_be_bytes());
        command
    }

    fn exchange(tpm: &mut Tpm, env: &mut Fixed, locality: u8, command: &[u8]) -> Vec<u8> {
        let mut response = [0u8; RESPONSE_MAX];
        let len = tpm.execute(env, locality, command, &mut response);
        let reply = response[..len].to_vec();
        assert_eq!(
            u32::from_be_bytes(reply[2..6].try_into().unwrap()) as usize,
            len
        );
        reply
    }

    fn code(reply: &[u8]) -> u32 {
        u32::from_be_bytes(reply[6..10].try_into().unwrap())
    }

    /// An error reply is exactly the no-sessions tag, length 10 and the code.
    fn error(reply: &[u8]) -> u32 {
        assert_eq!(reply.len(), 10, "{reply:02x?}");
        assert_eq!(&reply[..2], &[0x80, 0x01]);
        code(reply)
    }

    pub(crate) fn started() -> Tpm {
        let mut env = env();
        let mut tpm = Tpm::manufacture(&mut env);
        let reply = exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]));
        assert_eq!(reply, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]);
        tpm
    }

    fn pcr_read(tpm: &mut Tpm, env: &mut Fixed, mask: [u8; 3]) -> Vec<u8> {
        let mut params = vec![0, 0, 0, 1, 0x00, 0x0b, 3];
        params.extend_from_slice(&mask);
        exchange(tpm, env, 0, &plain(0x17e, &params))
    }

    fn extend_params(digest: [u8; 32]) -> Vec<u8> {
        let mut params = vec![0, 0, 0, 1, 0x00, 0x0b];
        params.extend_from_slice(&digest);
        params
    }

    #[test]
    fn nothing_but_startup_runs_before_startup_and_startup_runs_once() {
        let mut env = env();
        let mut tpm = Tpm::manufacture(&mut env);
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0, 8]))),
            0x100
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 1]))),
            0x1c4
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 2]))),
            0x1c4
        );
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0x100
        );
    }

    #[test]
    fn malformed_and_unknown_commands_answer_with_their_codes() {
        let mut env = env();
        let mut tpm = started();
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &[0x80, 0x01, 0, 0])),
            0x142
        );
        let mut wrong_tag = plain(0x17b, &[0, 8]);
        wrong_tag[1] = 0xc1;
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &wrong_tag)), 0x01e);
        let mut wrong_size = plain(0x17b, &[0, 8]);
        wrong_size[5] = 13;
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &wrong_size)), 0x142);
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x163, &[]))),
            0x143
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 5, &plain(0x17b, &[0, 8]))),
            0x907
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0, 8, 0]))),
            0x1d5
        );
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0]))),
            0x1da
        );
        // An oversized command is refused before it is read.
        let mut long = plain(0x17b, &vec![0; COMMAND_MAX]);
        let len = long.len() as u32;
        long[2..6].copy_from_slice(&len.to_be_bytes());
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &long)), 0x142);
    }

    #[test]
    fn self_tests_and_random_answer() {
        let mut env = env();
        let mut tpm = started();
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x143, &[1]));
        assert_eq!(reply, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]);
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x143, &[2]))),
            0x1c4
        );
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x142, &[0, 0, 0, 1, 0, 0x0b]));
        assert_eq!(&reply[10..], &[0, 0, 0, 0]);
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x17c, &[]));
        assert_eq!(&reply[10..], &[0, 0, 0, 0, 0, 0]);
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0, 4]));
        assert_eq!(&reply[10..12], &[0, 4]);
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0x10, 0]));
        assert_eq!(&reply[10..12], &[0, 32]);
        assert_eq!(reply.len(), 12 + 32);
    }

    #[test]
    fn pcr_read_returns_the_selected_sha256_values_at_most_eight_at_a_time() {
        let mut env = env();
        let mut tpm = started();
        let reply = pcr_read(&mut tpm, &mut env, [0x10, 0x02, 0x80]);
        // update counter, one selection of 4, 9 and 23, three digests
        assert_eq!(&reply[10..14], &[0, 0, 0, 0]);
        assert_eq!(&reply[14..24], &[0, 0, 0, 1, 0, 0x0b, 3, 0x10, 0x02, 0x80]);
        assert_eq!(&reply[24..28], &[0, 0, 0, 3]);
        assert_eq!(reply.len(), 28 + 3 * 34);
        let reply = pcr_read(&mut tpm, &mut env, [0xff, 0xff, 0xff]);
        assert_eq!(&reply[20..28], &[3, 0xff, 0, 0, 0, 0, 0, 8]);
        // PCR 17 reads all ones after a reset.
        let reply = pcr_read(&mut tpm, &mut env, [0, 0, 0x02]);
        assert_eq!(&reply[30..62], &[0xff; 32]);
        // Another hash, a short bitmap or two selections are refused.
        let reply = exchange(
            &mut tpm,
            &mut env,
            0,
            &plain(0x17e, &[0, 0, 0, 1, 0, 0x04, 3, 1, 0, 0]),
        );
        assert_eq!(error(&reply), 0x1c3);
        let reply = exchange(
            &mut tpm,
            &mut env,
            0,
            &plain(0x17e, &[0, 0, 0, 1, 0, 0x0b, 2, 1, 0]),
        );
        assert_eq!(error(&reply), 0x1c4);
        let reply = exchange(&mut tpm, &mut env, 0, &plain(0x17e, &[0, 0, 0, 2]));
        assert_eq!(error(&reply), 0x1d5);
    }

    #[test]
    fn pcr_extend_hashes_into_the_bank_at_permitted_localities() {
        let mut env = env();
        let mut tpm = started();
        let reply = exchange(
            &mut tpm,
            &mut env,
            0,
            &authorized(0x182, 11, b"", &extend_params([7; 32])),
        );
        assert_eq!(
            reply,
            [0x80, 0x02, 0, 0, 0, 0x13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0]
        );
        let mut hash = Sha256::new();
        hash.update(&[0; 32]);
        hash.update(&[7; 32]);
        let reply = pcr_read(&mut tpm, &mut env, [0, 0x08, 0]);
        assert_eq!(&reply[10..14], &[0, 0, 0, 1]);
        assert_eq!(&reply[30..62], &hash.finalize());
        // PCR 17 needs locality 2; PCR 24 does not exist; NULL extends nothing.
        let params = extend_params([7; 32]);
        assert_eq!(
            error(&exchange(
                &mut tpm,
                &mut env,
                0,
                &authorized(0x182, 17, b"", &params)
            )),
            0x907
        );
        assert_eq!(
            code(&exchange(
                &mut tpm,
                &mut env,
                2,
                &authorized(0x182, 17, b"", &params)
            )),
            0
        );
        assert_eq!(
            error(&exchange(
                &mut tpm,
                &mut env,
                0,
                &authorized(0x182, 24, b"", &params)
            )),
            0x184
        );
        assert_eq!(
            code(&exchange(
                &mut tpm,
                &mut env,
                0,
                &authorized(0x182, NULL, b"", &params)
            )),
            0
        );
        // A SHA-1 digest, a password, no session or a stray nonce are refused.
        let mut sha1 = vec![0, 0, 0, 1, 0, 0x04];
        sha1.extend_from_slice(&[0; 20]);
        assert_eq!(
            error(&exchange(
                &mut tpm,
                &mut env,
                0,
                &authorized(0x182, 11, b"", &sha1)
            )),
            0x1c3
        );
        assert_eq!(
            error(&exchange(
                &mut tpm,
                &mut env,
                0,
                &authorized(0x182, 11, b"x", &params)
            )),
            0x9a2
        );
        let mut unauthorized = plain(0x182, &11u32.to_be_bytes());
        unauthorized.extend_from_slice(&params);
        let len = unauthorized.len() as u32;
        unauthorized[2..6].copy_from_slice(&len.to_be_bytes());
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &unauthorized)),
            0x125
        );
        let nonce = with_session(0x182, 11, &[1], b"", &params);
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &nonce)), 0x98f);
        // A session area that does not parse exactly is refused whole.
        let mut torn = authorized(0x182, 11, b"", &params);
        torn[17] = 1;
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &torn)), 0x144);
        // Only the extends that succeeded counted.
        let reply = pcr_read(&mut tpm, &mut env, [0, 0x08, 0]);
        assert_eq!(&reply[10..14], &[0, 0, 0, 2]);
    }

    #[test]
    fn hierarchy_authorizations_change_and_failures_are_not_counted() {
        let mut env = env();
        let mut tpm = started();
        let change = |auth: &[u8]| {
            let mut params = (auth.len() as u16).to_be_bytes().to_vec();
            params.extend_from_slice(auth);
            params
        };
        let reply = exchange(
            &mut tpm,
            &mut env,
            0,
            &authorized(0x129, OWNER, b"", &change(b"owner\0")),
        );
        assert_eq!(code(&reply), 0);
        assert!(tpm.nv_changed());
        assert_eq!(tpm.persistent.owner_auth.value(), b"owner");
        let wrong = authorized(0x129, OWNER, b"other", &change(b""));
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &wrong)), 0x9a2);
        assert_eq!(tpm.persistent.dictionary.failed, 0);
        let right = authorized(0x129, OWNER, b"owner\0\0", &change(b""));
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &right)), 0);
        let long = authorized(0x129, PLATFORM, b"", &change(&[1; 33]));
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &long)), 0x1d5);
        let null = authorized(0x129, NULL, b"", &change(b""));
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &null)), 0x184);
    }

    #[test]
    fn a_failed_lockout_authorization_disables_it_for_lockout_recovery() {
        let mut env = env();
        let mut tpm = started();
        let set = authorized(0x129, LOCKOUT, b"", &[0, 1, b'L']);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &set)), 0);
        let again = authorized(0x129, LOCKOUT, b"L", &[0, 1, b'L']);
        let wrong = authorized(0x129, LOCKOUT, b"x", &[0, 1, b'L']);
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &wrong)), 0x98e);
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &again)), 0x921);
        env.now = 999_999;
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &again)), 0x921);
        env.now = 1_000_000;
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &again)), 0);
        // The disabled lockout authorization survives a power cut.
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &wrong)), 0x98e);
        let mut state = [0u8; STATE_MAX];
        let len = tpm.save(&mut state).unwrap();
        let mut tpm = Tpm::restore(&state[..len]).unwrap();
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0
        );
        assert_eq!(error(&exchange(&mut tpm, &mut env, 0, &again)), 0x921);
    }

    fn control(authority: u32, enable: u32, state: u8) -> Vec<u8> {
        let mut params = enable.to_be_bytes().to_vec();
        params.push(state);
        authorized(0x121, authority, b"", &params)
    }

    fn startup_clear(tpm: &mut Tpm, env: &mut Fixed) -> u32 {
        let reply = exchange(
            tpm,
            env,
            0,
            &plain(0x17a, &[0, 0, 0, 6, 0, 0, 2, 1, 0, 0, 0, 1]),
        );
        u32::from_be_bytes(reply[23..27].try_into().unwrap())
    }

    #[test]
    fn hierarchy_control_follows_its_authority() {
        let mut env = env();
        let mut tpm = started();
        let mut run = |tpm: &mut Tpm, command: &[u8]| code(&exchange(tpm, &mut env, 0, command));
        // A hierarchy's own authorization clears only its own enable and
        // sets nothing; the owner cannot touch ehEnable, nor the
        // endorsement shEnable, nor either the platform's.
        for (authority, enable, state) in [
            (OWNER, ENDORSEMENT, NO),
            (ENDORSEMENT, OWNER, NO),
            (OWNER, PLATFORM, NO),
            (ENDORSEMENT, PLATFORM_NV, NO),
            (OWNER, OWNER, YES),
        ] {
            assert_eq!(run(&mut tpm, &control(authority, enable, state)), 0x124);
        }
        assert_eq!(run(&mut tpm, &control(ENDORSEMENT, ENDORSEMENT, NO)), 0);
        let endorsement = authorized(0x129, ENDORSEMENT, b"", &[0, 0]);
        assert_eq!(run(&mut tpm, &endorsement), 0x185);
        assert_eq!(run(&mut tpm, &control(PLATFORM, ENDORSEMENT, YES)), 0);
        assert_eq!(run(&mut tpm, &endorsement), 0);
        assert_eq!(run(&mut tpm, &control(OWNER, OWNER, NO)), 0);
        assert_eq!(run(&mut tpm, &control(PLATFORM, OWNER, YES)), 0);
        // Setting phEnable while it is set changes nothing; clearing it
        // leaves nothing the platform authorizes runnable.
        assert_eq!(run(&mut tpm, &control(PLATFORM, PLATFORM, YES)), 0);
        assert_eq!(run(&mut tpm, &control(PLATFORM, PLATFORM_NV, NO)), 0);
        assert_eq!(run(&mut tpm, &control(PLATFORM, PLATFORM, NO)), 0);
        assert_eq!(run(&mut tpm, &control(PLATFORM, OWNER, NO)), 0x185);
        let mut env = super::tests::env();
        assert_eq!(startup_clear(&mut tpm, &mut env) & 0xf, 0x6);
        // A reset enables all four again.
        tpm.reset();
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0
        );
        assert_eq!(startup_clear(&mut tpm, &mut env) & 0xf, 0xf);
    }

    #[test]
    fn capabilities_list_the_bank_commands_and_properties() {
        let mut env = env();
        let mut tpm = started();
        let get = |tpm: &mut Tpm, env: &mut Fixed, capability: u32, property: u32, count: u32| {
            let mut params = capability.to_be_bytes().to_vec();
            params.extend_from_slice(&property.to_be_bytes());
            params.extend_from_slice(&count.to_be_bytes());
            exchange(tpm, env, 0, &plain(0x17a, &params))
        };
        let pcrs = get(&mut tpm, &mut env, 5, 0, 1);
        assert_eq!(
            &pcrs[10..],
            &[0, 0, 0, 0, 5, 0, 0, 0, 1, 0, 0x0b, 3, 0xff, 0xff, 0xff]
        );
        // td-tpm's two queries: TPMA_PERMANENT, then the four DA properties.
        let permanent = get(&mut tpm, &mut env, 6, 0x200, 1);
        assert_eq!(
            &permanent[10..],
            &[1, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0, 2, 0, 0, 0, 4, 0]
        );
        let dictionary = get(&mut tpm, &mut env, 6, 0x20e, 4);
        let mut expected = vec![0, 0, 0, 0, 6, 0, 0, 0, 4];
        for (id, value) in [(0x20e, 0), (0x20f, 3), (0x210, 1000), (0x211, 1000)] {
            expected.extend_from_slice(&u32::to_be_bytes(id));
            expected.extend_from_slice(&u32::to_be_bytes(value));
        }
        assert_eq!(&dictionary[10..], &expected[..]);
        // Commands: every one, each TPMA_CC with its index and handle count.
        let commands = get(&mut tpm, &mut env, 2, 0, 64);
        assert_eq!(&commands[15..19], &(COMMANDS.len() as u32).to_be_bytes());
        let extend = 0x182u32 | NV | 1 << 25;
        assert!(commands[19..]
            .chunks(4)
            .any(|cc| cc == extend.to_be_bytes()));
        let rest = get(&mut tpm, &mut env, 2, 0x17b, 2);
        assert_eq!(rest[10], 1);
        assert_eq!(&rest[19..23], &0x17bu32.to_be_bytes());
        // Handles: PCRs from 20, permanent from OWNER, none transient.
        let handles = get(&mut tpm, &mut env, 1, 20, 64);
        assert_eq!(&handles[15..19], &[0, 0, 0, 4]);
        let permanent = get(&mut tpm, &mut env, 1, OWNER, 2);
        assert_eq!(permanent[10], 1);
        assert_eq!(&permanent[19..27], &[0x40, 0, 0, 1, 0x40, 0, 0, 7]);
        assert_eq!(
            &get(&mut tpm, &mut env, 1, 0x8000_0000, 8)[15..],
            &[0, 0, 0, 0]
        );
        assert_eq!(error(&get(&mut tpm, &mut env, 1, 0x0500_0000, 8)), 0x2c4);
        assert_eq!(error(&get(&mut tpm, &mut env, 99, 0, 1)), 0x1c4);
        // Algorithms: ten, so asking for eight leaves more.
        let algs = get(&mut tpm, &mut env, 0, 0, 8);
        assert_eq!(algs[10], 1);
        assert_eq!(&algs[15..19], &[0, 0, 0, 8]);
        assert_eq!(&algs[19..25], &[0, 0x06, 0, 0, 0, 2]);
        let algs = get(&mut tpm, &mut env, 0, 0x0b, 2);
        assert_eq!(
            &algs[10..],
            &[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0x0b, 0, 0, 0, 4, 0, 0x10, 0, 0, 0, 0]
        );
        let algs = get(&mut tpm, &mut env, 0, 0x23, 8);
        assert_eq!(
            &algs[15..],
            &[0, 0, 0, 2, 0, 0x23, 0, 0, 0, 9, 0, 0x43, 0, 0, 2, 2]
        );
        // Curves: P-256 alone.
        let curves = get(&mut tpm, &mut env, 8, 0, 8);
        assert_eq!(&curves[10..], &[0, 0, 0, 0, 8, 0, 0, 0, 1, 0, 3]);
        assert_eq!(&get(&mut tpm, &mut env, 8, 4, 8)[15..], &[0, 0, 0, 0]);
    }

    #[test]
    fn a_resume_keeps_pcrs_0_to_15_and_a_reset_clears_them() {
        let mut env = env();
        let mut tpm = started();
        let params = extend_params([5; 32]);
        for pcr in [4, 16] {
            assert_eq!(
                code(&exchange(
                    &mut tpm,
                    &mut env,
                    0,
                    &authorized(0x182, pcr, b"", &params)
                )),
                0
            );
        }
        let platform = authorized(0x129, PLATFORM, b"", &[0, 2, b'p', b'p']);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &platform)), 0);
        let before = pcr_read(&mut tpm, &mut env, [0x10, 0, 0]);
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(SHUTDOWN, &[0, 1]))),
            0
        );
        let mut state = [0u8; STATE_MAX];
        let len = tpm.save(&mut state).unwrap();
        let mut tpm = Tpm::restore(&state[..len]).unwrap();
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 1]))),
            0
        );
        assert_eq!(pcr_read(&mut tpm, &mut env, [0x10, 0, 0]), before);
        assert_eq!(&pcr_read(&mut tpm, &mut env, [0, 0, 1])[30..62], &[0; 32]);
        // The platform authorization came back with the resume.
        let again = authorized(0x129, PLATFORM, b"pp", &[0, 0]);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &again)), 0);
        // A second resume has nothing to resume from.
        let len = tpm.save(&mut state).unwrap();
        let mut tpm = Tpm::restore(&state[..len]).unwrap();
        assert_eq!(
            error(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 1]))),
            0x1c4
        );
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0
        );
        assert_eq!(
            &pcr_read(&mut tpm, &mut env, [0x10, 0, 0])[30..62],
            &[0; 32]
        );
    }

    #[test]
    fn a_command_after_shutdown_cancels_the_orderly_shutdown() {
        let mut env = env();
        let mut tpm = started();
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(SHUTDOWN, &[0, 1]))),
            0
        );
        assert!(tpm.persistent.orderly && tpm.persistent.saved.is_some());
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0, 1]))),
            0
        );
        assert!(!tpm.persistent.orderly && tpm.persistent.saved.is_none());
    }

    /// Power-cycles through the saved state, as a power cut does.
    fn cut(tpm: Tpm) -> Tpm {
        let mut tpm = tpm;
        let mut state = [0u8; STATE_MAX];
        let len = tpm.save(&mut state).unwrap();
        Tpm::restore(&state[..len]).unwrap()
    }

    #[test]
    fn an_unclean_stop_counts_a_failure_only_after_da_protected_use() {
        let mut env = env();
        let startup = plain(STARTUP, &[0, 0]);
        // Nothing DA-protected was authorized: a power cut counts nothing.
        let mut tpm = cut(started());
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
        assert_eq!(tpm.persistent.dictionary.failed, 0);
        // With the flag the next object authorization sets, it counts one,
        // once: Startup clears the flag.
        tpm.persistent.da_used = true;
        let mut tpm = cut(tpm);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
        assert_eq!(tpm.persistent.dictionary.failed, 1);
        assert!(!tpm.persistent.da_used);
        let mut tpm = cut(tpm);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
        assert_eq!(tpm.persistent.dictionary.failed, 1);
        // After an orderly shutdown nothing counts, and Startup clears the
        // flag Shutdown left alone.
        let shutdown = plain(SHUTDOWN, &[0, 0]);
        tpm.persistent.da_used = true;
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &shutdown)), 0);
        assert!(tpm.persistent.da_used);
        let mut tpm = cut(tpm);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
        assert_eq!(tpm.persistent.dictionary.failed, 1);
        assert!(!tpm.persistent.da_used);
        // A command after Shutdown cancels it, so a use before the
        // Shutdown still counts at the cut.
        tpm.persistent.da_used = true;
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &shutdown)), 0);
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(0x17b, &[0, 1]))),
            0
        );
        let mut tpm = cut(tpm);
        assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
        assert_eq!(tpm.persistent.dictionary.failed, 2);
    }

    #[test]
    fn an_unclean_stop_counts_nothing_without_recovery_or_at_the_limit() {
        let mut env = env();
        let startup = plain(STARTUP, &[0, 0]);
        for (recovery, failed, expected) in [(0, 0, 0), (1000, 3, 3), (1000, 2, 3)] {
            let mut tpm = started();
            tpm.persistent.dictionary.recovery = recovery;
            tpm.persistent.dictionary.failed = failed;
            tpm.persistent.da_used = true;
            let mut tpm = cut(tpm);
            assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &startup)), 0);
            assert_eq!(
                tpm.persistent.dictionary.failed, expected,
                "{recovery} {failed}"
            );
            assert!(!tpm.persistent.da_used);
        }
    }

    #[test]
    fn the_null_seed_survives_resume_and_restart_and_changes_at_reset() {
        let mut env = env();
        let mut tpm = started();
        let first = tpm.null_seed;
        let state_shutdown = plain(SHUTDOWN, &[0, 1]);
        // Resume, then Restart (Startup(CLEAR) after Shutdown(STATE)).
        for startup in [[0, 1], [0, 0]] {
            assert_eq!(code(&exchange(&mut tpm, &mut env, 0, &state_shutdown)), 0);
            tpm = cut(tpm);
            assert!(tpm.previous_orderly);
            assert_eq!(
                code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &startup))),
                0
            );
            assert_eq!(tpm.null_seed, first);
            assert!(startup_clear(&mut tpm, &mut env) & 1 << 31 != 0);
        }
        // A Reset: no saved state, and the orderly bit reports the cut.
        tpm = cut(tpm);
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 0]))),
            0
        );
        assert_ne!(tpm.null_seed, first);
        assert_eq!(startup_clear(&mut tpm, &mut env) & 1 << 31, 0);
    }

    #[test]
    fn a_resume_sets_ph_enable_and_keeps_the_other_enables() {
        let mut env = env();
        let mut tpm = started();
        for (authority, enable) in [
            (OWNER, OWNER),
            (PLATFORM, PLATFORM_NV),
            (PLATFORM, PLATFORM),
        ] {
            assert_eq!(
                code(&exchange(
                    &mut tpm,
                    &mut env,
                    0,
                    &control(authority, enable, NO)
                )),
                0
            );
        }
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(SHUTDOWN, &[0, 1]))),
            0
        );
        tpm.reset();
        assert_eq!(
            code(&exchange(&mut tpm, &mut env, 0, &plain(STARTUP, &[0, 1]))),
            0
        );
        assert_eq!(
            startup_clear(&mut tpm, &mut env) & 0xf,
            u32::from(PH_ENABLE | EH_ENABLE)
        );
    }

    #[test]
    fn saving_clears_nv_changed_and_a_fresh_tpm_has_fresh_seeds() {
        let mut env = env();
        let mut tpm = started();
        let mut state = [0u8; STATE_MAX];
        assert!(tpm.nv_changed());
        let len = tpm.save(&mut state).unwrap();
        assert!(!tpm.nv_changed());
        exchange(&mut tpm, &mut env, 0, &pcr_read_command());
        assert!(!tpm.nv_changed());
        let restored = Tpm::restore(&state[..len]).unwrap();
        assert_eq!(restored.persistent, tpm.persistent);
        let other = Tpm::manufacture(&mut Fixed { next: 99, now: 0 });
        assert_ne!(other.persistent.storage_seed, tpm.persistent.storage_seed);
        assert_eq!(Tpm::restore(&state[..len - 1]).err(), Some(Refused));
    }

    fn pcr_read_command() -> Vec<u8> {
        plain(0x17e, &[0, 0, 0, 1, 0, 0x0b, 3, 1, 0, 0])
    }
}
