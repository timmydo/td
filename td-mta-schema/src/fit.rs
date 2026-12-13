//! What td-mta checks in its snapshot before it sends a Txn that td-db
//! would refuse past a transaction's bounds: an Email/set flag batch is
//! one Txn (one sequence advance, one `ifInState`), so a batch that
//! does not fit is refused `Capacity` whole, never sent to end `Budget`
//! or be refused `Range("calls")`, and never split over Txns.
//!
//! The mailbox counts (mail.tdb `mailbox_counts`) make a batch's row
//! writes depend on its emails' memberships: each membership of an
//! email whose `$seen` the batch changes moves two counter rows. A batch
//! of 256 emails each in one or two mailboxes writes 5,890 rows at most
//! (each email moved out of two mailboxes into a third, and both of its
//! keywords changed) and fits. With no moves, 256 emails whose `$seen`
//! changes fit while they hold 2,943 memberships (11 mailboxes an email
//! on average), and 16 emails while they hold 3,303. Sixteen emails in
//! each of 256 mailboxes (4,096 memberships, 8,192 counter rows alone)
//! do not fit.

/// Table rows a td-db transaction writes at most (td-db
/// `txn::MAX_ROW_WRITES`, DESIGN.md section 12).
pub const TXN_ROW_WRITES: u64 = 8_192;

/// Calls a td-db transaction holds at most (td-db-client
/// `wire::CALLS_MAX`).
pub const TXN_CALLS: u64 = 520;

/// Memberships one `keywords_add` or `keywords_remove` call of `$seen`
/// or `$draft` may read: its emails' memberships, at its place in the
/// Txn, fewer than 1,024 (else `capacity`). td-mta fills each such call
/// with emails in id order while their memberships total 1,023 at most;
/// an email has 256 at most, so every email fits a call of its own.
pub const KEYWORD_CALL_MEMBERSHIPS: u64 = 1_023;

/// flag_receipt_add's rows: its receipt, and the expired receipts it
/// deletes first, 1,024 at most, which the snapshot cannot count (they
/// expire by the store clock).
pub const RECEIPT_ROWS: u64 = 1 + 1_024;

/// One flag publication's counts, read in td-mta's snapshot, the
/// keyword calls after the membership calls as postgres_email_set.rs
/// orders them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlagBatch {
    /// The emails the batch changes (emails_touch).
    pub changed: u64,
    /// Every keyword call's emails, summed: a keyword row each.
    pub keyword_rows: u64,
    /// The memberships, after the batch's moves, of the emails whose
    /// `$seen` it changes: a moved email has one, its target's.
    pub seen_memberships: u64,
    /// The memberships the batch removes (memberships_remove's emails).
    pub removed: u64,
    /// The memberships the batch adds (memberships_add's emails).
    pub added: u64,
    /// The mailboxes it touches (mailboxes_touch).
    pub mailboxes: u64,
    /// The keyword calls, `$seen`'s filled by
    /// [`KEYWORD_CALL_MEMBERSHIPS`].
    pub keyword_calls: u64,
    /// The mailboxes the batch's emails leave, a memberships_remove call
    /// each.
    pub mailboxes_left: u64,
    /// The mailboxes they join, a memberships_add call each.
    pub mailboxes_gained: u64,
}

impl FlagBatch {
    /// The table rows the publication writes at most: publish_begin's
    /// account; emails_touch's email and change each; a keyword row a
    /// keyword call's email; two counter rows (the thread's, the
    /// mailbox's) a membership of an email turning read or unread; a
    /// removed membership's row, its two counter rows and its thread
    /// row's delete; an added membership's row and its two counter rows;
    /// mailboxes_touch's mailbox and change each; [`RECEIPT_ROWS`].
    /// `None` past `u64`.
    pub fn rows(&self) -> Option<u64> {
        let terms = [
            Some(1),
            self.changed.checked_mul(2),
            Some(self.keyword_rows),
            self.seen_memberships.checked_mul(2),
            self.removed.checked_mul(4),
            self.added.checked_mul(3),
            self.mailboxes.checked_mul(2),
            Some(RECEIPT_ROWS),
        ];
        terms
            .iter()
            .try_fold(0u64, |sum, t| t.and_then(|t| sum.checked_add(t)))
    }

    /// The publication's calls: publish_begin, emails_touch,
    /// mailboxes_touch and flag_receipt_add, and the keyword and
    /// membership calls. A batch that changes nothing is publish_begin
    /// and flag_receipt_add, and always fits.
    pub fn calls(&self) -> Option<u64> {
        [
            self.keyword_calls,
            self.mailboxes_left,
            self.mailboxes_gained,
        ]
        .iter()
        .try_fold(4u64, |sum, t| sum.checked_add(*t))
    }

    /// Whether the publication is one Txn td-db runs: else td-mta
    /// refuses the batch `Capacity`.
    pub fn fits(&self) -> bool {
        matches!(self.rows(), Some(r) if r <= TXN_ROW_WRITES)
            && matches!(self.calls(), Some(c) if c <= TXN_CALLS)
    }
}
