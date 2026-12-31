//! Requests and outcomes shared by the JMAP adapters.
pub use crate::ports::CommitFailure as CommitError;
use crate::{
    admission::logical,
    format::{self, Sequence},
    ids::{AccountId, BlobId, DeviceId, EmailId, MailboxId, StoreEpoch, ThreadId},
    ports::{self, Deadline},
};

#[derive(Debug)]
pub enum UploadError {
    Store(ports::Error),
    Ledger(logical::Error),
    Format(format::Error),
}
impl From<ports::Error> for UploadError {
    fn from(value: ports::Error) -> Self {
        Self::Store(value)
    }
}
impl From<logical::Error> for UploadError {
    fn from(value: logical::Error) -> Self {
        Self::Ledger(value)
    }
}
impl From<format::Error> for UploadError {
    fn from(value: format::Error) -> Self {
        Self::Format(value)
    }
}
impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Ledger(e) => e.fmt(f),
            Self::Format(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for UploadError {}

pub use crate::email_mutation::{Update as EmailUpdate, MAX_UPDATES as MAX_EMAIL_UPDATES};

pub type EmailResults<T> = MutationResults<T, MAX_EMAIL_UPDATES>;
pub type MailboxResults = MutationResults<MailboxCreateResult, MAX_MAILBOX_CREATES>;

/// One bounded result tag per input. No allocation after publication.
#[derive(Debug)]
pub struct MutationResults<T, const N: usize> {
    tags: [T; N],
    len: usize,
}
impl<T, const N: usize> MutationResults<T, N> {
    pub fn as_slice(&self) -> &[T] {
        self.tags.get(..self.len).unwrap_or_default()
    }
}
impl<T, const N: usize> std::ops::Deref for MutationResults<T, N> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}
impl<T: Copy, const N: usize> MutationResults<T, N> {
    fn convert<R: Copy>(
        rows: &[R],
        empty: T,
        decode: impl Fn(R) -> Option<T>,
    ) -> Result<Self, ports::Error> {
        let mut tags = [empty; N];
        let out = tags.get_mut(..rows.len()).ok_or(ports::Error::Corrupt)?;
        for (slot, &result) in out.iter_mut().zip(rows) {
            *slot = decode(result).ok_or(ports::Error::Corrupt)?;
        }
        Ok(Self {
            tags,
            len: rows.len(),
        })
    }
}
impl EmailResults<EmailUpdateResult> {
    pub(crate) fn updates(
        rows: &[crate::email_mutation::UpdateResult],
    ) -> Result<Self, ports::Error> {
        use crate::email_mutation::UpdateResult;
        Self::convert(rows, EmailUpdateResult::NotFound, |result| {
            Some(match result {
                UpdateResult::Updated => EmailUpdateResult::Updated,
                UpdateResult::NotFound => EmailUpdateResult::NotFound,
                UpdateResult::InvalidMailbox => EmailUpdateResult::InvalidMailbox,
                UpdateResult::Destroyed => return None,
            })
        })
    }
}
impl EmailResults<EmailDestroyResult> {
    pub(crate) fn deletions(
        rows: &[crate::email_mutation::UpdateResult],
    ) -> Result<Self, ports::Error> {
        use crate::email_mutation::UpdateResult;
        Self::convert(rows, EmailDestroyResult::NotFound, |result| {
            Some(match result {
                UpdateResult::Destroyed => EmailDestroyResult::Destroyed,
                UpdateResult::NotFound => EmailDestroyResult::NotFound,
                UpdateResult::InvalidMailbox | UpdateResult::Updated => return None,
            })
        })
    }
}
/// Apply only after a known successful submission. Filing is an independent
/// Email transaction and must never replace the submission's durable outcome.
pub struct FilingRequest {
    pub account: AccountId,
    pub device: DeviceId,
    pub email: EmailId,
    pub movement: Option<(MailboxId, MailboxId)>,
    pub deadline: Deadline,
}

/// Passive inputs. Authorization and account state are checked under coordination.
#[derive(Clone, Copy, Debug)]
pub struct EmailUpdateRequest<'a> {
    pub account: AccountId,
    pub device: DeviceId,
    pub expected: Option<(StoreEpoch, Sequence)>,
    pub updates: &'a [EmailUpdate],
    pub deadline: Deadline,
}
#[derive(Debug)]
#[must_use = "preserve the durable result even when admission has stopped"]
pub struct EmailUpdateCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub outcome: Result<Sequence, CommitError>,
    /// In request order; refused objects have no writes or history.
    pub results: EmailResults<EmailUpdateResult>,
    pub admission_stopped: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmailUpdateResult {
    Updated,
    NotFound,
    InvalidMailbox,
}

pub const MAX_EMAIL_DESTROYS: usize = MAX_EMAIL_UPDATES;
#[derive(Clone, Copy, Debug)]
pub struct EmailDestroyRequest<'a> {
    pub account: AccountId,
    pub device: DeviceId,
    pub expected: Option<(StoreEpoch, Sequence)>,
    pub emails: &'a [EmailId],
    pub deadline: Deadline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmailDestroyResult {
    Destroyed,
    NotFound,
}
#[derive(Debug)]
#[must_use = "only a known commit makes the planned deletions durable"]
pub struct EmailDestroyCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub outcome: Result<Sequence, CommitError>,
    /// Planned per-object outcomes; durable only when outcome is Ok.
    pub results: EmailResults<EmailDestroyResult>,
    pub admission_stopped: bool,
}

pub use crate::mailbox_mutation::MAX_CREATES as MAX_MAILBOX_CREATES;

/// Where a folder is to go.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxPlace {
    Top,
    In(MailboxId),
    /// Into one that this server never gave out.
    Nowhere,
}

/// A folder to make.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NewMailbox<'a> {
    /// Empty if what was asked for may not be.
    pub name: &'a str,
    pub place: MailboxPlace,
    pub order: u32,
    pub subscribed: bool,
}

#[derive(Clone, Copy)]
pub struct MailboxCreateRequest<'a> {
    pub account: AccountId,
    pub device: DeviceId,
    pub expected: Option<(StoreEpoch, Sequence)>,
    pub folders: &'a [NewMailbox<'a>],
    pub deadline: Deadline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxCreateResult {
    Created(MailboxId),
    OverQuota,
    InvalidName,
    InvalidParent,
    AlreadyExists,
}
#[derive(Debug)]
#[must_use = "preserve the durable result even when admission has stopped"]
pub struct MailboxCreateCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub outcome: Result<Sequence, CommitError>,
    /// A quota refusal leaves the sequence unchanged and has no
    /// receipt. Created ids are durable only when outcome is Ok.
    pub results: MailboxResults,
    pub admission_stopped: bool,
}

#[derive(Debug)]
#[must_use = "preserve known publication even if accounting or cleanup fails"]
pub struct DraftCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub email: EmailId,
    pub blob: BlobId,
    pub thread: ThreadId,
    pub size: u64,
    pub outcome: Result<Sequence, CommitError>,
    pub admission_stopped: bool,
    pub cleanup_error: Option<ports::Error>,
}

#[derive(Clone, Copy)]
pub struct MailboxDeleteRequest {
    pub account: AccountId,
    pub device: DeviceId,
    pub expected: Option<(StoreEpoch, Sequence)>,
    pub mailbox: Option<MailboxId>,
    pub deadline: Deadline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxDeleteResult {
    Destroyed,
    NotFound,
    Forbidden,
    HasChild,
    HasEmail,
}
#[derive(Debug)]
#[must_use = "preserve the durable result even when admission has stopped"]
pub struct MailboxDeleteCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub outcome: Result<Sequence, CommitError>,
    pub result: Option<MailboxDeleteResult>,
    pub admission_stopped: bool,
}

/// What is to be another way of a folder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MailboxEdit<'a> {
    pub name: Option<&'a str>,
    pub place: Option<MailboxPlace>,
    pub order: Option<u32>,
    pub subscribed: Option<bool>,
}
#[derive(Clone, Copy)]
pub struct MailboxEditRequest<'a> {
    pub account: AccountId,
    pub device: DeviceId,
    pub expected: Option<(StoreEpoch, Sequence)>,
    pub mailbox: Option<MailboxId>,
    /// None if what was asked for may not be.
    pub edit: Option<MailboxEdit<'a>>,
    pub deadline: Deadline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MailboxEditResult {
    /// It is as asked, and may have been before.
    Updated,
    NotFound,
    Invalid,
    InvalidName,
    InvalidParent,
    AlreadyExists,
}
#[derive(Debug)]
#[must_use = "preserve the durable result even when admission has stopped"]
pub struct MailboxEditCompletion {
    pub before_epoch: StoreEpoch,
    pub before_sequence: Sequence,
    pub outcome: Result<Sequence, CommitError>,
    pub result: MailboxEditResult,
}

impl MailboxResults {
    pub(crate) fn creations(
        rows: &[crate::mailbox_mutation::ResultEntry],
    ) -> Result<Self, ports::Error> {
        use crate::mailbox_mutation::ResultEntry;
        Self::convert(rows, MailboxCreateResult::InvalidName, |result| {
            Some(match result {
                ResultEntry::Created(id) => MailboxCreateResult::Created(id),
                ResultEntry::OverQuota => MailboxCreateResult::OverQuota,
                ResultEntry::InvalidName => MailboxCreateResult::InvalidName,
                ResultEntry::InvalidParent => MailboxCreateResult::InvalidParent,
                ResultEntry::AlreadyExists => MailboxCreateResult::AlreadyExists,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::email_mutation::UpdateResult::*;

    #[test]
    fn closed_result_family_at_full_width() {
        let mut rows = [Updated; MAX_EMAIL_UPDATES];
        *rows.first_mut().unwrap() = InvalidMailbox;
        *rows.last_mut().unwrap() = NotFound;
        let result = EmailResults::updates(&rows).unwrap();
        assert_eq!(result.len(), MAX_EMAIL_UPDATES);
        assert_eq!(result.first(), Some(&EmailUpdateResult::InvalidMailbox));
        assert_eq!(result.last(), Some(&EmailUpdateResult::NotFound));
        assert_eq!(
            EmailResults::deletions(&rows).err(),
            Some(ports::Error::Corrupt)
        );
        assert_eq!(
            EmailResults::updates(&[Destroyed]).err(),
            Some(ports::Error::Corrupt)
        );
        assert_eq!(
            EmailResults::deletions(&[Destroyed, NotFound])
                .unwrap()
                .as_slice(),
            [EmailDestroyResult::Destroyed, EmailDestroyResult::NotFound]
        );
        assert!(EmailResults::updates(&[]).unwrap().is_empty());
        assert!(EmailResults::deletions(&[]).unwrap().is_empty());
        assert_eq!(
            EmailResults::deletions(&[NotFound; MAX_EMAIL_DESTROYS + 1]).err(),
            Some(ports::Error::Corrupt)
        );
    }

    #[test]
    fn mailbox_results_keep_batch_order() {
        use crate::mailbox_mutation::ResultEntry as Entry;
        let id = MailboxId::from_bytes([7; 16]);
        let mut rows = [Entry::OverQuota; MAX_MAILBOX_CREATES];
        *rows.first_mut().unwrap() = Entry::InvalidName;
        *rows.last_mut().unwrap() = Entry::AlreadyExists;
        let results = MailboxResults::creations(&rows).unwrap();
        assert_eq!(results.len(), MAX_MAILBOX_CREATES);
        assert_eq!(results.first(), Some(&MailboxCreateResult::InvalidName));
        assert_eq!(results.get(1), Some(&MailboxCreateResult::OverQuota));
        assert_eq!(results.last(), Some(&MailboxCreateResult::AlreadyExists));
        assert_eq!(
            MailboxResults::creations(&[Entry::Created(id)])
                .unwrap()
                .as_slice(),
            [MailboxCreateResult::Created(id)]
        );
        assert!(MailboxResults::creations(&[]).unwrap().is_empty());
        assert_eq!(
            MailboxResults::creations(&[Entry::InvalidName; MAX_MAILBOX_CREATES + 1]).err(),
            Some(ports::Error::Corrupt)
        );
    }
}
