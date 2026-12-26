//! The notebook API td-pass links: standalone mode on the invoking desktop
//! account, over the same lifecycle, notebook and host adapter as every
//! other caller. It hands out entries and typed failures, never a key, a
//! token's output or a PIN; the PIN prompt is the caller's `Prompt`, and
//! every token operation ends when its `Cancel` is cancelled.

use super::events;
use super::host::{self, Entropy, Protected, Refusal};
use super::lifecycle::{
    self, AssertRequest, Asserted, Computer, Directory, EnrollRequest, Enrolled, Error, Hardware,
    KeyInfo, Presented, Session, TokenError, Tokens,
};
use super::notebook::{self, EntryError, Text};
use super::{Kind, LockedVault, Role};
use crate::fido_device::{self, Cancellation, Interruption};
use crate::fido_pin::Pin;
use crate::fido_transaction::{Error as Transaction, PinPurpose, Status};
use std::cell::{Cell, RefCell};
use std::io::{self, Read};
use std::sync::mpsc::{Receiver, TryRecvError};

/// The notebook's bounds, for an editor to refuse early what a save would.
pub const MAX_TITLE: usize = super::MAX_TITLE;
pub const MAX_BODY: usize = super::MAX_BODY;
pub const MAX_ENTRIES: usize = super::MAX_ENTRIES;

pub type EntryId = [u8; 16];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyRole {
    Primary,
    Backup,
}

impl From<Role> for KeyRole {
    fn from(role: Role) -> Self {
        match role {
            Role::Primary => Self::Primary,
            Role::Backup => Self::Backup,
        }
    }
}

/// A short public name for an enrolled credential, so a person can tell
/// two backups apart: the first four bytes of its SHA-256, in hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 4]);

impl Fingerprint {
    fn of(credential: &[u8]) -> Self {
        Self(crate::fido_ctap::fingerprint(credential))
    }
}

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// What holds a key's secret: a security key, or this computer's TPM,
/// which only td's trusted notebook uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    SecurityKey,
    Computer,
}

impl From<Kind> for KeyKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::SecurityKey => Self::SecurityKey,
            Kind::Computer => Self::Computer,
        }
    }
}

/// One enrolled key: its role, its kind and the public credential
/// identity that names it to a token or, for a computer, its TPM's sealed
/// object. It holds no secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    role: KeyRole,
    kind: KeyKind,
    credential: Vec<u8>,
}

impl Key {
    pub fn from_parts(role: KeyRole, kind: KeyKind, credential: &[u8]) -> Result<Self, String> {
        if credential.is_empty() || credential.len() > super::MAX_CREDENTIAL {
            return Err("invalid notebook credential metadata".into());
        }
        Ok(Self {
            role,
            kind,
            credential: credential.to_vec(),
        })
    }

    pub fn credential(&self) -> &[u8] {
        &self.credential
    }

    pub fn role(&self) -> KeyRole {
        self.role
    }

    pub fn kind(&self) -> KeyKind {
        self.kind
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.credential)
    }
}

impl From<KeyInfo> for Key {
    fn from(info: KeyInfo) -> Self {
        Self {
            role: info.role.into(),
            kind: info.kind.into(),
            credential: info.credential,
        }
    }
}

/// One token presentation: what it authorizes, in words that carry no
/// notebook content, which role, and for an enrolled key its fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub operation: &'static str,
    pub role: KeyRole,
    pub key: Option<Fingerprint>,
}

impl From<Presented<'_>> for Request {
    fn from(presented: Presented<'_>) -> Self {
        Self {
            operation: presented.purpose.label(),
            role: presented.role.into(),
            key: presented.credential.map(Fingerprint::of),
        }
    }
}

/// Why the presented key needs its PIN. `Request::operation` names what
/// an authorization is for: unlocking, a key change or an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinUse {
    /// An enrolled key authorizing the named operation.
    Authorize,
    Enroll,
    /// The second PIN of an enrollment, proving the new credential.
    Proof,
}

/// The host authentication adapter's prompt, shown by the caller. An
/// error from either method is the person declining: the operation ends
/// as cancelled, before the token is used further, and is not retried.
pub trait Prompt {
    /// Before each token is opened: the one key that should be connected
    /// now. Returning lets the operation open it.
    fn present(&mut self, request: Request) -> Result<(), String>;
    /// The PIN for the presented key, as 4 through 63 printable ASCII
    /// bytes; the buffer is zeroed when the operation drops it.
    fn pin(&mut self, request: Request, purpose: PinUse) -> Result<Box<[u8]>, String>;
}

/// Ends an operation from another thread, as a lock does: the token
/// session in flight, a presentation not yet asked for, a publication not
/// yet begun and an unlock not yet returned. Once cancelled it stays
/// cancelled, so each operation the caller may cancel takes a fresh one.
#[derive(Clone)]
pub struct Cancel(Cancellation);

impl Default for Cancel {
    fn default() -> Self {
        Self(Cancellation::new())
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    /// Whether it has been cancelled, so a caller's own long step, such as
    /// reading what an import brings, ends with the operation.
    pub fn cancelled(&self) -> bool {
        self.0.cancelled()
    }
}

fn cancelled() -> Error {
    Error::Token(TokenError::Failed(Transaction::Interrupted(
        Interruption::Cancelled,
    )))
}

/// A refused or failed operation. Its text, and its `Debug`, name the
/// reason without any PIN, entry content or token output.
#[derive(PartialEq, Eq)]
pub struct Failure(pub(super) Error);

impl Failure {
    /// The entry changed since it was read; nothing was saved.
    pub fn stale(&self) -> bool {
        self.0 == Error::Entry(EntryError::Stale)
    }

    /// Publication may or may not have happened; lock and unlock again.
    pub fn uncertain(&self) -> bool {
        self.0 == Error::Uncertain
    }

    /// The caller's `Cancel` or its declining `Prompt` ended the operation.
    pub fn cancelled(&self) -> bool {
        self.0 == cancelled()
    }
}

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Failure").field(&self.to_string()).finish()
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Error::Token(token) => f.write_str(token_text(token)),
            Error::Store(reason) => write!(f, "the vault store refused: {reason}"),
            Error::State(reason) => f.write_str(reason),
            Error::Refused(reason) => f.write_str(reason),
            Error::Entry(entry) => f.write_str(match entry {
                EntryError::Missing => "the entry no longer exists",
                EntryError::Stale => crate::notebook_wire::STALE,
                EntryError::Title => "a title is 1 to 512 bytes of text without control characters",
                EntryError::Duplicate => "another entry has this title",
                EntryError::Body => "the entry is too large",
                EntryError::Full => {
                    "the notebook is full, at 16,384 entries or 4 MiB of text; delete or shorten some first"
                }
                EntryError::Credential => "invalid credential or conflicting account binding",
            }),
            Error::Uncertain => f.write_str(crate::notebook_wire::UNCERTAIN),
        }
    }
}

impl std::error::Error for Failure {}

/// A token failure in the words every notebook window shows; the trusted
/// service's replies use them too.
pub(super) fn token_text(error: &TokenError) -> &'static str {
    match error {
        TokenError::Unavailable => "no security key is connected",
        TokenError::Denied => "the host's device policy denies this account the security key",
        TokenError::Several => "more than one security key is connected; connect only one",
        TokenError::Host(reason) => reason,
        TokenError::Failed(failed) => match failed {
            Transaction::Interrupted(Interruption::Cancelled) => "cancelled",
            Transaction::Interrupted(Interruption::Expired) => {
                "the security key did not finish in time"
            }
            Transaction::Interrupted(Interruption::Closed) => "the security key was disconnected",
            Transaction::Transport => "the security key's connection failed",
            Transaction::Protocol(_) => "the security key's answer was refused",
            Transaction::PinInput => "a PIN is 4 to 63 printable ASCII characters",
            Transaction::Entropy => "kernel entropy is unavailable",
            Transaction::Status(status) => match status {
                Status::PinInvalid => "wrong PIN",
                Status::PinBlocked | Status::PinAuthBlocked => {
                    "the security key's PIN is blocked; see the key's own recovery"
                }
                Status::PinAuthInvalid => "the security key refused the PIN exchange",
                Status::PinNotSet => "the security key has no PIN set",
                Status::PinRequired => "the security key requires a PIN",
                Status::PinPolicy => "the PIN does not meet the security key's policy",
                Status::NoCredential => "this security key is not enrolled in the vault",
                Status::CredentialExcluded => {
                    "this security key is already enrolled; connect a different one"
                }
                Status::TouchTimeout | Status::ActionTimeout => {
                    "the security key was not touched in time"
                }
                Status::Cancelled | Status::Denied | Status::Other(_) => {
                    "the security key refused the operation"
                }
            },
        },
        TokenError::Computer(computer) => match computer {
            Computer::Standalone => "this computer's TPM holds a notebook key only on td",
            Computer::Unadmitted => {
                "this computer's TPM can hold a notebook key only when the disk was unlocked with the TPM and a PIN"
            }
            Computer::Unreachable => "this computer's TPM could not be reached",
            Computer::Policy => {
                "this computer's TPM does not limit wrong PINs as td requires, so it cannot hold a notebook key"
            }
            Computer::Lockout => {
                "this computer's TPM refuses PINs for now after too many wrong ones; try again later"
            }
            Computer::Foreign => "that key belongs to another computer's TPM",
            Computer::PinLength => {
                "a PIN for this computer's TPM is 6 to 63 printable ASCII characters"
            }
            Computer::Held => "this computer's TPM already holds a key of this notebook",
            Computer::Headroom => {
                "this computer's TPM has few PIN tries left; wait or use your security key"
            }
            Computer::Changed => {
                "this computer's TPM no longer matches what this boot proved; restart before using it"
            }
            Computer::Object => "that key's sealed object is not one td made",
        },
    }
}

pub use super::MailBinding;

/// An entry as the notebook list shows it.
pub struct Summary<'a> {
    pub id: EntryId,
    pub revision: u64,
    pub title: &'a str,
}

/// An entry's whole stored text.
pub struct Entry<'a> {
    pub id: EntryId,
    pub revision: u64,
    pub title: &'a str,
    pub body: &'a [u8],
    pub password: Option<&'a [u8]>,
    pub bindings: &'a [MailBinding],
}

/// A change against the revision the caller last read. Its text is
/// cleared when it is dropped: unapplied, refused or saved.
pub enum Change {
    Credential {
        id: Option<EntryId>,
        base: u64,
        title: String,
        body: Option<String>,
        password: Option<String>,
    },
    Create {
        title: String,
        body: String,
    },
    Edit {
        id: EntryId,
        base: u64,
        title: String,
        body: String,
    },
    Rename {
        id: EntryId,
        base: u64,
        title: String,
    },
    Delete {
        id: EntryId,
        base: u64,
    },
    Password {
        id: EntryId,
        base: u64,
        password: Option<String>,
    },
    Binding {
        id: EntryId,
        base: u64,
        binding: MailBinding,
        allow: bool,
    },
}

impl Drop for Change {
    fn drop(&mut self) {
        match self {
            Self::Credential {
                title,
                body,
                password,
                ..
            } => {
                wipe(title);
                if let Some(body) = body {
                    wipe(body);
                }
                if let Some(password) = password {
                    wipe(password);
                }
            }
            Self::Create { title, body } | Self::Edit { title, body, .. } => {
                wipe(title);
                wipe(body);
            }
            Self::Rename { title, .. } => wipe(title),
            Self::Password { password, .. } => {
                if let Some(password) = password {
                    wipe(password);
                }
            }
            Self::Delete { .. } | Self::Binding { .. } => {}
        }
    }
}

fn wipe(text: &mut String) {
    let mut bytes = std::mem::take(text).into_bytes();
    bytes.fill(0);
    // Keeps the clearing from being removed as a dead store.
    std::hint::black_box(&mut bytes);
}

impl From<Change> for notebook::Change {
    fn from(mut change: Change) -> Self {
        // The text moves into clearing owners; what drops here is empty.
        let take = std::mem::take;
        match &mut change {
            Change::Credential {
                id,
                base,
                title,
                body,
                password,
            } => Self::Credential {
                id: *id,
                base: *base,
                title: Text::new(take(title)),
                body: body.take().map(Text::new),
                password: password.take().map(Text::new),
            },
            Change::Create { title, body } => Self::Create {
                title: Text::new(take(title)),
                body: Text::new(take(body)),
            },
            Change::Edit {
                id,
                base,
                title,
                body,
            } => Self::Edit {
                id: *id,
                base: *base,
                title: Text::new(take(title)),
                body: Text::new(take(body)),
            },
            Change::Rename { id, base, title } => Self::Rename {
                id: *id,
                base: *base,
                title: Text::new(take(title)),
            },
            Change::Password { id, base, password } => Self::Password {
                id: *id,
                base: *base,
                password: password.take().map(Text::new),
            },
            Change::Binding {
                id,
                base,
                binding,
                allow,
            } => Self::Binding {
                id: *id,
                base: *base,
                binding: binding.clone(),
                allow: *allow,
            },
            Change::Delete { id, base } => Self::Delete {
                id: *id,
                base: *base,
            },
        }
    }
}

/// The identity and revision a change committed; a delete has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    pub id: EntryId,
    pub revision: Option<u64>,
}

/// An unlocked notebook. Dropping it is the lock: the session's key and
/// plaintext go with it.
pub struct Vault(Session);

impl Vault {
    /// Entries in stored order.
    pub fn entries(&self) -> impl ExactSizeIterator<Item = Summary<'_>> {
        self.0.entries().map(|entry| Summary {
            id: entry.id,
            revision: entry.revision,
            title: entry.title,
        })
    }

    pub fn entry(&self, id: &EntryId) -> Option<Entry<'_>> {
        self.0.entry(id).map(|entry| Entry {
            id: entry.id,
            revision: entry.revision,
            title: entry.title(),
            body: entry.body(),
            password: entry.password(),
            bindings: entry.bindings(),
        })
    }

    /// The vault revision this session holds.
    pub fn revision(&self) -> u64 {
        self.0.revision()
    }

    /// The keys enrolled in the revision this session holds.
    pub fn keys(&self) -> Vec<Key> {
        self.0.keys().into_iter().map(Key::from).collect()
    }

    /// The key that unlocked this session, which authorizes adding a key;
    /// after a replacement revokes it, the replacement.
    pub fn key(&self) -> Option<Key> {
        self.keys()
            .into_iter()
            .find(|key| key.credential == self.0.credential())
    }

    /// The authenticated ciphertext of the revision this session holds,
    /// for an encrypted copy; refused after an uncertain save.
    pub fn export(&self) -> Result<Vec<u8>, Failure> {
        self.0.ciphertext().map(<[u8]>::to_vec).map_err(Failure)
    }
}

/// The largest exported copy; a caller reading one for `keys_of` or
/// `Host::import` reads at most this many bytes plus one, and refuses a
/// copy that reaches the extra byte without reading further.
pub const MAX_COPY: usize = super::MAX_ENVELOPE;

/// What a trusted notebook step authorizes, from the purpose byte root's
/// prompt carries, in the words this module's own prompts use.
pub fn step_operation(purpose: u8) -> Option<&'static str> {
    use lifecycle::Purpose;
    const PURPOSES: &[Purpose] = &[
        Purpose::CreatePrimary,
        Purpose::CreateBackup,
        Purpose::Unlock,
        Purpose::AuthorizeAddKey,
        Purpose::AddKey,
        Purpose::AuthorizeReplaceKey,
        Purpose::ReplaceKey,
        Purpose::Import,
    ];
    PURPOSES
        .iter()
        .find(|known| **known as u8 == purpose)
        .map(|known| known.label())
}

/// The keys enrolled in an exported copy, read without authenticating it,
/// so a person can choose which one to import it with.
pub fn keys_of(copy: &[u8]) -> Result<Vec<Key>, Failure> {
    let vault = LockedVault::decode(copy).map_err(|reason| Failure(Error::Refused(reason)))?;
    Ok(vault
        .unlock_hints()
        .map(|hint| Key {
            role: hint.role.into(),
            kind: hint.factor.kind().into(),
            credential: hint.credential.to_vec(),
        })
        .collect())
}

/// Active swap on this host that can put memory on storage: the kernel
/// may write the process's PINs, keys and entry text there, where they can
/// outlive it, and hibernation writes all of memory the same way. Only
/// `Host::open` makes one, naming every such device; passing it back
/// accepts those devices for this process. The type proves which devices
/// td-secret named, not that a person agreed: the caller must ask.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwapRisk(Vec<String>);

impl SwapRisk {
    /// The devices, as `/proc/swaps` names them.
    pub fn devices(&self) -> &[String] {
        &self.0
    }
}

/// The keys a new vault is created with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Creation {
    /// A primary and a separately presented backup, either of which opens
    /// the vault alone.
    PrimaryAndBackup,
    /// The primary alone: the person's explicit decision that losing that
    /// key, or blocking its PIN, loses the vault. Keys can be added later.
    PrimaryOnly,
}

/// What `Host::open` found.
pub enum Opening {
    Opened(Host),
    /// Swap that can put memory on storage, which the account has not
    /// accepted; nothing was opened.
    Swap(SwapRisk),
}

/// This desktop account's vault in standalone mode: the protected
/// process, the vault directory and the kernel's entropy. Choosing
/// standalone mode is the caller's: on td the notebook uses the admitted
/// service instead, and no failed service request may lead here.
pub struct Host {
    protected: Protected,
    directory: Directory,
    random: Entropy,
    tokens: Entropy,
}

impl Host {
    /// Protects the process and admits the account's vault directory; a
    /// host that cannot keep PINs and keys out of dumps is refused here.
    /// Swap whose pages stay in memory, zram without a writeback device,
    /// is admitted. Any other active swap is returned as a `SwapRisk`
    /// unless `accepted`, one the account accepted from an earlier call,
    /// names every such device; each presentation rechecks that no other
    /// has appeared.
    pub fn open(accepted: Option<SwapRisk>) -> Result<Opening, Failure> {
        let protected = match host::protect(accepted.map(|risk| risk.0).unwrap_or_default()) {
            Ok(protected) => protected,
            Err(Refusal::Swap(devices)) => return Ok(Opening::Swap(SwapRisk(devices))),
            Err(Refusal::Host(reason)) => return Err(Failure(Error::Refused(reason))),
        };
        let directory = host::account_directory().map_err(Failure)?;
        let entropy = || Entropy::open().map_err(|reason| Failure(Error::Refused(reason)));
        Ok(Opening::Opened(Self {
            protected,
            directory,
            random: entropy()?,
            tokens: entropy()?,
        }))
    }

    /// The enrolled keys, or `None` when no vault exists yet.
    pub fn keys(&self) -> Result<Option<Vec<Key>>, Failure> {
        if !lifecycle::exists(&self.directory).map_err(Failure)? {
            return Ok(None);
        }
        let keys = lifecycle::keys(&self.directory).map_err(Failure)?;
        Ok(Some(keys.into_iter().map(Key::from).collect()))
    }

    /// Creates the vault, enrolling the primary and then, as `keys` asks,
    /// the backup key. A cancel after publication began cannot stop it: the
    /// vault exists, and the `Vault` returned is the caller's to drop when
    /// it has locked.
    pub fn create(
        &mut self,
        keys: Creation,
        prompt: &mut dyn Prompt,
        cancel: &Cancel,
    ) -> Result<Vault, Failure> {
        let Self {
            protected,
            directory,
            random,
            tokens,
        } = self;
        let backup = matches!(keys, Creation::PrimaryAndBackup).then_some(Kind::SecurityKey);
        with_tokens(protected, tokens, prompt, cancel, |hardware| {
            lifecycle::create(
                directory,
                hardware,
                &mut Random(random),
                Kind::SecurityKey,
                backup,
            )
        })
        .map(Vault)
    }

    /// Unlocks the vault for browsing and saving with `key`, one of `keys`.
    /// A cancel that arrives before the unlocked session is returned drops
    /// it, and the unlock ends as cancelled.
    pub fn unlock(
        &mut self,
        key: &Key,
        prompt: &mut dyn Prompt,
        cancel: &Cancel,
    ) -> Result<Vault, Failure> {
        let Self {
            protected,
            directory,
            random,
            tokens,
        } = self;
        let vault = with_tokens(protected, tokens, prompt, cancel, |hardware| {
            lifecycle::unlock(directory, &key.credential, hardware, &mut Random(random))
        })
        .map(Vault)?;
        if cancel.0.cancelled() {
            drop(vault);
            return Err(Failure(cancelled()));
        }
        Ok(vault)
    }

    /// Places an exported `copy`, authenticated with `key`, one of
    /// `keys_of(copy)`, into this account when it holds no vault. As with
    /// `create`, a `Vault` returned after a late cancel is the caller's to
    /// drop.
    pub fn import(
        &mut self,
        copy: &[u8],
        key: &Key,
        prompt: &mut dyn Prompt,
        cancel: &Cancel,
    ) -> Result<Vault, Failure> {
        let Self {
            protected,
            directory,
            random,
            tokens,
        } = self;
        with_tokens(protected, tokens, prompt, cancel, |hardware| {
            lifecycle::import(
                directory,
                copy,
                &key.credential,
                hardware,
                &mut Random(random),
            )
        })
        .map(Vault)
    }

    /// Enrolls another backup key after authorization by `vault.key()`:
    /// the key it was unlocked with, or that key's replacement.
    pub fn add_key(
        &mut self,
        vault: &mut Vault,
        prompt: &mut dyn Prompt,
        cancel: &Cancel,
    ) -> Result<(), Failure> {
        let Self {
            protected,
            directory,
            random,
            tokens,
        } = self;
        with_tokens(protected, tokens, prompt, cancel, |hardware| {
            vault
                .0
                .add_key(directory, Kind::SecurityKey, hardware, &mut Random(random))
        })
    }

    /// Revokes `revoked`, keys of `vault.keys()`, and enrolls one
    /// replacement, with every retained key taking part; the vault key
    /// rotates and no revoked key opens the result.
    pub fn replace_keys(
        &mut self,
        vault: &mut Vault,
        revoked: &[Key],
        prompt: &mut dyn Prompt,
        cancel: &Cancel,
    ) -> Result<(), Failure> {
        let revoked: Vec<&[u8]> = revoked.iter().map(|key| &key.credential[..]).collect();
        let Self {
            protected,
            directory,
            random,
            tokens,
        } = self;
        with_tokens(protected, tokens, prompt, cancel, |hardware| {
            vault.0.replace_keys(
                directory,
                &revoked,
                Kind::SecurityKey,
                hardware,
                &mut Random(random),
            )
        })
    }

    /// Saves one change under the unlock that opened `vault`; no token is
    /// presented. Memory is rechecked first, as before a presentation, and
    /// a `cancel` before publication publishes nothing.
    pub fn apply(
        &mut self,
        vault: &mut Vault,
        change: Change,
        cancel: &Cancel,
    ) -> Result<Committed, Failure> {
        self.protected
            .recheck()
            .map_err(|reason| Failure(Error::Refused(reason.into())))?;
        let revoked = || cancel.0.cancelled();
        vault
            .0
            .apply(
                &self.directory,
                change.into(),
                &revoked,
                &mut Random(&mut self.random),
            )
            .map(|committed| Committed {
                id: committed.id,
                revision: committed.revision,
            })
            .map_err(Failure)
    }

    /// Saves `changes` as one save under the unlock that opened `vault`,
    /// each against the entries the ones before it left: every change
    /// commits, or, refused or cancelled before publication, none does;
    /// an uncertain failure is uncertain for them all. No token is
    /// presented; memory is rechecked first, and a `cancel` before
    /// publication publishes nothing.
    pub fn apply_all(
        &mut self,
        vault: &mut Vault,
        changes: Vec<Change>,
        cancel: &Cancel,
    ) -> Result<Vec<Committed>, Failure> {
        self.protected
            .recheck()
            .map_err(|reason| Failure(Error::Refused(reason.into())))?;
        let revoked = || cancel.0.cancelled();
        let changes = changes.into_iter().map(notebook::Change::from).collect();
        vault
            .0
            .apply_all(
                &self.directory,
                changes,
                &revoked,
                &mut Random(&mut self.random),
            )
            .map(|committed| {
                committed
                    .into_iter()
                    .map(|committed| Committed {
                        id: committed.id,
                        revision: committed.revision,
                    })
                    .collect()
            })
            .map_err(Failure)
    }
}

/// Runs `operation` over the production token adapter: each presentation
/// asks `prompt` which key to connect, opens the one connected token
/// under `cancel`, and takes its PIN from `prompt`; `cancel` is checked
/// again before any publication.
fn with_tokens<T>(
    protected: &Protected,
    entropy: &mut Entropy,
    prompt: &mut dyn Prompt,
    cancel: &Cancel,
    operation: impl FnOnce(&mut Erased<'_>) -> Result<T, Error>,
) -> Result<T, Failure> {
    // Opening and the PIN prompt both reach the caller's prompt, one after
    // the other and never nested.
    let prompt = RefCell::new(prompt);
    // The transaction reports any PIN prompt error as PIN input; one the
    // prompt itself returned is the person declining.
    let declined = Cell::new(false);
    let decline = || TokenError::Failed(Transaction::Interrupted(Interruption::Cancelled));
    let mut hardware = Hardware {
        open: |presented: Presented<'_>| {
            if cancel.0.cancelled() {
                return Err(decline());
            }
            prompt
                .try_borrow_mut()
                .map_err(|_| TokenError::Host("the key prompt is already in use"))?
                .present(presented.into())
                .map_err(|_| decline())?;
            // A cancel during the presentation or the token's startup is
            // the cancellation, not whatever startup then failed with.
            if cancel.0.cancelled() {
                return Err(decline());
            }
            host::open(protected, presented, &cancel.0).map_err(|error| {
                if cancel.0.cancelled() {
                    decline()
                } else {
                    error
                }
            })
        },
        prompt: |presented: Presented<'_>, purpose: PinPurpose| {
            let purpose = match purpose {
                PinPurpose::Assertion => PinUse::Authorize,
                PinPurpose::Creation => PinUse::Enroll,
                PinPurpose::EnrollmentProof => PinUse::Proof,
            };
            let bytes = prompt
                .try_borrow_mut()
                .map_err(|_| String::from("the PIN prompt is already in use"))?
                .pin(presented.into(), purpose)
                .inspect_err(|_| declined.set(true))?;
            Pin::new(bytes)
        },
        entropy: |bytes: &mut [u8]| entropy.fill(bytes),
    };
    let result = operation(&mut Erased {
        tokens: &mut hardware,
        cancel,
    });
    result.map_err(|error| match error {
        Error::Token(TokenError::Failed(Transaction::PinInput)) if declined.get() => {
            Failure(cancelled())
        }
        error => Failure(error),
    })
}

/// The adapter with its closure types erased, as the lifecycle's generic
/// operations take it, answering revocation from the caller's `Cancel`.
struct Erased<'a> {
    tokens: &'a mut dyn Tokens,
    cancel: &'a Cancel,
}

impl Tokens for Erased<'_> {
    fn enroll(
        &mut self,
        presented: Presented<'_>,
        request: EnrollRequest<'_>,
    ) -> Result<Enrolled, TokenError> {
        self.tokens.enroll(presented, request)
    }

    fn assert(
        &mut self,
        presented: Presented<'_>,
        request: AssertRequest<'_>,
    ) -> Result<Asserted, TokenError> {
        self.tokens.assert(presented, request)
    }

    fn revoked(&self) -> bool {
        self.cancel.0.cancelled()
    }
}

/// The kernel's entropy as the lifecycle reads it.
struct Random<'a>(&'a mut Entropy);

impl Read for Random<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.fill(buffer).map_err(io::Error::other)?;
        Ok(buffer.len())
    }
}

/// The token worker a presentation re-executes this binary as. `args` are
/// the arguments after the program name, as `run` takes them; a program
/// linking this API calls it first and exits with its result when it
/// answers.
pub fn worker(args: &[String]) -> Option<Result<(), String>> {
    match args {
        [role, index, inode, rdev, runtime] if role == "hid-worker-desktop" => {
            Some(fido_device::desktop_worker(index, inode, rdev, runtime))
        }
        _ => None,
    }
}

/// What the host did that a notebook locks for, without waiting on a
/// dirty-document question.
#[derive(Debug)]
pub enum HostEvent {
    /// The session was locked through logind.
    Lock,
    /// The system is about to sleep: lock, then drop the delay.
    Suspend(SleepDelay),
    /// The host's lock and sleep can no longer be watched, and why.
    Lost(String),
}

/// Holds the system's sleep, where logind granted a delay, until dropped;
/// logind's own maximum delay bounds it.
#[derive(Debug)]
pub struct SleepDelay(Option<std::fs::File>);

impl SleepDelay {
    /// Whether this holds the system's sleep.
    pub fn held(&self) -> bool {
        self.0.is_some()
    }
}

/// The host's lock and sleep events for this process's login session,
/// watched through logind on the system bus.
/// Dropping it stops the watch and releases a delay its thread holds.
pub struct HostEvents {
    events: Receiver<events::Event>,
    delays: bool,
    ended: bool,
    _stop: events::Stop,
}

impl HostEvents {
    /// Starts watching; the error says why the host's lock and sleep
    /// cannot be watched. Connecting and setting up can take twenty
    /// seconds, so a window starts it on a thread of its own.
    pub fn watch() -> Result<Self, String> {
        let (events, delays, stop) = events::watch()?;
        Ok(Self {
            events,
            delays,
            ended: false,
            _stop: stop,
        })
    }

    /// Whether logind granted a delay when watching began, so that sleep
    /// waits for the lock. A delay refused after a later wake shows only
    /// in that suspend's `SleepDelay::held`.
    pub fn delays_sleep(&self) -> bool {
        self.delays
    }

    /// The next event already received, without waiting. After the
    /// source is lost there are no more.
    pub fn try_next(&mut self) -> Option<HostEvent> {
        if self.ended {
            return None;
        }
        let event = match self.events.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => {
                events::Event::Lost("the host's events stopped".to_owned())
            }
        };
        Some(match event {
            events::Event::Lock => HostEvent::Lock,
            events::Event::Suspend(delay) => HostEvent::Suspend(SleepDelay(delay)),
            events::Event::Lost(reason) => {
                self.ended = true;
                HostEvent::Lost(reason)
            }
        })
    }
}

/// Root-launched notebook transport. It opens no vault and no token.
/// Admission must happen before the window creates any thread or other fd.
pub struct Trusted {
    wire: crate::notebook_wire::PendingWire,
    protected: host::Protected,
}

/// One private notebook response, cleared when its caller is finished.
pub struct TrustedMessage(crate::notebook_wire::Bytes);
impl TrustedMessage {
    pub fn bytes(&self) -> &[u8] {
        &self.0 .0
    }
}

impl Trusted {
    pub fn open() -> Result<Self, String> {
        let endpoint = crate::operation::notebook_client_startup()?;
        let protected = host::protect_service()?;
        Ok(Self {
            wire: crate::notebook_wire::PendingWire::new(endpoint)?,
            protected,
        })
    }

    pub fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.protected.recheck()?;
        self.wire.queue(crate::notebook_wire::Bytes(bytes.to_vec()))
    }

    pub fn poll(&mut self) -> Result<Option<TrustedMessage>, String> {
        self.protected.recheck()?;
        self.wire.poll().map(|message| message.map(TrustedMessage))
    }
}

impl Drop for Trusted {
    fn drop(&mut self) {
        self.wire.close();
    }
}

#[cfg(test)]
pub(in crate::portable) mod tests {
    use super::super::lifecycle::Purpose;
    use super::*;

    pub(in crate::portable) fn every_failure() -> Vec<Error> {
        let mut errors = vec![
            Error::Store("busy".into()),
            Error::State("no portable vault exists"),
            Error::Refused("bad".into()),
            Error::Uncertain,
            Error::Token(TokenError::Unavailable),
            Error::Token(TokenError::Denied),
            Error::Token(TokenError::Several),
            Error::Token(TokenError::Host(
                "swap the account did not accept, or core dumps, became enabled",
            )),
        ];
        for entry in [
            EntryError::Missing,
            EntryError::Stale,
            EntryError::Title,
            EntryError::Duplicate,
            EntryError::Body,
            EntryError::Full,
        ] {
            errors.push(Error::Entry(entry));
        }
        for failed in [
            Transaction::Interrupted(Interruption::Cancelled),
            Transaction::Interrupted(Interruption::Expired),
            Transaction::Interrupted(Interruption::Closed),
            Transaction::Transport,
            Transaction::Protocol("pin token 1234 rejected".into()),
            Transaction::PinInput,
            Transaction::Entropy,
        ] {
            errors.push(Error::Token(TokenError::Failed(failed)));
        }
        for status in [
            Status::CredentialExcluded,
            Status::Denied,
            Status::Cancelled,
            Status::NoCredential,
            Status::TouchTimeout,
            Status::PinInvalid,
            Status::PinBlocked,
            Status::PinAuthInvalid,
            Status::PinAuthBlocked,
            Status::PinNotSet,
            Status::PinRequired,
            Status::PinPolicy,
            Status::ActionTimeout,
            Status::Other(0x7f),
        ] {
            errors.push(Error::Token(TokenError::Failed(Transaction::Status(
                status,
            ))));
        }
        errors
    }

    #[test]
    fn failure_text_names_a_reason_and_never_token_output() {
        for error in every_failure() {
            let failure = Failure(error);
            let text = failure.to_string();
            assert!(!text.is_empty());
            // A protocol detail is the token's answer: it is not shown,
            // and Debug shows only the same text.
            assert!(!text.contains("1234"), "{text}");
            assert_eq!(format!("{failure:?}"), format!("Failure({text:?})"));
        }
        assert_eq!(
            Failure(Error::Token(TokenError::Failed(Transaction::PinInput))).to_string(),
            "a PIN is 4 to 63 printable ASCII characters"
        );
        let text = |error| Failure(error).to_string();
        assert_eq!(
            text(Error::Token(TokenError::Failed(Transaction::Status(
                Status::PinInvalid
            )))),
            "wrong PIN"
        );
        assert_eq!(
            text(Error::Token(TokenError::Failed(Transaction::Status(
                Status::CredentialExcluded
            )))),
            "this security key is already enrolled; connect a different one"
        );
        assert_eq!(
            text(Error::Token(TokenError::Several)),
            "more than one security key is connected; connect only one"
        );
        assert_eq!(
            text(Error::State("no portable vault exists")),
            "no portable vault exists"
        );
    }

    #[test]
    fn a_cancel_says_it_was_cancelled_through_every_clone() {
        let cancel = Cancel::new();
        let held = cancel.clone();
        assert!(!held.cancelled());
        cancel.cancel();
        assert!(held.cancelled() && cancel.cancelled());
        assert!(!Cancel::new().cancelled());
    }

    #[test]
    fn failure_predicates_name_exactly_their_case() {
        let cancelled = Error::Token(TokenError::Failed(Transaction::Interrupted(
            Interruption::Cancelled,
        )));
        for error in every_failure() {
            let failure = Failure(error);
            assert_eq!(
                failure.stale(),
                failure.0 == Error::Entry(EntryError::Stale)
            );
            assert_eq!(failure.uncertain(), failure.0 == Error::Uncertain);
            assert_eq!(failure.cancelled(), failure.0 == cancelled);
        }
    }

    /// The text names both bounds, so it follows them.
    #[test]
    fn a_full_notebook_names_its_bounds_and_the_way_out() {
        assert_eq!(MAX_ENTRIES, 16_384);
        assert_eq!(super::super::MAX_PLAIN, 4 << 20);
        assert_eq!(
            Failure(Error::Entry(EntryError::Full)).to_string(),
            "the notebook is full, at 16,384 entries or 4 MiB of text; delete or shorten some first"
        );
    }

    #[test]
    fn a_fingerprint_is_the_credential_digest_prefix() {
        let credential = b"credential one";
        let digest = crate::crypto::digest(credential);
        let expected: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(Fingerprint::of(credential).to_string(), expected);
        assert_eq!(expected.len(), 8);
        assert_ne!(Fingerprint::of(b"one"), Fingerprint::of(b"two"));
        let key = Key {
            role: KeyRole::Backup,
            kind: KeyKind::SecurityKey,
            credential: credential.to_vec(),
        };
        assert_eq!(key.fingerprint(), Fingerprint::of(credential));
        assert_eq!(key.role(), KeyRole::Backup);
    }

    #[test]
    fn a_request_names_the_operation_role_and_enrolled_key() {
        let request = Request::from(Presented {
            purpose: Purpose::Unlock,
            role: Role::Primary,
            credential: Some(b"enrolled"),
        });
        assert_eq!(request.operation, Purpose::Unlock.label());
        assert_eq!(request.role, KeyRole::Primary);
        assert_eq!(request.key, Some(Fingerprint::of(b"enrolled")));
        let enrolling = Request::from(Presented {
            purpose: Purpose::CreateBackup,
            role: Role::Backup,
            credential: None,
        });
        assert_eq!((enrolling.role, enrolling.key), (KeyRole::Backup, None));
    }

    #[test]
    fn an_undecodable_copy_has_no_keys() {
        for copy in [&b""[..], b"TDVAULT2", &[0; 64]] {
            assert!(keys_of(copy).is_err());
        }
    }

    #[test]
    fn only_the_desktop_worker_argv_is_answered() {
        let args = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        for other in [
            args(&[]),
            args(&["hid-worker", "1", "2", "3"]),
            args(&["hid-worker-desktop", "1", "2", "3"]),
            args(&["hid-worker-desktop", "1", "2", "3", "/run", "extra"]),
            args(&["--help"]),
        ] {
            assert!(worker(&other).is_none(), "{other:?}");
        }
    }

    #[test]
    fn a_change_keeps_its_identity_base_and_text() {
        let id = [7; 16];
        match notebook::Change::from(Change::Edit {
            id,
            base: 3,
            title: "t".into(),
            body: "b".into(),
        }) {
            notebook::Change::Edit {
                id: changed, base, ..
            } => assert_eq!((changed, base), (id, 3)),
            _ => panic!("an edit stays an edit"),
        }
        assert!(matches!(
            notebook::Change::from(Change::Delete { id, base: 9 }),
            notebook::Change::Delete { base: 9, .. }
        ));
        assert!(matches!(
            notebook::Change::from(Change::Rename {
                id,
                base: 1,
                title: "r".into()
            }),
            notebook::Change::Rename { base: 1, .. }
        ));
        assert!(matches!(
            notebook::Change::from(Change::Create {
                title: "c".into(),
                body: String::new()
            }),
            notebook::Change::Create { .. }
        ));
    }

    #[test]
    fn host_events_end_with_the_source_lost() {
        let (send, events) = std::sync::mpsc::channel();
        let mut host = HostEvents {
            events,
            delays: true,
            ended: false,
            _stop: events::Stop(std::os::unix::net::UnixStream::pair().unwrap().0),
        };
        assert!(host.delays_sleep());
        assert!(host.try_next().is_none());
        send.send(events::Event::Lock).unwrap();
        send.send(events::Event::Suspend(None)).unwrap();
        assert!(matches!(host.try_next(), Some(HostEvent::Lock)));
        let Some(HostEvent::Suspend(delay)) = host.try_next() else {
            panic!("no suspend");
        };
        assert!(!delay.held());
        drop(send);
        let Some(HostEvent::Lost(reason)) = host.try_next() else {
            panic!("a watcher that ended was not lost");
        };
        assert_eq!(reason, "the host's events stopped");
        assert!(host.try_next().is_none());

        let (send, events) = std::sync::mpsc::channel();
        let mut host = HostEvents {
            events,
            delays: false,
            ended: false,
            _stop: events::Stop(std::os::unix::net::UnixStream::pair().unwrap().0),
        };
        send.send(events::Event::Lost("gone".to_owned())).unwrap();
        send.send(events::Event::Lock).unwrap();
        assert!(matches!(host.try_next(), Some(HostEvent::Lost(reason)) if reason == "gone"));
        assert!(host.try_next().is_none());
    }
}
