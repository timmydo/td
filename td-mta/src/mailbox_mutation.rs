//! What became of one Mailbox/set entry.
use crate::ids::MailboxId;

pub const MAX_CREATES: usize = 256;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultEntry {
    Created(MailboxId),
    InvalidName,
    /// The folder that it was to go into is not there.
    InvalidParent,
    AlreadyExists,
    /// The whole creation batch was refused.
    OverQuota,
}
