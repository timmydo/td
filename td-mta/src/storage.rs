//! What a request asks of the store, what it gets back, and how much at once.
use crate::{
    format::{
        key::Key,
        row::{MailboxRow, Row},
    },
    ids::{EmailId, IdentityId, MailboxId, SubmissionId, ThreadId},
    mailbox_response::MailboxCounts,
    ports::{Error, ViewIdentity},
    sync::QueryState,
};

/// The longest message a request reads.
pub const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
/// The emails whose stored values are asked for at once.
pub const MAX_METADATA_IDS: usize = 16;
pub const MAX_EMAIL_PAGE: usize = 1024;
pub const MAX_SUBMISSION_PAGE: usize = 1024;
/// The most folders an account has: a request reads and answers them whole,
/// about 5 MB for this many.
pub const MAX_MAILBOXES: usize = 10_000;

/// An email's place in a list by time, which it keeps.
pub type Place = (i64, EmailId);

/// The folder filters of td-mail's Email/query.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmailScope {
    All,
    Mailbox(MailboxId),
    Empty,
}
#[derive(Clone, Copy, Debug)]
pub struct EmailQuery {
    pub scope: EmailScope,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub ascending: bool,
    pub position: u64,
    pub limit: usize,
    pub calculate_total: bool,
}
#[derive(Debug)]
pub struct EmailPage {
    pub state: QueryState,
    pub position: u64,
    pub ids: Vec<EmailId>,
    pub total: Option<u64>,
    pub has_more: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubmissionMetadata {
    pub view: ViewIdentity,
    pub submission: SubmissionId,
    pub email: EmailId,
    pub thread: ThreadId,
    pub identity: IdentityId,
    pub send_at: i64,
}
#[derive(Clone, Copy, Debug)]
pub struct SubmissionQuery {
    pub identity: IdentityId,
    pub after: i64,
    pub before: i64,
    pub ascending: bool,
    pub position: u64,
    pub limit: usize,
    pub calculate_total: bool,
}
#[derive(Debug)]
pub struct SubmissionPage {
    pub state: QueryState,
    pub position: u64,
    pub ids: Vec<SubmissionId>,
    pub total: Option<u64>,
    pub has_more: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Mailbox {
    pub id: MailboxId,
    pub name: String,
    pub parent: Option<MailboxId>,
    pub role: Option<String>,
    pub sort_order: u32,
    pub subscribed: bool,
    pub changed: u64,
    pub counts: MailboxCounts,
}
impl Mailbox {
    pub fn row(&self) -> MailboxRow<'_> {
        MailboxRow {
            name: &self.name,
            parent: self.parent,
            role: self.role.as_deref(),
            sort_order: self.sort_order,
            subscribed: self.subscribed,
        }
    }
    /// Whether this row can stand in a list that shows `identity`.
    pub(crate) fn check(&self, identity: ViewIdentity) -> Result<(), Error> {
        Row::Mailbox(self.row())
            .validate_key(Key::Mailbox(self.id))
            .map_err(|_| Error::Corrupt)?;
        let counts = &self.counts;
        if self.changed > identity.committed_sequence.number()
            || counts.unread_emails > counts.total_emails
            || counts.total_threads > counts.total_emails
            || counts.unread_threads > counts.total_threads
            || counts.unread_threads > counts.unread_emails
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

/// Whether `mailboxes` are in the order of their ids, each with its parents
/// and none its own parent.
pub(crate) fn hierarchy(mailboxes: &[Mailbox]) -> Result<(), Error> {
    if !mailboxes.is_sorted_by(|a, b| a.id < b.id) {
        return Err(Error::Corrupt);
    }
    for mailbox in mailboxes {
        let mut parent = mailbox.parent;
        let mut remaining = mailboxes.len();
        while let Some(id) = parent {
            remaining = remaining.checked_sub(1).ok_or(Error::Corrupt)?;
            let index = mailboxes
                .binary_search_by_key(&id, |row| row.id)
                .map_err(|_| Error::Corrupt)?;
            parent = mailboxes.get(index).ok_or(Error::Corrupt)?.parent;
        }
    }
    Ok(())
}
