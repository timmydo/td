//! Bounded portable envelope. Token authorization and persistence are adapters.

#[path = "portable_events.rs"]
pub(super) mod events;
#[path = "portable_host.rs"]
pub(super) mod host;
#[path = "portable_lifecycle.rs"]
pub(super) mod lifecycle;
#[path = "portable_notebook.rs"]
pub(super) mod notebook;
#[path = "portable_pass.rs"]
pub mod pass;
#[path = "portable_store.rs"]
pub(super) mod storage;

#[path = "portable_service.rs"]
pub(super) mod service;
#[path = "portable_service_tokens.rs"]
mod service_tokens;
#[path = "portable_token_operation.rs"]
pub(super) mod token_operation;

use super::{crypto, fido_p256::PublicKey};
use std::collections::BTreeSet;
use std::io::Read;

type Result<T> = std::result::Result<T, String>;

const MAGIC: &[u8; 8] = b"TDVAULT2";
const WRAP: &[u8] = b"td-secret/portable/wrap/v2";
const SLOT: &[u8] = b"td-secret/portable/slot/v2\0";
const BODY: &[u8] = b"td-secret/portable/body/v2\0";
/// With `MAX_PLAIN`, which bounds what is held in memory, 256 bytes an
/// entry; the format counts entries in 32 bits. An earlier version refuses
/// a notebook of more than 1,024 and leaves it as it is.
const MAX_ENTRIES: usize = 16 * 1024;
const MAX_TITLE: usize = 512;
const MAX_BODY: usize = 64 * 1024;
const MAX_PASSWORD: usize = 4096;
const MAX_BINDINGS: usize = 16;
const CREDENTIAL_EXTENSION: &[u8; 8] = b"TDCRED01";

pub use crate::notebook_wire::MailBinding;

const MAX_PLAIN: usize = 4 * 1024 * 1024;
const MAX_SLOTS: usize = 8;
const MAX_CREDENTIAL: usize = 1024;
const KEY_BYTES: usize = 77;
const MAX_SLOT: usize = 3 + MAX_CREDENTIAL + KEY_BYTES + 32 + 12 + 48;
const MAX_ENVELOPE: usize = MAX_PLAIN + 16 + 65 + MAX_SLOTS * MAX_SLOT;

// Neither secret owner implements Debug or Clone.
pub(super) struct Secret32([u8; 32]);

impl Drop for Secret32 {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

struct Plaintext(Vec<u8>);

impl Drop for Plaintext {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Primary = 1,
    Backup = 2,
}

impl Role {
    fn decode(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::Primary),
            2 => Ok(Self::Backup),
            _ => Err("invalid portable key role".into()),
        }
    }
}

/// What recovers a key's secret: a security key's hmac-secret, or the
/// sealed object of one computer's TPM (td trusted mode only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    SecurityKey = 0,
    Computer = 1,
}

impl Kind {
    pub fn decode(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::SecurityKey),
            1 => Ok(Self::Computer),
            _ => Err("invalid portable key kind".into()),
        }
    }
}

/// A slot's public means to its secret: a security key's credential key
/// and hmac-secret salt, or nothing beyond the credential, which for a
/// computer is its TPM's sealed object (`Sealed`).
#[derive(Clone)]
pub(super) enum Factor {
    SecurityKey {
        key: VerificationKey,
        salt: [u8; 32],
    },
    Computer,
}

impl Factor {
    pub fn kind(&self) -> Kind {
        match self {
            Self::SecurityKey { .. } => Kind::SecurityKey,
            Self::Computer => Kind::Computer,
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::SecurityKey { key: a, salt: x }, Self::SecurityKey { key: b, salt: y }) => {
                a.cose() == b.cose() && x == y
            }
            (Self::Computer, Self::Computer) => true,
            _ => false,
        }
    }
}

/// A computer key's credential: its TPM's sealed object under the storage
/// primary the boot selector proved, with the salt of the PIN's authValue.
const COMPUTER: &[u8; 8] = b"TDNBTPM1";
pub(super) const PRIMARY_NAME: usize = 34;

/// A computer key's credential, parsed: borrowed, holding no secret.
pub(super) struct Sealed<'a> {
    pub primary: &'a [u8; PRIMARY_NAME],
    pub salt: &'a [u8; 32],
    pub public: &'a [u8],
    pub private: &'a [u8],
}

impl<'a> Sealed<'a> {
    pub fn decode(credential: &'a [u8]) -> Result<Self> {
        if credential.len() > MAX_CREDENTIAL {
            return Err("oversized computer key".into());
        }
        let mut reader = Reader(credential);
        if reader.take(8)? != COMPUTER {
            return Err("invalid computer key".into());
        }
        let primary: &[u8; PRIMARY_NAME] = reader
            .take(PRIMARY_NAME)?
            .try_into()
            .map_err(|_| "short computer key primary")?;
        if primary.get(..2) != Some(&[0, 11]) {
            return Err("invalid computer key primary".into());
        }
        let salt: &[u8; 32] = reader
            .take(32)?
            .try_into()
            .map_err(|_| "short computer key salt")?;
        let public = sealed_blob(&mut reader)?;
        let private = sealed_blob(&mut reader)?;
        reader.end()?;
        Ok(Self {
            primary,
            salt,
            public,
            private,
        })
    }

    /// The encoding's length: each object present and counted in two
    /// bytes, the whole within a credential's bound.
    pub fn encoded_len(&self) -> Result<usize> {
        let mut len = COMPUTER.len() + PRIMARY_NAME + self.salt.len();
        for blob in [self.public, self.private] {
            sealed_size(blob)?;
            len += 2 + blob.len();
        }
        if len > MAX_CREDENTIAL {
            return Err("oversized computer key".into());
        }
        Ok(len)
    }

    /// Hands the encoding, `encoded_len` bytes, to `put` in order, so the
    /// caller owns where it goes.
    pub fn write(&self, put: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        self.encoded_len()?;
        put(COMPUTER)?;
        put(self.primary)?;
        put(self.salt)?;
        for blob in [self.public, self.private] {
            put(&sealed_size(blob)?.to_be_bytes())?;
            put(blob)?;
        }
        Ok(())
    }
}

/// The storage primary Names of a vault's computer keys, on the stack: a
/// vault holds at most one key of each computer's TPM.
#[derive(Clone, Copy)]
pub(super) struct Computers {
    names: [[u8; PRIMARY_NAME]; MAX_SLOTS],
    count: usize,
}

impl Computers {
    pub const NONE: Self = Self {
        names: [[0; PRIMARY_NAME]; MAX_SLOTS],
        count: 0,
    };

    /// Adds the primary of a key of `kind`, a computer's sealed object;
    /// a security key adds nothing. A second key of one computer, or a
    /// ninth computer, is refused.
    pub fn add(&mut self, kind: Kind, credential: &[u8]) -> Result<()> {
        if kind != Kind::Computer {
            return Ok(());
        }
        self.hold(Sealed::decode(credential)?.primary)
    }

    /// Adds one computer's primary Name, refusing it a second time.
    pub fn hold(&mut self, name: &[u8; PRIMARY_NAME]) -> Result<()> {
        if self.contains(name) {
            return Err("a vault holds one key of each computer's TPM".into());
        }
        let slot = self
            .names
            .get_mut(self.count)
            .ok_or("a vault holds at most eight keys")?;
        *slot = *name;
        self.count += 1;
        Ok(())
    }

    pub fn contains(&self, name: &[u8; PRIMARY_NAME]) -> bool {
        self.names().contains(name)
    }

    pub fn names(&self) -> &[[u8; PRIMARY_NAME]] {
        self.names.get(..self.count).unwrap_or_default()
    }
}

fn sealed_size(blob: &[u8]) -> Result<u16> {
    u16::try_from(blob.len())
        .ok()
        .filter(|size| *size != 0)
        .ok_or_else(|| "invalid computer key object".into())
}

fn sealed_blob<'a>(reader: &mut Reader<'a>) -> Result<&'a [u8]> {
    let size = usize::from(u16::from_be_bytes(reader.array()?));
    if size == 0 {
        return Err("empty computer key object".into());
    }
    reader.take(size)
}

pub(super) struct Entry {
    pub id: [u8; 16],
    pub revision: u64,
    title: String,
    body: Vec<u8>,
    password: Option<Vec<u8>>,
    bindings: Vec<MailBinding>,
}

impl Entry {
    pub fn new(id: [u8; 16], revision: u64, title: String, body: Vec<u8>) -> Self {
        Self {
            id,
            revision,
            title,
            body,
            password: None,
            bindings: Vec::new(),
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn password(&self) -> Option<&[u8]> {
        self.password.as_deref()
    }
    pub fn bindings(&self) -> &[MailBinding] {
        &self.bindings
    }

    pub fn copy(&self) -> Self {
        Self {
            id: self.id,
            revision: self.revision,
            title: self.title.clone(),
            body: self.body.clone(),
            password: self.password.clone(),
            bindings: self.bindings.clone(),
        }
    }

    pub fn replace_password(&mut self, password: Option<Vec<u8>>) {
        if let Some(mut old) = self.password.take() {
            old.fill(0);
            std::hint::black_box(&mut old);
        }
        self.password = password;
        if self.password.is_none() {
            self.bindings.clear();
        }
    }

    pub fn set_binding(&mut self, binding: MailBinding, allow: bool) -> Result<()> {
        if let Some(index) = self.bindings.iter().position(|old| old == &binding) {
            if !allow {
                self.bindings.remove(index);
            }
        } else if allow {
            if self.password.is_none() || self.bindings.len() >= MAX_BINDINGS {
                return Err("credential missing or binding limit reached".into());
            }
            self.bindings.push(binding);
            self.bindings.sort();
        }
        Ok(())
    }

    pub fn replace_text(&mut self, title: String, body: Vec<u8>) {
        self.clear_text();
        self.title = title;
        self.body = body;
    }

    fn clear_text(&mut self) {
        let mut title = std::mem::take(&mut self.title).into_bytes();
        title.fill(0);
        self.body.fill(0);
        // Keeps the clearing from being removed as a dead store.
        std::hint::black_box(&mut title);
        std::hint::black_box(&mut self.body);
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.clear_text();
        self.replace_password(None);
    }
}

pub(super) struct Notebook {
    pub entries: Vec<Entry>,
}

impl Notebook {
    fn validate(&self) -> Result<usize> {
        if self.entries.len() > MAX_ENTRIES {
            return Err("portable vault has too many entries".into());
        }
        let mut ids = BTreeSet::new();
        let mut titles = BTreeSet::new();
        let mut size = 4usize;
        let extended = self.entries.iter().any(|entry| entry.password.is_some());
        let mut bindings = BTreeSet::new();
        if extended {
            size += 12;
        }
        for entry in &self.entries {
            if entry.revision == 0
                || entry.title.is_empty()
                || entry.title.len() > MAX_TITLE
                || entry.title.chars().any(char::is_control)
                || entry.body.len() > MAX_BODY
                || std::str::from_utf8(&entry.body).is_err()
                || !ids.insert(entry.id)
                || !titles.insert(entry.title.as_str())
            {
                return Err("invalid or duplicate portable entry".into());
            }
            if entry.password.as_ref().is_some_and(|password| {
                password.is_empty()
                    || password.len() > MAX_PASSWORD
                    || std::str::from_utf8(password).is_err()
            }) || (entry.password.is_none() && !entry.bindings.is_empty())
                || entry.bindings.len() > MAX_BINDINGS
                || entry
                    .bindings
                    .windows(2)
                    .any(|pair| pair.first() >= pair.get(1))
                || entry
                    .bindings
                    .iter()
                    .any(|binding| !bindings.insert(binding))
            {
                return Err("invalid or duplicate portable credential binding".into());
            }
            if extended {
                size = size
                    .checked_add(
                        8 + entry.password.as_ref().map_or(0, Vec::len)
                            + entry
                                .bindings
                                .iter()
                                .map(MailBinding::encoded_size)
                                .sum::<usize>(),
                    )
                    .ok_or("portable credential size overflow")?;
            }
            size = size
                .checked_add(32 + entry.title.len() + entry.body.len())
                .filter(|size| *size <= MAX_PLAIN)
                .ok_or("portable notebook is oversized")?;
        }
        Ok(size)
    }

    fn encode(&self) -> Result<Plaintext> {
        let size = self.validate()?;
        let mut out = Plaintext(Vec::with_capacity(size));
        put_u32(&mut out.0, self.entries.len())?;
        for entry in &self.entries {
            out.0.extend_from_slice(&entry.id);
            out.0.extend_from_slice(&entry.revision.to_be_bytes());
            put_field(&mut out.0, entry.title.as_bytes())?;
            put_field(&mut out.0, &entry.body)?;
        }
        if self.entries.iter().any(|entry| entry.password.is_some()) {
            out.0.extend_from_slice(CREDENTIAL_EXTENSION);
            put_u32(&mut out.0, self.entries.len())?;
            for entry in &self.entries {
                put_field(&mut out.0, entry.password.as_deref().unwrap_or(&[]))?;
                put_u32(&mut out.0, entry.bindings.len())?;
                for binding in &entry.bindings {
                    put_field(&mut out.0, binding.account().as_bytes())?;
                    put_field(&mut out.0, binding.server().as_bytes())?;
                    put_field(&mut out.0, binding.username().as_bytes())?;
                }
            }
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_PLAIN {
            return Err("portable notebook is oversized".into());
        }
        let mut reader = Reader(bytes);
        let count = reader.count(MAX_ENTRIES)?;
        let mut notebook = Self {
            entries: Vec::new(),
        };
        for _ in 0..count {
            let id = reader.array()?;
            let revision = u64::from_be_bytes(reader.array()?);
            let title = std::str::from_utf8(reader.field(MAX_TITLE)?)
                .map_err(|_| "portable title is not UTF-8")?;
            let body = reader.field(MAX_BODY)?;
            std::str::from_utf8(body).map_err(|_| "portable body is not UTF-8")?;
            notebook.entries.push(Entry {
                id,
                revision,
                title: title.to_owned(),
                body: body.to_vec(),
                password: None,
                bindings: Vec::new(),
            });
        }
        if !reader.0.is_empty() {
            if reader.take(8)? != CREDENTIAL_EXTENSION || reader.count(MAX_ENTRIES)? != count {
                return Err("invalid portable credential extension".into());
            }
            for entry in &mut notebook.entries {
                let password = reader.field(MAX_PASSWORD)?;
                if !password.is_empty() {
                    entry.password = Some(password.to_vec());
                }
                let count = reader.count(MAX_BINDINGS)?;
                for _ in 0..count {
                    let mut text = |limit| -> Result<&str> {
                        std::str::from_utf8(reader.field(limit)?)
                            .map_err(|_| "invalid credential binding text".into())
                    };
                    // Validate every borrowed field before copying plaintext.
                    let account = text(256)?;
                    let server = text(2048)?;
                    let username = text(1024)?;
                    entry.bindings.push(MailBinding::new(
                        account.to_owned(),
                        server.to_owned(),
                        username.to_owned(),
                    )?);
                }
            }
            if !notebook
                .entries
                .iter()
                .any(|entry| entry.password.is_some())
            {
                return Err("empty portable credential extension".into());
            }
        }
        reader.end()?;
        notebook.validate()?;
        Ok(notebook)
    }
}

/// Canonical public-only EC2/ES256/P-256 COSE key with validated coordinates.
/// Shape and curve membership alone establish no enrollment or authority.
#[derive(Clone)]
pub(super) struct VerificationKey([u8; KEY_BYTES]);

impl VerificationKey {
    pub fn from_cose(bytes: &[u8]) -> Result<Self> {
        let key = Self(
            bytes
                .try_into()
                .map_err(|_| "invalid portable COSE key length")?,
        );
        key.public_key()?;
        Ok(key)
    }

    pub fn cose(&self) -> &[u8; KEY_BYTES] {
        &self.0
    }

    pub fn public_key(&self) -> Result<PublicKey> {
        // The fixed encoding admits exactly five canonical public parameters.
        if self.0.get(..10) != Some(&[0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 0x20])
            || self.0.get(42..45) != Some(&[0x22, 0x58, 0x20])
        {
            return Err("invalid portable public ES256 COSE profile".into());
        }
        let x = self
            .0
            .get(10..42)
            .ok_or("portable key x extent")?
            .try_into()
            .map_err(|_| "portable key x length")?;
        let y = self
            .0
            .get(45..77)
            .ok_or("portable key y extent")?
            .try_into()
            .map_err(|_| "portable key y length")?;
        PublicKey::from_coordinates(x, y).map_err(str::to_owned)
    }
}

/// Bounded input to a token attempt, untrusted until the whole envelope opens.
pub(super) struct UnlockHint<'a> {
    pub role: Role,
    pub credential: &'a [u8],
    pub factor: &'a Factor,
}

// Produced only by the future proved enrollment adapter, never an app API.
pub(super) struct Protector {
    pub role: Role,
    pub credential: Vec<u8>,
    pub factor: Factor,
    pub secret: Secret32,
}

// Public metadata and ciphertext only; a copy exposes no vault key.
#[derive(Clone)]
struct Slot {
    role: Role,
    credential: Vec<u8>,
    factor: Factor,
    nonce: [u8; 12],
    wrapped: [u8; 48],
}

impl Slot {
    fn wrap(
        id: &[u8; 32],
        master: &Secret32,
        protector: &Protector,
        random: &mut impl Read,
    ) -> Result<Self> {
        let mut slot = Self {
            role: protector.role,
            credential: protector.credential.clone(),
            factor: protector.factor.clone(),
            nonce: random_array(random)?,
            wrapped: [0; 48],
        };
        let key = Secret32(crypto::hkdf(&protector.secret.0, id, WRAP));
        let wrapped = crypto::seal(&key.0, &slot.nonce, &slot.context(id)?, &master.0);
        slot.wrapped = wrapped
            .as_slice()
            .try_into()
            .map_err(|_| "invalid wrapped portable key length")?;
        Ok(slot)
    }

    fn unwrap(&self, id: &[u8; 32], secret: &Secret32) -> Result<Secret32> {
        let key = Secret32(crypto::hkdf(&secret.0, id, WRAP));
        let raw = Plaintext(crypto::open(
            &key.0,
            &self.nonce,
            &self.context(id)?,
            &self.wrapped,
        )?);
        Ok(Secret32(
            raw.0
                .as_slice()
                .try_into()
                .map_err(|_| "invalid portable vault key length")?,
        ))
    }

    fn context(&self, id: &[u8; 32]) -> Result<Vec<u8>> {
        let mut out = SLOT.to_vec();
        out.extend_from_slice(id);
        self.metadata(&mut out)?;
        Ok(out)
    }

    // A security key's slot is unchanged; a computer's sets the role
    // byte's high nibble and carries neither key nor salt.
    fn metadata(&self, out: &mut Vec<u8>) -> Result<()> {
        if self.credential.is_empty() || self.credential.len() > MAX_CREDENTIAL {
            return Err("invalid portable credential length".into());
        }
        out.push(self.role as u8 | ((self.factor.kind() as u8) << 4));
        let size = u16::try_from(self.credential.len())
            .map_err(|_| "portable credential length overflow")?;
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&self.credential);
        if let Factor::SecurityKey { key, salt } = &self.factor {
            out.extend_from_slice(key.cose());
            out.extend_from_slice(salt);
        }
        Ok(())
    }
}

pub(super) struct LockedVault {
    bytes: Vec<u8>,
    id: [u8; 32],
    revision: u64,
    slots: Vec<Slot>,
    nonce: [u8; 12],
    body_offset: usize,
}

pub(super) struct OpenVault {
    master: Secret32,
    fingerprint: [u8; 32],
    pub notebook: Notebook,
}

impl LockedVault {
    pub fn create(
        notebook: &Notebook,
        protectors: &[Protector],
        random: &mut impl Read,
    ) -> Result<Self> {
        // Complete cheap admission before entropy or cryptographic work.
        notebook.validate()?;
        if !(1..=MAX_SLOTS).contains(&protectors.len()) {
            return Err("portable vault requires one through eight keys".into());
        }
        // Sort references so token secrets remain in their clearing owners.
        let mut ordered: Vec<&Protector> = protectors.iter().collect();
        ordered.sort_by(|a, b| a.credential.cmp(&b.credential));
        validate_keys(
            ordered
                .iter()
                .map(|p| (p.role, p.factor.kind(), p.credential.as_slice())),
        )?;
        let id = random_array(random)?;
        let master = Secret32(random_array(random)?);
        let slots = ordered
            .into_iter()
            .map(|protector| Slot::wrap(&id, &master, protector, random))
            .collect::<Result<Vec<_>>>()?;
        Self::seal(&id, 1, &slots, &master, notebook, random)
    }

    fn seal(
        id: &[u8; 32],
        revision: u64,
        slots: &[Slot],
        master: &Secret32,
        notebook: &Notebook,
        random: &mut impl Read,
    ) -> Result<Self> {
        let plaintext = notebook.encode()?;
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(id);
        out.extend_from_slice(&revision.to_be_bytes());
        out.push(u8::try_from(slots.len()).map_err(|_| "portable key count overflow")?);
        for slot in slots {
            slot.metadata(&mut out)?;
            out.extend_from_slice(&slot.nonce);
            out.extend_from_slice(&slot.wrapped);
        }
        let nonce = random_array(random)?;
        out.extend_from_slice(&nonce);
        put_u32(&mut out, plaintext.0.len() + 16)?;
        let mut aad = BODY.to_vec();
        aad.extend_from_slice(&out);
        let key = Secret32(crypto::hkdf(&master.0, id, BODY));
        out.extend_from_slice(&crypto::seal(&key.0, &nonce, &aad, &plaintext.0));
        Self::decode(&out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_ENVELOPE {
            return Err("portable envelope is oversized".into());
        }
        let mut reader = Reader(bytes);
        if reader.take(8)? != MAGIC {
            return Err("unsupported portable vault format".into());
        }
        let id = reader.array()?;
        let revision = u64::from_be_bytes(reader.array()?);
        if revision == 0 {
            return Err("invalid portable vault revision".into());
        }
        let [count] = reader.array()?;
        if !(1..=MAX_SLOTS).contains(&usize::from(count)) {
            return Err("portable vault requires one through eight keys".into());
        }
        let mut slots = Vec::new();
        for _ in 0..count {
            let [byte] = reader.array()?;
            let role = Role::decode(byte & 0x0f)?;
            let kind = Kind::decode(byte >> 4)?;
            let size = usize::from(u16::from_be_bytes(reader.array()?));
            if size == 0 || size > MAX_CREDENTIAL {
                return Err("invalid portable credential length".into());
            }
            let credential = reader.take(size)?.to_vec();
            let factor = match kind {
                Kind::SecurityKey => Factor::SecurityKey {
                    key: VerificationKey::from_cose(reader.take(KEY_BYTES)?)?,
                    salt: reader.array()?,
                },
                Kind::Computer => {
                    Sealed::decode(&credential)?;
                    Factor::Computer
                }
            };
            slots.push(Slot {
                role,
                credential,
                factor,
                nonce: reader.array()?,
                wrapped: reader.array()?,
            });
        }
        validate_keys(
            slots
                .iter()
                .map(|s| (s.role, s.factor.kind(), s.credential.as_slice())),
        )?;
        let nonce = reader.array()?;
        let size = reader.count(MAX_PLAIN + 16)?;
        if size < 20 {
            return Err("truncated portable notebook".into());
        }
        let body_offset = bytes.len() - reader.0.len();
        reader.take(size)?;
        reader.end()?;
        Ok(Self {
            bytes: bytes.to_vec(),
            id,
            revision,
            slots,
            nonce,
            body_offset,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Bounded enumeration for selecting a credential before contacting a token.
    /// These public fields are hints, never authority for a protector change.
    pub fn unlock_hints(&self) -> impl ExactSizeIterator<Item = UnlockHint<'_>> {
        self.slots.iter().map(|slot| UnlockHint {
            role: slot.role,
            credential: &slot.credential,
            factor: &slot.factor,
        })
    }

    pub fn unlock_hint(&self, credential: &[u8]) -> Result<UnlockHint<'_>> {
        self.unlock_hints()
            .find(|hint| hint.credential == credential)
            .ok_or_else(|| "portable credential is not enrolled".into())
    }

    // The secret must come from the enrolled UV hmac-secret adapter. This
    // primitive proves ciphertext possession, not a fresh presented operation.
    pub fn open(&self, credential: &[u8], secret: &Secret32) -> Result<OpenVault> {
        let slot = self
            .slots
            .iter()
            .find(|s| s.credential == credential)
            .ok_or("portable credential is not enrolled")?;
        self.open_body(slot.unwrap(&self.id, secret)?)
    }

    /// Opens a revision of the session's own vault with the session's vault
    /// key, proving a save's proposal before publication without a token.
    /// The slots are not unwrapped: a revision copies them unchanged, and
    /// the body tag authenticates them.
    pub fn reopen(&self, session: &OpenVault) -> Result<OpenVault> {
        self.open_body(Secret32(session.master.0))
    }

    fn open_body(&self, master: Secret32) -> Result<OpenVault> {
        let key = Secret32(crypto::hkdf(&master.0, &self.id, BODY));
        let mut aad = BODY.to_vec();
        aad.extend_from_slice(
            self.bytes
                .get(..self.body_offset)
                .ok_or("invalid portable header extent")?,
        );
        let sealed = self
            .bytes
            .get(self.body_offset..)
            .ok_or("invalid portable body extent")?;
        let raw = Plaintext(crypto::open(&key.0, &self.nonce, &aad, sealed)?);
        let notebook = Notebook::decode(&raw.0)?;
        Ok(OpenVault {
            master,
            fingerprint: crypto::digest(&self.bytes),
            notebook,
        })
    }

    pub fn id(&self) -> &[u8; 32] {
        &self.id
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether `secret` unwraps this envelope's vault key to the key of
    /// `opened`, an opening of these exact bytes, without decrypting the body.
    pub fn unwraps_to(
        &self,
        credential: &[u8],
        secret: &Secret32,
        opened: &OpenVault,
    ) -> Result<bool> {
        if opened.fingerprint != crypto::digest(&self.bytes) {
            return Err("portable session belongs to another vault revision".into());
        }
        let slot = self
            .slots
            .iter()
            .find(|s| s.credential == credential)
            .ok_or("portable credential is not enrolled")?;
        Ok(equal32(&slot.unwrap(&self.id, secret)?, &opened.master))
    }

    fn current(&self, opened: &OpenVault) -> Result<u64> {
        if opened.fingerprint != crypto::digest(&self.bytes) {
            return Err("portable session belongs to another vault revision".into());
        }
        self.revision
            .checked_add(1)
            .ok_or_else(|| "portable revision exhausted".into())
    }

    pub fn revise(
        &self,
        opened: &OpenVault,
        notebook: &Notebook,
        random: &mut impl Read,
    ) -> Result<Self> {
        let revision = self.current(opened)?;
        Self::seal(
            &self.id,
            revision,
            &self.slots,
            &opened.master,
            notebook,
            random,
        )
    }

    /// Keeps the vault key and every wrapper, adding one backup protector.
    /// The backend must authorize the change and prove the new key first.
    pub fn add_protector(
        &self,
        opened: &OpenVault,
        protector: &Protector,
        random: &mut impl Read,
    ) -> Result<Self> {
        let revision = self.current(opened)?;
        if protector.role != Role::Backup || self.slots.len() >= MAX_SLOTS {
            return Err("portable vault cannot accept another backup key".into());
        }
        let mut slots = self.slots.clone();
        slots.push(Slot::wrap(&self.id, &opened.master, protector, random)?);
        slots.sort_by(|a, b| a.credential.cmp(&b.credential));
        validate_keys(
            slots
                .iter()
                .map(|s| (s.role, s.factor.kind(), s.credential.as_slice())),
        )?;
        Self::seal(
            &self.id,
            revision,
            &slots,
            &opened.master,
            &opened.notebook,
            random,
        )
    }

    /// Replaces the vault key and rebuilds the complete protector table.
    /// Each listed protector already in this vault must unwrap its current
    /// key; omitted slots are revoked. Identity and contents are preserved.
    pub fn rotate(
        &self,
        opened: &OpenVault,
        protectors: &[Protector],
        random: &mut impl Read,
    ) -> Result<Self> {
        let revision = self.current(opened)?;
        if !(1..=MAX_SLOTS).contains(&protectors.len()) {
            return Err("portable vault requires one through eight keys".into());
        }
        let mut ordered: Vec<&Protector> = protectors.iter().collect();
        ordered.sort_by(|a, b| a.credential.cmp(&b.credential));
        validate_keys(
            ordered
                .iter()
                .map(|p| (p.role, p.factor.kind(), p.credential.as_slice())),
        )?;
        let mut retained = 0usize;
        for protector in &ordered {
            let Some(slot) = self
                .slots
                .iter()
                .find(|slot| slot.credential == protector.credential)
            else {
                continue;
            };
            if slot.role != protector.role || !slot.factor.same(&protector.factor) {
                return Err("retained portable key metadata changed".into());
            }
            if !equal32(&slot.unwrap(&self.id, &protector.secret)?, &opened.master) {
                return Err("retained portable key does not unwrap this vault".into());
            }
            retained += 1;
        }
        if retained == 0 {
            return Err("portable key rotation must retain an enrolled key".into());
        }
        let master = Secret32(random_array(random)?);
        let slots = ordered
            .into_iter()
            .map(|protector| Slot::wrap(&self.id, &master, protector, random))
            .collect::<Result<Vec<_>>>()?;
        Self::seal(
            &self.id,
            revision,
            &slots,
            &master,
            &opened.notebook,
            random,
        )
    }
}

impl OpenVault {
    /// Whether two authenticated openings recovered the identical vault key.
    pub fn same_key(&self, other: &Self) -> bool {
        equal32(&self.master, &other.master)
    }
}

pub(super) fn equal32(a: &Secret32, b: &Secret32) -> bool {
    td_tpm::equal(&a.0, &b.0)
}

/// Exactly one primary, ordered distinct credentials, and at most one key
/// of each computer's TPM, by its sealed objects' primary Names.
fn validate_keys<'a>(keys: impl Iterator<Item = (Role, Kind, &'a [u8])>) -> Result<()> {
    let mut previous: Option<&[u8]> = None;
    let mut primary = 0;
    let mut computers = Computers::NONE;
    for (role, kind, credential) in keys {
        if credential.is_empty()
            || credential.len() > MAX_CREDENTIAL
            || previous.is_some_and(|p| p >= credential)
        {
            return Err("invalid, duplicate or unordered portable credentials".into());
        }
        computers.add(kind, credential)?;
        primary += usize::from(role == Role::Primary);
        previous = Some(credential);
    }
    if primary != 1 {
        return Err("portable vault requires exactly one primary key".into());
    }
    Ok(())
}

fn random_array<const N: usize>(random: &mut impl Read) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    if random.read_exact(&mut bytes).is_err() {
        bytes.fill(0);
        return Err("portable vault entropy unavailable".into());
    }
    Ok(bytes)
}

fn put_u32(out: &mut Vec<u8>, size: usize) -> Result<()> {
    out.extend_from_slice(
        &u32::try_from(size)
            .map_err(|_| "portable length overflow")?
            .to_be_bytes(),
    );
    Ok(())
}

fn put_field(out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    put_u32(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        let (bytes, rest) = self
            .0
            .split_at_checked(size)
            .ok_or("truncated portable vault")?;
        self.0 = rest;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| "invalid portable field extent".into())
    }

    fn count(&mut self, limit: usize) -> Result<usize> {
        let size = usize::try_from(u32::from_be_bytes(self.array()?))
            .map_err(|_| "portable length overflow")?;
        if size > limit {
            return Err("portable field exceeds its limit".into());
        }
        Ok(size)
    }

    fn field(&mut self, limit: usize) -> Result<&'a [u8]> {
        let size = self.count(limit)?;
        self.take(size)
    }

    fn end(self) -> Result<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing portable vault bytes".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn mail_binding() -> MailBinding {
        MailBinding::new(
            "personal".into(),
            "https://mail.example/.well-known/jmap".into(),
            "alice".into(),
        )
        .unwrap()
    }

    #[test]
    fn credential_extension_is_separate_authenticated_and_backward_readable() {
        let original = notebook();
        let legacy = original.encode().unwrap();
        assert!(Notebook::decode(&legacy.0).unwrap().entries[0]
            .password()
            .is_none());
        let mut changed = notebook();
        changed.entries[0].replace_password(Some(b"exact-token\n".to_vec()));
        changed.entries[0]
            .set_binding(mail_binding(), true)
            .unwrap();
        let encoded = changed.encode().unwrap();
        assert_eq!(encoded.0.len(), changed.validate().unwrap());
        assert!(encoded.0.starts_with(&legacy.0));
        for length in legacy.0.len() + 1..encoded.0.len() {
            assert!(Notebook::decode(&encoded.0[..length]).is_err(), "{length}");
        }
        let vault = LockedVault::create(&changed, &protectors(), &mut random()).unwrap();
        for (name, key) in [(b"primary".as_slice(), 0x11), (b"backup".as_slice(), 0x22)] {
            let opened = vault.open(name, &Secret32([key; 32])).unwrap();
            let entry = &opened.notebook.entries[0];
            assert_eq!(entry.body(), original.entries[0].body());
            assert_eq!(entry.password(), Some(b"exact-token\n".as_slice()));
            assert!(entry.bindings().contains(&mail_binding()));
        }
        // The extension is inside the authenticated ciphertext, not an
        // unauthenticated hint beside the envelope.
        let mut corrupt = vault.bytes().to_vec();
        let end = corrupt.len() - 17;
        corrupt[end] ^= 1;
        assert!(LockedVault::decode(&corrupt)
            .unwrap()
            .open(b"primary", &Secret32([0x11; 32]))
            .is_err());
    }

    #[test]
    fn credentials_and_bindings_are_bounded_and_unambiguous() {
        let mut value = notebook();
        for password in [Vec::new(), vec![b'x'; MAX_PASSWORD + 1], vec![0xff]] {
            value.entries[0].replace_password(Some(password));
            assert!(value.encode().is_err());
        }
        value.entries[0].replace_password(Some(vec![b'x'; MAX_PASSWORD]));
        value.entries[0].set_binding(mail_binding(), true).unwrap();
        assert!(value.encode().is_ok());
        let mut duplicate = value.entries[0].copy();
        duplicate.id = [42; 16];
        duplicate.replace_text("second".into(), Vec::new());
        value.entries.push(duplicate);
        assert!(value.encode().is_err());
        value.entries[1].set_binding(mail_binding(), false).unwrap();
        assert!(value.encode().is_ok());
        value.entries[0].replace_password(None);
        assert!(value.entries[0].bindings().is_empty());
        for (account, server, username) in [("", "s", "u"), ("a", "s\n", "u"), ("a", "s", "")] {
            assert!(MailBinding::new(account.into(), server.into(), username.into()).is_err());
        }
    }

    fn random() -> Cursor<Vec<u8>> {
        Cursor::new((0u8..=255).cycle().take(1024).collect())
    }

    fn notebook() -> Notebook {
        Notebook {
            entries: vec![Entry {
                id: [0x33; 16],
                revision: 1,
                title: "Email/Personal".into(),
                body: b"username: alice\npassword: example\r\n".to_vec(),
                password: None,
                bindings: Vec::new(),
            }],
        }
    }

    pub(super) fn fido(key: VerificationKey, salt: [u8; 32]) -> Factor {
        Factor::SecurityKey { key, salt }
    }

    fn key_of(factor: &Factor) -> &VerificationKey {
        match factor {
            Factor::SecurityKey { key, .. } => key,
            Factor::Computer => panic!("a computer key has no verification key"),
        }
    }

    fn salt_of(factor: &Factor) -> &[u8; 32] {
        match factor {
            Factor::SecurityKey { salt, .. } => salt,
            Factor::Computer => panic!("a computer key has no salt"),
        }
    }

    /// A sealed object of computer `machine`'s TPM, its `serial`th.
    pub(super) fn computer_credential(machine: u8, serial: u8) -> Vec<u8> {
        let mut primary = [machine; PRIMARY_NAME];
        primary[..2].copy_from_slice(&[0, 11]);
        sealed_bytes(&Sealed {
            primary: &primary,
            salt: &[serial; 32],
            public: &device_pin_public(serial, td_tpm::DA_SEALED_ATTRIBUTES),
            private: &[serial ^ 0xff; 90],
        })
        .unwrap()
    }

    /// A sealed object's public area as td-tpm's `seal_device_pin` makes
    /// one: a SHA-256 keyed-hash object with `attributes`, td's device PIN
    /// policy and a unique field of `serial`.
    pub(super) fn device_pin_public(serial: u8, attributes: u32) -> Vec<u8> {
        let mut public = vec![0, 8, 0, 11];
        public.extend_from_slice(&attributes.to_be_bytes());
        public.extend_from_slice(&[0, 32]);
        public.extend_from_slice(&td_tpm::device_pin_policy_digest());
        public.extend_from_slice(&[0, 0x10, 0, 32]);
        public.extend_from_slice(&[serial; 32]);
        public
    }

    /// A sealed object's encoding, as a test holds it.
    pub(super) fn sealed_bytes(sealed: &Sealed<'_>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        sealed.write(&mut |part| {
            out.extend_from_slice(part);
            Ok(())
        })?;
        assert_eq!(out.len(), sealed.encoded_len()?);
        Ok(out)
    }

    #[test]
    fn a_security_key_only_envelope_keeps_its_exact_bytes() {
        let vault = fixture();
        assert_eq!(vault.bytes().len(), 523);
        let digest: String = crypto::digest(vault.bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(
            digest,
            "917ec5d5516825e3dbda703c7a242cf5832edbac7fac7c5a8bba57182afb4845"
        );
    }

    #[test]
    fn a_computer_slot_round_trips_beside_security_keys_and_binds_its_kind() {
        let computer = computer_credential(0x5c, 0x5c);
        let mut keys = protectors();
        keys.push(Protector {
            role: Role::Backup,
            credential: computer.clone(),
            factor: Factor::Computer,
            secret: Secret32([0x44; 32]),
        });
        let vault = LockedVault::create(&notebook(), &keys, &mut random()).unwrap();
        let decoded = LockedVault::decode(vault.bytes()).unwrap();
        let hint = decoded.unlock_hint(&computer).unwrap();
        assert_eq!(hint.factor.kind(), Kind::Computer);
        assert_eq!(hint.role, Role::Backup);
        let opened = decoded.open(&computer, &Secret32([0x44; 32])).unwrap();
        assert_eq!(opened.notebook.entries.len(), 1);
        assert!(decoded.open(&computer, &Secret32([0x45; 32])).is_err());
        let sealed = Sealed::decode(&computer).unwrap();
        assert_eq!(sealed.salt, &[0x5c; 32]);
        assert_eq!(
            sealed.public,
            device_pin_public(0x5c, td_tpm::DA_SEALED_ATTRIBUTES).as_slice()
        );
        assert_eq!(sealed.private, &[0xa3; 90]);
        // Its role byte carries the kind; an older reader's role 0x12 is
        // invalid, and clearing the kind leaves a slot no reader accepts.
        let bytes = vault.bytes();
        let at = bytes
            .windows(computer.len())
            .position(|w| w == computer.as_slice())
            .unwrap();
        assert_eq!(bytes[at - 3], 0x12);
        assert!(Role::decode(0x12).is_err());
        let mut cleared = bytes.to_vec();
        cleared[at - 3] = 0x02;
        assert!(LockedVault::decode(&cleared).is_err());
        let mut unknown = bytes.to_vec();
        unknown[at - 3] = 0x22;
        assert!(LockedVault::decode(&unknown).is_err());
    }

    #[test]
    fn a_computer_credential_is_a_bounded_sealed_object() {
        let good = computer_credential(1, 1);
        assert!(Sealed::decode(&good).is_ok());
        let mut magic = good.clone();
        magic[0] ^= 1;
        assert!(Sealed::decode(&magic).is_err());
        let mut name = good.clone();
        name[9] = 12;
        assert!(Sealed::decode(&name).is_err());
        assert!(Sealed::decode(&good[..good.len() - 1]).is_err());
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(Sealed::decode(&trailing).is_err());
        let primary = [0u8; PRIMARY_NAME];
        assert!(Sealed {
            primary: &primary,
            salt: &[0; 32],
            public: &[],
            private: &[1],
        }
        .encoded_len()
        .is_err());
        assert!(Sealed {
            primary: &primary,
            salt: &[0; 32],
            public: &[1; 1000],
            private: &[1],
        }
        .encoded_len()
        .is_err());
    }

    fn verification_key(backup: bool) -> VerificationKey {
        let x = hex_bytes("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");
        let y = hex_bytes(if backup {
            "b01cbd1c01e58065711814b583f061e9d431cca994cea1313449bf97c840ae0a"
        } else {
            "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5"
        });
        let mut cose = vec![0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 0x20];
        cose.extend(x);
        cose.extend([0x22, 0x58, 0x20]);
        cose.extend(y);
        VerificationKey::from_cose(&cose).unwrap()
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        assert_eq!(hex.len() % 2, 0, "odd hex string length");
        hex.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn protectors() -> Vec<Protector> {
        vec![
            Protector {
                role: Role::Primary,
                credential: b"primary".to_vec(),
                factor: fido(verification_key(false), [0xa1; 32]),
                secret: Secret32([0x11; 32]),
            },
            Protector {
                role: Role::Backup,
                credential: b"backup".to_vec(),
                factor: fido(verification_key(true), [0xb2; 32]),
                secret: Secret32([0x22; 32]),
            },
        ]
    }

    pub(super) fn fixture() -> LockedVault {
        LockedVault::create(&notebook(), &protectors(), &mut random()).unwrap()
    }

    fn both_open(vault: &LockedVault, expected: &[u8]) {
        for (credential, key) in [(b"primary".as_slice(), 0x11), (b"backup".as_slice(), 0x22)] {
            let opened = vault.open(credential, &Secret32([key; 32])).unwrap();
            let entry = &opened.notebook.entries[0];
            assert_eq!(entry.body(), expected);
            assert_eq!(entry.id, [0x33; 16]);
            assert_eq!(entry.revision, 1);
            assert_eq!(entry.title(), "Email/Personal");
            let slot = vault
                .slots
                .iter()
                .find(|s| s.credential == credential)
                .unwrap();
            assert!(
                slot.role
                    == if key == 0x11 {
                        Role::Primary
                    } else {
                        Role::Backup
                    }
            );
        }
    }

    #[test]
    fn primary_and_backup_independently_open_the_exported_bytes() {
        let created = fixture();
        let exported = created.bytes().to_vec();
        drop(created);
        let imported = LockedVault::decode(&exported).unwrap();
        both_open(&imported, &notebook().entries[0].body);
        assert!(!exported.windows(14).any(|w| w == b"Email/Personal"));
        assert!(!exported.windows(8).any(|w| w == b"password"));
        assert!(imported.open(b"primary", &Secret32([0x22; 32])).is_err());
        assert!(imported.open(b"missing", &Secret32([0x11; 32])).is_err());
    }

    fn third(role: Role) -> Protector {
        Protector {
            role,
            credential: b"third".to_vec(),
            factor: fido(verification_key(true), [0xc3; 32]),
            secret: Secret32([0x33; 32]),
        }
    }

    #[test]
    fn protector_changes_refuse_unproved_retained_keys_and_stale_sessions() {
        let vault = fixture();
        let opened = vault.open(b"primary", &Secret32([0x11; 32])).unwrap();
        assert!(vault
            .add_protector(&opened, &third(Role::Primary), &mut random())
            .is_err());
        let mut keys = protectors();
        keys[1].secret = Secret32([0x23; 32]);
        assert!(vault.rotate(&opened, &keys, &mut random()).is_err());
        let mut keys = protectors();
        keys[1].factor = fido(verification_key(true), [0xb3; 32]);
        assert!(vault.rotate(&opened, &keys, &mut random()).is_err());
        let mut keys = protectors();
        keys[0].role = Role::Backup;
        keys[1].role = Role::Primary;
        assert!(vault.rotate(&opened, &keys, &mut random()).is_err());
        assert!(vault
            .unwraps_to(b"backup", &Secret32([0x22; 32]), &opened)
            .unwrap());
        assert!(!vault
            .unwraps_to(b"backup", &Secret32([0x23; 32]), &opened)
            .unwrap_or(false));
        let fresh = [
            third(Role::Primary),
            Protector {
                credential: b"fourth".to_vec(),
                ..third(Role::Backup)
            },
        ];
        assert!(vault.rotate(&opened, &fresh, &mut random()).is_err());
        let added = vault
            .add_protector(&opened, &third(Role::Backup), &mut random())
            .unwrap();
        assert!(added
            .add_protector(&opened, &third(Role::Backup), &mut random())
            .is_err());
        assert!(added.rotate(&opened, &protectors(), &mut random()).is_err());
        let reopened = added.open(b"third", &Secret32([0x33; 32])).unwrap();
        assert!(reopened.same_key(&opened));
        assert_eq!(added.revision(), 2);
        assert_eq!(added.id(), vault.id());
        let mut keys = protectors();
        keys.pop();
        keys.push(third(Role::Backup));
        let rotated = vault.rotate(&opened, &keys, &mut random()).unwrap();
        let rotated_open = rotated.open(b"third", &Secret32([0x33; 32])).unwrap();
        assert!(!rotated_open.same_key(&opened));
        assert!(rotated.open(b"backup", &Secret32([0x22; 32])).is_err());
        assert_eq!(
            rotated_open.notebook.entries[0].body(),
            opened.notebook.entries[0].body()
        );
    }

    #[test]
    fn every_byte_is_structurally_checked_or_authenticated_by_both_keys() {
        let vault = fixture();
        for index in 0..vault.bytes().len() {
            let mut modified = vault.bytes().to_vec();
            modified[index] ^= 1;
            if let Ok(parsed) = LockedVault::decode(&modified) {
                assert!(
                    parsed.open(b"primary", &Secret32([0x11; 32])).is_err(),
                    "primary accepted byte {index}"
                );
                assert!(
                    parsed.open(b"backup", &Secret32([0x22; 32])).is_err(),
                    "backup accepted byte {index}"
                );
            }
        }
    }

    #[test]
    fn all_truncations_and_trailing_data_are_refused_before_unlock() {
        let vault = fixture();
        for length in 0..vault.bytes().len() {
            assert!(
                LockedVault::decode(&vault.bytes()[..length]).is_err(),
                "length {length}"
            );
        }
        let mut trailing = vault.bytes().to_vec();
        trailing.push(0);
        assert!(LockedVault::decode(&trailing).is_err());
        assert!(LockedVault::decode(&vec![0; MAX_ENVELOPE + 1]).is_err());
        let mut wrong = vault.bytes().to_vec();
        wrong[48] = 255;
        assert!(LockedVault::decode(&wrong).is_err());
        wrong = vault.bytes().to_vec();
        wrong[50..52].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(LockedVault::decode(&wrong).is_err());
        wrong = vault.bytes().to_vec();
        wrong[vault.body_offset - 4..vault.body_offset].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(LockedVault::decode(&wrong).is_err());
    }

    #[test]
    fn persisted_keys_and_salts_survive_restart_and_revision() {
        let bytes = fixture().bytes().to_vec();
        let imported = LockedVault::decode(&bytes).unwrap();
        assert_eq!(imported.unlock_hints().len(), 2);
        let ids: Vec<_> = imported
            .unlock_hints()
            .map(|hint| hint.credential)
            .collect();
        assert_eq!(ids, [b"backup".as_slice(), b"primary".as_slice()]);
        for backup in [false, true] {
            let id = if backup {
                b"backup".as_slice()
            } else {
                b"primary".as_slice()
            };
            let hint = imported.unlock_hint(id).unwrap();
            assert_eq!(hint.credential, id);
            assert_eq!(key_of(hint.factor).cose(), verification_key(backup).cose());
            assert_eq!(
                key_of(hint.factor).public_key().unwrap().coordinates(),
                verification_key(backup).public_key().unwrap().coordinates()
            );
            assert_eq!(
                *salt_of(hint.factor),
                [if backup { 0xb2 } else { 0xa1 }; 32]
            );
        }
        assert!(imported.unlock_hint(b"missing").is_err());
        let opened = imported.open(b"backup", &Secret32([0x22; 32])).unwrap();
        let revised = imported
            .revise(&opened, &notebook(), &mut random())
            .unwrap();
        for slot in &imported.slots {
            let hint = revised.unlock_hint(&slot.credential).unwrap();
            assert_eq!(key_of(hint.factor).cose(), key_of(&slot.factor).cose());
            assert_eq!(salt_of(hint.factor), salt_of(&slot.factor));
        }
    }

    #[test]
    fn verification_keys_refuse_noncanonical_private_and_invalid_points() {
        let valid = verification_key(false).cose().to_vec();
        let mut cases = Vec::new();
        for position in (0..10).chain(42..45) {
            let mut bad = valid.clone();
            bad[position] ^= 1;
            cases.push(bad);
        }
        let mut off_curve = valid.clone();
        off_curve[76] ^= 1;
        cases.push(off_curve);
        let mut infinity = valid.clone();
        infinity[10..42].fill(0);
        infinity[45..77].fill(0);
        cases.push(infinity);
        for range in [10..42, 45..77] {
            let mut out_of_field = valid.clone();
            out_of_field[range].fill(0xff);
            cases.push(out_of_field);
        }
        let mut private = valid.clone();
        private[0] = 0xa6;
        private.extend([0x23, 0x58, 0x20]);
        private.extend([1; 32]);
        cases.push(private);
        let mut noncanonical = valid.clone();
        noncanonical.splice(1..2, [0x18, 1]);
        cases.push(noncanonical);
        let mut trailing = valid.clone();
        trailing.push(0);
        cases.push(trailing);
        for end in 0..KEY_BYTES {
            assert!(VerificationKey::from_cose(&valid[..end]).is_err());
        }
        for bad in cases {
            if bad.len() != KEY_BYTES {
                assert!(matches!(VerificationKey::from_cose(&bad),
                    Err(error) if error == "invalid portable COSE key length"));
                continue;
            }
            assert!(VerificationKey::from_cose(&bad).is_err());
            let mut envelope = fixture().bytes().to_vec();
            envelope.splice(58..58 + KEY_BYTES, bad);
            assert!(LockedVault::decode(&envelope).is_err());
        }
    }

    #[test]
    fn valid_key_substitution_breaks_slot_and_whole_table_authentication() {
        let vault = fixture();
        let mut offset = 49;
        for slot in &vault.slots {
            let replacement = verification_key(slot.role == Role::Primary);
            assert_ne!(replacement.cose(), key_of(&slot.factor).cose());
            let start = offset + 3 + slot.credential.len();
            let mut tampered = vault.bytes().to_vec();
            tampered[start..start + KEY_BYTES].copy_from_slice(replacement.cose());
            // A valid replacement remains only untrusted unlock metadata.
            let parsed = LockedVault::decode(&tampered).unwrap();
            assert_eq!(
                key_of(parsed.unlock_hint(&slot.credential).unwrap().factor).cose(),
                replacement.cose()
            );
            let modified = parsed
                .slots
                .iter()
                .find(|s| s.credential == slot.credential)
                .unwrap();
            let secret = if slot.role == Role::Primary {
                0x11
            } else {
                0x22
            };
            let wrapping = Secret32(crypto::hkdf(&[secret; 32], &vault.id, WRAP));
            // Pin wrapper authentication separately from the body's table check.
            assert!(crypto::open(
                &wrapping.0,
                &modified.nonce,
                &modified.context(&vault.id).unwrap(),
                &modified.wrapped
            )
            .is_err());
            let unchanged = parsed
                .slots
                .iter()
                .find(|s| s.credential != slot.credential)
                .unwrap();
            let secret = if unchanged.role == Role::Primary {
                0x11
            } else {
                0x22
            };
            let wrapping = Secret32(crypto::hkdf(&[secret; 32], &vault.id, WRAP));
            assert!(crypto::open(
                &wrapping.0,
                &unchanged.nonce,
                &unchanged.context(&vault.id).unwrap(),
                &unchanged.wrapped
            )
            .map(Plaintext)
            .is_ok());
            // Its wrapper opens; only whole-table body authentication can refuse it.
            assert!(parsed.open(b"primary", &Secret32([0x11; 32])).is_err());
            assert!(parsed.open(b"backup", &Secret32([0x22; 32])).is_err());
            offset = start + KEY_BYTES + 32 + 12 + 48;
        }
        both_open(&vault, &notebook().entries[0].body);
    }

    #[test]
    fn earlier_and_unknown_versions_are_refused_without_downgrade() {
        for version in [b'1', b'0', b'3', 0xff] {
            let mut bytes = fixture().bytes().to_vec();
            bytes[7] = version;
            assert!(matches!(LockedVault::decode(&bytes),
                Err(error) if error == "unsupported portable vault format"));
        }
    }

    #[test]
    fn the_primary_alone_is_a_vault_that_only_it_opens() {
        let mut keys = protectors();
        let backup = keys.pop().unwrap();
        assert_eq!(keys[0].role, Role::Primary);
        let locked = LockedVault::create(&notebook(), &keys, &mut random()).unwrap();
        let bytes = locked.bytes().to_vec();
        let decoded = LockedVault::decode(&bytes).unwrap();
        assert_eq!(decoded.unlock_hints().count(), 1);
        let opened = decoded.open(&keys[0].credential, &keys[0].secret).unwrap();
        assert_eq!(opened.notebook.entries.len(), notebook().entries.len());
        assert_eq!(
            opened.notebook.entries[0].body(),
            notebook().entries[0].body()
        );
        assert!(decoded.open(&backup.credential, &backup.secret).is_err());
        // A backup may join it, keeping the vault key; nothing has no key.
        let added = decoded
            .add_protector(&opened, &backup, &mut random())
            .unwrap();
        assert_eq!(added.unlock_hints().count(), 2);
        let mut none = bytes.clone();
        none[48] = 0;
        assert!(LockedVault::decode(&none).is_err());
    }

    #[test]
    fn invalid_key_tables_refuse_before_entropy() {
        let mut cases = vec![Vec::new()];
        let mut lone_backup = protectors();
        lone_backup.remove(0);
        cases.push(lone_backup);
        let mut duplicate = protectors();
        duplicate[1].credential = b"primary".to_vec();
        cases.push(duplicate);
        let mut no_primary = protectors();
        no_primary[0].role = Role::Backup;
        cases.push(no_primary);
        let mut two_primary = protectors();
        two_primary[1].role = Role::Primary;
        cases.push(two_primary);
        let mut long = protectors();
        long[0].credential = vec![1; MAX_CREDENTIAL + 1];
        cases.push(long);
        let mut empty = protectors();
        empty[0].credential.clear();
        cases.push(empty);
        for keys in cases {
            let mut entropy = random();
            assert!(LockedVault::create(&notebook(), &keys, &mut entropy).is_err());
            assert_eq!(entropy.position(), 0);
        }
        assert!(validate_keys(
            [
                (Role::Primary, Kind::SecurityKey, b"z".as_slice()),
                (Role::Backup, Kind::SecurityKey, b"a".as_slice())
            ]
            .into_iter()
        )
        .is_err());
    }

    #[test]
    fn a_vault_holds_one_key_of_each_computer() {
        // Two sealed objects of computer 5, distinct credentials.
        let (a, b) = (computer_credential(5, 1), computer_credential(5, 2));
        let other = computer_credential(6, 3);
        let mut keys = protectors();
        for credential in [a.clone(), b] {
            keys.push(Protector {
                role: Role::Backup,
                credential,
                factor: Factor::Computer,
                secret: Secret32([0x44; 32]),
            });
        }
        let refused = LockedVault::create(&notebook(), &keys, &mut random());
        assert_eq!(
            refused.err().as_deref(),
            Some("a vault holds one key of each computer's TPM")
        );
        // Another computer's key beside the first is a vault, and the same
        // primary as a security key's credential bytes is not a computer.
        keys.pop();
        keys.push(Protector {
            role: Role::Backup,
            credential: other,
            factor: Factor::Computer,
            secret: Secret32([0x44; 32]),
        });
        let vault = LockedVault::create(&notebook(), &keys, &mut random()).unwrap();
        assert!(LockedVault::decode(vault.bytes()).is_ok());
        assert!(validate_keys(
            [
                (Role::Primary, Kind::SecurityKey, a.as_slice()),
                (
                    Role::Backup,
                    Kind::Computer,
                    computer_credential(5, 9).as_slice()
                ),
            ]
            .into_iter()
        )
        .is_ok());
        // An envelope naming one computer twice is refused on decode.
        let doubled = vault
            .bytes()
            .windows(PRIMARY_NAME)
            .position(|w| w.get(..2) == Some(&[0, 11]) && w.get(2) == Some(&6))
            .unwrap();
        let mut bytes = vault.bytes().to_vec();
        bytes[doubled + 2..doubled + PRIMARY_NAME].fill(5);
        assert_eq!(
            LockedVault::decode(&bytes).err().as_deref(),
            Some("a vault holds one key of each computer's TPM")
        );
        let mut held = Computers::NONE;
        held.add(Kind::Computer, &a).unwrap();
        assert!(held
            .add(Kind::Computer, &computer_credential(5, 7))
            .is_err());
        held.add(Kind::SecurityKey, &a).unwrap();
        assert_eq!(held.names().len(), 1);
    }

    #[test]
    fn invalid_entries_and_plaintext_extents_are_refused() {
        let mut cases = Vec::new();
        let mut n = notebook();
        n.entries[0].title.clear();
        cases.push(n);
        let mut n = notebook();
        n.entries[0].title = "a\nb".into();
        cases.push(n);
        let mut n = notebook();
        n.entries[0].title = "a".repeat(MAX_TITLE + 1);
        cases.push(n);
        let mut n = notebook();
        n.entries[0].body = vec![b'a'; MAX_BODY + 1];
        cases.push(n);
        let mut n = notebook();
        n.entries[0].body = vec![0xff];
        cases.push(n);
        let mut n = notebook();
        n.entries[0].revision = 0;
        cases.push(n);
        let mut n = notebook();
        n.entries.push(notebook().entries.remove(0));
        cases.push(n);
        let mut n = notebook();
        let mut e = notebook().entries.remove(0);
        e.id = [8; 16];
        n.entries.push(e);
        cases.push(n);
        for n in cases {
            let mut entropy = random();
            assert!(LockedVault::create(&n, &protectors(), &mut entropy).is_err());
            assert_eq!(entropy.position(), 0);
        }
        let encoded = notebook().encode().unwrap();
        for size in 0..encoded.0.len() {
            assert!(Notebook::decode(&encoded.0[..size]).is_err());
        }
        assert!(Notebook::decode(&u32::MAX.to_be_bytes()).is_err());
        let mut trailing = encoded.0.clone();
        trailing.push(0);
        assert!(Notebook::decode(&trailing).is_err());
        let mut invalid_body = encoded.0.clone();
        invalid_body[..4].copy_from_slice(&2u32.to_be_bytes());
        *invalid_body.last_mut().unwrap() = 0xff;
        assert!(
            matches!(Notebook::decode(&invalid_body), Err(error) if error == "portable body is not UTF-8")
        );
    }

    #[test]
    fn revision_requires_the_exact_opened_snapshot_and_preserves_old_bytes() {
        let old = fixture();
        let original = old.bytes().to_vec();
        let opened = old.open(b"primary", &Secret32([0x11; 32])).unwrap();
        let mut changed = notebook();
        changed.entries[0].replace_text("Email/Personal".into(), "café\r\n\n".as_bytes().to_vec());
        let mut entropy = random();
        entropy.set_position(100);
        let revised = old.revise(&opened, &changed, &mut entropy).unwrap();
        assert_eq!(revised.revision, 2);
        both_open(&revised, "café\r\n\n".as_bytes());
        assert_ne!(old.nonce, revised.nonce);
        assert_eq!(old.bytes(), original);
        both_open(&old, &notebook().entries[0].body);
        assert!(revised.revise(&opened, &changed, &mut random()).is_err());
        let mut other_entropy = random();
        other_entropy.set_position(10);
        let other = LockedVault::create(&notebook(), &protectors(), &mut other_entropy).unwrap();
        assert!(other.revise(&opened, &changed, &mut random()).is_err());
        assert!(old
            .revise(&opened, &changed, &mut Cursor::new(Vec::<u8>::new()))
            .is_err());
        assert_eq!(old.bytes(), original);
    }

    #[test]
    fn a_revision_reopens_only_under_its_own_session_key() {
        let old = fixture();
        let opened = old.open(b"primary", &Secret32([0x11; 32])).unwrap();
        let mut changed = notebook();
        changed.entries[0].replace_text("Bank".into(), b"new".to_vec());
        let revised = old.revise(&opened, &changed, &mut random()).unwrap();
        let reopened = revised.reopen(&opened).unwrap();
        assert!(reopened.same_key(&opened));
        assert_eq!(reopened.notebook.entries[0].body(), b"new");
        // The reopening is of the revised bytes, so it revises them next.
        assert!(revised.revise(&reopened, &changed, &mut random()).is_ok());
        // A flipped byte in a slot's wrapped key, which decoding does not
        // authenticate: the body tag covers the whole table.
        let slot_size = 1 + 2 + b"backup".len() + KEY_BYTES + 32 + 12 + 48;
        let mut slot = revised.bytes().to_vec();
        slot[49 + slot_size - 1] ^= 1;
        let slot = LockedVault::decode(&slot).unwrap();
        assert!(slot.reopen(&opened).is_err());
        // Another vault's key, and a flipped body byte, are refused.
        let mut other_entropy = random();
        other_entropy.set_position(10);
        let other = LockedVault::create(&notebook(), &protectors(), &mut other_entropy).unwrap();
        let foreign = other.open(b"primary", &Secret32([0x11; 32])).unwrap();
        assert!(revised.reopen(&foreign).is_err());
        let mut flipped = revised.bytes().to_vec();
        let last = flipped.len() - 1;
        flipped[last] ^= 1;
        let flipped = LockedVault::decode(&flipped).unwrap();
        assert!(flipped.reopen(&opened).is_err());
    }

    #[test]
    fn entropy_failure_at_every_boundary_returns_no_envelope() {
        for count in 0..100 {
            let mut entropy = Cursor::new(vec![7; count]);
            assert!(
                LockedVault::create(&notebook(), &protectors(), &mut entropy).is_err(),
                "count {count}"
            );
        }
    }

    #[test]
    fn empty_notebook_and_empty_entry_body_are_valid() {
        let empty = Notebook {
            entries: Vec::new(),
        };
        let vault = LockedVault::create(&empty, &protectors(), &mut random()).unwrap();
        assert!(vault
            .open(b"backup", &Secret32([0x22; 32]))
            .unwrap()
            .notebook
            .entries
            .is_empty());
        let mut n = notebook();
        n.entries[0].body.clear();
        let vault = LockedVault::create(&n, &protectors(), &mut random()).unwrap();
        both_open(&vault, b"");
    }

    #[test]
    fn maximum_plaintext_and_maximum_key_table_roundtrip() {
        let mut n = Notebook {
            entries: Vec::new(),
        };
        let mut remaining = MAX_PLAIN - 4;
        let mut number = 0u128;
        while remaining > 0 {
            let title = format!("entry-{number:04}");
            let overhead = 32 + title.len();
            let body_size = (remaining - overhead).min(MAX_BODY);
            n.entries.push(Entry {
                id: number.to_be_bytes(),
                revision: 1,
                title,
                body: vec![b'x'; body_size],
                password: None,
                bindings: Vec::new(),
            });
            remaining -= overhead + body_size;
            number += 1;
        }
        assert_eq!(n.validate().unwrap(), MAX_PLAIN);
        let mut keys = protectors();
        for number in 2..MAX_SLOTS {
            keys.push(Protector {
                role: Role::Backup,
                credential: vec![number as u8; MAX_CREDENTIAL],
                factor: fido(verification_key(false), [number as u8; 32]),
                secret: Secret32([number as u8; 32]),
            });
        }
        keys[0].credential = vec![0; MAX_CREDENTIAL];
        keys[1].credential = vec![1; MAX_CREDENTIAL];
        let vault = LockedVault::create(&n, &keys, &mut random()).unwrap();
        assert_eq!(vault.bytes().len(), MAX_ENVELOPE);
        let opened = vault
            .open(&vec![1; MAX_CREDENTIAL], &Secret32([0x22; 32]))
            .unwrap();
        assert_eq!(opened.notebook.validate().unwrap(), MAX_PLAIN);
        n.entries.last_mut().unwrap().body.push(b'x');
        assert!(n.validate().is_err());
    }

    #[test]
    fn entry_count_bounds_and_revision_exhaustion() {
        let mut n = Notebook {
            entries: (0..MAX_ENTRIES)
                .map(|i| {
                    Entry::new(
                        (i as u128).to_be_bytes(),
                        1,
                        format!("entry-{i}"),
                        Vec::new(),
                    )
                })
                .collect(),
        };
        let encoded = n.encode().unwrap();
        assert_eq!(
            Notebook::decode(&encoded.0).unwrap().entries.len(),
            MAX_ENTRIES
        );
        n.entries
            .push(Entry::new([0xff; 16], 1, "overflow".into(), Vec::new()));
        assert!(n.validate().is_err());
        assert!(Notebook::decode(&((MAX_ENTRIES + 1) as u32).to_be_bytes()).is_err());
        let vault = fixture();
        let opened = vault.open(b"primary", &Secret32([0x11; 32])).unwrap();
        let exhausted = LockedVault::seal(
            &vault.id,
            u64::MAX,
            &vault.slots,
            &opened.master,
            &opened.notebook,
            &mut random(),
        )
        .unwrap();
        let opened = exhausted.open(b"primary", &Secret32([0x11; 32])).unwrap();
        let mut entropy = random();
        assert!(
            matches!(exhausted.revise(&opened, &opened.notebook, &mut entropy),
            Err(error) if error == "portable revision exhausted")
        );
        assert_eq!(entropy.position(), 0);
    }

    #[test]
    fn cross_vault_slot_substitution_refuses_both_keys() {
        let first = fixture();
        let mut entropy = random();
        entropy.set_position(10);
        let second = LockedVault::create(&notebook(), &protectors(), &mut entropy).unwrap();
        assert_ne!(first.id, second.id);
        let slot_size = 1 + 2 + b"backup".len() + KEY_BYTES + 32 + 12 + 48;
        let mut spliced = first.bytes().to_vec();
        spliced[49..49 + slot_size].copy_from_slice(&second.bytes()[49..49 + slot_size]);
        let parsed = LockedVault::decode(&spliced).unwrap();
        assert!(parsed.open(b"primary", &Secret32([0x11; 32])).is_err());
        assert!(parsed.open(b"backup", &Secret32([0x22; 32])).is_err());
    }

    #[test]
    fn independent_openssl_and_python_envelope_vector() {
        // Generated by tests/portable_vector.py with host OpenSSL 3.5.7.
        let hex = concat!(
            "54445641554c5432000102030405060708090a0b0c0d0e0f10111213141516171819",
            "1a1b1c1d1e1f0000000000000001020200066261636b7570a5010203262001215820",
            "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c2962258",
            "20b01cbd1c01e58065711814b583f061e9d431cca994cea1313449bf97c840ae0ab2",
            "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2404142",
            "434445464748494a4bad2ede791d0dc70680c0b1254d78b8a21812539b185d6bf9a0",
            "d9638afe783b108abddfb41df096e09cf1001d8840c3820100077072696d617279a5",
            "0102032620012158206b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4",
            "a13945d898c2962258204fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ece",
            "cbb6406837bf51f5a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
            "a1a1a1a1a1a14c4d4e4f505152535455565736e81f8f0828bc7285c1adf6d1dbf0b6",
            "f071f89929a9a7610394b5b38a7c0fffd9b2ffa9c4ebc9ea17b7822164ea8dc85859",
            "5a5b5c5d5e5f6061626300000065bed3434f7027e797b48740ebb3f3538f8eb45926",
            "07e1eec732ee0c79b0949c87af2a1c0beba101a094cb587c7bceaaf519f69a6ff969",
            "72c47f3253e879b00ddb21d5001a782b26e8a69bf8d5216235df1517915b9d59c6b1",
            "035ee8c30ab731cad4dba5e03d",
        );
        let expected = hex_bytes(hex);
        assert_eq!(fixture().bytes(), expected);
        both_open(
            &LockedVault::decode(&expected).unwrap(),
            &notebook().entries[0].body,
        );
    }
}
