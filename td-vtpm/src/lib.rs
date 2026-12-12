//! td's own TPM 2.0 (td-vtpm/DESIGN.md).

mod capability;
mod pcr;
mod rc;
mod state;
mod wire;

pub use state::STATE_MAX;
use state::{Auth, Dictionary, Persistent, Saved, SEED};
use wire::{Reader, Writer};

/// The longest command and response.
pub const COMMAND_MAX: usize = 4096;
pub const RESPONSE_MAX: usize = 4096;

pub(crate) const DIGEST: usize = 32;
pub(crate) const PCRS: usize = 24;
/// PCRs 0 to 15 survive a TPM Resume.
pub(crate) const PCRS_KEPT: usize = 16;

const NO_SESSIONS: u16 = 0x8001;
const SESSIONS: u16 = 0x8002;
const SESSIONS_MAX: usize = 3;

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
    bank: pcr::Bank,
    platform_auth: Auth,
    pub(crate) enables: u8,
    null_seed: [u8; SEED],
    /// When the lockout authorization's recovery timer started.
    lockout_since: u64,
    /// Whether the power cycle before this one ended in `Shutdown`, as
    /// TPMA_STARTUP_CLEAR's `orderly` reports it.
    pub(crate) previous_orderly: bool,
    nv_changed: bool,
}

impl Tpm {
    /// A new TPM: fresh seeds, empty authorizations, default parameters.
    pub fn manufacture(env: &mut dyn Environment) -> Self {
        let mut seeds = [[0; SEED]; 3];
        for seed in &mut seeds {
            env.random(seed);
        }
        let [endorsement_seed, storage_seed, platform_seed] = seeds;
        Self::from_persistent(Persistent {
            endorsement_seed,
            storage_seed,
            platform_seed,
            owner_auth: Auth::EMPTY,
            endorsement_auth: Auth::EMPTY,
            lockout_auth: Auth::EMPTY,
            dictionary: Dictionary::DEFAULT,
            lockout_disabled: false,
            orderly: true,
            da_used: false,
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
            nv_changed: true,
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
        td_primitives::ct::zero(&mut self.null_seed);
        self.lockout_since = 0;
        self.previous_orderly = self.persistent.orderly;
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
        if tag != NO_SESSIONS && tag != SESSIONS {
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
        let mut handles = [0u32; 1];
        for (n, handle) in handles.iter_mut().take(spec.handles).enumerate() {
            *handle = input.u32().ok_or(rc::handle(rc::INSUFFICIENT, n + 1))?;
        }
        let handles = handles.get(..spec.handles).ok_or(rc::FAILURE)?;
        for (n, handle) in handles.iter().enumerate() {
            self.check_handle(spec.kind, *handle, n + 1)?;
        }
        let mut sessions = [Session::default(); SESSIONS_MAX];
        let mut session_count = 0;
        if tag == SESSIONS {
            let area_len = input.u32().ok_or(rc::AUTHSIZE)? as usize;
            let mut area = Reader::new(input.take(area_len).ok_or(rc::AUTHSIZE)?);
            while !area.is_empty() {
                let session = sessions.get_mut(session_count).ok_or(rc::AUTHSIZE)?;
                *session = Session::read(&mut area).ok_or(rc::AUTHSIZE)?;
                session_count += 1;
            }
            if session_count == 0 {
                return Err(rc::AUTHSIZE);
            }
        }
        let sessions = sessions.get(..session_count).ok_or(rc::FAILURE)?;
        if sessions.len() < spec.authorized {
            return Err(rc::AUTH_MISSING);
        }
        for (n, session) in sessions.iter().enumerate() {
            if session.handle != PASSWORD {
                return Err(rc::session(rc::HANDLE, n + 1));
            }
            if n >= spec.authorized {
                return Err(rc::AUTH_CONTEXT);
            }
            if !session.nonce_empty {
                return Err(rc::session(rc::NONCE, n + 1));
            }
        }
        for (n, (handle, session)) in handles.iter().zip(sessions).enumerate() {
            self.authorize(env, *handle, session.value, n + 1)?;
        }
        if self.shut_down && code != SHUTDOWN {
            // Anything run after Shutdown means the TPM did not stop there.
            self.persistent.orderly = false;
            self.persistent.saved = None;
            self.shut_down = false;
            self.nv_changed = true;
        }

        let mut out = Writer::new(response);
        let fail = rc::FAILURE;
        out.u16(tag).ok_or(fail)?;
        out.u32(0).ok_or(fail)?;
        out.u32(rc::SUCCESS).ok_or(fail)?;
        let parameter_size_at = out.len();
        if tag == SESSIONS {
            out.u32(0).ok_or(fail)?;
        }
        let parameters = out.len();
        let mut call = Call {
            env,
            locality,
            handles,
            params: input,
            out: &mut out,
        };
        (spec.run)(self, &mut call)?;
        if tag == SESSIONS {
            let size = u32::try_from(out.len() - parameters).map_err(|_| fail)?;
            out.put_u32(parameter_size_at, size).ok_or(fail)?;
            for _ in sessions {
                // A password session answers an empty nonce, continueSession, an empty HMAC.
                out.bytes(&[0, 0, 1, 0, 0]).ok_or(fail)?;
            }
        }
        let len = out.len();
        out.put_u32(2, u32::try_from(len).map_err(|_| fail)?)
            .ok_or(fail)?;
        Ok(len)
    }

    /// Checks a handle's type for the command and its hierarchy's enable.
    fn check_handle(&self, kind: Handles, handle: u32, n: usize) -> Result<(), u32> {
        let allowed = match kind {
            Handles::None => false,
            Handles::Pcr => handle < PCRS as u32 || handle == NULL,
            Handles::Hierarchy => matches!(handle, OWNER | ENDORSEMENT | PLATFORM),
            Handles::HierarchyAuth => matches!(handle, LOCKOUT | OWNER | ENDORSEMENT | PLATFORM),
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

    /// A password session's check of one handle's authorization value.
    /// Only the lockout hierarchy is protected from dictionary attack.
    fn authorize(
        &mut self,
        env: &mut dyn Environment,
        handle: u32,
        presented: &[u8],
        n: usize,
    ) -> Result<(), u32> {
        let matches = match handle {
            OWNER => self.persistent.owner_auth.matches(presented),
            ENDORSEMENT => self.persistent.endorsement_auth.matches(presented),
            PLATFORM => self.platform_auth.matches(presented),
            LOCKOUT => {
                let now = env.milliseconds();
                if self.persistent.lockout_disabled {
                    let recovery = u64::from(self.persistent.dictionary.lockout_recovery) * 1000;
                    if recovery == 0 || now.saturating_sub(self.lockout_since) < recovery {
                        return Err(rc::LOCKOUT);
                    }
                    self.persistent.lockout_disabled = false;
                    self.nv_changed = true;
                }
                if self.persistent.lockout_auth.matches(presented) {
                    return Ok(());
                }
                self.persistent.lockout_disabled = true;
                self.lockout_since = now;
                self.nv_changed = true;
                return Err(rc::session(rc::AUTH_FAIL, n));
            }
            _ => Auth::EMPTY.matches(presented),
        };
        if matches {
            Ok(())
        } else {
            Err(rc::session(rc::BAD_AUTH, n))
        }
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        td_primitives::ct::zero(&mut self.null_seed);
    }
}

#[derive(Clone, Copy, Default)]
struct Session<'a> {
    handle: u32,
    nonce_empty: bool,
    /// The HMAC field, which a password session fills with the value itself.
    value: &'a [u8],
}

impl<'a> Session<'a> {
    fn read(area: &mut Reader<'a>) -> Option<Self> {
        let handle = area.u32()?;
        let nonce = area.sized()?;
        area.u8()?;
        let value = area.sized()?;
        Some(Self {
            handle,
            nonce_empty: nonce.is_empty(),
            value,
        })
    }
}

/// What a command body reads and writes.
struct Call<'a, 'b> {
    env: &'a mut dyn Environment,
    locality: u8,
    handles: &'a [u32],
    params: Reader<'a>,
    out: &'a mut Writer<'b>,
}

impl Call<'_, '_> {
    /// The command's parameters are exhausted.
    fn done(&self, n: usize) -> Result<(), u32> {
        if self.params.is_empty() {
            Ok(())
        } else {
            Err(rc::parameter(rc::SIZE, n))
        }
    }
}

#[derive(Clone, Copy)]
enum Handles {
    None,
    Pcr,
    Hierarchy,
    HierarchyAuth,
}

pub(crate) struct Command {
    pub(crate) code: u32,
    handles: usize,
    kind: Handles,
    authorized: usize,
    /// TPMA_CC's `nv`, `extensive`, `flushed` and `rHandle` bits, as the
    /// reference implementation's command attribute table gives them.
    flags: u32,
    run: fn(&mut Tpm, &mut Call<'_, '_>) -> Result<(), u32>,
}

/// TPMA_CC (Part 2, "TPMA_CC"): the command may write NV, or may flush
/// many objects.
const NV: u32 = 1 << 22;
const EXTENSIVE: u32 = 1 << 23;

impl Command {
    /// TPMA_CC: the index, the flags and `cHandles`.
    pub(crate) fn attributes(&self) -> u32 {
        (self.code & 0xffff) | self.flags | ((self.handles as u32) << 25)
    }
}

const STARTUP: u32 = 0x144;
const SHUTDOWN: u32 = 0x145;

/// Every command, in increasing order of its code.
pub(crate) const COMMANDS: &[Command] = &[
    command(0x121, Handles::Hierarchy, NV | EXTENSIVE, hierarchy_control),
    command(0x129, Handles::HierarchyAuth, NV, hierarchy_change_auth),
    command(0x142, Handles::None, NV, incremental_self_test),
    command(0x143, Handles::None, NV, self_test),
    command(STARTUP, Handles::None, NV, startup),
    command(SHUTDOWN, Handles::None, NV, shutdown),
    command(0x17a, Handles::None, 0, get_capability),
    command(0x17b, Handles::None, 0, get_random),
    command(0x17c, Handles::None, 0, get_test_result),
    command(0x17e, Handles::None, 0, pcr_read),
    command(0x182, Handles::Pcr, NV, pcr_extend),
];

const fn command(
    code: u32,
    kind: Handles,
    flags: u32,
    run: fn(&mut Tpm, &mut Call<'_, '_>) -> Result<(), u32>,
) -> Command {
    let handles = match kind {
        Handles::None => 0,
        _ => 1,
    };
    Command {
        code,
        handles,
        kind,
        authorized: handles,
        flags,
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
    tpm.lockout_since = call.env.milliseconds();
    state.orderly = false;
    state.saved = None;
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
            error(&exchange(&mut tpm, &mut env, 0, &plain(0x131, &[]))),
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
        // Algorithms: SHA-256 as a hash.
        let algs = get(&mut tpm, &mut env, 0, 0, 8);
        assert_eq!(
            &algs[10..],
            &[0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0x0b, 0, 0, 0, 4]
        );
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
