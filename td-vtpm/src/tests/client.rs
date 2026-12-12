//! A TPM 2.0 client for execute-level tests, written from Part 1 over
//! td-primitives directly rather than through td-vtpm's own session code:
//! it marshals commands, computes and checks session HMACs, salts sessions
//! by ECDH and encrypts parameters, so a test states only what it asks.

#![allow(clippy::indexing_slicing, clippy::unwrap_used, clippy::panic)]

use crate::{Environment, Tpm, RESPONSE_MAX, STATE_MAX};
use td_primitives::ec::p256::SecretKey;
use td_primitives::hmac::mac;
use td_primitives::sha::{Digest, Sha256};

pub(crate) const OWNER: u32 = 0x4000_0001;
pub(crate) const NULL: u32 = 0x4000_0007;
pub(crate) const LOCKOUT: u32 = 0x4000_000a;
pub(crate) const PASSWORD: u32 = 0x4000_0009;
pub(crate) const ENDORSEMENT: u32 = 0x4000_000b;
pub(crate) const PLATFORM: u32 = 0x4000_000c;

pub(crate) const CLEAR: u32 = 0x126;
pub(crate) const CLEAR_CONTROL: u32 = 0x127;
pub(crate) const HIERARCHY_CHANGE_AUTH: u32 = 0x129;
pub(crate) const SET_PRIMARY_POLICY: u32 = 0x12e;
pub(crate) const CREATE_PRIMARY: u32 = 0x131;
pub(crate) const LOCK_RESET: u32 = 0x139;
pub(crate) const DA_PARAMETERS: u32 = 0x13a;
pub(crate) const CREATE: u32 = 0x153;
pub(crate) const LOAD: u32 = 0x157;
pub(crate) const UNSEAL: u32 = 0x15e;
pub(crate) const FLUSH_CONTEXT: u32 = 0x165;
pub(crate) const POLICY_AUTH_VALUE: u32 = 0x16b;
pub(crate) const POLICY_COMMAND_CODE: u32 = 0x16c;
pub(crate) const START_AUTH_SESSION: u32 = 0x176;
pub(crate) const GET_CAPABILITY: u32 = 0x17a;
pub(crate) const POLICY_PCR: u32 = 0x17f;
pub(crate) const PCR_EXTEND: u32 = 0x182;
pub(crate) const POLICY_GET_DIGEST: u32 = 0x189;
pub(crate) const HIERARCHY_CONTROL: u32 = 0x121;

// TPMA_OBJECT.
pub(crate) const FIXED: u32 = (1 << 1) | (1 << 4);
pub(crate) const ORIGIN: u32 = 1 << 5;
pub(crate) const USER_WITH_AUTH: u32 = 1 << 6;
pub(crate) const NO_DA: u32 = 1 << 10;
pub(crate) const RESTRICTED: u32 = 1 << 16;
pub(crate) const DECRYPT_KEY: u32 = 1 << 17;

// TPMA_SESSION.
pub(crate) const CONTINUE: u8 = 0x01;
pub(crate) const DECRYPT: u8 = 0x20;
pub(crate) const ENCRYPT: u8 = 0x40;

/// Entropy from a counter, so every draw differs, and a clock the test
/// sets.
pub(crate) struct Host {
    counter: u64,
    pub(crate) now: u64,
}

impl Environment for Host {
    fn random(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(32) {
            self.counter += 1;
            let block: [u8; 32] = Sha256::digest(&self.counter.to_be_bytes());
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
    }

    fn milliseconds(&mut self) -> u64 {
        self.now
    }
}

/// An entity a command names: its handle and its Name.
#[derive(Clone)]
pub(crate) struct Entity {
    pub(crate) handle: u32,
    pub(crate) name: Vec<u8>,
}

/// A permanent handle, whose Name is its own four bytes.
pub(crate) fn permanent(handle: u32) -> Entity {
    Entity {
        handle,
        name: handle.to_be_bytes().to_vec(),
    }
}

/// The client's side of a session.
pub(crate) struct ClientSession {
    pub(crate) handle: u32,
    pub(crate) key: Vec<u8>,
    pub(crate) nonce_tpm: Vec<u8>,
}

/// How one session in a command's authorization area is used.
pub(crate) enum Use<'a> {
    Password(&'a [u8]),
    /// An HMAC or policy session; `auth` is what extends its key: the
    /// entity's authValue for an HMAC session or after PolicyAuthValue,
    /// empty otherwise.
    Session {
        session: &'a mut ClientSession,
        auth: &'a [u8],
        attributes: u8,
    },
    /// A session whose HMAC is replaced by these bytes.
    Forged {
        session: &'a mut ClientSession,
        attributes: u8,
        hmac: &'a [u8],
    },
}

pub(crate) struct Reply {
    pub(crate) code: u32,
    pub(crate) handle: Option<u32>,
    pub(crate) params: Vec<u8>,
    pub(crate) raw: Vec<u8>,
}

impl Reply {
    #[track_caller]
    pub(crate) fn ok(self) -> Self {
        assert_eq!(self.code, 0, "TPM answered {:#x}", self.code);
        self
    }
}

pub(crate) struct Client {
    pub(crate) tpm: Tpm,
    pub(crate) host: Host,
    counter: u8,
    /// Leave the decrypt and encrypt sessions' nonces out of the first
    /// session's HMAC, as a client that ignores Part 1 would.
    pub(crate) omit_extra: bool,
    /// Send the HMAC the empty key gives rather than the empty HMAC when a
    /// session has no key and no authValue.
    pub(crate) compute_empty: bool,
}

/// `value` with its trailing zeros removed, as an authValue is kept.
fn trim(value: &[u8]) -> &[u8] {
    let end = value
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |at| at + 1);
    &value[..end]
}

pub(crate) fn sized(bytes: &[u8]) -> Vec<u8> {
    let mut out = (bytes.len() as u16).to_be_bytes().to_vec();
    out.extend_from_slice(bytes);
    out
}

pub(crate) fn kdfa(key: &[u8], label: &[u8], u: &[u8], v: &[u8]) -> [u8; 32] {
    mac::<Sha256>(
        key,
        &[
            &1u32.to_be_bytes(),
            label,
            &[0],
            u,
            v,
            &256u32.to_be_bytes(),
        ],
    )
}

fn cfb(value: &[u8], params: &mut [u8], newer: &[u8], older: &[u8], encrypt: bool) {
    let size = u16::from_be_bytes([params[0], params[1]]) as usize;
    let derived = kdfa(value, b"CFB", newer, older);
    let key: [u8; 16] = derived[..16].try_into().unwrap();
    let iv: [u8; 16] = derived[16..].try_into().unwrap();
    let body = &mut params[2..2 + size];
    if encrypt {
        td_primitives::aes128_cfb::encrypt(&key, &iv, body);
    } else {
        td_primitives::aes128_cfb::decrypt(&key, &iv, body);
    }
}

/// A session HMAC: empty when there is no key and `empty` asks for the
/// empty one, else computed, under the empty key if need be.
fn hmac(value: &[u8], parts: &[&[u8]], empty: bool) -> Vec<u8> {
    if value.is_empty() && empty {
        return Vec::new();
    }
    mac::<Sha256>(value, parts).to_vec()
}

/// A storage parent template: restricted decryption with AES-128-CFB.
pub(crate) fn storage(attributes: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0x0023u16.to_be_bytes());
    out.extend_from_slice(&0x000bu16.to_be_bytes());
    let attributes = attributes | FIXED | ORIGIN | USER_WITH_AUTH | RESTRICTED | DECRYPT_KEY;
    out.extend_from_slice(&attributes.to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    for word in [0x0006u16, 128, 0x0043, 0x0010, 0x0003, 0x0010, 0, 0] {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out
}

/// A sealed-data template with an authPolicy, perhaps empty.
pub(crate) fn sealed(attributes: u32, policy: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0x0008u16.to_be_bytes());
    out.extend_from_slice(&0x000bu16.to_be_bytes());
    out.extend_from_slice(&(attributes | FIXED).to_be_bytes());
    out.extend_from_slice(&sized(policy));
    for word in [0x0010u16, 0] {
        out.extend_from_slice(&word.to_be_bytes());
    }
    out
}

/// TPM2B_SENSITIVE_CREATE.
pub(crate) fn sensitive(auth: &[u8], data: &[u8]) -> Vec<u8> {
    let mut inner = sized(auth);
    inner.extend_from_slice(&sized(data));
    sized(&inner)
}

/// A PCR selection of SHA-256 PCRs.
pub(crate) fn selection(pcrs: &[usize]) -> Vec<u8> {
    let mut bits = [0u8; 3];
    for pcr in pcrs {
        bits[pcr / 8] |= 1 << (pcr % 8);
    }
    let mut out = 1u32.to_be_bytes().to_vec();
    out.extend_from_slice(&0x000bu16.to_be_bytes());
    out.push(3);
    out.extend_from_slice(&bits);
    out
}

/// Reads a TPM2B at `at`, returning it and where the next field starts.
pub(crate) fn take(bytes: &[u8], at: usize) -> (&[u8], usize) {
    let size = u16::from_be_bytes([bytes[at], bytes[at + 1]]) as usize;
    (&bytes[at + 2..at + 2 + size], at + 2 + size)
}

/// A loaded key: its entity and, for an ECC key, its public point.
pub(crate) struct Loaded {
    pub(crate) entity: Entity,
    pub(crate) public: Vec<u8>,
}

impl Loaded {
    pub(crate) fn point(&self) -> (&[u8], &[u8]) {
        let len = self.public.len();
        (&self.public[len - 66..len - 34], &self.public[len - 32..])
    }
}

/// What TPM2_Create returns that TPM2_Load takes.
pub(crate) struct Created {
    pub(crate) private: Vec<u8>,
    pub(crate) public: Vec<u8>,
}

impl Client {
    /// A manufactured TPM after Startup(CLEAR).
    pub(crate) fn new() -> Self {
        let mut host = Host { counter: 0, now: 0 };
        let tpm = Tpm::manufacture(&mut host);
        let mut client = Self::from_tpm(tpm, host);
        client.startup();
        client
    }

    pub(crate) fn from_tpm(tpm: Tpm, host: Host) -> Self {
        Self {
            tpm,
            host,
            counter: 0,
            omit_extra: false,
            compute_empty: false,
        }
    }

    pub(crate) fn startup(&mut self) {
        let reply = self.call(0x144, &[], &mut [], &0u16.to_be_bytes(), false);
        assert_eq!(reply.code, 0);
    }

    /// The TPM's state, as td-vmm would keep it across a power cycle.
    pub(crate) fn save(&mut self) -> Vec<u8> {
        let mut out = [0u8; STATE_MAX];
        let len = self.tpm.save(&mut out).unwrap();
        out[..len].to_vec()
    }

    fn nonce(&mut self) -> Vec<u8> {
        self.counter = self.counter.wrapping_add(1);
        vec![self.counter; 16]
    }

    /// Sends one command and checks the response's session HMACs.
    pub(crate) fn call(
        &mut self,
        code: u32,
        entities: &[&Entity],
        uses: &mut [Use<'_>],
        params: &[u8],
        returns_handle: bool,
    ) -> Reply {
        let mut params = params.to_vec();
        let mut cp = Sha256::new();
        cp.update(&code.to_be_bytes());
        let mut callers = Vec::new();
        for _ in uses.iter() {
            callers.push(self.nonce());
        }
        // Encrypt the first parameter before hashing it.
        for (use_, caller) in uses.iter().zip(&callers) {
            if let Use::Session {
                session,
                auth,
                attributes,
            } = use_
            {
                if attributes & DECRYPT != 0 {
                    let value = [&session.key[..], trim(auth)].concat();
                    cfb(&value, &mut params, caller, &session.nonce_tpm, true);
                }
            }
        }
        for entity in entities {
            cp.update(&entity.name);
        }
        cp.update(&params);
        let cp_hash: [u8; 32] = cp.finalize();
        let crypt_nonce = |bit: u8| {
            uses.iter().enumerate().find_map(|(at, use_)| match use_ {
                Use::Session {
                    session,
                    attributes,
                    ..
                } if attributes & bit != 0 => Some((at, session.nonce_tpm.clone())),
                _ => None,
            })
        };
        let decrypt = crypt_nonce(DECRYPT);
        let encrypt = crypt_nonce(ENCRYPT);
        let mut extra = Vec::new();
        if !self.omit_extra {
            if let Some((at, nonce)) = &decrypt {
                if *at != 0 {
                    extra.extend_from_slice(nonce);
                }
            }
            if let Some((at, nonce)) = &encrypt {
                if *at != 0 && Some(*at) != decrypt.as_ref().map(|d| d.0) {
                    extra.extend_from_slice(nonce);
                }
            }
        }
        let mut area = Vec::new();
        for (n, (use_, caller)) in uses.iter().zip(&callers).enumerate() {
            match use_ {
                Use::Password(password) => {
                    area.extend_from_slice(&PASSWORD.to_be_bytes());
                    area.extend_from_slice(&[0, 0, CONTINUE]);
                    area.extend_from_slice(&sized(password));
                }
                Use::Session {
                    session,
                    auth,
                    attributes,
                } => {
                    let value = [&session.key[..], trim(auth)].concat();
                    let first = if n == 0 { &extra[..] } else { &[] };
                    let tag = hmac(
                        &value,
                        &[&cp_hash, caller, &session.nonce_tpm, first, &[*attributes]],
                        !self.compute_empty,
                    );
                    area.extend_from_slice(&session.handle.to_be_bytes());
                    area.extend_from_slice(&sized(caller));
                    area.push(*attributes);
                    area.extend_from_slice(&sized(&tag));
                }
                Use::Forged {
                    session,
                    attributes,
                    hmac,
                } => {
                    area.extend_from_slice(&session.handle.to_be_bytes());
                    area.extend_from_slice(&sized(caller));
                    area.push(*attributes);
                    area.extend_from_slice(&sized(hmac));
                }
            }
        }
        let mut command = Vec::new();
        let tag: u16 = if uses.is_empty() { 0x8001 } else { 0x8002 };
        command.extend_from_slice(&tag.to_be_bytes());
        command.extend_from_slice(&[0; 4]);
        command.extend_from_slice(&code.to_be_bytes());
        for entity in entities {
            command.extend_from_slice(&entity.handle.to_be_bytes());
        }
        if !uses.is_empty() {
            command.extend_from_slice(&(area.len() as u32).to_be_bytes());
            command.extend_from_slice(&area);
        }
        command.extend_from_slice(&params);
        let size = command.len() as u32;
        command[2..6].copy_from_slice(&size.to_be_bytes());

        let mut response = [0u8; RESPONSE_MAX];
        let len = self.tpm.execute(&mut self.host, 0, &command, &mut response);
        let raw = response[..len].to_vec();
        let rc = u32::from_be_bytes(raw[6..10].try_into().unwrap());
        if rc != 0 {
            assert_eq!(len, 10);
            return Reply {
                code: rc,
                handle: None,
                params: Vec::new(),
                raw,
            };
        }
        let mut at = 10;
        let handle = returns_handle.then(|| {
            at += 4;
            u32::from_be_bytes(raw[10..14].try_into().unwrap())
        });
        if uses.is_empty() {
            return Reply {
                code: 0,
                handle,
                params: raw[at..].to_vec(),
                raw,
            };
        }
        let params_len = u32::from_be_bytes(raw[at..at + 4].try_into().unwrap()) as usize;
        at += 4;
        let mut out_params = raw[at..at + params_len].to_vec();
        let rp_hash: [u8; 32] =
            Sha256::digest(&[&[0u8; 4][..], &code.to_be_bytes(), &out_params].concat());
        let mut at = at + params_len;
        for (use_, caller) in uses.iter_mut().zip(&callers) {
            let (nonce, next) = take(&raw, at);
            let nonce = nonce.to_vec();
            let attributes = raw[next];
            let (tag, next) = take(&raw, next + 1);
            at = next;
            match use_ {
                Use::Password(_) => {
                    assert!(nonce.is_empty() && tag.is_empty() && attributes == CONTINUE);
                }
                Use::Session {
                    session,
                    auth,
                    attributes: sent,
                } => {
                    assert_eq!(attributes, *sent);
                    let value = [&session.key[..], trim(auth)].concat();
                    let parts: [&[u8]; 4] = [&rp_hash, &nonce, caller, &[attributes]];
                    // Empty only when the command's HMAC was.
                    let expected = hmac(&value, &parts, !self.compute_empty);
                    assert_eq!(tag, &expected[..], "response HMAC");
                    if attributes & ENCRYPT != 0 {
                        cfb(&value, &mut out_params, &nonce, caller, false);
                    }
                    session.nonce_tpm = nonce;
                }
                Use::Forged { session, .. } => session.nonce_tpm = nonce,
            }
        }
        assert_eq!(at, raw.len());
        Reply {
            code: 0,
            handle,
            params: out_params,
            raw,
        }
    }

    /// TPM2_CreatePrimary under `hierarchy`, authorized by an empty
    /// password.
    pub(crate) fn primary(&mut self, hierarchy: u32, template: &[u8], auth: &[u8]) -> Reply {
        let mut params = sensitive(auth, &[]);
        params.extend_from_slice(&sized(template));
        params.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        self.call(
            CREATE_PRIMARY,
            &[&permanent(hierarchy)],
            &mut [Use::Password(b"")],
            &params,
            true,
        )
    }

    /// A storage primary in the owner hierarchy.
    pub(crate) fn storage_primary(&mut self, attributes: u32, auth: &[u8]) -> Loaded {
        let reply = self.primary(OWNER, &storage(attributes), auth).ok();
        loaded_primary(reply)
    }

    /// TPM2_Create of sealed `data` under `parent`, authorized by `use_`.
    pub(crate) fn create_with(
        &mut self,
        parent: &Entity,
        use_: Use<'_>,
        template: &[u8],
        auth: &[u8],
        data: &[u8],
    ) -> Reply {
        let mut params = sensitive(auth, data);
        params.extend_from_slice(&sized(template));
        params.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        self.call(CREATE, &[parent], &mut [use_], &params, false)
    }

    pub(crate) fn create(
        &mut self,
        parent: &Loaded,
        template: &[u8],
        auth: &[u8],
        data: &[u8],
    ) -> Created {
        let entity = parent.entity.clone();
        let reply = self
            .create_with(&entity, Use::Password(b""), template, auth, data)
            .ok();
        created(&reply.params)
    }

    pub(crate) fn load_reply(&mut self, parent: &Loaded, created: &Created) -> Reply {
        let mut params = sized(&created.private);
        params.extend_from_slice(&sized(&created.public));
        let entity = parent.entity.clone();
        self.call(LOAD, &[&entity], &mut [Use::Password(b"")], &params, true)
    }

    pub(crate) fn load(&mut self, parent: &Loaded, created: &Created) -> Loaded {
        let reply = self.load_reply(parent, created).ok();
        Loaded {
            entity: Entity {
                handle: reply.handle.unwrap(),
                name: take(&reply.params, 0).0.to_vec(),
            },
            public: created.public.clone(),
        }
    }

    pub(crate) fn unseal(&mut self, item: &Loaded, use_: Use<'_>) -> Reply {
        let entity = item.entity.clone();
        self.call(UNSEAL, &[&entity], &mut [use_], &[], false)
    }

    pub(crate) fn flush(&mut self, handle: u32) -> Reply {
        self.call(FLUSH_CONTEXT, &[], &mut [], &handle.to_be_bytes(), false)
    }

    /// TPM2_StartAuthSession, salted by ECDH to `salt_key` when given,
    /// with AES-128-CFB when `symmetric`.
    pub(crate) fn start(
        &mut self,
        kind: u8,
        salt_key: Option<&Loaded>,
        symmetric: bool,
    ) -> Result<ClientSession, u32> {
        let caller = vec![0xc0 ^ self.counter; 16];
        self.counter = self.counter.wrapping_add(1);
        let (key_entity, encrypted, salt) = match salt_key {
            Some(key) => {
                let ephemeral = SecretKey::from_bytes(&[0x11 ^ self.counter; 32]).unwrap();
                let public = ephemeral.public_key().unwrap();
                let (x, y) = key.point();
                let peer = [&[4u8][..], x, y].concat();
                let z = ephemeral.agree(&peer).unwrap();
                let salt: [u8; 32] = Sha256::digest(
                    &[&1u32.to_be_bytes()[..], &z, b"SECRET\0", &public[1..33], x].concat(),
                );
                let mut point = sized(&public[1..33]);
                point.extend_from_slice(&sized(&public[33..65]));
                (key.entity.clone(), point, Some(salt))
            }
            None => (permanent(NULL), Vec::new(), None),
        };
        let mut params = sized(&caller);
        params.extend_from_slice(&sized(&encrypted));
        params.push(kind);
        if symmetric {
            for word in [0x0006u16, 128, 0x0043] {
                params.extend_from_slice(&word.to_be_bytes());
            }
        } else {
            params.extend_from_slice(&0x0010u16.to_be_bytes());
        }
        params.extend_from_slice(&0x000bu16.to_be_bytes());
        let reply = self.call(
            START_AUTH_SESSION,
            &[&key_entity, &permanent(NULL)],
            &mut [],
            &params,
            true,
        );
        if reply.code != 0 {
            return Err(reply.code);
        }
        let nonce_tpm = take(&reply.params, 0).0.to_vec();
        let key = match salt {
            Some(salt) => kdfa(&salt, b"ATH", &nonce_tpm, &caller).to_vec(),
            None => Vec::new(),
        };
        Ok(ClientSession {
            handle: reply.handle.unwrap(),
            key,
            nonce_tpm,
        })
    }

    pub(crate) fn policy_pcr(&mut self, session: &ClientSession, pcrs: &[usize]) -> Reply {
        let mut params = sized(&[]);
        params.extend_from_slice(&selection(pcrs));
        self.call(
            POLICY_PCR,
            &[&policy_entity(session)],
            &mut [],
            &params,
            false,
        )
    }

    pub(crate) fn policy_command_code(&mut self, session: &ClientSession, code: u32) -> Reply {
        let entity = policy_entity(session);
        self.call(
            POLICY_COMMAND_CODE,
            &[&entity],
            &mut [],
            &code.to_be_bytes(),
            false,
        )
    }

    pub(crate) fn policy_auth_value(&mut self, session: &ClientSession) -> Reply {
        let entity = policy_entity(session);
        self.call(POLICY_AUTH_VALUE, &[&entity], &mut [], &[], false)
    }

    pub(crate) fn policy_digest(&mut self, session: &ClientSession) -> Vec<u8> {
        let entity = policy_entity(session);
        let reply = self
            .call(POLICY_GET_DIGEST, &[&entity], &mut [], &[], false)
            .ok();
        take(&reply.params, 0).0.to_vec()
    }

    pub(crate) fn extend(&mut self, pcr: u32, digest: [u8; 32]) {
        let mut params = 1u32.to_be_bytes().to_vec();
        params.extend_from_slice(&0x000bu16.to_be_bytes());
        params.extend_from_slice(&digest);
        self.call(
            PCR_EXTEND,
            &[&permanent(pcr)],
            &mut [Use::Password(b"")],
            &params,
            false,
        )
        .ok();
    }

    /// TPM2_ContextSave: the context's bytes as ContextLoad takes them.
    pub(crate) fn context_save(&mut self, handle: u32) -> Result<Vec<u8>, u32> {
        let reply = self.call(0x162, &[&permanent(handle)], &mut [], &[], false);
        match reply.code {
            0 => Ok(reply.params),
            code => Err(code),
        }
    }

    /// TPM2_ContextLoad of bytes ContextSave gave.
    pub(crate) fn context_load(&mut self, context: &[u8]) -> Reply {
        self.call(0x161, &[], &mut [], context, true)
    }

    /// A command on the lockout or platform hierarchy under a password.
    pub(crate) fn hierarchy_call(
        &mut self,
        code: u32,
        hierarchy: u32,
        password: &[u8],
        params: &[u8],
    ) -> Reply {
        let entity = permanent(hierarchy);
        let uses = &mut [Use::Password(password)];
        self.call(code, &[&entity], uses, params, false)
    }

    /// TPM2_DictionaryAttackParameters under an empty lockout password.
    pub(crate) fn da_parameters(&mut self, max: u32, recovery: u32, lockout_recovery: u32) {
        let mut params = max.to_be_bytes().to_vec();
        params.extend_from_slice(&recovery.to_be_bytes());
        params.extend_from_slice(&lockout_recovery.to_be_bytes());
        self.hierarchy_call(DA_PARAMETERS, LOCKOUT, b"", &params)
            .ok();
    }

    /// One TPM property's value.
    pub(crate) fn property(&mut self, id: u32) -> u32 {
        let mut params = 6u32.to_be_bytes().to_vec();
        params.extend_from_slice(&id.to_be_bytes());
        params.extend_from_slice(&1u32.to_be_bytes());
        let reply = self.call(GET_CAPABILITY, &[], &mut [], &params, false).ok();
        assert_eq!(&reply.params[9..13], &id.to_be_bytes());
        u32::from_be_bytes(reply.params[13..17].try_into().unwrap())
    }

    /// GetCapability(HANDLES) from `first`.
    pub(crate) fn handles(&mut self, first: u32) -> Vec<u32> {
        let mut params = 1u32.to_be_bytes().to_vec();
        params.extend_from_slice(&first.to_be_bytes());
        params.extend_from_slice(&8u32.to_be_bytes());
        let reply = self.call(GET_CAPABILITY, &[], &mut [], &params, false).ok();
        reply.params[9..]
            .chunks(4)
            .map(|chunk| u32::from_be_bytes(chunk.try_into().unwrap()))
            .collect()
    }
}

/// A session handle as the entity a policy command names.
pub(crate) fn policy_entity(session: &ClientSession) -> Entity {
    permanent(session.handle)
}

pub(crate) fn loaded_primary(reply: Reply) -> Loaded {
    let (public, mut at) = take(&reply.params, 0);
    let public = public.to_vec();
    for _ in 0..2 {
        at = take(&reply.params, at).1;
    }
    at += 6;
    at = take(&reply.params, at).1;
    let (name, _) = take(&reply.params, at);
    Loaded {
        entity: Entity {
            handle: reply.handle.unwrap(),
            name: name.to_vec(),
        },
        public,
    }
}

pub(crate) fn created(params: &[u8]) -> Created {
    let (private, at) = take(params, 0);
    let (public, _) = take(params, at);
    Created {
        private: private.to_vec(),
        public: public.to_vec(),
    }
}

/// The SHA-256 policy digest a trial would reach from `assertions`, each
/// one command code and its arguments.
pub(crate) fn policy(assertions: &[&[u8]]) -> Vec<u8> {
    let mut digest = [0u8; 32];
    for assertion in assertions {
        digest = Sha256::digest(&[&digest[..], assertion].concat());
    }
    digest.to_vec()
}
