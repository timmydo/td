//! What td-mta checks in its snapshot before it sends a Txn that td-db
//! would refuse past a transaction's bounds: an Email/set flag batch or
//! Email/destroy is one Txn (one sequence advance, one `ifInState`), so
//! a batch that does not fit is refused `Capacity` whole, never sent to
//! end `Budget` or be refused `Range("calls")`, and never split over
//! Txns. [`FlagBatch`] fits a flag batch, [`DestroyBatch`] a destroy.
//!
//! The mailbox counts (mail.tdb `mailbox_counts`) make a batch's row
//! writes depend on its emails' memberships: each membership of an
//! email whose `$seen` the batch changes moves two counter rows. A batch
//! of 256 emails each in one or two mailboxes writes 4,930 rows at most
//! (each email moved out of two mailboxes into a third, and both of its
//! keywords changed) and fits. With no moves, 256 emails whose `$seen`
//! changes fit while they hold 3,423 memberships (13 mailboxes an email
//! on average), and 16 emails while they hold 3,783. Sixteen emails in
//! each of 256 mailboxes (4,096 memberships, 8,192 counter rows alone)
//! do not fit.
//!
//! A destroyed membership writes up to four rows (its delete, its
//! thread's and its mailbox's counter rows, and the thread's counter
//! row deleted at total 0), and an email of its own thread and blob
//! 12, reserving the authentication and search rows their deletes
//! cascade to, which the snapshot does not read. 256 emails each in
//! one mailbox, of their own threads and blobs, fit with fifteen
//! keyword, anchor or receipt recipient rows each (7,939 rows); in two
//! mailboxes 256 fit with eleven each (7,941), and 240 with fourteen
//! (8,165). 256 emails each in seven mailboxes are 10,255 rows by the
//! fit and do not fit; 204 of them do.
//!
//! td-db's other bounds: blob changes are three a blob, 768 for 256
//! emails, and calls are 278 at most (256 wide emails). A retired blob
//! whose search row is still pending in its trigram index deletes up to
//! 69 parts: 75 tree operations for its 3 rows, and at most 6 visits for
//! the index, which reads two of the parts however many there are,
//! three in a merge's slice under way (td-db-plan
//! `TRIGRAM_DELETE_VISITS`). So a destroy of 256 emails with as many
//! blobs, threads, anchors and mailboxes can pass a Txn's 32,768 tree
//! operations within its row writes, and the fit counts both. The
//! planner's visit and log bounds are too coarse for the fit.
//!
//! Storage reads are the cache's, not the fit's. Deleting a pending
//! search row reads two leaves however many parts it has (three in a
//! merge's slice under way). The 8,192-row destroy exercised by
//! `the_largest_fitting_destroy_commits` commits with td-db-server's
//! default 64 MiB cache (8,192 frames). td-db's
//! general rule (its DESIGN.md §12, the resend contract) is what
//! remains: a Txn whose program reads more distinct pages than half the
//! server's cache frames, `Ready`'s `txn_pages` (4,096 at the default),
//! ends `Footprint` at that page and at every send, never ReadBudget for
//! ever; one within them commits after a bounded number of ReadBudget
//! resends. The fit does not count pages, which its snapshot cannot
//! see: they depend on where the batch's rows lie.

/// Table rows a td-db transaction writes at most (td-db
/// `txn::MAX_ROW_WRITES`, DESIGN.md section 12).
pub const TXN_ROW_WRITES: u64 = 8_192;

/// Calls a td-db transaction holds at most (td-db-client
/// `wire::CALLS_MAX`).
pub const TXN_CALLS: u64 = 520;

/// td-db-server's exec::FK_CHECKS and exec::FK_BYTES. Each queued
/// check retains its parent key and either the child key (an insert)
/// or the child path prefix (a delete). Count before deduplication.
pub const TXN_FK_CHECKS: u64 = 16_384;
pub const TXN_FK_BYTES: u64 = 524_288;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForeignKeys {
    pub checks: u64,
    pub bytes: u64,
}

impl ForeignKeys {
    // A publication inserts one change (16 + 28 bytes) per touched
    // email, mailbox or thread.
    fn publication(emails: u64, mailboxes: u64, threads: u64) -> Option<Self> {
        Self {
            checks: 0,
            bytes: 0,
        }
        .charge(emails, 1, 44)?
        .charge(mailboxes, 1, 44)?
        .charge(threads, 1, 44)
    }

    fn charge(self, rows: u64, checks: u64, bytes: u64) -> Option<Self> {
        Some(Self {
            checks: self.checks.checked_add(rows.checked_mul(checks)?)?,
            bytes: self.bytes.checked_add(rows.checked_mul(bytes)?)?,
        })
    }

    pub fn fits(&self) -> bool {
        self.checks <= TXN_FK_CHECKS && self.bytes <= TXN_FK_BYTES
    }
}

/// Memberships one `keywords_add` or `keywords_remove` call of `$seen`
/// or `$draft` may read: its emails' memberships, at its place in the
/// Txn, fewer than 1,024 (else `capacity`). td-mta fills each such call
/// with emails in id order while their memberships total 1,023 at most;
/// an email has 256 at most, so every email fits a call of its own.
pub const KEYWORD_CALL_MEMBERSHIPS: u64 = 1_023;

/// One flag publication's counts, read in td-mta's snapshot, the
/// keyword calls after the membership calls, so that a moved email has its
/// target's membership alone.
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
    /// mailboxes_touch's mailbox and change each.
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
        ];
        terms
            .iter()
            .try_fold(0u64, |sum, t| t.and_then(|t| sum.checked_add(t)))
    }

    /// The publication's calls: publish_begin, emails_touch and
    /// mailboxes_touch, and the keyword and membership calls.
    pub fn calls(&self) -> Option<u64> {
        [
            self.keyword_calls,
            self.mailboxes_left,
            self.mailboxes_gained,
        ]
        .iter()
        .try_fold(3u64, |sum, t| sum.checked_add(*t))
    }

    /// Reserve every keyword as an insert of its full key (two ids
    /// and 255 bytes plus terminator). Adding a membership inserts
    /// its row and up to two counters. Updates leave foreign key
    /// columns unchanged. No child references the deleted leaves.
    pub fn foreign_keys(&self) -> Option<ForeignKeys> {
        ForeignKeys::publication(self.changed, self.mailboxes, 0)?
            .charge(self.keyword_rows, 2, 16 + 32 + 2 * (32 + 256))?
            .charge(self.added, 5, 16 + 32 + 32 + 3 * 48 + (32 + 48) + (32 + 32))
    }

    /// Whether the publication is one Txn td-db runs: else td-mta
    /// refuses the batch `Capacity`.
    pub fn fits(&self) -> bool {
        matches!(self.rows(), Some(r) if r <= TXN_ROW_WRITES)
            && matches!(self.calls(), Some(c) if c <= TXN_CALLS)
            && self.foreign_keys().is_some_and(|keys| keys.fits())
    }
}

/// Blob changes a td-db transaction makes at most (td-db
/// `blob::MAX_BLOB_CHANGES`).
pub const TXN_BLOB_CHANGES: u64 = 1_024;

/// Tree operations a td-db transaction makes at most (td-db
/// `engine::MAX_TXN_OPS`).
pub const TXN_TREE_OPS: u64 = 32_768;

/// The emails one Email/destroy names at most (td-mta's MAX_UPDATES),
/// and the mailboxes an account holds (MAX_MAILBOXES).
pub const DESTROY_EMAILS: u64 = 256;
pub const DESTROY_MAILBOXES: u64 = 256;

/// email_destroy's emails a call.
pub const DESTROY_CALL_EMAILS: u64 = 16;
/// The memberships, keywords and receipt recipients email_destroy
/// deletes an email: an email past any of them (its anchors are one at
/// most, else td-mta answers Integrity) is destroyed by an
/// email_destroy_wide call of its own.
pub const DESTROY_MEMBERSHIPS: u64 = 16;
pub const DESTROY_KEYWORDS: u64 = 16;
pub const DESTROY_RECIPIENTS: u64 = 16;

/// mailboxes_touch's mailboxes a call.
pub const TOUCH_CALL_MAILBOXES: u64 = 256;
/// threads_settle's threads a call.
pub const SETTLE_CALL_THREADS: u64 = 64;
/// blobs_retire's blobs a call.
pub const RETIRE_CALL_BLOBS: u64 = 16;

/// An email's rows its delete cascades to, which the snapshot does not
/// read: email_authentication's cascade(1) and that row's
/// email_dkim_signatures' cascade(4) (mail.tdb).
pub const EMAIL_CASCADE_ROWS: u64 = 1 + 4;

/// A retired blob's rows its delete cascades to, which the snapshot
/// does not read: blob_search's cascade(1) (mail.tdb).
pub const BLOB_CASCADE_ROWS: u64 = 1;

/// A retired blob's blob changes: its body, and its search row's
/// fields and candidate text.
pub const BLOB_CHANGES: u64 = 3;

/// Whether td-mta destroys an email by an email_destroy_wide call of
/// its own: its memberships, keywords or receipt recipients, read in
/// the snapshot, pass email_destroy's bounds.
pub fn destroys_wide(memberships: u64, keywords: u64, recipients: u64) -> bool {
    memberships > DESTROY_MEMBERSHIPS
        || keywords > DESTROY_KEYWORDS
        || recipients > DESTROY_RECIPIENTS
}

/// One Email/destroy publication's counts, read in td-mta's snapshot
/// (destroy_rows, email_memberships, email_keywords, email_anchors):
/// publish_begin, email_destroy calls of [`DESTROY_CALL_EMAILS`] and an
/// email_destroy_wide call a wide email, mailboxes_touch,
/// threads_settle and blobs_retire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DestroyBatch {
    /// The emails found and destroyed.
    pub emails: u64,
    /// Of them, those [`destroys_wide`] holds.
    pub wide: u64,
    /// Their memberships.
    pub memberships: u64,
    /// The distinct (mailbox, thread) pairs of those memberships, each
    /// email's thread its destroy_rows thread_id.
    pub mailbox_threads: u64,
    /// Their keyword rows.
    pub keywords: u64,
    /// Their anchors.
    pub anchors: u64,
    /// Their receipt recipients, receipt_count summed.
    pub recipients: u64,
    /// The distinct mailboxes of the memberships (mailboxes_touch's).
    pub mailboxes: u64,
    /// The distinct threads (threads_settle's).
    pub threads: u64,
    /// The distinct blobs (blobs_retire's).
    pub blobs: u64,
}

impl DestroyBatch {
    /// The table rows the publication writes at most:
    /// - publish_begin's account;
    /// - three a membership (email_destroy's or email_destroy_wide's
    ///   delete, its mailbox_threads and mailbox_counts updates), and
    ///   one a (mailbox, thread) pair, the mailbox_threads delete at
    ///   total 0, which empties the pair's row, so it runs once a pair
    ///   at most;
    /// - their deletes of a keyword, anchor and receipt recipient row
    ///   each;
    /// - an email's row, its change and [`EMAIL_CASCADE_ROWS`];
    /// - mailboxes_touch's mailbox and change each;
    /// - threads_settle's thread and change each (an update and its
    ///   change, or a delete and its: the planner counts both);
    /// - blobs_retire's blob, [`BLOB_CASCADE_ROWS`] and its
    ///   account_usage update each, every blob taken to retire, as the
    ///   snapshot cannot see what else reaches it.
    ///
    /// `None` past `u64`.
    pub fn rows(&self) -> Option<u64> {
        let terms = [
            Some(1),
            self.memberships.checked_mul(3),
            Some(self.mailbox_threads),
            Some(self.keywords),
            Some(self.anchors),
            Some(self.recipients),
            self.emails.checked_mul(2 + EMAIL_CASCADE_ROWS),
            self.mailboxes.checked_mul(2),
            self.threads.checked_mul(2),
            self.blobs.checked_mul(2 + BLOB_CASCADE_ROWS),
        ];
        terms
            .iter()
            .try_fold(0u64, |sum, t| t.and_then(|t| sum.checked_add(t)))
    }

    /// The publication's calls: publish_begin, an
    /// email_destroy a [`DESTROY_CALL_EMAILS`] emails not wide, an
    /// email_destroy_wide a wide one, and the mailboxes_touch,
    /// threads_settle and blobs_retire calls their counts fill. `None`
    /// when `wide` passes `emails`.
    pub fn calls(&self) -> Option<u64> {
        let narrow = self.emails.checked_sub(self.wide)?;
        let terms = [
            narrow.div_ceil(DESTROY_CALL_EMAILS),
            self.wide,
            self.mailboxes.div_ceil(TOUCH_CALL_MAILBOXES),
            self.threads.div_ceil(SETTLE_CALL_THREADS),
            self.blobs.div_ceil(RETIRE_CALL_BLOBS),
        ];
        terms.iter().try_fold(1u64, |sum, t| sum.checked_add(*t))
    }

    /// The tree operations of [`Self::rows`]: a row put or deleted and
    /// each of its index entries, 72 for a search row's trigram index,
    /// and one an update, as the planner counts them. threads_settle's
    /// are counted for both its branches, of which one runs.
    pub fn tree_ops(&self) -> Option<u64> {
        let terms = [
            Some(1),
            self.memberships.checked_mul(4),
            Some(self.mailbox_threads),
            Some(self.keywords),
            self.anchors.checked_mul(2),
            Some(self.recipients),
            self.emails.checked_mul(15),
            self.mailboxes.checked_mul(5),
            self.threads.checked_mul(10),
            self.blobs.checked_mul(75),
        ];
        terms
            .iter()
            .try_fold(0u64, |sum, t| t.and_then(|t| sum.checked_add(t)))
    }

    /// The blob changes: [`BLOB_CHANGES`] a blob, each taken to retire.
    pub fn blob_changes(&self) -> Option<u64> {
        self.blobs.checked_mul(BLOB_CHANGES)
    }

    /// Whether the counts are a snapshot's: at most [`DESTROY_EMAILS`]
    /// emails and [`DESTROY_MAILBOXES`] mailboxes, an email's thread,
    /// blob and anchor at most one each, its pairs its memberships at
    /// most.
    pub fn shaped(&self) -> bool {
        self.emails <= DESTROY_EMAILS
            && self.mailboxes <= DESTROY_MAILBOXES
            && self.wide <= self.emails
            && self.threads <= self.emails
            && self.blobs <= self.emails
            && self.anchors <= self.emails
            && self.mailbox_threads <= self.memberships
    }

    /// Non-cascading child checks retain two copies of the 32-byte
    /// key. Emails have recipients, memberships, keywords and anchors.
    /// Threads have emails. Blobs have emails, leases and submissions.
    /// Reserve every thread and blob as deleted. Cascades execute
    /// inline and their leaves have no children to check.
    pub fn foreign_keys(&self) -> Option<ForeignKeys> {
        ForeignKeys::publication(self.emails, self.mailboxes, self.threads)?
            .charge(self.emails, 4, 4 * 64)?
            .charge(self.threads, 1, 64)?
            .charge(self.blobs, 3, 3 * 64)
    }

    /// Whether the publication is one Txn td-db runs: else td-mta
    /// refuses the destroy `Capacity`.
    pub fn fits(&self) -> bool {
        self.shaped()
            && matches!(self.rows(), Some(r) if r <= TXN_ROW_WRITES)
            && matches!(self.calls(), Some(c) if c <= TXN_CALLS)
            && self.foreign_keys().is_some_and(|keys| keys.fits())
            && matches!(self.tree_ops(), Some(t) if t <= TXN_TREE_OPS)
            && matches!(self.blob_changes(), Some(b) if b <= TXN_BLOB_CHANGES)
    }
}
