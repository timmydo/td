//! What the window and the vault's thread say to each other. The window
//! names keys by their place in the list it was given and never holds a
//! credential; every title and body travels in a clearing owner.

use std::path::PathBuf;

use crate::plain::{Bytes, Text};

pub use td_secret::pass::MailBinding;

pub type EntryId = [u8; 16];

/// The largest encrypted copy, td-secret's `pass::MAX_COPY`; a file
/// larger is not offered for restoring.
pub const MAX_COPY: usize = 4 * 1024 * 1024 + 16 + 65 + 8 * 1196;

/// The notebook's bounds, td-secret's: the most entries, the longest
/// title and the largest body, in bytes. A password store's entry past
/// them is not imported.
pub const MAX_ENTRIES: usize = 16 * 1024;
pub const MAX_TITLE: usize = 512;
pub const MAX_BODY: usize = 64 * 1024;
/// Longest PIN the window can submit to a notebook key.
pub const PIN_BYTES: usize = 63;
/// How long td's vault service keeps the notebook unlocked, in minutes.
pub const SESSION_MINUTES: u64 = 15;

/// One operation the window may abandon: its prompts and its answer carry
/// the same number, so a late answer is told from the current one.
pub type Op = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Primary,
    Backup,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Backup => "backup",
        }
    }
}

/// What holds a key's secret: a security key, or a computer's TPM,
/// which only td's trusted notebook offers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyKind {
    SecurityKey,
    Computer,
}

/// An enrolled key as a person tells it apart: its role, its kind and
/// its fingerprint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KeyLabel {
    pub role: Role,
    pub kind: KeyKind,
    pub fingerprint: String,
}

/// The key as the window names it.
impl std::fmt::Display for KeyLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            KeyKind::SecurityKey => write!(f, "{} key {}", self.role.name(), self.fingerprint),
            KeyKind::Computer => write!(
                f,
                "{} key {}, a computer's TPM",
                self.role.name(),
                self.fingerprint
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PinUse {
    Authorize,
    Enroll,
    Proof,
}

/// The keys an unlocked notebook holds, and the one that authorizes adding
/// a key: the key it was unlocked with, or that key's replacement.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Keys {
    pub labels: Vec<KeyLabel>,
    pub using: Option<usize>,
}

/// A token presentation the operation waits on: `pin` is `None` while it
/// asks for the key to be connected, then the PIN's use. `computer` is a
/// step of this computer's TPM, which asks only for its PIN.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ask {
    pub operation: &'static str,
    pub role: Role,
    pub key: Option<String>,
    pub pin: Option<PinUse>,
    pub computer: bool,
}

/// An entry as the list shows it.
#[derive(Debug)]
pub struct Item {
    pub id: EntryId,
    pub revision: u64,
    pub title: Text,
}

/// A change against the entry revision the window last read.
#[derive(Debug)]
pub enum Change {
    Credential {
        id: Option<EntryId>,
        base: u64,
        title: Text,
        body: Option<Text>,
        password: Text,
    },
    Create {
        title: Text,
        body: Text,
    },
    Edit {
        id: EntryId,
        base: u64,
        title: Text,
        body: Text,
    },
    Rename {
        id: EntryId,
        base: u64,
        title: Text,
    },
    Delete {
        id: EntryId,
        base: u64,
    },
}

#[derive(Debug)]
pub enum Command {
    BindMail {
        op: Op,
        id: EntryId,
        base: u64,
        binding: MailBinding,
    },
    /// Protect the process, admit the vault directory and list its keys.
    Open,
    /// Open again, the person having accepted the swap the last `Swap`
    /// reply named, for this process.
    AcceptSwap,
    /// Create a notebook with a primary of `primary`'s kind and a backup
    /// of `backup`'s or, when it is `None`, the primary alone, as the
    /// person chose.
    Create {
        op: Op,
        primary: KeyKind,
        backup: Option<KeyKind>,
    },
    Unlock {
        op: Op,
        key: usize,
    },
    Read {
        id: EntryId,
    },
    Apply {
        op: Op,
        change: Change,
    },
    /// Enroll another backup key of `kind`.
    AddKey {
        op: Op,
        kind: KeyKind,
    },
    /// Revoke the unlocked notebook's keys `revoked` and enroll one
    /// replacement of `kind`; the vault key rotates.
    ReplaceKeys {
        op: Op,
        revoked: Vec<usize>,
        kind: KeyKind,
    },
    /// Write the unlocked notebook's encrypted copy, as a new file, into
    /// `folder`.
    Export {
        op: Op,
        folder: PathBuf,
    },
    /// Read an encrypted copy to restore and list the keys it opens with.
    ReadCopy {
        op: Op,
        path: PathBuf,
    },
    /// Place the copy read, authenticated with its key `key`, into this
    /// account, which holds no vault.
    Import {
        op: Op,
        key: usize,
    },
    /// Read the password store in `folder` for import into the unlocked
    /// notebook, decrypting each entry with gpg; the thread keeps what
    /// it read and names the titles the notebook already holds.
    ReadStore {
        op: Op,
        folder: PathBuf,
    },
    /// Import the store the read `read` brought: every entry whose title
    /// is new, and of those whose title the notebook holds, in the order
    /// they were named, each one `replace` says to replace. One save.
    ImportStore {
        op: Op,
        read: Op,
        replace: Vec<bool>,
    },
    /// Give up the store the read `op` brought, importing nothing; a
    /// later read's is kept.
    DropStore {
        op: Op,
    },
    /// Drop the unlocked vault, any copy read to restore and any store
    /// read to import.
    Lock,
}

/// The person's answer to the current `Ask`.
#[derive(Debug)]
pub enum Answer {
    Proceed,
    Pin(Bytes),
    Decline,
}

/// Why an operation failed, in words without notebook content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    pub text: String,
    pub stale: bool,
    pub uncertain: bool,
    pub cancelled: bool,
}

/// A failure of the window's own: neither of the vault's two refusals.
impl From<String> for Failure {
    fn from(text: String) -> Self {
        Self {
            stale: false,
            uncertain: false,
            text,
            cancelled: false,
        }
    }
}

#[derive(Debug)]
pub enum Reply {
    MailRequests(Vec<MailBinding>),
    MailBound {
        op: Op,
        id: EntryId,
        revision: u64,
    },
    /// The enrolled keys, `None` when the account holds no vault yet.
    Opened {
        keys: Option<Vec<KeyLabel>>,
    },
    /// Swap on these devices can put memory on storage; nothing is open
    /// until the person accepts it with `AcceptSwap`.
    Swap {
        devices: Vec<String>,
    },
    /// This host cannot keep the notebook; nothing further is possible.
    Refused {
        text: String,
    },
    Ask {
        op: Op,
        ask: Ask,
    },
    Unlocked {
        op: Op,
        entries: Vec<Item>,
        keys: Keys,
    },
    Entry {
        id: EntryId,
        revision: u64,
        title: Text,
        body: Bytes,
        password: Text,
    },
    /// The entry asked for is gone.
    Missing {
        id: EntryId,
    },
    Committed {
        op: Op,
        id: EntryId,
        revision: Option<u64>,
    },
    Failed {
        op: Op,
        failure: Failure,
    },
    /// A key operation committed; the unlocked notebook's keys now.
    Keys {
        op: Op,
        keys: Keys,
    },
    /// The encrypted copy is written, at `path`.
    Exported {
        op: Op,
        path: String,
    },
    /// A copy is read; it opens with any of `keys`.
    Copy {
        op: Op,
        keys: Vec<KeyLabel>,
    },
    /// Reading a password store: `done` of its `total` entries are read.
    Reading {
        op: Op,
        done: usize,
        total: usize,
    },
    /// The store is read: `found` entries can be imported, of which
    /// `held` name, in order, the titles the notebook already holds;
    /// `skipped` cannot be, each with why.
    Store {
        op: Op,
        found: usize,
        held: Vec<Text>,
        skipped: Vec<(Text, &'static str)>,
    },
    /// The store's entries are saved: the notebook's entries now, and
    /// how many were created, replaced and kept as they were.
    Imported {
        op: Op,
        entries: Vec<Item>,
        created: usize,
        replaced: usize,
        kept: usize,
    },
    /// The vault is dropped; the keys are listed again for the next unlock.
    Locked {
        keys: Option<Vec<KeyLabel>>,
    },
}

/// What the host did, as the window learns it.
#[derive(Debug, Eq, PartialEq)]
pub enum HostEvent {
    /// The host's lock and sleep are watched from now on.
    Watched,
    /// The session was locked.
    Lock,
    /// The system is about to sleep; sleep waits, where it can, until
    /// the window has locked.
    Suspend,
    /// The host's lock and sleep can no longer be watched, and why.
    Lost(String),
    /// They could not be watched at all, and why.
    Unwatched(String),
    /// They are watched, but sleep did not wait for the lock: refused
    /// at the start, or at the first sleep without a delay.
    Undelayed,
}
