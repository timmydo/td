//! What one Email/set entry asks for, and what became of it.
use crate::ids::{EmailId, MailboxId};

pub const MAX_UPDATES: usize = 256;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Update {
    /// Replace all memberships with one existing account mailbox.
    pub mailbox: Option<MailboxId>,
    pub email: EmailId,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateResult {
    Updated,
    NotFound,
    InvalidMailbox,
    Destroyed,
}
