//! The derived tables (td-mta-schema `map::DERIVED`): Mailbox/get's
//! counts, which PostgreSQL computed at each read and td-db keeps in
//! rows, computed from the converted memberships by the stated rules.
//!
//! The memberships come in (account, mailbox, thread) order, each with
//! whether its email is unread, holding neither `$seen` nor `$draft`.
//! A `mailbox_threads` row is one (account, mailbox, thread) group:
//! `total` its memberships, `unread` those whose email is unread. A
//! `mailbox_counts` row is one (account, mailbox) group: `total` and
//! `unread` the sums of its thread rows', `threads` their count,
//! `unread_threads` the count of those with `unread` above 0. A mailbox
//! with no membership has no row, as td-db's own statements leave a
//! mailbox that has never held an email; Mailbox/get reads zeros.
//!
//! Every count fits td-db's `u32` or the conversion is refused: the
//! decrement paths of td-mta's statements find their rows and require
//! them exact, so a count is never clamped.

use crate::error::Error;

pub type Id = [u8; 16];

/// One `mailbox_threads` row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadRow {
    pub account: Id,
    pub mailbox: Id,
    pub thread: Id,
    pub total: u32,
    pub unread: u32,
}

/// One `mailbox_counts` row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxRow {
    pub account: Id,
    pub mailbox: Id,
    pub total: u32,
    pub unread: u32,
    pub threads: u32,
    pub unread_threads: u32,
}

/// A row of either table, as a group ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row<'a> {
    Thread(&'a ThreadRow),
    Mailbox(&'a MailboxRow),
}

/// The rows of both tables from memberships in (account, mailbox,
/// thread) order, each group's row handed over once the group ends.
pub struct Tally {
    thread: Option<ThreadRow>,
    mailbox: Option<MailboxRow>,
    /// The largest count: `u32::MAX`, smaller in the tests.
    limit: u32,
}

impl Default for Tally {
    fn default() -> Self {
        Self::new()
    }
}

const TABLE: &str = "mailbox_threads";

fn add(x: u32, y: u32, limit: u32) -> Result<u32, Error> {
    x.checked_add(y)
        .filter(|n| *n <= limit)
        .ok_or(Error::Row(TABLE, "a count past td-db's u32", 0))
}

impl Tally {
    pub fn new() -> Self {
        Self::with_limit(u32::MAX)
    }

    /// A tally refusing a count past `limit`.
    pub fn with_limit(limit: u32) -> Self {
        Self {
            thread: None,
            mailbox: None,
            limit,
        }
    }

    /// One membership of an email in `thread`, unread or not.
    pub fn add(
        &mut self,
        account: &Id,
        mailbox: &Id,
        thread: &Id,
        unread: bool,
        on: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let at = (account, mailbox, thread);
        if let Some(t) = &self.thread {
            if at < (&t.account, &t.mailbox, &t.thread) {
                return Err(Error::Row(
                    TABLE,
                    "memberships out of (account, mailbox, thread) order",
                    0,
                ));
            }
        }
        let same_thread = self
            .thread
            .is_some_and(|t| (&t.account, &t.mailbox, &t.thread) == at);
        if !same_thread {
            self.end_thread(on)?;
        }
        let same_mailbox = self
            .mailbox
            .is_some_and(|m| (&m.account, &m.mailbox) == (account, mailbox));
        if !same_mailbox {
            self.end_mailbox(on)?;
            self.mailbox = Some(MailboxRow {
                account: *account,
                mailbox: *mailbox,
                ..MailboxRow::default()
            });
        }
        let t = self.thread.get_or_insert(ThreadRow {
            account: *account,
            mailbox: *mailbox,
            thread: *thread,
            total: 0,
            unread: 0,
        });
        t.total = add(t.total, 1, self.limit)?;
        t.unread = add(t.unread, u32::from(unread), self.limit)?;
        Ok(())
    }

    fn end_thread(
        &mut self,
        on: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let Some(t) = self.thread.take() else {
            return Ok(());
        };
        let m =
            self.mailbox
                .as_mut()
                .ok_or(Error::Row(TABLE, "a thread outside its mailbox", 0))?;
        m.total = add(m.total, t.total, self.limit)?;
        m.unread = add(m.unread, t.unread, self.limit)?;
        m.threads = add(m.threads, 1, self.limit)?;
        m.unread_threads = add(m.unread_threads, u32::from(t.unread > 0), self.limit)?;
        on(Row::Thread(&t))
    }

    fn end_mailbox(
        &mut self,
        on: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self.mailbox.take() {
            Some(m) => on(Row::Mailbox(&m)),
            None => Ok(()),
        }
    }

    /// The memberships ended: the last groups' rows.
    pub fn finish(
        &mut self,
        on: &mut dyn FnMut(Row<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.end_thread(on)?;
        self.end_mailbox(on)
    }
}

/// The memberships, in (account, mailbox, thread) order, each with its
/// email's thread and whether it holds `$seen` and `$draft`: the
/// converted memberships, emails and keywords rows, joined. A
/// membership whose email is missing reads a null thread, which the
/// converter refuses.
pub const MEMBERSHIPS_SQL: &str = "SELECT m.account, m.mailbox_id, e.thread_id, \
     s.email_id IS NOT NULL, d.email_id IS NOT NULL \
     FROM td_mta.memberships m \
     LEFT JOIN td_mta.emails e ON e.account = m.account AND e.id = m.email_id \
     LEFT JOIN td_mta.keywords s ON s.account = m.account AND s.email_id = m.email_id \
     AND s.keyword = '$seen' \
     LEFT JOIN td_mta.keywords d ON d.account = m.account AND d.email_id = m.email_id \
     AND d.keyword = '$draft' \
     ORDER BY m.account, m.mailbox_id, e.thread_id";
